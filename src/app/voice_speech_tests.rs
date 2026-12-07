use super::voice_tests::{fixture, participant};
use crate::voice_room::CallPhase;
use gpui::TestAppContext;
use voxhold_media::mixer::{PlayoutPhase, PlayoutStats};
use voxhold_media::runtime::VoiceUpdate;

#[gpui::test]
async fn the_local_speech_indicator_tracks_only_this_connection(cx: &mut TestAppContext) {
    let (visual, _, voice) = fixture(cx);
    let wakeups = std::rc::Rc::new(std::cell::Cell::new(0));
    let count = wakeups.clone();
    visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            panel.set_speaking_handler(Box::new(move |_| count.set(count.get() + 1)));
            panel.test_attach_detached_handle();
            panel.test_set_call(
                7,
                CallPhase::Connecting,
                vec![participant("alice", 1)],
                vec![],
            );
            panel.test_apply_update(
                VoiceUpdate::SelfConnection(Some("alice".into())),
                window,
                cx,
            );
            panel.test_apply_update(VoiceUpdate::Connected, window, cx);

            assert!(panel.test_apply_update(
                VoiceUpdate::LocalLevel {
                    level: 0.02,
                    speaking: true
                },
                window,
                cx
            ));
            assert!(
                panel.speaking("alice"),
                "quiet speech still crosses the indicator threshold"
            );
            assert!(!panel.speaking("another-connection"));
            assert!(!panel.test_apply_update(
                VoiceUpdate::LocalLevel {
                    level: 0.03,
                    speaking: true
                },
                window,
                cx
            ));
            assert_eq!(wakeups.get(), 1, "only the edge repaints the sidebar");

            panel.mute(cx);
            assert!(!panel.speaking("alice"));
            assert!(panel.test_apply_update(
                VoiceUpdate::LocalLevel {
                    level: 0.02,
                    speaking: false
                },
                window,
                cx
            ));
            assert_eq!(wakeups.get(), 2);
            panel.mute(cx);
            assert!(
                !panel.speaking("alice"),
                "unmuting needs a fresh speech sample"
            );
            panel.test_apply_update(
                VoiceUpdate::LocalLevel {
                    level: 0.06,
                    speaking: true,
                },
                window,
                cx,
            );
            assert!(panel.speaking("alice"));
            panel.test_apply_update(VoiceUpdate::Reconnecting, window, cx);
            assert!(
                !panel.speaking("alice"),
                "reconnecting erases the old indicator"
            );
        });
    });
}

#[gpui::test]
async fn muted_local_levels_and_unchanged_playout_do_not_request_repaints(cx: &mut TestAppContext) {
    let (visual, _, voice) = fixture(cx);
    visual.update(|window, app| {
        voice.update(app, |panel, cx| {
            panel.test_attach_detached_handle();
            panel.test_set_call(
                7,
                CallPhase::Connecting,
                vec![participant("alice", 1)],
                vec![],
            );
            panel.test_apply_update(
                VoiceUpdate::SelfConnection(Some("alice".into())),
                window,
                cx,
            );
            panel.test_apply_update(VoiceUpdate::Connected, window, cx);
            panel.set_room_painted(true);

            // Establish non-zero speech/level, then mute: one update settles to 0,
            // and subsequent ambient mic levels while muted never trigger repaints.
            assert!(panel.test_apply_update(
                VoiceUpdate::LocalLevel {
                    level: 0.35,
                    speaking: true,
                },
                window,
                cx,
            ));
            panel.mute(cx);
            assert!(panel.test_apply_update(
                VoiceUpdate::LocalLevel {
                    level: 0.2,
                    speaking: true,
                },
                window,
                cx,
            ));
            assert!(!panel.test_apply_update(
                VoiceUpdate::LocalLevel {
                    level: 0.45,
                    speaking: true,
                },
                window,
                cx,
            ));
            assert!(!panel.test_apply_update(
                VoiceUpdate::LocalLevel {
                    level: 0.0,
                    speaking: false,
                },
                window,
                cx,
            ));

            // Initial Playout snapshot repaints (`running` / state change), whereas
            // unchanged or sub-threshold idle 1 Hz snapshots do not repaint.
            let base = PlayoutStats {
                running: true,
                phase: PlayoutPhase::Stable,
                blocks: 100,
                blocks_written: 100,
                p95_micros: 120,
                ..PlayoutStats::default()
            };
            assert!(panel.test_apply_update(VoiceUpdate::Playout(base), window, cx));
            let idle_next = PlayoutStats {
                blocks: 200,
                blocks_written: 200,
                p95_micros: 125,
                level: 0.001,
                ..base
            };
            assert!(!panel.test_apply_update(VoiceUpdate::Playout(idle_next), window, cx));

            // Real changes (underrun or audible level jump) still repaint.
            let underrun = PlayoutStats {
                underruns: 1,
                ..idle_next
            };
            assert!(panel.test_apply_update(VoiceUpdate::Playout(underrun), window, cx));
            let audible = PlayoutStats {
                level: 0.12,
                ..underrun
            };
            assert!(panel.test_apply_update(VoiceUpdate::Playout(audible), window, cx));
        });
    });
}
