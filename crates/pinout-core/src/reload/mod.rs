//! Reload (spec §9, DESIGN §9): applying a new configuration to a running
//! application.
//!
//! - [`fingerprint`]: what makes a group's definition the same or changed.
//! - [`diff`]: the old and the new configuration compared by name.
//! - [`machine`]: the steps of `spec/reload.qnt`, as transitions of
//!   [`crate::Core`].
//!
//! Loading is the runtime's part. The core asks for it with
//! [`crate::Effect::LoadConfig`], which carries a [`LoadJob`]; the runtime
//! reads and validates the files and runs the job, off the supervisor, and
//! sends the [`Loaded`] configuration or the diagnostics back in
//! [`crate::Event::ConfigLoaded`].

pub mod diff;
pub mod fingerprint;
pub mod machine;

use std::collections::BTreeMap;
use std::sync::Arc;

use crate::host::Host;
use crate::model::{App, DefSite, GroupId};
use crate::plan::{
    AppPlan, Collector, GroupPlan, ObjectPlan, app_plan, group_plan, object_plans, pin_scope,
};
use crate::validate::{Input, validate};
use crate::vars::draws::Draws;
use crate::vars::eval::{Evaluator, FieldError, Mode};
use crate::vars::scope::{ScopeId, Scopes};
use crate::vars::value::Tagged;
use diff::{ConfigImage, GroupEntry, ObjectImage};
use fingerprint::{Deps, GroupImage, image_with};

/// A value pinned at the global, stage or group level by the running
/// configuration, offered to the next one: it is taken over if the
/// variable's definition, and everything it depends on, is the same, so an
/// unchanged shell variable is not run again and an unchanged group-level
/// counter keeps its value.
#[derive(Debug, Clone)]
pub(crate) struct CachedPin {
    /// The scope it is pinned in: `global`, `stage:<name>`, `group:<name>`.
    scope: String,
    /// The site that defines the variable, in the same form.
    site: String,
    name: String,
    deep: u128,
    value: Tagged,
}

fn scope_names(app: &App, scopes: &Scopes) -> Vec<(String, ScopeId)> {
    let mut out = vec![("global".to_owned(), scopes.global())];
    for s in &app.stages {
        if let Some(id) = scopes.stage(s.id) {
            out.push((format!("stage:{}", s.name), id));
        }
    }
    for g in &app.groups {
        if let Some(id) = scopes.group(g.id) {
            out.push((format!("group:{}", g.name), id));
        }
    }
    out
}

fn site_label(app: &App, site: DefSite) -> Option<String> {
    Some(match site {
        DefSite::Global => "global".to_owned(),
        DefSite::Stage(s) => format!("stage:{}", app.stage(s)?.name),
        DefSite::Group(g) => format!("group:{}", app.group(g)?.name),
    })
}

fn site_by_label(app: &App, label: &str) -> Option<DefSite> {
    if label == "global" {
        return Some(DefSite::Global);
    }
    if let Some(name) = label.strip_prefix("stage:") {
        return app
            .stages
            .iter()
            .find(|s| s.name == name)
            .map(|s| DefSite::Stage(s.id));
    }
    let name = label.strip_prefix("group:")?;
    app.group_by_name(name).map(|g| DefSite::Group(g.id))
}

/// The pins of a configuration's global, stage and group scopes.
pub(crate) fn cache_of(app: &App, scopes: &Scopes) -> Vec<CachedPin> {
    let mut deps = Deps::new(app);
    let mut out = Vec::new();
    for (scope, id) in scope_names(app, scopes) {
        for (site, name, value) in scopes.pins(id) {
            let (Some(label), Some(d)) = (site_label(app, site), deps.deep(site, name)) else {
                continue;
            };
            out.push(CachedPin {
                scope: scope.clone(),
                site: label,
                name: name.to_owned(),
                deep: d.hash,
                value: value.clone(),
            });
        }
    }
    out
}

/// A validated configuration, evaluated at the global, stage and group
/// levels: what [`crate::Core::new`] starts from, and what a reload
/// installs. Made by [`LoadJob::run`].
#[derive(Debug, Clone)]
pub struct Loaded {
    pub(crate) app: Arc<App>,
    pub(crate) scopes: Scopes,
    pub(crate) draws: Draws,
    pub(crate) app_plan: AppPlan,
    pub(crate) objects: Vec<ObjectPlan>,
    pub(crate) plans: BTreeMap<GroupId, GroupPlan>,
    /// By group id.
    pub(crate) images: Vec<GroupImage>,
    /// The groups the overlay names (empty without one).
    pub(crate) overlay_groups: Vec<String>,
}

impl Loaded {
    /// The validated application.
    #[must_use]
    pub const fn app(&self) -> &Arc<App> {
        &self.app
    }

    /// The application-level settings, rendered.
    #[must_use]
    pub const fn app_plan(&self) -> &AppPlan {
        &self.app_plan
    }

    /// The objects, resolved.
    #[must_use]
    pub fn objects(&self) -> &[ObjectPlan] {
        &self.objects
    }

