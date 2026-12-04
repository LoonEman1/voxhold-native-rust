//! Synthetic marker track and copy counter for the audio separation tests.
//!
//! A constant tone proves that a frequency is present, not how many times it
//! is present. These markers are short impulse-like sine bursts with known
//! positions; the counter finds the burst envelope at the marker frequency and
//! returns one peak per *separated* copy. An in-phase copy has no valley and is
//! measured by the energy comparison in the tests instead. The module is
//! test-only and keeps the fixtures short and synthetic: no device, no server
//! and no recorded audio.

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

use crate::system_audio::{AudioProducer, BLOCK_FRAMES, BLOCK_SAMPLES, CHANNELS, SAMPLE_RATE};

/// One marker burst in the synthetic timeline.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Burst {
    pub(crate) at_ms: u32,
    pub(crate) duration_ms: u32,
    pub(crate) frequency: f64,
    pub(crate) amplitude: f64,
}

impl Burst {
    pub(crate) fn new(at_ms: u32, duration_ms: u32, frequency: f64, amplitude: f64) -> Self {
        Self {
            at_ms,
            duration_ms,
            frequency,
            amplitude,
        }
    }

    fn start(&self) -> u64 {
        u64::from(self.at_ms) * u64::from(SAMPLE_RATE) / 1000
    }

    fn end(&self) -> u64 {
        self.start() + u64::from(self.duration_ms) * u64::from(SAMPLE_RATE) / 1000
    }

    /// A short raised-cosine edge. Without it the abrupt start and stop of a
    /// burst spread energy into every other marker frequency, and a detector
    /// for one source would report the click of another source.
    fn value(&self, sample: u64) -> f64 {
        if sample < self.start() || sample >= self.end() {
            return 0.0;
        }
        let position = sample - self.start();
        let length = self.end() - self.start();
        let edge = (u64::from(SAMPLE_RATE) / 200).max(1); // 5 ms
        let ramp = (position.min(length - position) as f64 / edge as f64).min(1.0);
        let envelope = 0.5 - 0.5 * (std::f64::consts::PI * ramp).cos();
        let phase =
            2.0 * std::f64::consts::PI * self.frequency * position as f64 / f64::from(SAMPLE_RATE);
        self.amplitude * envelope * phase.sin()
    }
}

/// A producer that plays a fixed burst script and then silence. Two bursts at
/// the same frequency are two copies of one marker, at known offsets.
///
/// A gated producer stays silent, without advancing its timeline, until the
/// decoder reader confirms that the `NativeAudioStream` exists. The script then
/// starts at its prelude regardless of how slowly the answer/`on_track` path
/// took, so the first burst cannot be lost to startup.
pub(crate) struct MarkerProducer {
    bursts: Vec<Burst>,
    frame: u64,
    max_ms: u32,
    gate: Option<Arc<AtomicBool>>,
}

impl MarkerProducer {
    /// Create an immediately active producer for synchronous mixer tests.
    pub(crate) fn new(bursts: Vec<Burst>, max_ms: u32) -> Self {
        Self {
            bursts,
            frame: 0,
            max_ms,
            gate: None,
        }
    }

    /// Create a producer that starts only after the returned gate is set by
    /// the decoder reader. The script stays silent and its timeline stays at
    /// zero until then.
    pub(crate) fn gated(bursts: Vec<Burst>, max_ms: u32) -> (Self, Arc<AtomicBool>) {
        let gate = Arc::new(AtomicBool::new(false));
        (
            Self {
                bursts,
                frame: 0,
                max_ms,
                gate: Some(gate.clone()),
            },
            gate,
        )
    }
}

