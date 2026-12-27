//! Command-line definition (spec §14.1).

use std::sync::LazyLock;

use clap::{Args, Parser, Subcommand};

/// What `--version` prints after the name: pinout's version and the
/// libshr version this binary was built against and links (NF-2a).
pub static VERSION: LazyLock<String> = LazyLock::new(|| {
    format!(
        "{} (libshr {})",
        env!("CARGO_PKG_VERSION"),
        shr::LIBSHR_VERSION
    )
});

/// A breadboard for processes: starts, supervises and wires up process
/// groups over shared-memory queues and maps.
#[derive(Debug, Parser)]
#[command(name = "pinout", version = VERSION.as_str(), about, propagate_version = true)]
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
    /// Remove what a dead application instance left behind: its
    /// processes, its shared objects and its manifest.
    #[command(after_help = "\
Exit status: 0 if everything was removed, or there was nothing to remove;
2 if the instance is running and --force was not given, or something could
not be removed; 4 if the target is ambiguous.")]
    Clean {
        /// `<app_id>` or `<app_id>:<pid>`.
        target: String,
        /// If the instance is still running, kill it first.
        #[arg(long)]
        force: bool,
    },
    /// Show the status of a running application.
    #[command(after_help = "\
Exit status: 0 on success; 4 if the target was not found or is ambiguous;
5 if the application refused; 2 if no answer came in time.")]
    Status {
        /// `<app_id>` or `<app_id>:<pid>`.
        target: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
    },
    /// Describe a running application: groups, objects and wiring.
    #[command(after_help = "\
Exit status: 0 on success; 4 if the target was not found or is ambiguous;
5 if the application refused; 2 if no answer came in time.")]
    Describe {
        /// `<app_id>` or `<app_id>:<pid>`.
        target: String,
        /// Print JSON.
        #[arg(long)]
        json: bool,
        /// Include the recent samples of each object's metrics.
        #[arg(long)]
        history: bool,
    },
    /// Print a JSON Schema: of the config format, or of the status,
    /// describe or list document.
    #[command(after_help = "\
The document schemas accept members they do not list: a later release of
format version 1 may add members, but never removes or changes one.")]
    Schema {
        /// What the schema is of.
        #[arg(value_enum, value_name = "KIND", default_value_t = SchemaOf::Config)]
        of: SchemaOf,
    },
    /// Read or change a shared map of a running application.
    #[command(after_help = "\
Operations:
  get    <key>                    print the value (a vector: one field per line)
  add    <key> <value…>           add a key that is not there
  put    <key> <value…>           set a key
  update <key> <token> <value…>   set a key if its token still matches
  delete <key> [<token>]          remove a key (with a token: if it still matches)
  dump   [<prefix>]               print every entry: key<TAB>value

One value is written as a string, several as a vector of strings; --stdin
and --file write the bytes read as one string. get, add, put and update
print the entry's token on stderr (with --json: in the document).

Inside an instance of the target application the group's map access
applies (control.maps, or reads and writes); --no-guard lifts it.

Exit status: 0 on success; 4 if the target or the map was not found; 5 if
the key is missing (get, update, delete), exists (add), the token no longer
matches (update, delete; the current token is printed), or access is denied.")]
    Map {
        /// `<app_id>` or `<app_id>:<pid>`.
        target: String,
        /// Logical name of the map.
        object: String,
        /// The operation: get, add, put, update, delete, dump.
        op: String,
        /// Arguments of the operation.
        args: Vec<String>,
        /// Print JSON.
        #[arg(long)]
        json: bool,
        /// Do not apply the group's map access.
        #[arg(long)]
        no_guard: bool,
        /// Read the value from standard input.
        #[arg(long, conflicts_with = "file")]
        stdin: bool,
        /// Read the value from a file.
        #[arg(long)]
        file: Option<String>,
    },
    /// Copy items from one queue to others (internal: pinout runs it for
    /// taps and fan-outs).
    #[command(
        hide = true,
        after_help = "\
Queues are given by their physical names; at least one --to or --copy is
needed. Reports go to standard output, one per line: `drops <queue>=<n> ...`
(at most once a second, when a count changed) and `idle` (nothing in hand
and the source empty) and `fence`. SIGTERM ends it once the item in hand has been
forwarded.

