//! pinout: a breadboard for processes.

mod check;
#[allow(dead_code, reason = "as `os`")]
mod clean;
mod cli;
#[allow(dead_code, reason = "as `os`")]
mod discover;
#[allow(dead_code, reason = "as `os`")]
mod emergency;
mod exit;
#[allow(dead_code, reason = "as `os`")]
mod host;
#[allow(dead_code, reason = "as `os`")]
mod objects;
#[allow(dead_code, reason = "as `os`")]
mod observe;
#[allow(
    dead_code,
    reason = "runtime building blocks; the supervisor loop that uses them all is wired next"
)]
mod os;
#[allow(dead_code, reason = "as `os`")]
mod task;
#[cfg(test)]
mod testutil;

use std::io::Write as _;

use clap::Parser;
use clap::error::ErrorKind;

use crate::cli::{Cli, Command};
use crate::exit::ExitCode;

fn main() -> std::process::ExitCode {
    let cli = match Cli::try_parse() {
        Ok(c) => c,
        Err(e) => {
            let _ = e.print();
            return match e.kind() {
                ErrorKind::DisplayHelp | ErrorKind::DisplayVersion => ExitCode::Ok,
                _ => ExitCode::Usage,
            }
            .into();
        }
    };
    dispatch(&cli).into()
}

/// Maps every outcome to its exit code in one place (spec §15.1).
fn dispatch(cli: &Cli) -> ExitCode {
    match &cli.command {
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
        other => {
            eprintln!("pinout {}: not implemented yet", other.name());
            ExitCode::Usage
        }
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
