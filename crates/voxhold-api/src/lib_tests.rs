use super::*;

#[test]
fn parses_the_channel_forward_response_from_the_community_endpoint() {
    let message: Message = serde_json::from_value(serde_json::json!({
        "ID": 8, "ChannelID": 2, "Content": "body",
        "Author": {"user_id": 5, "username": "tester"},
        "Forward": {"author": {"user_id": 7, "username": "source"}, "created_at": 1},
        "Attachments": null, "Reactions": null, "Revision": 3
    }))
    .unwrap();
    assert_eq!(
        (message.id, message.channel_id, message.revision),
        (8, 2, 3)
    );
    assert_eq!(message.content, "body");
    assert_eq!(message.author.user_id, 5);
    assert_eq!(message.forward.unwrap().author.user_id, 7);
    assert!(message.attachments.is_empty());
}

#[test]
fn changing_channels_reuses_the_authenticated_socket() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            tokio::time::timeout(Duration::from_secs(5), async {
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
                let mut client =
                    Client::new(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
                client.set_token("fixture".into());
                let first = ChannelSubscription {
                    server_id: 1,
                    channel_id: 10,
                    generation: 1,
                };
                let second = ChannelSubscription {
                    server_id: 1,
                    channel_id: 11,
                    generation: 2,
                };
                let (target, desired) = tokio::sync::watch::channel(Some(first));
                let (events, mut received) = tokio::sync::mpsc::unbounded_channel();
                let mut worker = tokio::spawn(async move {
                    client
                        .subscribe_channels(desired, |event| {
                            let _ = events.send(event);
                        })
                        .await
                });
                let (connection, _) = tokio::select! {
                    connection = listener.accept() => connection.unwrap(),
                    result = &mut worker => panic!("WebSocket client stopped before connecting: {result:?}"),
                };
                let mut peer = tokio_tungstenite::accept_async(connection).await.unwrap();
                async fn next(
                    peer: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
                ) -> RealtimeEvent {
                    let message = peer.next().await.unwrap().unwrap();
                    serde_json::from_str(message.to_text().unwrap()).unwrap()
                }
                async fn send(
                    peer: &mut tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
                    event: Value,
                ) {
                    peer.send(tokio_tungstenite::tungstenite::Message::Text(
                        event.to_string().into(),
                    ))
                    .await
                    .unwrap();
                }
                assert_eq!(next(&mut peer).await.kind, "auth");
                send(&mut peer, json!({"type":"ready"})).await;
                let subscribe = next(&mut peer).await;
                assert_eq!(subscribe.kind, "channel.subscribe");
                assert_eq!(subscribe.data, first.payload());

                target.send(Some(second)).unwrap();
                let unsubscribe = next(&mut peer).await;
                assert_eq!(unsubscribe.kind, "channel.unsubscribe");
                assert_eq!(unsubscribe.data, first.payload());
                let subscribe = next(&mut peer).await;
                assert_eq!(subscribe.kind, "channel.subscribe");
                assert_eq!(subscribe.data, second.payload());

                send(
                    &mut peer,
                    json!({"type":"error","request_id":first.request_id(),"data":{"code":"forbidden"}}),
                )
                .await;
                send(
                    &mut peer,
                    json!({"type":"error","request_id":second.request_id(),"data":{"code":"forbidden"}}),
                )
                .await;
                assert_eq!(received.recv().await.unwrap().kind, "ready");
                assert_eq!(received.recv().await.unwrap().kind, "error");
                let denied = received.recv().await.unwrap();
                assert_eq!(denied.kind, "native.subscription_forbidden");
                assert_eq!(denied.data["channel_id"], 11);
                assert_eq!(denied.data["generation"], 2);

                target.send(None).unwrap();
                assert_eq!(next(&mut peer).await.kind, "channel.unsubscribe");
                send(
                    &mut peer,
                    json!({"type":"presence.updated","data":{"user_id":4,"status":"online"}}),
                )
                .await;
                assert_eq!(received.recv().await.unwrap().kind, "presence.updated");
                drop(target);
                worker.await.unwrap().unwrap();
            })
            .await
            .unwrap();
        });
}

#[test]
fn origin_security() {
    for bad in [
        "http://example.com",
        "https://example.com/path",
        "https://u:p@example.com",
        "https://example.com/?token=x",
        "https://example.com/#x",
        "http://localhost.evil.test",
    ] {
        assert!(Client::new(bad).is_err(), "{bad}");
    }
    for good in [
        "https://example.com",
        "http://localhost:8080",
        "http://127.0.0.1:8080",
        "http://[::1]:8080",
    ] {
        assert!(Client::new(good).is_ok(), "{good}");
    }
}

