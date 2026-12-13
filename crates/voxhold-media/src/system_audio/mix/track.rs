//! Per-root track queue, alignment, and fade-in / fade-out envelopes.

use std::collections::VecDeque;

use super::{BLOCK_FRAMES, BLOCK_SAMPLES, CHANNELS, CaptureSource, MAX_QUEUE_BLOCKS, RAMP_FRAMES};
use crate::system_audio::timeline::{TimedBlock, align_block};

pub(super) struct Track {
    pub(super) source: Option<Box<dyn CaptureSource>>,
    queue: VecDeque<TimedBlock>,
    /// Last sample delivered by this source, used for a per-source fade.
    last: [i16; CHANNELS as usize],
    playing: bool,
    /// Cumulative counters of this root before this open. They keep a
    /// remove/re-add from resetting the public statistics.
    base_dropped: u64,
    base_late: u64,
    queue_dropped: u64,
    late: u64,
    source_dropped: u64,
}

impl Track {
    pub(super) fn new(source: Box<dyn CaptureSource>, base_dropped: u64, base_late: u64) -> Self {
        Self {
            source: Some(source),
            queue: VecDeque::with_capacity(MAX_QUEUE_BLOCKS),
            last: [0; CHANNELS as usize],
            playing: false,
            base_dropped,
            base_late,
            queue_dropped: 0,
            late: 0,
            source_dropped: 0,
        }
    }

    pub(super) fn total_dropped(&self) -> u64 {
        self.base_dropped
            .saturating_add(self.queue_dropped)
            .saturating_add(self.source_dropped)
    }

    pub(super) fn total_late(&self) -> u64 {
        self.base_late.saturating_add(self.late)
    }

    fn refresh_source_dropped(&mut self) {
        self.source_dropped = self.source.as_ref().map_or(0, |source| source.dropped());
    }

    /// Move everything currently available into the bounded queue. The loop is
    /// capped, so a misbehaving source cannot hold the engine tick.
    fn pump(&mut self, now_frame: u64) {
        for _ in 0..MAX_QUEUE_BLOCKS {
            let next = match self.source.as_mut() {
                Some(source) => source.poll(now_frame),
                None => break,
            };
            let Some(mut block) = next else {
                break;
            };
            if !block.is_full_block() {
                self.queue_dropped += 1;
                continue;
            }
            block.start_frame = align_block(block.start_frame);
            if self.queue.len() >= MAX_QUEUE_BLOCKS {
                self.queue.pop_front();
                self.queue_dropped += 1;
            }
            self.queue.push_back(block);
        }
        self.refresh_source_dropped();
    }

    /// Add this source's contribution for `position` into `out`. A block that
    /// starts before the master position is stale: it is counted and dropped,
    /// never replayed. A block that starts later stays queued for its slot.
    /// A popped `TimedBlock.samples` buffer is optionally returned via `recycle`
    /// so `MultiSourceProducer::next_block` can reuse it without allocating.
    pub(super) fn render(
        &mut self,
        position: u64,
        out: &mut [i32; BLOCK_SAMPLES],
        recycle: &mut Option<Vec<i16>>,
    ) {
        self.pump(position);
        while self
            .queue
            .front()
            .is_some_and(|block| block.start_frame < position)
        {
            if let Some(stale) = self.queue.pop_front() {
                if recycle.is_none() && stale.samples.capacity() >= BLOCK_SAMPLES {
                    *recycle = Some(stale.samples);
                }
            }
            self.queue_dropped += 1;
            self.late += 1;
        }
        let block = match self.queue.front() {
            Some(block) if block.start_frame == position => self.queue.pop_front(),
            _ => None,
        };
        match block {
            Some(block) => {
                if self.playing {
                    self.add_block(&block.samples, out);
                } else {
                    self.add_with_fade_in(&block.samples, out);
                }
                self.playing = true;
                let channels = CHANNELS as usize;
                let last_frame = (BLOCK_FRAMES as usize - 1) * channels;
                self.last
                    .copy_from_slice(&block.samples[last_frame..last_frame + channels]);
                if recycle.is_none() && block.samples.capacity() >= BLOCK_SAMPLES {
                    *recycle = Some(block.samples);
                }
            }
            None if self.playing => {
                self.add_fade_out(out);
                self.playing = false;
                self.last = [0; CHANNELS as usize];
            }
            None => {}
        }
        self.refresh_source_dropped();
    }

    /// A steady source block must not be attenuated: the fade belongs only to
    /// the first block after a start or resume, never to every 10 ms block.
    fn add_block(&self, input: &[i16], out: &mut [i32; BLOCK_SAMPLES]) {
        for (target, sample) in out.iter_mut().zip(input.iter()) {
            *target += i32::from(*sample);
        }
    }

    fn add_with_fade_in(&self, input: &[i16], out: &mut [i32; BLOCK_SAMPLES]) {
        for frame in 0..BLOCK_FRAMES as usize {
            let step = (frame + 1).min(RAMP_FRAMES) as i32;
            for channel in 0..CHANNELS as usize {
                let index = frame * CHANNELS as usize + channel;
                let sample = i32::from(input[index]);
                let value = if frame < RAMP_FRAMES {
                    let last = i32::from(self.last[channel]);
                    (last * (RAMP_FRAMES as i32 - step) + sample * step) / RAMP_FRAMES as i32
                } else {
                    sample
                };
                out[index] += value;
            }
        }
    }

    fn add_fade_out(&self, out: &mut [i32; BLOCK_SAMPLES]) {
        FadeOut { last: self.last }.add(out);
    }

    /// Hand the source to the stopper thread and return the cumulative
    /// counters. `stop`/join must never run on the audio tick: a broken device
    /// may hold the join for its full timeout.
    pub(super) fn take_for_retire(&mut self) -> (Option<Box<dyn CaptureSource>>, u64, u64) {
        self.refresh_source_dropped();
        let cleared = self.queue.len() as u64;
        self.queue.clear();
        self.queue_dropped = self.queue_dropped.saturating_add(cleared);
        let dropped = self.total_dropped();
        let late = self.total_late();
        (self.source.take(), dropped, late)
    }

    pub(super) fn fade_out(&self) -> Option<FadeOut> {
        self.playing.then_some(FadeOut { last: self.last })
    }
}

/// One block of fade-to-silence after a source is removed or fails. It is mixed
/// into the next output block so unlinking a source does not click.
pub(super) struct FadeOut {
    pub(super) last: [i16; CHANNELS as usize],
}

impl FadeOut {
    pub(super) fn add(&self, out: &mut [i32; BLOCK_SAMPLES]) {
        for frame in 0..RAMP_FRAMES {
            let step = (frame + 1) as i32;
            let remaining = RAMP_FRAMES as i32 - step;
            for channel in 0..CHANNELS as usize {
                let index = frame * CHANNELS as usize + channel;
                out[index] += i32::from(self.last[channel]) * remaining / RAMP_FRAMES as i32;
            }
        }
    }
}
