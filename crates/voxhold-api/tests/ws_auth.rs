//! Two instances on different ports must never see each other's Bearer: the
//! first frame of the voice socket is the only place the token travels over WS,
//! so each real peer records exactly the token of its own client.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tokio::sync::{mpsc as tokio_mpsc, watch};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::{
    protocol::{frame::coding::CloseCode, CloseFrame},
    Message,
};
use voxhold_api::{
    channel_path, classify_ws_close, message_path, try_channel_path, try_message_path,
    ws_reconnect_delay, Client, Error, HeartbeatConfig, RealtimeEvent, WsCloseDisposition,
    WsTimeouts, WS_CONNECT_TIMEOUT, WS_READY_TIMEOUT,
};

struct Peer {
    base: String,
    address: std::net::SocketAddr,
    frames: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl Peer {
    fn start() -> Self {
        let (tx, rx) = mpsc::channel::<std::net::SocketAddr>();
        let frames = Arc::new(Mutex::new(Vec::new()));
        let seen = frames.clone();
        let stop = Arc::new(AtomicBool::new(false));
        let running = stop.clone();
        let handle = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(async move {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind ws peer");
                tx.send(listener.local_addr().unwrap()).expect("address");
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    if running.load(Ordering::SeqCst) {
                        break;
                    }
                    let seen = seen.clone();
                    tokio::spawn(async move {
                        let Ok(mut socket) = tokio_tungstenite::accept_async(stream).await else {
                            return;
                        };
                        while let Some(Ok(message)) = socket.next().await {
                            if let Message::Text(text) = message {
                                seen.lock().unwrap().push(text);
                            }
                        }
                    });
                }
            });
        });
        let address = rx.recv_timeout(Duration::from_secs(5)).expect("address");
        Self {
            base: format!("http://{address}"),
            address,
            frames,
            stop,
            handle: Some(handle),
        }
    }

    fn frames(&self) -> Vec<String> {
        self.frames.lock().unwrap().clone()
    }
}

impl Drop for Peer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the accept loop so the thread can leave.
        let _ = std::net::TcpStream::connect(self.address);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn auth_token(frames: &[String]) -> String {
    let first = frames.first().expect("the peer saw the auth frame");
    let value: Value = serde_json::from_str(first).expect("json frame");
    assert_eq!(value["type"], "auth", "{first}");
    value["data"]["token"]
        .as_str()
        .expect("token string")
        .to_owned()
}

#[test]
fn each_origin_sends_only_its_own_token_in_the_first_ws_frame() {
    let first = Peer::start();
    let second = Peer::start();
    assert_ne!(first.base, second.base, "two different ports");

    let runtime = tokio::runtime::Runtime::new().expect("runtime");
    runtime.block_on(async {
        let mut client_a = Client::new(&first.base).expect("first origin");
        client_a.set_token("token-A".into());
        let mut client_b = Client::new(&second.base).expect("second origin");
        client_b.set_token("token-B".into());

        let socket_a = client_a.open_voice_socket().await.expect("first socket");
        let socket_b = client_b.open_voice_socket().await.expect("second socket");

        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            if !first.frames().is_empty() && !second.frames().is_empty() {
                break;
            }
            assert!(Instant::now() < deadline, "the auth frames did not arrive");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        drop(socket_a);
        drop(socket_b);
    });

    let first_frames = first.frames();
    let second_frames = second.frames();
    assert_eq!(auth_token(&first_frames), "token-A");
    assert_eq!(auth_token(&second_frames), "token-B");
    for frame in &first_frames {
        assert!(
            !frame.contains("token-B"),
            "first peer saw token-B: {frame}"
        );
    }
    for frame in &second_frames {
        assert!(
            !frame.contains("token-A"),
            "second peer saw token-A: {frame}"
        );
    }
}

#[test]
fn close_frame_1008_classification_distinguishes_terminal_and_retryable() {
    for (reason, expected_fragment) in [
        ("session expired", "истекла"),
        ("session revoked", "завершена"),
        ("session expired or revoked", "истекла или завершена"),
        ("invalid or expired session", "недействительна"),
        ("account banned", "заблокирован"),
        ("account deleted", "удалён"),
        ("authentication required", "недействительна"),
        ("authentication must be the first event", "недействительна"),
        ("invalid authentication payload", "недействительна"),
        ("session token is required", "недействительна"),
    ] {
        match classify_ws_close(Some(1008), reason) {
            WsCloseDisposition::Terminal {
                reason: got,
                user_message,
            } => {
                assert_eq!(got, reason);
                assert!(
                    user_message.contains(expected_fragment),
                    "{reason} -> {user_message}"
                );
            }
            other => panic!("expected terminal for 1008 {reason:?}, got {other:?}"),
        }
    }

    for (code, reason) in [
        (Some(1008), "event rate limit exceeded"),
        (Some(1008), "e2ee relay rate limit exceeded"),
        (Some(1008), "server is shutting down"),
        (Some(1012), "server is shutting down"),
        (Some(1006), ""),
        (None, "session expired"),
    ] {
        assert!(
            matches!(
                classify_ws_close(code, reason),
                WsCloseDisposition::Retryable { .. }
            ),
            "expected retryable for ({code:?}, {reason:?})"
        );
    }
}

