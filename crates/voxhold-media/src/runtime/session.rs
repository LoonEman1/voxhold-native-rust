//! The per-socket voice session loop and the reconnect/rotation policy.

use super::requests::ScreenCommand;
use super::*;

fn retryable_connect_error(error: &voxhold_api::Error) -> bool {
    matches!(
        error,
        voxhold_api::Error::Network
            | voxhold_api::Error::WebSocket(_)
            | voxhold_api::Error::Http(429 | 500..=599)
    )
}

async fn run_session(
    client: &voxhold_api::Client,
    requests: &Requests,
    controller: &mut VoiceController,
    viewer: &mut Viewer,
    updates: Arc<Updates>,
    frame: Arc<Mutex<Option<StreamFrame>>>,
    capture: Arc<CaptureGate>,
    screen_preview: Arc<crate::screen_capture::PreviewStore>,
    screen_demand: Arc<crate::screen_capture::PreviewDemand>,
    wake: Arc<Notify>,
    allow_initial_retry: bool,
    connected_long: &mut bool,
) -> SessionEnd {
    let config = match client.webrtc_config().await {
        Ok(config) => config,
        Err(error) => {
            return if controller.resume_connection_id.is_some()
                || (allow_initial_retry && retryable_connect_error(&error))
            {
                SessionEnd::Recover
            } else {
                SessionEnd::Error(format!(
                    "Не удалось загрузить настройки соединения: {error}"
                ))
            };
        }
    };
    let media = match Media::new_with_capture(capture) {
        Ok(media) => media,
        Err(error) => return SessionEnd::Error(format!("{error:?}")),
    };
    let servers: Vec<IceServer> = config
        .ice_servers
        .into_iter()
        .map(|server| IceServer {
            urls: server.urls,
            username: server.username,
            credential: server.credential,
        })
        .collect();
    if let Err(error) = media.command(Command::Start {
        ice_servers: servers.clone(),
        ice_transport_policy: config.ice_transport_policy.clone(),
        controls: controller.effective(),
    }) {
        return SessionEnd::Error(format!("{error:?}"));
    }
    // Take the token from the same `auth` event that authorized the socket. A
    // refresh applied after the connect must not make a refusal of the token
    // this socket really sent look like a refusal of the current one.
    let (mut socket, session_token) = match client.open_voice_socket_with_token().await {
        Ok(pair) => pair,
        Err(error) => {
            return if controller.resume_connection_id.is_some()
                || (allow_initial_retry && retryable_connect_error(&error))
            {
                SessionEnd::Recover
            } else {
                SessionEnd::Error(error.to_string())
            };
        }
    };
    let ready = match socket
        .wait_ready_within(voxhold_api::WS_READY_TIMEOUT)
        .await
    {
        Ok(ready) => ready,
        Err(voxhold_api::Error::WebSocketTerminal {
            reason,
            user_message,
        }) => {
            let revoked = matches!(reason.trim(), "account banned" | "account deleted");
            let stale =
                client.is_refresh_in_flight() || (!revoked && client.token() != session_token);
            return if stale {
                SessionEnd::Recover
            } else {
                SessionEnd::Error(user_message.into())
            };
        }
        Err(error) => {
            return if controller.resume_connection_id.is_some()
                || (allow_initial_retry && retryable_connect_error(&error))
            {
                SessionEnd::Recover
            } else {
                SessionEnd::Error(error.to_string())
            };
        }
    };
    let cancel_epoch = requests.cancellation_epoch();
    let mut live = Live {
        socket,
        media,
        servers,
        policy: config.ice_transport_policy,
        output: controller.controls.output.clone(),
        output_working: true,
        stream: None,
        stream_commands: None,
        stream_selection: None,
        video_pause: requests.video_pause.clone(),
        publisher: crate::publisher::Publisher::new(controller.server_id, controller.channel_id),
        screen: None,
        bitrate: screen::BitrateQueue::default(),
        prep: None,
        restart: None,
        server: controller.server_id,
        channel: controller.channel_id,
        connection: controller.resume_connection_id.clone(),
        joined: controller.joined,
        snapshot_ready: false,
        access_seen: false,
        recovered: RecoveredAttempt::default(),
        access: ScreenAccess::default(),
        screen_access: requests.screen_access.clone(),
        recovery: requests.publish_recovery.clone(),
        recovery_epoch: cancel_epoch,
        cancel_epoch: requests.publish_cancel_epoch.clone(),
        rotation: requests.rotation.clone(),
        session_token,
        screen_preview,
        encoder_probe: crate::video_encoder::EncoderProbeService::platform()
            .ok()
            .map(Arc::new),
        screen_demand,
        render: VideoFrame::default(),
        viewport: requests.viewport(),
        frame_request: requests.frame_request.clone(),
        local_level: None,
        frame,
        updates,
        wake,
        ice_disconnected_since: None,
        ice_failed_since: None,
        connected_since: None,
    };
    live.publisher
        .set_connection(controller.resume_connection_id.clone());
    live.publisher.set_access(live.access_value());
    let ready_actions = controller.on_signal_with_id(&ready.kind, &ready.request_id, &ready.data);
    match live.execute(ready_actions).await {
        Ok(true) => {}
        Ok(false) => return SessionEnd::Recover,
        Err(end) => return end,
    }
    let mut join_deadline = Some(tokio::time::Instant::now() + voxhold_api::WS_READY_TIMEOUT);
    let mut next_ping_at = tokio::time::Instant::now() + VOICE_HEARTBEAT_INTERVAL;
    let mut pending_pong: Option<(String, tokio::time::Instant)> = None;
    let mut ping_seq: u64 = 0;
    let mut tick = tokio::time::interval(Duration::from_millis(25));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let end = loop {
        // A viewport change (fullscreen, resize, DPI) or pending player frame
        // request wakes the worker through `requests.notify`. Drain immediately
        // instead of waiting up to 25 ms for the fallback tick.
        let viewport = requests.viewport();
        let frame_wanted = live.stream.is_some() && requests.frame_request.load(Ordering::Acquire);
        if viewport != live.viewport || frame_wanted {
            live.viewport = viewport;
            match live.drain_viewer(viewer).await {
                Ok(true) => {}
                Ok(false) => break SessionEnd::Recover,
                Err(end) => break end,
            }
        }
        let notified = requests.notify.notified();
        while let Some(pending) = requests.take() {
            match pending {
                Pending::Leave => {
                    // The handle already latched the capture synchronously.
                    // Stopping the media worker applies the same latch again
                    // and releases the device before the leave handshake.
                    let _ = live.media.command(Command::Stop);
                    // The screen capture has one owner: this attempt. Release
                    // it before the socket can stall on the leave handshake.
                    if let Err(end) = live.abandon_screen(viewer).await {
                        *connected_long |= live
                            .connected_since
                            .is_some_and(|since| since.elapsed() >= LONG_SESSION);
                        return end;
                    }
                    let outcomes = viewer.leave(Instant::now());
                    live.close_stream();
                    let _ = live.apply(outcomes, viewer).await;
                    live.send_leave().await;
                    // A normal leave waits briefly for the acknowledgement so
                    // the server removes the participant before we drop the
                    // peer; the socket is closed regardless.
                    let deadline = Instant::now() + Duration::from_secs(1);
                    while Instant::now() < deadline {
                        let left =
                            tokio::time::timeout(Duration::from_millis(200), live.socket.read());
                        match left.await {
                            Ok(Ok(event)) if event.kind == "voice.left" => break,
                            Ok(Ok(_)) => continue,
                            _ => break,
                        }
                    }
                    *connected_long |= live
                        .connected_since
                        .is_some_and(|since| since.elapsed() >= LONG_SESSION);
                    return SessionEnd::Leave;
                }
                Pending::Stream(StreamCommand::Close { selection }) => {
                    let outcomes = viewer.leave_selection(selection, Instant::now());
                    if live.stream_selection == Some(selection) {
                        live.close_stream();
                    }
                    if let Err(end) = live.apply(outcomes, viewer).await {
                        *connected_long |= live
                            .connected_since
                            .is_some_and(|since| since.elapsed() >= LONG_SESSION);
                        return end;
                    }
                }
                Pending::Stream(StreamCommand::Watch {
                    selection,
                    publication,
                }) => {
                    let outcomes = viewer.select(&publication, selection, Instant::now());
                    if let Err(end) = live.apply(outcomes, viewer).await {
                        *connected_long |= live
                            .connected_since
                            .is_some_and(|since| since.elapsed() >= LONG_SESSION);
                        return end;
                    }
                }
                Pending::Screen(command) => {
                    if let Err(end) = live
                        .handle_screen_command(command, controller, viewer)
                        .await
                    {
                        *connected_long |= live
                            .connected_since
                            .is_some_and(|since| since.elapsed() >= LONG_SESSION);
                        return end;
                    }
                }
                Pending::ScreenSources(request) => live.list_screen_sources(request),
                Pending::ScreenAccess(access) => {
                    live.note_access();
                    let outcomes = live.apply_screen_access(access);
                    if let Err(end) = live.apply_screen(outcomes, viewer).await {
                        *connected_long |= live
                            .connected_since
                            .is_some_and(|since| since.elapsed() >= LONG_SESSION);
                        return end;
                    }
                    if let Err(end) = live.recover_publish(viewer).await {
                        *connected_long |= live
                            .connected_since
                            .is_some_and(|since| since.elapsed() >= LONG_SESSION);
                        return end;
                    }
                }
                Pending::Output(output) => {
                    live.output = output.clone();
                    let _ = live.media.command(Command::SelectOutput {
                        output: output.clone(),
                    });
                    if let Some(stream) = &mut live.stream {
                        if let Err(message) = stream.select_output(output) {
                            live.updates.push(VoiceUpdate::StreamStatus {
                                selection: live.stream_selection.unwrap_or_default(),
                                status: message,
                            });
                        }
                    }
                }
                Pending::Input(request) => {
                    let previous = controller.controls.input.clone();
                    let generation = request.generation;
                    if let Err(error) = live.media.command(Command::SelectInput {
                        input: request.input.clone(),
                        generation,
                    }) {
                        live.updates.push(VoiceUpdate::InputApplied {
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
                Pending::StreamMute(selection, muted) => {
                    let outcomes = viewer.set_muted(selection, muted);
                    if let Err(end) = live.apply(outcomes, viewer).await {
                        *connected_long |= live
                            .connected_since
                            .is_some_and(|since| since.elapsed() >= LONG_SESSION);
                        return end;
                    }
                }
                Pending::StreamAudio(selection, config) => {
                    let outcomes = viewer.set_audio(selection, config);
                    if let Err(end) = live.apply(outcomes, viewer).await {
                        *connected_long |= live
                            .connected_since
                            .is_some_and(|since| since.elapsed() >= LONG_SESSION);
                        return end;
                    }
                }
                Pending::Controls(controls, self_muted) => {
                    let output = controls.output.clone();
                    let actions = controller.update_controls(controls, self_muted);
                    if output != live.output || !live.output_working {
                        live.output.clone_from(&output);
                        if let Some(stream) = &mut live.stream {
                            if let Err(message) = stream.set_output(output.clone()) {
                                live.updates.push(VoiceUpdate::StreamStatus {
                                    selection: live.stream_selection.unwrap_or_default(),
                                    status: message,
                                });
                            }
                        }
                    }
                    match live.execute(actions).await {
                        Ok(true) => {}
                        Ok(false) => {
                            *connected_long |= live
                                .connected_since
                                .is_some_and(|since| since.elapsed() >= LONG_SESSION);
                            return SessionEnd::Recover;
                        }
                        Err(end) => {
                            *connected_long |= live
                                .connected_since
                                .is_some_and(|since| since.elapsed() >= LONG_SESSION);
                            return end;
                        }
                    }
                }
                Pending::LocalMute(connection, muted) => {
                    let actions = controller.set_local_mute(&connection, muted);
                    match live.execute(actions).await {
                        Ok(true) => {}
                        Ok(false) => {
                            *connected_long |= live
                                .connected_since
                                .is_some_and(|since| since.elapsed() >= LONG_SESSION);
                            return SessionEnd::Recover;
                        }
                        Err(end) => {
                            *connected_long |= live
                                .connected_since
                                .is_some_and(|since| since.elapsed() >= LONG_SESSION);
                            return end;
                        }
                    }
                    live.updates
                        .push(VoiceUpdate::Tracks(controller.connections_with_audio()));
                    live.updates
                        .push(VoiceUpdate::Speaking(controller.speaking.clone()));
                }
                Pending::Power(resumed) => {
                    let command = if resumed {
                        Command::Resume
                    } else {
                        Command::Suspend
                    };
                    if let Err(error) = live.media.command(command.clone()) {
                        live.updates.push(VoiceUpdate::DeviceError(format!(
                            "Не удалось передать состояние питания медиадвижку: {error:?}"
                        )));
                    }
                    if let Some(stream_commands) = &live.stream_commands {
                        let _ = stream_commands.try_send(command);
                    }
                    if resumed && pending_pong.is_none() {
                        let req_id = format!("native-voice-hb-{ping_seq}");
                        ping_seq = ping_seq.wrapping_add(1);
                        if live
                            .send("ping", serde_json::json!({}), Some(&req_id))
                            .await
                            .is_err()
                        {
                            if live.can_inplace_reconnect(client, requests, controller) {
                                match live
                                    .try_inplace_reconnect(
                                        client,
                                        requests,
                                        controller,
                                        viewer,
                                        &mut ping_seq,
                                    )
                                    .await
                                {
                                    Ok(buffered) => {
                                        pending_pong = None;
                                        next_ping_at =
                                            tokio::time::Instant::now() + VOICE_HEARTBEAT_INTERVAL;
                                        for ev in buffered {
                                            if let Err(end) = handle_server_event(
                                                client,
                                                &mut live,
                                                controller,
                                                viewer,
                                                ev,
                                                &mut join_deadline,
                                            )
                                            .await
                                            {
                                                *connected_long |=
                                                    live.connected_since.is_some_and(|since| {
                                                        since.elapsed() >= LONG_SESSION
                                                    });
                                                return end;
                                            }
                                        }
                                        continue;
                                    }
                                    Err(end) => {
                                        *connected_long |= live
                                            .connected_since
                                            .is_some_and(|since| since.elapsed() >= LONG_SESSION);
                                        return end;
                                    }
                                }
                            }
                            *connected_long |= live
                                .connected_since
                                .is_some_and(|since| since.elapsed() >= LONG_SESSION);
                            return SessionEnd::Recover;
                        }
                        let now = tokio::time::Instant::now();
                        pending_pong = Some((req_id, now + VOICE_WAKE_PROBE_TIMEOUT));
                        next_ping_at = now + VOICE_HEARTBEAT_INTERVAL;
                    }
                }
                Pending::VideoPaused(paused) => {
                    let outcomes = viewer.set_video_paused(paused, Instant::now());
                    if let Err(end) = live.apply(outcomes, viewer).await {
                        *connected_long |= live
                            .connected_since
                            .is_some_and(|since| since.elapsed() >= LONG_SESSION);
                        return end;
                    }
                }
            }
            live.updates
                .push(VoiceUpdate::Participants(controller.participants.clone()));
        }
        let heartbeat_deadline = pending_pong
            .as_ref()
            .map(|(_, deadline)| *deadline)
            .unwrap_or(next_ping_at);
        let viewer_notify = live.stream.as_ref().map(StreamViewer::event_notify);
        tokio::select! {
            _ = notified => {}
            _ = async {
                match &viewer_notify {
                    Some(notify) => notify.notified().await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                live.viewport = requests.viewport();
                match live.drain_viewer(viewer).await {
                    Ok(true) => {}
                    Ok(false) => break SessionEnd::Recover,
                    Err(end) => break end,
                }
            }
            _ = tokio::time::sleep_until(heartbeat_deadline) => {
                let need_reconnect = if pending_pong.is_some() {
                    true
                } else {
                    let req_id = format!("native-voice-hb-{ping_seq}");
                    ping_seq = ping_seq.wrapping_add(1);
                    if live
                        .send("ping", serde_json::json!({}), Some(&req_id))
                        .await
                        .is_err()
                    {
                        true
                    } else {
                        let now = tokio::time::Instant::now();
                        pending_pong = Some((req_id, now + VOICE_HEARTBEAT_TIMEOUT));
                        next_ping_at = now + VOICE_HEARTBEAT_INTERVAL;
                        false
                    }
                };
                if need_reconnect {
                    if live.can_inplace_reconnect(client, requests, controller) {
                        match live
                            .try_inplace_reconnect(
                                client,
                                requests,
                                controller,
                                viewer,
                                &mut ping_seq,
                            )
                            .await
                        {
                            Ok(buffered) => {
                                pending_pong = None;
                                next_ping_at =
                                    tokio::time::Instant::now() + VOICE_HEARTBEAT_INTERVAL;
                                for ev in buffered {
                                    if let Err(end) = handle_server_event(
                                        client,
                                        &mut live,
                                        controller,
                                        viewer,
                                        ev,
                                        &mut join_deadline,
                                    )
                                    .await
                                    {
                                        *connected_long |= live
                                            .connected_since
                                            .is_some_and(|since| {
                                                since.elapsed() >= LONG_SESSION
                                            });
                                        return end;
                                    }
                                }
                                continue;
                            }
                            Err(end) => break end,
                        }
                    }
                    break SessionEnd::Recover;
                }
            }
            event = live.socket.read() => {
                let event = match event {
                    Ok(event) => event,
                    Err(voxhold_api::Error::WebSocketTerminal {
                        reason,
                        user_message,
                    }) => {
                        let revoked = matches!(reason.trim(), "account banned" | "account deleted");
                        let stale = !revoked
                            && (client.is_refresh_in_flight()
                                || live.stale_session(
                                    client,
                                    "error",
                                    &serde_json::json!({"code": "unauthorized"}),
                                ));
                        if stale {
                            break SessionEnd::Recover;
                        }
                        break SessionEnd::Error(user_message.into());
                    }
                    Err(_) => {
                        if live.can_inplace_reconnect(client, requests, controller) {
                            match live
                                .try_inplace_reconnect(
                                    client,
                                    requests,
                                    controller,
                                    viewer,
                                    &mut ping_seq,
                                )
                                .await
                            {
                                Ok(buffered) => {
                                    pending_pong = None;
                                    next_ping_at =
                                        tokio::time::Instant::now() + VOICE_HEARTBEAT_INTERVAL;
                                    for ev in buffered {
                                        if let Err(end) = handle_server_event(
                                            client,
                                            &mut live,
                                            controller,
                                            viewer,
                                            ev,
                                            &mut join_deadline,
                                        )
                                        .await
                                        {
                                            *connected_long |= live
                                                .connected_since
                                                .is_some_and(|since| {
                                                    since.elapsed() >= LONG_SESSION
                                                });
                                            return end;
                                        }
                                    }
                                    continue;
                                }
                                Err(end) => break end,
                            }
                        }
                        break SessionEnd::Recover;
                    }
                };
                let heartbeat_answer = (event.kind == "pong" || event.kind == "error")
                    && pending_pong
                        .as_ref()
                        .is_some_and(|(id, _)| id.as_str() == event.request_id.as_str());
                if heartbeat_answer {
                    pending_pong = None;
                    next_ping_at = tokio::time::Instant::now() + VOICE_HEARTBEAT_INTERVAL;
                    continue;
                }
                if event.kind == "pong" {
                    continue;
                }
                if let Err(end) = handle_server_event(
                    client,
                    &mut live,
                    controller,
                    viewer,
                    event,
                    &mut join_deadline,
                )
                .await
                {
                    break end;
                }
            }
            _ = tick.tick() => {
                if !controller.joined
                    && join_deadline.is_some_and(|deadline| tokio::time::Instant::now() >= deadline)
                {
                    break SessionEnd::Recover;
                }
                live.viewport = requests.viewport();
                let now = Instant::now();
                let outcomes = viewer.tick(now);
                if let Err(end) = live.apply(outcomes, viewer).await {
                    break end;
                }
                if let Err(end) = live.tick_screen(now, viewer).await {
                    break end;
                }
                match live.drain_voice_media(controller).await {
                    Ok(true) => {}
                    Ok(false) => break SessionEnd::Recover,
                    Err(end) => break end,
                }
                if reconnect::ice_timed_out(
                    live.ice_disconnected_since,
                    live.ice_failed_since,
                    Instant::now(),
                ) {
                    break SessionEnd::Recover;
                }
                match live.drain_viewer(viewer).await {
                    Ok(true) => {}
                    Ok(false) => break SessionEnd::Recover,
                    Err(end) => break end,
                }
            }
        }
    };
    *connected_long |= live
        .connected_since
        .is_some_and(|since| since.elapsed() >= LONG_SESSION);
    end
}

async fn handle_server_event(
    client: &voxhold_api::Client,
    live: &mut Live,
    controller: &mut VoiceController,
    viewer: &mut Viewer,
    event: voxhold_api::RealtimeEvent,
    join_deadline: &mut Option<tokio::time::Instant>,
) -> Result<(), SessionEnd> {
    if event.kind.starts_with("stream.")
        || (event.kind == "error"
            && (event.request_id.starts_with("native-stream-")
                || event.request_id.starts_with("native-screen-")))
    {
        let now = Instant::now();
        let outcomes = viewer.on_server_event(&event.kind, &event.request_id, &event.data, now);
        live.apply(outcomes, viewer).await?;
        live.on_screen_signal(&event.kind, &event.request_id, &event.data, now, viewer)
            .await?;
        if event.kind == "stream.snapshot" {
            live.note_snapshot(viewer.snapshot_accepted());
        }
        live.updates
            .push(VoiceUpdate::Streams(viewer.catalog().list().to_vec()));
        live.recover_publish(viewer).await?;
        return Ok(());
    }
    if matches!(
        event.kind.as_str(),
        "voice.webrtc_closed" | "voice.left" | "error"
    ) && live.stale_session(client, &event.kind, &event.data)
    {
        return Err(SessionEnd::Recover);
    }
    let actions = controller.on_signal_with_id(&event.kind, &event.request_id, &event.data);
    match live.execute(actions).await {
        Ok(true) => {}
        Ok(false) => return Err(SessionEnd::Recover),
        Err(end) => return Err(end),
    }
    if controller.joined {
        *join_deadline = None;
    }
    live.media.set_joined(controller.joined);
    live.media
        .set_server_allowed(!controller.server_muted && !controller.controls.deafened);
    let connection = live.set_connection(controller.resume_connection_id.clone());
    live.apply_screen(connection, viewer).await?;
    let joined = live.set_joined(controller.joined);
    live.apply_screen(joined, viewer).await?;
    let outcomes = viewer.set_joined(controller.joined, Instant::now());
    live.apply(outcomes, viewer).await?;
    live.recover_publish(viewer).await?;
    live.updates
        .push(VoiceUpdate::Participants(controller.participants.clone()));
    live.updates.push(VoiceUpdate::SelfConnection(
        controller.resume_connection_id.clone(),
    ));
    live.updates
        .push(VoiceUpdate::Speaking(controller.speaking.clone()));
    live.updates
        .push(VoiceUpdate::Tracks(controller.connections_with_audio()));
    Ok(())
}

pub(super) fn run(
    client: voxhold_api::Client,
    server: i64,
    channel: i64,
    controls: Controls,
    self_muted: bool,
    requests: Arc<Requests>,
    updates: Arc<Updates>,
    frame: Arc<Mutex<Option<StreamFrame>>>,
    capture: Arc<CaptureGate>,
    screen_preview: Arc<crate::screen_capture::PreviewStore>,
    screen_demand: Arc<crate::screen_capture::PreviewDemand>,
    wake: Arc<Notify>,
) {
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        updates.push(VoiceUpdate::Ended(Some(
            "Не удалось запустить голосовое соединение".into(),
        )));
        return;
    };
    let mut controller = VoiceController::new(server, channel, controls, self_muted);
    let mut viewer = Viewer::new(server, channel);
    let mut retries = 0u32;
    let mut initial_retries = 0u32;
    let seed = u64::try_from(channel).unwrap_or(1)
        ^ (std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0x9E37_79B9_7F4A_7C15));
    loop {
        if requests.leave.swap(false, Ordering::SeqCst) {
            break;
        }
        // A handle created while a refresh is in flight must not authorize
        // with the revoked old token. Wait for the answer or the bounded
        // rotation deadline before opening the first socket.
        let left = runtime.block_on(async {
            while !requests.rotation_authorizes(Instant::now()) {
                if requests.leave.swap(false, Ordering::SeqCst) {
                    return true;
                }
                tokio::select! {
                    _ = requests.notify.notified() => {}
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
            false
        });
        if left {
            break;
        }
        updates.push(VoiceUpdate::Connecting);
        let allow_initial_retry =
            controller.resume_connection_id.is_none() && initial_retries < INITIAL_JOIN_RETRIES;
        let mut connected_long = false;
        let end = runtime.block_on(run_session(
            &client,
            &requests,
            &mut controller,
            &mut viewer,
            updates.clone(),
            frame.clone(),
            capture.clone(),
            screen_preview.clone(),
            screen_demand.clone(),
            wake.clone(),
            allow_initial_retry,
            &mut connected_long,
        ));
        controller.reset_transport();
        // A reconnect never resumes the old capture, but a confirmed
        // publication is an intent that outlives this socket. The intent is
        // captured by `Live` while the publisher still describes the live
        // attempt; an explicit Stop/Leave already bumped the epoch and left
        // nothing to capture.
        let recover = matches!(&end, SessionEnd::Recover);
        let recovering = if recover {
            requests
                .publish_recovery
                .take(requests.cancellation_epoch())
        } else {
            requests.publish_recovery.clear();
            None
        };
        screen_preview.clear();
        screen_demand.disable();
        updates.push(VoiceUpdate::ScreenShare(match &recovering {
            Some(intent) => intent.sharing.clone(),
            None => crate::publisher::Sharing::default(),
        }));
        let outcomes = viewer.transport_ended(Instant::now());
        for outcome in outcomes {
            match outcome {
                ViewerOutcome::Status { selection, text } => {
                    updates.push(VoiceUpdate::StreamStatus {
                        selection,
                        status: text,
                    });
                }
                ViewerOutcome::Connected {
                    selection,
                    connected,
                } => {
                    updates.push(VoiceUpdate::StreamConnected {
                        selection,
                        connected,
                    });
                }
                ViewerOutcome::Close => {
                    if let Ok(mut frame) = frame.lock() {
                        frame.take();
                    }
                }
                _ => {}
            }
        }
        updates.push(VoiceUpdate::Streams(Vec::new()));
        if let Ok(mut frame) = frame.lock() {
            frame.take();
        }
        match end {
            SessionEnd::Leave => break,
            SessionEnd::Error(message) => {
                updates.push(VoiceUpdate::Ended(Some(message)));
                return;
            }
            SessionEnd::Recover => {}
        }
        if recover {
            if let Some(intent) = recovering {
                // Keep the intent across the wait and the next socket. A Stop
                // or Leave during either period bumps the epoch and clears it.
                requests
                    .publish_recovery
                    .store(intent, requests.cancellation_epoch());
            }
        }
        if connected_long {
            retries = 0;
        }
        if controller.resume_connection_id.is_none() {
            initial_retries += 1;
        } else {
            initial_retries = 0;
        }
        retries += 1;
        if retries > MAX_RECONNECTS {
            updates.push(VoiceUpdate::Ended(Some(
                "Не удалось восстановить голосовое соединение".into(),
            )));
            return;
        }
        updates.push(VoiceUpdate::Reconnecting);
        // The old socket ended. A rotation that is still waiting for its
        // refresh answer owns the next authorization; the ordinary delay only
        // applies when no rotation is in flight.
        requests.rotation_socket_closed();
        let delay = voice_reconnect_delay(retries.saturating_sub(1), seed);
        let ordinary = Instant::now() + delay;
        let aborted = runtime.block_on(async {
            loop {
                while let Some(pending) = requests.take() {
                    match pending {
                        Pending::Leave => return true,
                        Pending::Controls(controls, self_muted) => {
                            // A control snapshot queued before `SelectInput` must
                            // not replace the device for the next connection.
                            let input = controller.controls.input.clone();
                            controller.controls = controls;
                            controller.controls.input = input;
                            controller.self_muted = self_muted;
                        }
                        Pending::Output(output) => {
                            controller.controls.output = output;
                        }
                        Pending::Input(request) => {
                            controller.controls.input = request.input;
                        }
                        Pending::LocalMute(connection, muted) => {
                            controller.set_local_mute(&connection, muted);
                        }
                        Pending::Stream(StreamCommand::Watch {
                            selection,
                            publication,
                        }) => {
                            viewer.select_intent(publication, selection);
                        }
                        Pending::Stream(StreamCommand::Close { selection }) => {
                            let _ = viewer.leave_selection(selection, Instant::now());
                        }
                        Pending::StreamMute(selection, muted) => {
                            let _ = viewer.set_muted(selection, muted);
                        }
                        Pending::StreamAudio(selection, config) => {
                            let _ = viewer.set_audio(selection, config);
                        }
                        Pending::Screen(ScreenCommand::Stop) => {
                            requests.cancel_publish_recovery();
                            updates.push(VoiceUpdate::ScreenShare(
                                crate::publisher::Sharing::default(),
                            ));
                        }
                        Pending::Screen(_)
                        | Pending::ScreenSources(_)
                        | Pending::ScreenAccess(_) => {}
                        Pending::Power(_) => {}
                        Pending::VideoPaused(paused) => {
                            let _ = viewer.set_video_paused(paused, Instant::now());
                        }
                    }
                }
                let now = Instant::now();
                if requests.rotation_should_reconnect(now, ordinary) {
                    return false;
                }
                tokio::select! {
                    _ = requests.notify.notified() => {}
                    _ = tokio::time::sleep(Duration::from_millis(50)) => {}
                }
            }
        });
        if aborted {
            break;
        }
        // The new socket owns the link now. A late refresh answer or an old
        // close can no longer trigger another authorization.
        requests.rotation_reconnected();
    }
    let _ = frame.lock().map(|mut frame| frame.take());
    updates.push(VoiceUpdate::Ended(None));
}
