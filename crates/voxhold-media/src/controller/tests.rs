use super::*;

#[test]
fn rejects_ambiguous_and_inactive_labels() {
    let s = "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:0\r\na=msid:x audio-a\r\na=msid:x audio-b\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:1\r\na=recvonly\r\na=msid:x audio-c\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:2\r\na=msid:x audio-d\r\n";
    let owners = track_owners(s);
    assert_eq!(owners.len(), 1);
    assert_eq!(owners["2"], "d");
}

#[test]
fn controls_before_a_confirmed_join_never_reach_the_microphone() {
    let mut controller = VoiceController::new(1, 2, Controls::default(), false);
    let actions = controller.update_controls(
        Controls {
            muted: false,
            deafened: false,
            ..Controls::default()
        },
        false,
    );
    assert!(
        actions.is_empty(),
        "the panel may toggle controls while connecting; the engine stays closed"
    );
}

#[test]
fn a_server_mute_is_folded_into_the_media_state() {
    let mut controller = VoiceController::new(1, 2, Controls::default(), false);
    controller.joined = true;
    controller.server_muted = true;
    let state = controller.effective();
    assert!(state.muted);
    controller.server_muted = false;
    assert!(!controller.effective().muted);
}

#[test]
fn a_renegotiation_keeps_receiver_owners_and_reapplies_gain() {
    let mut controller = VoiceController::new(1, 2, Controls::default(), false);
    controller.joined = true;
    controller.participants = vec![Participant {
        connection_id: "alice".into(),
        user_id: 7,
        ..Participant::default()
    }];
    controller.owners.insert("0".into(), "alice".into());
    let track = controller.media_event(Event::Track {
        track_id: "track-alice".into(),
        stream_id: None,
        mid: Some("0".into()),
    });
    assert!(matches!(
        track.first(),
        Some(Action::Media(Command::Volume { gain, .. })) if (*gain - 1.0).abs() < f64::EPSILON
    ));
    let mut volumes = std::collections::BTreeMap::new();
    volumes.insert(7, 50);
    controller.update_controls(
        Controls {
            user_volumes: volumes,
            ..Controls::default()
        },
        false,
    );
    let actions = controller.on_signal(
        "voice.webrtc_offer",
        &json!({
            "sdp": "m=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:0\r\na=msid:x audio-alice\r\n"
        }),
    );
    assert!(
        actions.iter().any(|action| matches!(
            action,
            Action::Media(Command::Volume { track_id, gain, .. })
                if track_id == "track-alice" && (*gain - 0.5).abs() < f64::EPSILON
        )),
        "the surviving receiver keeps its owner and numeric gain: {actions:?}"
    );
    assert!(matches!(
        actions.first(),
        Some(Action::Media(Command::Offer { .. }))
    ));
}

#[test]
fn input_level_reports_the_pre_gate_meter_and_capture_aggregates() {
    let mut controller = VoiceController::new(1, 2, Controls::default(), false);
    controller.media_event(Event::InputLevel {
        level: 0.42,
        muted: false,
        dropped: 7,
        underruns: 2,
        overflow_blocks: 3,
        late_ticks: 11,
        late_sends: 4,
        source_errors: 5,
    });
    assert!((controller.local_level - 0.42).abs() < f64::EPSILON);
    assert!(!controller.input_muted);
    assert_eq!(controller.input_dropped, 7);
    assert_eq!(controller.input_underruns, 2);
    assert_eq!(controller.input_overflow_blocks, 3);
    assert_eq!(controller.input_late_ticks, 11);
    assert_eq!(controller.input_late_sends, 4);
    assert_eq!(controller.input_source_errors, 5);
}

