//! `pinout clean` (spec §15.3, CLI-1d, NF-7a): removing what an instance
//! left behind after its pinout died without cleaning up.
//!
//! 1. Resolve the target. A live instance is refused unless `--force`.
//! 2. Stop the surviving processes: those in the manifest's `proc` lines
//!    that still carry the instance marker, plus every other process whose
//!    environment has it. SIGTERM to each process group, a wait, SIGKILL.
//! 3. Destroy the manifest's owned, exported and run-time objects, then
//!    the control queues, then the manifest. Without a manifest, fall back
//!    to the control queue plus every name ending in `_<pid>`.
//! 4. Destroy the reply queues of commands to the application that were
//!    killed while they waited for their answer.
//!
//! Every step tolerates the thing already being gone, so cleaning twice,
//! or cleaning after an interrupted clean, is harmless.

use std::io::{self, Write};
use std::path::Path;
use std::time::{Duration, Instant};

use pinout_core::objects::{CONTROL_PREFIX, control_queue_name, split_reply_queue_name};

use crate::discover::{self, Instance, Prefer, Roots, Target, TargetError};
use crate::exit::ExitCode;
use crate::objects::manifest::Manifest;
use crate::os::pidfd::{Delivery, PidFd, SIGKILL, SIGTERM};

/// How long surviving processes get between SIGTERM and SIGKILL.
pub const TERM_WAIT: Duration = Duration::from_secs(10);
/// How long to wait for them after SIGKILL before reporting a survivor.
pub const KILL_WAIT: Duration = Duration::from_secs(5);

/// The environment entry that marks a process of an instance (P-15a).
#[must_use]
pub fn marker(app_id: &str, pid: u32) -> String {
    format!("PINOUT_INSTANCE={app_id}_{pid}")
}

/// Options of a clean.
#[derive(Debug, Clone)]
pub struct CleanOptions {
    /// Clean even if the instance's pinout is running; it is killed first.
    pub force: bool,
    /// Time between SIGTERM and SIGKILL.
    pub term_wait: Duration,
    /// Time allowed after SIGKILL.
    pub kill_wait: Duration,
    /// Where to look.
    pub roots: Roots,
}

impl Default for CleanOptions {
    fn default() -> Self {
        Self {
            force: false,
            term_wait: TERM_WAIT,
            kill_wait: KILL_WAIT,
            roots: Roots::default(),
        }
    }
}

/// What a clean did.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct CleanReport {
    /// Processes that were signalled.
    pub stopped: Vec<u32>,
    /// Of those, the ones that needed SIGKILL.
    pub killed: Vec<u32>,
    /// Processes still alive at the end.
    pub survivors: Vec<u32>,
    /// Objects and files removed.
    pub removed: Vec<String>,
    /// Objects that could not be removed, and why.
    pub failed: Vec<(String, String)>,
    /// True if there was no manifest and names were chosen by the
    /// fallback rule.
    pub fallback: bool,
}

impl CleanReport {
    /// True if nothing was left to do.
    #[must_use]
    pub fn nothing_done(&self) -> bool {
        self.stopped.is_empty() && self.removed.is_empty() && self.failed.is_empty()
    }

    /// True if something could not be cleaned.
    #[must_use]
    pub fn incomplete(&self) -> bool {
        !self.survivors.is_empty() || !self.failed.is_empty()
    }
}

