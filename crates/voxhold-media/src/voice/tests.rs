use super::*;
use libwebrtc::{MediaType, rtp_sender::VideoEncoderBackend, video_codec::VideoCodec};

struct SilentSystemAudio;

impl crate::system_audio::AudioProducer for SilentSystemAudio {
    fn next_block(&mut self) -> Option<Vec<i16>> {
        None
    }

    fn failure(&self) -> Option<String> {
        None
    }

    fn dropped(&self) -> u64 {
        0
    }
}

/// A real microphone track is attached to the gate of the voice session; a
/// screen publication with its own system-audio producer starts and stops
/// beside it. The gate permission and PTT decision must survive untouched.
#[test]
fn a_screen_publication_never_touches_the_microphone_gate() {
    use libwebrtc::audio_source::{AudioSourceOptions, native::NativeAudioSource};

    let factory = PeerConnectionFactory::default();
    let source = NativeAudioSource::new(
        AudioSourceOptions {
            echo_cancellation: false,
            noise_suppression: false,
            auto_gain_control: false,
        },
        crate::system_audio::SAMPLE_RATE,
        2,
        200,
    );
    let track = factory.create_audio_track("voxhold-microphone", source);
    let gate = CaptureGate::default();
    gate.attach(track);
    gate.set_joined(true);
    gate.set_server_allowed(true);
    gate.set_local(true);
    assert!(gate.enabled(), "the microphone is allowed to transmit");
    let epoch = gate.permission_epoch().load(Ordering::SeqCst);

    let engine = crate::publisher::engine::PublisherEngine::start_synthetic(
        crate::publisher::PublishRequest {
            source: crate::screen_capture::ScreenSource {
                id: 0,
                kind: crate::screen_capture::SourceKind::Monitor,
                title: "synthetic".into(),
                display_id: -1,
                width: 640,
                height: 360,
                monitor: None,
            },
            quality: crate::publisher::Quality {
                resolution: crate::publisher::Resolution::P720,
                fps: 30,
                bitrate_kbps: 1_000,
                audio_bitrate_kbps: 64,
            },
            codec: crate::publisher::Codec::Vp8,
            audio: true,
            audio_scope: crate::system_audio::AudioScope::Device,
            encoder: Default::default(),
        },
        Vec::new(),
        "all".into(),
        false,
        (320, 180),
        Some(Box::new(SilentSystemAudio)),
    )
    .expect("publisher engine");

    std::thread::sleep(Duration::from_millis(200));
    assert!(
        gate.enabled(),
        "the running publication must not close the microphone gate"
    );
    assert_eq!(
        gate.permission_epoch().load(Ordering::SeqCst),
        epoch,
        "the publication must not change the gate generation"
    );

    drop(engine);
    assert!(
        gate.enabled(),
        "stopping the share must leave the microphone gate open"
    );
    assert_eq!(
        gate.permission_epoch().load(Ordering::SeqCst),
        epoch,
        "stopping the share must not latch the microphone"
    );
}

#[test]
fn installed_webrtc_build_has_voxhold_web_codecs() {
    let factory = PeerConnectionFactory::default();
    let video = factory.video_encoder_codecs(VideoEncoderBackend::Auto);
    let receive_video = factory.get_rtp_receiver_capabilities(MediaType::Video);
    for (codec, name) in [
        (VideoCodec::VP8, "VP8"),
        (VideoCodec::VP9, "VP9"),
        (VideoCodec::H264, "H264"),
        (VideoCodec::AV1, "AV1"),
    ] {
        assert!(video.contains(&codec), "no {name} encoder: {video:?}");
        let mime = format!("video/{name}");
        assert!(
            receive_video
                .codecs
                .iter()
                .any(|codec| codec.mime_type.eq_ignore_ascii_case(&mime)),
            "no {name} decoder"
        );
    }
    for capabilities in [
        factory.get_rtp_sender_capabilities(MediaType::Audio),
        factory.get_rtp_receiver_capabilities(MediaType::Audio),
    ] {
        assert!(capabilities.codecs.iter().any(|codec| {
            codec.mime_type.eq_ignore_ascii_case("audio/opus") && codec.clock_rate == Some(48_000)
        }));
    }
}

#[test]
fn trickle_ice_is_matched_to_the_offer_generation() {
    let mut candidate = Candidate {
        candidate: "candidate:1 1 udp 1 127.0.0.1 9999 typ host ufrag old".into(),
        sdp_mid: Some("0".into()),
        sdp_mline_index: Some(0),
        username_fragment: None,
    };
    let offer = RemoteSdp::new("v=0\r\na=ice-ufrag:new\r\n");
    assert!(!offer.accepts(&candidate));
    candidate.username_fragment = Some("new".into());
    assert!(offer.accepts(&candidate));
}