#[test]
fn input_level_is_not_overwritten_by_the_post_gate_source_level() {
    let mut controller = VoiceController::new(1, 2, Controls::default(), false);
    controller.media_event(Event::InputLevel {
        level: 0.2,
        muted: false,
        dropped: 0,
        underruns: 0,
        overflow_blocks: 0,
        late_ticks: 0,
        late_sends: 0,
        source_errors: 0,
    });
    controller.media_event(Event::Level {
        track_id: None,
        level: 0.0,
    });
    assert!(
        (controller.local_level - 0.2).abs() < f64::EPSILON,
        "the pre-gate meter must keep its own scale"
    );
    let mut platform = VoiceController::new(1, 2, Controls::default(), false);
    platform.media_event(Event::Level {
        track_id: None,
        level: 0.4,
    });
    assert!((platform.local_level - 0.4).abs() < f64::EPSILON);
}

#[test]
fn platform_fallback_restores_the_source_level_meter() {
    let mut controller = VoiceController::new(1, 2, Controls::default(), false);
    controller.media_event(Event::InputLevel {
        level: 0.2,
        muted: false,
        dropped: 0,
        underruns: 0,
        overflow_blocks: 0,
        late_ticks: 0,
        late_sends: 0,
        source_errors: 0,
    });
    controller.media_event(Event::Audio {
        capture: "platform",
        noise_mode: "auto",
        echo_cancellation: true,
        auto_gain_control: true,
        software_mixer: true,
    });
    controller.media_event(Event::Level {
        track_id: None,
        level: 0.4,
    });
    assert!((controller.local_level - 0.4).abs() < f64::EPSILON);
}

#[test]
fn applied_audio_carries_the_actual_fallback_mode() {
    let mut controller = VoiceController::new(1, 2, Controls::default(), false);
    controller.media_event(Event::Audio {
        capture: "platform",
        noise_mode: "auto",
        echo_cancellation: true,
        auto_gain_control: true,
        software_mixer: false,
    });
    let applied = controller.applied_audio.as_ref().unwrap();
    assert_eq!(applied.capture, "platform");
    assert_eq!(applied.noise_mode, "auto");
    assert!(applied.echo_cancellation);
    assert!(
        !applied.software_mixer,
        "the mixer flag is the applied path, not a guess"
    );
}

#[test]
fn controls_to_audio_params_keep_wire_ranges() {
    let controls = Controls {
        noise_mode: crate::dsp::NoiseMode::parse("threshold"),
        noise_gate_percent: 250,
        input_gain: 9.0,
        echo_cancellation: false,
        auto_gain_control: false,
        muted: false,
        deafened: true,
        ..Controls::default()
    };
    let params = controls.audio_params();
    assert_eq!(params.mode, crate::dsp::NoiseMode::Threshold);
    assert_eq!(params.gate_percent, 100);
    assert!((params.input_gain - 2.0).abs() < f32::EPSILON);
    assert!(!params.echo_cancellation);
    assert!(!params.auto_gain_control);
    assert!(params.muted, "deafen opens no microphone");
}

#[test]
fn state_action_carries_every_dsp_field() {
    let mut controller = VoiceController::new(1, 2, Controls::default(), false);
    controller.joined = true;
    let controls = Controls {
        noise_mode: crate::dsp::NoiseMode::Threshold,
        noise_gate_percent: 42,
        input_gain: 1.25,
        echo_cancellation: false,
        auto_gain_control: true,
        ..Controls::default()
    };
    let actions = controller.update_controls(controls, false);
    let Some(Action::Media(Command::State(state))) = actions.first() else {
        panic!("expected a State media command: {actions:?}");
    };
    assert_eq!(state.noise_mode, crate::dsp::NoiseMode::Threshold);
    assert_eq!(state.noise_gate_percent, 42);
    assert!((state.input_gain - 1.25).abs() < f32::EPSILON);
    assert!(!state.echo_cancellation);
    assert!(state.auto_gain_control);
}

