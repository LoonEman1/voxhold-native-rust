//! Synchronous track-epoch and single-owner playout guards.

use std::collections::HashMap;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};

use crate::mixer::SourcePool;

/// Monotonic attachment generation for receiver tasks across mixers.
static ATTACH_SERIAL: AtomicU64 = AtomicU64::new(0);

/// Shared synchronous ownership token for the single audible room playout.
/// Checked before every `sink.write`; revoking stops any trailing writes even
/// before a wedged driver exits its loop.
#[derive(Clone)]
pub(crate) struct PlayoutOwner {
    token: u64,
    active: Arc<AtomicU64>,
}

impl PlayoutOwner {
    pub(super) fn new(token: u64) -> Self {
        Self {
            token,
            active: Arc::new(AtomicU64::new(token)),
        }
    }

    pub(crate) fn is_active(&self) -> bool {
        self.active.load(Ordering::Acquire) == self.token
    }

    pub(crate) fn revoke(&self) {
        self.active.store(0, Ordering::Release);
    }
}

#[derive(Clone, Copy, Debug)]
struct EpochEntry {
    current: u64,
    active: bool,
    applied: bool,
}

/// Shared synchronous generation table between `TrackSet`, `PlayoutClip`, and
/// the playout thread. Revoking or activating an id takes effect before
/// `task.abort()` completes so two tasks for the same receiver never mix.
#[derive(Clone, Default)]
pub(crate) struct EpochTable {
    current: Arc<Mutex<HashMap<String, EpochEntry>>>,
}

pub(super) type Epochs = EpochTable;

pub(super) enum Epoch {
    /// The task was replaced or revoked; its frame or end marker is stale.
    Stale,
    /// The current task keeps pushing.
    Current,
    /// A newer attachment takes the id; the old queued PCM must be discarded.
    New,
}

impl EpochTable {
    pub(crate) fn activate(&self, id: &str) -> u64 {
        let epoch = ATTACH_SERIAL.fetch_add(1, Ordering::Relaxed) + 1;
        if let Ok(mut map) = self.current.lock() {
            map.insert(
                id.to_owned(),
                EpochEntry {
                    current: epoch,
                    active: true,
                    applied: false,
                },
            );
        }
        epoch
    }

    pub(crate) fn revoke(&self, id: &str, epoch: u64) {
        if let Ok(mut map) = self.current.lock() {
            if let Some(entry) = map.get_mut(id) {
                if entry.current == epoch {
                    entry.active = false;
                }
            }
        }
    }

    pub(super) fn is_active(&self, id: &str, epoch: u64) -> bool {
        let Ok(map) = self.current.lock() else {
            return false;
        };
        match map.get(id) {
            Some(entry) => entry.active && epoch >= entry.current,
            None => true,
        }
    }

    pub(super) fn frame(&mut self, id: &str, epoch: u64) -> Epoch {
        let Ok(mut map) = self.current.lock() else {
            return Epoch::Stale;
        };
        match map.get_mut(id) {
            Some(entry) if epoch > entry.current => {
                *entry = EpochEntry {
                    current: epoch,
                    active: true,
                    applied: true,
                };
                Epoch::New
            }
            Some(entry) if epoch < entry.current || !entry.active => Epoch::Stale,
            Some(entry) if !entry.applied => {
                entry.applied = true;
                Epoch::New
            }
            Some(_) => Epoch::Current,
            None => {
                map.insert(
                    id.to_owned(),
                    EpochEntry {
                        current: epoch,
                        active: true,
                        applied: true,
                    },
                );
                Epoch::New
            }
        }
    }

    /// An end marker only clears the source of the attachment that owns it.
    pub(super) fn ended(&mut self, id: &str, epoch: u64) -> bool {
        let Ok(mut map) = self.current.lock() else {
            return false;
        };
        if map.get(id).is_some_and(|entry| entry.current == epoch) {
            map.remove(id);
            true
        } else {
            false
        }
    }
}

/// Apply one decoded frame for its attachment generation. Returns whether the
/// frame reached the source queue.
pub(super) fn apply_frame(
    epochs: &mut Epochs,
    pool: &mut SourcePool,
    id: &str,
    epoch: u64,
    frame: Vec<i16>,
) -> bool {
    match epochs.frame(id, epoch) {
        Epoch::Stale => false,
        Epoch::Current => {
            pool.push(id, frame);
            true
        }
        Epoch::New => {
            pool.remove(id);
            pool.push(id, frame);
            true
        }
    }
}
