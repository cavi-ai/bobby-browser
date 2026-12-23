use std::time::Duration;

use firefox_companion::bidi::BidiClient;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::mpsc,
};
use tokio_tungstenite::{accept_async, tungstenite::Message, WebSocketStream};
use types::{ErrorCode, ErrorLayer};
use url::Url;

type ServerSocket = WebSocketStream<TcpStream>;

async fn server_socket(listener: TcpListener) -> ServerSocket {
    let (stream, _) = listener.accept().await.expect("accept connection");
    accept_async(stream).await.expect("accept websocket")
}

async fn next_server_socket(listener: &TcpListener) -> ServerSocket {
    let (stream, _) = listener.accept().await.expect("accept connection");
    accept_async(stream).await.expect("accept websocket")
}

async fn recv_json(socket: &mut ServerSocket) -> Value {
    let message = socket
        .next()
        .await
        .expect("websocket message")
        .expect("valid websocket message");
    serde_json::from_str(message.to_text().expect("text message")).expect("json message")
}

async fn send_json(socket: &mut ServerSocket, value: Value) {
    socket
        .send(Message::Text(value.to_string().into()))
        .await
        .expect("send websocket message");
}

async fn listener_url() -> (TcpListener, Url) {
    let listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind scripted server");
    let url = Url::parse(&format!("ws://{}", listener.local_addr().unwrap())).unwrap();
    (listener, url)
}