/// Why a clean did not happen.
#[derive(Debug, thiserror::Error)]
pub enum CleanError {
    /// The target is malformed or ambiguous.
    #[error(transparent)]
    Target(#[from] TargetError),
    /// The instance is running and `--force` was not given.
    #[error("{app_id}:{pid} is running; shut it down, or use --force to kill and clean it")]
    Alive {
        /// Application id.
        app_id: String,
        /// pinout's pid.
        pid: u32,
    },
    /// `/dev/shm` could not be read.
    #[error("cannot scan {dir}: {source}")]
    Scan {
        /// The directory.
        dir: String,
        /// The error.
        source: io::Error,
    },
}

impl CleanError {
    /// The exit code (spec §15.1, §15.3).
    #[must_use]
    pub const fn exit_code(&self) -> ExitCode {
        match self {
            Self::Target(TargetError::Syntax(_)) => ExitCode::Usage,
            Self::Target(_) => ExitCode::Target,
            Self::Alive { .. } | Self::Scan { .. } => ExitCode::Runtime,
        }
    }
}

/// What the name of an object that libshr is still creating starts with.
/// It ends in a counter, not in the pid of an application.
const UNFINISHED_PREFIX: &str = ".shr_new_";

/// The names to destroy for an instance, in order, and whether the
/// fallback rule chose them.
///
/// With a manifest: exactly its destroyable objects ([`Manifest::destroy_order`]),
/// nothing else. Without one (spec §5.5): pinout's own run-time and group
/// control queues of the instance, every other name in `/dev/shm` ending
/// in `_<pid>`, and the control queue last. Another instance's control
/// queue or manifest is never chosen, nor an object that some process is
/// still creating.
#[must_use]
pub fn plan_names(
    manifest: Option<&Manifest>,
    app_id: &str,
    pid: u32,
    shm_names: &[String],
) -> (Vec<String>, bool) {
    if let Some(m) = manifest {
        let names = m
            .destroy_order()
            .into_iter()
            .map(|o| o.physical.clone())
            .collect();
        return (names, false);
    }
    let control = control_queue_name(app_id, pid);
    let suffix = format!("_{pid}");
    let own_prefixes = [
        format!("pinout_gctl_{app_id}_{pid}_"),
        format!("pinout_rt_{app_id}_{pid}_"),
    ];
    let mut names: Vec<String> = shm_names
        .iter()
        .filter(|n| {
            own_prefixes.iter().any(|p| n.starts_with(p.as_str()))
                || (n.ends_with(&suffix)
                    && !n.starts_with(CONTROL_PREFIX)
                    && !n.starts_with(UNFINISHED_PREFIX))
        })
        .cloned()
        .collect();
    names.sort();
    names.push(control);
    (names, true)
}

/// True if the environment of `pid` has the entry `marker`.
fn has_marker(proc: &Path, pid: u32, marker: &str) -> bool {
    std::fs::read(proc.join(pid.to_string()).join("environ"))
        .is_ok_and(|env| env.split(|b| *b == 0).any(|e| e == marker.as_bytes()))
}

/// Finds the instance's surviving processes (spec §15.3 step 2) and opens
/// a pidfd on each. The marker is checked again once the pidfd is open, so
/// what the pidfd names is certain to be a process of the instance, not a
/// later owner of the same pid.
fn survivors(roots: &Roots, manifest: Option<&Manifest>, marker: &str) -> Vec<PidFd> {
    let me = std::process::id();
    let mut pids: Vec<u32> = manifest
        .map(|m| m.procs.iter().map(|p| p.pid).collect())
        .unwrap_or_default();
    if let Ok(dir) = std::fs::read_dir(&roots.proc) {
        pids.extend(
            dir.filter_map(Result::ok)
                .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok()),
        );
    }
    pids.sort_unstable();
    pids.dedup();
    pids.into_iter()
        .filter(|pid| *pid != me && has_marker(&roots.proc, *pid, marker))
        .filter_map(|pid| PidFd::open(pid).ok())
        .filter(|fd| has_marker(&roots.proc, fd.pid(), marker))
        .collect()
}

/// Signals each process: its whole group if it leads one (an instance
/// does, P-14), otherwise the process alone.
fn signal_all(procs: &[PidFd], signal: i32) {
    for fd in procs {
        let _ = fd.signal_group_while_unreaped(signal);
    }
}

/// Waits until every process has exited or `timeout` has passed; returns
/// the ones still running.
fn wait_all(procs: Vec<PidFd>, timeout: Duration) -> Vec<PidFd> {
    let deadline = Instant::now().checked_add(timeout);
    procs
        .into_iter()
        .filter(|fd| {
            let left = deadline.map_or(timeout, |d| d.saturating_duration_since(Instant::now()));
            !fd.wait_exited_blocking(Some(left)).unwrap_or(false)
        })
        .collect()
}

/// Removes one name from the shared-memory directory: through libshr if it
/// is an object of a known kind, so its resources are released properly,
/// and as a plain file otherwise. `Ok(false)` means it was not there.
pub(crate) fn remove_name(roots: &Roots, name: &str) -> Result<bool, String> {
    if !shr::is_valid_name(name) {
        return Err("not a valid object name".to_owned());
    }
    let path = roots.shm.join(name);
    if path.symlink_metadata().is_err() {
        return Ok(false);
    }
    if roots.real_shm() {
        if let Some(kind) = shr::kind_of(name) {
            if kind.destroy(name).is_ok() && path.symlink_metadata().is_err() {
                return Ok(true);
            }
        }
    }
    match std::fs::remove_file(&path) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(e) => Err(e.to_string()),
    }
}

