//! The access guard of `pinout map` (spec §11.3, BB-3a). It guards
//! against mistakes, such as an agent writing the wrong map; it is not a
//! security boundary (BB-10).

use crate::model::{App, MapAccess};

/// One `pinout map` operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MapOp {
    /// `get`
    Get,
    /// `dump`
    Dump,
    /// `add`
    Add,
    /// `put`
    Put,
    /// `update`
    Update,
    /// `delete`
    Delete,
}

impl MapOp {
    /// True for the operations that change the map.
    #[must_use]
    pub const fn writes(self) -> bool {
        !matches!(self, Self::Get | Self::Dump)
    }
}

/// A group's access to maps, as far as the guard needs it. The runtime
/// records it in the manifest; [`GroupAccess::of`] derives it from the
/// config.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct GroupAccess {
    /// Group name.
    pub group: String,
    /// `control.maps`: explicit access per map (logical name).
    pub explicit: Vec<(String, MapAccess)>,
    /// Maps in the group's `reads`.
    pub reads: Vec<String>,
    /// Maps in the group's `writes`.
    pub writes: Vec<String>,
    /// Maps in the group's `read_only` (BB-11): never written, whatever
    /// else says so.
    pub read_only: Vec<String>,
}

impl GroupAccess {
    /// A group's access, from its definition.
    #[must_use]
    pub fn of(app: &App, group: &str) -> Option<Self> {
        let g = app.group_by_name(group)?;
        let name = |id: &crate::model::ObjectId| app.object(*id).map(|o| o.name.clone());
        Some(Self {
            group: g.name.clone(),
            explicit: g
                .control
                .iter()
                .flat_map(|c| c.maps.iter())
                .filter_map(|(id, a)| Some((name(id)?, *a)))
                .collect(),
            reads: g.reads.iter().filter_map(name).collect(),
            writes: g.writes.iter().filter_map(name).collect(),
            read_only: g.read_only.iter().filter_map(name).collect(),
        })
    }

    /// What the group may do to a map: (read, write).
    #[must_use]
    pub fn on(&self, map: &str) -> (bool, bool) {
        let (read, write) = match self.explicit.iter().find(|(m, _)| m == map) {
            Some((_, a)) => (true, *a == MapAccess::ReadWrite),
            None => (
                self.reads.iter().any(|m| m == map),
                self.writes.iter().any(|m| m == map),
            ),
        };
        (read, write && !self.read_only.iter().any(|m| m == map))
    }
}

/// A refused operation. Its text is the message of spec §11.3; the CLI
/// exits 5.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("access denied: group {group} has {has} on {map}")]
pub struct Denied {
    /// The group.
    pub group: String,
    /// The map.
    pub map: String,
    /// What it has: `r`, `w` or `no access`.
    pub has: &'static str,
}

/// True if the guard applies: the caller runs inside an instance of the
/// target application (its `PINOUT_INSTANCE` is the target's
/// `<app_id>_<pid>`) and `--no-guard` was not given.
#[must_use]
pub fn applies(env_instance: Option<&str>, target_instance: &str, no_guard: bool) -> bool {
    !no_guard && env_instance == Some(target_instance)
}

/// The guard's decision for one operation by a group's instance.
pub fn check(access: &GroupAccess, map: &str, op: MapOp) -> Result<(), Denied> {
    let (r, w) = access.on(map);
    let allowed = if op.writes() { w } else { r };
    if allowed {
        return Ok(());
    }
    Err(Denied {
        group: access.group.clone(),
        map: map.to_owned(),
        has: match (r, w) {
            (true, _) => "r",
            (false, true) => "w",
            (false, false) => "no access",
        },
    })
}
