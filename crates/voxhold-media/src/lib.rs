pub mod capabilities;
mod capture;
pub mod catalog;
pub mod controller;
pub mod dsp;
pub mod mixer;
pub mod preview;
pub mod publisher;
mod rt_thread;
pub mod screen_capture;
pub mod system_audio;
mod video;
pub mod video_encoder;
pub mod viewer;
pub mod viewer_audio;
mod voice;

pub use viewer_audio::{StreamAudioConfig, ViewerAudioMode};

use std::{
    collections::VecDeque,
    sync::{Arc, Condvar, Mutex},
    thread::{self, JoinHandle},
    time::Duration,
};

use tokio::sync::mpsc;
use video::VideoStore;
use voice::CaptureGate;

const COMMAND_CAPACITY: usize = 128;
const EVENT_CAPACITY: usize = 256;

#[derive(Clone, Debug)]
pub struct IceServer {
    pub urls: Vec<String>,

    pub username: String,

    pub credential: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    pub candidate: String,

    pub sdp_mid: Option<String>,

    pub sdp_mline_index: Option<u16>,

    pub username_fragment: Option<String>,
}

#[derive(Clone, Debug)]
pub struct Controls {
    pub muted: bool,
    pub deafened: bool,
    pub input: Option<String>,
    pub output: Option<String>,
    pub bitrate_kbps: Option<u32>,
    /// Wire enum `noise_mode`: `auto` (APM NS only) or `threshold` (APM NS
    /// off, software gate on). The engine parses unknown values as `auto`.
    pub noise_mode: dsp::NoiseMode,
    /// Bottom bar of the threshold gate, 0..=100 %. Zero bypasses the gate.
    pub noise_gate_percent: u8,
    /// Microphone gain, 0..=2 (0..200 %). Applied after the gate and clamped.
    pub input_gain: f32,
    /// Output gain in 0..=2; `None` is unity.
    pub output_gain: Option<f64>,
    /// Echo cancellation is only claimed when a render reference exists. The
    /// pinned engine exposes none, so the capture path reports `false`.
    pub echo_cancellation: bool,
    /// WebRTC APM automatic gain control in the software capture path.
    pub auto_gain_control: bool,
    /// Per-user output overrides, keyed by the stable user id (0–200 %). The
    /// engine resolves each entry to the participant's current
    /// `connection_id`; an entry never transfers to another participant.
    pub user_volumes: std::collections::BTreeMap<i64, i64>,
}

impl Default for Controls {
    fn default() -> Self {
        Self {
            muted: false,
            deafened: false,
            input: None,
            output: None,
            bitrate_kbps: None,
            noise_mode: dsp::NoiseMode::Auto,
            noise_gate_percent: 15,
            input_gain: 1.0,
            output_gain: None,
            echo_cancellation: true,
            auto_gain_control: true,
            user_volumes: std::collections::BTreeMap::new(),
        }
    }
}

impl Controls {
    /// The DSP snapshot shared with the capture thread. Defaults describe the
    /// web client: automatic noise suppression, a 15 % bar and unity gain.
    pub fn audio_params(&self) -> dsp::AudioParams {
        dsp::AudioParams {
            mode: self.noise_mode,
            gate_percent: self.noise_gate_percent,
            input_gain: self.input_gain,
            echo_cancellation: self.echo_cancellation,
            auto_gain_control: self.auto_gain_control,
            muted: self.muted || self.deafened,
        }
        .clamped()
    }
}

#[derive(Clone, Debug)]

pub enum Command {
    Start {
        ice_servers: Vec<IceServer>,

        ice_transport_policy: String,

        controls: Controls,
    },
    ViewStart {
        ice_servers: Vec<IceServer>,

        ice_transport_policy: String,
        output: Option<String>,
    },
    ViewAudio {
        muted: bool,
    },
    /// Switch the playout device of an already running stream player.
    ViewOutput {
        output: Option<String>,
    },
    Offer {
        sdp: String,
    },
    Ice(Candidate),
    State(Controls),
    /// Explicit input selection. Kept outside `State` so a later PTT or DSP
    /// update cannot displace it. `generation` is echoed in `InputApplied`.
    SelectInput {
        input: Option<String>,
        generation: u64,
    },
    /// Explicit output selection from settings.
    SelectOutput {
        output: Option<String>,
    },
    Volume {
        track_id: String,
        /// Participant percentage in 0..=2, or the deafen/local-mute result
        /// when the software mixer is not available.
        gain: f64,
        /// Local mute / deafen as a separate flag. The numeric gain is kept so
        /// unmuting restores the stored percentage.
        muted: bool,
    },
    /// Reopen the room playout after a system resume or a lost sink.
    Resume,
    /// Release the playout device while the system is suspended.
    Suspend,
    Stop,
}

