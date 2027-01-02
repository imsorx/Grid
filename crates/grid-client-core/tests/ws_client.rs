use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::response::IntoResponse;
use axum::routing::get;
use axum::Router;
use axum_server::tls_rustls::RustlsConfig;
use futures_util::StreamExt;
use grid_client_core::error::ClientError;
use grid_client_core::net::tls::{cert_sha256_fingerprint, TlsTrustPolicy};
use grid_client_core::net::ws::{spawn_ws_loop, WsEvent};
use grid_proto::{
    ChannelId, ClientFrame, EncryptionMode, MessageDto, MessageId, ServerEnvelope, ServerFrame,
    SessionId, UserId, WS_PROTOCOL_VERSION,
};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use time::OffsetDateTime;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, Notify};
use url::Url;

async fn spawn_tls_ws_server(app: Router) -> (Url, String) {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert_der = certified.cert.der().to_vec();
    let fp = cert_sha256_fingerprint(&cert_der);
    let cert_pem = certified.cert.pem().into_bytes();
    let key_pem = certified.key_pair.serialize_pem().into_bytes();

    let tls_config = RustlsConfig::from_pem(cert_pem, key_pem).await.unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let actual_addr: SocketAddr = listener.local_addr().unwrap();
    let std_listener = listener.into_std().unwrap();

    tokio::spawn(async move {
        axum_server::from_tcp_rustls(std_listener, tls_config)
            .serve(app.into_make_service())
            .await
            .unwrap();
    });

    let url = Url::parse(&format!("https://localhost:{}", actual_addr.port())).unwrap();
    (url, fp)
}

fn sample_message(channel_id: ChannelId) -> MessageDto {
    MessageDto {
        id: MessageId::new(),
        channel_id,
        author_id: UserId::new(),
        thread_root_id: None,
        reply_to_id: None,
        encryption: EncryptionMode::None,
        body: Some("hello from server".to_string()),
        ciphertext: None,
        encryption_meta: None,
        client_nonce: Some("n1".to_string()),
        reactions: vec![],
        mentions: vec![],
        attachment_ids: vec![],
        reply_count: 0,
        pinned_at: None,
        pinned_by: None,
        edited_at: None,
        deleted_at: None,
        deleted_by: None,
        created_at: OffsetDateTime::UNIX_EPOCH,
    }
}

