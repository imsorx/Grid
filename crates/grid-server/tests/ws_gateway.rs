mod common;

use axum::body::{to_bytes, Body};
use axum::http::{header, Method, Request, StatusCode};
use axum::Router;
use common::TestDb;
use futures_util::{SinkExt, StreamExt};
use grid_proto::{
    ChannelDto, ChannelId, ChannelKind, ClientFrame, CreateChannelRequest, CreateDmRequest,
    CreateMessageRequest, DeviceInfoInput, ErrorCode, LoginRequest, LoginResponse, MessageDto,
    ModerationRequest, RegisterRequest, RegisterResponse, RoomId, ServerEnvelope, ServerFrame,
    StatusMode, UserId, WS_PROTOCOL_VERSION,
};
use grid_server::admin::{create_invite, revoke_sessions};
use grid_server::auth::crypto::encode_totp_challenge_token;
use grid_server::{bootstrap_workspace, build_router, AppState, BootstrapAdmin, Config};
use serde::Serialize;
use sqlx::{PgPool, Row};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::{connect_async, MaybeTlsStream, WebSocketStream};
use tower::ServiceExt;

type WsClient = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn test_config() -> Config {
    let env = HashMap::from([
        (
            "GRID_DATABASE_URL".to_string(),
            "postgres://grid:unused@127.0.0.1:5432/grid".to_string(),
        ),
        (
            "GRID_JWT_SECRET".to_string(),
            "test-jwt-secret-for-ws-gateway-suite".to_string(),
        ),
        ("GRID_MASTER_KEY".to_string(), "8c".repeat(32)),
    ]);
    let mut cfg = Config::from_env_and_file_with(None, |k| env.get(k).cloned())
        .expect("build test config");
    cfg.data_dir = PathBuf::from("./test-data");
    cfg
}

fn device(name: &str) -> DeviceInfoInput {
    DeviceInfoInput {
        name: name.to_string(),
        platform: "linux".to_string(),
    }
}

struct LiveServer {
    addr: SocketAddr,
    app: Router,
    state: AppState,
    admin_id: UserId,
    general_id: ChannelId,
    task: JoinHandle<()>,
}

impl LiveServer {
    async fn start(pool: &PgPool) -> Self {
        let outcome = bootstrap_workspace(
            pool,
            "WS Lab",
            Some(BootstrapAdmin {
                username: "admin_root".to_string(),
                password: "admin-password-123".to_string(),
                display_name: Some("Root Admin".to_string()),
            }),
        )
        .await
        .expect("bootstrap workspace");

        let state = AppState::new(pool.clone(), test_config());
        let app = build_router(state.clone());
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind ephemeral listener");
        let addr = listener.local_addr().expect("listener local addr");
        let server_app = app.clone();
        let task = tokio::spawn(async move {
            let _ = axum::serve(listener, server_app).await;
        });

        Self {
            addr,
            app,
            state,
            admin_id: outcome.admin_user_id,
            general_id: outcome.general_channel_id,
            task,
        }
    }

    fn ws_url(&self) -> String {
        format!("ws://{}/api/v1/ws", self.addr)
    }

    async fn connect(&self) -> WsClient {
        let (ws, _) = connect_async(self.ws_url())
            .await
            .expect("connect websocket");
        ws
    }

    async fn connect_and_hello(&self, access_token: &str, last_seq: Option<i64>) -> (WsClient, i64) {
        let mut ws = self.connect().await;
        send_frame(
            &mut ws,
            &ClientFrame::Hello {
                version: WS_PROTOCOL_VERSION,
                access_token: access_token.to_string(),
                last_seq,
            },
        )
        .await;
        let env = recv_envelope(&mut ws, Duration::from_secs(3))
            .await
            .expect("expected Ready envelope");
        match env.event {
            ServerFrame::Ready { current_seq, .. } => {
                assert_eq!(env.v, WS_PROTOCOL_VERSION);
                (ws, current_seq)
            }
            other => panic!("expected Ready frame, got {other:?}"),
        }
    }

    fn stop(self) {
        self.task.abort();
    }
}

async fn json_request<T: Serialize>(
    app: &Router,
    method: Method,
    uri: &str,
    bearer: Option<&str>,
    body: Option<&T>,
) -> (StatusCode, Vec<u8>) {
    let mut builder = Request::builder().method(method).uri(uri);
    if let Some(token) = bearer {
        builder = builder.header(header::AUTHORIZATION, format!("Bearer {token}"));
    }
    let req_body = match body {
        Some(val) => {
            builder = builder.header(header::CONTENT_TYPE, "application/json");
            Body::from(serde_json::to_vec(val).expect("serialize request body"))
        }
        None => Body::empty(),
    };
    let req = builder.body(req_body).expect("build request");
    let res = app.clone().oneshot(req).await.expect("dispatch request");
    let status = res.status();
    let bytes = to_bytes(res.into_body(), 2 * 1024 * 1024)
        .await
        .expect("read response body");
    (status, bytes.to_vec())
}

