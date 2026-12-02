//! Synthetic marker track and copy counter for the audio separation tests.
//!
//! A constant tone proves that a frequency is present, not how many times it
//! is present. These markers are short impulse-like sine bursts with known
//! positions; the counter finds the burst envelope at the marker frequency and
//! returns one peak per audible copy. The module is test-only and keeps the
//! fixtures short and synthetic: no device, no server and no recorded audio.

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
pub(crate) struct MarkerProducer {
    bursts: Vec<Burst>,
    frame: u64,
    max_ms: u32,
}

impl MarkerProducer {
    pub(crate) fn new(bursts: Vec<Burst>, max_ms: u32) -> Self {
        Self {
            bursts,
            frame: 0,
            max_ms,
        }
    }
}

impl AudioProducer for MarkerProducer {
    fn next_block(&mut self) -> Option<Vec<i16>> {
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

const WINDOW_MS: u32 = 20;
const HOP_MS: u32 = 5;
/// Two peaks closer than this belong to one burst. It is larger than the
/// window so a single marker cannot be counted twice, and smaller than the
/// deliberate copy offset used by the caller.
const MERGE_MS: u32 = 60;

/// Count bursts of `frequency` in decoded mono PCM. The threshold is relative
/// to the strongest window, so the absolute Opus gain does not matter; silence
/// has no peak at all.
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
    let threshold = max * 0.25;
    let radius = (MERGE_MS / HOP_MS) as usize;
    let mut peaks: Vec<(u32, f64)> = Vec::new();
    for (index, (power, energy)) in windows.iter().copied().enumerate() {
        // A tone must dominate its own window. Without this check, leakage from
        // another marker frequency becomes a "copy" when this frequency is
        // otherwise silent, because the relative threshold is then tiny.
        if power < threshold || energy <= 1.0e-9 || power / energy < 0.10 {
            continue;
        }
        let low = index.saturating_sub(radius);
        let high = (index + radius + 1).min(windows.len());
        if windows[low..high].iter().any(|(other, _)| *other > power) {
            continue;
        }
        let center = index as u32 * HOP_MS + WINDOW_MS / 2;
        peaks.push((center, power));
    }
    peaks.sort_by_key(|(at, _)| *at);
    let mut merged: Vec<(u32, f64)> = Vec::new();
    for (at, power) in peaks {
        match merged.last_mut() {
            Some((last_at, last_power)) if at.saturating_sub(*last_at) <= MERGE_MS => {
                if power > *last_power + 1.0e-9 {
                    *last_at = at;
                    *last_power = power;
                }
            }
            _ => merged.push((at, power)),
        }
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
    let energy: f64 = samples
        .iter()
        .map(|sample| {
            let value = f64::from(*sample) / 32_768.0;
            value * value
        })
        .sum();
    (energy / samples.len() as f64).sqrt()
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