impl AudioProducer for MarkerProducer {
    fn next_block(&mut self) -> Option<Vec<i16>> {
        // Not started yet: keep the timeline at zero so the prelude is measured
        // from the moment the decoder is actually listening.
        if self
            .gate
            .as_ref()
            .is_some_and(|gate| !gate.load(Ordering::Acquire))
        {
            return Some(vec![0_i16; BLOCK_SAMPLES]);
        }
        let start = self.frame * u64::from(BLOCK_FRAMES as u32);
        let block_ms = start * 1000 / u64::from(SAMPLE_RATE);
        self.frame += 1;
        let mut data = vec![0_i16; BLOCK_SAMPLES];
        if block_ms >= u64::from(self.max_ms) {
            return Some(data);
        }
        for frame in 0..BLOCK_FRAMES as usize {
            let sample = start + frame as u64;
            let value = self
                .bursts
                .iter()
                .map(|burst| burst.value(sample))
                .sum::<f64>();
            let value = (value * 32_767.0).round().clamp(-32_768.0, 32_767.0) as i16;
            for channel in 0..CHANNELS as usize {
                data[frame * CHANNELS as usize + channel] = value;
            }
        }
        Some(data)
    }

    fn failure(&self) -> Option<String> {
        None
    }

    fn dropped(&self) -> u64 {
        0
    }
}

/// Result of the copy counter. `starts_ms` are the burst centres, not exact
/// sample offsets; the test tolerates the window size.
#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Copies {
    pub(crate) count: usize,
    pub(crate) starts_ms: Vec<u32>,
}

const WINDOW_MS: u32 = 10;
const HOP_MS: u32 = 5;
/// A window counts as a marker only if its power is at least this fraction of
/// the strongest window. At 15 % an attenuated copy (half amplitude, a quarter
/// of the power) is still above the floor while leakage from an unrelated
/// frequency stays far below it.
const THRESHOLD_RATIO: f64 = 0.15;
/// Two candidate peaks belong to one burst unless the power between them drops
/// below this fraction of the weaker peak for long enough. A single burst has a
/// broad plateau with no dip, and an in-phase copy within one period produces no
/// dip at all; a close copy that is separated by silence has a valley near zero.
const VALLEY_RATIO: f64 = 0.2;
/// A decoded burst can lose one Opus frame in the middle (a 5 ms hole). Only a
/// low-power valley at least this wide splits one marker into two copies.
const MIN_GAP_MS: u32 = 15;

/// Count bursts of `frequency` in decoded mono PCM. The threshold is relative
/// to the strongest window, so the absolute Opus gain does not matter; silence
/// has no peak at all. Peaks are split by a valley, not by a fixed distance, so
/// a short copy separated by a real gap is two bursts while a plateau (or an
/// in-phase copy) is one.
pub(crate) fn count_bursts(samples: &[i16], frequency: f64) -> Copies {
    let window = (u64::from(SAMPLE_RATE) * u64::from(WINDOW_MS) / 1000) as usize;
    let hop = (u64::from(SAMPLE_RATE) * u64::from(HOP_MS) / 1000) as usize;
    if samples.len() < window || hop == 0 {
        return Copies::default();
    }
    let mut windows = Vec::new();
    let mut start = 0;
    while start + window <= samples.len() {
        let slice = &samples[start..start + window];
        let energy = slice
            .iter()
            .map(|sample| {
                let value = f64::from(*sample) / 32_768.0;
                value * value
            })
            .sum::<f64>()
            / slice.len() as f64;
        windows.push((goertzel(slice, frequency), energy));
        start += hop;
    }
    let max = windows
        .iter()
        .map(|(power, _)| *power)
        .fold(0.0_f64, f64::max);
    if max <= 1.0e-9 {
        return Copies::default();
    }
    let threshold = max * THRESHOLD_RATIO;
    // Local maxima one hop apart. A flat plateau yields several equal
    // candidates; the valley merge below collapses them again.
    let mut peaks: Vec<(usize, f64)> = Vec::new();
    for (index, (power, energy)) in windows.iter().copied().enumerate() {
        // A tone must dominate its own window. Without this check, leakage from
        // another marker frequency becomes a "copy" when this frequency is
        // otherwise silent, because the relative threshold is then tiny.
        if power < threshold || energy <= 1.0e-9 || power / energy < 0.10 {
            continue;
        }
        let low = index.saturating_sub(1);
        let high = (index + 2).min(windows.len());
        if windows[low..high]
            .iter()
            .any(|(other, _)| *other > power + 1.0e-12)
        {
            continue;
        }
        peaks.push((index, power));
    }
    let mut merged: Vec<(u32, f64)> = Vec::new();
    let mut previous: Option<usize> = None;
    for (index, power) in peaks {
        if let Some(prev) = previous {
            let weaker = power.min(merged.last().map(|(_, value)| *value).unwrap_or(0.0));
            let floor = weaker * VALLEY_RATIO;
            let low = windows[prev + 1..index]
                .iter()
                .filter(|(value, _)| *value < floor)
                .count() as u32
                * HOP_MS;
            if low < MIN_GAP_MS {
                // One burst with a broad top (or a one-frame dropout): keep the
                // stronger centre.
                if let Some(last) = merged.last_mut() {
                    if power > last.1 {
                        *last = (index as u32 * HOP_MS + WINDOW_MS / 2, power);
                    }
                }
                previous = Some(index);
                continue;
            }
        }
        merged.push((index as u32 * HOP_MS + WINDOW_MS / 2, power));
        previous = Some(index);
    }
    Copies {
        count: merged.len(),
        starts_ms: merged.into_iter().map(|(at, _)| at).collect(),
    }
}

