//! Bounded in-place signaling socket reconnect and ICE timeout classification.
//!
//! When a healthy WebRTC voice/stream session loses only its signaling
//! WebSocket (TCP reset, Wi-Fi blip), this module attempts a bounded (~11 s)
//! in-place reconnect with `resume_connection_id` while keeping `live.media`,
//! `live.screen`, and `live.stream` alive. If `voice.joined` confirms the same
//! `connection_id`, the session resumes with zero audio/video interruption;
//! otherwise it falls back cleanly to the full `SessionEnd::Recover` teardown.

use std::time::{Duration, Instant};

use serde_json::{Value, json};
use voxhold_api::{Error as ApiError, RealtimeEvent, WS_READY_TIMEOUT};

use super::{
    ICE_FAILED_TIMEOUT, ICE_RECOVERY_TIMEOUT, INPLACE_RECONNECT_GRACE, Live, Pending, Requests,
    SessionEnd, VoiceController, VoiceUpdate, requests::ScreenCommand,
};
use crate::{Command, controller::Signal, stream::StreamViewer, viewer::Viewer};

const BACKOFF_MS: [u64; 5] = [200, 500, 1000, 1500, 2000];

/// Distinguish fast recovery for `PeerConnectionState::Failed` (~2.5 s) from
/// transient `PeerConnectionState::Disconnected` (12 s `ICE_RECOVERY_TIMEOUT`).
pub(super) fn ice_timed_out(
    disconnected_since: Option<Instant>,
    failed_since: Option<Instant>,
    now: Instant,
) -> bool {
    failed_since.is_some_and(|since| now.saturating_duration_since(since) >= ICE_FAILED_TIMEOUT)
        || disconnected_since
            .is_some_and(|since| now.saturating_duration_since(since) >= ICE_RECOVERY_TIMEOUT)
}

/// Only attempt an in-place signaling reconnect when the call is joined with a
/// known `connection_id`, WebRTC ICE is healthy, no leave is requested, and no
/// token rotation owns the next socket authorization.
#[allow(clippy::too_many_arguments)]
pub(super) fn can_attempt_inplace_reconnect(
    joined: bool,
    resume_connection_id: Option<&str>,
    connected_since: Option<Instant>,
    ice_disconnected_since: Option<Instant>,
    ice_failed_since: Option<Instant>,
    leave_requested: bool,
    refresh_in_flight: bool,
    rotation_active: bool,
) -> bool {
    joined
        && resume_connection_id.is_some_and(|id| !id.is_empty())
        && connected_since.is_some()
        && ice_disconnected_since.is_none()
        && ice_failed_since.is_none()
        && !leave_requested
        && !refresh_in_flight
        && !rotation_active
}

pub(super) trait ResumeSocket: Send {
    fn wait_ready_within(
        &mut self,
        timeout: Duration,
    ) -> impl std::future::Future<Output = Result<RealtimeEvent, ApiError>> + Send;

    fn send_join(
        &mut self,
        data: Value,
        request_id: Option<&str>,
    ) -> impl std::future::Future<Output = Result<(), ApiError>> + Send;

    fn read_event(
        &mut self,
    ) -> impl std::future::Future<Output = Result<RealtimeEvent, ApiError>> + Send;
}

impl ResumeSocket for voxhold_api::VoiceSocket {
    fn wait_ready_within(
        &mut self,
        timeout: Duration,
    ) -> impl std::future::Future<Output = Result<RealtimeEvent, ApiError>> + Send {
        voxhold_api::VoiceSocket::wait_ready_within(self, timeout)
    }

    fn send_join(
        &mut self,
        data: Value,
        request_id: Option<&str>,
    ) -> impl std::future::Future<Output = Result<(), ApiError>> + Send {
        voxhold_api::VoiceSocket::send(self, "voice.join", data, request_id)
    }

    fn read_event(
        &mut self,
    ) -> impl std::future::Future<Output = Result<RealtimeEvent, ApiError>> + Send {
        voxhold_api::VoiceSocket::read(self)
    }
}

