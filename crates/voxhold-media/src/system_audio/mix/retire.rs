//! Off-tick retirement of capture sources.

use std::{sync::mpsc, thread};

use super::CaptureSource;

/// Stops retired sources on a dedicated thread. Sending is non-blocking, so
/// `next_block` and `remove_root` never wait for a WASAPI join. A panic from
/// one source's `stop` is caught per item so later retires still run.
pub(crate) struct Retirer {
    pub(crate) sender: Option<mpsc::Sender<Box<dyn CaptureSource>>>,
    /// Sources retained only when the stopper thread cannot be created or has
    /// already gone away. The list grows until the producer is dropped; there
    /// is deliberately no cap here because dropping a source on the audio tick
    /// would block. Its size is therefore bounded by the application's retired
    /// captures, not by a tick-time budget.
    pub(crate) fallback: Vec<Box<dyn CaptureSource>>,
}

impl Retirer {
    pub(crate) fn new() -> Self {
        let (sender, receiver) = mpsc::channel::<Box<dyn CaptureSource>>();
        let spawned = thread::Builder::new()
            .name("voxhold-mixer-retire".into())
            .spawn(move || {
                while let Ok(source) = receiver.recv() {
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
                }
            });
        // If the OS refuses a thread, keep the source in the fallback list and
        // release it when the producer itself is dropped, never on the tick.
        Self {
            sender: spawned.ok().map(|_| sender),
            fallback: Vec::new(),
        }
    }

    pub(crate) fn retire(&mut self, mut source: Box<dyn CaptureSource>) {
        if let Some(sender) = &self.sender {
            match sender.send(source) {
                Ok(()) => return,
                Err(error) => source = error.0,
            }
        }
        self.fallback.push(source);
    }
}

impl Drop for Retirer {
    fn drop(&mut self) {
        // Dropping the sender closes the queue; the stopper thread drains it
        // and exits. Sources only reach `fallback` if that thread could not be
        // created or has gone away. `clear` then drops them on whichever thread
        // drops the producer, which is not guaranteed to be off the UI or audio
        // thread; this is the rare fallback path, not the tick path.
        self.fallback.clear();
    }
}