#[test]
#[cfg(windows)]
#[ignore = "opens the Windows audio device; run manually"]
fn switching_back_to_software_stops_the_adm_recording() {
    let capture = Arc::new(CaptureGate::default());
    let events = Arc::new(Events::default());
    let mut session = Session::new(
        Vec::new(),
        "all",
        Controls::default(),
        &events,
        capture,
        Arc::new(Notify::new()),
        None,
    )
    .expect("default microphone");
    session
        .install_platform_input(None, &events)
        .expect("platform ADM");
    assert!(session.audio.running(true));
    session
        .install_software_input(None, &events)
        .expect("software capture");
    assert!(
        !session.audio.running(true),
        "software capture must be the only microphone owner"
    );
}

#[test]
#[cfg(windows)]
#[ignore = "opens the Windows audio device; run manually"]
fn a_failed_software_capture_recovers_on_the_system_input() {
    let capture = Arc::new(CaptureGate::default());
    let events = Arc::new(Events::default());
    let session = Session::new(
        Vec::new(),
        "all",
        Controls::default(),
        &events,
        capture,
        Arc::new(Notify::new()),
        None,
    )
    .expect("default microphone");
    let mut session = session;
    session.mic.as_ref().expect("software capture").test_fail();
    session.device_check = std::time::Instant::now() - Duration::from_secs(3);
    session.check_devices(&events);
    assert!(
        session.mic.as_ref().is_some_and(|mic| !mic.failed()),
        "the capture must be restarted instead of staying dead"
    );
    let mut saw = false;
    while let Some(event) = events.poll(Duration::ZERO) {
        if matches!(event, Event::DeviceError { .. }) {
            saw = true;
        }
    }
    assert!(saw, "the recovery must be reported to the UI");
}

#[test]
#[cfg(windows)]
#[ignore = "opens the Windows audio device; run manually"]
fn an_explicit_missing_microphone_retry_keeps_the_system_input() {
    let capture = Arc::new(CaptureGate::default());
    let events = Arc::new(Events::default());
    let controls = Controls {
        input: Some("9999:Definitely Missing".into()),
        ..Controls::default()
    };
    let mut session = Session::new(
        Vec::new(),
        "all",
        controls,
        &events,
        capture,
        Arc::new(Notify::new()),
        None,
    )
    .expect("the call must start on the system input");
    assert!(session.controls.input.is_none());
    session
        .switch_input(Some("9999:Definitely Missing".into()), true, &events)
        .expect("an explicit retry must fall back, not fail the session");
    assert!(session.controls.input.is_none());
    let mut saw = false;
    while let Some(event) = events.poll(Duration::ZERO) {
        if matches!(event, Event::DeviceError { .. }) {
            saw = true;
        }
    }
    assert!(saw, "the repeated selection must report the fallback");
}

#[test]
#[cfg(windows)]
#[ignore = "opens the Windows audio device; run manually"]
fn platform_adm_and_the_software_source_coexist() {
    use libwebrtc::audio_frame::AudioFrame;

    let audio = PlatformAudio::new(false).expect("platform ADM");
    let source = libwebrtc::audio_source::native::NativeAudioSource::new(
        capture::source_options(),
        capture::SAMPLE_RATE,
        1,
        0,
    );
    let track = audio.0.create_audio_track("coexist", source.clone());
    assert!(track.enabled());
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let block = vec![0_i16; (capture::SAMPLE_RATE / 100) as usize];
    for _ in 0..10 {
        let frame = AudioFrame {
            data: std::borrow::Cow::Borrowed(&block),
            sample_rate: capture::SAMPLE_RATE,
            num_channels: 1,
            samples_per_channel: block.len() as u32,
        };
        runtime.block_on(source.capture_frame(&frame)).unwrap();
    }
}