#[tokio::test]
async fn session_connection_negotiates_a_bidi_session_before_use() {
    let (listener, url) = listener_url().await;
    let server = tokio::spawn(async move {
        let mut socket = server_socket(listener).await;
        let command = recv_json(&mut socket).await;
        assert_eq!(command["method"], "session.new");
        assert_eq!(
            command["params"],
            json!({"capabilities": {"alwaysMatch": {}}})
        );
        send_json(
            &mut socket,
            json!({"id": command["id"], "type": "success", "result": {"sessionId": "session-1", "capabilities": {}}}),
        )
        .await;
    });

    BidiClient::connect_session(url, Duration::from_secs(1))
        .await
        .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn ending_session_releases_the_single_session_slot_before_handoff() {
    let (listener, url) = listener_url().await;
    let server = tokio::spawn(async move {
        let mut first = next_server_socket(&listener).await;
        let session_new = recv_json(&mut first).await;
        assert_eq!(session_new["method"], "session.new");
        send_json(
            &mut first,
            json!({"id": session_new["id"], "type": "success", "result": {"sessionId": "installer", "capabilities": {}}}),
        )
        .await;

        let session_end = recv_json(&mut first).await;
        assert_eq!(session_end["method"], "session.end");
        assert_eq!(session_end["params"], json!({}));
        send_json(
            &mut first,
            json!({"id": session_end["id"], "type": "success", "result": {}}),
        )
        .await;
        drop(first);

        let mut second = next_server_socket(&listener).await;
        let handoff = recv_json(&mut second).await;
        assert_eq!(handoff["method"], "session.new");
        send_json(
            &mut second,
            json!({"id": handoff["id"], "type": "success", "result": {"sessionId": "runtime", "capabilities": {}}}),
        )
        .await;
    });

    let installer = BidiClient::connect_session(url.clone(), Duration::from_secs(1))
        .await
        .unwrap();
    installer.end_session().await.unwrap();

    BidiClient::connect_session(url, Duration::from_secs(1))
        .await
        .unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn session_connection_does_not_reuse_a_sessionless_socket_when_the_slot_is_taken() {
    let (listener, url) = listener_url().await;
    let server = tokio::spawn(async move {
        let mut first = next_server_socket(&listener).await;
        let session_new = recv_json(&mut first).await;
        assert_eq!(session_new["method"], "session.new");
        send_json(
            &mut first,
            json!({
                "id": session_new["id"],
                "type": "error",
                "error": "session not created",
                "message": "Maximum number of active sessions"
            }),
        )
        .await;
        drop(first);
    });

    let error = match BidiClient::connect_session(url, Duration::from_secs(1)).await {
        Err(error) => error,
        Ok(_) => panic!("a sessionless /session socket cannot own Firefox's leaked BiDi session"),
    };
    assert_eq!(error.code, ErrorCode::BrowserLaunchFailed);
    assert!(
        error
            .message
            .to_ascii_lowercase()
            .contains("maximum number of active sessions"),
        "{}",
        error.message
    );
    server.await.unwrap();
}

#[tokio::test]
async fn session_status_reports_when_remote_agent_already_holds_the_slot() {
    let (listener, url) = listener_url().await;
    let server = tokio::spawn(async move {
        let mut socket = server_socket(listener).await;
        let status = recv_json(&mut socket).await;
        assert_eq!(status["method"], "session.status");
        send_json(
            &mut socket,
            json!({
                "id": status["id"],
                "type": "success",
                "result": {"ready": false, "message": "Session already started"}
            }),
        )
        .await;
    });

    assert!(
        firefox_companion::bidi::session_slot_occupied(url, Duration::from_secs(1))
            .await
            .unwrap()
    );
    server.await.unwrap();
}

#[tokio::test]
async fn request_ids_are_monotonic_and_out_of_order_responses_stay_correlated() {
    let (listener, url) = listener_url().await;
    let server = tokio::spawn(async move {
        let mut socket = server_socket(listener).await;
        let first = recv_json(&mut socket).await;
        let second = recv_json(&mut socket).await;
        let first_id = first["id"].as_u64().unwrap();
        let second_id = second["id"].as_u64().unwrap();
        assert!(second_id > first_id);
        assert_eq!(first["method"], "first.command");
        assert_eq!(second["method"], "second.command");

        send_json(
            &mut socket,
            json!({"id": second_id, "type": "success", "result": {"name": "second"}}),
        )
        .await;
        send_json(
            &mut socket,
            json!({"id": first_id, "type": "success", "result": {"name": "first"}}),
        )
        .await;
    });

    let client = BidiClient::connect(url, Duration::from_secs(1))
        .await
        .unwrap();
    let first_client = client.clone();
    let first = tokio::spawn(async move {
        first_client
            .send("first.command", json!({"position": 1}))
            .await
    });
    tokio::task::yield_now().await;
    let second =
        tokio::spawn(async move { client.send("second.command", json!({"position": 2})).await });

    assert_eq!(first.await.unwrap().unwrap(), json!({"name": "first"}));
    assert_eq!(second.await.unwrap().unwrap(), json!({"name": "second"}));
    server.await.unwrap();
}

#[tokio::test]
async fn events_are_delivered_independently_of_command_responses() {
    let (listener, url) = listener_url().await;
    let server = tokio::spawn(async move {
        let mut socket = server_socket(listener).await;
        let command = recv_json(&mut socket).await;
        send_json(
            &mut socket,
            json!({"type": "event", "method": "log.entryAdded", "params": {"text": "ready"}}),
        )
        .await;
        send_json(
            &mut socket,
            json!({"id": command["id"], "type": "success", "result": {"ok": true}}),
        )
        .await;
    });

    let client = BidiClient::connect(url, Duration::from_secs(1))
        .await
        .unwrap();
    let mut events = client.subscribe_events();
    let response = client.send("session.status", json!({})).await.unwrap();
    let event = events.recv().await.unwrap();

    assert_eq!(response, json!({"ok": true}));
    assert_eq!(event.method, "log.entryAdded");
    assert_eq!(event.params, json!({"text": "ready"}));
    server.await.unwrap();
}

/// Accepts a client's session socket, then drops it so the client loses
/// its connection; returns the listener for the reconnect.
async fn accept_then_drop(listener: TcpListener) -> TcpListener {
    let mut first = next_server_socket(&listener).await;
    let session_new = recv_json(&mut first).await;
    send_json(
        &mut first,
        json!({"id": session_new["id"], "type": "success", "result": {"sessionId": "first"}}),
    )
    .await;
    drop(first);
    listener
}

async fn wait_until_dead(client: &BidiClient) {
    tokio::time::timeout(Duration::from_secs(2), async {
        while client.is_alive() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the client notices the dropped connection");
}

#[tokio::test]
async fn a_reconnect_starts_a_new_session() {
    let (listener, url) = listener_url().await;
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let listener = accept_then_drop(listener).await;
        dropped_tx.send(()).unwrap();
        let mut second = next_server_socket(&listener).await;
        let session_new = recv_json(&mut second).await;
        assert_eq!(session_new["method"], "session.new");
        send_json(
            &mut second,
            json!({"id": session_new["id"], "type": "success", "result": {"sessionId": "second"}}),
        )
        .await;
        let status = recv_json(&mut second).await;
        send_json(
            &mut second,
            json!({"id": status["id"], "type": "success", "result": {"ready": true}}),
        )
        .await;
    });

    let client = BidiClient::connect_session(url, Duration::from_secs(1))
        .await
        .unwrap();
    dropped_rx.await.unwrap();
    wait_until_dead(&client).await;
    client.reconnect_live().await.unwrap();
    assert!(client.is_alive());
    let status = client.send("session.status", json!({})).await.unwrap();
    assert_eq!(status, json!({"ready": true}));
    server.await.unwrap();
}

#[tokio::test]
async fn a_reconnect_to_a_taken_session_slot_leaves_the_client_dead() {
    let (listener, url) = listener_url().await;
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let listener = accept_then_drop(listener).await;
        dropped_tx.send(()).unwrap();
        let mut second = next_server_socket(&listener).await;
        let session_new = recv_json(&mut second).await;
        send_json(
            &mut second,
            json!({
                "id": session_new["id"],
                "type": "error",
                "error": "session not created",
                "message": "Maximum number of active sessions"
            }),
        )
        .await;
    });

    let client = BidiClient::connect_session(url, Duration::from_secs(1))
        .await
        .unwrap();
    dropped_rx.await.unwrap();
    wait_until_dead(&client).await;
    let error = client.reconnect_live().await.unwrap_err();
    assert_eq!(error.code, ErrorCode::BrowserLaunchFailed);
    assert!(error.retryable);
    assert!(
        !client.is_alive(),
        "a sessionless socket kept the client alive"
    );
    server.await.unwrap();
}