#[derive(Debug)]
pub(super) enum ResumeOutcome<S> {
    Resumed {
        socket: S,
        token: String,
        joined: RealtimeEvent,
        buffered: Vec<RealtimeEvent>,
    },
    Recover,
    Terminal(String),
}

fn retryable_ws_error(error: &ApiError) -> bool {
    matches!(
        error,
        ApiError::Network | ApiError::WebSocket(_) | ApiError::Http(429 | 500..=599)
    )
}

#[allow(clippy::too_many_arguments)]
pub(super) async fn attempt_socket_resume_with_payload<S, F, Fut, T>(
    expected_channel_id: i64,
    expected_connection_id: &str,
    join_payload: Value,
    join_req_id: &str,
    deadline: tokio::time::Instant,
    mut open_socket: F,
    current_token: T,
) -> ResumeOutcome<S>
where
    S: ResumeSocket,
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<(S, String), ApiError>>,
    T: Fn() -> (String, bool),
{
    let mut attempt = 0usize;
    loop {
        let now = tokio::time::Instant::now();
        if now >= deadline {
            return ResumeOutcome::Recover;
        }
        let remaining = deadline.saturating_duration_since(now);
        let (mut socket, session_token) = match tokio::time::timeout(remaining, open_socket()).await
        {
            Ok(Ok(pair)) => pair,
            Ok(Err(ApiError::WebSocketTerminal {
                reason: _,
                user_message,
            })) => {
                let (_, refresh_in_flight) = current_token();
                return if refresh_in_flight {
                    ResumeOutcome::Recover
                } else {
                    ResumeOutcome::Terminal(user_message.into())
                };
            }
            Ok(Err(err)) if retryable_ws_error(&err) => {
                let delay = Duration::from_millis(BACKOFF_MS[attempt.min(BACKOFF_MS.len() - 1)]);
                attempt += 1;
                let sleep_for =
                    delay.min(deadline.saturating_duration_since(tokio::time::Instant::now()));
                if sleep_for.is_zero() {
                    return ResumeOutcome::Recover;
                }
                tokio::time::sleep(sleep_for).await;
                continue;
            }
            Ok(Err(_)) | Err(_) => return ResumeOutcome::Recover,
        };

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return ResumeOutcome::Recover;
        }
        match socket
            .wait_ready_within(remaining.min(WS_READY_TIMEOUT))
            .await
        {
            Ok(_) => {}
            Err(ApiError::WebSocketTerminal {
                reason,
                user_message,
            }) => {
                let revoked = matches!(reason.trim(), "account banned" | "account deleted");
                let (token, refresh_in_flight) = current_token();
                let stale = refresh_in_flight || (!revoked && token != session_token);
                return if stale {
                    ResumeOutcome::Recover
                } else {
                    ResumeOutcome::Terminal(user_message.into())
                };
            }
            Err(err) if retryable_ws_error(&err) => {
                let delay = Duration::from_millis(BACKOFF_MS[attempt.min(BACKOFF_MS.len() - 1)]);
                attempt += 1;
                let sleep_for =
                    delay.min(deadline.saturating_duration_since(tokio::time::Instant::now()));
                if sleep_for.is_zero() {
                    return ResumeOutcome::Recover;
                }
                tokio::time::sleep(sleep_for).await;
                continue;
            }
            Err(_) => return ResumeOutcome::Recover,
        }

        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return ResumeOutcome::Recover;
        }
        if tokio::time::timeout(
            remaining.min(Duration::from_secs(2)),
            socket.send_join(join_payload.clone(), Some(join_req_id)),
        )
        .await
        .is_err()
        {
            return ResumeOutcome::Recover;
        }

        let mut buffered = Vec::new();
        loop {
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return ResumeOutcome::Recover;
            }
            let event = match tokio::time::timeout(remaining, socket.read_event()).await {
                Ok(Ok(ev)) => ev,
                Ok(Err(ApiError::WebSocketTerminal {
                    reason,
                    user_message,
                })) => {
                    let revoked = matches!(reason.trim(), "account banned" | "account deleted");
                    let (token, refresh_in_flight) = current_token();
                    let stale = refresh_in_flight || (!revoked && token != session_token);
                    return if stale {
                        ResumeOutcome::Recover
                    } else {
                        ResumeOutcome::Terminal(user_message.into())
                    };
                }
                Ok(Err(err)) if retryable_ws_error(&err) => {
                    let delay =
                        Duration::from_millis(BACKOFF_MS[attempt.min(BACKOFF_MS.len() - 1)]);
                    attempt += 1;
                    let sleep_for =
                        delay.min(deadline.saturating_duration_since(tokio::time::Instant::now()));
                    if sleep_for.is_zero() {
                        return ResumeOutcome::Recover;
                    }
                    tokio::time::sleep(sleep_for).await;
                    break;
                }
                Ok(Err(_)) | Err(_) => return ResumeOutcome::Recover,
            };

            if event.kind == "voice.joined" {
                let conn_id = event.data["participant"]["connection_id"]
                    .as_str()
                    .unwrap_or_default();
                let chan_id = event.data["participant"]["channel_id"]
                    .as_i64()
                    .unwrap_or(0);
                if chan_id == expected_channel_id && conn_id == expected_connection_id {
                    return ResumeOutcome::Resumed {
                        socket,
                        token: session_token,
                        joined: event,
                        buffered,
                    };
                }
                return ResumeOutcome::Recover;
            }
            if matches!(event.kind.as_str(), "voice.left" | "voice.webrtc_closed") {
                return ResumeOutcome::Recover;
            }
            if event.kind == "error"
                && (event.request_id == join_req_id
                    || matches!(
                        event.data["code"].as_str(),
                        Some("unauthorized" | "forbidden")
                    ))
            {
                return ResumeOutcome::Recover;
            }
            if buffered.len() < 32 {
                buffered.push(event);
            }
        }
    }
}