#[test]
#[cfg(windows)]
#[ignore = "opens the Windows audio device; run manually"]
fn a_missing_saved_microphone_does_not_fail_the_join() {
    let capture = Arc::new(CaptureGate::default());
    let events = Arc::new(Events::default());
    let controls = Controls {
        input: Some("9999:Definitely Missing".into()),
        ..Controls::default()
    };
    let session = Session::new(
        Vec::new(),
        "all",
        controls,
        &events,
        capture,
        Arc::new(Notify::new()),
        None,
    )
    .expect("a stale saved microphone must not abort the join");
    assert!(
        session.controls.input.is_none(),
        "the dead saved id must be cleared after the fallback"
    );
    drop(session);
    let mut saw_device_error = false;
    let mut applied = None;
    while let Some(event) = events.poll(Duration::ZERO) {
        match event {
            Event::DeviceError { .. } => saw_device_error = true,
            Event::Audio {
                capture,
                noise_mode,
                echo_cancellation,
                auto_gain_control,
                ..
            } => {
                applied = Some((capture, noise_mode, echo_cancellation, auto_gain_control));
            }
            _ => {}
        }
    }
    assert!(saw_device_error, "the fallback must be reported");
    match applied {
        Some(("software", "auto", false, true)) | Some(("platform", "auto", false, true)) => {}
        other => panic!("unexpected fallback audio mode: {other:?}"),
    }
}

#[test]
fn a_software_track_waits_for_its_own_capture_acknowledgement() {
    let factory = PeerConnectionFactory::default();
    let source_a = libwebrtc::audio_source::native::NativeAudioSource::new(
        capture::source_options(),
        capture::SAMPLE_RATE,
        capture::CHANNELS,
        0,
    );
    let source_b = libwebrtc::audio_source::native::NativeAudioSource::new(
        capture::source_options(),
        capture::SAMPLE_RATE,
        capture::CHANNELS,
        0,
    );
    let track_a = factory.create_audio_track("ack-a", source_a.clone());
    let track_b = factory.create_audio_track("ack-b", source_b.clone());
    let gate = CaptureGate::default();
    gate.attach_source(track_a.clone(), source_a, 11);
    gate.set_joined(true);
    gate.set_server_allowed(true);
    gate.set_local(true);
    assert!(
        !track_a.enabled(),
        "an opened software track must stay silent until the capture thread flushes"
    );
    let generation = gate.permission_epoch().load(Ordering::SeqCst);
    // Capture B may start before its track replaces A in the sender.
    gate.acknowledge(12, generation);
    assert!(
        !track_a.enabled(),
        "a different capture instance must not acknowledge A's old queue"
    );
    gate.acknowledge(11, generation);
    assert!(
        track_a.enabled(),
        "the acknowledged generation may transmit"
    );
    // A later mute/unmute edge must close the track again before the next
    // acknowledgement, so an old block stuck in the sender cannot leak.
    gate.set_local(false);
    gate.set_local(true);
    assert!(
        !track_a.enabled(),
        "a new generation must wait for its own flush acknowledgement"
    );
    // Replacing the sender track resets the acknowledgement. A's late ack
    // must not enable B, and B must acknowledge its own generation.
    gate.attach_source(track_b.clone(), source_b, 12);
    let generation = gate.permission_epoch().load(Ordering::SeqCst);
    gate.acknowledge(11, generation);
    assert!(
        !track_b.enabled(),
        "the old capture cannot enable the new track"
    );
    gate.acknowledge(12, generation);
    assert!(track_b.enabled());
}

#[test]
fn platform_watchdog_requires_pcm_not_just_initialization() {
    assert!(!output::platform_input_stalled(
        true,
        true,
        true,
        Duration::from_millis(100),
        Duration::from_secs(30)
    ));
    assert!(
        output::platform_input_stalled(
            true,
            true,
            true,
            Duration::from_secs(3),
            Duration::from_secs(30)
        ),
        "an initialized but silent ADM is stale"
    );
    assert!(
        output::platform_input_stalled(
            true,
            true,
            true,
            Duration::from_secs(3),
            Duration::from_secs(30)
        ),
        "a stopped captured-duration counter must trigger recovery"
    );
    assert!(
        !output::platform_input_stalled(
            true,
            false,
            false,
            Duration::from_secs(30),
            Duration::from_secs(30)
        ),
        "no stats before the transport connects are not a stall"
    );
    assert!(!output::platform_input_stalled(
        true,
        true,
        false,
        Duration::from_secs(30),
        Duration::from_secs(1)
    ));
    assert!(output::platform_input_stalled(
        true,
        true,
        false,
        Duration::from_secs(30),
        INPUT_CAPTURE_GRACE
    ));
    assert!(output::platform_input_stalled(
        false,
        false,
        false,
        Duration::from_secs(30),
        Duration::from_secs(30)
    ));
}

