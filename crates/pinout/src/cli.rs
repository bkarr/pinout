//! Command-line definition (spec §14.1).

use clap::{Args, Parser, Subcommand};

/// A breadboard for processes: starts, supervises and wires up process
/// groups over shared-memory queues and maps.
#[derive(Debug, Parser)]
#[command(name = "pinout", version, about, propagate_version = true)]
pub struct Cli {
    /// What to do.
    #[command(subcommand)]
    pub command: Command,
}

/// The subcommands.
#[derive(Debug, Subcommand)]
pub enum Command {
    /// Run an application until it is shut down.
    Run(RunArgs),
    /// Validate a config without running anything.
    Check(CheckArgs),
    /// Send a control command to a running application.
    Ctl(CtlArgs),
    /// List running application instances.
    List {
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Remove what a dead application instance left behind.
    Clean {
        /// `<app_id>` or `<app_id>:<pid>`.
        target: String,
        /// Clean even if the instance looks alive.
        #[arg(long)]
        force: bool,
    },
    /// Show the status of a running application.
    Status {
        /// `<app_id>` or `<app_id>:<pid>`.
        target: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Describe a running application: groups, objects and wiring.
    Describe {
        /// `<app_id>` or `<app_id>:<pid>`.
        target: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
        /// Include metric history.
        #[arg(long)]
        history: bool,
    },
    /// Print the JSON Schema of the config format.
    Schema,
    /// Read or change a shared map of a running application.
    Map {
        /// `<app_id>` or `<app_id>:<pid>`.
        target: String,
        /// Logical name of the map.
        object: String,
        /// The operation: get, put, add, update, remove, count, dump.
        op: String,
        /// Arguments of the operation.
        args: Vec<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Copy items from one queue to others (internal).
    #[command(hide = true)]
    Tee {
        /// Source queue (physical name).
        #[arg(long)]
        from: String,
        /// Output that applies back-pressure.
        #[arg(long)]
        to: Vec<String>,
        /// Output that drops items when full.
        #[arg(long)]
        copy: Vec<String>,
    },
    /// Serve the Model Context Protocol for a running application.
    Mcp {
        /// `<app_id>` or `<app_id>:<pid>`.
        target: String,
    },
}

impl Command {
    /// The subcommand's name.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        match self {
            Self::Run(_) => "run",
            Self::Check(_) => "check",
            Self::Ctl(_) => "ctl",
            Self::List { .. } => "list",
            Self::Clean { .. } => "clean",
            Self::Status { .. } => "status",
            Self::Describe { .. } => "describe",
            Self::Schema => "schema",
            Self::Map { .. } => "map",
            Self::Tee { .. } => "tee",
            Self::Mcp { .. } => "mcp",
        }
    }
}

/// `pinout run`.
#[derive(Debug, Args)]
pub struct RunArgs {
    /// The config file.
    pub config: String,
    /// Variable files and `name=value` pairs, in any order; later wins.
    pub vars: Vec<String>,
    /// Detach from the terminal.
    #[arg(long)]
    pub daemon: bool,
    /// Clean up after a dead instance of the same application first.
    #[arg(long)]
    pub clean_stale: bool,
}

/// `pinout check`.
#[derive(Debug, Args)]
pub struct CheckArgs {
    /// The config file.
    pub config: String,
    /// Variable files and `name=value` pairs, in any order; later wins.
    pub vars: Vec<String>,
    /// Run shell variables, to check the values that depend on them.
    #[arg(long)]
    pub run_shell: bool,
    /// Also run each startup instance's pre-check and report the results.
    #[arg(long)]
    pub preflight: bool,
    /// Print the resolved application, with secrets redacted.
    #[arg(long)]
    pub show: bool,
    /// Treat warnings as errors.
    #[arg(long)]
    pub strict: bool,
}

/// `pinout ctl`.
#[derive(Debug, Args)]
pub struct CtlArgs {
    /// `<app_id>` or `<app_id>:<pid>`.
    pub target: String,
    /// The control command.
    pub command: String,
    /// Its arguments.
    pub args: Vec<String>,
    /// Do not wait for the outcome.
    #[arg(long)]
    pub no_wait: bool,
    /// How long to wait for the outcome, e.g. `30s`.
    #[arg(long)]
    pub timeout: Option<String>,
}