impl Live {
    pub(super) fn can_inplace_reconnect(
        &self,
        client: &voxhold_api::Client,
        requests: &Requests,
        controller: &VoiceController,
    ) -> bool {
        let rotation_active = self.rotation.lock().map(|r| r.active()).unwrap_or(true);
        can_attempt_inplace_reconnect(
            controller.joined,
            controller.resume_connection_id.as_deref(),
            self.connected_since,
            self.ice_disconnected_since,
            self.ice_failed_since,
            requests.leave_requested(),
            client.is_refresh_in_flight(),
            rotation_active,
        )
    }

    /// Reconnect only the signaling `VoiceSocket` in-place while keeping healthy
    /// WebRTC voice (`live.media`), screen share (`live.screen`), and viewer
    /// (`live.stream`) running seamlessly. Returns `Ok(buffered)` when the
    /// server confirms the same `connection_id`.
    pub(super) async fn try_inplace_reconnect(
        &mut self,
        client: &voxhold_api::Client,
        requests: &Requests,
        controller: &mut VoiceController,
        viewer: &mut Viewer,
        ping_seq: &mut u64,
    ) -> Result<Vec<RealtimeEvent>, SessionEnd> {
        let Some(expected_connection_id) = controller.resume_connection_id.clone() else {
            return Err(SessionEnd::Recover);
        };
        let seq = *ping_seq;
        *ping_seq = ping_seq.wrapping_add(1);
        let join_req_id = format!("native-voice-resume-{seq}");
        let join_payload = json!({
            "server_id": controller.server_id,
            "channel_id": controller.channel_id,
            "self_mute": controller.self_muted,
            "self_deaf": controller.controls.deafened,
            "resume_connection_id": expected_connection_id,
        });
        let deadline = tokio::time::Instant::now() + INPLACE_RECONNECT_GRACE;
        let resume_fut = attempt_socket_resume_with_payload(
            controller.channel_id,
            &expected_connection_id,
            join_payload,
            &join_req_id,
            deadline,
            || client.open_voice_socket_with_token(),
            || (client.token(), client.is_refresh_in_flight()),
        );
        tokio::pin!(resume_fut);

        let mut queued_sends: Vec<Signal> = Vec::new();
        let mut tick = tokio::time::interval(Duration::from_millis(25));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        let (socket, token, joined, buffered) = loop {
            let rotation_active = self.rotation.lock().map(|r| r.active()).unwrap_or(true);
            if rotation_active || client.is_refresh_in_flight() {
                if requests.leave_requested() {
                    let _ = self.media.command(Command::Stop);
                    self.abandon_screen_offline(viewer).await;
                    let _ = viewer.leave(Instant::now());
                    self.close_stream();
                    return Err(SessionEnd::Leave);
                }
                return Err(SessionEnd::Recover);
            }
            while let Some(pending) = requests.take() {
                match pending {
                    Pending::Leave => {
                        let _ = self.media.command(Command::Stop);
                        self.abandon_screen_offline(viewer).await;
                        let _ = viewer.leave(Instant::now());
                        self.close_stream();
                        return Err(SessionEnd::Leave);
                    }
                    Pending::Output(output) => {
                        self.output = output.clone();
                        let _ = self.media.command(Command::SelectOutput {
                            output: output.clone(),
                        });
                        if let Some(stream) = &mut self.stream
                            && let Err(message) = stream.select_output(output)
                        {
                            self.updates.push(VoiceUpdate::StreamStatus {
                                selection: self.stream_selection.unwrap_or_default(),
                                status: message,
                            });
                        }
                    }
                    Pending::Input(request) => {
                        let previous = controller.controls.input.clone();
                        let generation = request.generation;
                        if let Err(error) = self.media.command(Command::SelectInput {
                            input: request.input.clone(),
                            generation,
                        }) {
                            self.updates.push(VoiceUpdate::InputApplied {
                                generation,
                                input: previous,
                                error: Some(format!(
                                    "Не удалось передать выбор микрофона медиадвижку: {error:?}"
                                )),
                            });
                        } else {
                            controller.controls.input = request.input;
                        }
                    }
                    Pending::Controls(controls, self_muted) => {
                        let output = controls.output.clone();
                        let actions = controller.update_controls(controls, self_muted);
                        if output != self.output || !self.output_working {
                            self.output.clone_from(&output);
                            if let Some(stream) = &mut self.stream
                                && let Err(message) = stream.set_output(output.clone())
                            {
                                self.updates.push(VoiceUpdate::StreamStatus {
                                    selection: self.stream_selection.unwrap_or_default(),
                                    status: message,
                                });
                            }
                        }
                        if !self.execute_offline(actions, &mut queued_sends)? {
                            return Err(SessionEnd::Recover);
                        }
                    }
                    Pending::LocalMute(connection, muted) => {
                        let actions = controller.set_local_mute(&connection, muted);
                        if !self.execute_offline(actions, &mut queued_sends)? {
                            return Err(SessionEnd::Recover);
                        }
                        self.updates
                            .push(VoiceUpdate::Tracks(controller.connections_with_audio()));
                        self.updates
                            .push(VoiceUpdate::Speaking(controller.speaking.clone()));
                    }
                    Pending::Power(resumed) => {
                        let command = if resumed {
                            Command::Resume
                        } else {
                            Command::Suspend
                        };
                        if let Err(error) = self.media.command(command.clone()) {
                            self.updates.push(VoiceUpdate::DeviceError(format!(
                                "Не удалось передать состояние питания медиадвижку: {error:?}"
                            )));
                        }
                        if let Some(stream_commands) = &self.stream_commands {
                            let _ = stream_commands.try_send(command);
                        }
                    }
                    Pending::VideoPaused(paused) => {
                        let outcomes = viewer.set_video_paused(paused, Instant::now());
                        self.apply_offline(outcomes, viewer, &mut queued_sends)
                            .await?;
                    }
                    Pending::StreamMute(selection, muted) => {
                        let outcomes = viewer.set_muted(selection, muted);
                        for outcome in outcomes {
                            if let crate::viewer::Outcome::Mute { selection, muted } = outcome
                                && self.stream_selection == Some(selection)
                                && let Some(stream) = &mut self.stream
                            {
                                let _ = stream.set_muted(muted);
                            }
                        }
                    }
                    Pending::StreamAudio(selection, config) => {
                        let outcomes = viewer.set_audio(selection, config);
                        for outcome in outcomes {
                            if let crate::viewer::Outcome::Audio { selection, config } = outcome
                                && self.stream_selection == Some(selection)
                                && let Some(stream) = &mut self.stream
                            {
                                stream.set_audio(config);
                            }
                        }
                    }
                    Pending::ScreenSources(request) => self.list_screen_sources(request),
                    Pending::ScreenAccess(access) => {
                        self.note_access();
                        let outcomes = self.apply_screen_access(access);
                        self.apply_screen_offline(outcomes, viewer, &mut queued_sends)
                            .await?;
                    }
                    Pending::Stream(super::requests::StreamCommand::Close { selection }) => {
                        let outcomes = viewer.leave_selection(selection, Instant::now());
                        if self.stream_selection == Some(selection) {
                            self.close_stream();
                        }
                        self.apply_offline(outcomes, viewer, &mut queued_sends)
                            .await?;
                    }
                    Pending::Stream(super::requests::StreamCommand::Watch {
                        selection,
                        publication,
                    }) => {
                        let outcomes = viewer.select(&publication, selection, Instant::now());
                        self.apply_offline(outcomes, viewer, &mut queued_sends)
                            .await?;
                    }
                    Pending::Screen(command) => {
                        if matches!(command, ScreenCommand::Stop) {
                            requests.cancel_publish_recovery();
                        }
                        self.handle_screen_command_offline(
                            command,
                            controller,
                            viewer,
                            &mut queued_sends,
                        )
                        .await?;
                    }
                }
                self.updates
                    .push(VoiceUpdate::Participants(controller.participants.clone()));
            }

            let next_viewport = requests.viewport();
            if next_viewport != self.viewport
                || requests
                    .frame_request
                    .load(std::sync::atomic::Ordering::Relaxed)
            {
                self.viewport = next_viewport;
                if !self.drain_viewer_offline(viewer, &mut queued_sends).await? {
                    return Err(SessionEnd::Recover);
                }
            }

            let viewer_notify = self.stream.as_ref().map(StreamViewer::event_notify);
            let notified = requests.notify.notified();
            tokio::select! {
                outcome = &mut resume_fut => {
                    match outcome {
                        ResumeOutcome::Resumed { socket, token, joined, buffered } => {
                            break (socket, token, joined, buffered);
                        }
                        ResumeOutcome::Recover => return Err(SessionEnd::Recover),
                        ResumeOutcome::Terminal(message) => return Err(SessionEnd::Error(message)),
                    }
                }
                _ = notified => {}
                _ = async {
                    match &viewer_notify {
                        Some(notify) => notify.notified().await,
                        None => std::future::pending::<()>().await,
                    }
                } => {
                    self.viewport = requests.viewport();
                    if !self
                        .drain_viewer_offline(viewer, &mut queued_sends)
                        .await?
                    {
                        return Err(SessionEnd::Recover);
                    }
                }
                _ = tick.tick() => {
                    if !self.drain_voice_media_offline(controller, &mut queued_sends).await? {
                        return Err(SessionEnd::Recover);
                    }
                    if ice_timed_out(self.ice_disconnected_since, self.ice_failed_since, Instant::now()) {
                        return Err(SessionEnd::Recover);
                    }
                }
                _ = tokio::time::sleep_until(deadline) => {
                    return Err(SessionEnd::Recover);
                }
            }
        };

        self.socket = socket;
        self.session_token = token;
        let actions = controller.on_signal_with_id(&joined.kind, &joined.request_id, &joined.data);
        if !self.execute(actions).await? {
            return Err(SessionEnd::Recover);
        }
        self.media.set_joined(controller.joined);
        self.media
            .set_server_allowed(!controller.server_muted && !controller.controls.deafened);
        for signal in queued_sends {
            self.send_signal(signal).await?;
        }
        self.updates
            .push(VoiceUpdate::Participants(controller.participants.clone()));
        self.updates.push(VoiceUpdate::SelfConnection(
            controller.resume_connection_id.clone(),
        ));
        self.updates
            .push(VoiceUpdate::Speaking(controller.speaking.clone()));
        self.updates
            .push(VoiceUpdate::Tracks(controller.connections_with_audio()));
        Ok(buffered)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    #[derive(Debug)]
    struct MockSocket {
        ready: Result<RealtimeEvent, ApiError>,
        reads: VecDeque<Result<RealtimeEvent, ApiError>>,
        sent_joins: Arc<Mutex<Vec<(Value, Option<String>)>>>,
    }

    impl ResumeSocket for MockSocket {
        async fn wait_ready_within(
            &mut self,
            _timeout: Duration,
        ) -> Result<RealtimeEvent, ApiError> {
            match &self.ready {
                Ok(ev) => Ok(ev.clone()),
                Err(ApiError::Network) => Err(ApiError::Network),
                Err(_) => Err(ApiError::Network),
            }
        }

        async fn send_join(
            &mut self,
            data: Value,
            request_id: Option<&str>,
        ) -> Result<(), ApiError> {
            self.sent_joins
                .lock()
                .unwrap()
                .push((data, request_id.map(str::to_owned)));
            Ok(())
        }

        async fn read_event(&mut self) -> Result<RealtimeEvent, ApiError> {
            self.reads.pop_front().unwrap_or(Err(ApiError::Network))
        }
    }

    fn ev(kind: &str, data: Value) -> RealtimeEvent {
        RealtimeEvent {
            kind: kind.into(),
            request_id: String::new(),
            data,
        }
    }

    #[test]
    fn ice_failed_recovers_faster_than_transient_disconnected() {
        let t0 = Instant::now();
        // At 2.4s neither Failed nor Disconnected has timed out.
        assert!(!ice_timed_out(
            Some(t0),
            Some(t0),
            t0 + Duration::from_millis(2400)
        ));
        // At 2.5s Failed times out immediately, while Disconnected waits until 12s.
        assert!(ice_timed_out(
            None,
            Some(t0),
            t0 + Duration::from_millis(2500)
        ));
        assert!(!ice_timed_out(
            Some(t0),
            None,
            t0 + Duration::from_millis(2500)
        ));
        assert!(!ice_timed_out(Some(t0), None, t0 + Duration::from_secs(11)));
        assert!(ice_timed_out(Some(t0), None, t0 + Duration::from_secs(12)));
    }

    #[test]
    fn inplace_reconnect_requires_healthy_joined_session_without_leave_or_rotation() {
        let now = Instant::now();
        assert!(can_attempt_inplace_reconnect(
            true,
            Some("conn-1"),
            Some(now),
            None,
            None,
            false,
            false,
            false
        ));
        assert!(!can_attempt_inplace_reconnect(
            false,
            Some("conn-1"),
            Some(now),
            None,
            None,
            false,
            false,
            false
        ));
        assert!(!can_attempt_inplace_reconnect(
            true,
            Some("conn-1"),
            Some(now),
            Some(now),
            None,
            false,
            false,
            false
        ));
        assert!(!can_attempt_inplace_reconnect(
            true,
            Some("conn-1"),
            Some(now),
            None,
            None,
            true,
            false,
            false
        ));
        assert!(!can_attempt_inplace_reconnect(
            true,
            Some("conn-1"),
            Some(now),
            None,
            None,
            false,
            true,
            false
        ));
        assert!(!can_attempt_inplace_reconnect(
            true,
            Some("conn-1"),
            Some(now),
            None,
            None,
            false,
            false,
            true
        ));
    }

    #[test]
    fn inplace_socket_resume_succeeds_when_connection_id_matches_and_preserves_prejoin_events() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let sent = Arc::new(Mutex::new(Vec::new()));
            let sent_clone = sent.clone();
            let mut opens = 0usize;
            let outcome = attempt_socket_resume_with_payload(
                10,
                "conn-1",
                json!({
                    "server_id": 1,
                    "channel_id": 10,
                    "self_mute": false,
                    "self_deaf": false,
                    "resume_connection_id": "conn-1"
                }),
                "native-voice-resume-1",
                tokio::time::Instant::now() + Duration::from_secs(5),
                move || {
                    opens += 1;
                    let sent_inner = sent_clone.clone();
                    async move {
                        if opens == 1 {
                            return Err(ApiError::Network);
                        }
                        Ok((
                            MockSocket {
                                ready: Ok(ev("ready", json!({}))),
                                reads: VecDeque::from([
                                    Ok(ev("stream.snapshot", json!({"streams": []}))),
                                    Ok(ev(
                                        "voice.joined",
                                        json!({
                                            "participant": {
                                                "connection_id": "conn-1",
                                                "user_id": 1,
                                                "server_id": 1,
                                                "channel_id": 10
                                            },
                                            "participants": []
                                        }),
                                    )),
                                ]),
                                sent_joins: sent_inner,
                            },
                            "tok".into(),
                        ))
                    }
                },
                || ("tok".into(), false),
            )
            .await;

            match outcome {
                ResumeOutcome::Resumed {
                    joined, buffered, ..
                } => {
                    assert_eq!(joined.kind, "voice.joined");
                    assert_eq!(buffered.len(), 1);
                    assert_eq!(buffered[0].kind, "stream.snapshot");
                }
                other => panic!("expected Resumed, got {other:?}"),
            }
            assert_eq!(sent.lock().unwrap().len(), 1);
        });
    }

    #[test]
    fn inplace_socket_resume_falls_back_to_recover_when_connection_id_changes() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();
        rt.block_on(async {
            let sent = Arc::new(Mutex::new(Vec::new()));
            let sent_clone = sent.clone();
            let outcome = attempt_socket_resume_with_payload(
                10,
                "conn-1",
                json!({
                    "server_id": 1,
                    "channel_id": 10,
                    "self_mute": false,
                    "self_deaf": false,
                    "resume_connection_id": "conn-1"
                }),
                "native-voice-resume-1",
                tokio::time::Instant::now() + Duration::from_secs(5),
                move || {
                    let sent_inner = sent_clone.clone();
                    async move {
                        Ok((
                            MockSocket {
                                ready: Ok(ev("ready", json!({}))),
                                reads: VecDeque::from([Ok(ev(
                                    "voice.joined",
                                    json!({
                                        "participant": {
                                            "connection_id": "conn-NEW",
                                            "user_id": 1,
                                            "server_id": 1,
                                            "channel_id": 10
                                        },
                                        "participants": []
                                    }),
                                ))]),
                                sent_joins: sent_inner,
                            },
                            "tok".into(),
                        ))
                    }
                },
                || ("tok".into(), false),
            )
            .await;

            assert!(matches!(outcome, ResumeOutcome::Recover));
        });
    }

    #[test]
    fn offline_viewer_unpause_produces_recovery_keyframe_signal() {
        let now = Instant::now();
        let publication = crate::controller::Publication {
            server_id: 1,
            channel_id: 10,
            publisher_user_id: 2,
            publisher_connection_id: "pub-1".into(),
            mode: "server".into(),
            codec: "vp8".into(),
            has_audio: false,
            viewer_count: 1,
            started_at_ms: 1,
        };
        let mut viewer = Viewer::new(1, 10);
        viewer.on_server_event(
            "stream.snapshot",
            "",
            &json!({"streams": [publication.clone()]}),
            now,
        );
        viewer.set_joined(true, now);
        let _ = viewer.select(&publication, 1, now);
        let _ = viewer.on_frame();
        assert!(viewer.set_video_paused(true, now).is_empty());
        let outcomes = viewer.set_video_paused(false, now);
        assert!(
            outcomes.iter().any(|outcome| matches!(
                outcome,
                crate::viewer::Outcome::Send(sig) if sig.kind == "stream.recovery_request"
            )),
            "unpausing viewer in SFU mode emits keyframe recovery request to queue while offline: {outcomes:?}"
        );
    }
}
