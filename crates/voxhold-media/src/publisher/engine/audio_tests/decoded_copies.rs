//! Decoded-path proof for copies that are too close for a coarse distance
//! merge. Kept apart from `audio_tests.rs` so both files stay under the
//! repository's file-size target. Every run is gated on the decoder reader and
//! the cases run sequentially, so load cannot shift or drop a marker.

use std::{
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};

use super::audio_marker::{
    Burst, MarkerProducer, count_bursts, energy, peak_window_rms, render_mono,
};
use super::{MARKER_PRELUDE_MS, MARKER_RUN_MS, block_on, run};

fn gated(bursts: Vec<Burst>) -> (MarkerProducer, Arc<AtomicBool>) {
    MarkerProducer::gated(bursts, MARKER_RUN_MS as u32)
}

async fn decoded(producer: MarkerProducer, gate: Arc<AtomicBool>) -> Vec<i16> {
    run(
        Some(Box::new(producer)),
        Some(gate),
        true,
        Duration::from_millis(MARKER_RUN_MS),
    )
    .await
    .expect("marker run")
    .decoded
}

/// The decoded path, not only the synthetic renderer, must preserve a copy that
/// is too close for a coarse distance merge. A 5 ms copy is in phase at 400 Hz:
/// the amplitude doubles, so the energy is about four times the single burst.
/// A 50 ms copy of 30 ms bursts is separated by a real valley and must be two
/// peaks. The attenuated case proves the relative threshold reaches a half
/// amplitude duplicate.
#[test]
fn close_and_attenuated_copies_survive_the_decoder() {
    block_on(async {
        let (single_60, gate) = gated(vec![Burst::new(MARKER_PRELUDE_MS, 60, 400.0, 0.08)]);
        let single_60 = decoded(single_60, gate).await;
        let (doubled_5ms, gate) = gated(vec![
            Burst::new(MARKER_PRELUDE_MS, 60, 400.0, 0.08),
            Burst::new(MARKER_PRELUDE_MS + 5, 60, 400.0, 0.08),
        ]);
        let doubled_5ms = decoded(doubled_5ms, gate).await;

        let (single_30, gate) = gated(vec![Burst::new(MARKER_PRELUDE_MS, 30, 400.0, 0.08)]);
        let single_30 = decoded(single_30, gate).await;
        let (doubled_50ms, gate) = gated(vec![
            Burst::new(MARKER_PRELUDE_MS, 30, 400.0, 0.08),
            Burst::new(MARKER_PRELUDE_MS + 50, 30, 400.0, 0.08),
        ]);
        let doubled_50ms = decoded(doubled_50ms, gate).await;
        let (attenuated_50ms, gate) = gated(vec![
            Burst::new(MARKER_PRELUDE_MS, 30, 400.0, 0.08),
            Burst::new(MARKER_PRELUDE_MS + 50, 30, 400.0, 0.04),
        ]);
        let attenuated_50ms = decoded(attenuated_50ms, gate).await;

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
        let observed_5ms = energy(&doubled_5ms) / energy(&single_60);
        let expected_peak = peak_window_rms(
            &render_mono(
                &[
                    Burst::new(MARKER_PRELUDE_MS, 60, 400.0, 0.08),
                    Burst::new(MARKER_PRELUDE_MS + 5, 60, 400.0, 0.08),
                ],
                MARKER_RUN_MS as u32,
            ),
            10,
        ) / peak_window_rms(
            &render_mono(
                &[Burst::new(MARKER_PRELUDE_MS, 60, 400.0, 0.08)],
                MARKER_RUN_MS as u32,
            ),
            10,
        );
        let observed_peak = peak_window_rms(&doubled_5ms, 10) / peak_window_rms(&single_60, 10);
        println!(
            "close copies: 5 ms energy {observed_5ms:.2} (reference {expected_5ms:.2}), peak {observed_peak:.2} (reference {expected_peak:.2}); 50 ms {:?}; attenuated {:?}",
            count_bursts(&doubled_50ms, 400.0),
            count_bursts(&attenuated_50ms, 400.0)
        );
        // The peak-window ratio survives a dropped frame; the total-energy
        // range also tolerates one lost Opus frame.
        assert!(
            (observed_peak / expected_peak - 1.0).abs() < 0.25,
            "a 5 ms in-phase copy must double the decoded amplitude like the reference: {observed_peak} vs {expected_peak}"
        );
        assert!(
            (3.0..=4.4).contains(&observed_5ms),
            "a 5 ms in-phase copy must roughly quadruple the decoded energy (reference {expected_5ms}): {observed_5ms}"
        );
        assert_eq!(
            count_bursts(&doubled_5ms, 400.0).count,
            1,
            "an in-phase copy is one envelope peak; the energy and peak checks cover it"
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
        let observed_50ms = energy(&doubled_50ms) / energy(&single_30);
        assert!(
            (observed_50ms / expected_50ms - 1.0).abs() < 0.25,
            "a 50 ms gapped copy must roughly double the decoded energy: {observed_50ms} vs {expected_50ms}"
        );
        assert_eq!(
            count_bursts(&doubled_50ms, 400.0).count,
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
        let observed_attenuated = energy(&attenuated_50ms) / energy(&single_30);
        assert!(
            (observed_attenuated / expected_attenuated - 1.0).abs() < 0.25,
            "a half-amplitude copy must add a quarter of the energy: {observed_attenuated} vs {expected_attenuated}"
        );
        assert_eq!(
            count_bursts(&attenuated_50ms, 400.0).count,
            2,
            "the relative threshold must still count a half-amplitude copy"
        );
    });
}

/// A 60 ms burst and a 50 ms copy overlap: there is no valley between them, so
/// the envelope counter must still report one peak. The copy is still audible,
/// which the decoded energy proves against the rendered reference (~2.2x).
#[test]
fn overlapping_50ms_copy_increases_energy_without_a_second_peak() {
    block_on(async {
        let (single, gate) = gated(vec![Burst::new(MARKER_PRELUDE_MS, 60, 400.0, 0.08)]);
        let single = decoded(single, gate).await;
        let (overlap, gate) = gated(vec![
            Burst::new(MARKER_PRELUDE_MS, 60, 400.0, 0.08),
            Burst::new(MARKER_PRELUDE_MS + 50, 60, 400.0, 0.08),
        ]);
        let overlap = decoded(overlap, gate).await;

        let expected = energy(&render_mono(
            &[
                Burst::new(MARKER_PRELUDE_MS, 60, 400.0, 0.08),
                Burst::new(MARKER_PRELUDE_MS + 50, 60, 400.0, 0.08),
            ],
            MARKER_RUN_MS as u32,
        )) / energy(&render_mono(
            &[Burst::new(MARKER_PRELUDE_MS, 60, 400.0, 0.08)],
            MARKER_RUN_MS as u32,
        ));
        let observed = energy(&overlap) / energy(&single);
        println!("overlapping copy: energy {observed:.2} (reference {expected:.2})");
        assert!(
            (observed / expected - 1.0).abs() < 0.25,
            "an overlapping 50 ms copy must add the reference energy: {observed} vs {expected}"
        );
        assert!(
            observed > 2.0,
            "an overlapping in-phase copy must be clearly louder: {observed}"
        );
        assert_eq!(
            count_bursts(&overlap, 400.0).count,
            1,
            "overlapping bursts have no valley and stay one envelope peak"
        );
    });
}