#[test]
fn recovery_ladder_bounds_the_silent_system_input_before_the_adm() {
    assert_eq!(
        input::recovery_step(true, false, 0),
        input::RecoveryStep::ReopenSelected,
        "the selected device gets one reopen"
    );
    assert_eq!(
        input::recovery_step(true, true, 0),
        input::RecoveryStep::System,
        "a silent selected device falls through to the system input"
    );
    assert_eq!(
        input::recovery_step(true, true, MAX_SYSTEM_INPUT_ATTEMPTS),
        input::RecoveryStep::Platform,
        "a system device that opens but never delivers PCM must not loop forever"
    );
    assert_eq!(
        input::recovery_step(false, false, MAX_SYSTEM_INPUT_ATTEMPTS - 1),
        input::RecoveryStep::System,
        "the last system attempt is still used"
    );
    assert_eq!(
        input::recovery_step(false, false, MAX_SYSTEM_INPUT_ATTEMPTS),
        input::RecoveryStep::Platform
    );
}

#[test]
fn platform_device_names_are_matched_only_when_unique() {
    let unique = platform::unique_name_match(
        "USB Headset",
        [(0, "Speakers".into()), (1, "USB Headset".into())].into_iter(),
    );
    assert_eq!(unique, Some(1));
    let truncated = platform::unique_name_match(
        "USB Head",
        [(0, "Speakers".into()), (1, "USB Headset".into())].into_iter(),
    );
    assert_eq!(truncated, Some(1));
    let duplicate = platform::unique_name_match(
        "USB Mic",
        [(0, "USB Mic".into()), (1, "USB Mic".into())].into_iter(),
    );
    assert_eq!(duplicate, None);
}

#[test]
fn a_missing_default_guid_does_not_select_adm_index_zero() {
    assert_eq!(
        platform::default_index(None, ["guid-0".into()].into_iter()),
        None
    );
    assert_eq!(
        platform::default_index(Some("gone"), ["guid-0".into()].into_iter()),
        None,
        "an unknown default must not fall back to index zero"
    );
    assert_eq!(
        platform::default_index(
            Some("guid-1"),
            ["guid-0".into(), "guid-1".into()].into_iter()
        ),
        Some(1)
    );
}

#[test]
fn a_legacy_output_name_uses_an_exact_match_before_a_prefix() {
    let exact = platform::unique_output_name_match(
        "Speakers",
        [(0, "Speakers".into()), (1, "Speakers 2".into())].into_iter(),
    );
    assert_eq!(exact, Some(0), "the exact name is not a prefix ambiguity");
    let prefix = platform::unique_output_name_match(
        "USB Head",
        [(0, "USB Headset".into()), (1, "Speakers".into())].into_iter(),
    );
    assert_eq!(prefix, Some(0), "one unique prefix migrates");
    let duplicate = platform::unique_output_name_match(
        "Speakers",
        [(0, "Speakers".into()), (1, "Speakers".into())].into_iter(),
    );
    assert_eq!(
        duplicate, None,
        "duplicate render names must never pick the first one"
    );
}

#[test]
#[cfg(windows)]
#[ignore = "opens the Windows audio device; run manually"]
fn platform_adm_resolves_a_saved_endpoint_id() {
    let device = crate::devices::list_devices()
        .into_iter()
        .find(|device| device.input)
        .expect("an input device");
    let audio = PlatformAudio::new(false).expect("platform ADM");
    assert!(
        audio.resolve(&device.id, true).is_some(),
        "the selected WinMM endpoint must map to a Core Audio input: {}",
        device.id
    );
}

#[test]
#[cfg(windows)]
#[ignore = "opens the Windows audio device; run manually"]
fn winmm_output_endpoint_ids_match_the_adm_playout_guids() {
    let outputs: Vec<_> = crate::devices::list_devices()
        .into_iter()
        .filter(|device| !device.input)
        .collect();
    if outputs.is_empty() {
        return;
    }
    let audio = PlatformAudio::new(false).expect("platform ADM");
    for device in outputs {
        let Some(index) = audio.resolve(&device.id, false) else {
            panic!(
                "the WinMM render endpoint must map to a Core Audio playout: {}",
                device.id
            );
        };
        assert_eq!(
            audio.device_id(index, false).as_deref(),
            Some(device.id.as_str()),
            "the resolved ADM index must name the same endpoint id"
        );
    }
}

#[test]
fn an_explicit_adm_system_default_reports_no_specific_endpoint() {
    assert_eq!(
        output::output_applied_id("", Some("default-guid".into())),
        None,
        "system default is not claimed as a specific GUID"
    );
    assert_eq!(
        output::output_applied_id("0:Speakers", Some("spk-guid".into())),
        Some("spk-guid".into())
    );
    assert_eq!(
        output::output_applied_id("0:Speakers", None),
        Some("0:Speakers".into()),
        "an endpoint-less driver keeps the legacy id"
    );
}

