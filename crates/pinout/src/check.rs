//! `pinout check` (spec §14.3, CLI-2).

use std::fmt::Write as _;

use pinout_core::diag::Severity;
use pinout_core::host::Host;
use pinout_core::model::{App, InheritEnv};
use pinout_core::plan::LaunchPlan;
use pinout_core::validate::{Outcome, Resolved};
use pinout_core::{Input, Options, validate};

use crate::cli::CheckArgs;
use crate::exit::ExitCode;

/// What `check` produced: text for stdout, text for stderr, and the exit
/// code.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CheckOutput {
    /// The `--show` document, if asked for.
    pub stdout: String,
    /// Diagnostics and the summary line.
    pub stderr: String,
    /// Exit code (CLI-2d).
    pub exit: ExitCode,
}

/// Runs `check` against a host.
pub fn run(args: &CheckArgs, host: &dyn Host) -> CheckOutput {
    let text = match host.read_file(&args.config) {
        Ok(t) => t,
        Err(e) => {
            return CheckOutput {
                stdout: String::new(),
                stderr: format!("{}: cannot read config: {e}\n", args.config),
                exit: ExitCode::Config,
            };
        }
    };
    let input = Input {
        config_name: &args.config,
        config_text: &text,
        cli_vars: &args.vars,
        options: Options {
            run_shell: args.run_shell,
            check_owned: false,
        },
    };
    let outcome = validate(&input, host);
    report(&outcome, args)
}

fn report(outcome: &Outcome, args: &CheckArgs) -> CheckOutput {
    let scrub = |s: String| match &outcome.resolved {
        Some(r) => r.secrets.scrub(&s),
        None => s,
    };
    let mut stderr = scrub(outcome.diags.render_plain(&outcome.sources));
    let errors = outcome.diags.error_count();
    let warnings = outcome.diags.warning_count();
    let failed = errors > 0 || (args.strict && warnings > 0);
    let verdict = if failed { "failed" } else { "ok" };
    let _ = writeln!(
        stderr,
        "{}: {verdict}: {errors} error(s), {warnings} warning(s)",
        args.config
    );
    if args.preflight {
        stderr.push_str("--preflight is not implemented yet; pre-checks were not run\n");
    }
    debug_assert!(
        outcome
            .diags
            .all()
            .iter()
            .all(|d| d.severity == Severity::Error || d.severity == Severity::Warning)
    );
    let mut stdout = String::new();
    if args.show {
        if let (Some(app), Some(resolved)) = (&outcome.app, &outcome.resolved) {
            stdout = scrub(show(app, resolved));
        } else {
            stderr.push_str("--show: nothing to show, the config has errors\n");
        }
    }
    CheckOutput {
        stdout,
        stderr,
        exit: if failed {
            ExitCode::Config
        } else {
            ExitCode::Ok
        },
    }
}

fn show_slot(out: &mut String, app: &App, plan: &LaunchPlan) {
    let _ = writeln!(out, "    #{}", plan.index);
    let _ = writeln!(out, "      command: {}", plan.display_command());
    let _ = writeln!(out, "      cwd:     {}", plan.cwd.display());
    let inherit = match app.group(plan.group).map(|g| &g.inherit_env) {
        Some(InheritEnv::None) => "none".to_owned(),
        Some(InheritEnv::List(l)) => l.join(" "),
        _ => "all".to_owned(),
    };
    let _ = writeln!(out, "      env:     (inherits: {inherit})");
    for e in plan.env.iter().filter(|e| !e.inherited) {
        let _ = writeln!(out, "        {}={}", e.name, e.value.display());
    }
    if let Some(settings) = &plan.settings {
        let _ = writeln!(out, "      settings:");
        for (k, v) in settings {
            let _ = writeln!(out, "        {k}={}", v.display());
        }
    }
}

/// The resolved application as text (CLI-2c): objects with their physical
/// names, then each stage, group and startup instance with its command
/// line, working directory and environment. Secrets are shown as `***`.
fn show(app: &App, r: &Resolved) -> String {
    let mut out = String::new();
    let _ = writeln!(out, "application {}", r.app.id.display());
    let _ = writeln!(out, "objects:");
    for o in &r.objects {
        let _ = writeln!(
            out,
            "  {:<16} {:<8} {:<8} {}",
            o.name,
            o.kind.as_str(),
            o.ownership.as_str(),
            o.physical.display()
        );
    }
    let group = |out: &mut String, gid: pinout_core::model::GroupId| {
        let Some(g) = app.group(gid) else { return };
        let Some(rg) = r.groups.iter().find(|rg| rg.plan.group == gid) else {
            return;
        };
        let count = if rg.plan.instances_known {
            rg.plan.instances.to_string()
        } else {
            "unknown number of".to_owned()
        };
        let _ = writeln!(out, "  group {} ({count} instances)", g.name);
        for slot in &rg.slots {
            show_slot(out, app, slot);
        }
    };
    for s in &app.stages {
        let _ = writeln!(out, "stage {}:", s.name);
        for gid in &s.groups {
            group(&mut out, *gid);
        }
    }
    let tools: Vec<_> = app.groups.iter().filter(|g| g.stage.is_none()).collect();
    if !tools.is_empty() {
        let _ = writeln!(out, "tool groups:");
        for g in tools {
            group(&mut out, g.id);
        }
    }
    out
}
