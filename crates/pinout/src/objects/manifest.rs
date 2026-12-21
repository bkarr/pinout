//! The manifest (spec §5.5): a text file next to the control queue that
//! records what an application instance has created, so that `clean` and
//! the emergency cleanup know exactly what to remove (NF-7a).
//!
//! ```text
//! pinout demo_eu1 4242 1797069600            header: app id, pinout's pid, its start time
//! queue pinout_ctl_demo_eu1_4242 control control
//! queue work_q_4242 owned work_q              <kind> <physical name> <ownership> <logical name>
//! map registry exported registry
//! access workers registry rw                  access <group> <map> r|rw|w
//! proc server 3 48211                         proc <group> <index> <pid>
//! ```
//!
//! The ownership word is `owned`, `exported`, `persist` (an exported
//! object that is kept), `imported`, `runtime` or `control`. Lines of a
//! type this version does not know are skipped, so an older `pinout clean`
//! can read a newer manifest.
//!
//! The start time is the start of the pinout **process** in seconds since
//! the epoch, as [`crate::discover::process_start`] computes it. It tells a
//! live owner from an unrelated process that was later given the same pid.
//! It moves with the wall clock, which may be stepped while pinout runs, so
//! the line `start <ticks>` gives the start in clock ticks since boot
//! ([`crate::discover::start_ticks`]), which nothing moves; readers use it
//! when it is there.

use std::io;
use std::path::{Path, PathBuf};

/// The suffix of a manifest's file name.
pub const SUFFIX: &str = ".manifest";

/// What pinout may do with an object at the end.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Created by the instance and private to it; destroyed.
    Owned,
    /// Created by the instance for others; destroyed.
    Exported,
    /// An exported object marked `persist`; never destroyed.
    Persist,
    /// Created by someone else; never destroyed.
    Imported,
    /// Created by pinout while running (SO-5); destroyed.
    Runtime,
    /// A control queue; destroyed last.
    Control,
}

impl Role {
    /// The word in the manifest.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Owned => "owned",
            Self::Exported => "exported",
            Self::Persist => "persist",
            Self::Imported => "imported",
            Self::Runtime => "runtime",
            Self::Control => "control",
        }
    }

    fn parse(word: &str) -> Option<Self> {
        Some(match word {
            "owned" => Self::Owned,
            "exported" => Self::Exported,
            "persist" => Self::Persist,
            "imported" => Self::Imported,
            "runtime" => Self::Runtime,
            "control" => Self::Control,
            _ => return None,
        })
    }

    /// True if cleanup destroys objects of this role (spec §15.3 step 3).
    #[must_use]
    pub const fn destroyed(self) -> bool {
        matches!(
            self,
            Self::Owned | Self::Exported | Self::Runtime | Self::Control
        )
    }
}

/// One object.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectLine {
    /// Kind name: `queue`, `map`.
    pub kind: String,
    /// Physical name in `/dev/shm`.
    pub physical: String,
    /// Ownership.
    pub role: Role,
    /// Logical name.
    pub logical: String,
}

/// The commands a group may send on its own control queue (§8.1, I-6),
/// and whether they wait for approval (I-7).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AllowLine {
    /// The group.
    pub group: String,
    /// Its `control.allow`, in order.
    pub commands: Vec<String>,
    /// `control.approve`.
    pub approve: bool,
}

/// One map a group may access (§11.3).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccessLine {
    /// The group.
    pub group: String,
    /// Logical name of the map.
    pub map: String,
    /// May it read? (`get`, `dump`)
    pub read: bool,
    /// May it write?
    pub write: bool,
}

/// One live process instance.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcLine {
    /// The group.
    pub group: String,
    /// Slot index.
    pub index: u32,
    /// The process's pid, which is also its process group.
    pub pid: u32,
}

/// Why a manifest could not be read.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ManifestError {
    /// The first line is not a header.
    #[error("not a pinout manifest: bad header line")]
    Header,
}

