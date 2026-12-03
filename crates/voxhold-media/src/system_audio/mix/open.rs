//! Prepared captures, worker-side opening and request epochs for runtime adds.

use std::{
    collections::BTreeMap,
    fmt,
    sync::{Arc, Mutex},
    thread,
};

use super::{CaptureSource, CaptureSourceFactory, MixError, MixErrorKind, OpenFailure};
use crate::system_audio::{plan::AudioSessionSnapshot, timeline::BlockClock};

/// A capture that has already been opened but is not yet mixed. It owns the source, so it can be produced on a worker thread and inserted later.
pub struct PreparedRoot {
    pub(super) root: u32,
    pub(super) source: Box<dyn CaptureSource>,
    pub(super) epoch: u64,
}

impl PreparedRoot {
    pub fn root(&self) -> u32 {
        self.root
    }

    /// Discard without blocking the caller. This is the path for a worker
    /// result that is no longer wanted; the production source may join its
    /// WASAPI thread on drop, so do not simply drop an unused `PreparedRoot` on
    /// the UI or audio thread.
    pub fn discard(self) {
        let PreparedRoot { source, .. } = self;
        // The source normally stops on the new thread. If the OS refuses to
        // create that thread, the failed spawn drops the closure on the caller,
        // and the closure drops `source` there. That rare path can therefore
        // block the caller; callers must not use `discard` on the audio thread.
        let _ = thread::Builder::new()
            .name("voxhold-mixer-discard".into())
            .spawn(move || {
                let mut slot = Some(source);
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    if let Some(source) = slot.as_mut() {
                        source.stop();
                    }
                }));
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                    if let Some(source) = slot.take() {
                        drop(source);
                    }
                }));
            });
    }
}

impl fmt::Debug for PreparedRoot {
    fn fmt(&self, output: &mut fmt::Formatter<'_>) -> fmt::Result {
        output
            .debug_struct("PreparedRoot")
            .field("root", &self.root)
            .field("epoch", &self.epoch)
            .finish_non_exhaustive()
    }
}

/// Outcome of a worker-side open that can no longer be applied after the root
/// was removed. `epoch` makes the decision, not the caller.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RootOpenFailure {
    pub error: MixError,
    pub(super) epoch: u64,
}

impl RootOpenFailure {
    pub fn error(&self) -> &MixError {
        &self.error
    }

    pub fn into_error(self) -> MixError {
        self.error
    }
}

#[derive(Default)]
pub(super) struct RequestEpochs {
    global: u64,
    roots: BTreeMap<u32, u64>,
}

impl RequestEpochs {
    fn current(&self, root: u32) -> u64 {
        self.global.max(self.roots.get(&root).copied().unwrap_or(0))
    }

    pub(super) fn invalidate(&mut self, root: u32) {
        let next = self.current(root).saturating_add(1);
        self.roots.insert(root, next);
    }

    pub(super) fn clear_all(&mut self) {
        // `current(root)` is `max(global, roots[root])`. A per-root epoch can be
        // above `global`, so `global + 1` alone would leave some in-flight
        // requests valid. Move `global` above every per-root value. A saturated
        // `u64::MAX` is treated as exhausted by the open/insert paths, so all
        // in-flight work becomes stale instead of freezing invalidation.
        let highest = self.roots.values().copied().max().unwrap_or(0);
        self.global = self.global.max(highest).saturating_add(1);
        self.roots.clear();
    }
}

pub(super) type SharedEpochs = Arc<Mutex<RequestEpochs>>;

/// `u64::MAX` means the epoch counter is exhausted or the lock is poisoned;
/// callers treat that as "all in-flight requests are stale" rather than
/// accepting a request whose invalidation saturated.
pub(super) fn current_epoch(epochs: &SharedEpochs, root: u32) -> u64 {
    epochs
        .lock()
        .map(|epochs| epochs.current(root))
        .unwrap_or(u64::MAX)
}

/// Cloneable handle for opening roots away from the producer and audio thread; `open` may block for the adapter timeout.
#[derive(Clone)]
pub struct RootOpener {
    pub(super) factory: Arc<Mutex<Box<dyn CaptureSourceFactory>>>,
    pub(super) epochs: SharedEpochs,
    pub(super) clock: BlockClock,
}

impl RootOpener {
    /// Open one root; call on a worker thread and hand the result to [`super::MultiSourceProducer::insert_root`].
    pub fn open(
        &self,
        root: u32,
        session: Option<&AudioSessionSnapshot>,
    ) -> Result<PreparedRoot, RootOpenFailure> {
        let epoch = current_epoch(&self.epochs, root);
        if epoch == u64::MAX {
            return Err(RootOpenFailure {
                error: MixError {
                    kind: MixErrorKind::SourceOpen(OpenFailure::Capture),
                    root,
                    detail: "Счётчик запросов микшера исчерпан.".into(),
                },
                epoch,
            });
        }
        let error = |kind, detail: String| RootOpenFailure {
            error: MixError {
                kind: MixErrorKind::SourceOpen(kind),
                root,
                detail,
            },
            epoch,
        };
        let mut factory = self
            .factory
            .lock()
            .map_err(|_| error(OpenFailure::Capture, "Фабрика захвата недоступна.".into()))?;
        let source = factory
            .open(root, self.clock, session)
            .map_err(|failure| error(failure.kind, failure.detail))?;
        Ok(PreparedRoot {
            root,
            source,
            epoch,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::system_audio::{
        mix::{CaptureSource, CaptureSourceFactory, MixErrorKind, OpenFailure, SourceOpenError},
        timeline::BlockClock,
    };

    struct UnusedFactory;

    impl CaptureSourceFactory for UnusedFactory {
        fn open(
            &mut self,
            _root: u32,
            _clock: BlockClock,
            _session: Option<&AudioSessionSnapshot>,
        ) -> Result<Box<dyn CaptureSource>, SourceOpenError> {
            panic!("an exhausted epoch must fail before the factory");
        }
    }

    fn opener(epochs: SharedEpochs) -> RootOpener {
        RootOpener {
            factory: Arc::new(Mutex::new(Box::new(UnusedFactory))),
            epochs,
            clock: BlockClock::new(0, 48_000),
        }
    }

    #[test]
    fn an_exhausted_epoch_fails_closed_before_the_factory() {
        let epochs = Arc::new(Mutex::new(RequestEpochs {
            global: u64::MAX,
            roots: Default::default(),
        }));
        assert_eq!(current_epoch(&epochs, 1), u64::MAX);

        let failure = opener(epochs.clone())
            .open(1, None)
            .expect_err("the exhausted counter must reject every request");
        assert_eq!(
            failure.error().kind,
            MixErrorKind::SourceOpen(OpenFailure::Capture)
        );
        assert!(failure.error().detail.contains("исчерпан"));
        assert_eq!(failure.error().root, 1);
        assert_eq!(current_epoch(&epochs, 1), u64::MAX);
    }

    #[test]
    fn a_poisoned_epoch_fails_closed_before_the_factory() {
        let epochs = Arc::new(Mutex::new(RequestEpochs::default()));
        let poison = epochs.clone();
        let _ = thread::spawn(move || {
            let _guard = poison.lock().expect("lock");
            panic!("poison the epoch lock");
        })
        .join();
        assert_eq!(current_epoch(&epochs, 1), u64::MAX);

        let failure = opener(epochs)
            .open(1, None)
            .expect_err("a poisoned counter must reject every request");
        assert!(failure.error().detail.contains("исчерпан"));
    }
}