async fn recv_event_timeout(rx: &mut mpsc::Receiver<WsEvent>) -> WsEvent {
    tokio::time::timeout(Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for WsEvent")
        .expect("WsEvent channel closed unexpectedly")
}

#[tokio::test]
async fn ws_sends_hello_and_resumes_with_last_seq_after_disconnect() {
    #[derive(Clone)]
    struct MockWsState {
        conn_count: Arc<AtomicUsize>,
        hellos_tx: mpsc::UnboundedSender<ClientFrame>,
        drop_first_conn: Arc<Notify>,
        user_id: UserId,
        session_id: SessionId,
        channel_id: ChannelId,
    }

    async fn ws_handler(
        State(state): State<MockWsState>,
        ws: WebSocketUpgrade,
    ) -> impl IntoResponse {
        ws.on_upgrade(move |socket| handle_conn(socket, state))
    }

    async fn handle_conn(mut socket: WebSocket, state: MockWsState) {
        let conn_idx = state.conn_count.fetch_add(1, Ordering::SeqCst);

        let hello_msg = socket.recv().await.unwrap().unwrap();
        let Message::Text(hello_text) = hello_msg else {
            panic!("expected text Hello frame");
        };
        let hello: ClientFrame = serde_json::from_str(&hello_text).unwrap();
        state.hellos_tx.send(hello).unwrap();

        let ready = ServerEnvelope::new(
            None,
            ServerFrame::Ready {
                user_id: state.user_id,
                session_id: state.session_id,
                current_seq: 10,
            },
        );
        socket
            .send(Message::Text(serde_json::to_string(&ready).unwrap().into()))
            .await
            .unwrap();

        if conn_idx == 0 {
            let created = ServerEnvelope::new(
                Some(10),
                ServerFrame::MessageCreated {
                    message: sample_message(state.channel_id),
                },
            );
            socket
                .send(Message::Text(serde_json::to_string(&created).unwrap().into()))
                .await
                .unwrap();

            // Wait until the client has observed seq 10, then drop the socket abruptly.
            state.drop_first_conn.notified().await;
            drop(socket);
        } else {
            // Keep second connection alive until client closes or drops.
            while let Some(Ok(_)) = socket.recv().await {}
        }
    }

    let (hellos_tx, mut hellos_rx) = mpsc::unbounded_channel();
    let drop_first_conn = Arc::new(Notify::new());
    let user_id = UserId::new();
    let session_id = SessionId::new();

    let state = MockWsState {
        conn_count: Arc::new(AtomicUsize::new(0)),
        hellos_tx,
        drop_first_conn: Arc::clone(&drop_first_conn),
        user_id,
        session_id,
        channel_id: ChannelId::new(),
    };

    let app = Router::new()
        .route("/api/v1/ws", get(ws_handler))
        .with_state(state);

    let (base_url, fp) = spawn_tls_ws_server(app).await;
    let (handle, mut events_rx) = spawn_ws_loop(
        base_url,
        TlsTrustPolicy::PinnedSha256(fp),
        "access-tok-1",
        None,
    )
    .unwrap();

    let first_hello = tokio::time::timeout(Duration::from_secs(5), hellos_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        first_hello,
        ClientFrame::Hello {
            version: WS_PROTOCOL_VERSION,
            access_token: "access-tok-1".to_string(),
            last_seq: None,
        }
    );

    assert_eq!(
        recv_event_timeout(&mut events_rx).await,
        WsEvent::Connected {
            user_id,
            session_id,
            current_seq: 10,
        }
    );

    match recv_event_timeout(&mut events_rx).await {
        WsEvent::Frame(ServerFrame::MessageCreated { .. }) => {}
        other => panic!("expected MessageCreated frame, got {other:?}"),
    }

    // Trigger abrupt server socket drop.
    drop_first_conn.notify_one();

    match recv_event_timeout(&mut events_rx).await {
        WsEvent::Disconnected { .. } => {}
        other => panic!("expected Disconnected event, got {other:?}"),
    }

    let second_hello = tokio::time::timeout(Duration::from_secs(5), hellos_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        second_hello,
        ClientFrame::Hello {
            version: WS_PROTOCOL_VERSION,
            access_token: "access-tok-1".to_string(),
            last_seq: Some(10),
        }
    );

    assert_eq!(
        recv_event_timeout(&mut events_rx).await,
        WsEvent::Connected {
            user_id,
            session_id,
            current_seq: 10,
        }
    );

    handle.shutdown();
}

#[tokio::test]
async fn ws_emits_resync_required_and_forwards_outgoing_commands() {
    #[derive(Clone)]
    struct MockWsState {
        frames_tx: mpsc::UnboundedSender<ClientFrame>,
        user_id: UserId,
        session_id: SessionId,
    }

    async fn ws_handler(
        State(state): State<MockWsState>,
        ws: WebSocketUpgrade,
    ) -> impl IntoResponse {
        ws.on_upgrade(move |socket| handle_conn(socket, state))
    }

    async fn handle_conn(mut socket: WebSocket, state: MockWsState) {
        let _hello = socket.recv().await.unwrap().unwrap();

        let ready = ServerEnvelope::new(
            None,
            ServerFrame::Ready {
                user_id: state.user_id,
                session_id: state.session_id,
                current_seq: 100,
            },
        );
        socket
            .send(Message::Text(serde_json::to_string(&ready).unwrap().into()))
            .await
            .unwrap();

        let resync = ServerEnvelope::new(
            None,
            ServerFrame::ResyncRequired {
                oldest_available_seq: Some(50),
                current_seq: 100,
            },
        );
        socket
            .send(Message::Text(serde_json::to_string(&resync).unwrap().into()))
            .await
            .unwrap();

        while let Some(Ok(msg)) = socket.next().await {
            if let Message::Text(text) = msg {
                let frame: ClientFrame = serde_json::from_str(&text).unwrap();
                let _ = state.frames_tx.send(frame);
            }
        }
    }

    let (frames_tx, mut frames_rx) = mpsc::unbounded_channel();
    let user_id = UserId::new();
    let session_id = SessionId::new();
    let channel_id = ChannelId::new();

    let state = MockWsState {
        frames_tx,
        user_id,
        session_id,
    };

    let app = Router::new()
        .route("/api/v1/ws", get(ws_handler))
        .with_state(state);

    let (base_url, fp) = spawn_tls_ws_server(app).await;
    let (handle, mut events_rx) = spawn_ws_loop(
        base_url,
        TlsTrustPolicy::PinnedSha256(fp),
        "access-tok-2",
        Some(12),
    )
    .unwrap();

    assert_eq!(
        recv_event_timeout(&mut events_rx).await,
        WsEvent::Connected {
            user_id,
            session_id,
            current_seq: 100,
        }
    );

    assert_eq!(
        recv_event_timeout(&mut events_rx).await,
        WsEvent::ResyncRequired {
            oldest_available_seq: Some(50),
            current_seq: 100,
        }
    );

    let typing = ClientFrame::Typing {
        channel_id,
        thread_root_id: None,
    };
    handle.send(typing.clone()).await.unwrap();

    let received = tokio::time::timeout(Duration::from_secs(5), frames_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received, typing);

    handle.shutdown();
}

#[tokio::test]
async fn ws_emits_fatal_error_on_untrusted_tls_and_stops() {
    let app = Router::new().route(
        "/api/v1/ws",
        get(|ws: WebSocketUpgrade| async move { ws.on_upgrade(|_s| async {}) }),
    );
    let (base_url, fp) = spawn_tls_ws_server(app).await;

    let (handle, mut events_rx) = spawn_ws_loop(
        base_url,
        TlsTrustPolicy::PromptOnFirstUse,
        "access-tok-3",
        None,
    )
    .unwrap();

    let ev = recv_event_timeout(&mut events_rx).await;
    assert_eq!(
        ev,
        WsEvent::FatalError(ClientError::TlsUntrusted {
            host: "localhost".to_string(),
            fingerprint_sha256: fp,
        })
    );

    // Loop should terminate after fatal TLS error.
    let next = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
        .await
        .unwrap();
    assert!(next.is_none());
    drop(handle);
}

#[tokio::test]
async fn ws_stops_without_reconnecting_on_session_revoked() {
    #[derive(Clone)]
    struct MockWsState {
        conn_count: Arc<AtomicUsize>,
        user_id: UserId,
        session_id: SessionId,
    }

    async fn ws_handler(
        State(state): State<MockWsState>,
        ws: WebSocketUpgrade,
    ) -> impl IntoResponse {
        ws.on_upgrade(move |socket| handle_conn(socket, state))
    }

    async fn handle_conn(mut socket: WebSocket, state: MockWsState) {
        state.conn_count.fetch_add(1, Ordering::SeqCst);
        let _hello = socket.recv().await.unwrap().unwrap();

        let ready = ServerEnvelope::new(
            None,
            ServerFrame::Ready {
                user_id: state.user_id,
                session_id: state.session_id,
                current_seq: 1,
            },
        );
        socket
            .send(Message::Text(serde_json::to_string(&ready).unwrap().into()))
            .await
            .unwrap();

        let revoked = ServerEnvelope::new(
            Some(2),
            ServerFrame::SessionRevoked {
                session_id: state.session_id,
                reason: "token_reuse".to_string(),
            },
        );
        socket
            .send(Message::Text(serde_json::to_string(&revoked).unwrap().into()))
            .await
            .unwrap();
    }

    let conn_count = Arc::new(AtomicUsize::new(0));
    let user_id = UserId::new();
    let session_id = SessionId::new();

    let app = Router::new().route("/api/v1/ws", get(ws_handler)).with_state(
        MockWsState {
            conn_count: Arc::clone(&conn_count),
            user_id,
            session_id,
        },
    );

    let (base_url, fp) = spawn_tls_ws_server(app).await;
    let (handle, mut events_rx) = spawn_ws_loop(
        base_url,
        TlsTrustPolicy::PinnedSha256(fp),
        "access-tok-4",
        None,
    )
    .unwrap();

    assert_eq!(
        recv_event_timeout(&mut events_rx).await,
        WsEvent::Connected {
            user_id,
            session_id,
            current_seq: 1,
        }
    );
    assert_eq!(
        recv_event_timeout(&mut events_rx).await,
        WsEvent::Frame(ServerFrame::SessionRevoked {
            session_id,
            reason: "token_reuse".to_string(),
        })
    );

    // Channel closes cleanly without reconnecting.
    let next = tokio::time::timeout(Duration::from_secs(2), events_rx.recv())
        .await
        .unwrap();
    assert!(next.is_none());
    assert_eq!(conn_count.load(Ordering::SeqCst), 1);
    drop(handle);
}
