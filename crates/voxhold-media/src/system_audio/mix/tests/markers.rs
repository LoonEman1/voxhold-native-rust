//! Marker-copy tests for the mixer. They prove that the mixer preserves each
//! source's marker exactly once and sums a genuine second copy; they do not
//! claim to remove a duplicate. Deduplication belongs to `CapturePlan` and its
//! verified `SessionRole::Reoutput` mapping.

use super::*;
use crate::publisher::engine::audio_tests::audio_marker::{
    Burst, MarkerProducer, count_bursts, rms,
};

fn marker_packets(bursts: Vec<Burst>, max_ms: u32, start_frame: u64) -> Vec<Packet> {
    let mut source = MarkerProducer::new(bursts, max_ms);
    let blocks = (max_ms / 10) as u64;
    (0..blocks)
        .map(|index| {
            let start = start_frame + index * BLOCK_FRAMES as u64;
            Packet {
                available_at: start,
                start_frame: start,
                samples: source.next_block().expect("marker block"),
            }
        })
        .collect()
}

#[test]
fn independent_sources_each_keep_one_marker_copy() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config.scripts.insert(
            1,
            marker_packets(vec![Burst::new(100, 40, 400.0, 0.08)], 1_000, 0),
        );
        config.scripts.insert(
            2,
            marker_packets(vec![Burst::new(600, 40, 400.0, 0.08)], 1_000, 0),
        );
    }
    let mut producer = start(&[1, 2], &config, &opened, &stopped).expect("start");
    let mono = render_left(&mut producer, 100);
    let counted = count_bursts(&mono, 400.0);
    assert_eq!(
        counted.count, 2,
        "one copy per source, not two: {counted:?}"
    );
    assert!(
        counted.starts_ms[0].abs_diff(120) <= 25 && counted.starts_ms[1].abs_diff(620) <= 25,
        "{counted:?}"
    );
}

#[test]
fn a_second_copy_from_another_root_at_another_time_is_not_hidden() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        config.scripts.insert(
            1,
            marker_packets(vec![Burst::new(100, 40, 400.0, 0.08)], 1_000, 0),
        );
        // The same marker arrives again through a second root 500 ms later.
        // This proves the mixer does not hide the copy; it is not dedup.
        config.scripts.insert(
            2,
            marker_packets(vec![Burst::new(100, 40, 400.0, 0.08)], 1_000, 24_000),
        );
    }
    let mut producer = start(&[1, 2], &config, &opened, &stopped).expect("start");
    let mono = render_left(&mut producer, 120);
    let counted = count_bursts(&mono, 400.0);
    assert_eq!(
        counted.count, 2,
        "a second root's delayed copy is preserved: {counted:?}"
    );
    assert!(
        counted.starts_ms[0].abs_diff(120) <= 25 && counted.starts_ms[1].abs_diff(620) <= 25,
        "{counted:?}"
    );
}

#[test]
fn a_near_simultaneous_copy_is_summed_and_the_counter_merges_it() {
    let config = SharedConfig::default();
    let opened = Log::default();
    let stopped = Log::default();
    {
        let mut config = config.lock().expect("config");
        let marker = || marker_packets(vec![Burst::new(100, 40, 400.0, 0.08)], 1_000, 0);
        config.scripts.insert(1, marker());
        config.scripts.insert(2, marker());
    }
    let mut producer = start(&[1, 2], &config, &opened, &stopped).expect("start");
    let doubled = render_left(&mut producer, 100);
    let doubled_rms = rms(&doubled);
    let counted = count_bursts(&doubled, 400.0);
    assert_eq!(
        counted.count, 1,
        "two copies at the same position merge into one peak: {counted:?}"
    );

    let single_config = SharedConfig::default();
    {
        let mut config = single_config.lock().expect("config");
        config.scripts.insert(
            1,
            marker_packets(vec![Burst::new(100, 40, 400.0, 0.08)], 1_000, 0),
        );
    }
    let mut single =
        start(&[1], &single_config, &Log::default(), &Log::default()).expect("single start");
    let one = render_left(&mut single, 100);
    let single_rms = rms(&one);
    assert!(
        (doubled_rms / single_rms - 2.0).abs() < 0.06,
        "the mixer sums a near-simultaneous copy instead of deduplicating it: \
         {single_rms} -> {doubled_rms}"
    );
}
