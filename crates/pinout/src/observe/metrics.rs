//! Object and instance metrics (spec §12.3, I-3) and the runtime's part
//! of the status and describe documents (spec §12.5).
//!
//! ```text
//! sampler task ── every sample_interval ──► one sample per object ──► ring of 60
//! status / describe ──► gather(): a fresh sample as `latest`, the ring as `history`,
//!                       per-instance memory and CPU from /proc, drop counters
//! ```

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use pinout_core::objects::ObjectKind;
use pinout_core::status::{
    FanoutDrops, ObjectInput, ObjectSample, OutputTapDrops, ResourcesDoc, RuntimeInput, SlotInput,
};

use super::time::unix_millis;
use crate::exec::{Ctx, lock};
use crate::os::sys;

/// Samples kept per object (spec §12.3).
pub const HISTORY: usize = 60;

/// The samples of every object, by logical name.
#[derive(Debug, Default)]
pub struct Samples {
    rings: Mutex<HashMap<String, VecDeque<ObjectSample>>>,
}

fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// One sample of one object, taken now. `None` if the object cannot be
/// read (it has just been destroyed, or the kind has no metrics).
#[must_use]
pub fn sample(kind: ObjectKind, physical: &str) -> Option<ObjectSample> {
    let m = shr::kind_by_name(kind.as_str())?.metrics(physical).ok()?;
    Some(ObjectSample {
        at_ms: unix_millis(SystemTime::now()),
        count: u64::try_from(m.count).ok(),
        idle_ms: m.idle.map(millis),
        head_age_ms: m.head_age.map(millis),
        size_bytes: m.size,
    })
}

impl Samples {
    /// Takes one sample of every object and keeps the last [`HISTORY`]
    /// of each. Objects that no longer exist are forgotten. Blocking.
    pub fn take(&self, objects: &[(String, ObjectKind, String)]) {
        let fresh: Vec<(String, Option<ObjectSample>)> = objects
            .iter()
            .map(|(logical, kind, physical)| (logical.clone(), sample(*kind, physical)))
            .collect();
        let mut rings = lock(&self.rings);
        rings.retain(|name, _| objects.iter().any(|(logical, _, _)| logical == name));
        for (logical, s) in fresh {
            let Some(s) = s else { continue };
            let ring = rings.entry(logical).or_default();
            while ring.len() >= HISTORY {
                ring.pop_front();
            }
            ring.push_back(s);
        }
    }

    /// The samples of one object, oldest first.
    #[must_use]
    pub fn history(&self, logical: &str) -> Vec<ObjectSample> {
        lock(&self.rings)
            .get(logical)
            .map(|r| r.iter().cloned().collect())
            .unwrap_or_default()
    }
}

/// The sampler task: one sample of every object per `interval`.
pub async fn sampler(ctx: Arc<Ctx>, interval: Duration) {
    let interval = interval.max(Duration::from_millis(10));
    loop {
        tokio::time::sleep(interval).await;
        let c = Arc::clone(&ctx);
        let _ = tokio::task::spawn_blocking(move || {
            let objects = c.objects.existing();
            if !objects.is_empty() {
                c.samples.take(&objects);
            }
        })
        .await;
    }
}

/// Resident memory and CPU time of a process, from `/proc`.
fn process_resources(pid: u32) -> ResourcesDoc {
    let mut out = ResourcesDoc::default();
    let dir = format!("/proc/{pid}");
    if let Ok(status) = std::fs::read_to_string(format!("{dir}/status")) {
        let rss = status
            .lines()
            .find_map(|l| l.strip_prefix("VmRSS:"))
            .and_then(|v| v.split_whitespace().next())
            .and_then(|v| v.parse::<u64>().ok());
        // The kernel says `kB` and means 1024 bytes.
        out.rss_bytes = rss.map(|kb| kb.saturating_mul(1024));
    }
    if let Ok(stat) = std::fs::read_to_string(format!("{dir}/stat")) {
        // utime and stime: fields 14 and 15 of proc(5), counted after the
        // command name, which may itself contain spaces.
        let fields: Vec<&str> = stat
            .rsplit_once(')')
            .map(|(_, rest)| rest.split_whitespace().collect())
            .unwrap_or_default();
        let ticks = |i: usize| fields.get(i).and_then(|v| v.parse::<u64>().ok());
        if let (Some(user), Some(system)) = (ticks(11), ticks(12)) {
            let per_second = sys::clock_ticks().max(1);
            let ms = user
                .saturating_add(system)
                .saturating_mul(1000)
                .checked_div(per_second)
                .unwrap_or(0);
            out.cpu_ms = Some(ms);
        }
    }
    out
}