async fn login_user(app: &Router, username: &str, password: &str, dev_name: &str) -> LoginResponse {
    let (status, bytes) = json_request(
        app,
        Method::POST,
        "/api/v1/auth/login",
        None,
        Some(&LoginRequest {
            username: username.to_string(),
            password: password.to_string(),
            device: device(dev_name),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "login failed: {}", String::from_utf8_lossy(&bytes));
    serde_json::from_slice(&bytes).expect("decode LoginResponse")
}

async fn login_tokens(
    app: &Router,
    username: &str,
    password: &str,
    dev_name: &str,
) -> grid_proto::AuthTokens {
    let resp = login_user(app, username, password, dev_name).await;
    resp.tokens.expect("expected authenticated login tokens")
}

async fn register_member(pool: &PgPool, app: &Router, username: &str) -> RegisterResponse {
    let invite_code = create_invite(pool, Some("Member"), Some(5), Some(24))
        .await
        .expect("create invite");
    let (status, bytes) = json_request(
        app,
        Method::POST,
        "/api/v1/auth/register",
        None,
        Some(&RegisterRequest {
            username: username.to_string(),
            password: "member-password-123".to_string(),
            display_name: Some(username.to_string()),
            email: None,
            invite_code: Some(invite_code),
            device: device(&format!("{username}-dev")),
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "register {username} failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).expect("decode RegisterResponse")
}

async fn register_admin(pool: &PgPool, app: &Router, username: &str) -> RegisterResponse {
    let invite_code = create_invite(pool, Some("Admin"), Some(5), Some(24))
        .await
        .expect("create admin invite");
    let (status, bytes) = json_request(
        app,
        Method::POST,
        "/api/v1/auth/register",
        None,
        Some(&RegisterRequest {
            username: username.to_string(),
            password: "admin-password-123".to_string(),
            display_name: Some(username.to_string()),
            email: None,
            invite_code: Some(invite_code),
            device: device(&format!("{username}-dev")),
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "register admin {username} failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).expect("decode RegisterResponse")
}

async fn create_private_channel(
    app: &Router,
    token: &str,
    name: &str,
    member_ids: Vec<UserId>,
) -> ChannelDto {
    let (status, bytes) = json_request(
        app,
        Method::POST,
        "/api/v1/channels",
        Some(token),
        Some(&CreateChannelRequest {
            category_id: None,
            kind: ChannelKind::PrivateText,
            slug: None,
            name: name.to_string(),
            topic: None,
            position: None,
            slowmode_secs: None,
            member_ids,
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create private channel failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).expect("decode ChannelDto")
}

async fn create_dm(app: &Router, token: &str, recipient_id: UserId) -> ChannelDto {
    let (status, bytes) = json_request(
        app,
        Method::POST,
        "/api/v1/dms",
        Some(token),
        Some(&CreateDmRequest {
            recipient_ids: vec![recipient_id],
            name: None,
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "create dm failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).expect("decode DM ChannelDto")
}

async fn send_message(app: &Router, token: &str, channel_id: ChannelId, body: &str) -> MessageDto {
    let (status, bytes) = json_request(
        app,
        Method::POST,
        &format!("/api/v1/channels/{channel_id}/messages"),
        Some(token),
        Some(&CreateMessageRequest {
            body: Some(body.to_string()),
            encryption: None,
            ciphertext: None,
            encryption_meta: None,
            thread_root_id: None,
            reply_to_id: None,
            client_nonce: None,
            attachment_ids: vec![],
        }),
    )
    .await;
    assert_eq!(
        status,
        StatusCode::CREATED,
        "send message failed: {}",
        String::from_utf8_lossy(&bytes)
    );
    serde_json::from_slice(&bytes).expect("decode MessageDto")
}

async fn send_frame(ws: &mut WsClient, frame: &ClientFrame) {
    let raw = serde_json::to_string(frame).expect("serialize client frame");
    ws.send(WsMessage::Text(raw.into()))
        .await
        .expect("send ws text frame");
}

async fn recv_envelope(ws: &mut WsClient, timeout: Duration) -> Option<ServerEnvelope> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let next = tokio::time::timeout(remaining, ws.next()).await.ok()??;
        match next.ok()? {
            WsMessage::Text(text) => {
                let env: ServerEnvelope =
                    serde_json::from_str(&text).expect("decode ServerEnvelope");
                return Some(env);
            }
            WsMessage::Ping(_) | WsMessage::Pong(_) => continue,
            WsMessage::Close(_) => return None,
            WsMessage::Binary(_) | WsMessage::Frame(_) => {
                panic!("unexpected non-text WS frame");
            }
        }
    }
}

async fn recv_closed(ws: &mut WsClient, timeout: Duration) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        if remaining.is_zero() {
            return false;
        }
        match tokio::time::timeout(remaining, ws.next()).await {
            Ok(Some(Ok(WsMessage::Close(_)))) | Ok(None) | Ok(Some(Err(_))) => return true,
            Ok(Some(Ok(WsMessage::Ping(_)))) | Ok(Some(Ok(WsMessage::Pong(_)))) => continue,
            Ok(Some(Ok(other))) => panic!("expected close frame, got {other:?}"),
            Err(_) => return false,
        }
    }
}

#[tokio::test]
async fn ws_rejects_missing_or_invalid_hello_within_timeout() {
    let db = TestDb::new().await;
    let srv = LiveServer::start(&db.pool).await;
    let tokens = login_tokens(&srv.app, "admin_root", "admin-password-123", "admin-ws").await;

    // 1. Silent client times out after ~5s with Error + close.
    let mut silent = srv.connect().await;
    let env = recv_envelope(&mut silent, Duration::from_secs(7))
        .await
        .expect("silent client should receive timeout error");
    assert!(
        matches!(env.event, ServerFrame::Error { ref error } if error.code == ErrorCode::Unauthorized),
        "expected Unauthorized error on timeout, got {:?}",
        env.event
    );
    assert!(recv_closed(&mut silent, Duration::from_secs(2)).await);

    // 2. First frame is Ping instead of Hello.
    let mut non_hello = srv.connect().await;
    send_frame(&mut non_hello, &ClientFrame::Ping { ts: Some(1) }).await;
    let env = recv_envelope(&mut non_hello, Duration::from_secs(2))
        .await
        .expect("non-hello should receive error");
    assert!(matches!(env.event, ServerFrame::Error { .. }));
    assert!(recv_closed(&mut non_hello, Duration::from_secs(2)).await);

    // 3. Mismatched protocol version.
    let mut bad_ver = srv.connect().await;
    send_frame(
        &mut bad_ver,
        &ClientFrame::Hello {
            version: WS_PROTOCOL_VERSION + 1,
            access_token: tokens.access_token.clone(),
            last_seq: None,
        },
    )
    .await;
    let env = recv_envelope(&mut bad_ver, Duration::from_secs(2))
        .await
        .expect("bad version should receive error");
    assert!(matches!(env.event, ServerFrame::Error { .. }));
    assert!(recv_closed(&mut bad_ver, Duration::from_secs(2)).await);

    // 4. Non-access JWT (totp_pending token).
    let challenge = encode_totp_challenge_token(
        srv.admin_id,
        "phone",
        "ios",
        &srv.state.config.jwt_secret,
    )
    .expect("encode challenge token");
    let mut bad_typ = srv.connect().await;
    send_frame(
        &mut bad_typ,
        &ClientFrame::Hello {
            version: WS_PROTOCOL_VERSION,
            access_token: challenge,
            last_seq: None,
        },
    )
    .await;
    let env = recv_envelope(&mut bad_typ, Duration::from_secs(2))
        .await
        .expect("non-access JWT should receive error");
    assert!(matches!(
        env.event,
        ServerFrame::Error { ref error } if error.code == ErrorCode::Unauthorized
    ));
    assert!(recv_closed(&mut bad_typ, Duration::from_secs(2)).await);

    // 5. Revoked session token is rejected.
    let (status, _) = json_request::<()>(
        &srv.app,
        Method::DELETE,
        &format!("/api/v1/me/sessions/{}", tokens.session_id),
        Some(&tokens.access_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let mut revoked = srv.connect().await;
    send_frame(
        &mut revoked,
        &ClientFrame::Hello {
            version: WS_PROTOCOL_VERSION,
            access_token: tokens.access_token,
            last_seq: None,
        },
    )
    .await;
    let env = recv_envelope(&mut revoked, Duration::from_secs(2))
        .await
        .expect("revoked session should receive error");
    assert!(matches!(
        env.event,
        ServerFrame::Error { ref error } if error.code == ErrorCode::Unauthorized
    ));
    assert!(recv_closed(&mut revoked, Duration::from_secs(2)).await);

    srv.stop();
    db.cleanup().await;
}

#[tokio::test]
async fn ws_delivers_message_created_only_to_authorized_channel_members() {
    let db = TestDb::new().await;
    let srv = LiveServer::start(&db.pool).await;

    let admin_tok = login_tokens(&srv.app, "admin_root", "admin-password-123", "a-dev")
        .await
        .access_token;
    let bob = register_member(&db.pool, &srv.app, "bob").await;
    let carol = register_member(&db.pool, &srv.app, "carol").await;
    let admin2 = register_admin(&db.pool, &srv.app, "admin_two").await;

    let priv_ch = create_private_channel(&srv.app, &admin_tok, "secret-room", vec![bob.user.id]).await;
    let dm = create_dm(&srv.app, &admin_tok, bob.user.id).await;

    let (mut ws_admin, _) = srv.connect_and_hello(&admin_tok, None).await;
    let (mut ws_bob, _) = srv
        .connect_and_hello(&bob.tokens.as_ref().unwrap().access_token, None)
        .await;
    let (mut ws_carol, _) = srv
        .connect_and_hello(&carol.tokens.as_ref().unwrap().access_token, None)
        .await;
    let (mut ws_admin2, _) = srv
        .connect_and_hello(&admin2.tokens.as_ref().unwrap().access_token, None)
        .await;

    let priv_msg = send_message(&srv.app, &admin_tok, priv_ch.id, "top secret").await;
    let dm_msg = send_message(&srv.app, &admin_tok, dm.id, "direct whisper").await;
    let pub_msg = send_message(&srv.app, &admin_tok, srv.general_id, "hello all").await;

    // Admin and Bob receive private + DM + public.
    for ws in [&mut ws_admin, &mut ws_bob] {
        let e1 = recv_envelope(ws, Duration::from_secs(2))
            .await
            .expect("private msg event");
        assert!(matches!(e1.event, ServerFrame::MessageCreated { ref message } if message.id == priv_msg.id));
        let e2 = recv_envelope(ws, Duration::from_secs(2))
            .await
            .expect("dm msg event");
        assert!(matches!(e2.event, ServerFrame::MessageCreated { ref message } if message.id == dm_msg.id));
        let e3 = recv_envelope(ws, Duration::from_secs(2))
            .await
            .expect("public msg event");
        assert!(matches!(e3.event, ServerFrame::MessageCreated { ref message } if message.id == pub_msg.id));
    }

    // Carol receives ONLY the public message.
    let carol_ev = recv_envelope(&mut ws_carol, Duration::from_secs(2))
        .await
        .expect("carol should get public message");
    assert!(
        matches!(carol_ev.event, ServerFrame::MessageCreated { ref message } if message.id == pub_msg.id),
        "carol received unauthorized event: {:?}",
        carol_ev.event
    );

    // Second Admin sees private_text (Admins bypass private_text), NOT the DM, and sees public.
    let a2_e1 = recv_envelope(&mut ws_admin2, Duration::from_secs(2))
        .await
        .expect("admin2 should get private channel message");
    assert!(matches!(a2_e1.event, ServerFrame::MessageCreated { ref message } if message.id == priv_msg.id));
    let a2_e2 = recv_envelope(&mut ws_admin2, Duration::from_secs(2))
        .await
        .expect("admin2 should get public message without DM");
    assert!(
        matches!(a2_e2.event, ServerFrame::MessageCreated { ref message } if message.id == pub_msg.id),
        "admin2 should never receive another user's DM, got {:?}",
        a2_e2.event
    );

    srv.stop();
    db.cleanup().await;
}

#[tokio::test]
async fn ws_replay_via_last_seq_delivers_missed_events_and_filters_out_removed_private_channel() {
    let db = TestDb::new().await;
    let srv = LiveServer::start(&db.pool).await;

    let admin_tok = login_tokens(&srv.app, "admin_root", "admin-password-123", "a-dev")
        .await
        .access_token;
    let bob = register_member(&db.pool, &srv.app, "bob").await;

    let removed_ch = create_private_channel(&srv.app, &admin_tok, "revoked-room", vec![bob.user.id]).await;
    let kept_ch = create_private_channel(&srv.app, &admin_tok, "kept-room", vec![bob.user.id]).await;

    // Bob connects to capture baseline seq, then disconnects.
    let bob_tok = bob.tokens.as_ref().unwrap().access_token.as_str();
    let (mut ws_bob, baseline_seq) = srv.connect_and_hello(bob_tok, None).await;
    let _ = ws_bob.close(None).await;

    // While Bob is offline:
    // 1. Message in removed_ch before removal
    let _m_removed_before = send_message(&srv.app, &admin_tok, removed_ch.id, "before kick").await;
    // 2. Remove Bob from removed_ch
    let (status, _) = json_request::<()>(
        &srv.app,
        Method::DELETE,
        &format!("/api/v1/channels/{}/members/{}", removed_ch.id, bob.user.id),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    // 3. Message in removed_ch after removal
    let _m_removed_after = send_message(&srv.app, &admin_tok, removed_ch.id, "after kick").await;
    // 4. Message in kept_ch
    let m_kept = send_message(&srv.app, &admin_tok, kept_ch.id, "still allowed").await;
    // 5. Message in #general
    let m_pub = send_message(&srv.app, &admin_tok, srv.general_id, "general update").await;

    let (mut ws_bob2, _) = srv
        .connect_and_hello(bob_tok, Some(baseline_seq))
        .await;

    let e1 = recv_envelope(&mut ws_bob2, Duration::from_secs(2))
        .await
        .expect("replayed kept channel message");
    assert!(matches!(e1.event, ServerFrame::MessageCreated { ref message } if message.id == m_kept.id));

    let e2 = recv_envelope(&mut ws_bob2, Duration::from_secs(2))
        .await
        .expect("replayed general message");
    assert!(matches!(e2.event, ServerFrame::MessageCreated { ref message } if message.id == m_pub.id));
    assert!(e2.seq.unwrap() > e1.seq.unwrap());

    assert!(
        recv_envelope(&mut ws_bob2, Duration::from_millis(300))
            .await
            .is_none(),
        "removed private channel events must not replay"
    );

    srv.stop();
    db.cleanup().await;
}

#[tokio::test]
async fn ws_sends_resync_required_when_last_seq_is_behind_retention_window() {
    let db = TestDb::new().await;
    let srv = LiveServer::start(&db.pool).await;

    let admin_tok = login_tokens(&srv.app, "admin_root", "admin-password-123", "a-dev")
        .await
        .access_token;

    for i in 0..5 {
        send_message(&srv.app, &admin_tok, srv.general_id, &format!("msg-{i}")).await;
    }

    let max_seq: i64 = sqlx::query_scalar("SELECT MAX(seq) FROM event_log")
        .fetch_one(&db.pool)
        .await
        .expect("query max seq");
    // Simulate pruning leaving only the last 2 events.
    sqlx::query("DELETE FROM event_log WHERE seq <= $1")
        .bind(max_seq - 2)
        .execute(&db.pool)
        .await
        .expect("prune event_log");
    let min_seq: i64 = sqlx::query_scalar("SELECT MIN(seq) FROM event_log")
        .fetch_one(&db.pool)
        .await
        .expect("query min seq");

    // 1. Behind retention window (min_seq - 2) -> ResyncRequired.
    let (mut ws_behind, cur) = srv.connect_and_hello(&admin_tok, Some(min_seq - 2)).await;
    assert_eq!(cur, max_seq);
    let env = recv_envelope(&mut ws_behind, Duration::from_secs(2))
        .await
        .expect("expected ResyncRequired");
    assert!(
        matches!(
            env.event,
            ServerFrame::ResyncRequired {
                oldest_available_seq: Some(oldest),
                current_seq,
            } if oldest == min_seq && current_seq == max_seq
        ),
        "unexpected frame: {:?}",
        env.event
    );

    // 2. Exact boundary (min_seq - 1) -> replays retained rows cleanly without ResyncRequired.
    let (mut ws_exact, _) = srv.connect_and_hello(&admin_tok, Some(min_seq - 1)).await;
    let r1 = recv_envelope(&mut ws_exact, Duration::from_secs(2))
        .await
        .expect("first retained event");
    assert_eq!(r1.seq, Some(min_seq));
    assert!(matches!(r1.event, ServerFrame::MessageCreated { .. }));
    let r2 = recv_envelope(&mut ws_exact, Duration::from_secs(2))
        .await
        .expect("second retained event");
    assert_eq!(r2.seq, Some(max_seq));
    assert!(matches!(r2.event, ServerFrame::MessageCreated { .. }));

    // 3. Ahead of current_seq -> ResyncRequired.
    let (mut ws_ahead, _) = srv.connect_and_hello(&admin_tok, Some(max_seq + 100)).await;
    let env = recv_envelope(&mut ws_ahead, Duration::from_secs(2))
        .await
        .expect("expected ResyncRequired for future last_seq");
    assert!(matches!(
        env.event,
        ServerFrame::ResyncRequired {
            oldest_available_seq: Some(oldest),
            current_seq,
        } if oldest == min_seq && current_seq == max_seq
    ));

    srv.stop();
    db.cleanup().await;
}

#[tokio::test]
async fn ws_typing_and_presence_events_broadcast_without_persisting_typing() {
    let db = TestDb::new().await;
    let srv = LiveServer::start(&db.pool).await;

    let admin_tok = login_tokens(&srv.app, "admin_root", "admin-password-123", "a-dev")
        .await
        .access_token;
    let bob = register_member(&db.pool, &srv.app, "bob").await;
    let carol = register_member(&db.pool, &srv.app, "carol").await;
    let priv_ch = create_private_channel(&srv.app, &admin_tok, "typing-room", vec![bob.user.id]).await;

    let (mut ws_admin, _) = srv.connect_and_hello(&admin_tok, None).await;
    let (mut ws_bob, _) = srv
        .connect_and_hello(&bob.tokens.as_ref().unwrap().access_token, None)
        .await;
    let (mut ws_carol, _) = srv
        .connect_and_hello(&carol.tokens.as_ref().unwrap().access_token, None)
        .await;

    let event_count_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM event_log")
        .fetch_one(&db.pool)
        .await
        .expect("count event_log before typing");

    // Typing in private channel reaches Bob, NOT Carol, and persists nothing.
    send_frame(
        &mut ws_admin,
        &ClientFrame::Typing {
            channel_id: priv_ch.id,
            thread_root_id: None,
        },
    )
    .await;

    let bob_typing = recv_envelope(&mut ws_bob, Duration::from_secs(2))
        .await
        .expect("bob should receive typing_started");
    assert_eq!(bob_typing.seq, None, "typing_started must be ephemeral");
    assert!(matches!(
        bob_typing.event,
        ServerFrame::TypingStarted {
            channel_id,
            thread_root_id: None,
            user_id,
        } if channel_id == priv_ch.id && user_id == srv.admin_id
    ));

    // Carol tries typing in private channel she cannot view -> Error frame.
    send_frame(
        &mut ws_carol,
        &ClientFrame::Typing {
            channel_id: priv_ch.id,
            thread_root_id: None,
        },
    )
    .await;
    let carol_err = recv_envelope(&mut ws_carol, Duration::from_secs(2))
        .await
        .expect("carol should receive error for unauthorized typing");
    assert!(matches!(carol_err.event, ServerFrame::Error { .. }));

    let event_count_after_typing: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM event_log")
        .fetch_one(&db.pool)
        .await
        .expect("count event_log after typing");
    assert_eq!(event_count_before, event_count_after_typing);

    // Ping/Pong.
    send_frame(&mut ws_admin, &ClientFrame::Ping { ts: Some(98765) }).await;
    let pong = recv_envelope(&mut ws_admin, Duration::from_secs(2))
        .await
        .expect("expected pong");
    assert!(matches!(pong.event, ServerFrame::Pong { ts: Some(98765) }));

    // SetPresence updates DB, appends presence_updated to event_log, and broadcasts.
    send_frame(
        &mut ws_admin,
        &ClientFrame::SetPresence {
            status_mode: StatusMode::Dnd,
            custom_status: Some("heads down".to_string()),
        },
    )
    .await;

    for ws in [&mut ws_admin, &mut ws_bob, &mut ws_carol] {
        let ev = recv_envelope(ws, Duration::from_secs(2))
            .await
            .expect("expected PresenceUpdated");
        assert!(ev.seq.is_some());
        assert!(matches!(
            ev.event,
            ServerFrame::PresenceUpdated {
                user_id,
                status_mode: StatusMode::Dnd,
                ref custom_status,
            } if user_id == srv.admin_id && custom_status.as_deref() == Some("heads down")
        ));
    }

    let row = sqlx::query("SELECT status_mode::text AS mode, custom_status FROM users WHERE id = $1")
        .bind(srv.admin_id.as_uuid())
        .fetch_one(&db.pool)
        .await
        .expect("fetch admin presence");
    assert_eq!(row.get::<String, _>("mode"), "dnd");
    assert_eq!(row.get::<Option<String>, _>("custom_status").as_deref(), Some("heads down"));

    let presence_events: i64 = sqlx::query_scalar(
        "SELECT COUNT(*) FROM event_log WHERE event_type = 'presence_updated'",
    )
    .fetch_one(&db.pool)
    .await
    .expect("count presence events");
    assert_eq!(presence_events, 1);

    srv.stop();
    db.cleanup().await;
}

#[tokio::test]
async fn ws_session_revocation_disconnects_target_session() {
    let db = TestDb::new().await;
    let srv = LiveServer::start(&db.pool).await;

    let tokens_a = login_tokens(&srv.app, "admin_root", "admin-password-123", "dev-a").await;
    let tokens_b = login_tokens(&srv.app, "admin_root", "admin-password-123", "dev-b").await;

    let (mut ws_a, _) = srv.connect_and_hello(&tokens_a.access_token, None).await;
    let (mut ws_b, _) = srv.connect_and_hello(&tokens_b.access_token, None).await;

    let (status, _) = json_request::<()>(
        &srv.app,
        Method::DELETE,
        &format!("/api/v1/me/sessions/{}", tokens_a.session_id),
        Some(&tokens_b.access_token),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    // Target session A receives SessionRevoked and is closed.
    let rev_a = recv_envelope(&mut ws_a, Duration::from_secs(2))
        .await
        .expect("session A should receive SessionRevoked");
    assert!(matches!(
        rev_a.event,
        ServerFrame::SessionRevoked { session_id, .. } if session_id == tokens_a.session_id
    ));
    assert!(
        recv_closed(&mut ws_a, Duration::from_secs(2)).await,
        "session A must be disconnected after revocation"
    );

    // Sibling session B receives SessionRevoked notification and stays open.
    let rev_b = recv_envelope(&mut ws_b, Duration::from_secs(2))
        .await
        .expect("session B should receive SessionRevoked notification");
    assert!(matches!(
        rev_b.event,
        ServerFrame::SessionRevoked { session_id, .. } if session_id == tokens_a.session_id
    ));

    let msg = send_message(&srv.app, &tokens_b.access_token, srv.general_id, "still here").await;
    let ev_b = recv_envelope(&mut ws_b, Duration::from_secs(2))
        .await
        .expect("session B should stay connected");
    assert!(matches!(ev_b.event, ServerFrame::MessageCreated { ref message } if message.id == msg.id));

    srv.stop();
    db.cleanup().await;
}

#[tokio::test]
async fn ws_call_signal_returns_feature_disabled_error() {
    let db = TestDb::new().await;
    let srv = LiveServer::start(&db.pool).await;

    let admin_tok = login_tokens(&srv.app, "admin_root", "admin-password-123", "a-dev")
        .await
        .access_token;

    let (mut ws, _) = srv.connect_and_hello(&admin_tok, None).await;
    send_frame(
        &mut ws,
        &ClientFrame::CallSignal {
            room_id: RoomId::new(),
            channel_id: srv.general_id,
            signal_type: "offer".to_string(),
            payload: serde_json::json!({ "sdp": "v=0" }),
        },
    )
    .await;

    let err_env = recv_envelope(&mut ws, Duration::from_secs(2))
        .await
        .expect("expected FeatureDisabled error");
    assert!(matches!(
        err_env.event,
        ServerFrame::Error { ref error } if error.code == ErrorCode::FeatureDisabled
    ));

    // Connection remains usable after CallSignal error.
    send_frame(&mut ws, &ClientFrame::Ping { ts: Some(42) }).await;
    let pong = recv_envelope(&mut ws, Duration::from_secs(2))
        .await
        .expect("connection should remain alive");
    assert!(matches!(pong.event, ServerFrame::Pong { ts: Some(42) }));

    // Graceful shutdown closes active sockets cleanly.
    srv.state.event_hub.shutdown();
    assert!(
        recv_closed(&mut ws, Duration::from_secs(2)).await,
        "graceful shutdown should close active socket"
    );

    srv.stop();
    db.cleanup().await;
}

#[tokio::test]
async fn ws_rejects_oversized_message_frame() {
    let db = TestDb::new().await;
    let srv = LiveServer::start(&db.pool).await;

    let admin_tok = login_tokens(&srv.app, "admin_root", "admin-password-123", "size-dev")
        .await
        .access_token;

    let (mut ws, _) = srv.connect_and_hello(&admin_tok, None).await;
    let oversized = "x".repeat(70 * 1024);
    let _ = ws.send(WsMessage::Text(oversized.into())).await;
    assert!(
        recv_closed(&mut ws, Duration::from_secs(2)).await,
        "oversized WS message (>64 KiB) must be closed by server"
    );

    srv.stop();
    db.cleanup().await;
}

#[tokio::test]
async fn ws_replay_paginates_in_batches_past_256_events() {
    let db = TestDb::new().await;
    let srv = LiveServer::start(&db.pool).await;

    let admin_tok = login_tokens(&srv.app, "admin_root", "admin-password-123", "batch-dev")
        .await
        .access_token;

    let total: usize = 270;
    for i in 0..total {
        let frame = ServerFrame::PresenceUpdated {
            user_id: srv.admin_id,
            status_mode: StatusMode::Online,
            custom_status: Some(format!("status-{i}")),
        };
        let payload = serde_json::to_value(&frame).expect("serialize presence event");
        sqlx::query(
            "INSERT INTO event_log (channel_id, scope, scope_id, event_type, payload) \
             VALUES (NULL, 'workspace', NULL, 'presence_updated', $1)",
        )
        .bind(payload)
        .execute(&db.pool)
        .await
        .expect("insert event_log row");
    }

    let first_seq: i64 = sqlx::query_scalar("SELECT MIN(seq) FROM event_log")
        .fetch_one(&db.pool)
        .await
        .expect("query min seq");
    let (mut ws, current_seq) = srv.connect_and_hello(&admin_tok, Some(first_seq - 1)).await;
    assert_eq!(current_seq, first_seq + total as i64 - 1);

    let mut prev_seq = first_seq - 1;
    for i in 0..total {
        let env = recv_envelope(&mut ws, Duration::from_secs(5))
            .await
            .unwrap_or_else(|| panic!("expected replayed event {i}"));
        let seq = env.seq.expect("replayed event must include seq");
        assert!(seq > prev_seq, "expected strictly increasing seq");
        prev_seq = seq;
        assert!(matches!(
            env.event,
            ServerFrame::PresenceUpdated { ref custom_status, .. }
                if custom_status.as_deref() == Some(&format!("status-{i}"))
        ));
    }

    srv.stop();
    db.cleanup().await;
}

#[tokio::test]
async fn ws_private_channel_deleted_delivers_only_to_members_live_and_replay() {
    let db = TestDb::new().await;
    let srv = LiveServer::start(&db.pool).await;

    let admin_tok = login_tokens(&srv.app, "admin_root", "admin-password-123", "a-del")
        .await
        .access_token;
    let bob = register_member(&db.pool, &srv.app, "bob_del").await;
    let bob_tok = bob.tokens.as_ref().unwrap().access_token.clone();
    let carol = register_member(&db.pool, &srv.app, "carol_del").await;
    let carol_tok = carol.tokens.as_ref().unwrap().access_token.clone();

    let priv_ch =
        create_private_channel(&srv.app, &admin_tok, "secret-del-room", vec![bob.user.id]).await;

    let (status, pub_bytes) = json_request(
        &srv.app,
        Method::POST,
        "/api/v1/channels",
        Some(&admin_tok),
        Some(&CreateChannelRequest {
            category_id: None,
            kind: ChannelKind::PublicText,
            slug: Some("public-del-room".to_string()),
            name: "Public Del Room".to_string(),
            topic: None,
            position: None,
            slowmode_secs: None,
            member_ids: vec![],
        }),
    )
    .await;
    assert_eq!(status, StatusCode::CREATED);
    let pub_ch: ChannelDto = serde_json::from_slice(&pub_bytes).expect("parse public channel");

    let (mut ws_bob, before_seq) = srv.connect_and_hello(&bob_tok, None).await;
    let (mut ws_carol, _) = srv.connect_and_hello(&carol_tok, None).await;

    // Delete private channel: Bob (member) receives ChannelDeleted live; Carol does not.
    let (status, _) = json_request::<()>(
        &srv.app,
        Method::DELETE,
        &format!("/api/v1/channels/{}", priv_ch.id),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let bob_ev = recv_envelope(&mut ws_bob, Duration::from_secs(2))
        .await
        .expect("bob should receive private ChannelDeleted live");
    assert!(bob_ev.seq.is_some());
    assert!(matches!(
        bob_ev.event,
        ServerFrame::ChannelDeleted { channel_id } if channel_id == priv_ch.id
    ));
    assert!(
        recv_envelope(&mut ws_carol, Duration::from_millis(300))
            .await
            .is_none(),
        "non-member carol must not receive private ChannelDeleted live"
    );

    // Replay from before deletion: Bob sees private ChannelDeleted; Carol does not.
    let (mut ws_bob_replay, _) = srv.connect_and_hello(&bob_tok, Some(before_seq)).await;
    let (mut ws_carol_replay, _) = srv.connect_and_hello(&carol_tok, Some(before_seq)).await;

    let bob_replayed = recv_envelope(&mut ws_bob_replay, Duration::from_secs(2))
        .await
        .expect("bob should replay private ChannelDeleted");
    assert!(matches!(
        bob_replayed.event,
        ServerFrame::ChannelDeleted { channel_id } if channel_id == priv_ch.id
    ));
    assert!(
        recv_envelope(&mut ws_carol_replay, Duration::from_millis(300))
            .await
            .is_none(),
        "non-member carol must not replay private ChannelDeleted"
    );

    // Delete public channel: Carol receives ChannelDeleted via workspace scope.
    let (status, _) = json_request::<()>(
        &srv.app,
        Method::DELETE,
        &format!("/api/v1/channels/{}", pub_ch.id),
        Some(&admin_tok),
        None,
    )
    .await;
    assert_eq!(status, StatusCode::NO_CONTENT);

    let carol_pub_del = recv_envelope(&mut ws_carol, Duration::from_secs(2))
        .await
        .expect("carol should receive public ChannelDeleted");
    assert!(matches!(
        carol_pub_del.event,
        ServerFrame::ChannelDeleted { channel_id } if channel_id == pub_ch.id
    ));

    srv.stop();
    db.cleanup().await;
}

#[tokio::test]
async fn ws_timed_out_typing_and_revoked_session_are_rejected() {
    let db = TestDb::new().await;
    let srv = LiveServer::start(&db.pool).await;

    let admin_tok = login_tokens(&srv.app, "admin_root", "admin-password-123", "a-sec")
        .await
        .access_token;
    let bob = register_member(&db.pool, &srv.app, "bob_sec").await;
    let bob_tok = bob.tokens.as_ref().unwrap().access_token.clone();

    let (mut ws_admin, _) = srv.connect_and_hello(&admin_tok, None).await;
    let (mut ws_bob, _) = srv.connect_and_hello(&bob_tok, None).await;

    // Timeout Bob -> Typing returns Forbidden error frame and is not broadcast or persisted.
    let (status, _) = json_request(
        &srv.app,
        Method::POST,
        &format!("/api/v1/users/{}/timeout", bob.user.id),
        Some(&admin_tok),
        Some(&ModerationRequest {
            reason: Some("ws timeout test".to_string()),
            expires_at: Some(time::OffsetDateTime::now_utc() + time::Duration::hours(1)),
        }),
    )
    .await;
    assert_eq!(status, StatusCode::OK);

    let events_before: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM event_log")
        .fetch_one(&db.pool)
        .await
        .expect("count event_log before timed-out typing");

    send_frame(
        &mut ws_bob,
        &ClientFrame::Typing {
            channel_id: srv.general_id,
            thread_root_id: None,
        },
    )
    .await;

    let bob_err = recv_envelope(&mut ws_bob, Duration::from_secs(2))
        .await
        .expect("timed-out bob should receive Forbidden error");
    assert!(matches!(
        bob_err.event,
        ServerFrame::Error { ref error } if error.code == ErrorCode::Forbidden
    ));
    assert!(
        recv_envelope(&mut ws_admin, Duration::from_millis(300))
            .await
            .is_none(),
        "timed-out typing must not broadcast"
    );

    let events_after: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM event_log")
        .fetch_one(&db.pool)
        .await
        .expect("count event_log after timed-out typing");
    assert_eq!(events_before, events_after);

    // Out-of-band CLI revoke_sessions (no event_log broadcast) must block Typing and SetPresence.
    let carol = register_member(&db.pool, &srv.app, "carol_rev").await;
    let carol_tok = carol.tokens.as_ref().unwrap().access_token.clone();
    let (mut ws_carol_typing, _) = srv.connect_and_hello(&carol_tok, None).await;
    let (mut ws_carol_presence, _) = srv.connect_and_hello(&carol_tok, None).await;

    let revoked = revoke_sessions(&db.pool, "carol_rev")
        .await
        .expect("cli revoke_sessions");
    assert!(revoked >= 1);

    send_frame(
        &mut ws_carol_typing,
        &ClientFrame::Typing {
            channel_id: srv.general_id,
            thread_root_id: None,
        },
    )
    .await;
    let typing_err = recv_envelope(&mut ws_carol_typing, Duration::from_secs(2))
        .await
        .expect("revoked session typing should receive Unauthorized error");
    assert!(matches!(
        typing_err.event,
        ServerFrame::Error { ref error } if error.code == ErrorCode::Unauthorized
    ));
    assert!(recv_closed(&mut ws_carol_typing, Duration::from_secs(2)).await);

    send_frame(
        &mut ws_carol_presence,
        &ClientFrame::SetPresence {
            status_mode: StatusMode::Dnd,
            custom_status: Some("should not persist".to_string()),
        },
    )
    .await;
    let presence_err = recv_envelope(&mut ws_carol_presence, Duration::from_secs(2))
        .await
        .expect("revoked session presence should receive Unauthorized error");
    assert!(matches!(
        presence_err.event,
        ServerFrame::Error { ref error } if error.code == ErrorCode::Unauthorized
    ));
    assert!(recv_closed(&mut ws_carol_presence, Duration::from_secs(2)).await);

    let mode: String = sqlx::query_scalar("SELECT status_mode::text FROM users WHERE id = $1")
        .bind(carol.user.id.as_uuid())
        .fetch_one(&db.pool)
        .await
        .expect("query carol status_mode");
    assert_ne!(mode, "dnd");

    srv.stop();
    db.cleanup().await;
}
