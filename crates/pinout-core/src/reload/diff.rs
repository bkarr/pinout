//! The reload diff (spec §9 steps 2 and 3, C-7a, C-7c, C-7d): two
//! configurations compared by name.

use std::collections::BTreeSet;

use super::fingerprint::GroupImage;
use crate::model::{App, Ownership};
use crate::objects::{ObjectKind, ObjectOptions};
use crate::plan::ObjectPlan;

/// What the diff looks at in an object.
#[derive(Debug, Clone, PartialEq)]
pub struct ObjectImage {
    /// Logical name.
    pub name: String,
    /// Kind.
    pub kind: ObjectKind,
    /// Ownership.
    pub ownership: Ownership,
    /// Physical name.
    pub physical: String,
    /// Kept at shutdown.
    pub persist: bool,
    /// Options.
    pub options: ObjectOptions,
}

impl ObjectImage {
    /// The image of a resolved object.
    #[must_use]
    pub fn of(p: &ObjectPlan) -> Self {
        Self {
            name: p.name.clone(),
            kind: p.kind,
            ownership: p.ownership,
            physical: p.physical.text.clone(),
            persist: p.persist,
            options: p.options.clone(),
        }
    }

    /// What differs from `new`, in words; empty if nothing does.
    #[must_use]
    pub fn differences(&self, new: &Self) -> Vec<String> {
        let mut out = Vec::new();
        if self.kind != new.kind {
            out.push(format!(
                "kind {} → {}",
                self.kind.as_str(),
                new.kind.as_str()
            ));
        }
        if self.ownership != new.ownership {
            out.push(format!(
                "ownership {} → {}",
                self.ownership.as_str(),
                new.ownership.as_str()
            ));
        }
        if self.physical != new.physical {
            out.push(format!(
                "physical name {} → {}",
                self.physical, new.physical
            ));
        }
        if self.persist != new.persist {
            out.push(format!("persist {} → {}", self.persist, new.persist));
        }
        if self.kind == new.kind && self.options != new.options {
            out.push(format!("options {:?} → {:?}", self.options, new.options));
        }
        out
    }
}

/// One group as the diff sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupEntry {
    /// Name, stage, fingerprint and object use.
    pub image: GroupImage,
    /// The configured instance count.
    pub instances: u32,
}

/// One fan-out as the diff sees it (BB-7, spec §11.5): its queues by
/// logical name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FanoutImage {
    /// Name.
    pub name: String,
    /// Source queue.
    pub from: String,
    /// Output queues, each with whether it applies back-pressure.
    pub to: Vec<(String, bool)>,
}

impl FanoutImage {
    /// The images of an application's fan-outs.
    #[must_use]
    pub fn all(app: &App) -> Vec<Self> {
        let name = |id| app.object(id).map_or_else(String::new, |o| o.name.clone());
        app.fanouts
            .iter()
            .map(|f| Self {
                name: f.name.clone(),
                from: name(f.from),
                to: f
                    .to
                    .iter()
                    .map(|id| (name(*id), f.blocking.contains(id)))
                    .collect(),
            })
            .collect()
    }
}

/// A configuration as the diff sees it.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ConfigImage {
    /// The application id, rendered.
    pub app_id: String,
    /// Objects, in creation order.
    pub objects: Vec<ObjectImage>,
    /// Groups.
    pub groups: Vec<GroupEntry>,
    /// Stage names, in start order.
    pub stages: Vec<String>,
    /// Fan-outs.
    pub fanouts: Vec<FanoutImage>,
}

/// What a reload does to a group (C-7a).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GroupChange {
    /// Not in the old configuration: started.
    New,
    /// Not in the new configuration: stopped.
    Removed,
    /// The definition changed: rolling restart, then scaled if the count
    /// changed too.
    Changed {
        /// Old instance count.
        from: u32,
        /// New instance count.
        to: u32,
    },
    /// Only the instance count changed: scaled.
    Scaled {
        /// Old instance count.
        from: u32,
        /// New instance count.
        to: u32,
    },
    /// Nothing changed: not touched.
    Untouched,
}