#[test]
fn a_control_update_keeps_the_selected_input_for_the_next_state() {
    let mut controller = VoiceController::new(
        1,
        2,
        Controls {
            input: Some("mic".into()),
            ..Controls::default()
        },
        false,
    );
    controller.joined = true;
    let actions = controller.update_controls(
        Controls {
            muted: true,
            input: Some("stale".into()),
            ..Controls::default()
        },
        false,
    );
    assert!(matches!(
        actions.first(),
        Some(Action::Media(Command::State(state)))
            if state.input.as_deref() == Some("mic")
    ));
    assert_eq!(controller.controls.input.as_deref(), Some("mic"));
}

#[test]
fn output_gain_scales_a_participant_and_a_local_mute_wins() {
    let mut controller = VoiceController::new(1, 2, Controls::default(), false);
    controller.joined = true;
    controller.participants = vec![Participant {
        connection_id: "alice".into(),
        user_id: 7,
        ..Participant::default()
    }];
    let mut volumes = std::collections::BTreeMap::new();
    volumes.insert(7, 50);
    controller.update_controls(
        Controls {
            user_volumes: volumes,
            ..Controls::default()
        },
        false,
    );
    controller.owners.insert("0".into(), "alice".into());
    let actions = controller.media_event(Event::Track {
        track_id: "track".into(),
        stream_id: None,
        mid: Some("0".into()),
    });
    assert!(matches!(
        actions.first(),
        Some(Action::Media(Command::Volume { gain, muted, .. }))
            if (*gain - 0.5).abs() < f64::EPSILON && !muted
    ));
    let muted = controller.set_local_mute("alice", true);
    assert!(matches!(
        muted.first(),
        Some(Action::Media(Command::Volume { gain, muted, .. }))
            if (*gain - 0.5).abs() < f64::EPSILON && *muted
    ));
    let restored = controller.set_local_mute("alice", false);
    assert!(matches!(
        restored.first(),
        Some(Action::Media(Command::Volume { gain, muted, .. }))
            if (*gain - 0.5).abs() < f64::EPSILON && !muted
    ));
}

#[test]
fn a_150_percent_user_volume_reaches_the_participant_track() {
    let mut controller = VoiceController::new(1, 2, Controls::default(), false);
    controller.joined = true;
    controller.participants = vec![
        Participant {
            connection_id: "alice".into(),
            user_id: 7,
            ..Participant::default()
        },
        Participant {
            connection_id: "bob".into(),
            user_id: 8,
            ..Participant::default()
        },
    ];
    controller.owners.insert("0".into(), "alice".into());
    controller.owners.insert("1".into(), "bob".into());
    for (mid, track) in [("0", "track-alice"), ("1", "track-bob")] {
        controller.media_event(Event::Track {
            track_id: track.into(),
            stream_id: None,
            mid: Some(mid.into()),
        });
    }
    let mut volumes = std::collections::BTreeMap::new();
    volumes.insert(7, 150);
    volumes.insert(8, 80);
    let actions = controller.update_controls(
        Controls {
            user_volumes: volumes,
            ..Controls::default()
        },
        false,
    );
    let mut volumes: Vec<_> = actions
        .iter()
        .filter_map(|action| match action {
            Action::Media(Command::Volume { track_id, gain, .. }) => {
                Some((track_id.as_str(), *gain))
            }
            _ => None,
        })
        .collect();
    volumes.sort_by(|a, b| a.0.cmp(b.0));
    assert_eq!(
        volumes,
        vec![("track-alice", 1.5), ("track-bob", 0.8)],
        "each user's percentage reaches that user's track: {actions:?}"
    );
}

