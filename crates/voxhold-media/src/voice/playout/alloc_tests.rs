//! Allocation and sample-fidelity tests for zero-copy frame taking.

use std::borrow::Cow;

use libwebrtc::audio_frame::AudioFrame;

use super::tests::test_clip;
use super::*;

/// Builds the same `AudioFrame` the pinned native sink delivers: owned PCM in
/// a `Cow`, 48 kHz mono, one 10 ms block.
fn synthetic_frame(samples: &[i16]) -> AudioFrame<'static> {
    AudioFrame {
        data: Cow::Owned(samples.to_vec()),
        sample_rate: PLAYOUT_RATE,
        num_channels: 1,
        samples_per_channel: samples.len() as u32,
    }
}

fn synthetic_block(seed: i16) -> Vec<i16> {
    (0..BLOCK_SAMPLES)
        .map(|index| {
            (index as i16)
                .wrapping_mul(7)
                .wrapping_add(seed)
                .wrapping_sub(1_000)
        })
        .collect()
}

/// Per-thread allocation probe for the PCM-copy measurement. It delegates to
/// the system allocator and counts only while the measuring thread armed it, so
/// tests running in parallel on other threads do not distort the numbers.
mod alloc_probe {
    use std::{
        alloc::{GlobalAlloc, Layout, System},
        cell::Cell,
    };

    #[derive(Clone, Copy)]
    struct Probe {
        active: bool,
        allocations: usize,
        bytes: usize,
    }

    impl Probe {
        const INACTIVE: Self = Self {
            active: false,
            allocations: 0,
            bytes: 0,
        };
    }

    thread_local! {
        static PROBE: Cell<Probe> = const { Cell::new(Probe::INACTIVE) };
    }

    fn record(size: usize) {
        let _ = PROBE.try_with(|probe| {
            let mut snapshot = probe.get();
            if snapshot.active {
                snapshot.allocations += 1;
                snapshot.bytes += size;
                probe.set(snapshot);
            }
        });
    }

    pub(super) fn measure<R>(body: impl FnOnce() -> R) -> (R, usize, usize) {
        // Force const-initialized TLS before the probe is armed.
        PROBE.with(|_| {});
        PROBE.with(|probe| {
            probe.set(Probe {
                active: true,
                allocations: 0,
                bytes: 0,
            });
        });
        let result = body();
        let (allocations, bytes) = PROBE.with(|probe| {
            let snapshot = probe.get();
            probe.set(Probe::INACTIVE);
            (snapshot.allocations, snapshot.bytes)
        });
        (result, allocations, bytes)
    }

    pub(super) struct Counting;

    // SAFETY: every operation delegates to `System`; the probe only reads a
    // const-initialized thread-local and never allocates.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            record(layout.size());
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            unsafe { System.dealloc(ptr, layout) }
        }
    }

    #[global_allocator]
    static GLOBAL: Counting = Counting;
}

#[test]
fn the_frame_take_keeps_every_decoded_sample_in_order() {
    let samples = synthetic_block(-7_000);
    let expected = samples.clone();
    let frame = synthetic_frame(&samples);
    let original = frame.data.as_ptr();
    let taken = take_frame_data(frame);

    assert_eq!(taken, expected, "same samples, order and length");
    assert_eq!(taken.len(), BLOCK_SAMPLES);
    assert_eq!(
        taken.as_ptr(),
        original,
        "an owned frame buffer is moved, not copied"
    );

    // The expression this replaces produced the same PCM.
    assert_eq!(synthetic_frame(&expected).data.to_vec(), taken);

    // A borrowed Cow still yields the same samples; `into_owned` copies only
    // that (unused by the pinned sink) case.
    let borrowed = AudioFrame {
        data: Cow::Borrowed(expected.as_slice()),
        sample_rate: PLAYOUT_RATE,
        num_channels: 1,
        samples_per_channel: expected.len() as u32,
    };
    assert_eq!(take_frame_data(borrowed), expected);
}

#[test]
fn decoded_frames_reach_the_mixer_with_the_same_samples_and_order() {
    let (clip, receiver, _metrics) = test_clip(SOURCE_CHANNEL);
    let blocks: Vec<Vec<i16>> = (0_i16..3).map(|seed| synthetic_block(seed * 300)).collect();

    for block in &blocks {
        assert!(clip.push_frame("track", 1, take_frame_data(synthetic_frame(block))));
    }

    let mut epochs = Epochs::default();
    let mut pool = SourcePool::default();
    for expected in &blocks {
        match receiver.try_recv().expect("one queued frame per push") {
            Msg::Frame(id, epoch, block) => {
                assert_eq!(id, "track");
                assert_eq!(epoch, 1);
                assert_eq!(&block, expected, "the queue keeps the exact PCM");
                assert!(apply_frame(&mut epochs, &mut pool, &id, epoch, block));
            }
            _ => panic!("push_frame must enqueue a frame"),
        }
    }

    let mut mixer = Mixer::default();
    mixer.set_source("track", Source::default());
    for expected in &blocks {
        let mut out = vec![0_i16; BLOCK_SAMPLES];
        mixer.render(Bus::Voice, &mut pool, &mut out);
        assert_eq!(&out, expected, "the mixer consumes the same block");
    }
}

#[test]
fn the_owned_frame_path_removes_the_second_pcm_allocation() {
    let samples = synthetic_block(0);

    let frame = synthetic_frame(&samples);
    let (new_pcm, new_allocs, new_bytes) = alloc_probe::measure(|| take_frame_data(frame));

    let frame = synthetic_frame(&samples);
    let (old_pcm, old_allocs, old_bytes) = alloc_probe::measure(|| frame.data.to_vec());

    assert_eq!(new_pcm, old_pcm, "the PCM is bit-identical");
    assert_eq!(new_allocs, 0, "into_owned moves the owned Cow");
    assert_eq!(new_bytes, 0);
    assert_eq!(old_allocs, 1, "to_vec allocates a second buffer");
    assert_eq!(old_bytes, BLOCK_SAMPLES * size_of::<i16>());

    // The same delta through the real queue push. `track_id.to_owned()` still
    // allocates once on both paths; removing it is a separate change.
    let (clip, receiver, _metrics) = test_clip(SOURCE_CHANNEL);
    let frame = synthetic_frame(&samples);
    let (queued, new_path_allocs, _) =
        alloc_probe::measure(|| clip.push_frame("track", 1, take_frame_data(frame)));
    assert!(queued);
    assert!(receiver.try_recv().is_ok());

    let frame = synthetic_frame(&samples);
    let (queued, old_path_allocs, _) =
        alloc_probe::measure(|| clip.push_frame("track", 1, frame.data.to_vec()));
    assert!(queued);
    assert!(receiver.try_recv().is_ok());

    println!(
        "frame PCM take: to_vec {old_allocs} alloc/{old_bytes} B, into_owned \
         {new_allocs} alloc/{new_bytes} B; queue push {old_path_allocs} vs \
         {new_path_allocs} alloc"
    );
    assert_eq!(
        old_path_allocs,
        new_path_allocs + 1,
        "exactly one PCM allocation is gone from the queue path"
    );
}
