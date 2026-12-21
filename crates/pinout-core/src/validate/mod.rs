//! Validation: TOML text in, a validated [`App`] and diagnostics out
//! (spec §14.3). Every pass collects its errors, so one run reports them
//! all (CFG-2a).

mod check;
mod overlay;
mod read;
mod vars;

pub(crate) use vars::{def_refs, lookup, tpl_refs};

use std::cell::RefCell;
use std::sync::Arc;

use crate::diag::{Diagnostics, Origin, Sources};
use crate::host::Host;
use crate::model::{App, DefSite, InstanceEval, VarDef, VarKind, VarSource};
use crate::plan::{AppPlan, GroupPlan, LatePlan, LaunchPlan, ObjectPlan};
use crate::raw::{Cx, parse_toml};
use crate::vars::Level;
use crate::vars::secret::SecretSet;

/// What a validation run may do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Options {
    /// Run shell variables (`check --run-shell`, and always for `run`).
    pub run_shell: bool,
    /// Check that owned objects do not exist yet. `check` leaves this off:
    /// their names depend on the pid of a future run (spec §14.3 step 7).
    pub check_owned: bool,
}

/// The input of a validation run.
#[derive(Debug, Clone, Copy)]
pub struct Input<'a> {
    /// Name of the config file, for diagnostics.
    pub config_name: &'a str,
    /// Its text.
    pub config_text: &'a str,
    /// The `[vars…]` arguments of the command line, in order (CFG-6).
    pub cli_vars: &'a [String],
    /// What the run may do.
    pub options: Options,
    /// An overlay merged into the config (spec §9 step 6).
    pub overlay: Option<OverlayInput<'a>>,
}

/// An overlay file: its name, for diagnostics, and its text.
#[derive(Debug, Clone, Copy)]
pub struct OverlayInput<'a> {
    /// Name of the overlay file.
    pub name: &'a str,
    /// Its text.
    pub text: &'a str,
}

/// One group as rendered by the dry run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedGroup {
    /// Group-level settings.
    pub plan: GroupPlan,
    /// The launch plan of each startup slot.
    pub slots: Vec<LaunchPlan>,
    /// The late plan of each startup slot (pid unknown).
    pub late: Vec<LatePlan>,
}

/// The application as rendered by the dry run (`check --show`, CLI-2c).
#[derive(Debug, Clone, PartialEq)]
pub struct Resolved {
    /// Application-level settings.
    pub app: AppPlan,
    /// Objects, with physical names.
    pub objects: Vec<ObjectPlan>,
    /// Groups, in [`App::groups`] order.
    pub groups: Vec<ResolvedGroup>,
    /// Secret values seen, for scrubbing output.
    pub secrets: SecretSet,
}

/// The result of a validation run.
#[derive(Debug, Clone)]
pub struct Outcome {
    /// The application, if there were no errors.
    pub app: Option<Arc<App>>,
    /// Errors and warnings.
    pub diags: Diagnostics,
    /// The files read, for rendering diagnostics.
    pub sources: Sources,
    /// The dry-run rendering, if validation got that far.
    pub resolved: Option<Resolved>,
    /// The groups the overlay names, in its order (empty without one).
    pub overlay_groups: Vec<String>,
}

/// Validates a config (spec §14.3). Nothing is created or started; the
/// outside world is reached only through `host`.
pub fn validate(input: &Input<'_>, host: &dyn Host) -> Outcome {
    let mut sources = Sources::new();
    let file = sources.add(input.config_name, input.config_text);
    let diags = RefCell::new(Diagnostics::new());
    let cx = Cx {
        file,
        diags: &diags,
    };

    // 1. Syntax and types.
    let root = match parse_toml(input.config_text) {
        Ok(r) => r,
        Err(e) => {
            let at = Origin {
                file,
                span: e.span,
                path: Arc::from(""),
            };
            cx.report("toml::syntax", &at, e.message.replace('\n', "; "));
            return Outcome {
                app: None,
                diags: diags.into_inner(),
                sources,
                resolved: None,
                overlay_groups: Vec::new(),
            };
        }
    };
    let mut root = root;
    let mut overlay_groups = Vec::new();
    if let Some(o) = input.overlay {
        let ocx = Cx {
            file: sources.add(o.name, o.text),
            diags: &diags,
        };
        match parse_toml(o.text) {
            Ok(tree) => overlay_groups = overlay::merge(&ocx, &mut root, tree),
            Err(e) => {
                let at = Origin {
                    file: ocx.file,
                    span: e.span,
                    path: Arc::from(""),
                };
                ocx.report("toml::syntax", &at, e.message.replace('\n', "; "));
                return Outcome {
                    app: None,
                    diags: diags.into_inner(),
                    sources,
                    resolved: None,
                    overlay_groups,
                };
            }
        }
    }
    let Some(draft) = read::read_config(&cx, &root) else {
        return Outcome {
            app: None,
            diags: diags.into_inner(),
            sources,
            resolved: None,
            overlay_groups,
        };
    };
    let mut app = draft.app;

    // 2. The global scope, and names.
    let mut globals = vars::build_globals(
        &cx,
        &mut sources,
        host,
        draft.config_vars,
        &draft.variable_files,
        input.cli_vars,
    );
    for o in &app.objects {
        if let Some(def) = globals.get(&o.name) {
            cx.report(
                "names::clash",
                &def.at,
                format!("variable `{}` has the name of a shared object", o.name),
            );
        }
        globals.insert(
            o.name.clone(),
            VarDef {
                kind: VarKind::Literal(crate::model::LitValue::Str(o.physical.tpl.clone())),
                per: None,
                secret: false,
                source: VarSource::Object,
                at: o.physical.at.clone(),
            },
        );
    }
    app.globals = globals;

    // 3. Variables: graph, levels, `per`; then every use.
    app.levels = vars::analyze(&app, &cx);
    for i in 0..app.groups.len() {
        let Some(g) = app.groups.get(i) else { continue };
        let needs_task = vars::visible_sites(&app, DefSite::Group(g.id))
            .into_iter()
            .any(|site| {
                app.defs(site).is_some_and(|defs| {
                    defs.iter().any(|(name, def)| {
                        matches!(def.kind, VarKind::Shell { .. } | VarKind::File(_))
                            && app.level(site, name).is_some_and(|l| l >= Level::Instance)
                    })
                })
            });
        if let Some(g) = app.groups.get_mut(i) {
            g.instance_eval = if needs_task {
                InstanceEval::Task
            } else {
                InstanceEval::Inline
            };
        }
    }
    check::structure(&app, &cx);
    check::uses(&app, &cx);

    // 4 to 10. Render everything in a dry run, then check what was rendered.
    let resolved = check::dry_run(&app, &cx, host, input.options);

    let mut diags = diags.into_inner();
    diags.sort();
    let app = (!diags.has_errors()).then(|| Arc::new(app));
    Outcome {
        app,
        diags,
        sources,
        resolved: Some(resolved),
        overlay_groups,
    }
}