#[test]
fn the_adm_fallback_applies_the_saved_output_or_reports_the_default() {
    let (index, applied) = output::adm_fallback_output(
        Some("3:Speakers"),
        |_| Some(2),
        |index| (index == 2).then(|| "spk-guid".to_owned()),
    );
    assert_eq!(index, Some(2));
    assert_eq!(applied.as_deref(), Some("spk-guid"));
    assert_eq!(
        output::adm_fallback_output(Some("3:Gone"), |_| None, |_| None),
        (None, None),
        "a missing selected endpoint must not be claimed as applied"
    );
    assert_eq!(
        output::adm_fallback_output(None, |_| Some(0), |_| Some("x".into())),
        (None, None),
        "the system default is resolved at ADM start, not fixed here"
    );
}

#[test]
fn a_failed_rollback_keeps_the_output_request_pending() {
    let mut output = OutputState::new(Some("A".into()));
    assert!(!output.needs_switch(&Some("A".into())));
    output.request(Some("B".into()));
    // B fails and the rollback to A also fails: nothing is applied.
    output.failed();
    assert!(output.needs_switch(&Some("B".into())));
    // Selecting A again must reach the engine even though the selected
    // preference previously said B.
    output.request(Some("A".into()));
    assert!(output.needs_switch(&Some("A".into())));
    output.confirmed(Some("A".into()));
    assert!(!output.needs_switch(&Some("A".into())));
}

#[test]
fn empty_legacy_name_prefix_does_not_match_any_device() {
    let devices = vec![(0_u16, "Speakers".to_owned())];
    assert_eq!(
        platform::unique_output_name_match("", devices.clone().into_iter()),
        None
    );
    assert_eq!(platform::unique_name_match("", devices.into_iter()), None);
}

#[test]
fn empty_username_fragment_falls_back_to_candidate_ufrag() {
    let candidate = Candidate {
        candidate: "candidate:1 1 udp 1 127.0.0.1 9999 typ host ufrag from-sdp".into(),
        sdp_mid: Some("0".into()),
        sdp_mline_index: Some(0),
        username_fragment: Some(String::new()),
    };
    assert_eq!(candidate.ufrag(), Some("from-sdp"));

    let whitespace = Candidate {
        username_fragment: Some("   ".into()),
        ..candidate
    };
    assert_eq!(whitespace.ufrag(), Some("from-sdp"));

    let empty_offer = RemoteSdp::new("   \r\n  ");
    assert!(empty_offer.ufrags.is_empty());
}

#[tokio::test]
async fn opus_fec_and_dtx_are_enabled_on_room_sdp_answer() {
    use libwebrtc::{
        audio_source::native::NativeAudioSource,
        peer_connection::OfferOptions,
        session_description::{SdpType, SessionDescription},
    };

    let sample = "v=0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111 0\r\na=rtpmap:111 opus/48000/2\r\na=fmtp:111 minptime=10\r\na=rtpmap:0 PCMU/8000\r\n";
    let munged = sdp::enable_opus_fec_dtx(sample);
    assert!(munged.contains("a=fmtp:111 minptime=10;useinbandfec=1;usedtx=1\r\n"));

    let factory = PeerConnectionFactory::default();
    let offerer = factory
        .create_peer_connection(RtcConfiguration::default())
        .expect("offerer peer");
    let source = NativeAudioSource::new(capture::source_options(), capture::SAMPLE_RATE, 1, 0);
    let track = factory.create_audio_track("probe", source);
    offerer
        .add_track(MediaStreamTrack::Audio(track), &["voxhold-voice"])
        .expect("add track");
    let offer = offerer
        .create_offer(OfferOptions::default())
        .await
        .expect("offer");

    let mut session = Session::test_headless(Arc::new(Box::new(|_, _| Err("unused".into()))));
    let events = session.events.clone();
    session
        .answer(&offer.to_string(), &events)
        .await
        .expect("room SDP answer succeeds with FEC/DTX");

    let mut answer_sdp = None;
    while let Some(event) = events.poll(Duration::ZERO) {
        if let Event::Answer { sdp } = event {
            answer_sdp = Some(sdp);
        }
    }
    let answer_sdp = answer_sdp.expect("Event::Answer emitted");
    assert!(answer_sdp.contains("useinbandfec=1"), "{answer_sdp}");
    assert!(answer_sdp.contains("usedtx=1"), "{answer_sdp}");
    assert!(SessionDescription::parse(&answer_sdp, SdpType::Answer).is_ok());
}
