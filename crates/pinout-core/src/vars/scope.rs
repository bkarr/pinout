//! Scopes and their pin tables (spec §4.1, §4.4).

use std::collections::HashMap;

use indexmap::IndexMap;

use super::Level;
use super::value::Tagged;
use crate::model::{App, DefSite, GroupId, StageId};

/// Index of a scope in [`Scopes`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ScopeId(u32);

/// What a scope belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScopeKind {
    /// The global scope.
    Global,
    /// A stage.
    Stage(StageId),
    /// A group.
    Group(GroupId),
    /// One slot of a group.
    Instance {
        /// The group.
        group: GroupId,
        /// Slot index, never reused within the group.
        index: u32,
    },
}

impl ScopeKind {
    /// The level of values pinned in a scope of this kind.
    #[must_use]
    pub const fn level(self) -> Level {
        match self {
            Self::Global => Level::Global,
            Self::Stage(_) => Level::Stage,
            Self::Group(_) => Level::Group,
            Self::Instance { .. } => Level::Instance,
        }
    }

    /// The definition site of this scope, if it can hold definitions.
    #[must_use]
    pub const fn site(self) -> Option<DefSite> {
        match self {
            Self::Global => Some(DefSite::Global),
            Self::Stage(s) => Some(DefSite::Stage(s)),
            Self::Group(g) => Some(DefSite::Group(g)),
            Self::Instance { .. } => None,
        }
    }
}

/// Key of a pin: the defining site and the name.
pub type PinKey = (DefSite, String);

#[derive(Debug, Clone)]
pub(crate) struct ScopeNode {
    pub(crate) kind: ScopeKind,
    pub(crate) parent: Option<ScopeId>,
    pub(crate) pins: HashMap<PinKey, Tagged>,
    /// Values that exist per launch; cleared when the pid changes.
    pub(crate) spawn_pins: HashMap<PinKey, Tagged>,
    pub(crate) failed: Vec<PinKey>,
    pub(crate) overrides: IndexMap<String, Tagged>,
    pub(crate) pid: Option<u32>,
}

/// The scope tree of one application instance: one global scope, one per
/// stage, one per group, and one per slot.
#[derive(Debug, Clone)]
pub struct Scopes {
    nodes: Vec<Option<ScopeNode>>,
    free: Vec<u32>,
    stages: Vec<ScopeId>,
    groups: Vec<ScopeId>,
}

impl Scopes {
    /// Builds the global, stage and group scopes of an application. A tool
    /// group's scope sits directly under the global scope.
    #[must_use]
    pub fn new(app: &App) -> Self {
        let mut s = Self {
            nodes: Vec::new(),
            free: Vec::new(),
            stages: Vec::new(),
            groups: Vec::new(),
        };
        let global = s.insert(ScopeKind::Global, None);
        for stage in &app.stages {
            let id = s.insert(ScopeKind::Stage(stage.id), Some(global));
            s.stages.push(id);
        }
        for group in &app.groups {
            let parent = group
                .stage
                .and_then(|st| usize::try_from(st.0).ok())
                .and_then(|i| s.stages.get(i).copied())
                .unwrap_or(global);
            let id = s.insert(ScopeKind::Group(group.id), Some(parent));
            s.groups.push(id);
        }
        s
    }

    fn insert(&mut self, kind: ScopeKind, parent: Option<ScopeId>) -> ScopeId {
        let node = ScopeNode {
            kind,
            parent,
            pins: HashMap::new(),
            spawn_pins: HashMap::new(),
            failed: Vec::new(),
            overrides: IndexMap::new(),
            pid: None,
        };
        if let Some(i) = self.free.pop() {
            if let Some(slot) = usize::try_from(i).ok().and_then(|u| self.nodes.get_mut(u)) {
                *slot = Some(node);
                return ScopeId(i);
            }
        }
        let i = u32::try_from(self.nodes.len()).unwrap_or(u32::MAX);
        self.nodes.push(Some(node));
        ScopeId(i)
    }

    pub(crate) fn node(&self, id: ScopeId) -> Option<&ScopeNode> {
        self.nodes.get(usize::try_from(id.0).ok()?)?.as_ref()
    }

    pub(crate) fn node_mut(&mut self, id: ScopeId) -> Option<&mut ScopeNode> {
        self.nodes.get_mut(usize::try_from(id.0).ok()?)?.as_mut()
    }

    /// The global scope.
    #[must_use]
    pub const fn global(&self) -> ScopeId {
        ScopeId(0)
    }

    /// A stage's scope.
    #[must_use]
    pub fn stage(&self, id: StageId) -> Option<ScopeId> {
        self.stages.get(usize::try_from(id.0).ok()?).copied()
    }

    /// A group's scope.
    #[must_use]
    pub fn group(&self, id: GroupId) -> Option<ScopeId> {
        self.groups.get(usize::try_from(id.0).ok()?).copied()
    }