#[derive(Clone, Debug)]

pub enum Event {
    Answer {
        sdp: String,
    },
    Ice(Candidate),
    State {
        state: &'static str,
    },
    Track {
        track_id: String,
        stream_id: Option<String>,
        mid: Option<String>,
    },
    Level {
        track_id: Option<String>,
        level: f64,
    },
    /// Pre-gate software-capture meter. `dropped` counts whole 10 ms blocks
    /// discarded by the bounded jitter queue, an epoch/mute flush, or a
    /// `NativeAudioSource` send that failed or unexpectedly stayed pending.
    /// The other fields are the aggregate capture counters reported with the
    /// meter so a periodic click (missed slots) or a driver problem is
    /// observable outside `MicCapture::stats()`: underruns, whole blocks lost
    /// to the ceiling, skipped and short-late ticks, and source send errors.
    /// Counters only; no PCM or personal content.
    InputLevel {
        level: f64,
        muted: bool,
        dropped: u64,
        underruns: u64,
        overflow_blocks: u64,
        late_ticks: u64,
        late_sends: u64,
        source_errors: u64,
    },
    /// The applied capture path, reported once per session. `capture` is
    /// `software` for the WinMM 48 kHz path or `platform` for the ADM fallback;
    /// the latter forces NS/AGC and cannot honour the software toggles.
    Audio {
        capture: &'static str,
        noise_mode: &'static str,
        echo_cancellation: bool,
        auto_gain_control: bool,
        /// The room is played by the software mixer, so the numeric participant
        /// gain, the limiter and the post-mix meter are real. `false` means the
        /// ADM plays the room and only mute is applied.
        software_mixer: bool,
    },
    /// Post-mix meter and playout counters from the software mixer.
    Playout(crate::mixer::PlayoutStats),
    Frame,
    /// Cumulative inbound RTP counters of the viewer's video track. A missing
    /// report is not sent at all, which is distinct from repeating the same
    /// values. No pixels, codecs or track ids are included.
    VideoStats {
        bytes_received: u64,
        frames_decoded: u32,
    },
    Error {
        message: &'static str,
    },
    /// A device switch failed but the previous, working path is still live.
    DeviceError {
        message: &'static str,
    },
    /// The input device actually open after an explicit selection, a fallback
    /// or a recovery. `generation` is the explicit request id, or zero for an
    /// engine-initiated change. A late result for an older generation must not
    /// overwrite a newer selection in the UI.
    InputApplied {
        generation: u64,
        input: Option<String>,
        error: Option<&'static str>,
    },
    /// Result of a stream-player output switch. `applied` is the device that is
    /// actually open after the attempt, which may be the previous one after a
    /// successful rollback. This is not a stream failure and must not close the
    /// peer or drop the video.
    Output {
        applied: Option<String>,
        audible: bool,
        /// The applied endpoint is selected and the playout path was started or
        /// restored. The player only skips a repeat when this is true.
        working: bool,
        error: Option<&'static str>,
    },
    /// Active audio mode reported by the stream viewer playout path.
    ViewerAudioMode {
        revision: u64,
        mode: ViewerAudioMode,
    },
}

#[derive(Default)]
struct Events {
    queue: Mutex<EventQueue>,
    ready: Condvar,
    async_wake: Arc<tokio::sync::Notify>,
}

#[derive(Default)]
struct EventQueue {
    items: VecDeque<Event>,
    overflow: bool,
    frame_pending: bool,
}

impl Events {
    fn notify(&self) -> Arc<tokio::sync::Notify> {
        self.async_wake.clone()
    }