#[test]
fn ws_timeouts_and_id_validation_defaults() {
    assert_eq!(WS_CONNECT_TIMEOUT, Duration::from_secs(12));
    assert_eq!(WS_READY_TIMEOUT, Duration::from_secs(12));
    assert_eq!(
        WsTimeouts::default(),
        WsTimeouts {
            connect: Duration::from_secs(12),
            ready: Duration::from_secs(12),
        }
    );

    assert!(try_channel_path(0, 1).is_err());
    assert!(try_channel_path(1, 0).is_err());
    assert!(try_channel_path(-5, 2).is_err());
    assert_eq!(
        try_channel_path(3, 9).unwrap(),
        "/api/v1/servers/3/channels/9"
    );
    assert!(try_message_path(1, 2, 0).is_err());
    assert_eq!(
        try_message_path(3, 9, 44).unwrap(),
        "/api/v1/servers/3/channels/9/messages/44"
    );

    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        let client = Client::new("http://127.0.0.1:1").expect("origin");
        assert!(matches!(
            client.channels(0).await,
            Err(Error::InvalidResponse(_))
        ));
        assert!(matches!(
            client
                .action(reqwest::Method::GET, &channel_path(0, 1), None)
                .await,
            Err(Error::InvalidResponse(_))
        ));
        assert!(matches!(
            client
                .action(reqwest::Method::DELETE, &message_path(1, 2, -1), None)
                .await,
            Err(Error::InvalidResponse(_))
        ));
    });

    for attempt in 0..30 {
        let d = ws_reconnect_delay(attempt, 42);
        assert!(d >= Duration::from_millis(500));
        assert!(d <= Duration::from_millis(30_250));
        assert_eq!(d, ws_reconnect_delay(attempt, 42), "deterministic jitter");
    }
}

#[test]
fn subscribe_channels_handles_in_place_auth_refresh_and_terminal_or_retryable_close() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        timeout(Duration::from_secs(5), async {
            // 1. Live in-place auth.refresh -> auth.refreshed keeps the same socket alive.
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client =
                Client::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            client.set_token("token-1".into());
            let mut updater = client.clone();
            let (target, desired) = watch::channel(None);
            let (events_tx, mut events_rx) = tokio_mpsc::unbounded_channel();
            let worker = tokio::spawn(async move {
                client
                    .subscribe_channels(desired, move |ev| {
                        let _ = events_tx.send(ev);
                    })
                    .await
            });

            let (stream, _) = listener.accept().await.unwrap();
            let mut peer = tokio_tungstenite::accept_async(stream).await.unwrap();
            let auth_msg = peer.next().await.unwrap().unwrap();
            let auth_ev: RealtimeEvent = serde_json::from_str(auth_msg.to_text().unwrap()).unwrap();
            assert_eq!(auth_ev.kind, "auth");
            assert_eq!(auth_ev.data["token"], "token-1");

            peer.send(Message::Text(json!({"type": "ready"}).to_string().into()))
                .await
                .unwrap();
            assert_eq!(events_rx.recv().await.unwrap().kind, "ready");

            updater.set_token("token-2".into());
            let refresh_msg = peer.next().await.unwrap().unwrap();
            let refresh_ev: RealtimeEvent =
                serde_json::from_str(refresh_msg.to_text().unwrap()).unwrap();
            assert_eq!(refresh_ev.kind, "auth.refresh");
            assert_eq!(refresh_ev.data["token"], "token-2");

            peer.send(Message::Text(
                json!({"type": "auth.refreshed", "request_id": refresh_ev.request_id})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            peer.send(Message::Text(
                json!({"type": "presence.updated", "data": {"user_id": 1, "status": "online"}})
                    .to_string()
                    .into(),
            ))
            .await
            .unwrap();
            assert_eq!(events_rx.recv().await.unwrap().kind, "presence.updated");

            // Close with retryable 1008 rate limit -> Error::Network (NOT WebSocketTerminal).
            peer.send(Message::Close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "event rate limit exceeded".into(),
            })))
            .await
            .unwrap();
            let res = worker.await.unwrap();
            assert!(matches!(res, Err(Error::Network)), "{res:?}");
            drop(target);
        })
        .await
        .unwrap();
    });
}