#[test]
fn a_user_volume_never_moves_to_another_participant_after_reconnect() {
    let mut controller = VoiceController::new(1, 2, Controls::default(), false);
    controller.joined = true;
    controller.participants = vec![
        Participant {
            connection_id: "conn-a".into(),
            user_id: 8,
            ..Participant::default()
        },
        Participant {
            connection_id: "conn-b".into(),
            user_id: 7,
            ..Participant::default()
        },
    ];
    let mut volumes = std::collections::BTreeMap::new();
    volumes.insert(7, 200);
    controller.controls.user_volumes = volumes;
    controller.owners.insert("0".into(), "conn-a".into());
    controller.owners.insert("1".into(), "conn-b".into());
    let bob = controller.media_event(Event::Track {
        track_id: "track-bob".into(),
        stream_id: None,
        mid: Some("0".into()),
    });
    assert!(
        matches!(
            bob.first(),
            Some(Action::Media(Command::Volume { gain, .. }))
                if (*gain - 1.0).abs() < f64::EPSILON
        ),
        "Bob must not inherit Alice's 200 % through the reused connection id: {bob:?}"
    );
    let alice = controller.media_event(Event::Track {
        track_id: "track-alice".into(),
        stream_id: None,
        mid: Some("1".into()),
    });
    assert!(
        matches!(
            alice.first(),
            Some(Action::Media(Command::Volume { gain, .. }))
                if (*gain - 2.0).abs() < f64::EPSILON
        ),
        "Alice's own track keeps her 200 %: {alice:?}"
    );
    controller.owners.insert("2".into(), "gone".into());
    let stale = controller.media_event(Event::Track {
        track_id: "track-gone".into(),
        stream_id: None,
        mid: Some("2".into()),
    });
    assert!(matches!(
        stale.first(),
        Some(Action::Media(Command::Volume { gain, .. }))
            if (*gain - 1.0).abs() < f64::EPSILON
    ));
}

#[test]
fn one_settings_change_is_exactly_one_state_command() {
    let mut controller = VoiceController::new(
        1,
        2,
        Controls {
            input: Some("endpoint-mic".into()),
            ..Controls::default()
        },
        false,
    );
    controller.joined = true;
    let actions = controller.update_controls(
        Controls {
            input: Some("endpoint-mic".into()),
            output: Some("endpoint-spk".into()),
            bitrate_kbps: Some(96),
            input_gain: 1.4,
            output_gain: Some(1.5),
            noise_mode: crate::dsp::NoiseMode::Threshold,
            noise_gate_percent: 32,
            echo_cancellation: false,
            auto_gain_control: false,
            ..Controls::default()
        },
        false,
    );
    let states: Vec<_> = actions
        .iter()
        .filter(|action| matches!(action, Action::Media(Command::State(_))))
        .collect();
    assert_eq!(states.len(), 1, "exactly one State snapshot: {actions:?}");
    let Action::Media(Command::State(state)) = states[0] else {
        unreachable!()
    };
    assert_eq!(state.input.as_deref(), Some("endpoint-mic"));
    assert_eq!(state.output.as_deref(), Some("endpoint-spk"));
    assert_eq!(state.bitrate_kbps, Some(96));
    assert!((state.input_gain - 1.4).abs() < f32::EPSILON);
    assert_eq!(state.output_gain, Some(1.5));
    assert_eq!(state.noise_mode, crate::dsp::NoiseMode::Threshold);
    assert_eq!(state.noise_gate_percent, 32);
    assert!(!state.echo_cancellation);
    assert!(!state.auto_gain_control);
    assert_eq!(
        actions
            .iter()
            .filter(|action| matches!(action, Action::Media(_)))
            .count(),
        1,
        "no extra media command besides the one State: {actions:?}"
    );
}

#[test]
fn slider_and_room_gain_changes_avoid_redundant_state_and_volume_floods() {
    let mut controller = VoiceController::new(1, 2, Controls::default(), false);
    controller.joined = true;
    controller.participants = vec![Participant {
        connection_id: "alice".into(),
        user_id: 7,
        ..Participant::default()
    }];
    controller.owners.insert("0".into(), "alice".into());
    controller.media_event(Event::Track {
        track_id: "track-alice".into(),
        stream_id: None,
        mid: Some("0".into()),
    });
    // Changing room output_gain alone must not re-send Command::Volume or voice.state_update.
    let actions = controller.update_controls(
        Controls {
            output_gain: Some(1.6),
            ..Controls::default()
        },
        false,
    );
    assert!(
        actions
            .iter()
            .all(|a| matches!(a, Action::Media(Command::State(_)))),
        "only State expected on room gain change: {actions:?}"
    );
}

