//! Shared viewer stream audio configuration, mode state, and coalesced slot.
//!
//! Slider drags and mute toggles update a last-value `ViewerAudioSlot` shared
//! with the media worker and `ViewerPlayout` thread, collapsing rapid bursts
//! without flooding `mpsc::try_send` or recreating the WebRTC peer.

use serde::{Deserialize, Serialize};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
use tokio::sync::Notify;

/// Maximum viewer stream volume percentage (200%).
pub const MAX_STREAM_VOLUME_PERCENT: u16 = 200;

/// Desired viewer stream audio state for one watching attempt.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StreamAudioConfig {
    /// Volume percentage in `0..=200`. Defaults to `100`.
    pub percent: u16,
    /// Local stream mute flag. Keeps `percent` intact so unmuting restores it.
    pub muted: bool,
    /// Session-only opt-in allowing 100% ADM fallback when software playout is
    /// unavailable and `percent != 100 || muted`. Never persisted.
    #[serde(skip)]
    pub allow_adm_100: bool,
}

impl Default for StreamAudioConfig {
    fn default() -> Self {
        Self {
            percent: 100,
            muted: false,
            allow_adm_100: false,
        }
    }
}

impl StreamAudioConfig {
    /// Construct a clamped config (`percent` in `0..=200`) with session-only
    /// ADM opt-in disabled.
    pub fn clamped(percent: u16, muted: bool) -> Self {
        Self {
            percent: percent.min(MAX_STREAM_VOLUME_PERCENT),
            muted,
            allow_adm_100: false,
        }
    }

    /// Return a copy with `percent` clamped to `0..=200`.
    pub fn normalized(self) -> Self {
        Self {
            percent: self.percent.min(MAX_STREAM_VOLUME_PERCENT),
            muted: self.muted,
            allow_adm_100: self.allow_adm_100,
        }
    }

    /// Set the session-only ADM fallback opt-in flag.
    pub fn with_allow_adm_100(mut self, allow: bool) -> Self {
        self.allow_adm_100 = allow;
        self
    }

    /// Effective linear gain (`0.0..=2.0`). Returns `0.0` when muted or `0%`.
    pub fn effective_gain(&self) -> f64 {
        if self.muted || self.percent == 0 {
            0.0
        } else {
            f64::from(self.percent.min(MAX_STREAM_VOLUME_PERCENT)) / 100.0
        }
    }

    /// Whether falling back to the 100% platform ADM is permitted without
    /// violating the no-silent-jump policy.
    pub fn can_fallback_to_adm(&self) -> bool {
        (!self.muted && self.percent == 100) || self.allow_adm_100
    }
}

/// Active audio output path for the stream viewer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ViewerAudioMode {
    /// 48 kHz stereo software WinMM playout with 0–200% gain and linked limiter.
    Software,
    /// Platform WebRTC ADM fallback at 100% (only when allowed by policy).
    Adm100,
    /// Software playout failed and ADM fallback is disallowed by policy; stays
    /// silent rather than jumping to 100%.
    MutedOnFailure,
}

/// Point-in-time snapshot of [`ViewerAudioSlot`] paired with its monotonic
/// revision counter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ViewerAudioSnapshot {
    pub config: StreamAudioConfig,
    pub revision: u64,
}

#[derive(Default)]
struct ViewerAudioInner {
    state: Mutex<ViewerAudioSnapshot>,
    revision: AtomicU64,
    notify: Arc<Notify>,
}

/// Coalesced last-value slot for viewer stream audio configuration.
#[derive(Clone, Default)]
pub struct ViewerAudioSlot {
    inner: Arc<ViewerAudioInner>,
}

impl ViewerAudioSlot {
    /// Create a slot initialized with `initial` at revision `0`.
    pub fn new(initial: StreamAudioConfig) -> Self {
        Self {
            inner: Arc::new(ViewerAudioInner {
                state: Mutex::new(ViewerAudioSnapshot {
                    config: initial.normalized(),
                    revision: 0,
                }),
                revision: AtomicU64::new(0),
                notify: Arc::new(Notify::new()),
            }),
        }
    }

