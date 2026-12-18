//! Timers (DESIGN §6.1): one task holds every timer the core has set and
//! sends [`Event::Timer`] when one is due.
//!
//! A timer is never cancelled. Setting a key again replaces the earlier
//! setting here, and the core ignores an epoch that is no longer current,
//! so a late timer is harmless.

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::Arc;

use pinout_core::event::{Epoch, Event, Time, TimerKey};
use tokio::sync::mpsc;

use super::Ctx;

/// One [`pinout_core::Effect::SetTimer`].
pub type Setting = (TimerKey, Epoch, Time);

/// Runs until the sender is dropped.
pub async fn run(ctx: Arc<Ctx>, mut rx: mpsc::UnboundedReceiver<Setting>) {
    // The latest epoch of each key that has not fired yet. Heap entries
    // whose epoch is not the latest are stale and are skipped.
    let mut latest: HashMap<TimerKey, Epoch> = HashMap::new();
    let mut heap: BinaryHeap<Reverse<(Time, TimerKey, Epoch)>> = BinaryHeap::new();
    loop {
        let next = heap
            .peek()
            .and_then(|Reverse((at, _, _))| ctx.origin.checked_add(at.since_origin()));
        tokio::select! {
            setting = rx.recv() => {
                let Some((key, epoch, at)) = setting else { return };
                latest.insert(key, epoch);
                heap.push(Reverse((at, key, epoch)));
            }
            () = async {
                match next {
                    Some(at) => tokio::time::sleep_until(at).await,
                    None => std::future::pending().await,
                }
            }, if !heap.is_empty() => {
                let Some(Reverse((_, key, epoch))) = heap.pop() else { continue };
                if latest.get(&key) == Some(&epoch) {
                    latest.remove(&key);
                    ctx.send(Event::Timer(key, epoch)).await;
                }
            }
        }
    }
}