    fn push(&self, event: Event) {
        let mut queue = self.queue.lock().unwrap();
        if queue.overflow {
            return;
        }
        if matches!(event, Event::Frame) {
            if queue.frame_pending || queue.items.len() >= EVENT_CAPACITY {
                return;
            }
            queue.frame_pending = true;
        }
        if queue.items.len() == EVENT_CAPACITY {
            if matches!(
                event,
                Event::Level { .. } | Event::InputLevel { .. } | Event::Playout(_)
            ) {
                return;
            }
            queue.items.clear();
            queue.overflow = true;
            queue.items.push_back(Event::Error {
                message: "Медиадвижок не успевает обработать события WebRTC.",
            });
        } else {
            queue.items.push_back(event);
        }
        self.ready.notify_one();
        self.async_wake.notify_one();
    }

    fn poll(&self, wait: Duration) -> Option<Event> {
        let queue = self.queue.lock().unwrap();
        let (mut queue, _) = self
            .ready
            .wait_timeout_while(queue, wait, |q| q.items.is_empty())
            .unwrap();
        let event = queue.items.pop_front()?;
        if matches!(event, Event::Frame) {
            queue.frame_pending = false;
        }
        Some(event)
    }
}

pub struct Media {
    commands: mpsc::Sender<Command>,
    events: Arc<Events>,
    capture: Arc<CaptureGate>,
    video: Arc<VideoStore>,
    viewer_audio: viewer_audio::ViewerAudioSlot,
    /// Separate from the command queue: closing the player must not wait behind
    /// offers or ICE candidates that were already accepted.
    stop: Arc<tokio::sync::Notify>,
    worker: Option<JoinHandle<()>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaError {
    Runtime,
    Worker,
    CommandQueueFull,
    CommandQueueClosed,
}

impl Media {
    pub fn new() -> Result<Self, MediaError> {
        Self::new_with_capture(Arc::new(CaptureGate::default()))
    }

    /// The voice session shares its capture gate with `VoiceHandle`, so leave
    /// and push-to-talk release can silence the track without the worker.
    pub fn new_with_capture(capture: Arc<CaptureGate>) -> Result<Self, MediaError> {
        Self::new_with_capture_and_audio(capture, viewer_audio::ViewerAudioSlot::default())
    }

    /// Create a media worker sharing a coalesced viewer audio slot.
    pub fn new_with_viewer_audio(
        viewer_audio: viewer_audio::ViewerAudioSlot,
    ) -> Result<Self, MediaError> {
        let video_pause = VIEWER_MEDIA_HOOK
            .with(|cell| cell.borrow().as_ref().map(|hook| hook.video_pause.clone()));
        let media = Self::new_with_capture_and_audio_and_pause(
            Arc::new(CaptureGate::default()),
            viewer_audio,
            video_pause.unwrap_or_default(),
        )?;
        VIEWER_MEDIA_HOOK.with(|cell| {
            if let Some(hook) = cell.borrow_mut().as_mut() {
                hook.commands = Some(media.commands.clone());
            }
        });
        Ok(media)
    }

    fn new_with_capture_and_audio(
        capture: Arc<CaptureGate>,
        viewer_audio: viewer_audio::ViewerAudioSlot,
    ) -> Result<Self, MediaError> {
        Self::new_with_capture_and_audio_and_pause(
            capture,
            viewer_audio,
            Arc::new(video::VideoPauseSignal::default()),
        )
    }

    fn new_with_capture_and_audio_and_pause(
        capture: Arc<CaptureGate>,
        viewer_audio: viewer_audio::ViewerAudioSlot,
        video_pause: Arc<video::VideoPauseSignal>,
    ) -> Result<Self, MediaError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .map_err(|_| MediaError::Runtime)?;
        let (commands, rx) = mpsc::channel(COMMAND_CAPACITY);
        let events = Arc::new(Events::default());
        let video = Arc::new(VideoStore::with_pause(video_pause));
        let stop = Arc::new(tokio::sync::Notify::new());
        let (worker_events, worker_capture, worker_video) =
            (events.clone(), capture.clone(), video.clone());
        let worker_audio = viewer_audio.clone();
        let worker_stop = stop.clone();
        let worker = thread::Builder::new()
            .name("voxhold-media".into())
            .spawn(move || {
                runtime.block_on(voice::run(
                    rx,
                    worker_events,
                    worker_capture,
                    worker_video,
                    worker_audio,
                    worker_stop,
                ))
            })
            .map_err(|_| MediaError::Worker)?;
        Ok(Self {
            commands,
            events,
            capture,
            video,
            viewer_audio,
            stop,
            worker: Some(worker),
        })
    }

