//! Built-in variables under the reserved name `pinout` (spec §4.8, NS-6).

use super::Level;
use super::template::RefPath;

/// The reserved root name.
pub const ROOT: &str = "pinout";

/// A built-in variable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Builtin {
    /// `pinout.app_id`
    AppId,
    /// `pinout.pid`
    Pid,
    /// `pinout.host`
    Host,
    /// `pinout.control_q`
    ControlQ,
    /// `pinout.env.NAME`
    Env(String),
    /// `pinout.stage`
    Stage,
    /// `pinout.group`
    Group,
    /// `pinout.instance`
    Instance,
    /// `pinout.instance_pid`
    InstancePid,
}

/// The built-ins and their levels, as in the table of spec §4.8.
/// `pinout.env` stands for `pinout.env.NAME`.
pub const BUILTINS: &[(&str, Level)] = &[
    ("app_id", Level::Global),
    ("pid", Level::Global),
    ("host", Level::Global),
    ("control_q", Level::Global),
    ("env", Level::Global),
    ("stage", Level::Stage),
    ("group", Level::Group),
    ("instance", Level::Instance),
    ("instance_pid", Level::InstanceSpawn),
];

impl Builtin {
    /// Classifies a path whose root is `pinout`.
    pub fn classify(path: &RefPath) -> Result<Self, String> {
        let name = path
            .key(0)
            .ok_or_else(|| "`pinout` is not a value; use e.g. ${pinout.app_id}".to_owned())?;
        let b = match name {
            "app_id" => Self::AppId,
            "pid" => Self::Pid,
            "host" => Self::Host,
            "control_q" => Self::ControlQ,
            "stage" => Self::Stage,
            "group" => Self::Group,
            "instance" => Self::Instance,
            "instance_pid" => Self::InstancePid,
            "env" => {
                let var = path
                    .key(1)
                    .ok_or_else(|| "expected ${pinout.env.NAME}".to_owned())?;
                if path.steps.len() > 2 {
                    return Err(format!("`{path}` has too many parts"));
                }
                return Ok(Self::Env(var.to_owned()));
            }
            other => return Err(format!("unknown built-in `pinout.{other}`")),
        };
        if path.steps.len() > 1 {
            return Err(format!("`{path}`: `pinout.{name}` has no parts"));
        }
        Ok(b)
    }

    /// The level of the built-in (spec §4.8). `control_q` is global here;
    /// see [`mod@crate::validate`] for groups with their own control queue.
    #[must_use]
    pub const fn level(&self) -> Level {
        match self {
            Self::AppId | Self::Pid | Self::Host | Self::ControlQ | Self::Env(_) => Level::Global,
            Self::Stage => Level::Stage,
            Self::Group => Level::Group,
            Self::Instance => Level::Instance,
            Self::InstancePid => Level::InstanceSpawn,
        }
    }
}