    /// The configuration as the diff sees it.
    #[must_use]
    pub fn image(&self) -> ConfigImage {
        ConfigImage {
            app_id: self.app_plan.id.text.clone(),
            objects: self.objects.iter().map(ObjectImage::of).collect(),
            groups: self
                .images
                .iter()
                .zip(&self.app.groups)
                .map(|(image, g)| GroupEntry {
                    image: image.clone(),
                    instances: self.plans.get(&g.id).map_or(0, |p| p.instances),
                })
                .collect(),
            stages: self.app.stages.iter().map(|s| s.name.clone()).collect(),
            fanouts: diff::FanoutImage::all(&self.app),
        }
    }
}

/// Evaluates the global, stage and group scopes of `app` for real (shell
/// variables run through `host`) and renders the application, object and
/// group plans.
pub(crate) fn load(
    app: Arc<App>,
    host: &dyn Host,
    draws: &Draws,
    cache: &[CachedPin],
) -> Result<Loaded, Vec<FieldError>> {
    let draws = draws.for_app(&app);
    let mut scopes = Scopes::new(&app);
    let mut deps = Deps::new(&app);
    if !cache.is_empty() {
        for (scope, id) in scope_names(&app, &scopes) {
            for c in cache.iter().filter(|c| c.scope == scope) {
                let Some(site) = site_by_label(&app, &c.site) else {
                    continue;
                };
                let same = deps.deep(site, &c.name).is_some_and(|d| d.hash == c.deep);
                if same {
                    if let Some(n) = scopes.node_mut(id) {
                        n.pins.insert((site, c.name.clone()), c.value.clone());
                    }
                }
            }
        }
    }
    let (app_p, objects, plans) = {
        let mut ev = Evaluator::new(&app, &mut scopes, &draws, host, Mode::Real);
        let mut c = Collector::new(&mut ev);
        let global = c.ev.scopes().global();
        pin_scope(&mut c, global);
        for s in &app.stages {
            if let Some(id) = c.ev.scopes().stage(s.id) {
                pin_scope(&mut c, id);
            }
        }
        let app_p = app_plan(&mut c);
        let objects = object_plans(&mut c);
        // Startup order, tool groups last, as in validation, so counters
        // are drawn in the same order.
        let mut order: Vec<GroupId> = app
            .stages
            .iter()
            .flat_map(|s| s.groups.iter().copied())
            .collect();
        order.extend(
            app.groups
                .iter()
                .filter(|g| g.stage.is_none())
                .map(|g| g.id),
        );
        let mut plans: BTreeMap<GroupId, GroupPlan> = BTreeMap::new();
        for gid in order {
            if let Some(id) = c.ev.scopes().group(gid) {
                pin_scope(&mut c, id);
            }
            if let Some(p) = group_plan(&mut c, gid) {
                plans.insert(gid, p);
            }
        }
        c.finish((app_p, objects, plans))?
    };
    let images = app
        .groups
        .iter()
        .filter_map(|g| image_with(&app, g.id, &mut deps))
        .collect();
    Ok(Loaded {
        app,
        scopes,
        draws,
        app_plan: app_p,
        objects,
        plans,
        images,
        overlay_groups: Vec::new(),
    })
}

/// Why a configuration could not be loaded: the diagnostics, one per
/// line, ready for the log and the reply (C-7).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct LoadFailure {
    /// The errors.
    pub messages: Vec<String>,
}

impl LoadFailure {
    /// A failure with one message.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            messages: vec![message.into()],
        }
    }
}

/// The work behind [`crate::Effect::LoadConfig`]. It holds the counters
/// of the running application, so new instances continue them (C-7c),
/// and the values the running configuration has pinned.
#[derive(Debug, Clone)]
pub struct LoadJob {
    pub(crate) draws: Draws,
    pub(crate) cache: Vec<CachedPin>,
    pub(crate) overlay: Option<String>,
}

impl LoadJob {
    /// The overlay file to read with the config, as the command gave it
    /// (spec §9 step 6): the one being applied, or the one applied.
    #[must_use]
    pub fn overlay(&self) -> Option<&str> {
        self.overlay.as_deref()
    }

    /// Evaluates a validated application. Shell variables of the global,
    /// stage and group levels run through `host` and may block for their
    /// timeouts, which is why the core does not do this itself.
    pub fn run(self, app: Arc<App>, host: &dyn Host) -> Result<Box<Loaded>, LoadFailure> {
        load(app, host, &self.draws, &self.cache)
            .map(Box::new)
            .map_err(|errors| LoadFailure {
                messages: errors
                    .iter()
                    .filter(|e| !e.echo)
                    .map(|e| format!("{}: {}", e.at.path, e.message))
                    .collect(),
            })
    }

    /// Validates a configuration text and evaluates it: the whole answer
    /// to [`crate::Effect::LoadConfig`] once the runtime has read the
    /// config file again. `input` must carry the original command-line
    /// values; variable files are read again through `host` (C-7).
    pub fn load(self, input: &Input<'_>, host: &dyn Host) -> Result<Box<Loaded>, LoadFailure> {
        let outcome = validate(input, host);
        match outcome.app {
            Some(app) if !outcome.diags.has_errors() => {
                let mut loaded = self.run(app, host)?;
                loaded.overlay_groups = outcome.overlay_groups;
                Ok(loaded)
            }
            _ => Err(LoadFailure {
                messages: outcome
                    .diags
                    .all()
                    .iter()
                    .filter(|d| d.severity == crate::diag::Severity::Error)
                    .map(|d| crate::diag::render_plain(d, &outcome.sources))
                    .collect(),
            }),
        }
    }
}