/// A manifest in memory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Manifest {
    /// Application id.
    pub app_id: String,
    /// pinout's pid.
    pub pid: u32,
    /// Start of the pinout process, seconds since the epoch.
    pub start_time: u64,
    /// Start of the pinout process in clock ticks since boot: the `start`
    /// line, absent from the manifests of older versions.
    pub start_ticks: Option<u64>,
    /// Objects, in creation order.
    pub objects: Vec<ObjectLine>,
    /// Map access rights.
    pub access: Vec<AccessLine>,
    /// `allow` lines.
    pub allow: Vec<AllowLine>,
    /// Live process instances.
    pub procs: Vec<ProcLine>,
}

fn word_ok(s: &str) -> bool {
    !s.is_empty() && !s.contains(char::is_whitespace)
}

impl Manifest {
    /// An empty manifest.
    #[must_use]
    pub fn new(app_id: &str, pid: u32, start_time: u64) -> Self {
        Self {
            app_id: app_id.to_owned(),
            pid,
            start_time,
            start_ticks: None,
            objects: Vec::new(),
            access: Vec::new(),
            allow: Vec::new(),
            procs: Vec::new(),
        }
    }

    /// The manifest's file name: the control queue's name plus `.manifest`.
    #[must_use]
    pub fn file_name(app_id: &str, pid: u32) -> String {
        format!(
            "{}{SUFFIX}",
            pinout_core::objects::control_queue_name(app_id, pid)
        )
    }

    /// This manifest's path in `dir` (normally `/dev/shm`).
    #[must_use]
    pub fn path_in(&self, dir: &Path) -> PathBuf {
        dir.join(Self::file_name(&self.app_id, self.pid))
    }

    /// Records an object. An object with the same physical name is
    /// replaced.
    pub fn add_object(&mut self, line: ObjectLine) {
        self.remove_object(&line.physical);
        self.objects.push(line);
    }

    /// Forgets an object. Returns true if it was recorded.
    pub fn remove_object(&mut self, physical: &str) -> bool {
        let before = self.objects.len();
        self.objects.retain(|o| o.physical != physical);
        self.objects.len() != before
    }

    /// Records the process of a slot, replacing an earlier one.
    pub fn set_proc(&mut self, group: &str, index: u32, pid: u32) {
        self.remove_proc(group, index);
        self.procs.push(ProcLine {
            group: group.to_owned(),
            index,
            pid,
        });
    }

    /// Forgets the process of a slot (it has been reaped). Returns true if
    /// one was recorded.
    pub fn remove_proc(&mut self, group: &str, index: u32) -> bool {
        let before = self.procs.len();
        self.procs
            .retain(|p| !(p.group == group && p.index == index));
        self.procs.len() != before
    }

    /// The physical names cleanup destroys, in order: owned, exported and
    /// run-time objects in reverse order of creation, then the control
    /// queues (spec §5.3, §15.3).
    #[must_use]
    pub fn destroy_order(&self) -> Vec<&ObjectLine> {
        let (control, others): (Vec<&ObjectLine>, Vec<&ObjectLine>) = self
            .objects
            .iter()
            .rev()
            .filter(|o| o.role.destroyed())
            .partition(|o| o.role == Role::Control);
        others.into_iter().chain(control).collect()
    }