fn goertzel(samples: &[i16], frequency: f64) -> f64 {
    let omega = 2.0 * std::f64::consts::PI * frequency / f64::from(SAMPLE_RATE);
    let coefficient = 2.0 * omega.cos();
    let (mut s1, mut s2) = (0.0_f64, 0.0_f64);
    let last = samples.len().saturating_sub(1).max(1) as f64;
    for (index, sample) in samples.iter().enumerate() {
        // Hann window: the burst edges no longer leak into every other marker
        // frequency, which would make a click look like a second source.
        let window = 0.5 - 0.5 * (2.0 * std::f64::consts::PI * index as f64 / last).cos();
        let value = f64::from(*sample) / 32_768.0 * window;
        let s0 = value + coefficient * s1 - s2;
        s2 = s1;
        s1 = s0;
    }
    let power = s1 * s1 + s2 * s2 - coefficient * s1 * s2;
    power / (samples.len() as f64).powi(2)
}

/// RMS of an i16 buffer in the 0..=1 scale.
pub(crate) fn rms(samples: &[i16]) -> f64 {
    if samples.is_empty() {
        return 0.0;
    }
    (energy(samples) / samples.len() as f64).sqrt()
}

/// Sum of squared samples in the 0..=1 scale. Unlike a time-window metric it
/// does not need the decoded copy to be aligned with the rendered reference:
/// silence adds almost nothing, so the ratio of two runs measures the copy.
pub(crate) fn energy(samples: &[i16]) -> f64 {
    samples
        .iter()
        .map(|sample| {
            let value = f64::from(*sample) / 32_768.0;
            value * value
        })
        .sum()
}

/// Strongest non-overlapping window RMS. A dropped Opus frame removes some
/// samples but leaves several steady windows in a burst, so this ratio is more
/// robust than total energy for an in-phase copy.
pub(crate) fn peak_window_rms(samples: &[i16], window_ms: u32) -> f64 {
    let window = (u64::from(SAMPLE_RATE) * u64::from(window_ms) / 1000) as usize;
    if window == 0 {
        return 0.0;
    }
    samples.chunks(window).map(rms).fold(0.0_f64, f64::max)
}