    /// Replace the current config, advancing `revision` and waking listeners if
    /// the normalized config changed.
    pub fn set(&self, config: StreamAudioConfig) -> u64 {
        let next = config.normalized();
        let (revision, changed) = match self.inner.state.lock() {
            Ok(mut guard) => {
                if guard.config == next {
                    (guard.revision, false)
                } else {
                    guard.config = next;
                    guard.revision = guard.revision.wrapping_add(1);
                    self.inner.revision.store(guard.revision, Ordering::Release);
                    (guard.revision, true)
                }
            }
            Err(_) => return 0,
        };
        if changed {
            self.inner.notify.notify_one();
        }
        revision
    }

    /// Update only the mute bit while preserving `percent` and `allow_adm_100`.
    pub fn set_muted(&self, muted: bool) -> u64 {
        let (revision, changed) = match self.inner.state.lock() {
            Ok(mut guard) => {
                if guard.config.muted == muted {
                    (guard.revision, false)
                } else {
                    guard.config.muted = muted;
                    guard.revision = guard.revision.wrapping_add(1);
                    self.inner.revision.store(guard.revision, Ordering::Release);
                    (guard.revision, true)
                }
            }
            Err(_) => return 0,
        };
        if changed {
            self.inner.notify.notify_one();
        }
        revision
    }

    /// Update only the session-only ADM fallback opt-in flag.
    pub fn set_allow_adm_100(&self, allow: bool) -> u64 {
        let (revision, changed) = match self.inner.state.lock() {
            Ok(mut guard) => {
                if guard.config.allow_adm_100 == allow {
                    (guard.revision, false)
                } else {
                    guard.config.allow_adm_100 = allow;
                    guard.revision = guard.revision.wrapping_add(1);
                    self.inner.revision.store(guard.revision, Ordering::Release);
                    (guard.revision, true)
                }
            }
            Err(_) => return 0,
        };
        if changed {
            self.inner.notify.notify_one();
        }
        revision
    }

    /// Lock-free monotonic revision check for audio threads.
    pub fn revision(&self) -> u64 {
        self.inner.revision.load(Ordering::Acquire)
    }

    /// Read the newest config and its revision.
    pub fn snapshot(&self) -> ViewerAudioSnapshot {
        self.inner
            .state
            .lock()
            .map(|guard| *guard)
            .unwrap_or_default()
    }

    /// Read the newest config.
    pub fn config(&self) -> StreamAudioConfig {
        self.snapshot().config
    }

    /// Clone the wakeup handle awaited by the media worker loop.
    pub fn notifier(&self) -> Arc<Notify> {
        self.inner.notify.clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_clamps_gain_and_skips_session_opt_in_in_serde() {
        let clamped = StreamAudioConfig::clamped(350, false);
        assert_eq!(clamped.percent, 200);
        assert!((clamped.effective_gain() - 2.0).abs() < f64::EPSILON);
        assert!(!clamped.can_fallback_to_adm());

        let muted = StreamAudioConfig::clamped(150, true);
        assert_eq!(muted.effective_gain(), 0.0);
        assert!(!muted.can_fallback_to_adm());

        let unity = StreamAudioConfig::default();
        assert_eq!(unity.percent, 100);
        assert!(!unity.muted);
        assert!((unity.effective_gain() - 1.0).abs() < f64::EPSILON);
        assert!(unity.can_fallback_to_adm());

        let opt_in = StreamAudioConfig::clamped(150, false).with_allow_adm_100(true);
        assert!(opt_in.can_fallback_to_adm());
        let json = serde_json::to_string(&opt_in).unwrap();
        assert!(!json.contains("allow_adm_100"));
        let decoded: StreamAudioConfig = serde_json::from_str(&json).unwrap();
        assert_eq!(decoded.percent, 150);
        assert!(!decoded.muted);
        assert!(!decoded.allow_adm_100);
    }

    #[test]
    fn slot_coalesces_rapid_updates_without_losing_latest() {
        let slot = ViewerAudioSlot::new(StreamAudioConfig::default());
        for percent in 1..=200_u16 {
            slot.set(StreamAudioConfig::clamped(percent, false));
        }
        let snap = slot.snapshot();
        assert_eq!(snap.config.percent, 200);
        assert_eq!(snap.revision, 200);

        slot.set_muted(true);
        assert_eq!(slot.config().percent, 200);
        assert!(slot.config().muted);
        assert_eq!(slot.revision(), 201);
    }
}