#[tokio::test]
async fn only_an_owner_close_blocks_a_reconnect_whatever_the_peer_says() {
    let (listener, url) = listener_url().await;
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
    let (rejected_tx, rejected_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let listener = accept_then_drop(listener).await;
        dropped_tx.send(()).unwrap();
        let mut second = next_server_socket(&listener).await;
        let session_new = recv_json(&mut second).await;
        send_json(
            &mut second,
            json!({
                "id": session_new["id"],
                "type": "error",
                "error": "unknown error",
                "message": "previous client closed"
            }),
        )
        .await;
        while let Some(Ok(_)) = second.next().await {}
        rejected_tx.send(()).unwrap();
        let mut third = next_server_socket(&listener).await;
        let session_new = recv_json(&mut third).await;
        send_json(
            &mut third,
            json!({"id": session_new["id"], "type": "success", "result": {"sessionId": "third"}}),
        )
        .await;
        while let Some(Ok(_)) = third.next().await {}
    });

    let client = BidiClient::connect_session(url, Duration::from_secs(1))
        .await
        .unwrap();
    dropped_rx.await.unwrap();
    wait_until_dead(&client).await;
    let rejected = client.reconnect_live().await.unwrap_err();
    assert_eq!(
        rejected.message,
        "Firefox BiDi unknown error: previous client closed"
    );
    rejected_rx.await.unwrap();

    client
        .reconnect_live()
        .await
        .expect("the peer accepts the session again");
    assert!(client.is_alive());

    client.close().await.unwrap();
    let refused = client.reconnect_live().await.unwrap_err();
    assert_eq!(refused.code, ErrorCode::BrowserCommandFailed);
    assert_eq!(refused.message, "Firefox BiDi client closed");
    assert!(refused.retryable);
    server.await.unwrap();
}

#[tokio::test]
async fn an_owner_close_after_a_lost_connection_blocks_a_reconnect() {
    let (listener, url) = listener_url().await;
    let (dropped_tx, dropped_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let listener = accept_then_drop(listener).await;
        dropped_tx.send(()).unwrap();
        let mut second = next_server_socket(&listener).await;
        let session_new = recv_json(&mut second).await;
        send_json(
            &mut second,
            json!({"id": session_new["id"], "type": "success", "result": {"sessionId": "second"}}),
        )
        .await;
        while let Some(Ok(_)) = second.next().await {}
    });

    let client = BidiClient::connect_session(url, Duration::from_secs(1))
        .await
        .unwrap();
    dropped_rx.await.unwrap();
    wait_until_dead(&client).await;
    let _ = client.close().await;

    let refused = client
        .reconnect_live()
        .await
        .expect_err("a client its owner closed reconnected");
    assert_eq!(refused.message, "Firefox BiDi client closed");
    assert!(!client.is_alive());
    server.abort();
}

