//! Variables (spec §4): values, templates, expressions, scopes, levels,
//! evaluation with pinning, counters and cycles, built-ins and secrets.

pub mod builtins;
pub mod draws;
pub mod eval;
pub mod expr;
pub mod scope;
pub mod secret;
pub mod template;
pub mod value;

/// The evaluation level of a variable (NS-7b). Later variants are more
/// specific.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Level {
    /// Once per application instance.
    Global,
    /// Once per stage.
    Stage,
    /// Once per group.
    Group,
    /// Once per process instance (slot).
    Instance,
    /// Once per launch: exists only after the process has been spawned
    /// (NS-6a).
    InstanceSpawn,
}

impl Level {
    /// The config spelling.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Global => "global",
            Self::Stage => "stage",
            Self::Group => "group",
            Self::Instance => "instance",
            Self::InstanceSpawn => "instance (after spawn)",
        }
    }

    /// Parses a `per` value.
    #[must_use]
    pub fn parse_per(s: &str) -> Option<Self> {
        match s {
            "global" => Some(Self::Global),
            "stage" => Some(Self::Stage),
            "group" => Some(Self::Group),
            "instance" => Some(Self::Instance),
            _ => None,
        }
    }

    /// The level of the scope that holds pins of this level.
    #[must_use]
    pub const fn scope_level(self) -> Self {
        match self {
            Self::InstanceSpawn => Self::Instance,
            other => other,
        }
    }
}
