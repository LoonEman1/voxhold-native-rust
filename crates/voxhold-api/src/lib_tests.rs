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