    /// The manifest as text. Entries that could not be read back (a name
    /// with white space, which validation never lets through) are left out
    /// rather than written as a line that would be misread.
    #[must_use]
    pub fn render(&self) -> String {
        use std::fmt::Write as _;
        let mut out = format!("pinout {} {} {}\n", self.app_id, self.pid, self.start_time);
        if let Some(ticks) = self.start_ticks {
            let _ = writeln!(out, "start {ticks}");
        }
        for o in &self.objects {
            if word_ok(&o.kind) && word_ok(&o.physical) && !o.logical.contains('\n') {
                let _ = writeln!(
                    out,
                    "{} {} {} {}",
                    o.kind,
                    o.physical,
                    o.role.as_str(),
                    o.logical
                );
            }
        }
        for a in &self.access {
            if word_ok(&a.group) && word_ok(&a.map) {
                let mode = match (a.read, a.write) {
                    (true, true) => "rw",
                    (false, true) => "w",
                    _ => "r",
                };
                let _ = writeln!(out, "access {} {} {mode}", a.group, a.map);
            }
        }
        for a in &self.allow {
            let commands = a.commands.join(",");
            if word_ok(&a.group) && !a.commands.is_empty() && word_ok(&commands) {
                let held = if a.approve { " approve" } else { "" };
                let _ = writeln!(out, "allow {} {commands}{held}", a.group);
            }
        }
        for p in &self.procs {
            if word_ok(&p.group) {
                let _ = writeln!(out, "proc {} {} {}", p.group, p.index, p.pid);
            }
        }
        out
    }

    /// Reads a manifest from text. Lines that are not understood are
    /// skipped.
    ///
    /// # Errors
    ///
    /// The header line is missing or malformed.
    pub fn parse(text: &str) -> Result<Self, ManifestError> {
        let mut lines = text.lines();
        let header: Vec<&str> = lines
            .next()
            .unwrap_or_default()
            .split_whitespace()
            .collect();
        let ["pinout", app_id, pid, start] = header.as_slice() else {
            return Err(ManifestError::Header);
        };
        let pid = pid.parse().map_err(|_| ManifestError::Header)?;
        let start = start.parse().map_err(|_| ManifestError::Header)?;
        let mut m = Self::new(app_id, pid, start);
        for line in lines {
            let mut words = line.split_whitespace();
            if let (Some("start"), Some(ticks), None) = (words.next(), words.next(), words.next()) {
                if let Ok(ticks) = ticks.parse() {
                    m.start_ticks = Some(ticks);
                }
                continue;
            }
            let mut words = line.split_whitespace();
            if let (Some("allow"), Some(group), Some(commands), approve, None) = (
                words.next(),
                words.next(),
                words.next(),
                words.next(),
                words.next(),
            ) {
                if matches!(approve, None | Some("approve")) {
                    m.allow.push(AllowLine {
                        group: group.to_owned(),
                        commands: commands.split(',').map(str::to_owned).collect(),
                        approve: approve.is_some(),
                    });
                }
                continue;
            }
            let mut words = line.split_whitespace();
            let (Some(first), Some(second), Some(third)) =
                (words.next(), words.next(), words.next())
            else {
                continue;
            };
            let fourth = words.next();
            match (first, fourth) {
                ("proc", Some(pid)) => {
                    if let (Ok(index), Ok(pid), None) = (third.parse(), pid.parse(), words.next()) {
                        m.procs.push(ProcLine {
                            group: second.to_owned(),
                            index,
                            pid,
                        });
                    }
                }
                ("access", Some(mode @ ("r" | "rw" | "w"))) => {
                    if words.next().is_none() {
                        m.access.push(AccessLine {
                            group: second.to_owned(),
                            map: third.to_owned(),
                            read: mode != "w",
                            write: mode != "r",
                        });
                    }
                }
                ("proc" | "access", _) => {}
                (kind, Some(_)) => {
                    let Some(role) = Role::parse(third) else {
                        continue;
                    };
                    // The logical name is the rest of the line.
                    let logical = line
                        .splitn(4, char::is_whitespace)
                        .nth(3)
                        .unwrap_or_default()
                        .trim();
                    m.objects.push(ObjectLine {
                        kind: kind.to_owned(),
                        physical: second.to_owned(),
                        role,
                        logical: logical.to_owned(),
                    });
                }
                _ => {}
            }
        }
        Ok(m)
    }