#[test]
fn subscribe_channels_returns_terminal_on_ban_and_unauthorized_auth_refresh() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        timeout(Duration::from_secs(5), async {
            // Terminal 1008 ("account banned").
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client =
                Client::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            client.set_token("token-1".into());
            let (_target, desired) = watch::channel(None);
            let worker =
                tokio::spawn(async move { client.subscribe_channels(desired, |_| {}).await });
            let (stream, _) = listener.accept().await.unwrap();
            let mut peer = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = peer.next().await.unwrap().unwrap();
            peer.send(Message::Text(json!({"type": "ready"}).to_string().into()))
                .await
                .unwrap();
            peer.send(Message::Close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "account banned".into(),
            })))
            .await
            .unwrap();
            let res = worker.await.unwrap();
            assert!(
                matches!(
                    res,
                    Err(Error::WebSocketTerminal {
                        ref reason,
                        user_message: "Аккаунт заблокирован.",
                    }) if reason == "account banned"
                ),
                "{res:?}"
            );

            // Unauthorized error response during auth.refresh.
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client =
                Client::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            client.set_token("token-1".into());
            let mut updater = client.clone();
            let (_target2, desired2) = watch::channel(None);
            let worker =
                tokio::spawn(async move { client.subscribe_channels(desired2, |_| {}).await });
            let (stream, _) = listener.accept().await.unwrap();
            let mut peer = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = peer.next().await.unwrap().unwrap();
            peer.send(Message::Text(json!({"type": "ready"}).to_string().into()))
                .await
                .unwrap();
            updater.set_token("bad-token".into());
            let refresh_msg = peer.next().await.unwrap().unwrap();
            let refresh_ev: RealtimeEvent =
                serde_json::from_str(refresh_msg.to_text().unwrap()).unwrap();
            assert_eq!(refresh_ev.kind, "auth.refresh");
            peer.send(Message::Text(
                json!({
                    "type": "error",
                    "request_id": refresh_ev.request_id,
                    "data": {"code": "unauthorized", "message": "invalid or expired session"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            let res = worker.await.unwrap();
            assert!(
                matches!(res, Err(Error::WebSocketTerminal { .. })),
                "{res:?}"
            );
        })
        .await
        .unwrap();
    });
}

#[test]
fn voice_socket_refresh_auth_and_ready_timeouts() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        timeout(Duration::from_secs(5), async {
            // VoiceSocket::refresh_auth & wait_ready & CloseFrame 1008.
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client =
                Client::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            client.set_token("voice-1".into());
            let server_task = tokio::spawn(async move {
                let (stream, _) = listener.accept().await.unwrap();
                let mut peer = tokio_tungstenite::accept_async(stream).await.unwrap();
                let _ = peer.next().await.unwrap().unwrap();
                peer.send(Message::Text(json!({"type": "ready"}).to_string().into()))
                    .await
                    .unwrap();
                let refresh_msg = peer.next().await.unwrap().unwrap();
                let refresh_ev: RealtimeEvent =
                    serde_json::from_str(refresh_msg.to_text().unwrap()).unwrap();
                assert_eq!(refresh_ev.kind, "auth.refresh");
                assert_eq!(refresh_ev.data["token"], "voice-2");
                peer.send(Message::Text(
                    json!({"type": "auth.refreshed", "request_id": refresh_ev.request_id})
                        .to_string()
                        .into(),
                ))
                .await
                .unwrap();
                peer.send(Message::Close(Some(CloseFrame {
                    code: CloseCode::Policy,
                    reason: "account deleted".into(),
                })))
                .await
                .unwrap();
            });
            let mut socket = client.open_voice_socket().await.unwrap();
            let ready = socket
                .wait_ready_within(Duration::from_secs(2))
                .await
                .unwrap();
            assert_eq!(ready.kind, "ready");
            socket.refresh_auth("voice-2", Some("vr-1")).await.unwrap();
            let refreshed = socket.read().await.unwrap();
            assert!(voxhold_api::VoiceSocket::is_auth_refreshed(
                &refreshed,
                Some("vr-1")
            ));
            let closed = socket.read().await;
            assert!(matches!(
                closed,
                Err(Error::WebSocketTerminal {
                    user_message: "Аккаунт удалён.",
                    ..
                })
            ));
            server_task.await.unwrap();

            // Handshake connect timeout when TCP peer never completes WS upgrade.
            let silent_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let silent_client =
                Client::new(&format!("http://{}", silent_listener.local_addr().unwrap())).unwrap();
            let _accept_hold = tokio::spawn(async move {
                let (_sock, _) = silent_listener.accept().await.unwrap();
                tokio::time::sleep(Duration::from_secs(2)).await;
            });
            let err = silent_client
                .open_voice_socket_with_timeout(Duration::from_millis(80))
                .await;
            assert!(matches!(err, Err(Error::Network)));

            // Ready timeout when peer accepts WS but never sends `ready`.
            let slow_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut slow_client =
                Client::new(&format!("http://{}", slow_listener.local_addr().unwrap())).unwrap();
            slow_client.set_token("t".into());
            let _ws_hold = tokio::spawn(async move {
                let (stream, _) = slow_listener.accept().await.unwrap();
                let mut peer = tokio_tungstenite::accept_async(stream).await.unwrap();
                let _ = peer.next().await;
                tokio::time::sleep(Duration::from_secs(2)).await;
            });
            let (_tx, desired) = watch::channel(None);
            let res = slow_client
                .subscribe_channels_with_timeouts(
                    desired,
                    |_| {},
                    HeartbeatConfig::default(),
                    WsTimeouts {
                        connect: Duration::from_secs(2),
                        ready: Duration::from_millis(80),
                    },
                )
                .await;
            assert!(matches!(res, Err(Error::Network)), "{res:?}");
        })
        .await
        .unwrap();
    });
}

