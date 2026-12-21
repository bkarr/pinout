//! The executor's side of the shared objects (spec §5.3, §5.5): creating
//! and destroying them for the core, and keeping the manifest file up to
//! date.
//!
//! The manifest in memory is shared with `main`, which uses its copy for
//! the emergency cleanup if the supervisor is lost (spec §15.2). Changes
//! to the `proc` lines are written at most once per 100 ms.

use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use pinout_core::control::Source;
use pinout_core::event::{Event, ManifestChange, ObjectFailure, ObjectSet as Plan, RuntimeQueue};
use pinout_core::objects::ObjectKind;
use pinout_core::plan::ObjectPlan;
use tokio::sync::Notify;

use super::{Ctx, lock};
use crate::board;
use crate::control::reader::Reader;
use crate::exit::ExitCode;
use crate::objects::manifest::{AccessLine, AllowLine, Manifest, ObjectLine, Role};
use crate::objects::{self, ControlQueue, CreateError, ObjectSet};

/// The least time between two writes of the manifest for process changes
/// (spec §5.5).
pub const MANIFEST_INTERVAL: Duration = Duration::from_millis(100);

/// The manifest and what has happened to its file.
#[derive(Debug)]
pub struct ManifestState {
    /// The manifest.
    pub manifest: Manifest,
    /// True from the moment object creation begins: from then on there
    /// may be something to clean up.
    pub active: bool,
    /// True if the memory copy is newer than the file.
    dirty: bool,
    /// True once the file has been removed for good.
    closed: bool,
}

/// The manifest, shared between the runtime and `main`.
pub type SharedManifest = Arc<Mutex<ManifestState>>;

/// A new, empty manifest for this pinout.
#[must_use]
pub fn new_manifest(
    app_id: &str,
    pid: u32,
    start_time: u64,
    start_ticks: Option<u64>,
) -> SharedManifest {
    let mut manifest = Manifest::new(app_id, pid, start_time);
    manifest.start_ticks = start_ticks;
    Arc::new(Mutex::new(ManifestState {
        manifest,
        active: false,
        dirty: false,
        closed: false,
    }))
}

/// The objects of the running application.
#[derive(Debug)]
pub struct Objects {
    /// The manifest.
    pub manifest: SharedManifest,
    /// Where objects and the manifest live: `/dev/shm`.
    pub shm: PathBuf,
    /// Warn below this much free space (SO-7a).
    pub warn_free: u64,
    /// The directory probed before anything is created (SO-7): `shm`.
    probe: PathBuf,
    set: Mutex<Option<ObjectSet>>,
    /// The configured objects that exist now, in creation order.
    plans: Mutex<Vec<ObjectPlan>>,
    readers: Mutex<Vec<Reader>>,
    changed: Notify,
    /// Set when a snapshot at shutdown failed: the exit code becomes 2
    /// (spec §11.2).
    snapshot_failed: AtomicBool,
}

/// The directory whose writability is probed before objects are created.
/// Debug builds let a test point it elsewhere (the scenario "`/dev/shm`
/// is not writable" needs a directory that is not); a release binary has
/// no such switch.
fn probe_dir(shm: &std::path::Path) -> PathBuf {
    #[cfg(debug_assertions)]
    if let Some(dir) = std::env::var_os("PINOUT_FAULT_SHM_DIR") {
        return PathBuf::from(dir);
    }
    shm.to_owned()
}

impl Objects {
    /// Nothing created yet.
    #[must_use]
    pub fn new(manifest: SharedManifest, warn_free: u64) -> Self {
        let shm = PathBuf::from(shr::SHM_DIR);
        Self {
            manifest,
            probe: probe_dir(&shm),
            shm,
            warn_free,
            set: Mutex::new(None),
            plans: Mutex::new(Vec::new()),
            readers: Mutex::new(Vec::new()),
            changed: Notify::new(),
            snapshot_failed: AtomicBool::new(false),
        }
    }

    /// The configured objects that exist now: logical name, kind and
    /// physical name, in creation order.
    #[must_use]
    pub fn existing(&self) -> Vec<(String, ObjectKind, String)> {
        lock(&self.plans)
            .iter()
            .map(|p| (p.name.clone(), p.kind, p.physical.text.clone()))
            .collect()
    }

    /// True if a snapshot at shutdown failed.
    #[must_use]
    pub fn snapshot_failed(&self) -> bool {
        self.snapshot_failed.load(Ordering::Acquire)
    }

