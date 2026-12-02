//! Decoded-path proof for copies that are too close for a coarse distance
//! merge. Kept apart from `audio_tests.rs` so both files stay under the
//! repository's file-size target.

use std::time::Duration;

use super::audio_marker::{Burst, MarkerProducer, count_bursts, energy, render_mono};
use super::{MARKER_PRELUDE_MS, MARKER_RUN_MS, block_on, run};

/// The decoded path, not only the synthetic renderer, must preserve a copy that
/// is too close for a coarse distance merge: 5 ms is in phase at 400 Hz and only
/// doubles the energy, while a 50 ms copy is separated by a real valley. The
/// attenuated case proves the relative threshold reaches a quieter duplicate.
#[test]
fn close_and_attenuated_copies_survive_the_decoder() {
    block_on(async {
        let burst = |at_ms: u32, duration_ms: u32, amplitude: f64| {
            vec![Burst::new(at_ms, duration_ms, 400.0, amplitude)]
        };
        let single_60 =
            MarkerProducer::new(burst(MARKER_PRELUDE_MS, 60, 0.08), MARKER_RUN_MS as u32);
        let doubled_5ms = {
            let mut bursts = burst(MARKER_PRELUDE_MS, 60, 0.08);
            bursts.extend(burst(MARKER_PRELUDE_MS + 5, 60, 0.08));
            MarkerProducer::new(bursts, MARKER_RUN_MS as u32)
        };
        let single_30 =
            MarkerProducer::new(burst(MARKER_PRELUDE_MS, 30, 0.08), MARKER_RUN_MS as u32);
        let doubled_50ms = {
            let mut bursts = burst(MARKER_PRELUDE_MS, 30, 0.08);
            bursts.extend(burst(MARKER_PRELUDE_MS + 50, 30, 0.08));
            MarkerProducer::new(bursts, MARKER_RUN_MS as u32)
        };
        let attenuated_50ms = {
            let mut bursts = burst(MARKER_PRELUDE_MS, 30, 0.08);
            bursts.extend(burst(MARKER_PRELUDE_MS + 50, 30, 0.04));
            MarkerProducer::new(bursts, MARKER_RUN_MS as u32)
        };

        let (single_60, doubled_5ms, single_30, doubled_50ms, attenuated_50ms) = tokio::join!(
            run(
                Some(Box::new(single_60)),
                true,
                Duration::from_millis(MARKER_RUN_MS)
            ),
            run(
                Some(Box::new(doubled_5ms)),
                true,
                Duration::from_millis(MARKER_RUN_MS)
            ),
            run(
                Some(Box::new(single_30)),
                true,
                Duration::from_millis(MARKER_RUN_MS)
            ),
            run(
                Some(Box::new(doubled_50ms)),
                true,
                Duration::from_millis(MARKER_RUN_MS)
            ),
            run(
                Some(Box::new(attenuated_50ms)),
                true,
                Duration::from_millis(MARKER_RUN_MS)
            ),
        );
        let single_60 = single_60.expect("single 60 ms run");
        let doubled_5ms = doubled_5ms.expect("5 ms copy run");
        let single_30 = single_30.expect("single 30 ms run");
        let doubled_50ms = doubled_50ms.expect("50 ms copy run");
        let attenuated_50ms = attenuated_50ms.expect("attenuated copy run");

        let expected_5ms = energy(&render_mono(
            &[
                Burst::new(MARKER_PRELUDE_MS, 60, 400.0, 0.08),
                Burst::new(MARKER_PRELUDE_MS + 5, 60, 400.0, 0.08),
            ],
            MARKER_RUN_MS as u32,
        )) / energy(&render_mono(
            &[Burst::new(MARKER_PRELUDE_MS, 60, 400.0, 0.08)],
            MARKER_RUN_MS as u32,
        ));
        let observed_5ms = energy(&doubled_5ms.decoded) / energy(&single_60.decoded);
        println!(
            "close copies: 5 ms energy {observed_5ms:.2} (reference {expected_5ms:.2}); 50 ms {:?}; attenuated {:?}",
            count_bursts(&doubled_50ms.decoded, 400.0),
            count_bursts(&attenuated_50ms.decoded, 400.0)
        );
        assert!(
            (observed_5ms / expected_5ms - 1.0).abs() < 0.25,
            "a 5 ms in-phase copy must double the decoded energy like the reference: {observed_5ms} vs {expected_5ms}"
        );
        assert_eq!(
            count_bursts(&doubled_5ms.decoded, 400.0).count,
            1,
            "an in-phase copy is one envelope peak; the energy check above covers it"
        );

        let expected_50ms = energy(&render_mono(
            &[
                Burst::new(MARKER_PRELUDE_MS, 30, 400.0, 0.08),
                Burst::new(MARKER_PRELUDE_MS + 50, 30, 400.0, 0.08),
            ],
            MARKER_RUN_MS as u32,
        )) / energy(&render_mono(
            &[Burst::new(MARKER_PRELUDE_MS, 30, 400.0, 0.08)],
            MARKER_RUN_MS as u32,
        ));
        let observed_50ms = energy(&doubled_50ms.decoded) / energy(&single_30.decoded);
        assert!(
            (observed_50ms / expected_50ms - 1.0).abs() < 0.25,
            "a 50 ms copy must roughly double the decoded energy: {observed_50ms} vs {expected_50ms}"
        );
        assert_eq!(
            count_bursts(&doubled_50ms.decoded, 400.0).count,
            2,
            "a 50 ms copy separated by silence is two decoded bursts"
        );

        let expected_attenuated = energy(&render_mono(
            &[
                Burst::new(MARKER_PRELUDE_MS, 30, 400.0, 0.08),
                Burst::new(MARKER_PRELUDE_MS + 50, 30, 400.0, 0.04),
            ],
            MARKER_RUN_MS as u32,
        )) / energy(&render_mono(
            &[Burst::new(MARKER_PRELUDE_MS, 30, 400.0, 0.08)],
            MARKER_RUN_MS as u32,
        ));
        let observed_attenuated = energy(&attenuated_50ms.decoded) / energy(&single_30.decoded);
        assert!(
            (observed_attenuated / expected_attenuated - 1.0).abs() < 0.25,
            "a half-amplitude copy must add a quarter of the energy: {observed_attenuated} vs {expected_attenuated}"
        );
        assert_eq!(
            count_bursts(&attenuated_50ms.decoded, 400.0).count,
            2,
            "the relative threshold must still count a half-amplitude copy"
        );
    });
}