#[test]
fn subscribe_channels_recovers_when_old_session_closes_before_auth_refreshed() {
    let rt = tokio::runtime::Runtime::new().expect("runtime");
    rt.block_on(async {
        timeout(Duration::from_secs(5), async {
            // 1. Server sends 1008 "session revoked" after auth.refresh was sent
            //    and before auth.refreshed arrived -> must return Error::Network.
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client =
                Client::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            client.set_token("token-1".into());
            let mut updater = client.clone();
            let (_target, desired) = watch::channel(None);
            let worker =
                tokio::spawn(async move { client.subscribe_channels(desired, |_| {}).await });

            let (stream, _) = listener.accept().await.unwrap();
            let mut peer = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = peer.next().await.unwrap().unwrap();
            peer.send(Message::Text(json!({"type": "ready"}).to_string().into()))
                .await
                .unwrap();
            updater.set_token("token-2".into());
            let refresh_msg = peer.next().await.unwrap().unwrap();
            let refresh_ev: RealtimeEvent =
                serde_json::from_str(refresh_msg.to_text().unwrap()).unwrap();
            assert_eq!(refresh_ev.kind, "auth.refresh");
            peer.send(Message::Close(Some(CloseFrame {
                code: CloseCode::Policy,
                reason: "session revoked".into(),
            })))
            .await
            .unwrap();
            let res = worker.await.unwrap();
            assert!(
                matches!(res, Err(Error::Network)),
                "rotated session close before auth.refreshed must reconnect: {res:?}"
            );

            // 2. Server replies with non-unauthorized error to auth.refresh
            //    (e.g. backend does not implement auth.refresh) -> Error::Network.
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let mut client =
                Client::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
            client.set_token("token-1".into());
            let mut updater = client.clone();
            let (_target2, desired2) = watch::channel(None);
            let worker =
                tokio::spawn(async move { client.subscribe_channels(desired2, |_| {}).await });

            let (stream, _) = listener.accept().await.unwrap();
            let mut peer = tokio_tungstenite::accept_async(stream).await.unwrap();
            let _ = peer.next().await.unwrap().unwrap();
            peer.send(Message::Text(json!({"type": "ready"}).to_string().into()))
                .await
                .unwrap();
            updater.set_token("token-2".into());
            let refresh_msg = peer.next().await.unwrap().unwrap();
            let refresh_ev: RealtimeEvent =
                serde_json::from_str(refresh_msg.to_text().unwrap()).unwrap();
            peer.send(Message::Text(
                json!({
                    "type": "error",
                    "request_id": refresh_ev.request_id,
                    "data": {"code": "bad_request", "message": "unknown event"}
                })
                .to_string()
                .into(),
            ))
            .await
            .unwrap();
            let res = worker.await.unwrap();
            assert!(
                matches!(res, Err(Error::Network)),
                "unsupported auth.refresh must reconnect cleanly: {res:?}"
            );
        })
        .await
        .unwrap();
    });
}
