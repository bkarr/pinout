//! Finding application instances (spec §14.2, CLI-1c, CLI-1g).
//!
//! Every running pinout has a control queue `pinout_ctl_<app_id>_<pid>` in
//! `/dev/shm`. Scanning for those names finds every instance on the host,
//! whoever started it; a dead instance's queue stays behind and shows up
//! as `dead` until `pinout clean` removes it.

use std::fmt::Write as _;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use pinout_core::objects::{CONTROL_PREFIX, split_control_queue_name};

use crate::objects::manifest::{self, Manifest};
use crate::os::sys;

/// The directories instances are found in. Tests point them elsewhere.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Roots {
    /// Where shared objects and manifests live: `/dev/shm`.
    pub shm: PathBuf,
    /// The process filesystem: `/proc`.
    pub proc: PathBuf,
}

impl Default for Roots {
    fn default() -> Self {
        Self {
            shm: PathBuf::from(shr::SHM_DIR),
            proc: PathBuf::from("/proc"),
        }
    }
}

impl Roots {
    /// True if `shm` is the real `/dev/shm`, where libshr can be used.
    #[must_use]
    pub fn real_shm(&self) -> bool {
        self.shm == Path::new(shr::SHM_DIR)
    }
}

/// One application instance, found by its control queue or its manifest.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Instance {
    /// Application id.
    pub app_id: String,
    /// The pid of its pinout.
    pub pid: u32,
    /// True if that pinout is running.
    pub alive: bool,
    /// How long it has been running, if alive.
    pub uptime: Option<Duration>,
    /// True if its control queue exists.
    pub queue: bool,
    /// True if its manifest exists.
    pub manifest: bool,
}

/// The fields of `/proc/<pid>/stat` after the command name. The name is
/// in parentheses and may itself contain spaces and parentheses, so the
/// split is at the last `)`. Index 0 is the state (field 3 of proc(5)).
fn stat_fields(proc: &Path, pid: u32) -> Option<Vec<String>> {
    let stat = std::fs::read_to_string(proc.join(pid.to_string()).join("stat")).ok()?;
    let (_, rest) = stat.rsplit_once(')')?;
    Some(rest.split_whitespace().map(str::to_owned).collect())
}

/// The parent pid of `pid`.
#[must_use]
pub fn parent_pid(proc: &Path, pid: u32) -> Option<u32> {
    stat_fields(proc, pid)?.get(1)?.parse().ok()
}

/// When `pid` started, in clock ticks since boot: field 22 of proc(5).
/// Unlike [`process_start`], no change of the wall clock moves it.
#[must_use]
pub fn start_ticks(proc: &Path, pid: u32) -> Option<u64> {
    stat_fields(proc, pid)?.get(19)?.parse().ok()
}

/// Seconds since boot at which `pid` started.
fn start_since_boot(proc: &Path, pid: u32) -> Option<f64> {
    let ticks = start_ticks(proc, pid)?;
    #[allow(clippy::cast_precision_loss, reason = "tick counts are far below 2^53")]
    Some(ticks as f64 / sys::clock_ticks() as f64)
}

/// How long `pid` has been running (spec §14.2).
#[must_use]
pub fn uptime(proc: &Path, pid: u32) -> Option<Duration> {
    let up = std::fs::read_to_string(proc.join("uptime")).ok()?;
    let now: f64 = up.split_whitespace().next()?.parse().ok()?;
    let secs = now - start_since_boot(proc, pid)?;
    Duration::try_from_secs_f64(secs.max(0.0)).ok()
}

/// When `pid` started, in whole seconds since the epoch: the value a
/// pinout writes into its manifest header. Two calls for the same process
/// give the same value; a process that later gets the same pid gives
/// another.
#[must_use]
pub fn process_start(proc: &Path, pid: u32) -> Option<u64> {
    let stat = std::fs::read_to_string(proc.join("stat")).ok()?;
    let boot: f64 = stat
        .lines()
        .find_map(|l| l.strip_prefix("btime "))?
        .trim()
        .parse()
        .ok()?;
    let start = boot + start_since_boot(proc, pid)?;
    #[allow(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "a time after the epoch, far below 2^63 seconds"
    )]
    (start >= 0.0).then_some(start as u64)
}