    /// Writes the manifest into `dir` atomically: to a temporary file, then
    /// a rename over the old one, so a reader sees the old manifest or the
    /// new one, never half of either.
    ///
    /// Callers coalesce process changes, so this is called for them at most
    /// once per 100 ms (spec §5.5).
    pub fn write(&self, dir: &Path) -> io::Result<()> {
        let path = self.path_in(dir);
        let mut tmp = path.clone().into_os_string();
        tmp.push(".tmp");
        let tmp = PathBuf::from(tmp);
        std::fs::write(&tmp, self.render())?;
        std::fs::rename(&tmp, &path).inspect_err(|_| {
            let _ = std::fs::remove_file(&tmp);
        })
    }

    /// Reads a manifest file.
    ///
    /// # Errors
    ///
    /// The file cannot be read, or is not a manifest
    /// ([`io::ErrorKind::InvalidData`]).
    pub fn read(path: &Path) -> io::Result<Self> {
        let text = std::fs::read_to_string(path)?;
        Self::parse(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    }

    /// Reads the manifest of an instance from `dir`; `None` if there is
    /// none or it cannot be read.
    #[must_use]
    pub fn read_for(dir: &Path, app_id: &str, pid: u32) -> Option<Self> {
        Self::read(&dir.join(Self::file_name(app_id, pid)))
            .ok()
            .filter(|m| m.app_id == app_id && m.pid == pid)
    }

    /// Removes the manifest file from `dir`. A missing file is not an
    /// error.
    pub fn remove(&self, dir: &Path) -> io::Result<()> {
        match std::fs::remove_file(self.path_in(dir)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(e),
            _ => Ok(()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Manifest {
        let mut m = Manifest::new("demo_eu1", 4242, 1_797_069_600);
        for (kind, physical, role, logical) in [
            (
                "queue",
                "pinout_ctl_demo_eu1_4242",
                Role::Control,
                "control",
            ),
            (
                "queue",
                "pinout_gctl_demo_eu1_4242_tools",
                Role::Control,
                "tools",
            ),
            ("queue", "work_q_4242", Role::Owned, "work_q"),
            ("map", "registry", Role::Exported, "registry"),
            ("map", "settings", Role::Persist, "settings"),
            ("queue", "demo_in", Role::Imported, "in_q"),
            ("queue", "pinout_rt_demo_eu1_4242_1", Role::Runtime, "tap 1"),
        ] {
            m.add_object(ObjectLine {
                kind: kind.into(),
                physical: physical.into(),
                role,
                logical: logical.into(),
            });
        }
        m.access.push(AccessLine {
            group: "workers".into(),
            map: "registry".into(),
            read: true,
            write: true,
        });
        m.access.push(AccessLine {
            group: "viewer".into(),
            map: "registry".into(),
            read: true,
            write: false,
        });
        m.allow.push(AllowLine {
            group: "tools".into(),
            commands: vec!["status".into(), "restart".into()],
            approve: true,
        });
        m.allow.push(AllowLine {
            group: "viewer".into(),
            commands: vec!["describe".into()],
            approve: false,
        });
        m.set_proc("server", 3, 48211);
        m.set_proc("client", 0, 48300);
        m.start_ticks = Some(51_342);
        m
    }

    /// verifies: NF-7a, CLI-1d; spec: §5.5
    #[test]
    fn text_format_is_the_documented_one() {
        assert_eq!(
            sample().render(),
            "pinout demo_eu1 4242 1797069600\n\
             start 51342\n\
             queue pinout_ctl_demo_eu1_4242 control control\n\
             queue pinout_gctl_demo_eu1_4242_tools control tools\n\
             queue work_q_4242 owned work_q\n\
             map registry exported registry\n\
             map settings persist settings\n\
             queue demo_in imported in_q\n\
             queue pinout_rt_demo_eu1_4242_1 runtime tap 1\n\
             access workers registry rw\n\
             access viewer registry r\n\
             allow tools status,restart approve\n\
             allow viewer describe\n\
             proc server 3 48211\n\
             proc client 0 48300\n"
        );
    }

    /// verifies: NF-7a; spec: §5.5
    #[test]
    fn round_trip() {
        let m = sample();
        assert_eq!(Manifest::parse(&m.render()).unwrap(), m);
        let empty = Manifest::new("a", 1, 0);
        assert_eq!(Manifest::parse(&empty.render()).unwrap(), empty);
    }

    /// verifies: NF-7a; spec: §5.5
    #[test]
    fn unknown_and_damaged_lines_are_skipped() {
        let text = "pinout demo 7 100\n\
                    queue q_7 owned q\n\
                    lock /run/lock/demo 7\n\
                    future-line a b c d e\n\
                    proc server x 12\n\
                    proc server 1 12 extra\n\
                    proc server 2 13\n\
                    access g m rwx\n\
                    allow g status maybe\n\
                    allow g\n\
                    allow g status approve extra\n\
                    allow agent status,restart\n\
                    queue only-two\n\
                    \n\
                    map m_7 borrowed m\n";
        let m = Manifest::parse(text).unwrap();
        assert_eq!(m.objects.len(), 1);
        assert_eq!(m.objects[0].physical, "q_7");
        assert_eq!(
            m.procs,
            [ProcLine {
                group: "server".into(),
                index: 2,
                pid: 13
            }]
        );
        assert!(m.access.is_empty());
        assert_eq!(
            m.allow,
            [AllowLine {
                group: "agent".into(),
                commands: vec!["status".into(), "restart".into()],
                approve: false,
            }]
        );

        for bad in [
            "",
            "queue q owned q\n",
            "pinout demo x 1\n",
            "pinout demo 1\n",
            "pinout a 1 2 3\n",
        ] {
            assert_eq!(Manifest::parse(bad), Err(ManifestError::Header), "{bad:?}");
        }
    }

    /// verifies: SO-4, CLI-1d; spec: §15.3
    #[test]
    fn destroy_order_is_reverse_creation_with_control_queues_last() {
        let m = sample();
        let names: Vec<&str> = m
            .destroy_order()
            .iter()
            .map(|o| o.physical.as_str())
            .collect();
        // Persistent and imported objects are never in the list.
        assert_eq!(
            names,
            [
                "pinout_rt_demo_eu1_4242_1",
                "registry",
                "work_q_4242",
                "pinout_gctl_demo_eu1_4242_tools",
                "pinout_ctl_demo_eu1_4242",
            ]
        );
    }

    /// verifies: NF-7a; spec: §5.5
    #[test]
    fn proc_and_object_lines_are_replaced_and_removed() {
        let mut m = sample();
        m.set_proc("server", 3, 50000);
        assert_eq!(m.procs.iter().filter(|p| p.group == "server").count(), 1);
        assert_eq!(m.procs.last().unwrap().pid, 50000);
        assert!(m.remove_proc("server", 3));
        assert!(!m.remove_proc("server", 3));
        assert!(m.remove_object("work_q_4242"));
        assert!(!m.remove_object("work_q_4242"));
    }

    /// verifies: NF-7a; spec: §5.5
    #[test]
    fn written_atomically_and_read_back() {
        let dir = tempfile::tempdir().unwrap();
        let mut m = sample();
        m.write(dir.path()).unwrap();
        let path = dir.path().join("pinout_ctl_demo_eu1_4242.manifest");
        assert_eq!(m.path_in(dir.path()), path);
        assert_eq!(Manifest::read(&path).unwrap(), m);
        // A rewrite replaces the file and leaves no temporary behind.
        m.remove_proc("client", 0);
        m.write(dir.path()).unwrap();
        assert_eq!(Manifest::read_for(dir.path(), "demo_eu1", 4242).unwrap(), m);
        let names: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(names, ["pinout_ctl_demo_eu1_4242.manifest"]);
        assert!(Manifest::read_for(dir.path(), "demo_eu1", 1).is_none());

        m.remove(dir.path()).unwrap();
        m.remove(dir.path()).unwrap();
        assert!(!path.exists());
        std::fs::write(&path, "garbage").unwrap();
        assert_eq!(
            Manifest::read(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }
}