    /// Replaces the manifest's `access` and `allow` lines (spec §5.5,
    /// BB-3a, I-8): at startup, and when a reload has installed a new
    /// configuration.
    pub fn set_access(&self, access: Vec<AccessLine>, allow: Vec<AllowLine>) {
        let mut state = lock(&self.manifest);
        if state.manifest.access == access && state.manifest.allow == allow {
            return;
        }
        state.manifest.access = access;
        state.manifest.allow = allow;
        state.dirty = true;
        drop(state);
        self.changed.notify_one();
    }

    /// Writes the manifest now. Blocking.
    fn write_now(&self) -> std::io::Result<()> {
        let mut state = lock(&self.manifest);
        if state.closed || !state.active {
            return Ok(());
        }
        state.dirty = false;
        state.manifest.write(&self.shm)
    }

    /// Applies a change to the `proc` lines. The file follows within
    /// [`MANIFEST_INTERVAL`].
    pub fn record(&self, change: &ManifestChange) {
        let mut state = lock(&self.manifest);
        match change {
            ManifestChange::ProcAdded { group, index, pid } => {
                state.manifest.set_proc(group, *index, *pid);
            }
            ManifestChange::ProcRemoved { group, index, pid } => {
                state
                    .manifest
                    .procs
                    .retain(|p| !(p.group == *group && p.index == *index && p.pid == *pid));
            }
        }
        state.dirty = true;
        drop(state);
        self.changed.notify_one();
    }

    /// Writes the manifest if it has changed and still has a file.
    fn flush(&self) -> std::io::Result<()> {
        let mut state = lock(&self.manifest);
        if state.closed || !state.active || !state.dirty {
            return Ok(());
        }
        state.dirty = false;
        // Written under the lock, so a write can never follow the removal.
        state.manifest.write(&self.shm)
    }

    fn remove_manifest(&self) -> std::io::Result<()> {
        let mut state = lock(&self.manifest);
        state.closed = true;
        state.manifest.remove(&self.shm)
    }
}

/// Keeps the manifest file up to date: one write per change, and for a
/// burst of changes one write per [`MANIFEST_INTERVAL`].
pub async fn manifest_writer(ctx: Arc<Ctx>) {
    loop {
        ctx.objects.changed.notified().await;
        let c = Arc::clone(&ctx);
        match tokio::task::spawn_blocking(move || c.objects.flush()).await {
            Ok(Ok(())) => {}
            Ok(Err(e)) => ctx.logger.error(&format!("cannot write the manifest: {e}")),
            Err(e) => ctx.logger.error(&format!("cannot write the manifest: {e}")),
        }
        tokio::time::sleep(MANIFEST_INTERVAL).await;
    }
}

fn failure(e: &CreateError) -> ObjectFailure {
    let name = match e {
        CreateError::Exists { logical, .. }
        | CreateError::WrongKind { logical, .. }
        | CreateError::ImportMissing { logical, .. }
        | CreateError::Shr { logical, .. }
        | CreateError::Unsupported { logical, .. } => logical.clone(),
    };
    ObjectFailure {
        name,
        exists: e.exit_code() == ExitCode::Conflict,
        message: e.to_string(),
    }
}

/// [`pinout_core::Effect::CreateObjects`]: the manifest first, then the
/// control queues and the objects in order; then the control readers
/// (spec §6.2 steps 6 and 7). Blocking.
pub fn create(ctx: &Arc<Ctx>, plan: &Plan) -> Event {
    Event::ObjectsCreated(create_all(ctx, plan))
}