/// What a reload does to an object (C-7d).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ObjectChange {
    /// Not in the old configuration: created before any group that uses
    /// it starts.
    New,
    /// Not in the new configuration: destroyed once nothing uses it.
    Removed,
    /// Its options, kind, ownership or physical name changed, which
    /// cannot be applied in place. Each text says what changed.
    Changed(Vec<String>),
    /// Nothing changed.
    Untouched,
}

/// The stage part of a diff (C-7e).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct StageDiff {
    /// Stages only in the new configuration.
    pub added: Vec<String>,
    /// Stages only in the old configuration.
    pub removed: Vec<String>,
    /// True if the stages both have are in a different order.
    pub reordered: bool,
    /// Groups both have that are in a different stage.
    pub moved: Vec<String>,
}

impl StageDiff {
    /// True if the stage order and membership are the same.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && !self.reordered && self.moved.is_empty()
    }
}

/// The differences between two configurations.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Diff {
    /// `[app].id`, old and new, if it changed (a reload cannot do that).
    pub app_id: Option<(String, String)>,
    /// Every object of either configuration: the new one's in its order,
    /// then the removed ones.
    pub objects: Vec<(String, ObjectChange)>,
    /// Every group of either configuration, in the same order.
    pub groups: Vec<(String, GroupChange)>,
    /// Stages.
    pub stages: StageDiff,
    /// Fan-outs that were added, removed or changed, in words (spec
    /// §11.5: fan-outs are started once, so a reload cannot do that).
    pub fanouts: Vec<String>,
}

impl Diff {
    /// True if a reload has nothing to do to groups, objects or stages.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.app_id.is_none()
            && self.fanouts.is_empty()
            && self.stages.is_empty()
            && self
                .objects
                .iter()
                .all(|(_, c)| *c == ObjectChange::Untouched)
            && self
                .groups
                .iter()
                .all(|(_, c)| *c == GroupChange::Untouched)
    }

    /// Why the reload must be rejected, if it must (spec §9 step 3): an
    /// existing object changed, the fan-outs did, or the application id
    /// did.
    #[must_use]
    pub fn rejection(&self) -> Option<String> {
        let mut reasons = Vec::new();
        if let Some((old, new)) = &self.app_id {
            reasons.push(format!(
                "[app].id changed ({old} → {new}); a running application keeps its id"
            ));
        }
        for (name, c) in &self.objects {
            if let ObjectChange::Changed(what) = c {
                reasons.push(format!(
                    "object `{name}` changed ({}); it cannot be changed in place, because \
                     recreating it would lose its contents",
                    what.join(", ")
                ));
            }
        }
        if !self.fanouts.is_empty() {
            reasons.push(format!(
                "the fan-outs changed ({}); fan-outs are started once, with the application, \
                 and a reload does not restart them: restart the application to change them",
                self.fanouts.join(", ")
            ));
        }
        if reasons.is_empty() {
            None
        } else {
            Some(reasons.join("; "))
        }
    }

    /// The part of the diff that `reload <group>` applies (C-7b): the
    /// changes of the named groups, and nothing else.
    #[must_use]
    pub fn restrict(&self, groups: &BTreeSet<String>) -> Self {
        Self {
            app_id: None,
            objects: Vec::new(),
            groups: self
                .groups
                .iter()
                .filter(|(n, _)| groups.contains(n))
                .cloned()
                .collect(),
            stages: StageDiff::default(),
            fanouts: Vec::new(),
        }
    }

    /// The change of one group.
    #[must_use]
    pub fn group(&self, name: &str) -> Option<GroupChange> {
        self.groups.iter().find(|(n, _)| n == name).map(|(_, c)| *c)
    }

    /// The names of the objects with this change.
    #[must_use]
    pub fn objects_that_are(&self, change: &ObjectChange) -> Vec<&str> {
        self.objects
            .iter()
            .filter(|(_, c)| c == change)
            .map(|(n, _)| n.as_str())
            .collect()
    }

    /// One line for the log and the reply, e.g.
    /// `groups: 1 new, 1 changed; objects: 1 new, 1 removed`.
    #[must_use]
    pub fn summary(&self) -> String {
        let count = |f: fn(&GroupChange) -> bool| self.groups.iter().filter(|(_, c)| f(c)).count();
        let mut g = Vec::new();
        for (n, what) in [
            (count(|c| *c == GroupChange::New), "new"),
            (count(|c| *c == GroupChange::Removed), "removed"),
            (
                count(|c| matches!(c, GroupChange::Changed { .. })),
                "changed",
            ),
            (count(|c| matches!(c, GroupChange::Scaled { .. })), "scaled"),
        ] {
            if n > 0 {
                g.push(format!("{n} {what}"));
            }
        }
        let mut o = Vec::new();
        for (c, what) in [
            (ObjectChange::New, "new"),
            (ObjectChange::Removed, "removed"),
        ] {
            let n = self.objects_that_are(&c).len();
            if n > 0 {
                o.push(format!("{n} {what}"));
            }
        }
        let mut parts = Vec::new();
        if !g.is_empty() {
            parts.push(format!("groups: {}", g.join(", ")));
        }
        if !o.is_empty() {
            parts.push(format!("objects: {}", o.join(", ")));
        }
        if !self.stages.is_empty() {
            parts.push("stage order updated".to_owned());
        }
        if parts.is_empty() {
            "nothing changed".to_owned()
        } else {
            parts.join("; ")
        }
    }
}

