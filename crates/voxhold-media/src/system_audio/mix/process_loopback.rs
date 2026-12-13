//! Production process-loopback factory for the monitor mixer.

use std::collections::BTreeMap;

use super::{CaptureSource, CaptureSourceFactory, SourceOpenError};
use crate::system_audio::{
    AudioProducer, CaptureScope, SystemAudio,
    enumerator::same_process,
    plan::AudioSessionSnapshot,
    process_tree::ProcessTree,
    timeline::{BlockClock, StampPolicy, TimedBlock},
};

/// Production adapter: one Windows process-loopback capture per root.
///
/// The factory never asks for a whole-device scope. Every open is identity
/// checked against a **fresh** process snapshot twice: before activation and
/// again after the capture is open. A mismatch stops the capture. The expected
/// session may come from [`Self::expect`] (initial plan) or from
/// `session` passed by a runtime add.
///
/// Residual window: `SystemAudio`'s internal retry/reopen after a device change
/// does not rerun `same_process`; this slice is fail-closed at each factory open,
/// with that window documented.
pub struct ProcessLoopbackFactory {
    expected: BTreeMap<u32, AudioSessionSnapshot>,
    provider: Option<Box<dyn FnMut() -> Result<ProcessTree, String> + Send>>,
    opener: Option<Box<dyn FnMut(u32) -> Result<Box<dyn CaptureSource>, SourceOpenError> + Send>>,
}

impl Default for ProcessLoopbackFactory {
    fn default() -> Self {
        Self::new()
    }
}

impl ProcessLoopbackFactory {
    pub fn new() -> Self {
        Self {
            expected: BTreeMap::new(),
            provider: None,
            opener: None,
        }
    }

    /// Provide a fresh process snapshot for every open. The callback must
    /// enumerate the process table again; returning a cached tree reopens the
    /// PID-reuse window. Without a provider, `open` fails closed.
    pub fn with_process_tree_provider(
        mut self,
        provider: impl FnMut() -> Result<ProcessTree, String> + Send + 'static,
    ) -> Self {
        self.provider = Some(Box::new(provider));
        self
    }

    /// Require the planned session identity. `same_process` checks the PID and
    /// creation time against the fresh snapshot before the capture opens.
    pub fn expect(&mut self, session: AudioSessionSnapshot) {
        self.expected.insert(session.pid, session);
    }

    #[cfg(test)]
    pub(crate) fn with_test_opener(
        mut self,
        opener: impl FnMut(u32) -> Result<Box<dyn CaptureSource>, SourceOpenError> + Send + 'static,
    ) -> Self {
        self.opener = Some(Box::new(opener));
        self
    }
}

impl CaptureSourceFactory for ProcessLoopbackFactory {
    fn open(
        &mut self,
        root: u32,
        _clock: BlockClock,
        session: Option<&AudioSessionSnapshot>,
    ) -> Result<Box<dyn CaptureSource>, SourceOpenError> {
        let expected = session
            .cloned()
            .or_else(|| self.expected.get(&root).cloned());
        let Some(session) = expected.filter(|session| session.pid == root) else {
            return Err(SourceOpenError::identity_changed());
        };
        let Some(provider) = self.provider.as_mut() else {
            return Err(SourceOpenError::snapshot_unavailable(
                "Нет источника свежего снимка процессов.",
            ));
        };
        let tree_before = provider().map_err(SourceOpenError::snapshot_unavailable)?;
        if !same_process(&session, &tree_before) {
            return Err(SourceOpenError::identity_changed());
        }

        let mut source: Box<dyn CaptureSource> = if let Some(opener) = self.opener.as_mut() {
            opener(root)?
        } else {
            let capture = SystemAudio::start(CaptureScope::Process { pid: root })
                .map_err(SourceOpenError::capture)?;
            Box::new(ProcessLoopbackSource {
                capture: Some(capture),
                stamp: StampPolicy::new(),
            })
        };

        // The PID can be reused between the pre-check and activation. Check a
        // second fresh snapshot after the capture is open; on mismatch stop it
        // instead of mixing another process.
        let Some(provider) = self.provider.as_mut() else {
            source.stop();
            return Err(SourceOpenError::snapshot_unavailable(
                "Снимок процессов исчез после открытия.",
            ));
        };
        let tree_after = match provider() {
            Ok(tree) => tree,
            Err(error) => {
                source.stop();
                return Err(SourceOpenError::snapshot_unavailable(error));
            }
        };
        if !same_process(&session, &tree_after) {
            source.stop();
            return Err(SourceOpenError::identity_changed());
        }
        // Persist a session supplied by an identity-aware add so a later bare
        // re-add still has a proven identity to check against.
        self.expected.insert(root, session);
        Ok(source)
    }
}

struct ProcessLoopbackSource {
    capture: Option<SystemAudio>,
    stamp: StampPolicy,
}

impl CaptureSource for ProcessLoopbackSource {
    fn poll(&mut self, now_frame: u64) -> Option<TimedBlock> {
        let block = self.capture.as_mut()?.next_block()?;
        // Stamp from the master tick, never from a fresh QPC read: a slow pump
        // would otherwise run ahead of the timeline and stay silent forever.
        let start = self.stamp.stamp(now_frame);
        Some(TimedBlock {
            start_frame: start,
            samples: block,
        })
    }

    fn failure(&self) -> Option<String> {
        self.capture.as_ref().and_then(|capture| capture.failure())
    }

    fn dropped(&self) -> u64 {
        self.capture.as_ref().map_or(0, SystemAudio::dropped)
    }

    fn stop(&mut self) {
        // Dropping the `SystemAudio` joins its worker with the existing bounded
        // timeout; the field also makes a second stop a no-op.
        self.capture = None;
    }
}