fn create_all(ctx: &Arc<Ctx>, plan: &Plan) -> Result<(), ObjectFailure> {
    let o = &ctx.objects;
    objects::preflight(&o.probe, o.warn_free, &ctx.logger).map_err(|message| ObjectFailure {
        name: o.shm.display().to_string(),
        exists: false,
        message,
    })?;
    let mut control = vec![ControlQueue {
        physical: plan.control.clone(),
        logical: "control".to_owned(),
        depth: plan.control_depth,
    }];
    control.extend(
        plan.group_controls
            .iter()
            .map(|(group, physical)| ControlQueue {
                physical: physical.clone(),
                logical: group.clone(),
                depth: plan.control_depth,
            }),
    );
    // The manifest lists everything before anything exists, so a crash
    // half-way through can still be cleaned up (spec §5.5).
    {
        let mut state = lock(&o.manifest);
        for line in objects::planned_lines(&control, &plan.objects) {
            state.manifest.add_object(line);
        }
        state.active = true;
        state.dirty = false;
        state.manifest.write(&o.shm).map_err(|e| ObjectFailure {
            name: "manifest".to_owned(),
            exists: false,
            message: format!("cannot write the manifest: {e}"),
        })?;
    }
    let set = ObjectSet::create(&control, &plan.objects, &ctx.logger).map_err(|e| {
        // Everything created was destroyed again (SO-4a); nothing is left
        // for the manifest to record.
        {
            let mut state = lock(&o.manifest);
            state.manifest.objects.clear();
            state.active = false;
        }
        if let Err(e) = o.remove_manifest() {
            ctx.logger
                .error(&format!("cannot remove the manifest: {e}"));
        }
        failure(&e)
    })?;
    let seeded = seed_all(ctx, &set, &plan.objects);
    *lock(&o.set) = Some(set);
    *lock(&o.plans) = plan.objects.clone();
    if let Err(e) = seeded {
        // A failed seed aborts startup like any creation failure (BB-1).
        destroy_all(ctx);
        return Err(e);
    }

    let mut readers = Vec::new();
    for (i, c) in control.iter().enumerate() {
        let source = if i == 0 {
            Source::Queue
        } else {
            Source::Group(c.logical.clone())
        };
        match Reader::start(&c.physical, source, ctx) {
            Ok(r) => readers.push(r),
            Err(e) => {
                for r in readers {
                    r.stop();
                }
                destroy_all(ctx);
                return Err(ObjectFailure {
                    name: c.logical.clone(),
                    exists: false,
                    message: format!("cannot read control queue {}: {e}", c.physical),
                });
            }
        }
    }
    *lock(&o.readers) = readers;
    Ok(())
}

/// Stops the readers, destroys every object in reverse order and removes
/// the manifest. Returns the number of objects that could not be
/// destroyed.
fn destroy_all(ctx: &Arc<Ctx>) -> u32 {
    let o = &ctx.objects;
    let readers = std::mem::take(&mut *lock(&o.readers));
    for r in readers {
        r.stop();
    }
    let set = lock(&o.set).take();
    lock(&o.plans).clear();
    let failed = set.map_or(0, |s| s.destroy(&ctx.logger).len());
    {
        let mut state = lock(&o.manifest);
        state.manifest.objects.clear();
        state.active = false;
    }
    if let Err(e) = o.remove_manifest() {
        ctx.logger
            .error(&format!("cannot remove the manifest: {e}"));
    }
    u32::try_from(failed).unwrap_or(u32::MAX)
}

/// Seeds every map of `plans` that `set` has just created (BB-1, spec
/// §11.1): owned and exported maps, and a `persist` export only when it
/// did not exist.
fn seed_all(ctx: &Arc<Ctx>, set: &ObjectSet, plans: &[ObjectPlan]) -> Result<(), ObjectFailure> {
    for p in plans {
        if p.kind != ObjectKind::Map || !set.was_created(&p.physical.text) {
            continue;
        }
        match board::seed_map(p, &ctx.base_dir) {
            Ok(0) => {}
            Ok(n) => ctx
                .logger
                .info(&format!("map `{}` seeded with {n} entries", p.name)),
            Err(e) => {
                let message = format!("map `{}`: seeding failed: {e}", p.name);
                ctx.logger.error(&message);
                return Err(ObjectFailure {
                    name: p.name.clone(),
                    exists: false,
                    message,
                });
            }
        }
    }
    Ok(())
}

/// Writes the snapshot of every map that has a `snapshot` path (BB-2):
/// at shutdown, when every process has stopped, before the objects are
/// destroyed. A failure is logged and remembered; it does not stop the
/// shutdown.
fn snapshot_all(ctx: &Arc<Ctx>) {
    let plans: Vec<ObjectPlan> = lock(&ctx.objects.plans)
        .iter()
        .filter(|p| p.kind == ObjectKind::Map && p.snapshot.is_some())
        .cloned()
        .collect();
    for p in plans {
        let Some(path) = p.snapshot.as_ref().map(|s| ctx.abs(&s.text)) else {
            continue;
        };
        match board::snapshot_to(&ctx.app_id, &p.name, &p.physical.text, &path) {
            Ok((n, skipped)) => {
                warn_skipped(ctx, &p.name, &skipped);
                ctx.logger.info(&format!(
                    "snapshot of `{}`: {n} entries written to {}",
                    p.name,
                    path.display()
                ));
            }
            Err(e) => {
                ctx.logger
                    .error(&format!("snapshot of `{}` failed: {e}", p.name));
                ctx.objects.snapshot_failed.store(true, Ordering::Release);
            }
        }
    }
}