#[tokio::test]
async fn an_owner_close_during_a_reconnect_handshake_keeps_the_client_closed() {
    let (listener, url) = listener_url().await;
    let initial = tokio::spawn(accept_then_drop(listener));
    let timeout = Duration::from_secs(2);
    let client = BidiClient::connect_session(url, timeout).await.unwrap();
    let listener = initial.await.unwrap();
    wait_until_dead(&client).await;

    let reconnecting = client.clone();
    let reconnect = tokio::spawn(async move { reconnecting.reconnect_live().await });
    let (stream, _) = tokio::time::timeout(timeout, listener.accept())
        .await
        .expect("reconnect reached the listener")
        .unwrap();
    // Leave the reconnect paused in the handshake until the owner closes.
    let _ = client.close().await;
    let _socket = accept_async(stream).await.unwrap();

    let refused = reconnect.await.unwrap().unwrap_err();
    assert_eq!(refused.message, "Firefox BiDi client closed");
    assert!(!client.is_alive());
}

#[tokio::test]
async fn a_response_deadline_fails_only_that_command() {
    let (listener, url) = listener_url().await;
    let (checked_tx, checked_rx) = tokio::sync::oneshot::channel::<()>();
    let server = tokio::spawn(async move {
        let mut socket = server_socket(listener).await;
        let hung = recv_json(&mut socket).await;
        assert_eq!(hung["method"], "never.respond");
        let next = recv_json(&mut socket).await;
        assert_eq!(next["method"], "session.status");
        send_json(
            &mut socket,
            json!({"id": hung["id"], "type": "success", "result": {"late": true}}),
        )
        .await;
        send_json(
            &mut socket,
            json!({"id": next["id"], "type": "success", "result": {"ready": true}}),
        )
        .await;
        let last = recv_json(&mut socket).await;
        send_json(
            &mut socket,
            json!({"id": last["id"], "type": "success", "result": {"ready": true}}),
        )
        .await;
        // Hold the socket open until the client has checked it is still alive.
        let _ = checked_rx.await;
    });

    let client = BidiClient::connect(url, Duration::from_millis(200))
        .await
        .unwrap();
    let error = client.send("never.respond", json!({})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::DeadlineExceeded);
    assert_eq!(error.layer, ErrorLayer::Driver);
    assert!(error.retryable);
    assert_eq!(
        error.message,
        "Firefox BiDi never.respond response deadline exceeded"
    );
    assert!(client.is_alive(), "a missed deadline closed the connection");

    let next = client.send("session.status", json!({})).await.unwrap();
    assert_eq!(next, json!({"ready": true}));
    let last = client.send("session.status", json!({})).await.unwrap();
    assert_eq!(last, json!({"ready": true}));
    assert!(client.is_alive(), "a late reply closed the connection");
    checked_tx.send(()).unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn unknown_response_id_rejects_the_pending_command() {
    let (listener, url) = listener_url().await;
    let server = tokio::spawn(async move {
        let mut socket = server_socket(listener).await;
        let command = recv_json(&mut socket).await;
        let unknown = command["id"].as_u64().unwrap() + 100;
        send_json(
            &mut socket,
            json!({"id": unknown, "type": "success", "result": {}}),
        )
        .await;
    });

    let client = BidiClient::connect(url, Duration::from_secs(1))
        .await
        .unwrap();
    let error = client.send("session.status", json!({})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::BrowserCommandFailed);
    assert_eq!(error.layer, ErrorLayer::Driver);
    assert!(!error.retryable);
    server.await.unwrap();
}

#[tokio::test]
async fn disconnect_fails_pending_commands_as_retryable_driver_errors() {
    let (listener, url) = listener_url().await;
    let server = tokio::spawn(async move {
        let mut socket = server_socket(listener).await;
        let _ = recv_json(&mut socket).await;
        socket.close(None).await.unwrap();
    });

    let client = BidiClient::connect(url, Duration::from_secs(1))
        .await
        .unwrap();
    let error = client.send("session.status", json!({})).await.unwrap_err();
    assert_eq!(error.code, ErrorCode::BrowserCommandFailed);
    assert_eq!(error.layer, ErrorLayer::Driver);
    assert!(error.retryable);
    server.await.unwrap();
}

async fn malformed_message_error(message: Value) -> types::CommandError {
    let (listener, url) = listener_url().await;
    let server = tokio::spawn(async move {
        let mut socket = server_socket(listener).await;
        let command = recv_json(&mut socket).await;
        let mut message = message;
        if message.get("id") == Some(&Value::String("request".into())) {
            message["id"] = command["id"].clone();
        }
        send_json(&mut socket, message).await;
    });
    let client = BidiClient::connect(url, Duration::from_secs(1))
        .await
        .unwrap();
    let error = client.send("session.status", json!({})).await.unwrap_err();
    server.await.unwrap();
    error
}

#[tokio::test]
async fn malformed_response_and_event_envelopes_fail_the_transport() {
    let malformed = [
        json!({"id": "request", "result": {}}),
        json!({"id": "request", "type": "event", "result": {}}),
        json!({"id": "request", "type": "success"}),
        json!({"id": "request", "type": "success", "result": null}),
        json!({"id": "request", "type": "success", "result": "not-a-map"}),
        json!({"id": "request", "type": "success", "result": []}),
        json!({"id": "not-a-number", "type": "success", "result": {}}),
        json!({"method": "log.entryAdded", "params": {}}),
        json!({"type": "event", "method": "log.entryAdded"}),
        json!({"type": "event", "method": 7, "params": {}}),
        json!({"type": "event", "method": "log.entryAdded", "params": null}),
        json!({"type": "event", "method": "log.entryAdded", "params": "not-a-map"}),
        json!({"type": "event", "method": "log.entryAdded", "params": []}),
    ];

    for message in malformed {
        let error = malformed_message_error(message).await;
        assert_eq!(error.code, ErrorCode::BrowserCommandFailed);
        assert_eq!(error.layer, ErrorLayer::Driver);
        assert!(!error.retryable);
    }
}

#[tokio::test]
async fn repeated_aborted_sends_release_capacity_and_consume_late_responses() {
    const ABORTED: usize = 257;
    let (listener, url) = listener_url().await;
    let (seen_tx, mut seen_rx) = mpsc::unbounded_channel();
    let server = tokio::spawn(async move {
        let mut socket = server_socket(listener).await;
        let mut withheld = Vec::with_capacity(ABORTED);
        for _ in 0..ABORTED {
            let command = recv_json(&mut socket).await;
            let id = command["id"].as_u64().unwrap();
            seen_tx.send(id).unwrap();
            withheld.push(id);
        }
        send_json(
            &mut socket,
            json!({"id": withheld[0], "type": "success", "result": {"late": true}}),
        )
        .await;
        let live = recv_json(&mut socket).await;
        send_json(
            &mut socket,
            json!({"id": live["id"], "type": "success", "result": {"alive": true}}),
        )
        .await;
    });

    let client = BidiClient::connect(url, Duration::from_secs(2))
        .await
        .unwrap();
    for index in 0..ABORTED {
        let sender = client.clone();
        let task = tokio::spawn(async move {
            sender
                .send("aborted.command", json!({"index": index}))
                .await
        });
        let _id = seen_rx.recv().await.unwrap();
        task.abort();
        let _ = task.await;
        tokio::task::yield_now().await;
    }

    assert_eq!(
        client.send("live.command", json!({})).await.unwrap(),
        json!({"alive": true})
    );
    server.await.unwrap();
}

#[tokio::test]
async fn close_preempts_queued_effect_commands_and_is_idempotent() {
    let (listener, url) = listener_url().await;
    let server = tokio::spawn(async move {
        let mut socket = server_socket(listener).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
        let mut effects = Vec::new();
        loop {
            match tokio::time::timeout(Duration::from_secs(2), socket.next()).await {
                Ok(Some(Ok(Message::Text(text)))) => {
                    if let Ok(value) = serde_json::from_str::<Value>(text.as_str()) {
                        if value["method"]
                            .as_str()
                            .is_some_and(|method| method.starts_with("effect."))
                        {
                            effects.push(value);
                        }
                    }
                }
                Ok(Some(Ok(Message::Close(_)))) | Ok(None) | Err(_) => break,
                Ok(Some(Ok(_))) => {}
                Ok(Some(Err(_))) => break,
            }
        }
        effects
    });

    let client = BidiClient::connect(url, Duration::from_secs(3))
        .await
        .unwrap();
    let blocker_client = client.clone();
    let blocker = tokio::spawn(async move {
        blocker_client
            .send(
                "blocker.command",
                json!({"padding": "x".repeat(8 * 1024 * 1024)}),
            )
            .await
    });
    tokio::task::yield_now().await;
    let queued = (0..8)
        .map(|index| {
            let sender = client.clone();
            tokio::spawn(async move { sender.send(&format!("effect.{index}"), json!({})).await })
        })
        .collect::<Vec<_>>();
    tokio::task::yield_now().await;

    let _ = client.close().await;
    let _ = client.close().await;
    blocker.abort();
    for task in queued {
        task.abort();
    }

    assert!(server.await.unwrap().is_empty());
}
