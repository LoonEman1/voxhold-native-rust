//! Off-tick retirement of capture sources.

use std::{sync::mpsc, thread};

use super::CaptureSource;

/// Stops retired sources on a dedicated thread. Sending is non-blocking, so
/// `next_block` and `remove_root` never wait for a WASAPI join.
pub(crate) struct Retirer {
    pub(crate) sender: Option<mpsc::Sender<Box<dyn CaptureSource>>>,
    pub(crate) fallback: Vec<Box<dyn CaptureSource>>,
}

impl Retirer {
    pub(crate) fn new() -> Self {
        let (sender, receiver) = mpsc::channel::<Box<dyn CaptureSource>>();
        let spawned = thread::Builder::new()
            .name("voxhold-mixer-retire".into())
            .spawn(move || {
                while let Ok(mut source) = receiver.recv() {
                    source.stop();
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