/// Compares two configurations by name.
#[must_use]
pub fn diff(old: &ConfigImage, new: &ConfigImage) -> Diff {
    let mut d = Diff {
        app_id: (old.app_id != new.app_id).then(|| (old.app_id.clone(), new.app_id.clone())),
        ..Diff::default()
    };
    for f in &new.fanouts {
        match old.fanouts.iter().find(|x| x.name == f.name) {
            None => d.fanouts.push(format!("`{}` added", f.name)),
            Some(was) if was != f => d.fanouts.push(format!("`{}` changed", f.name)),
            Some(_) => {}
        }
    }
    for f in &old.fanouts {
        if !new.fanouts.iter().any(|x| x.name == f.name) {
            d.fanouts.push(format!("`{}` removed", f.name));
        }
    }
    for o in &new.objects {
        let change = match old.objects.iter().find(|x| x.name == o.name) {
            None => ObjectChange::New,
            Some(was) => {
                let what = was.differences(o);
                if what.is_empty() {
                    ObjectChange::Untouched
                } else {
                    ObjectChange::Changed(what)
                }
            }
        };
        d.objects.push((o.name.clone(), change));
    }
    for o in &old.objects {
        if !new.objects.iter().any(|x| x.name == o.name) {
            d.objects.push((o.name.clone(), ObjectChange::Removed));
        }
    }
    for g in &new.groups {
        let change = match old.groups.iter().find(|x| x.image.name == g.image.name) {
            None => GroupChange::New,
            Some(was) => {
                let (from, to) = (was.instances, g.instances);
                if was.image.fingerprint != g.image.fingerprint {
                    GroupChange::Changed { from, to }
                } else if from != to {
                    GroupChange::Scaled { from, to }
                } else {
                    GroupChange::Untouched
                }
            }
        };
        if let Some(was) = old.groups.iter().find(|x| x.image.name == g.image.name) {
            if was.image.stage != g.image.stage {
                d.stages.moved.push(g.image.name.clone());
            }
        }
        d.groups.push((g.image.name.clone(), change));
    }
    for g in &old.groups {
        if !new.groups.iter().any(|x| x.image.name == g.image.name) {
            d.groups.push((g.image.name.clone(), GroupChange::Removed));
        }
    }
    d.stages.added = new
        .stages
        .iter()
        .filter(|s| !old.stages.contains(s))
        .cloned()
        .collect();
    d.stages.removed = old
        .stages
        .iter()
        .filter(|s| !new.stages.contains(s))
        .cloned()
        .collect();
    let common_old: Vec<&String> = old
        .stages
        .iter()
        .filter(|s| new.stages.contains(s))
        .collect();
    let common_new: Vec<&String> = new
        .stages
        .iter()
        .filter(|s| old.stages.contains(s))
        .collect();
    d.stages.reordered = common_old != common_new;
    d
}