    /// Creates the instance scope of a new slot, with the overrides of
    /// `start … name=value` (P-16). The scope lives as long as the slot,
    /// so a restart keeps every pinned value (P-9c).
    pub fn add_instance(
        &mut self,
        group: GroupId,
        index: u32,
        overrides: IndexMap<String, Tagged>,
    ) -> Option<ScopeId> {
        let parent = self.group(group)?;
        let id = self.insert(ScopeKind::Instance { group, index }, Some(parent));
        if let Some(n) = self.node_mut(id) {
            n.overrides = overrides;
        }
        Some(id)
    }

    /// Deletes a slot's scope (S-9). Its pinned values are gone; counters
    /// do not hand them out again.
    pub fn remove_instance(&mut self, id: ScopeId) {
        let is_instance = self
            .node(id)
            .is_some_and(|n| matches!(n.kind, ScopeKind::Instance { .. }));
        if is_instance {
            if let Some(slot) = usize::try_from(id.0)
                .ok()
                .and_then(|u| self.nodes.get_mut(u))
            {
                *slot = None;
                self.free.push(id.0);
            }
        }
    }

    /// Binds (or, with `None`, unbinds) `pinout.instance_pid` for a slot.
    /// Values that depend on the pid are dropped, so each launch
    /// evaluates them afresh; every other pin is kept.
    pub fn bind_pid(&mut self, id: ScopeId, pid: Option<u32>) {
        if let Some(n) = self.node_mut(id) {
            n.pid = pid;
            n.spawn_pins.clear();
        }
    }

    /// What a scope belongs to.
    #[must_use]
    pub fn kind(&self, id: ScopeId) -> Option<ScopeKind> {
        self.node(id).map(|n| n.kind)
    }

    /// The scope and its ancestors, innermost first.
    #[must_use]
    pub fn chain(&self, at: ScopeId) -> Vec<(ScopeId, ScopeKind)> {
        let mut out = Vec::with_capacity(4);
        let mut cur = Some(at);
        while let Some(id) = cur {
            let Some(n) = self.node(id) else { break };
            out.push((id, n.kind));
            cur = n.parent;
            if out.len() > 8 {
                break;
            }
        }
        out
    }

    /// The values pinned in a scope: defining site, name, value. This is
    /// what status shows as a slot's pinned variables (O-5).
    pub fn pins(&self, id: ScopeId) -> impl Iterator<Item = (DefSite, &str, &Tagged)> {
        self.node(id).into_iter().flat_map(|n| {
            n.pins
                .iter()
                .map(|((site, name), v)| (*site, name.as_str(), v))
        })
    }

    /// A slot's overrides.
    pub fn overrides(&self, id: ScopeId) -> impl Iterator<Item = (&str, &Tagged)> {
        self.node(id)
            .into_iter()
            .flat_map(|n| n.overrides.iter().map(|(k, v)| (k.as_str(), v)))
    }

    /// A copy holding only `at` and its ancestors, for a task that renders
    /// templates away from the supervisor. Ids stay valid in the copy.
    #[must_use]
    pub fn chain_copy(&self, at: ScopeId) -> Self {
        let keep: Vec<u32> = self.chain(at).iter().map(|(id, _)| id.0).collect();
        let nodes = self
            .nodes
            .iter()
            .enumerate()
            .map(|(i, n)| {
                let i = u32::try_from(i).unwrap_or(u32::MAX);
                if keep.contains(&i) { n.clone() } else { None }
            })
            .collect();
        Self {
            nodes,
            free: Vec::new(),
            stages: self.stages.clone(),
            groups: self.groups.clone(),
        }
    }

    /// Takes over the node `id` of `from`: a copy made with
    /// [`Scopes::chain_copy`] in which a task has pinned values. The
    /// ancestors are left alone; they are pinned before any copy is made.
    pub fn adopt(&mut self, id: ScopeId, from: &Self) {
        let Some(node) = from.node(id) else { return };
        if let Some(mine) = self.node_mut(id) {
            if mine.kind == node.kind {
                *mine = node.clone();
            }
        }
    }

    /// Moves a slot's scope from `old` into this tree, under the scope of
    /// `group` (a reload installed a new definition, C-7c). The slot keeps
    /// its overrides, its pid, and every pinned value for which `keep`
    /// gives the key it has in this tree; the others are evaluated again
    /// at the next launch.
    pub fn migrate_instance(
        &mut self,
        group: GroupId,
        index: u32,
        old: &Self,
        old_id: ScopeId,
        keep: impl Fn(&PinKey) -> Option<PinKey>,
    ) -> Option<ScopeId> {
        let from = old.node(old_id)?;
        let id = self.add_instance(group, index, from.overrides.clone())?;
        let pins: HashMap<PinKey, Tagged> = from
            .pins
            .iter()
            .filter_map(|(k, v)| Some((keep(k)?, v.clone())))
            .collect();
        if let Some(n) = self.node_mut(id) {
            n.pins = pins;
            n.pid = from.pid;
        }
        Some(id)
    }

    /// Number of live scopes.
    #[must_use]
    pub fn len(&self) -> usize {
        self.nodes.iter().filter(|n| n.is_some()).count()
    }

    /// True if there is no scope (never the case after [`Scopes::new`]).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}