/// The names in the shared-memory directory.
fn shm_names(roots: &Roots) -> Vec<String> {
    std::fs::read_dir(&roots.shm)
        .map(|d| {
            d.filter_map(Result::ok)
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Destroys the reply queues (spec §8.3) of commands to application
/// `app_id` that were killed before they could do it: those whose maker no
/// longer exists. The name says which command made a queue, not which
/// instance the command was for. While another process has the maker's pid,
/// the queue is left alone.
fn remove_replies(roots: &Roots, app_id: &str, report: &mut CleanReport) {
    let mut names = shm_names(roots);
    names.retain(|n| {
        split_reply_queue_name(n)
            .is_some_and(|(id, pid)| id == app_id && !roots.proc.join(pid.to_string()).exists())
    });
    names.sort();
    remove_names(roots, names, report);
}

/// Removes `names`, adding to `report`.
fn remove_names(roots: &Roots, names: Vec<String>, report: &mut CleanReport) {
    for name in names {
        match remove_name(roots, &name) {
            Ok(true) => report.removed.push(name),
            Ok(false) => {}
            Err(e) => report.failed.push((name, e)),
        }
    }
}

/// Destroys the objects of an instance and then its manifest (step 3),
/// adding to `report`.
pub(crate) fn remove_objects(
    roots: &Roots,
    manifest: Option<&Manifest>,
    app_id: &str,
    pid: u32,
    report: &mut CleanReport,
) {
    let (names, fallback) = plan_names(manifest, app_id, pid, &shm_names(roots));
    remove_names(roots, names, report);
    // The manifest goes last, and only once everything in it is gone: an
    // interrupted or partly failed clean can then be repeated.
    let file = Manifest::file_name(app_id, pid);
    if report.failed.is_empty() {
        match remove_name(roots, &file) {
            Ok(true) => report.removed.push(file),
            Ok(false) => {}
            Err(e) => report.failed.push((file, e)),
        }
    }
    // The fallback rule is only worth mentioning if it chose something.
    report.fallback = fallback && !report.removed.is_empty();
}

/// Cleans one instance, known by id and pid, whether or not `list` can
/// still see it.
///
/// # Errors
///
/// [`CleanError::Alive`] if its pinout is running and `force` is not set.
pub fn clean_instance(
    app_id: &str,
    pid: u32,
    opts: &CleanOptions,
) -> Result<CleanReport, CleanError> {
    let roots = &opts.roots;
    let mut report = CleanReport::default();
    if discover::owner_alive(roots, app_id, pid) {
        if !opts.force {
            return Err(CleanError::Alive {
                app_id: app_id.to_owned(),
                pid,
            });
        }
        // Kill pinout first, or it would restart what is stopped below.
        // The check is repeated through the pidfd, so the process killed
        // is the one that was checked.
        if let Ok(fd) = PidFd::open(pid) {
            if discover::owner_alive(roots, app_id, pid)
                && fd.send_signal(SIGKILL).ok() == Some(Delivery::Sent)
            {
                report.stopped.push(pid);
                report.killed.push(pid);
                if !fd
                    .wait_exited_blocking(Some(opts.kill_wait))
                    .unwrap_or(false)
                {
                    report.survivors.push(pid);
                }
            }
        }
    }
    let manifest = Manifest::read_for(&roots.shm, app_id, pid);

    let procs = survivors(roots, manifest.as_ref(), &marker(app_id, pid));
    report.stopped.extend(procs.iter().map(PidFd::pid));
    signal_all(&procs, SIGTERM);
    let stubborn = wait_all(procs, opts.term_wait);
    report.killed.extend(stubborn.iter().map(PidFd::pid));
    signal_all(&stubborn, SIGKILL);
    let left = wait_all(stubborn, opts.kill_wait);
    report.survivors.extend(left.iter().map(PidFd::pid));

    remove_objects(roots, manifest.as_ref(), app_id, pid, &mut report);
    remove_replies(roots, app_id, &mut report);
    Ok(report)
}

/// `pinout clean <target> [--force]`: resolves the target and cleans it.
///
/// A bare `<app_id>` means the application's only instance, or its only
/// dead one. `<app_id>:<pid>` is cleaned even if nothing of it shows up in
/// `list` any more (processes may still carry its marker). `Ok(None)`
/// means there was no such instance: nothing to clean, which is not an
/// error, so that cleaning twice is harmless.
///
/// # Errors
///
/// See [`CleanError`].
pub fn clean(
    target: &str,
    opts: &CleanOptions,
) -> Result<Option<(Instance, CleanReport)>, CleanError> {
    let target = Target::parse(target)?;
    let instances = discover::scan(&opts.roots, true).map_err(|source| CleanError::Scan {
        dir: opts.roots.shm.display().to_string(),
        source,
    })?;
    let instance = match discover::resolve(&target, &instances, Prefer::Dead) {
        Ok(i) => i,
        Err(TargetError::NotFound(_)) => match target.pid {
            // Nothing in /dev/shm, but its processes may still be around.
            Some(pid) => Instance {
                app_id: target.app_id.clone(),
                pid,
                alive: false,
                uptime: None,
                queue: false,
                manifest: false,
            },
            None => return Ok(None),
        },
        Err(e) => return Err(e.into()),
    };
    let report = clean_instance(&instance.app_id, instance.pid, opts)?;
    Ok(Some((instance, report)))
}

/// Runs `pinout clean` and prints what it did. Returns the exit code.
pub fn run(target: &str, force: bool, out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let opts = CleanOptions {
        force,
        ..CleanOptions::default()
    };
    match clean(target, &opts) {
        Ok(None) => {
            // Commands that were killed may still have left something.
            let mut report = CleanReport::default();
            remove_replies(&opts.roots, target, &mut report);
            if report.nothing_done() {
                let _ = writeln!(out, "no instance of `{target}` found; nothing to clean");
                return ExitCode::Ok;
            }
            let _ = out.write_all(describe_as(target, None, &report).as_bytes());
            if report.incomplete() {
                ExitCode::Runtime
            } else {
                ExitCode::Ok
            }
        }
        Ok(Some((inst, report))) => {
            let _ = out.write_all(describe(&inst, &report).as_bytes());
            if report.incomplete() {
                ExitCode::Runtime
            } else {
                ExitCode::Ok
            }
        }
        Err(e) => {
            let _ = writeln!(err, "pinout clean: {e}");
            if let CleanError::Target(TargetError::Ambiguous { candidates, .. }) = &e {
                let _ = err.write_all(discover::list_text(candidates).as_bytes());
            }
            e.exit_code()
        }
    }
}

/// The text `pinout clean` prints for a report.
#[must_use]
pub fn describe(inst: &Instance, r: &CleanReport) -> String {
    describe_as(&format!("{}:{}", inst.app_id, inst.pid), Some(inst.pid), r)
}

/// [`describe`], for the instance or application `id`.
fn describe_as(id: &str, pid: Option<u32>, r: &CleanReport) -> String {
    use std::fmt::Write as _;
    let mut out = String::new();
    if r.nothing_done() {
        let _ = writeln!(out, "{id}: nothing to clean");
        return out;
    }
    let list = |pids: &[u32]| {
        pids.iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(" ")
    };
    if !r.stopped.is_empty() {
        let _ = writeln!(out, "{id}: stopped processes: {}", list(&r.stopped));
    }
    if !r.killed.is_empty() {
        let _ = writeln!(out, "{id}: needed SIGKILL: {}", list(&r.killed));
    }
    if let (true, Some(pid)) = (r.fallback, pid) {
        let _ = writeln!(
            out,
            "{id}: no manifest found; removed the control queue and every name ending in _{pid}"
        );
    }
    for name in &r.removed {
        let _ = writeln!(out, "{id}: removed {name}");
    }
    for (name, why) in &r.failed {
        let _ = writeln!(out, "{id}: cannot remove {name}: {why}");
    }
    if !r.survivors.is_empty() {
        let _ = writeln!(out, "{id}: still running: {}", list(&r.survivors));
    }
    out
}

#[cfg(test)]
mod tests {
    #![allow(clippy::arithmetic_side_effects, reason = "test code")]
    use std::path::PathBuf;

    use shr::testing::ShmGuard;
    use shr::{Mode, Queue};

    use super::*;
    use crate::objects::manifest::{ObjectLine, Role};
    use crate::os::pidfd::Process;
    use crate::os::spawn::{Env, SpawnSpec, Stdio, spawn};
    use crate::testutil::{self, TIMEOUT};

    fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("/bin/true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    fn temp_roots(dir: &Path) -> Roots {
        Roots {
            shm: dir.to_owned(),
            proc: PathBuf::from("/proc"),
        }
    }

    fn fast(roots: Roots) -> CleanOptions {
        CleanOptions {
            force: false,
            term_wait: Duration::from_millis(300),
            kill_wait: TIMEOUT,
            roots,
        }
    }

    fn line(kind: &str, physical: &str, role: Role) -> ObjectLine {
        ObjectLine {
            kind: kind.into(),
            physical: physical.into(),
            role,
            logical: physical.into(),
        }
    }

    /// A process that carries the marker of an instance, as its children do.
    fn marked(app: &str, pid: u32, args: &[&str]) -> Process {
        let mut argv = vec![testutil::testproc().to_str().unwrap().to_owned()];
        argv.extend(args.iter().map(|s| (*s).to_owned()));
        let mut spec = SpawnSpec::command(argv);
        spec.env = Env::Inherit(vec![(
            "PINOUT_INSTANCE".into(),
            format!("{app}_{pid}").into(),
        )]);
        spec.stdin = Stdio::Null;
        spec.stdout = Stdio::Null;
        spec.stderr = Stdio::Null;
        let p = Process::new(spawn(spec).unwrap().pidfd).unwrap();
        // Until the child has called exec, /proc shows the environment it
        // inherited from this process, without the marker.
        let started = Instant::now();
        while !has_marker(Path::new("/proc"), p.pid(), &marker(app, pid)) {
            assert!(
                started.elapsed() < Duration::from_secs(10),
                "the marked process never showed its marker"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        p
    }

    /// A unique application id for a test.
    fn app_id(tag: &str) -> String {
        format!("t{}{tag}", std::process::id())
    }

    /// verifies: CLI-1d, NF-7a; spec: §15.3
    #[test]
    fn planning_uses_exactly_the_manifest() {
        let mut m = Manifest::new("app", 77, 0);
        m.add_object(line("queue", "pinout_ctl_app_77", Role::Control));
        m.add_object(line("queue", "custom_name", Role::Owned));
        m.add_object(line("map", "shared", Role::Exported));
        m.add_object(line("map", "kept", Role::Persist));
        m.add_object(line("queue", "theirs", Role::Imported));
        m.add_object(line("queue", "pinout_rt_app_77_1", Role::Runtime));
        // Names in /dev/shm that the manifest does not list are left alone,
        // even ones that end in the pid.
        let shm = [
            "stray_77".to_owned(),
            "kept".to_owned(),
            "theirs".to_owned(),
        ];
        let (names, fallback) = plan_names(Some(&m), "app", 77, &shm);
        assert!(!fallback);
        assert_eq!(
            names,
            [
                "pinout_rt_app_77_1",
                "shared",
                "custom_name",
                "pinout_ctl_app_77"
            ]
        );
    }

    /// verifies: CLI-1d, NF-7a; spec: §5.5
    #[test]
    fn planning_without_a_manifest_uses_the_fallback_rule() {
        let shm: Vec<String> = [
            "work_q_77",
            "registry_77",
            "pinout_gctl_app_77_tools",
            "pinout_rt_app_77_3",
            "pinout_ctl_app_77",
            // Not this instance's:
            "work_q_770",
            "work_q_177",
            "registry",
            "pinout_ctl_other_77",
            "pinout_ctl_app_78",
            "pinout_gctl_app_78_tools",
            "pinout_rt_other_77_1",
            ".shr_new_4321_1766550000_123456789_77",
        ]
        .map(str::to_owned)
        .to_vec();
        let (names, fallback) = plan_names(None, "app", 77, &shm);
        assert!(fallback);
        assert_eq!(
            names,
            [
                "pinout_gctl_app_77_tools",
                "pinout_rt_app_77_3",
                "registry_77",
                "work_q_77",
                "pinout_ctl_app_77",
            ]
        );
    }

    /// verifies: CLI-1d, NF-7a, P-15a; spec: §15.3
    ///
    /// pinout has died (its pid is a dead one). Its control queue, an owned
    /// queue with a custom name, an exported map, a persistent map and an
    /// imported queue are in /dev/shm; one instance still runs, with a
    /// child in its process group, and another process carries the marker
    /// without being in the manifest.
    #[tokio::test]
    async fn clean_after_the_owner_died() {
        let app = app_id("a");
        let owner = dead_pid();
        let ctl = ShmGuard::for_name(control_queue_name(&app, owner));
        let (owned, exported, persist, imported) = (
            ShmGuard::new(),
            ShmGuard::new(),
            ShmGuard::new(),
            ShmGuard::new(),
        );
        drop(Queue::create(ctl.name(), 8, Mode::ReadWrite).unwrap());
        drop(Queue::create(owned.name(), 8, Mode::ReadWrite).unwrap());
        drop(shr::Map::create(exported.name(), 0).unwrap());
        drop(shr::Map::create(persist.name(), 0).unwrap());
        drop(Queue::create(imported.name(), 8, Mode::ReadWrite).unwrap());

        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let listed = marked(
            &app,
            owner,
            &[
                "--write-pid",
                pidfile.to_str().unwrap(),
                "--fork-child",
                "--hang",
            ],
        );
        let unlisted = marked(&app, owner, &["--hang"]);
        // Same application, another instance: must not be touched.
        let bystander = marked(&app, owner + 1, &["--hang"]);
        let child = testutil::wait_pid_file(&dir.path().join("pid.child")).await;
        let _guard = testutil::KillOnDrop(vec![child]);

        let mut m = Manifest::new(&app, owner, 1);
        m.add_object(line("queue", ctl.name(), Role::Control));
        m.add_object(line("queue", owned.name(), Role::Owned));
        m.add_object(line("map", exported.name(), Role::Exported));
        m.add_object(line("map", persist.name(), Role::Persist));
        m.add_object(line("queue", imported.name(), Role::Imported));
        m.set_proc("server", 0, listed.pid());
        // A stale line: this pid now belongs to an unrelated process.
        m.set_proc("server", 1, std::process::id());
        m.write(Path::new(shr::SHM_DIR)).unwrap();
        let manifest_file = ShmGuard::for_name(Manifest::file_name(&app, owner));

        let found = discover::scan(&Roots::default(), false).unwrap();
        let inst = found.iter().find(|i| i.app_id == app).unwrap();
        assert!(!inst.alive && inst.manifest);

        let opts = fast(Roots::default());
        let app2 = app.clone();
        let (inst, report) = tokio::task::spawn_blocking(move || clean(&app2, &opts))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(inst.pid, owner);

        // Processes: both marked ones and the forked child, not the
        // bystander and not the reused pid.
        let mut stopped = report.stopped.clone();
        stopped.sort_unstable();
        let mut expect = vec![listed.pid(), unlisted.pid(), child];
        expect.sort_unstable();
        assert_eq!(stopped, expect);
        assert!(report.killed.is_empty() && report.survivors.is_empty());
        for p in [&listed, &unlisted] {
            let st = tokio::time::timeout(TIMEOUT, p.wait())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(st.signal(), Some(SIGTERM));
        }
        testutil::wait_gone(child).await;
        assert_eq!(
            bystander.wait_for(Duration::from_millis(20)).await.unwrap(),
            None
        );

        // Objects: owned and exported gone, control queue and manifest
        // gone; persistent and imported ones kept.
        assert!(!report.fallback && report.failed.is_empty());
        assert_eq!(
            report.removed,
            [
                exported.name().to_owned(),
                owned.name().to_owned(),
                ctl.name().to_owned(),
                manifest_file.name().to_owned(),
            ]
        );
        assert!(!owned.exists() && !exported.exists() && !ctl.exists() && !manifest_file.exists());
        assert!(persist.exists() && imported.exists());
        let text = describe(&inst, &report);
        assert!(text.contains(&format!("removed {}", ctl.name())));

        // Idempotent: a second clean finds nothing, by id or by id and pid.
        let opts = fast(Roots::default());
        assert!(clean(&app, &opts).unwrap().is_none());
        let (_, again) = clean(&format!("{app}:{owner}"), &opts).unwrap().unwrap();
        assert!(again.nothing_done() && !again.incomplete());
        assert!(describe(&inst, &again).ends_with("nothing to clean\n"));

        bystander.signal(SIGKILL).unwrap();
        bystander.wait().await.unwrap();
    }

    /// verifies: CLI-1d; spec: §15.3
    #[tokio::test]
    async fn processes_that_ignore_sigterm_are_killed() {
        let app = app_id("k");
        let owner = dead_pid();
        let dir = tempfile::tempdir().unwrap();
        let pidfile = dir.path().join("pid");
        let p = marked(
            &app,
            owner,
            &[
                "--write-pid",
                pidfile.to_str().unwrap(),
                "--ignore-term",
                "--hang",
            ],
        );
        testutil::wait_pid_file(&pidfile).await;
        // No queue, no manifest: only the processes are left.
        let opts = fast(temp_roots(dir.path()));
        let target = format!("{app}:{owner}");
        let (_, report) = tokio::task::spawn_blocking(move || clean(&target, &opts))
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(report.stopped, [p.pid()]);
        assert_eq!(report.killed, [p.pid()]);
        assert!(report.survivors.is_empty() && report.removed.is_empty());
        let st = tokio::time::timeout(TIMEOUT, p.wait())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(st.signal(), Some(SIGKILL));
    }

    /// verifies: CLI-1d, NF-7a; spec: §5.5
    #[test]
    fn without_a_manifest_the_fallback_is_used_and_said() {
        let dir = tempfile::tempdir().unwrap();
        let owner = dead_pid();
        let names = [
            format!("pinout_ctl_app_{owner}"),
            format!("work_q_{owner}"),
            format!("pinout_rt_app_{owner}_1"),
        ];
        let others = ["unrelated".to_owned(), format!("pinout_ctl_zzz_{owner}")];
        for n in names.iter().chain(&others) {
            std::fs::write(dir.path().join(n), "").unwrap();
        }
        let opts = fast(temp_roots(dir.path()));
        let (inst, report) = clean("app", &opts).unwrap().unwrap();
        assert!(report.fallback);
        assert_eq!(report.removed.len(), 3);
        assert_eq!(report.removed.last().unwrap(), &names[0]);
        for n in &names {
            assert!(!dir.path().join(n).exists());
        }
        for n in &others {
            assert!(dir.path().join(n).exists());
        }
        assert!(describe(&inst, &report).contains("no manifest found"));
        assert!(clean("app", &opts).unwrap().is_none());
    }

    /// verifies: CLI-1d; spec: §15.3
    #[test]
    fn an_interrupted_clean_can_be_finished() {
        // Only the manifest is left, with one object still there.
        let dir = tempfile::tempdir().unwrap();
        let owner = dead_pid();
        let mut m = Manifest::new("app", owner, 1);
        m.add_object(line(
            "queue",
            &format!("pinout_ctl_app_{owner}"),
            Role::Control,
        ));
        m.add_object(line("queue", "left_over", Role::Owned));
        m.write(dir.path()).unwrap();
        std::fs::write(dir.path().join("left_over"), "").unwrap();
        let opts = fast(temp_roots(dir.path()));
        let (_, report) = clean("app", &opts).unwrap().unwrap();
        assert_eq!(
            report.removed,
            ["left_over".to_owned(), Manifest::file_name("app", owner)]
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    /// verifies: CLI-1d, CLI-1g, CLI-3; spec: §15.3
    #[test]
    fn a_live_instance_is_refused_and_ambiguity_is_reported() {
        let dir = tempfile::tempdir().unwrap();
        // This test process runs the same executable as "pinout" does, so
        // it stands in for a live owner.
        let me = std::process::id();
        let queue = dir.path().join(format!("pinout_ctl_app_{me}"));
        std::fs::write(&queue, "").unwrap();
        let opts = fast(temp_roots(dir.path()));
        let e = clean("app", &opts).unwrap_err();
        assert!(matches!(e, CleanError::Alive { pid, .. } if pid == me));
        assert_eq!(e.exit_code(), ExitCode::Runtime);
        assert!(e.to_string().contains("--force"));
        assert!(queue.exists(), "nothing was touched");

        // Two dead instances of one application: pinout does not guess.
        let (a, b) = (dead_pid(), dead_pid());
        for pid in [a, b] {
            std::fs::write(dir.path().join(format!("pinout_ctl_two_{pid}")), "").unwrap();
        }
        let e = clean("two", &opts).unwrap_err();
        assert_eq!(e.exit_code(), ExitCode::Target);
        assert!(matches!(
            e,
            CleanError::Target(TargetError::Ambiguous { .. })
        ));
        let (inst, _) = clean(&format!("two:{a}"), &opts).unwrap().unwrap();
        assert_eq!(inst.pid, a);
        assert!(dir.path().join(format!("pinout_ctl_two_{b}")).exists());

        assert_eq!(
            clean("Not An Id", &opts).unwrap_err().exit_code(),
            ExitCode::Usage
        );
    }

    /// verifies: CLI-1d; spec: §15.3
    ///
    /// A running program whose executable is called `pinout` stands in for
    /// a live owner (it is a copy of `sleep`). Without `--force` nothing
    /// is touched; with it the owner is killed first, then cleaned up after.
    #[test]
    fn force_kills_a_live_owner_and_then_cleans() {
        let dir = tempfile::tempdir().unwrap();
        let bin = dir.path().join("bin");
        let shm = dir.path().join("shm");
        std::fs::create_dir_all(&bin).unwrap();
        std::fs::create_dir_all(&shm).unwrap();
        let fake = bin.join("pinout");
        std::fs::copy("/bin/sleep", &fake).unwrap();
        // `argv[0]` stays `sleep`, for a `sleep` that is BusyBox, which picks
        // its applet by that name; discovery goes by /proc/<pid>/exe.
        let mut command = std::process::Command::new(&fake);
        std::os::unix::process::CommandExt::arg0(&mut command, "sleep");
        command.arg("600");
        // A thread of another test that forks while the copy is still open
        // for writing holds it open in its child for a moment: the exec then
        // fails with ETXTBSY.
        let mut tries = 0;
        let mut owner = loop {
            match command.spawn() {
                Err(e) if e.raw_os_error() == Some(libc::ETXTBSY) && tries < 100 => {
                    tries += 1;
                    std::thread::sleep(Duration::from_millis(10));
                }
                other => break other.unwrap(),
            }
        };
        let pid = owner.id();
        // `spawn` returns once the child has forked; wait for its exec, so
        // that /proc shows the fake binary and not this test.
        let exe = format!("/proc/{pid}/exe");
        for _ in 0..500 {
            if std::fs::read_link(&exe).is_ok_and(|p| p == fake) {
                break;
            }
            std::thread::sleep(Duration::from_millis(2));
        }
        let queue = shm.join(format!("pinout_ctl_app_{pid}"));
        let object = shm.join(format!("work_q_{pid}"));
        std::fs::write(&queue, "").unwrap();
        std::fs::write(&object, "").unwrap();

        let mut opts = fast(temp_roots(&shm));
        let found = discover::scan(&opts.roots, false).unwrap();
        assert!(found[0].alive && found[0].uptime.is_some());
        let refused = clean("app", &opts);
        let still_running = owner.try_wait().unwrap().is_none();
        opts.force = true;
        let forced = clean("app", &opts);
        // Reap before asserting, so a failure leaves no process behind.
        let _ = owner.kill();
        let status = owner.wait().unwrap();

        assert!(matches!(refused, Err(CleanError::Alive { .. })));
        assert!(still_running);
        let (_, report) = forced.unwrap().unwrap();
        assert_eq!(
            std::os::unix::process::ExitStatusExt::signal(&status),
            Some(SIGKILL)
        );
        assert_eq!(report.stopped, [pid]);
        assert_eq!(report.killed, [pid]);
        assert!(report.survivors.is_empty());
        assert!(!queue.exists() && !object.exists());
    }

    /// verifies: P-15a; spec: §15.3
    #[tokio::test]
    async fn the_marker_must_match_a_whole_environment_entry() {
        // An instance id that is a prefix of another's must not match it.
        let p = marked("app", 1234, &["--hang"]);
        let proc = Path::new("/proc");
        assert!(has_marker(proc, p.pid(), &marker("app", 1234)));
        assert!(!has_marker(proc, p.pid(), &marker("app", 123)));
        assert!(!has_marker(proc, p.pid(), &marker("ap", 1234)));
        assert!(!has_marker(proc, std::process::id(), &marker("app", 1234)));
        p.signal(SIGKILL).unwrap();
        p.wait().await.unwrap();
    }
}