fn warn_skipped(ctx: &Ctx, object: &str, skipped: &[String]) {
    if !skipped.is_empty() {
        ctx.logger.warning(&format!(
            "snapshot of `{object}`: {} entries have vector values that are not text and were left out: {}",
            skipped.len(),
            skipped.join(", ")
        ));
    }
}

/// [`pinout_core::Effect::Snapshot`]. Blocking.
pub fn snapshot(
    ctx: &Arc<Ctx>,
    request: u64,
    app: &str,
    object: &str,
    physical: &str,
    path: &str,
) -> Event {
    let result = board::snapshot_to(app, object, physical, &ctx.abs(path)).map(|(n, skipped)| {
        warn_skipped(ctx, object, &skipped);
        n
    });
    Event::SnapshotDone { request, result }
}

/// The control queues of `plan` that are not in the manifest yet.
fn new_controls(ctx: &Ctx, plan: &Plan) -> Vec<ControlQueue> {
    let state = lock(&ctx.objects.manifest);
    plan.group_controls
        .iter()
        .filter(|(_, physical)| {
            !state
                .manifest
                .objects
                .iter()
                .any(|o| o.physical == *physical)
        })
        .map(|(group, physical)| ControlQueue {
            physical: physical.clone(),
            logical: group.clone(),
            depth: plan.control_depth,
        })
        .collect()
}

/// Takes lines out of the manifest again and writes it.
fn forget_lines(ctx: &Ctx, physical: &[String]) {
    {
        let mut state = lock(&ctx.objects.manifest);
        for name in physical {
            state.manifest.remove_object(name);
        }
    }
    if let Err(e) = ctx.objects.write_now() {
        ctx.logger.error(&format!("cannot write the manifest: {e}"));
    }
}

/// [`pinout_core::Effect::AddObjects`]: the objects a reload adds, created
/// exactly as the first set was (manifest first, then the objects, then
/// their seeds and readers). Blocking.
pub fn add(ctx: &Arc<Ctx>, reload: u64, plan: &Plan) -> Event {
    Event::ObjectsAdded {
        reload,
        result: add_all(ctx, plan),
    }
}

fn add_all(ctx: &Arc<Ctx>, plan: &Plan) -> Result<(), ObjectFailure> {
    let o = &ctx.objects;
    let control = new_controls(ctx, plan);
    let lines = objects::planned_lines(&control, &plan.objects);
    let names: Vec<String> = lines.iter().map(|l| l.physical.clone()).collect();
    {
        let mut state = lock(&o.manifest);
        for line in lines {
            state.manifest.add_object(line);
        }
    }
    o.write_now().map_err(|e| {
        forget_lines(ctx, &names);
        ObjectFailure {
            name: "manifest".to_owned(),
            exists: false,
            message: format!("cannot write the manifest: {e}"),
        }
    })?;
    let set = ObjectSet::create(&control, &plan.objects, &ctx.logger).map_err(|e| {
        forget_lines(ctx, &names);
        failure(&e)
    })?;
    let undo = |set: ObjectSet, readers: Vec<Reader>| {
        for r in readers {
            r.stop();
        }
        set.destroy(&ctx.logger);
        forget_lines(ctx, &names);
    };
    if let Err(e) = seed_all(ctx, &set, &plan.objects) {
        undo(set, Vec::new());
        return Err(e);
    }
    let mut readers = Vec::new();
    for c in &control {
        match Reader::start(&c.physical, Source::Group(c.logical.clone()), ctx) {
            Ok(r) => readers.push(r),
            Err(e) => {
                undo(set, readers);
                return Err(ObjectFailure {
                    name: c.logical.clone(),
                    exists: false,
                    message: format!("cannot read control queue {}: {e}", c.physical),
                });
            }
        }
    }
    match lock(&o.set).as_mut() {
        Some(existing) => existing.absorb(set),
        None => {
            // The application is on its way out and the first set is
            // gone: nothing may be left behind.
            undo(set, readers);
            return Err(ObjectFailure {
                name: plan
                    .objects
                    .first()
                    .map(|p| p.name.clone())
                    .unwrap_or_default(),
                exists: false,
                message: "the application is shutting down".to_owned(),
            });
        }
    }
    lock(&o.plans).extend(plan.objects.iter().cloned());
    lock(&o.readers).extend(readers);
    Ok(())
}