/// True if the executable of `pid` is pinout: it is the very file this
/// process runs, or its name is `pinout` (spec §14.2). A process whose
/// executable cannot be read (another user's) is taken to be pinout, so
/// that `clean` errs on the side of refusing.
fn is_pinout(proc: &Path, pid: u32) -> bool {
    let exe = match std::fs::read_link(proc.join(pid.to_string()).join("exe")) {
        Ok(exe) => exe,
        Err(e) => return e.kind() == io::ErrorKind::PermissionDenied,
    };
    if std::fs::read_link(proc.join("self").join("exe")).is_ok_and(|me| me == exe) {
        return true;
    }
    // The kernel appends " (deleted)" once the file has been replaced, as
    // an upgrade does.
    let name = exe.file_name().map(|n| n.to_string_lossy().into_owned());
    name.is_some_and(|n| n.strip_suffix(" (deleted)").unwrap_or(&n) == "pinout")
}

/// True if the pinout that owns the instance is running.
///
/// When the manifest has the owner's start in ticks since boot, that
/// decides: a process with that pid and that start is the one that wrote
/// it, whatever its executable is called (`pinout-0.3.0`, say). Otherwise
/// the pid must run pinout, and have started when the manifest, if it can
/// be read, says it did (so a reused pid is not mistaken for it).
#[must_use]
pub fn owner_alive(roots: &Roots, app_id: &str, pid: u32) -> bool {
    if !sys::pid_exists(pid) {
        return false;
    }
    let manifest = Manifest::read_for(&roots.shm, app_id, pid);
    // The ticks are exact, and not moved by a step of the wall clock,
    // which moves the boot time that the start in seconds since the epoch
    // is computed from (a virtual machine's clock is stepped every few
    // seconds).
    let recorded = manifest.as_ref().and_then(|m| m.start_ticks);
    if let (Some(then), Some(now)) = (recorded, start_ticks(&roots.proc, pid)) {
        return then == now;
    }
    if !is_pinout(&roots.proc, pid) {
        return false;
    }
    let Some(m) = manifest else {
        return true;
    };
    if recorded.is_some() {
        return true;
    }
    process_start(&roots.proc, pid).is_none_or(|start| m.start_time.abs_diff(start) <= 1)
}

/// Finds every instance with a control queue in `roots.shm` (spec §14.2).
/// With `orphans`, an instance of which only the manifest is left (a
/// cleanup that was interrupted) is found too. Sorted by id, then pid.
///
/// # Errors
///
/// The directory cannot be read.
pub fn scan(roots: &Roots, orphans: bool) -> io::Result<Vec<Instance>> {
    let mut found: Vec<Instance> = Vec::new();
    for entry in std::fs::read_dir(&roots.shm)? {
        let Ok(name) = entry?.file_name().into_string() else {
            continue;
        };
        if !name.starts_with(CONTROL_PREFIX) {
            continue;
        }
        let (queue_name, is_manifest) = match name.strip_suffix(manifest::SUFFIX) {
            Some(q) => (q, true),
            None => (name.as_str(), false),
        };
        // Anything else that starts with the prefix (a manifest being
        // written, say) is not an instance.
        let Some((app_id, pid)) = split_control_queue_name(queue_name) else {
            continue;
        };
        let i = match found
            .iter()
            .position(|i| i.app_id == app_id && i.pid == pid)
        {
            Some(i) => i,
            None => {
                found.push(Instance {
                    app_id: app_id.to_owned(),
                    pid,
                    alive: false,
                    uptime: None,
                    queue: false,
                    manifest: false,
                });
                found.len().saturating_sub(1)
            }
        };
        if let Some(inst) = found.get_mut(i) {
            inst.queue |= !is_manifest;
            inst.manifest |= is_manifest;
        }
    }
    found.retain(|i| i.queue || orphans);
    for inst in &mut found {
        inst.alive = owner_alive(roots, &inst.app_id, inst.pid);
        if inst.alive {
            inst.uptime = uptime(&roots.proc, inst.pid);
        }
    }
    found.sort_by(|a, b| (&a.app_id, a.pid).cmp(&(&b.app_id, b.pid)));
    Ok(found)
}