/// The runtime's part of a status or describe document: a fresh sample
/// of every object with its history, what `/proc` says about every
/// instance, and the dropped-notification count. Blocking.
#[must_use]
pub fn gather(ctx: &Ctx) -> RuntimeInput {
    let objects = ctx
        .objects
        .existing()
        .into_iter()
        .map(|(logical, kind, physical)| {
            let history = ctx.samples.history(&logical);
            let latest = sample(kind, &physical)
                .or_else(|| history.last().cloned())
                .unwrap_or_default();
            ObjectInput {
                logical,
                latest,
                history,
            }
        })
        .collect();
    let live: Vec<(String, u32, u32)> = lock(&ctx.instances)
        .values()
        .filter(|i| i.process.exit_status().is_none())
        .map(|i| (i.plan.group_name.clone(), i.plan.index, i.process.pid()))
        .collect();
    let slots = live
        .into_iter()
        .map(|(group, index, pid)| SlotInput {
            group,
            index,
            resources: process_resources(pid),
            ..SlotInput::default()
        })
        .collect();
    RuntimeInput {
        notifications_dropped: ctx.notifier.dropped(),
        objects,
        slots,
        fanout_drops: ctx
            .fanouts
            .drops()
            .into_iter()
            .map(|(fanout, output, dropped)| FanoutDrops {
                fanout,
                output,
                dropped,
            })
            .collect(),
        output_tap_drops: crate::exec::tap::output_drops(ctx)
            .into_iter()
            .map(|(tap, dropped)| OutputTapDrops { tap, dropped })
            .collect(),
    }
}

#[cfg(test)]
mod tests {
    use shr::testing::ShmGuard;
    use shr::{Map, Mode, Queue};

    use super::*;

    /// verifies: I-3; spec: §12.3
    #[test]
    fn samples_are_kept_in_a_ring_of_sixty() {
        let q = ShmGuard::new();
        let m = ShmGuard::new();
        let queue = Queue::create(q.name(), 8, Mode::ReadWrite).unwrap();
        let map = Map::create(m.name(), 0).unwrap();
        queue.add(b"one").unwrap();
        queue.add(b"two").unwrap();
        map.put(b"k", b"v").unwrap();
        let objects = vec![
            ("work".to_owned(), ObjectKind::Queue, q.name().to_owned()),
            ("board".to_owned(), ObjectKind::Map, m.name().to_owned()),
        ];
        let samples = Samples::default();
        for _ in 0..HISTORY + 5 {
            samples.take(&objects);
        }
        let work = samples.history("work");
        assert_eq!(work.len(), HISTORY);
        assert_eq!(work.last().unwrap().count, Some(2));
        let board = samples.history("board");
        assert_eq!(board.last().unwrap().count, Some(1));
        // A map has a size: whole pages of shared memory. A queue has none.
        let size = board.last().unwrap().size_bytes.unwrap();
        assert!(size > 0 && size % 4096 == 0, "{size}");
        assert_eq!(work.last().unwrap().size_bytes, None);
        assert!(work.first().unwrap().at_ms <= work.last().unwrap().at_ms);

        // An object that is gone is forgotten.
        samples.take(&objects[..1]);
        assert!(samples.history("board").is_empty());
        assert!(sample(ObjectKind::Queue, "pinout_no_such_object").is_none());
    }

    /// verifies: O-5; spec: §12.5
    #[test]
    fn a_process_reports_memory_and_cpu() {
        let r = process_resources(std::process::id());
        let rss = r.rss_bytes.unwrap();
        // In bytes, not in kB: no test program lives in 256 KiB.
        assert!(rss > 256 * 1024 && rss % 1024 == 0, "{rss}");
        assert!(r.cpu_ms.is_some());
        assert_eq!(process_resources(u32::MAX - 1), ResourcesDoc::default());
    }
}