    /// Shared coalesced viewer audio configuration slot.
    pub fn viewer_audio(&self) -> &viewer_audio::ViewerAudioSlot {
        &self.viewer_audio
    }
    pub fn command(&self, command: Command) -> Result<(), MediaError> {
        // The microphone starts closed and only a confirmed media state opens
        // it. `Start` alone must never open the device: the join may still be
        // refused, and push-to-talk may hold the key. A reconnect resets only
        // the transport flags; the leave latch and the local PTT decision stay
        // with `VoiceHandle`.
        match &command {
            Command::Start { .. } | Command::ViewStart { .. } => self.capture.reset_transport(),
            Command::Stop => self.capture.latch(),
            // `State` carries device and codec parameters. Local permission is
            // owned by `VoiceHandle::controls` only, so an older queued State
            // can never reopen a capture that PTT already released.
            Command::State(_) => {}
            _ => {}
        }
        self.commands.try_send(command).map_err(|err| match err {
            mpsc::error::TrySendError::Full(_) => MediaError::CommandQueueFull,
            mpsc::error::TrySendError::Closed(_) => MediaError::CommandQueueClosed,
        })
    }
    /// Confirmed join. Separate from `State` so a late local control command
    /// cannot open the microphone on its own.
    pub fn set_joined(&self, joined: bool) {
        self.capture.set_joined(joined);
    }

    /// Server mute/deafen folded into the media permission.
    pub fn set_server_allowed(&self, allowed: bool) {
        self.capture.set_server_allowed(allowed);
    }

    /// Stop the media worker ahead of the command queue. The worker drops the
    /// peer connection and its video store; the caller still joins it away from
    /// the UI/signaling thread.
    pub fn stop(&self) {
        self.stop.notify_one();
    }

    pub fn poll(&self, wait: Duration) -> Option<Event> {
        self.events.poll(wait)
    }

    pub(crate) fn events_notify(&self) -> Arc<tokio::sync::Notify> {
        self.events.notify()
    }
    pub fn set_video_paused(&self, paused: bool) -> bool {
        self.video.set_paused(paused)
    }

    pub fn read_video(&self, frame: &mut VideoFrame, width: u32, height: u32) -> bool {
        frame.request.viewport_width = width;
        frame.request.viewport_height = height;
        self.video
            .read_into_vec(&mut frame.request, &mut frame.bgra)
    }
}

impl Drop for Media {
    fn drop(&mut self) {
        // This is one transport ending, not a user leave. Keep the shared gate
        // reusable for the next media session on reconnect; only
        // `VoiceHandle::leave`/`Drop` sets the irreversible latch.
        self.capture.end_transport();
        // The stop signal is ready before a queued offer/ICE burst can be
        // drained; the worker then closes the peer and exits.
        self.stop();
        // Close the channel before joining the worker.
        let (replacement, _) = mpsc::channel(1);
        drop(std::mem::replace(&mut self.commands, replacement));
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

struct ViewerMediaHook {
    video_pause: Arc<video::VideoPauseSignal>,
    commands: Option<mpsc::Sender<Command>>,
}

thread_local! {
    static VIEWER_MEDIA_HOOK: std::cell::RefCell<Option<ViewerMediaHook>> =
        const { std::cell::RefCell::new(None) };
}

pub(crate) fn with_viewer_media_hook<R>(
    video_pause: Arc<video::VideoPauseSignal>,
    f: impl FnOnce() -> R,
) -> (R, Option<mpsc::Sender<Command>>) {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            VIEWER_MEDIA_HOOK.with(|cell| {
                *cell.borrow_mut() = None;
            });
        }
    }
    VIEWER_MEDIA_HOOK.with(|cell| {
        *cell.borrow_mut() = Some(ViewerMediaHook {
            video_pause,
            commands: None,
        });
    });
    let _reset = Reset;
    let result = f();
    let commands = VIEWER_MEDIA_HOOK.with(|cell| cell.borrow_mut().take().and_then(|h| h.commands));
    (result, commands)
}