/// A parsed `<app_id>` or `<app_id>:<pid>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    /// Application id.
    pub app_id: String,
    /// The pid, if given.
    pub pid: Option<u32>,
}

/// Why a target does not name one instance. All of these are exit code 4,
/// except [`TargetError::Syntax`], which is a usage error.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum TargetError {
    /// Not `<app_id>` or `<app_id>:<pid>`.
    #[error("`{0}` is not a target: expected <app_id> or <app_id>:<pid>")]
    Syntax(String),
    /// No such instance.
    #[error("no instance of `{0}` found")]
    NotFound(String),
    /// Several instances match (CLI-1g).
    #[error("several instances of `{app_id}` found; name one as {app_id}:<pid>")]
    Ambiguous {
        /// The id.
        app_id: String,
        /// The candidates.
        candidates: Vec<Instance>,
    },
}

impl Target {
    /// Parses a target.
    ///
    /// # Errors
    ///
    /// [`TargetError::Syntax`].
    pub fn parse(text: &str) -> Result<Self, TargetError> {
        let bad = || TargetError::Syntax(text.to_owned());
        let (app_id, pid) = match text.split_once(':') {
            None => (text, None),
            Some((id, pid)) => (id, Some(pid.parse::<u32>().map_err(|_| bad())?)),
        };
        if !pinout_core::objects::is_app_id(app_id) || pid == Some(0) {
            return Err(bad());
        }
        Ok(Self {
            app_id: app_id.to_owned(),
            pid,
        })
    }
}

/// Which instances a bare `<app_id>` means when there are several.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Prefer {
    /// Running ones: for commands that talk to an instance.
    Alive,
    /// Dead ones: for `clean`.
    Dead,
}

/// Picks the instance a target names (CLI-1g).
///
/// With a pid, that instance or nothing. Without one: the only instance
/// of the application; or, if there are several, the only one of the
/// preferred sort. Anything else is ambiguous, and the candidates are
/// returned for the caller to list. pinout never guesses.
///
/// # Errors
///
/// [`TargetError::NotFound`], [`TargetError::Ambiguous`].
pub fn resolve(
    target: &Target,
    instances: &[Instance],
    prefer: Prefer,
) -> Result<Instance, TargetError> {
    let of_app: Vec<&Instance> = instances
        .iter()
        .filter(|i| i.app_id == target.app_id)
        .collect();
    let not_found = || {
        TargetError::NotFound(match target.pid {
            Some(pid) => format!("{}:{pid}", target.app_id),
            None => target.app_id.clone(),
        })
    };
    if let Some(pid) = target.pid {
        return of_app
            .into_iter()
            .find(|i| i.pid == pid)
            .cloned()
            .ok_or_else(not_found);
    }
    if let [only] = of_app.as_slice() {
        return Ok((*only).clone());
    }
    let preferred: Vec<&&Instance> = of_app
        .iter()
        .filter(|i| i.alive == (prefer == Prefer::Alive))
        .collect();
    match (of_app.as_slice(), preferred.as_slice()) {
        ([], _) => Err(not_found()),
        (_, [only]) => Ok((**only).clone()),
        (all, _) => Err(TargetError::Ambiguous {
            app_id: target.app_id.clone(),
            candidates: all.iter().map(|i| (*i).clone()).collect(),
        }),
    }
}

