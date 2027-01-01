use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::routing::{get, post, put};
use axum::{Json, Router};
use axum_server::tls_rustls::RustlsConfig;
use grid_client_core::error::ClientError;
use grid_client_core::net::http::{AttachmentDto, GridHttpClient, UploadProgress};
use grid_client_core::net::tls::{cert_sha256_fingerprint, TlsTrustPolicy};
use grid_client_core::store::secrets::StoredSessionTokens;
use grid_proto::{
    AccountState, ApiError, AttachmentId, AuthTokens, ChannelId, CreateUploadRequest, DeviceId,
    EncryptionMode, ErrorCode, RefreshRequest, RoleDto, SessionId, StatusMode, UploadChunkResponse,
    UploadSessionDto, UploadStatus, UserId, UserProfile,
};
use sha2::{Digest, Sha256};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use time::OffsetDateTime;
use tokio::net::TcpListener;
use url::Url;
use uuid::Uuid;

async fn spawn_tls_mock_server(app: Router) -> (Url, String) {
    #[allow(deprecated)]
    let _ = rustls::crypto::ring::default_provider().install_default();

    let certified = rcgen::generate_simple_self_signed(vec!["localhost".to_string()]).unwrap();
    let cert_der = certified.cert.der().to_vec();
    let fp = cert_sha256_fingerprint(&cert_der);
    let cert_pem = certified.cert.pem().into_bytes();
    let key_pem = certified.key_pair.serialize_pem().into_bytes();

    let tls_config = RustlsConfig::from_pem(cert_pem, key_pem).await.unwrap();
    let std_listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    std_listener.set_nonblocking(true).unwrap();
    let addr: SocketAddr = std_listener.local_addr().unwrap();
    drop(std_listener);

    // Bind again via tokio/axum_server
    let listener = TcpListener::bind(addr).await.unwrap();
    let actual_addr = listener.local_addr().unwrap();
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

fn sample_user_profile(user_id: UserId) -> UserProfile {
    UserProfile {
        id: user_id,
        username: "alice".to_string(),
        display_name: "Alice".to_string(),
        email: None,
        avatar_attachment_id: None,
        status_mode: StatusMode::Online,
        custom_status: None,
        status_expires_at: None,
        account_state: AccountState::Active,
        totp_enabled: false,
        roles: Vec::<RoleDto>::new(),
        created_at: OffsetDateTime::UNIX_EPOCH,
    }
}

#[tokio::test]
async fn single_flight_refresh_prevents_concurrent_401_stampede() {
    #[derive(Clone)]
    struct MockState {
        refresh_calls: Arc<AtomicUsize>,
        user_id: UserId,
        session_id: SessionId,
        device_id: DeviceId,
    }

    async fn handle_me(
        State(state): State<MockState>,
        headers: HeaderMap,
    ) -> Result<Json<UserProfile>, (StatusCode, Json<ApiError>)> {
        let auth = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if auth == "Bearer fresh-access-token" {
            Ok(Json(sample_user_profile(state.user_id)))
        } else {
            Err((
                StatusCode::UNAUTHORIZED,
                Json(ApiError::new(ErrorCode::Unauthorized, "token expired")),
            ))
        }
    }

    async fn handle_refresh(
        State(state): State<MockState>,
        Json(req): Json<RefreshRequest>,
    ) -> Result<Json<AuthTokens>, (StatusCode, Json<ApiError>)> {
        assert_eq!(req.refresh_token, "initial-refresh-token");
        state.refresh_calls.fetch_add(1, Ordering::SeqCst);
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        Ok(Json(AuthTokens {
            access_token: "fresh-access-token".to_string(),
            refresh_token: "fresh-refresh-token".to_string(),
            expires_in_secs: 900,
            session_id: state.session_id,
            device_id: state.device_id,
        }))
    }

    let state = MockState {
        refresh_calls: Arc::new(AtomicUsize::new(0)),
        user_id: UserId::new(),
        session_id: SessionId::new(),
        device_id: DeviceId::new(),
    };

    let app = Router::new()
        .route("/api/v1/me", get(handle_me))
        .route("/api/v1/auth/refresh", post(handle_refresh))
        .with_state(state.clone());

    let (base_url, fp) = spawn_tls_mock_server(app).await;
    let initial = StoredSessionTokens {
        access_token: "expired-access-token".to_string(),
        refresh_token: "initial-refresh-token".to_string(),
        session_id: state.session_id,
        device_id: state.device_id,
        user_id: Some(state.user_id),
        access_expires_at: None,
    };

    let client = Arc::new(
        GridHttpClient::new(base_url, TlsTrustPolicy::PinnedSha256(fp), Some(initial)).unwrap(),
    );

    let mut handles = Vec::new();
    for _ in 0..5 {
        let c = Arc::clone(&client);
        handles.push(tokio::spawn(async move { c.get_me().await }));
    }

    for h in handles {
        let profile = h.await.unwrap().expect("get_me should succeed after refresh");
        assert_eq!(profile.id, state.user_id);
    }

    assert_eq!(state.refresh_calls.load(Ordering::SeqCst), 1);
    let updated = client.tokens().await.unwrap();
    assert_eq!(updated.access_token, "fresh-access-token");
    assert_eq!(updated.refresh_token, "fresh-refresh-token");
}

#[tokio::test]
async fn upload_file_chunked_splits_chunks_and_completes_with_sha256() {
    #[derive(Clone)]
    struct UploadMockState {
        session_id: Uuid,
        attachment_id: AttachmentId,
        user_id: UserId,
        channel_id: ChannelId,
        chunks: Arc<Mutex<Vec<(u32, Vec<u8>)>>>,
        expected_sha256: Arc<Mutex<Option<String>>>,
    }

    async fn create_upload(
        State(state): State<UploadMockState>,
        Json(req): Json<CreateUploadRequest>,
    ) -> (StatusCode, Json<UploadSessionDto>) {
        *state.expected_sha256.lock().unwrap() = req.expected_sha256.clone();
        (
            StatusCode::CREATED,
            Json(UploadSessionDto {
                id: state.session_id,
                uploader_id: state.user_id,
                channel_id: req.channel_id,
                filename: req.filename,
                expected_size: req.expected_size,
                expected_sha256: req.expected_sha256,
                encryption: EncryptionMode::None,
                encryption_meta: None,
                chunk_size_bytes: 2048,
                total_chunks: 3,
                received_bytes: 0,
                received_chunks: vec![],
                status: UploadStatus::Pending,
                completed_attachment_id: None,
                expires_at: OffsetDateTime::UNIX_EPOCH,
                created_at: OffsetDateTime::UNIX_EPOCH,
            }),
        )
    }

    async fn put_chunk(
        State(state): State<UploadMockState>,
        Path((session_id, index)): Path<(Uuid, u32)>,
        body: Bytes,
    ) -> Json<UploadChunkResponse> {
        assert_eq!(session_id, state.session_id);
        let chunk_sha = hex::encode(Sha256::digest(&body));
        let size_bytes = body.len() as i64;
        state.chunks.lock().unwrap().push((index, body.to_vec()));
        Json(UploadChunkResponse {
            session_id,
            chunk_index: index,
            size_bytes,
            sha256: chunk_sha,
            received_bytes: size_bytes,
            total_chunks: 3,
            already_uploaded: false,
        })
    }

    async fn complete_upload(
        State(state): State<UploadMockState>,
        Path(session_id): Path<Uuid>,
    ) -> (StatusCode, Json<AttachmentDto>) {
        assert_eq!(session_id, state.session_id);
        let sha = state.expected_sha256.lock().unwrap().clone().unwrap();
        (
            StatusCode::CREATED,
            Json(AttachmentDto {
                id: state.attachment_id,
                channel_id: Some(state.channel_id),
                message_id: None,
                uploader_id: state.user_id,
                filename: "payload.bin".to_string(),
                detected_mime: Some("application/octet-stream".to_string()),
                size_bytes: 5120,
                sha256: sha,
                encryption: EncryptionMode::None,
                encryption_meta: None,
                has_thumbnail: false,
                width: None,
                height: None,
                is_avatar: false,
                created_at: OffsetDateTime::UNIX_EPOCH,
            }),
        )
    }

    let state = UploadMockState {
        session_id: Uuid::now_v7(),
        attachment_id: AttachmentId::new(),
        user_id: UserId::new(),
        channel_id: ChannelId::new(),
        chunks: Arc::new(Mutex::new(Vec::new())),
        expected_sha256: Arc::new(Mutex::new(None)),
    };

    let app = Router::new()
        .route("/api/v1/uploads", post(create_upload))
        .route("/api/v1/uploads/{id}/chunks/{index}", put(put_chunk))
        .route("/api/v1/uploads/{id}/complete", post(complete_upload))
        .with_state(state.clone());

    let (base_url, fp) = spawn_tls_mock_server(app).await;
    let tokens = StoredSessionTokens {
        access_token: "valid-token".to_string(),
        refresh_token: "refresh-token".to_string(),
        session_id: SessionId::new(),
        device_id: DeviceId::new(),
        user_id: Some(state.user_id),
        access_expires_at: None,
    };

    let client =
        GridHttpClient::new(base_url, TlsTrustPolicy::PinnedSha256(fp), Some(tokens)).unwrap();

    let payload: Vec<u8> = (0..5120).map(|i| (i % 251) as u8).collect();
    let expected_sha = hex::encode(Sha256::digest(&payload));

    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(tmp.path(), &payload).unwrap();

    let mut progress_events: Vec<UploadProgress> = Vec::new();
    let attachment = client
        .upload_file_chunked(
            Some(state.channel_id),
            "payload.bin",
            tmp.path(),
            None,
            None,
            |p| progress_events.push(p),
        )
        .await
        .unwrap();

    assert_eq!(attachment.id, state.attachment_id);
    assert_eq!(attachment.sha256, expected_sha);

    let recorded = state.chunks.lock().unwrap();
    assert_eq!(recorded.len(), 3);
    assert_eq!(recorded[0].0, 0);
    assert_eq!(recorded[0].1.len(), 2048);
    assert_eq!(recorded[1].0, 1);
    assert_eq!(recorded[1].1.len(), 2048);
    assert_eq!(recorded[2].0, 2);
    assert_eq!(recorded[2].1.len(), 1024);

    assert_eq!(progress_events.len(), 3);
    assert_eq!(progress_events[0].bytes_uploaded, 2048);
    assert_eq!(progress_events[1].bytes_uploaded, 4096);
    assert_eq!(progress_events[2].bytes_uploaded, 5120);
    assert_eq!(progress_events[2].total_bytes, 5120);
}

#[tokio::test]
async fn structured_api_error_preserves_code_and_message() {
    async fn handle_validation_error() -> (StatusCode, Json<ApiError>) {
        (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(ApiError::new(
                ErrorCode::Validation,
                "channel slug is invalid",
            )),
        )
    }

    let app = Router::new().route("/api/v1/me", get(handle_validation_error));
    let (base_url, fp) = spawn_tls_mock_server(app).await;
    let tokens = StoredSessionTokens {
        access_token: "valid-token".to_string(),
        refresh_token: "refresh-token".to_string(),
        session_id: SessionId::new(),
        device_id: DeviceId::new(),
        user_id: None,
        access_expires_at: None,
    };

    let client =
        GridHttpClient::new(base_url, TlsTrustPolicy::PinnedSha256(fp), Some(tokens)).unwrap();

    let err = client.get_me().await.unwrap_err();
    assert_eq!(
        err,
        ClientError::Http {
            status: 422,
            api: Some(ApiError::new(
                ErrorCode::Validation,
                "channel slug is invalid",
            )),
        }
    );
}

#[tokio::test]
async fn token_hook_receives_some_on_refresh_and_none_on_logout_and_revocation() {
    #[derive(Clone)]
    struct HookMockState {
        user_id: UserId,
        session_id: SessionId,
        device_id: DeviceId,
        revoke_refresh: Arc<std::sync::atomic::AtomicBool>,
    }

    async fn handle_me(
        State(state): State<HookMockState>,
        headers: HeaderMap,
    ) -> Result<Json<UserProfile>, (StatusCode, Json<ApiError>)> {
        let auth = headers
            .get(axum::http::header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if auth == "Bearer refreshed-access" {
            Ok(Json(sample_user_profile(state.user_id)))
        } else {
            Err((
                StatusCode::UNAUTHORIZED,
                Json(ApiError::new(ErrorCode::Unauthorized, "expired")),
            ))
        }
    }

    async fn handle_refresh(
        State(state): State<HookMockState>,
        Json(_req): Json<RefreshRequest>,
    ) -> Result<Json<AuthTokens>, (StatusCode, Json<ApiError>)> {
        if state.revoke_refresh.load(Ordering::SeqCst) {
            return Err((
                StatusCode::UNAUTHORIZED,
                Json(ApiError::new(ErrorCode::Unauthorized, "revoked")),
            ));
        }
        Ok(Json(AuthTokens {
            access_token: "refreshed-access".to_string(),
            refresh_token: "refreshed-refresh".to_string(),
            expires_in_secs: 900,
            session_id: state.session_id,
            device_id: state.device_id,
        }))
    }

    async fn handle_logout() -> StatusCode {
        StatusCode::NO_CONTENT
    }

    let state = HookMockState {
        user_id: UserId::new(),
        session_id: SessionId::new(),
        device_id: DeviceId::new(),
        revoke_refresh: Arc::new(std::sync::atomic::AtomicBool::new(false)),
    };

    let app = Router::new()
        .route("/api/v1/me", get(handle_me))
        .route("/api/v1/auth/refresh", post(handle_refresh))
        .route("/api/v1/auth/logout", post(handle_logout))
        .with_state(state.clone());

    let (base_url, fp) = spawn_tls_mock_server(app).await;
    let events: Arc<Mutex<Vec<Option<String>>>> = Arc::new(Mutex::new(Vec::new()));
    let events_hook = Arc::clone(&events);

    let initial = StoredSessionTokens {
        access_token: "old-access".to_string(),
        refresh_token: "old-refresh".to_string(),
        session_id: state.session_id,
        device_id: state.device_id,
        user_id: Some(state.user_id),
        access_expires_at: None,
    };

    let client = GridHttpClient::new(base_url, TlsTrustPolicy::PinnedSha256(fp), Some(initial))
        .unwrap()
        .with_token_hook(Arc::new(move |tokens| {
            events_hook
                .lock()
                .unwrap()
                .push(tokens.map(|t| t.access_token.clone()));
        }));

    // 1. 401 -> single-flight refresh -> hook gets Some("refreshed-access")
    let profile = client.get_me().await.unwrap();
    assert_eq!(profile.id, state.user_id);

    // 2. logout() -> hook gets None
    client.logout().await.unwrap();
    assert!(client.tokens().await.is_none());

    // 3. Re-seed tokens, mark refresh revoked -> 401 on refresh -> hook gets None
    client
        .set_tokens(Some(StoredSessionTokens {
            access_token: "expired-again".to_string(),
            refresh_token: "revoked-refresh".to_string(),
            session_id: state.session_id,
            device_id: state.device_id,
            user_id: Some(state.user_id),
            access_expires_at: None,
        }))
        .await;
    state.revoke_refresh.store(true, Ordering::SeqCst);
    let err = client.get_me().await.unwrap_err();
    assert_eq!(err, ClientError::AuthRequired);
    assert!(client.tokens().await.is_none());

    let recorded = events.lock().unwrap().clone();
    assert_eq!(
        recorded,
        vec![
            Some("refreshed-access".to_string()),
            None,
            Some("expired-again".to_string()),
            None,
        ]
    );
}

#[tokio::test]
async fn upload_file_chunked_rejects_sha256_mismatch() {
    let session_id = Uuid::now_v7();
    let user_id = UserId::new();
    let channel_id = ChannelId::new();

    let app = Router::new()
        .route(
            "/api/v1/uploads",
            post(move |Json(req): Json<CreateUploadRequest>| async move {
                (
                    StatusCode::CREATED,
                    Json(UploadSessionDto {
                        id: session_id,
                        uploader_id: user_id,
                        channel_id: req.channel_id,
                        filename: req.filename,
                        expected_size: req.expected_size,
                        expected_sha256: req.expected_sha256,
                        encryption: EncryptionMode::None,
                        encryption_meta: None,
                        chunk_size_bytes: 2048,
                        total_chunks: 1,
                        received_bytes: 0,
                        received_chunks: vec![],
                        status: UploadStatus::Pending,
                        completed_attachment_id: None,
                        expires_at: OffsetDateTime::UNIX_EPOCH,
                        created_at: OffsetDateTime::UNIX_EPOCH,
                    }),
                )
            }),
        )
        .route(
            "/api/v1/uploads/{id}/chunks/{index}",
            put(move |Path((sid, idx)): Path<(Uuid, u32)>, body: Bytes| async move {
                Json(UploadChunkResponse {
                    session_id: sid,
                    chunk_index: idx,
                    size_bytes: body.len() as i64,
                    sha256: "00".repeat(32),
                    received_bytes: body.len() as i64,
                    total_chunks: 1,
                    already_uploaded: false,
                })
            }),
        );

    let (base_url, fp) = spawn_tls_mock_server(app).await;
    let tokens = StoredSessionTokens {
        access_token: "valid-token".to_string(),
        refresh_token: "refresh-token".to_string(),
        session_id: SessionId::new(),
        device_id: DeviceId::new(),
        user_id: Some(user_id),
        access_expires_at: None,
    };
    let client =
        GridHttpClient::new(base_url, TlsTrustPolicy::PinnedSha256(fp), Some(tokens)).unwrap();

    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(tmp.path(), b"hello world").unwrap();

    let err = client
        .upload_file_chunked(Some(channel_id), "hello.txt", tmp.path(), None, None, |_| {})
        .await
        .unwrap_err();
    assert!(matches!(err, ClientError::Protocol(msg) if msg.contains("SHA-256 mismatch")));
}

#[tokio::test]
async fn download_attachment_to_writer_streams_bytes() {
    let attachment_id = AttachmentId::new();
    let payload: Vec<u8> = (0..10_000).map(|i| (i % 251) as u8).collect();
    let server_payload = payload.clone();

    let app = Router::new().route(
        "/api/v1/attachments/{id}",
        get(move || {
            let data = server_payload.clone();
            async move { (StatusCode::OK, data) }
        }),
    );

    let (base_url, fp) = spawn_tls_mock_server(app).await;
    let tokens = StoredSessionTokens {
        access_token: "valid-token".to_string(),
        refresh_token: "refresh-token".to_string(),
        session_id: SessionId::new(),
        device_id: DeviceId::new(),
        user_id: None,
        access_expires_at: None,
    };
    let client =
        GridHttpClient::new(base_url, TlsTrustPolicy::PinnedSha256(fp), Some(tokens)).unwrap();

    let mut out = Vec::new();
    let written = client
        .download_attachment_to_writer(attachment_id, &mut out)
        .await
        .unwrap();
    assert_eq!(written, payload.len() as u64);
    assert_eq!(out, payload);
}
