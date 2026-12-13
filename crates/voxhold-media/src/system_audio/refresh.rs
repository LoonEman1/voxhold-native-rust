//! Live refresh of the monitor capture plan.
//!
//! A monitor publication is not a frozen snapshot: a game or music player may
//! start after the screen share began, and one that closes must stop being
//! captured. A bounded worker re-enumerates the render sessions on its own
//! thread, rebuilds the pure [`CapturePlan`](super::plan::CapturePlan) and hands
//! only the root diff to the one [`MultiSourceProducer`](super::mix::MultiSourceProducer).
//!
//! Contract:
//! - the worker never opens a device on the UI or audio thread; a new root is
//!   opened with [`RootOpener`](super::mix::RootOpener) and the already opened
//!   capture travels through a bounded command channel;
//! - [`RefreshProducer::next_block`] only drains that channel with `try_recv`
//!   and then renders one block, so the engine tick never waits for COM, an
//!   opener or a source stop;
//! - a removed root keeps its queue drop/retire path: the mixer stops the
//!   capture off the tick and the other roots keep playing;
//! - an unconfirmed plan never adds a guessed root and never falls back to the
//!   whole device; the confirmed roots already playing stay, and one user-visible
//!   notice explains the boundary;
//! - an empty plan is intentional silence: the producer stays alive and a later
//!   confirmed root can be added;
//! - the refresh lives only behind a monitor plan. A window keeps its single
//!   process-tree INCLUDE scope, and a restart re-enumerates as before.
//!
//! A prepared capture that is no longer wanted is always handed to
//! [`PreparedRoot::discard`](super::mix::PreparedRoot::discard), also when the
//! command channel is closed, so a WASAPI join never runs on the caller thread.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{
        Arc, Mutex,
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

#[cfg(windows)]
use super::enumerator::SessionSource;
use super::{
    AudioProducer,
    enumerator::CaptureSnapshot,
    mix::{MultiSourceProducer, PreparedRoot, RootOpenFailure, RootOpener},
    plan::{AudioSessionSnapshot, SessionRole, SessionState, plan_monitor_capture},
};

/// How often the worker re-enumerates a live monitor publication.
pub(crate) const REFRESH_INTERVAL: Duration = Duration::from_secs(2);
/// Bounded hand-off from the worker to the owner tick. The worker may wait for
/// room, but the audio tick never does.
const REFRESH_COMMAND_CAPACITY: usize = 16;
/// Upper bound of commands applied in one `next_block`; the rest stay queued
/// for the next tick, so a burst cannot grow the tick time without limit.
const MAX_COMMANDS_PER_TICK: usize = 32;
/// Bounded join on publication shutdown. An in-flight capture open is itself
/// bounded (about five seconds worst case); if it outlives this join, the
/// worker still exits after it and the unclaimed prepared root is discarded.
#[cfg(not(test))]
const WORKER_JOIN_TIMEOUT: Duration = Duration::from_secs(2);

/// The single notice a live monitor shows when it cannot confirm a new source.
/// It deliberately names no PID, image path or device.
const UNCONFIRMED_NOTICE: &str =
    "Новые источники звука не подтверждены; уже подтверждённые приложения продолжают звучать.";

/// A fresh capture snapshot. The production implementation enumerates Windows
/// render sessions; tests substitute a deterministic sequence.
pub(crate) trait RefreshSnapshot: Send {
    fn snapshot(&self) -> Result<CaptureSnapshot, String>;
}

#[cfg(windows)]
impl RefreshSnapshot for super::enumerator::SystemSessionSource {
    fn snapshot(&self) -> Result<CaptureSnapshot, String> {
        // `SessionSource` is the existing enumerator contract.
        self.capture_snapshot()
    }
}

/// A prepared capture in the command channel.
///
/// Its `Drop` calls [`PreparedRoot::discard`], so a queued command that is
/// released when the publication ends never stops a WASAPI source on the drop
/// thread.
pub(crate) struct PendingRoot(Option<PreparedRoot>);

impl PendingRoot {
    fn new(prepared: PreparedRoot) -> Self {
        Self(Some(prepared))
    }

    fn take(mut self) -> PreparedRoot {
        self.0.take().expect("a pending root is taken once")
    }
}

impl Drop for PendingRoot {
    fn drop(&mut self) {
        if let Some(prepared) = self.0.take() {
            prepared.discard();
        }
    }
}

/// One result the worker hands to the producer owner tick.
pub(crate) enum RefreshCommand {
    Insert(PendingRoot),
    Replace(PendingRoot),
    Remove(u32),
    OpenFailed(RootOpenFailure),
    Notice(String),
    ClearNotice,
}

enum Wake {
    /// Explicit wake used only by deterministic tests.
    #[cfg(test)]
    Tick,
    Stop,
}