/// Render a script to mono PCM without any codec. Used to calibrate the
/// detector independently of Opus.
pub(crate) fn render_mono(bursts: &[Burst], total_ms: u32) -> Vec<i16> {
    let total = (u64::from(SAMPLE_RATE) * u64::from(total_ms) / 1000) as usize;
    let mut out = vec![0_i16; total];
    for (index, slot) in out.iter_mut().enumerate() {
        let sample = index as u64;
        let value = bursts.iter().map(|burst| burst.value(sample)).sum::<f64>();
        *slot = (value * 32_767.0).round().clamp(-32_768.0, 32_767.0) as i16;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_counter_separates_silence_one_marker_and_a_delayed_copy() {
        let silence = render_mono(&[], 1_000);
        assert_eq!(count_bursts(&silence, 400.0).count, 0);

        let one = render_mono(&[Burst::new(100, 40, 400.0, 0.08)], 1_000);
        let counted = count_bursts(&one, 400.0);
        assert_eq!(counted.count, 1, "{counted:?}");
        assert!(
            counted.starts_ms[0].abs_diff(120) <= 25,
            "the marker centre is about 120 ms: {counted:?}"
        );

        let copy = render_mono(
            &[
                Burst::new(100, 40, 400.0, 0.08),
                Burst::new(600, 40, 400.0, 0.08),
            ],
            1_000,
        );
        let counted = count_bursts(&copy, 400.0);
        assert_eq!(counted.count, 2, "{counted:?}");
        assert!(
            counted.starts_ms[0].abs_diff(120) <= 25 && counted.starts_ms[1].abs_diff(620) <= 25,
            "both copy offsets are reported: {counted:?}"
        );
    }

    #[test]
    fn a_close_copy_separated_by_silence_and_an_attenuated_copy_are_counted() {
        // 30 ms bursts leave a 20 ms valley, so a 50 ms copy is two bursts even
        // though 50 ms is exactly in phase at 400 Hz.
        let copy = render_mono(
            &[
                Burst::new(100, 30, 400.0, 0.08),
                Burst::new(150, 30, 400.0, 0.08),
            ],
            400,
        );
        let counted = count_bursts(&copy, 400.0);
        assert_eq!(
            counted.count, 2,
            "a 50 ms copy separated by silence is two bursts: {counted:?}"
        );

        // A half-amplitude copy carries a quarter of the power; the relative
        // threshold must still find it.
        let attenuated = render_mono(
            &[
                Burst::new(100, 30, 400.0, 0.08),
                Burst::new(150, 30, 400.0, 0.04),
            ],
            400,
        );
        let counted = count_bursts(&attenuated, 400.0);
        assert_eq!(counted.count, 2, "an attenuated copy: {counted:?}");

        // A burst at another marker frequency is not a copy of this one.
        let other = render_mono(
            &[
                Burst::new(100, 30, 400.0, 0.08),
                Burst::new(150, 30, 2000.0, 0.08),
            ],
            400,
        );
        assert_eq!(
            count_bursts(&other, 400.0).count,
            1,
            "leakage from the 2 kHz marker must not count"
        );
    }

    #[test]
    fn a_near_synchronous_copy_doubles_the_rms_instead_of_a_second_peak() {
        let one = render_mono(&[Burst::new(100, 60, 400.0, 0.08)], 400);
        // 400 Hz has a 2.5 ms period, so a 5 ms delay is exactly in phase.
        let doubled = render_mono(
            &[
                Burst::new(100, 60, 400.0, 0.08),
                Burst::new(105, 60, 400.0, 0.08),
            ],
            400,
        );
        let single_rms = rms(&one);
        let doubled_rms = rms(&doubled);
        assert!(
            (doubled_rms / single_rms - 2.0).abs() < 0.06,
            "an in-phase copy doubles the amplitude: {single_rms} -> {doubled_rms}"
        );
        // The envelope counter merges a near-synchronous copy into one burst,
        // which is exactly why the RMS check is required for that case.
        assert_eq!(count_bursts(&doubled, 400.0).count, 1);
    }
}