Exit status: 0 after SIGTERM; 2 if a queue cannot be opened or read; 64 for
a usage error."
    )]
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
        /// After SIGTERM, forward what is left in the source for at most
        /// this long.
        #[arg(long)]
        drain: Option<String>,
        /// An item with this text is not forwarded; `fence` is reported
        /// instead, once everything before it has been forwarded.
        #[arg(long)]
        fence: Option<String>,
    },
    /// Serve the Model Context Protocol on stdin and stdout: tools to read
    /// and change the maps of a running application, to watch it and to
    /// control it.
    Mcp {
        /// `<app_id>` or `<app_id>:<pid>`.
        target: String,
    },
}

/// What `pinout schema` prints the schema of.
#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum SchemaOf {
    /// The config format.
    Config,
    /// The status document (`pinout status --json`).
    Status,
    /// The describe document (`pinout describe --json`).
    Describe,
    /// The list of instances (`pinout list --json`).
    List,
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
            Self::Schema { .. } => "schema",
            Self::Map { .. } => "map",
            Self::Tee { .. } => "tee",
            Self::Mcp { .. } => "mcp",
        }
    }
}

/// `pinout run`.
#[derive(Debug, Args)]
#[command(after_help = "\
Exit status: 0 after a clean shutdown; 1 if the config is not valid (nothing
was started); 2 after a runtime failure (startup aborted, a critical group
failed, or a shutdown forced by a second signal); 3 if an object to be
created already exists, or another instance holds the lock of [app.lock].

SIGTERM or SIGINT shuts the application down in order; a second one kills
what is left.")]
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
#[command(after_help = "\
Diagnostics go to standard error, the --show document to standard output.

Exit status: 0 if the config has no errors (with --strict: and no warnings);
1 otherwise.")]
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
    /// Check the config with this overlay merged in, as `reload
    /// overlay=<file>` would apply it.
    #[arg(long, value_name = "FILE")]
    pub overlay: Option<String>,
}

/// `pinout ctl`.
#[derive(Debug, Args)]
#[command(after_help = "\
Examples:
  pinout ctl demo restart server
  pinout ctl demo restart server#2
  pinout ctl demo:4242 shutdown --no-wait

Commands:
  shutdown                              shut down in order
  abort [reason...]                     shut down in order, as a failure
  stop <selector>                       stop instances; they stay stopped
  start <selector>                      start stopped, exited or failed instances
  start <group> <count> [name=value...] add and start new instances
  restart <selector>                    restart, a whole group in batches
  scale <group> <n>                     set the number of instances
  reload [<group>]                      read the config again and apply it
  reload overlay=<file> | no-overlay    apply or remove an overlay
  status | describe [history]           print the document as JSON (as text:
                                        `pinout status`, `pinout describe`)
  loglevel <level> [<group>]            change the log level
  set <instances> name=value...         change settings of managed instances
  tap <object> [unordered]              observe a queue through a copy queue
  untap <object> [unordered]            end a queue tap
  tap-output <selector>                 copy output lines to a queue
  untap-output <tap id>                 end an output tap
  snapshot <object> [path]              write a snapshot of a map
  approve <id> | deny <id>              run or drop a command held for approval

A selector is `*` (every group but the tool groups), `<group>`,
`<group>#<index>`, `<group> <pid>` or `<group> <name>=<value>`; quote `*`
in a shell. For `set`, every name=value is a setting, so its instances are
`*`, `<group>`, `<group>#<index>` or `<group> <pid>`.

Exit status: 0 if the command was carried out (with --no-wait: delivered);
4 if the target was not found or is ambiguous; 5 if the command was delivered
and then refused or failed; 2 if no answer came in time; 64 for a command
that is not understood.")]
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
    /// How long to wait for the outcome, e.g. `90s`. The default is 10
    /// minutes for `restart` and `reload`, 30 seconds for the rest.
    #[arg(long)]
    pub timeout: Option<String>,
}