/// The refresh worker of one monitor publication.
pub(crate) struct MonitorRefresh {
    wake: mpsc::Sender<Wake>,
    handle: Option<JoinHandle<()>>,
    rejected: Arc<Mutex<Vec<u32>>>,
}

impl MonitorRefresh {
    /// Start the worker for the roots that are already open. `active` becomes
    /// the initial diff baseline `(pid -> creation_time)`, so the first tick
    /// cannot add an open root again while still catching PID reuse.
    pub(crate) fn spawn(
        source: Box<dyn RefreshSnapshot>,
        local_pid: u32,
        local_image: Option<String>,
        opener: RootOpener,
        active: BTreeMap<u32, Option<u64>>,
        interval: Duration,
    ) -> (Self, Receiver<RefreshCommand>) {
        Self::spawn_with(
            source,
            local_pid,
            local_image,
            opener,
            active,
            interval,
            None,
            None,
        )
    }

    /// Test entry point with explicit tick/done/exit probes. Production calls
    /// it with `None` probes through [`Self::spawn`].
    #[cfg(test)]
    fn spawn_probed(
        source: Box<dyn RefreshSnapshot>,
        local_pid: u32,
        local_image: Option<String>,
        opener: RootOpener,
        active: BTreeMap<u32, Option<u64>>,
        interval: Duration,
        done: mpsc::Sender<()>,
        exited: mpsc::Sender<()>,
    ) -> (Self, Receiver<RefreshCommand>) {
        Self::spawn_with(
            source,
            local_pid,
            local_image,
            opener,
            active,
            interval,
            Some(done),
            Some(exited),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn spawn_with(
        source: Box<dyn RefreshSnapshot>,
        local_pid: u32,
        local_image: Option<String>,
        opener: RootOpener,
        active: BTreeMap<u32, Option<u64>>,
        interval: Duration,
        done: Option<mpsc::Sender<()>>,
        exited: Option<mpsc::Sender<()>>,
    ) -> (Self, Receiver<RefreshCommand>) {
        let (commands, receiver) = mpsc::sync_channel(REFRESH_COMMAND_CAPACITY);
        let (wake, wake_rx) = mpsc::channel();
        let rejected = Arc::new(Mutex::new(Vec::new()));
        let worker_rejected = rejected.clone();
        let handle = thread::Builder::new()
            .name("voxhold-monitor-refresh".into())
            .spawn(move || {
                run_worker(
                    source.as_ref(),
                    local_pid,
                    local_image.as_deref(),
                    &opener,
                    &commands,
                    wake_rx,
                    interval,
                    active,
                    worker_rejected,
                    done,
                    exited,
                );
            })
            .ok();
        (
            Self {
                wake,
                handle,
                rejected,
            },
            receiver,
        )
    }

    fn rejected_queue(&self) -> Arc<Mutex<Vec<u32>>> {
        self.rejected.clone()
    }

    #[cfg(test)]
    fn tick(&self) {
        let _ = self.wake.send(Wake::Tick);
    }

    fn shutdown(&mut self) {
        // Closing the wake channel or an explicit stop both end the worker.
        let _ = self.wake.send(Wake::Stop);
        if let Some(handle) = self.handle.take() {
            join_worker(handle);
        }
    }
}

impl Drop for MonitorRefresh {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[allow(clippy::too_many_arguments)]
fn run_worker(
    source: &dyn RefreshSnapshot,
    local_pid: u32,
    local_image: Option<&str>,
    opener: &RootOpener,
    commands: &SyncSender<RefreshCommand>,
    wake: Receiver<Wake>,
    interval: Duration,
    mut known: BTreeMap<u32, Option<u64>>,
    rejected: Arc<Mutex<Vec<u32>>>,
    done: Option<mpsc::Sender<()>>,
    exited: Option<mpsc::Sender<()>>,
) {
    let mut last_notice: Option<String> = None;
    let mut last_snapshot: Option<CaptureSnapshot> = None;
    loop {
        match wake.recv_timeout(interval) {
            #[cfg(test)]
            Ok(Wake::Tick) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Ok(Wake::Stop) | Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        let mut had_rejected = false;
        if let Ok(mut stale) = rejected.lock() {
            had_rejected = !stale.is_empty();
            for root in stale.drain(..) {
                known.remove(&root);
            }
        }
        if !refresh_once(
            source,
            local_pid,
            local_image,
            opener,
            commands,
            &mut known,
            &mut last_notice,
            &mut last_snapshot,
            had_rejected,
        ) {
            break;
        }
        if let Some(done) = &done {
            let _ = done.send(());
        }
    }
    if let Some(exited) = exited {
        let _ = exited.send(());
    }
}

/// One snapshot-to-command pass. `false` means the command channel closed and
/// the worker must stop.
#[allow(clippy::too_many_arguments)]
fn refresh_once(
    source: &dyn RefreshSnapshot,
    local_pid: u32,
    local_image: Option<&str>,
    opener: &RootOpener,
    commands: &SyncSender<RefreshCommand>,
    known: &mut BTreeMap<u32, Option<u64>>,
    last_notice: &mut Option<String>,
    last_snapshot: &mut Option<CaptureSnapshot>,
    had_rejected: bool,
) -> bool {
    // A transient enumeration failure must never stop the running mix.
    let Ok(snapshot) = source.snapshot() else {
        return true;
    };
    if !had_rejected && last_snapshot.as_ref() == Some(&snapshot) {
        return true;
    }
    *last_snapshot = Some(snapshot.clone());
    let plan = plan_monitor_capture(&snapshot.sessions, &snapshot.tree, local_pid, local_image);

    // `NoPlannedAudio`, `ExcludedReoutput`, `SharedProcess`, and an excluded
    // elevated `MissingCreationTime` (when other confirmed roots remain) do
    // not block confirmed roots or stop live refresh.
    let ambiguous = plan.blocking_notices().next().is_some();
    if ambiguous {
        // Do not add a guessed root. A root whose session is completely gone is
        // still safely removable; the rest keeps playing.
        let present: BTreeSet<u32> = snapshot
            .sessions
            .iter()
            .filter(|session| session.state == SessionState::Active && !session.is_system_sounds)
            .map(|session| session.pid)
            .collect();
        let removals: Vec<u32> = known
            .keys()
            .copied()
            .filter(|root| !present.contains(root))
            .collect();
        for root in removals {
            if commands.send(RefreshCommand::Remove(root)).is_err() {
                return false;
            }
            known.remove(&root);
        }
        if last_notice.as_deref() != Some(UNCONFIRMED_NOTICE) {
            if commands
                .send(RefreshCommand::Notice(UNCONFIRMED_NOTICE.to_owned()))
                .is_err()
            {
                return false;
            }
            *last_notice = Some(UNCONFIRMED_NOTICE.to_owned());
        }
        return true;
    }

    // A confirmed plan clears the dedupe latch and any stale UI notice.
    if last_notice.take().is_some() && commands.send(RefreshCommand::ClearNotice).is_err() {
        return false;
    }

    let mut next: BTreeMap<u32, Option<u64>> = BTreeMap::new();
    for root in &plan.roots {
        let creation_time = session_for(&snapshot.sessions, *root)
            .and_then(|session| session.creation_time)
            .or_else(|| {
                snapshot
                    .tree
                    .node(*root)
                    .and_then(|node| node.creation_time)
            });
        next.insert(*root, creation_time);
    }

    // Detect closed roots AND PIDs reused by a younger process (`creation_time`
    // changed between ticks).
    let reused: BTreeSet<u32> = known
        .iter()
        .filter(|(root, created)| {
            next.get(*root)
                .is_some_and(|next_created| next_created != *created)
        })
        .map(|(root, _)| *root)
        .collect();
    let removals: Vec<u32> = known
        .keys()
        .copied()
        .filter(|root| !next.contains_key(root))
        .collect();
    let additions: Vec<u32> = next
        .iter()
        .filter(|(root, created)| known.get(*root) != Some(*created))
        .map(|(root, _)| *root)
        .collect();

    // Open additions and reused-PID replacements before removing old roots so
    // an empty-mix transition never invalidates a valid concurrent add.
    for root in additions {
        let Some(session) = session_for(&snapshot.sessions, root) else {
            // Without a proven identity the root is not opened. It stays out of
            // `known`, so a later confirmed snapshot can still add it.
            continue;
        };
        let created = session.creation_time;
        let is_replace = reused.contains(&root);
        match opener.open(root, Some(&session)) {
            Ok(prepared) => {
                let cmd = if is_replace {
                    RefreshCommand::Replace(PendingRoot::new(prepared))
                } else {
                    RefreshCommand::Insert(PendingRoot::new(prepared))
                };
                if commands.send(cmd).is_err() {
                    return false;
                }
                known.insert(root, created);
            }
            Err(failure) => {
                if is_replace {
                    let _ = commands.send(RefreshCommand::Remove(root));
                }
                known.insert(root, created);
                if commands.send(RefreshCommand::OpenFailed(failure)).is_err() {
                    return false;
                }
            }
        }
    }

    for root in removals {
        if commands.send(RefreshCommand::Remove(root)).is_err() {
            return false;
        }
        known.remove(&root);
    }
    true
}

/// The exact session identity the plan used for `root`, so a runtime open can
/// revalidate PID plus creation time.
fn session_for(sessions: &[AudioSessionSnapshot], root: u32) -> Option<AudioSessionSnapshot> {
    sessions
        .iter()
        .find(|session| {
            session.pid == root
                && session.state == SessionState::Active
                && !session.is_system_sounds
                && session.role != SessionRole::Reoutput
        })
        .cloned()
}

/// The one `AudioProducer` of a monitor publication. It owns the mixer, the
/// command receiver and the refresh worker.
pub(crate) struct RefreshProducer {
    producer: MultiSourceProducer,
    commands: Option<Receiver<RefreshCommand>>,
    refresh: Option<MonitorRefresh>,
    rejected: Arc<Mutex<Vec<u32>>>,
    notice: Option<String>,
}

impl RefreshProducer {
    pub(crate) fn new(
        producer: MultiSourceProducer,
        refresh: MonitorRefresh,
        commands: Receiver<RefreshCommand>,
    ) -> Self {
        let rejected = refresh.rejected_queue();
        Self {
            producer,
            commands: Some(commands),
            refresh: Some(refresh),
            rejected,
            notice: None,
        }
    }

    /// Apply at most [`MAX_COMMANDS_PER_TICK`] worker results. Insert and
    /// remove only move a source or hand it to the retire thread; nothing here
    /// opens, joins or waits.
    fn drain_commands(&mut self) {
        let Some(commands) = self.commands.take() else {
            return;
        };
        for _ in 0..MAX_COMMANDS_PER_TICK {
            match commands.try_recv() {
                Ok(command) => self.apply(command),
                Err(TryRecvError::Empty | TryRecvError::Disconnected) => break,
            }
        }
        self.commands = Some(commands);
    }

    fn apply(&mut self, command: RefreshCommand) {
        match command {
            RefreshCommand::Insert(pending) => {
                let prepared = pending.take();
                let root = prepared.root();
                let _ = self.producer.insert_root(prepared);
                if !self.producer.roots().any(|active| active == root) {
                    if let Ok(mut rejected) = self.rejected.lock() {
                        rejected.push(root);
                    }
                }
            }
            RefreshCommand::Replace(pending) => {
                let prepared = pending.take();
                let root = prepared.root();
                let _ = self.producer.replace_root(prepared);
                if !self.producer.roots().any(|active| active == root) {
                    if let Ok(mut rejected) = self.rejected.lock() {
                        rejected.push(root);
                    }
                }
            }
            RefreshCommand::Remove(root) => {
                self.producer.remove_root(root);
            }
            RefreshCommand::OpenFailed(failure) => {
                // Record the typed failure, then close that background attempt.
                // Otherwise a failed add with no healthy root would stay in the
                // owned set and arm the mixer terminal failure, stopping the
                // silent track the next application needs.
                let root = failure.error().root;
                self.producer.record_open_error(failure);
                self.producer.remove_root(root);
            }
            RefreshCommand::Notice(text) => {
                self.notice = Some(text);
            }
            RefreshCommand::ClearNotice => {
                self.notice = Some(String::new());
            }
        }
    }

    #[cfg(test)]
    fn tick(&self) {
        if let Some(refresh) = &self.refresh {
            refresh.tick();
        }
    }
}

impl AudioProducer for RefreshProducer {
    fn next_block(&mut self) -> Option<Vec<i16>> {
        self.drain_commands();
        self.producer.next_block()
    }

    fn failure(&self) -> Option<String> {
        self.producer.failure()
    }

    fn dropped(&self) -> u64 {
        self.producer.dropped()
    }

    fn take_notice(&mut self) -> Option<String> {
        self.notice.take()
    }
}

impl Drop for RefreshProducer {
    fn drop(&mut self) {
        // Drop the command receiver FIRST so a worker blocked on a full
        // bounded channel immediately receives `SendError` and exits instead of
        // deadlocking `shutdown()` / `join_worker`.
        drop(self.commands.take());
        if let Some(mut refresh) = self.refresh.take() {
            refresh.shutdown();
        }
    }
}

#[cfg(test)]
fn join_worker(handle: JoinHandle<()>) {
    // The fakes in the unit tests finish immediately; no wall-clock wait is
    // needed to observe the exit.
    let _ = handle.join();
}

#[cfg(not(test))]
fn join_worker(handle: JoinHandle<()>) {
    let deadline = std::time::Instant::now() + WORKER_JOIN_TIMEOUT;
    while !handle.is_finished() {
        if std::time::Instant::now() >= deadline {
            // The worker is inside a bounded capture open. It finishes on its
            // own and discards the unclaimed prepared root when the receiver is
            // gone; refusing to hang the publication is the safer trade.
            return;
        }
        thread::sleep(Duration::from_millis(5));
    }
    let _ = handle.join();
}

#[cfg(test)]
mod tests;
