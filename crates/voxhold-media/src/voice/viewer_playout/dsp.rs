//! Stereo DSP processor and ownership guard for stream viewer playout.

use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};

use crate::viewer_audio::StreamAudioConfig;

/// Frames per 10 ms block at 48 kHz.
pub(crate) const VIEWER_BLOCK_FRAMES: usize = 480;
/// Interleaved stereo samples per 10 ms block (`480 * 2 = 960`).
pub(crate) const VIEWER_BLOCK_SAMPLES: usize = VIEWER_BLOCK_FRAMES * 2;
/// 5 ms linear gain ramp duration in stereo frames (`48_000 * 0.005 = 240`).
pub(crate) const RAMP_FRAMES: usize = 240;
/// Peak ceiling below full scale to avoid i16 wrap.
pub(crate) const VIEWER_LIMIT_CEILING: f64 = 0.98;
const LIMIT_RELEASE: f64 = 0.02;

static VIEWER_OWNER_SERIAL: AtomicU64 = AtomicU64::new(0);

/// Synchronous ownership token checked right before every `sink.write`.
#[derive(Clone)]
pub(crate) struct ViewerOwner {
    token: u64,
    active: Arc<AtomicU64>,
}

impl ViewerOwner {
    pub(crate) fn new() -> Self {
        let token = VIEWER_OWNER_SERIAL.fetch_add(1, Ordering::Relaxed) + 1;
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

/// Stereo DSP processor: 5 ms linear gain ramp and linked stereo peak limiter.
pub(crate) struct ViewerDsp {
    current_gain: f64,
    target_gain: f64,
    ramp_step: f64,
    ramp_remaining: usize,
    limiter_gain: f64,
    scratch: [f64; VIEWER_BLOCK_SAMPLES],
}

impl ViewerDsp {
    /// Initialize with the starting config's effective gain (`0.0` when muted or
    /// at `0%` so no initial transient leaks).
    pub(crate) fn new(initial: StreamAudioConfig) -> Self {
        let gain = initial.effective_gain();
        Self {
            current_gain: gain,
            target_gain: gain,
            ramp_step: 0.0,
            ramp_remaining: 0,
            limiter_gain: 1.0,
            scratch: [0.0; VIEWER_BLOCK_SAMPLES],
        }
    }

    /// Schedule a smooth 5 ms (`240`-frame) linear ramp toward the new config's
    /// effective gain.
    pub(crate) fn set_config(&mut self, config: StreamAudioConfig) {
        let next = config.effective_gain();
        if (next - self.target_gain).abs() <= f64::EPSILON {
            return;
        }
        self.target_gain = next;
        self.ramp_remaining = RAMP_FRAMES;
        self.ramp_step = (self.target_gain - self.current_gain) / (RAMP_FRAMES as f64);
    }

    #[cfg(test)]
    pub(crate) fn current_gain(&self) -> f64 {
        self.current_gain
    }

    #[cfg(test)]
    pub(crate) fn limiter_gain(&self) -> f64 {
        self.limiter_gain
    }

    /// Advance the gain ramp and limiter release over a silent block without
    /// allocating, writing zeros into `out`.
    pub(crate) fn process_silence(&mut self, out: &mut [i16]) {
        for _ in 0..VIEWER_BLOCK_FRAMES {
            self.step_gain();
        }
        if self.limiter_gain < 1.0 {
            self.limiter_gain =
                (self.limiter_gain + (1.0 - self.limiter_gain) * LIMIT_RELEASE).min(1.0);
        }
        out.fill(0);
    }

    /// Process one 10 ms interleaved stereo block (`480 * 2 = 960` i16 samples).
    pub(crate) fn process_block(&mut self, input: &[i16], out: &mut [i16]) {
        let out_len = out.len().min(VIEWER_BLOCK_SAMPLES);
        let frames = out_len / 2;
        for frame in 0..frames {
            let gain = self.step_gain();
            let l_idx = frame * 2;
            let r_idx = l_idx + 1;
            let l_in = input.get(l_idx).copied().unwrap_or(0);
            let r_in = input.get(r_idx).copied().unwrap_or(0);
            self.scratch[l_idx] = (f64::from(l_in) / 32768.0) * gain;
            self.scratch[r_idx] = (f64::from(r_in) / 32768.0) * gain;
        }
        let block_peak = (0..frames).fold(0.0_f64, |acc, frame| {
            let l = self.scratch[frame * 2].abs();
            let r = self.scratch[frame * 2 + 1].abs();
            acc.max(l.max(r))
        });
        let mut limited = false;
        if block_peak > VIEWER_LIMIT_CEILING {
            let target = VIEWER_LIMIT_CEILING / block_peak;
            if target < self.limiter_gain {
                self.limiter_gain = target;
                limited = true;
            }
        }
        for frame in 0..frames {
            let l_idx = frame * 2;
            let r_idx = l_idx + 1;
            let l = (self.scratch[l_idx] * self.limiter_gain * 32768.0)
                .round()
                .clamp(-32768.0, 32767.0);
            let r = (self.scratch[r_idx] * self.limiter_gain * 32768.0)
                .round()
                .clamp(-32768.0, 32767.0);
            out[l_idx] = l as i16;
            out[r_idx] = r as i16;
        }
        for slot in out[frames * 2..].iter_mut() {
            *slot = 0;
        }
        if !limited && self.limiter_gain < 1.0 {
            let next_gain =
                (self.limiter_gain + (1.0 - self.limiter_gain) * LIMIT_RELEASE).min(1.0);
            if block_peak * next_gain <= VIEWER_LIMIT_CEILING {
                self.limiter_gain = next_gain;
            }
        }
    }

    #[inline]
    fn step_gain(&mut self) -> f64 {
        if self.ramp_remaining > 0 {
            self.ramp_remaining -= 1;
            if self.ramp_remaining == 0 {
                self.current_gain = self.target_gain;
            } else {
                self.current_gain += self.ramp_step;
            }
        }
        self.current_gain
    }
}
