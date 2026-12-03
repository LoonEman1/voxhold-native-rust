//! Off-tick retirement of capture sources.

use std::{sync::mpsc, thread};

use super::CaptureSource;

/// Stops retired sources on a dedicated thread. Sending is non-blocking, so
/// `next_block` and `remove_root` never wait for a WASAPI join. A panic from
/// one source's `stop` is caught per item so later retires still run.
pub(crate) struct Retirer {
    pub(crate) sender: Option<mpsc::Sender<Box<dyn CaptureSource>>>,
    /// Sources retained only when the stopper thread cannot be created or has
    /// already gone away. They are released when the producer is dropped; this
    /// list is bounded by the number of retired captures and never blocks a
    /// tick.
    pub(crate) fallback: Vec<Box<dyn CaptureSource>>,
}

impl Retirer {
    pub(crate) fn new() -> Self {
        let (sender, receiver) = mpsc::channel::<Box<dyn CaptureSource>>();
        let spawned = thread::Builder::new()
            .name("voxhold-mixer-retire".into())
            .spawn(move || {
                while let Ok(source) = receiver.recv() {
                    let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || {
                        let mut source = source;
                        source.stop();
                        drop(source);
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
        // and exits. Sources only reach `fallback` if the thread could not be
        // created, in which case this drop is still off the audio tick.
        self.fallback.clear();
    }
}