#[derive(Default)]
pub struct VideoFrame {
    request: video::VideoRead,
    /// BGRA bytes in the layout GPUI uploads without a per-pixel swap.
    pub bgra: Vec<u8>,
}
impl VideoFrame {
    pub fn width(&self) -> u32 {
        self.request.width
    }
    pub fn height(&self) -> u32 {
        self.request.height
    }
    /// A replacement engine has its own frame sequence and dimensions. Keep the
    /// BGRA allocation, but forget the previous engine's frame identity so its
    /// first frame is read even when both stores start at sequence 1 and the
    /// same fitted size.
    pub(crate) fn reset_for_new_engine(&mut self) {
        self.request.forget_frame();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn events_are_typed_and_frame_notifications_coalesce() {
        let events = Events::default();
        events.push(Event::Frame);
        events.push(Event::Frame);
        assert!(matches!(events.poll(Duration::ZERO), Some(Event::Frame)));
        assert!(events.poll(Duration::ZERO).is_none());
    }

    fn headless_media() -> (Media, Arc<CaptureGate>, mpsc::Receiver<Command>) {
        let (commands, receiver) = mpsc::channel(8);
        let capture = Arc::new(CaptureGate::default());
        (
            Media {
                commands,
                events: Arc::new(Events::default()),
                capture: capture.clone(),
                video: Arc::new(VideoStore::default()),
                viewer_audio: viewer_audio::ViewerAudioSlot::default(),
                stop: Arc::new(tokio::sync::Notify::new()),
                worker: None,
            },
            capture,
            receiver,
        )
    }

    #[test]
    fn the_microphone_starts_closed_and_opens_only_on_a_confirmed_state() {
        let (media, capture, _commands) = headless_media();
        media
            .command(Command::Start {
                ice_servers: Vec::new(),
                ice_transport_policy: "all".into(),
                controls: Controls {
                    muted: false,
                    ..Controls::default()
                },
            })
            .unwrap();
        assert!(
            !capture.enabled(),
            "joining must not open the microphone before voice.joined"
        );
        media.set_joined(true);
        media.set_server_allowed(true);
        capture.set_local(true);
        media
            .command(Command::State(Controls {
                muted: false,
                ..Controls::default()
            }))
            .unwrap();
        assert!(capture.enabled());
        capture.set_local(false);
        media
            .command(Command::State(Controls {
                muted: false,
                ..Controls::default()
            }))
            .unwrap();
        assert!(
            !capture.enabled(),
            "a queued State must not override the local PTT decision"
        );
        // A late unmute after Stop must not reopen the attempt.
        media.command(Command::Stop).unwrap();
        capture.set_local(true);
        media
            .command(Command::State(Controls {
                muted: false,
                ..Controls::default()
            }))
            .unwrap();
        assert!(!capture.enabled());
    }

    #[test]
    fn a_late_state_after_push_to_talk_release_keeps_the_capture_closed() {
        let (media, capture, _commands) = headless_media();
        media
            .command(Command::Start {
                ice_servers: Vec::new(),
                ice_transport_policy: "all".into(),
                controls: Controls::default(),
            })
            .unwrap();
        media.set_joined(true);
        media.set_server_allowed(true);
        // The worker has already read the State from the PTT key-down but has
        // not applied it yet. The handle then releases the key.
        capture.set_local(false);
        media
            .command(Command::State(Controls {
                muted: false,
                ..Controls::default()
            }))
            .unwrap();
        assert!(
            !capture.enabled(),
            "the stale State must not reopen a released PTT hold"
        );
    }

    #[test]
    fn only_a_permission_change_advances_the_capture_epoch() {
        let gate = CaptureGate::default();
        let epoch = gate.permission_epoch();
        gate.set_joined(true);
        gate.set_server_allowed(true);
        let before = epoch.load(std::sync::atomic::Ordering::SeqCst);
        gate.set_local(true);
        gate.set_local(false);
        assert!(
            epoch.load(std::sync::atomic::Ordering::SeqCst) >= before + 2,
            "fast PTT press/release must advance the epoch even when muted returns true"
        );
        let after_toggle = epoch.load(std::sync::atomic::Ordering::SeqCst);
        gate.set_local(false);
        gate.set_joined(true);
        gate.set_server_allowed(true);
        assert_eq!(
            epoch.load(std::sync::atomic::Ordering::SeqCst),
            after_toggle,
            "an unchanged permission must not restart WinMM"
        );
        gate.set_local(true);
        gate.latch();
        assert!(
            epoch.load(std::sync::atomic::Ordering::SeqCst) >= after_toggle + 2,
            "opening and latching the capture must advance the epoch"
        );
        let after_latch = epoch.load(std::sync::atomic::Ordering::SeqCst);
        gate.set_params(crate::dsp::AudioParams {
            gate_percent: 42,
            ..crate::dsp::AudioParams::default()
        });
        assert_eq!(
            epoch.load(std::sync::atomic::Ordering::SeqCst),
            after_latch,
            "moving DSP sliders must not restart WinMM"
        );
    }

    #[test]
    fn the_dsp_mute_bit_follows_the_permission_flags_not_a_stale_state() {
        let gate = CaptureGate::default();
        gate.set_params(crate::dsp::AudioParams::default());
        assert!(
            gate.params().lock().unwrap().muted,
            "an unconfirmed join is silent"
        );
        gate.set_joined(true);
        gate.set_server_allowed(true);
        gate.set_local(true);
        gate.set_params(crate::dsp::AudioParams::default());
        assert!(!gate.params().lock().unwrap().muted);
        gate.set_params(crate::dsp::AudioParams {
            muted: true,
            ..crate::dsp::AudioParams::default()
        });
        assert!(
            !gate.params().lock().unwrap().muted,
            "a queued State cannot override the live local decision"
        );
        gate.set_local(false);
        assert!(
            gate.params().lock().unwrap().muted,
            "PTT release/deafen silences the PCM path immediately"
        );
    }

    #[test]
    fn leave_start_and_a_late_join_stay_latched_until_the_handle_dies() {
        let (media, capture, _commands) = headless_media();
        media.command(Command::Stop).unwrap();
        assert!(!capture.enabled());
        // A reconnect starts a fresh transport session on the same handle.
        media
            .command(Command::Start {
                ice_servers: Vec::new(),
                ice_transport_policy: "all".into(),
                controls: Controls::default(),
            })
            .unwrap();
        media.set_joined(true);
        media.set_server_allowed(true);
        capture.set_local(true);
        assert!(
            !capture.enabled(),
            "reset_transport must preserve the leave latch"
        );
        // A completely new call gets a new gate and starts closed until its
        // own join and local decision.
        let fresh = CaptureGate::default();
        fresh.set_joined(true);
        fresh.set_server_allowed(true);
        fresh.set_local(true);
        assert!(fresh.enabled());
    }

    #[test]
    fn dropping_one_media_transport_allows_the_next_join_but_a_leave_latches_it() {
        let capture = Arc::new(CaptureGate::default());
        let first = Media::new_with_capture(capture.clone()).unwrap();
        first.set_joined(true);
        first.set_server_allowed(true);
        capture.set_local(true);
        assert!(capture.enabled());
        // A real Media drop must detach the transport, not latch the handle.
        drop(first);
        assert!(
            !capture.enabled(),
            "the old transport is closed after its media worker dies"
        );

        let second = Media::new_with_capture(capture.clone()).unwrap();
        capture.set_local(true);
        assert!(
            !capture.enabled(),
            "the next transport starts closed before its own voice.joined"
        );
        second.set_joined(true);
        second.set_server_allowed(true);
        assert!(
            capture.enabled(),
            "a reconnect must be able to open the microphone again"
        );

        // An explicit leave is irreversible for the whole handle.
        second.command(Command::Stop).unwrap();
        assert!(!capture.enabled());
        drop(second);
        let after_leave = Media::new_with_capture(capture.clone()).unwrap();
        after_leave.set_joined(true);
        after_leave.set_server_allowed(true);
        capture.set_local(true);
        assert!(
            !capture.enabled(),
            "the next transport must not clear an explicit leave latch"
        );
    }

    #[test]
    fn viewer_media_hook_shares_pause_signal_and_captures_command_channel() {
        let pause = Arc::new(video::VideoPauseSignal::default());
        let (media_res, cmds) = with_viewer_media_hook(pause.clone(), || {
            Media::new_with_viewer_audio(viewer_audio::ViewerAudioSlot::default())
        });
        let media = media_res.unwrap();
        let cmds = cmds.expect("viewer media hook must capture commands sender");
        assert!(!media.video.is_paused());
        pause.set_paused(true);
        assert!(media.video.is_paused());
        assert!(cmds.try_send(Command::Suspend).is_ok());
        assert!(cmds.try_send(Command::Resume).is_ok());
    }
}
pub mod devices;
pub mod runtime;
pub mod stream;

#[cfg(test)]
mod live_probe;
#[cfg(test)]
mod live_tests;
