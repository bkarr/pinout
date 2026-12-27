//! pinout: a breadboard for processes.

mod board;
mod check;
mod clean;
mod cli;
mod control;
mod ctl;
mod discover;
mod emergency;
mod exec;
mod exit;
mod host;
mod http;
mod httpreq;
mod mapcli;
mod mcp;
mod objects;
mod observe;
mod os;
mod run;
mod task;
mod tee;
#[cfg(test)]
mod testutil;

use std::io::Write as _;

use clap::Parser;
use clap::error::ErrorKind;

use crate::cli::{Cli, Command};
use crate::exit::ExitCode;

fn main() -> std::process::ExitCode {
    // A write to a closed pipe is an error to handle, not a signal
    // (spec §8.7).
    os::sys::ignore_sigpipe();
    run::install_panic_hook();
    // Step 1 of spec §6.2. Until objects exist a panic has nothing to
    // clean up after; later ones are caught where they happen (§15.2).
    // Whatever gets this far is an internal error: exit 2.
    match std::panic::catch_unwind(real_main) {
        Ok(code) => code.into(),
        Err(_) => ExitCode::Runtime.into(),
    }
}

fn real_main() -> ExitCode {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            let _ = e.print();
            return match e.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => ExitCode::Ok,
                _ => ExitCode::Usage,
            };
        }
    };
    dispatch(&cli)
}

/// True for the subcommands of priority P2 (spec §14.1). A build without
/// the `p2` feature has them in its `--help`, and refuses them.
const fn is_p2(command: &Command) -> bool {
    matches!(
        command,
        Command::Status { .. }
            | Command::Describe { .. }
            | Command::Schema { .. }
            | Command::Map { .. }
            | Command::Mcp { .. }
            | Command::Tee { .. }
    )
}

/// Maps every outcome to its exit code in one place (spec §15.1).
fn dispatch(cli: &Cli) -> ExitCode {
    if !cfg!(feature = "p2") && is_p2(&cli.command) {
        eprintln!(
            "pinout {}: not available: this pinout was built without the P2 features",
            cli.command.name()
        );
        return ExitCode::Usage;
    }
    match &cli.command {
        Command::Run(args) => run::run(args),
        Command::Ctl(args) => ctl::run(
            args,
            &mut std::io::stdout().lock(),
            &mut std::io::stderr().lock(),
        ),
        Command::Check(args) => {
            let out = check::run(args, &host::RealHost::default());
            let _ = std::io::stderr().write_all(out.stderr.as_bytes());
            let _ = std::io::stdout().write_all(out.stdout.as_bytes());
            out.exit
        }
        Command::List { json } => list(*json),
        Command::Clean { target, force } => clean::run(
            target,
            *force,
            &mut std::io::stdout().lock(),
            &mut std::io::stderr().lock(),
        ),
        Command::Status { target, json } => ctl::document(
            "status",
            target,
            false,
            *json,
            &mut std::io::stdout().lock(),
            &mut std::io::stderr().lock(),
        ),
        Command::Describe {
            target,
            json,
            history,
        } => ctl::document(
            "describe",
            target,
            *history,
            *json,
            &mut std::io::stdout().lock(),
            &mut std::io::stderr().lock(),
        ),
        Command::Schema { of } => {
            use pinout_core::docschema::{Document, json_schema, list_schema};
            let schema = match of {
                cli::SchemaOf::Config => pinout_core::schema::json_schema(),
                cli::SchemaOf::Status => json_schema(Document::Status, false),
                cli::SchemaOf::Describe => json_schema(Document::Describe, false),
                cli::SchemaOf::List => list_schema(false),
            };
            let text = serde_json::to_string_pretty(&schema).unwrap_or_default();
            let _ = writeln!(std::io::stdout(), "{text}");
            ExitCode::Ok
        }
        Command::Map {
            target,
            object,
            op,
            args,
            json,
            no_guard,
            stdin,
            file,
        } => mapcli::run(
            &mapcli::MapArgs {
                target: target.clone(),
                object: object.clone(),
                op: op.clone(),
                args: args.clone(),
                json: *json,
                no_guard: *no_guard,
                stdin: *stdin,
                file: file.clone(),
            },
            &mut std::io::stdout().lock(),
            &mut std::io::stderr().lock(),
        ),
        Command::Tee {
            from,
            to,
            copy,
            drain,
            fence,
        } => tee::main(from, to, copy, drain.as_deref(), fence.as_deref()),
        Command::Mcp { target } => mcp::run(target, &mut std::io::stderr().lock()),
    }
}

/// `pinout list [--json]` (spec §14.2, CLI-1c).
fn list(json: bool) -> ExitCode {
    let roots = discover::Roots::default();
    match discover::scan(&roots, false) {
        Ok(instances) => {
            let text = if json {
                discover::list_json(&instances)
            } else {
                discover::list_text(&instances)
            };
            let _ = std::io::stdout().write_all(text.as_bytes());
            ExitCode::Ok
        }
        Err(e) => {
            eprintln!("pinout list: cannot scan {}: {e}", roots.shm.display());
            ExitCode::Runtime
        }
    }
}
