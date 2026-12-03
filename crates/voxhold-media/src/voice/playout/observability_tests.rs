//! Observability and path-counter regressions for the software room mixer.

use std::{
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use super::tests::{
    drain, failing_then_open, session_with_mixer, wait_for_blocks, wait_until_dead,
};
use super::*;
use crate::voice::Session;

/// Populate the headless peer's receiver inventory the way the server's offer
/// does: a second peer advertises audio send tracks plus one video track, so
/// `peer.receivers()` contains real receivers without ICE or a network. The
/// video receiver exists so the diagnostics tests can prove `receivers` counts
/// only audio, matching `has_inbound_audio`.
async fn add_remote_audio_receivers(session: &Session, count: usize) {
    use libwebrtc::{
        media_stream_track::MediaStreamTrack,
        peer_connection::{AnswerOptions, OfferOptions},
        video_source::{VideoResolution, native::NativeVideoSource},
    };

    let factory = PeerConnectionFactory::default();
    let remote = factory
        .create_peer_connection(Default::default())
        .expect("a remote offerer");
    for index in 0..count {
        let source = libwebrtc::audio_source::native::NativeAudioSource::new(
            capture::source_options(),
            capture::SAMPLE_RATE,
            capture::CHANNELS,
            0,
        );
        let track = factory.create_audio_track(&format!("remote-{index}"), source);
        remote
            .add_track(MediaStreamTrack::Audio(track), &["voxhold-voice"])
            .expect("a remote audio track");
    }
    let video_source = NativeVideoSource::new(
        VideoResolution {
            width: 64,
            height: 64,
        },
        true,
    );
    let video = factory.create_video_track("remote-video", video_source);
    remote
        .add_track(MediaStreamTrack::Video(video), &["voxhold-screen"])
        .expect("a remote video track");
    let offer = remote
        .create_offer(OfferOptions::default())
        .await
        .expect("a remote offer");
    remote
        .set_local_description(offer.clone())
        .await
        .expect("a remote local description");
    session
        .peer
        .set_remote_description(offer)
        .await
        .expect("the session applies the offer");
    let answer = session
        .peer
        .create_answer(AnswerOptions::default())
        .await
        .expect("a session answer");
    session
        .peer
        .set_local_description(answer)
        .await
        .expect("a session local description");
}

/// Attach the peer's audio receivers to the current mixer exactly as the
/// production reattach path does, so the diagnostic counters can be checked.
fn attach_remote_receivers(session: &mut Session) {
    session.test_attach_all_tracks();
}

/// One sink switch reports the live peer receivers and attachment tasks. The
/// immediate report already shows `blocks_written = 0` for the device that was
/// just installed, and the worker reset keeps it per-sink afterwards.
#[tokio::test]
async fn a_switch_reports_live_path_counters_and_restarts_written_blocks() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let (open, _) = failing_then_open(0, writes);
    let mut session = session_with_mixer(open);
    add_remote_audio_receivers(&session, 2).await;
    attach_remote_receivers(&mut session);
    let events = session.events.clone();

    let playout = session.playout.as_ref().unwrap();
    wait_for_blocks(playout, STABLE_BLOCKS);
    let before = playout.written_blocks();
    let _ = drain(&events);

    let result = session.switch_playout("", &events);
    assert!(result.switched, "the system device opens");
    let (_, last) = drain(&events);
    let report = last.expect("the switch reports the new sink");
    assert_eq!(report.receivers, 2, "both audio receivers are reported");
    assert_eq!(
        report.attachments, 2,
        "each live receiver owns one attachment on a switch"
    );
    assert_eq!(
        session.peer.receivers().len(),
        3,
        "the offer carries two audio receivers and one video receiver"
    );
    assert_eq!(
        report.receivers, 2,
        "the video receiver must not be counted as an audio path"
    );
    assert_eq!(
        report.blocks_written, 0,
        "the immediate switch report must not carry the old sink's proof"
    );

    let playout = session.playout.as_ref().unwrap();
    let deadline = Instant::now() + Duration::from_secs(1);
    while playout.written_blocks() >= before && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(
        playout.written_blocks() < before,
        "a switch restarts blocks_written for the new sink"
    );
    wait_for_blocks(playout, STABLE_BLOCKS);
}

/// A resume opens a fresh mixer; the report must still name the current audio
/// receivers and the reattached tasks instead of default zeros.
#[tokio::test]
async fn a_resume_reports_live_path_counters() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let (open, _) = failing_then_open(0, writes);
    let mut session = session_with_mixer(open);
    add_remote_audio_receivers(&session, 2).await;
    attach_remote_receivers(&mut session);
    let events = session.events.clone();
    let _ = drain(&events);

    assert!(
        session.attempt_software_playout(&events, RecoveryCause::Resume),
        "the fake factory opens a replacement mixer"
    );
    let (_, last) = drain(&events);
    let report = last.expect("the resume reports the mixer");
    assert_eq!(
        report.receivers, 2,
        "the audio receivers are still reported"
    );
    assert_eq!(
        report.attachments, 2,
        "a resume reattaches each live receiver once"
    );
    let playout = session.playout.as_ref().unwrap();
    wait_for_blocks(playout, STABLE_BLOCKS);
}

/// The ADM fallback detaches the software tasks, so the final report must show
/// zero attachments and a fresh (zero) sink counter while the peer still
/// exposes its audio receivers.
#[tokio::test]
async fn an_adm_fallback_clears_attachments_and_blocks() {
    let writes = Arc::new(Mutex::new(Vec::new()));
    let (open, _) = failing_then_open(0, writes);
    let mut session = session_with_mixer(open);
    add_remote_audio_receivers(&session, 2).await;
    attach_remote_receivers(&mut session);
    let events = session.events.clone();
    wait_for_blocks(session.playout.as_ref().unwrap(), STABLE_BLOCKS);
    let _ = drain(&events);

    let now = Instant::now();
    for _ in 0..4 {
        session.playout_attempts.record_failure(now);
    }
    session.playout.as_ref().unwrap().test_stop();
    wait_until_dead(session.playout.as_ref().unwrap());
    session.tick_playout(&events);
    let (_, last) = drain(&events);
    let report = last.expect("the fallback reports the dead mixer");
    assert_eq!(report.phase, PlayoutPhase::AdmFallback);
    assert!(!report.running);
    assert_eq!(
        report.receivers, 2,
        "the peer still exposes audio receivers"
    );
    assert_eq!(report.attachments, 0, "the fallback detaches every task");
    assert_eq!(report.blocks_written, 0, "no software sink is installed");
}