/// `3d 4h`, `2h 5m`, `7m 3s`, `12s`.
#[must_use]
pub fn format_uptime(d: Duration) -> String {
    let s = d.as_secs();
    let (days, hours, mins, secs) = (s / 86_400, s % 86_400 / 3600, s % 3600 / 60, s % 60);
    if days > 0 {
        format!("{days}d {hours}h")
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else if mins > 0 {
        format!("{mins}m {secs}s")
    } else {
        format!("{secs}s")
    }
}

/// The table `pinout list` prints: id, pid, alive or dead, uptime.
#[must_use]
pub fn list_text(instances: &[Instance]) -> String {
    if instances.is_empty() {
        return "no pinout instances found\n".to_owned();
    }
    let width = instances
        .iter()
        .map(|i| i.app_id.len())
        .max()
        .unwrap_or(0)
        .max(2);
    let mut out = String::new();
    let _ = writeln!(
        out,
        "{:<width$}  {:>8}  {:<5}  UPTIME",
        "ID", "PID", "STATE"
    );
    for i in instances {
        let _ = writeln!(
            out,
            "{:<width$}  {:>8}  {:<5}  {}",
            i.app_id,
            i.pid,
            if i.alive { "alive" } else { "dead" },
            i.uptime.map_or_else(|| "-".to_owned(), format_uptime)
        );
    }
    out
}

/// `pinout list --json`: the document of
/// [`pinout_core::docschema::list_schema`].
#[must_use]
pub fn list_json(instances: &[Instance]) -> String {
    let items: Vec<serde_json::Value> = instances
        .iter()
        .map(|i| {
            serde_json::json!({
                "id": i.app_id,
                "pid": i.pid,
                "alive": i.alive,
                "uptime_s": i.uptime.map(|u| u.as_secs()),
            })
        })
        .collect();
    let doc = serde_json::json!({ "v": 1, "instances": items });
    let mut text = doc.to_string();
    text.push('\n');
    text
}

#[cfg(test)]
mod tests {
    #![allow(clippy::arithmetic_side_effects, reason = "test code")]
    use super::*;

    fn roots(dir: &Path) -> Roots {
        Roots {
            shm: dir.to_owned(),
            proc: PathBuf::from("/proc"),
        }
    }

    /// The pid of a process that has just been reaped.
    pub(crate) fn dead_pid() -> u32 {
        let mut child = std::process::Command::new("/bin/true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    fn inst(app: &str, pid: u32, alive: bool) -> Instance {
        Instance {
            app_id: app.to_owned(),
            pid,
            alive,
            uptime: None,
            queue: true,
            manifest: false,
        }
    }

    /// verifies: CLI-1c; spec: §14.2
    #[test]
    fn scan_finds_control_queues_and_tells_alive_from_dead() {
        let dir = tempfile::tempdir().unwrap();
        let me = std::process::id();
        let dead = dead_pid();
        for name in [
            format!("pinout_ctl_live_app_{me}"),
            format!("pinout_ctl_live_app_{me}.manifest"),
            format!("pinout_ctl_dead-one_{dead}"),
            // Not instances:
            format!("pinout_ctl_orphan_{dead}.manifest"),
            format!("pinout_ctl_live_app_{me}.manifest.tmp"),
            "pinout_ctl_nopid".to_owned(),
            "pinout_ctl__12".to_owned(),
            format!("pinout_gctl_live_app_{me}_tools"),
            format!("work_q_{me}"),
        ] {
            std::fs::write(dir.path().join(name), "").unwrap();
        }
        // The manifest of the live one is unreadable as such, which must
        // not make it look dead.
        let found = scan(&roots(dir.path()), false).unwrap();
        assert_eq!(found.len(), 2, "{found:#?}");
        let (d, l) = (&found[0], &found[1]);
        assert_eq!(
            (d.app_id.as_str(), d.pid, d.alive),
            ("dead-one", dead, false)
        );
        assert_eq!(d.uptime, None);
        // An id may contain `_`: the pid is matched at the end.
        assert_eq!((l.app_id.as_str(), l.pid, l.alive), ("live_app", me, true));
        assert!(l.queue && l.manifest);
        assert!(l.uptime.is_some());

        let with_orphans = scan(&roots(dir.path()), true).unwrap();
        assert_eq!(with_orphans.len(), 3);
        assert!(
            with_orphans
                .iter()
                .any(|i| i.app_id == "orphan" && !i.queue && i.manifest)
        );

        assert!(scan(&roots(Path::new("/nonexistent-pinout-shm")), false).is_err());
    }

    /// verifies: CLI-1c, NF-7a; spec: §14.2
    #[test]
    fn a_reused_pid_is_not_a_live_owner() {
        let dir = tempfile::tempdir().unwrap();
        let r = roots(dir.path());
        let me = std::process::id();
        std::fs::write(dir.path().join(format!("pinout_ctl_app_{me}")), "").unwrap();
        let start = process_start(&r.proc, me).unwrap();
        assert_eq!(process_start(&r.proc, me), Some(start));

        Manifest::new("app", me, start).write(dir.path()).unwrap();
        assert!(owner_alive(&r, "app", me));
        // The manifest was written by a process that started an hour
        // earlier: whoever has the pid now is someone else.
        Manifest::new("app", me, start - 3600)
            .write(dir.path())
            .unwrap();
        assert!(!owner_alive(&r, "app", me));
        assert!(!scan(&r, false).unwrap()[0].alive);

        // With the start in ticks since boot, that decides. A step of the
        // wall clock moves the boot time, and with it the start in seconds
        // since the epoch, by any amount: the owner is still alive.
        let ticks = start_ticks(&r.proc, me).unwrap();
        let mut m = Manifest::new("app", me, start - 3600);
        m.start_ticks = Some(ticks);
        m.write(dir.path()).unwrap();
        assert!(owner_alive(&r, "app", me));
        // And a process that started at another tick is someone else.
        m.start_time = start;
        m.start_ticks = Some(ticks + 1);
        m.write(dir.path()).unwrap();
        assert!(!owner_alive(&r, "app", me));

        // A live process that is not pinout does not count either.
        let mut sleeper = std::process::Command::new("/bin/sleep")
            .arg("600")
            .spawn()
            .unwrap();
        let pid = sleeper.id();
        // For a moment after `spawn` the kernel can still name the
        // executable of this process as the one of the child.
        let exe = |pid: &str| std::fs::read_link(r.proc.join(pid).join("exe")).ok();
        let started = std::time::Instant::now();
        while exe(&pid.to_string()) == exe("self") {
            assert!(started.elapsed() < Duration::from_secs(10));
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(!owner_alive(&r, "other", pid));
        // Unless the manifest names it by its start in ticks: the name of
        // the executable then does not matter.
        let ticks = start_ticks(&r.proc, pid).unwrap();
        let mut m = Manifest::new("other", pid, start);
        m.start_ticks = Some(ticks);
        m.write(dir.path()).unwrap();
        assert!(owner_alive(&r, "other", pid));
        m.start_ticks = Some(ticks + 1);
        m.write(dir.path()).unwrap();
        assert!(!owner_alive(&r, "other", pid));
        sleeper.kill().unwrap();
        sleeper.wait().unwrap();
    }

    /// verifies: CLI-1c; spec: §14.2
    #[test]
    fn uptime_and_parent_come_from_proc() {
        let proc = Path::new("/proc");
        let me = std::process::id();
        let up = uptime(proc, me).unwrap();
        assert!(up < Duration::from_secs(3600));
        assert_eq!(uptime(proc, dead_pid()), None);
        let mut child = std::process::Command::new("/bin/sleep")
            .arg("600")
            .spawn()
            .unwrap();
        assert_eq!(parent_pid(proc, child.id()), Some(me));
        child.kill().unwrap();
        child.wait().unwrap();
    }

    /// verifies: CLI-1g; spec: §14.1
    #[test]
    fn targets_parse() {
        assert_eq!(
            Target::parse("demo_eu-1").unwrap(),
            Target {
                app_id: "demo_eu-1".into(),
                pid: None
            }
        );
        assert_eq!(
            Target::parse("demo:4242").unwrap(),
            Target {
                app_id: "demo".into(),
                pid: Some(4242)
            }
        );
        for bad in [
            "", ":12", "demo:", "demo:x", "demo:0", "Demo", "a b", "a:1:2",
        ] {
            assert!(
                matches!(Target::parse(bad), Err(TargetError::Syntax(_))),
                "{bad:?}"
            );
        }
    }

    /// verifies: CLI-1g; spec: §14.1
    #[test]
    fn resolution_never_guesses() {
        let all = [
            inst("solo", 1, true),
            inst("deadsolo", 2, false),
            inst("twin", 10, true),
            inst("twin", 11, true),
            inst("mixed", 20, true),
            inst("mixed", 21, false),
            inst("mixed", 22, false),
        ];
        let get = |t: &str, prefer| resolve(&Target::parse(t).unwrap(), &all, prefer);
        // One instance: that one, whatever its state.
        assert_eq!(get("solo", Prefer::Alive).unwrap().pid, 1);
        assert_eq!(get("deadsolo", Prefer::Alive).unwrap().pid, 2);
        assert_eq!(get("solo", Prefer::Dead).unwrap().pid, 1);
        // Several live ones: listed, not guessed.
        let Err(TargetError::Ambiguous { app_id, candidates }) = get("twin", Prefer::Alive) else {
            panic!("should be ambiguous");
        };
        assert_eq!(app_id, "twin");
        assert_eq!(
            candidates.iter().map(|c| c.pid).collect::<Vec<_>>(),
            [10, 11]
        );
        // The pid settles it.
        assert_eq!(get("twin:11", Prefer::Alive).unwrap().pid, 11);
        assert_eq!(
            get("twin:12", Prefer::Alive),
            Err(TargetError::NotFound("twin:12".into()))
        );
        // One live among dead ones: commands mean the live one; `clean`
        // has two dead candidates and must ask.
        assert_eq!(get("mixed", Prefer::Alive).unwrap().pid, 20);
        assert!(matches!(
            get("mixed", Prefer::Dead),
            Err(TargetError::Ambiguous { .. })
        ));
        assert_eq!(get("mixed:22", Prefer::Dead).unwrap().pid, 22);
        assert_eq!(
            get("none", Prefer::Alive),
            Err(TargetError::NotFound("none".into()))
        );
        let e = get("twin", Prefer::Alive).unwrap_err().to_string();
        assert_eq!(
            e,
            "several instances of `twin` found; name one as twin:<pid>"
        );
    }

    /// verifies: CLI-1c; spec: §14.2
    #[test]
    fn list_output() {
        let mut a = inst("demo_eu1", 4242, true);
        a.uptime = Some(Duration::from_secs(2 * 3600 + 5 * 60 + 9));
        let b = inst("board", 77, false);
        assert_eq!(
            list_text(&[b.clone(), a.clone()]),
            "ID             PID  STATE  UPTIME\n\
             board           77  dead   -\n\
             demo_eu1      4242  alive  2h 5m\n"
        );
        assert_eq!(list_text(&[]), "no pinout instances found\n");
        let v: serde_json::Value = serde_json::from_str(&list_json(&[b, a])).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"v": 1, "instances": [
                {"id": "board", "pid": 77, "alive": false, "uptime_s": null},
                {"id": "demo_eu1", "pid": 4242, "alive": true, "uptime_s": 7509},
            ]})
        );
        let schema = pinout_core::docschema::list_schema(true);
        let valid =
            |doc: &serde_json::Value| jsonschema::validator_for(&schema).unwrap().is_valid(doc);
        assert!(valid(&v));
        assert_eq!(list_json(&[]), "{\"v\":1,\"instances\":[]}\n");
        assert!(!valid(&serde_json::json!([])));
        for (secs, text) in [
            (12, "12s"),
            (423, "7m 3s"),
            (4 * 86_400 + 3 * 3600 + 5, "4d 3h"),
        ] {
            assert_eq!(format_uptime(Duration::from_secs(secs)), text);
        }
    }
}
