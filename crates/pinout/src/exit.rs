//! Exit codes (spec §15.1, CLI-3).

/// Every way pinout can exit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExitCode {
    /// Success; for `run`, a clean shutdown.
    Ok,
    /// Configuration or validation error; nothing started.
    Config,
    /// Runtime failure.
    Runtime,
    /// Conflict: lock held, or an object to be created already exists.
    Conflict,
    /// Target not found or ambiguous.
    Target,
    /// Control command delivered but failed.
    Command,
    /// Usage error.
    Usage,
}

impl ExitCode {
    /// The process exit status.
    #[must_use]
    pub const fn code(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Config => 1,
            Self::Runtime => 2,
            Self::Conflict => 3,
            Self::Target => 4,
            Self::Command => 5,
            Self::Usage => 64,
        }
    }
}

impl From<ExitCode> for std::process::ExitCode {
    fn from(c: ExitCode) -> Self {
        Self::from(c.code())
    }
}