#[test]
fn reset_transport_clears_stale_tracks_and_untagged_error_while_joined_is_ignored() {
    let mut controller = VoiceController::new(1, 2, Controls::default(), false);
    controller.joined = true;
    controller.owners.insert("0".into(), "alice".into());
    controller.tracks.insert("t0".into(), "alice".into());
    controller.speaking.insert("alice".into(), true);

    assert!(
        controller
            .on_signal_with_id("error", "", &json!({"code": "bad_request"}))
            .is_empty()
    );
    assert!(
        !controller
            .on_signal_with_id("error", "", &json!({"code": "unauthorized"}))
            .is_empty()
    );

    controller.reset_transport();
    assert!(!controller.joined);
    assert!(controller.tracks.is_empty());
    assert!(controller.speaking.is_empty());
}

#[test]
fn renegotiated_offer_mutes_tracks_dropped_from_owners() {
    let mut controller = VoiceController::new(1, 2, Controls::default(), false);
    controller.joined = true;
    controller.participants = vec![Participant {
        connection_id: "alice".into(),
        user_id: 7,
        ..Participant::default()
    }];
    controller.owners.insert("0".into(), "alice".into());
    controller.media_event(Event::Track {
        track_id: "track-old".into(),
        stream_id: None,
        mid: Some("0".into()),
    });
    assert!(controller.tracks.contains_key("track-old"));

    let offer_without_mid0 = "v=0\r\no=- 1 2 IN IP4 127.0.0.1\r\ns=-\r\nt=0 0\r\nm=audio 9 UDP/TLS/RTP/SAVPF 111\r\na=mid:0\r\na=inactive\r\n";
    let actions = controller.on_signal_with_id(
        "voice.webrtc_offer",
        "",
        &json!({"sdp": offer_without_mid0}),
    );
    assert!(!controller.tracks.contains_key("track-old"));
    assert!(
        actions.iter().any(|action| matches!(
            action,
            Action::Media(Command::Volume {
                track_id,
                gain,
                muted: true
            }) if track_id == "track-old" && *gain == 0.0
        )),
        "dropped track must be explicitly muted on renegotiation: {actions:?}"
    );
}

#[test]
fn track_mids_prunes_dropped_renegotiated_and_departed_tracks() {
    let mut controller = VoiceController::new(1, 2, Controls::default(), false);
    controller.joined = true;
    controller.participants = vec![Participant {
        connection_id: "alice".into(),
        user_id: 7,
        channel_id: 2,
        ..Participant::default()
    }];
    controller.owners.insert("0".into(), "alice".into());
    controller.media_event(Event::Track {
        track_id: "track-a".into(),
        stream_id: None,
        mid: Some("0".into()),
    });
    assert_eq!(controller.track_mids.len(), 1);

    // Reassigning mid "0" to a newer track_id prunes the stale track_id.
    controller.media_event(Event::Track {
        track_id: "track-b".into(),
        stream_id: None,
        mid: Some("0".into()),
    });
    assert!(!controller.track_mids.contains_key("track-a"));
    assert_eq!(
        controller.track_mids.get("track-b").map(String::as_str),
        Some("0")
    );

    // Participant leaving prunes their tracks and track_mids and immediately
    // mutes removed tracks before renegotiation finishes.
    let actions = controller.on_signal(
        "voice.participant_left",
        &json!({"connection_id": "alice", "user_id": 7, "server_id": 1, "channel_id": 2}),
    );
    assert!(controller.tracks.is_empty());
    assert!(controller.track_mids.is_empty());
    assert!(actions.iter().any(|action| matches!(
        action,
        Action::Media(Command::Volume {
            track_id,
            gain,
            muted,
        }) if track_id == "track-b" && *gain == 0.0 && *muted
    )));
}