#[test]
fn path_security() {
    let c = Client::new("https://example.com").unwrap();
    assert!(c.url("//evil.test/x").is_err());
    assert!(c.url("https://evil.test").is_err());
    assert_eq!(c.url("/api/v1/ws").unwrap().host_str(), Some("example.com"));
}

#[test]
fn canonicalize_origin_validates_and_normalizes_without_http_client() {
    assert_eq!(
        canonicalize_origin("  https://example.com:443/ ").unwrap(),
        "https://example.com"
    );
    assert_eq!(
        canonicalize_origin("http://127.0.0.1:8080/").unwrap(),
        "http://127.0.0.1:8080"
    );
    assert!(canonicalize_origin("http://example.com").is_err());
    assert!(canonicalize_origin("https://example.com/path").is_err());
}

#[test]
fn retry_after_is_not_wiped_by_concurrent_404_and_delete_account_attaches_per_error() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                for idx in 0..3 {
                    let (mut stream, _) = listener.accept().await.unwrap();
                    let mut buf = [0u8; 1024];
                    let _ = stream.read(&mut buf).await;
                    let resp = match idx {
                        0 => "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 42\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                        1 => "HTTP/1.1 404 Not Found\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                        _ => "HTTP/1.1 429 Too Many Requests\r\nRetry-After: 17\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    };
                    stream.write_all(resp.as_bytes()).await.unwrap();
                }
            });
            let client = Client::new(&base).unwrap();
            assert!(matches!(client.servers().await, Err(Error::Http(429))));
            // Unrelated 404 (e.g. missing avatar) must not clear the 429 Retry-After.
            assert!(matches!(client.servers().await, Err(Error::Http(404))));
            assert_eq!(client.take_retry_after(), Some(42));

            // delete_account attaches Retry-After directly to the returned Error.
            let err = client.delete_account("pw").await.unwrap_err();
            assert_eq!(err.status(), Some(429));
            assert_eq!(err.retry_after(), Some(17));
            server.await.unwrap();
        });
}

#[test]
fn content_length_above_max_is_rejected_upfront() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = [0u8; 1024];
                let _ = stream.read(&mut buf).await;
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    (5usize << 20)
                );
                let _ = stream.write_all(resp.as_bytes()).await;
            });
            let client = Client::new(&base).unwrap();
            let err = client.servers().await.unwrap_err();
            assert!(matches!(err, Error::InvalidResponse(_)));
            server.await.unwrap();
        });
}

#[test]
fn upload_attachment_file_streams_without_blocking_tokio_worker() {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let dir = std::env::temp_dir().join(format!(
                "voxhold-api-upload-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let path = dir.join("payload.bin");
            let payload = vec![b'x'; 128 * 1024 + 17];
            std::fs::write(&path, &payload).unwrap();
            let file = std::fs::File::open(&path).unwrap();
            let size = payload.len() as u64;
            let id = "a".repeat(32);
            let id_resp = id.clone();

            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let base = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move {
                let (mut stream, _) = listener.accept().await.unwrap();
                let mut buf = Vec::new();
                let mut tmp = [0u8; 4096];
                let header_end = loop {
                    let n = stream.read(&mut tmp).await.unwrap();
                    assert!(n > 0);
                    buf.extend_from_slice(&tmp[..n]);
                    if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
                        break pos + 4;
                    }
                };
                let mut body = buf[header_end..].to_vec();
                while body.len() < size as usize {
                    let n = stream.read(&mut tmp).await.unwrap();
                    if n == 0 {
                        break;
                    }
                    body.extend_from_slice(&tmp[..n]);
                }
                assert_eq!(body.len(), size as usize);
                let json = format!(
                    "{{\"id\":\"{id_resp}\",\"filename\":\"payload.bin\",\"mime_type\":\"application/octet-stream\",\"size\":{size}}}"
                );
                let resp = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    json.len(),
                    json
                );
                stream.write_all(resp.as_bytes()).await.unwrap();
            });
            let client = Client::new(&base).unwrap();
            let uploaded = client
                .upload_attachment_file("channels", 7, &id, "payload.bin", file, size)
                .await
                .unwrap();
            assert_eq!(uploaded.id, id);
            server.await.unwrap();
            let _ = std::fs::remove_dir_all(&dir);
        });
}