/// [`pinout_core::Effect::RemoveObjects`]: the objects a reload no longer
/// needs are destroyed, each attempted (SO-4b), and taken out of the
/// manifest. Blocking.
pub fn remove(ctx: &Arc<Ctx>, plan: &Plan) {
    let o = &ctx.objects;
    let names: Vec<String> = plan
        .group_controls
        .iter()
        .map(|(_, physical)| physical.clone())
        .chain(plan.objects.iter().map(|p| p.physical.text.clone()))
        .collect();
    let readers: Vec<Reader> = {
        let mut all = lock(&o.readers);
        let (gone, kept) = std::mem::take(&mut *all)
            .into_iter()
            .partition(|r| names.iter().any(|n| n == r.queue()));
        *all = kept;
        gone
    };
    for r in readers {
        r.stop();
    }
    lock(&o.plans).retain(|p| !names.contains(&p.physical.text));
    let refs: Vec<&str> = names.iter().map(String::as_str).collect();
    if let Some(set) = lock(&o.set).as_mut() {
        set.destroy_some(&refs, &ctx.logger);
    }
    forget_lines(ctx, &names);
}

/// Creates a run-time queue for a tap (SO-5, spec §5.4): recorded in
/// the manifest first, then created, then kept with the application's
/// objects so that it is destroyed with them at the latest. Blocking.
///
/// # Errors
///
/// What went wrong; nothing is left behind then.
pub fn create_runtime_queue(ctx: &Ctx, queue: &RuntimeQueue, logical: &str) -> Result<(), String> {
    let o = &ctx.objects;
    let physical = &queue.physical;
    let names = [physical.clone()];
    lock(&o.manifest).manifest.add_object(ObjectLine {
        kind: ObjectKind::Queue.as_str().to_owned(),
        physical: physical.clone(),
        role: Role::Runtime,
        logical: logical.to_owned(),
    });
    if let Err(e) = o.write_now() {
        forget_lines(ctx, &names);
        return Err(format!("cannot write the manifest: {e}"));
    }
    let options = shr::QueueOptions {
        max_depth: queue.max_depth,
        discard: queue.discard,
        ..shr::QueueOptions::default()
    };
    let created = shr::kind_by_name(ObjectKind::Queue.as_str())
        .ok_or_else(|| "queues are not supported".to_owned())
        .and_then(|kind| {
            kind.create(physical, &options)
                .map_err(|e| format!("cannot create queue {physical}: {e}"))
        });
    if let Err(e) = created {
        forget_lines(ctx, &names);
        return Err(e);
    }
    match lock(&o.set).as_mut() {
        Some(set) => {
            set.add_runtime(ObjectKind::Queue, physical, logical);
            ctx.logger
                .debug(&format!("created run-time queue `{logical}` as {physical}"));
            Ok(())
        }
        None => {
            // The application's objects are gone already: nothing may be
            // left behind.
            let _ = shr::destroy(ObjectKind::Queue.as_str(), physical);
            forget_lines(ctx, &names);
            Err("the application is shutting down".to_owned())
        }
    }
}

/// Destroys a run-time queue and takes it out of the manifest (SO-5).
/// Nothing to do if the application's objects, this one among them,
/// have been destroyed already. Blocking.
pub fn destroy_runtime_queue(ctx: &Ctx, physical: &str) {
    if let Some(set) = lock(&ctx.objects.set).as_mut() {
        set.destroy_runtime(physical, &ctx.logger);
    }
    forget_lines(ctx, &[physical.to_owned()]);
}

/// [`pinout_core::Effect::DestroyObjects`]: the snapshots of spec §11.2
/// first, then everything is destroyed. Blocking.
pub fn destroy(ctx: &Arc<Ctx>) -> Event {
    snapshot_all(ctx);
    Event::ObjectsDestroyed {
        failures: destroy_all(ctx),
    }
}
