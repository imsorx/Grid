use crate::auth::crypto::{
    decode_totp_challenge_token, dummy_password_hash, encode_access_token,
    encode_totp_challenge_token, generate_refresh_token, hash_password, hash_token_sha256,
    verify_password,
};
use crate::auth::middleware::{AuthUser, ClientIp};
use crate::auth::totp::{decrypt_totp_secret, hash_recovery_code, verify_totp_code};
use crate::error::ServerError;
use crate::services::audit::record_audit;
use crate::services::events::{append_event, StoredEvent};
use crate::AppState;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use grid_proto::{
    validate_password, validate_username, AccountState, AuthTokens, DeviceId, DeviceInfoInput,
    LoginRequest, LoginResponse, LogoutRequest, Permission, RefreshRequest, RegisterRequest,
    RegisterResponse, RoleDto, RoleId, ServerFrame, SessionId, StatusMode, TotpVerifyRequest,
    UserId, UserProfile, UserSummary,
};
use sqlx::{PgConnection, Row};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

const MAX_DEVICE_NAME_CHARS: usize = 128;
const MAX_DEVICE_PLATFORM_CHARS: usize = 64;
const MAX_DISPLAY_NAME_CHARS: usize = 64;
const MAX_EMAIL_CHARS: usize = 254;
const DEFAULT_CHANNEL_SLUG: &str = "general";

pub(crate) fn validate_device(device: &DeviceInfoInput) -> Result<(String, String), ServerError> {
    let name = device.name.trim();
    if name.is_empty() || name.chars().count() > MAX_DEVICE_NAME_CHARS {
        return Err(ServerError::Validation(format!(
            "device name must be 1-{MAX_DEVICE_NAME_CHARS} characters"
        )));
    }
    let platform = device.platform.trim();
    if platform.is_empty() || platform.chars().count() > MAX_DEVICE_PLATFORM_CHARS {
        return Err(ServerError::Validation(format!(
            "device platform must be 1-{MAX_DEVICE_PLATFORM_CHARS} characters"
        )));
    }
    Ok((name.to_string(), platform.to_string()))
}

pub(crate) fn validate_display_name(raw: &str) -> Result<String, ServerError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.chars().count() > MAX_DISPLAY_NAME_CHARS {
        return Err(ServerError::Validation(format!(
            "display name must be 1-{MAX_DISPLAY_NAME_CHARS} characters"
        )));
    }
    Ok(trimmed.to_string())
}

pub(crate) fn normalize_email(raw: Option<&str>) -> Result<Option<String>, ServerError> {
    match raw.map(str::trim).filter(|s| !s.is_empty()) {
        None => Ok(None),
        Some(email) => {
            if email.len() > MAX_EMAIL_CHARS
                || email.chars().any(char::is_whitespace)
                || !email.contains('@')
                || email.starts_with('@')
                || email.ends_with('@')
            {
                return Err(ServerError::Validation("invalid email address".to_string()));
            }
            Ok(Some(email.to_string()))
        }
    }
}

pub(crate) fn parse_account_state(raw: &str) -> Result<AccountState, ServerError> {
    match raw {
        "active" => Ok(AccountState::Active),
        "pending" => Ok(AccountState::Pending),
        "banned" => Ok(AccountState::Banned),
        "deactivated" => Ok(AccountState::Deactivated),
        other => Err(ServerError::Internal(format!(
            "unknown account_state in database: {other}"
        ))),
    }
}

pub(crate) fn parse_status_mode(raw: &str) -> Result<StatusMode, ServerError> {
    match raw {
        "online" => Ok(StatusMode::Online),
        "idle" => Ok(StatusMode::Idle),
        "dnd" => Ok(StatusMode::Dnd),
        "invisible" => Ok(StatusMode::Invisible),
        other => Err(ServerError::Internal(format!(
            "unknown status_mode in database: {other}"
        ))),
    }
}

pub(crate) fn status_mode_str(mode: StatusMode) -> &'static str {
    match mode {
        StatusMode::Online => "online",
        StatusMode::Idle => "idle",
        StatusMode::Dnd => "dnd",
        StatusMode::Invisible => "invisible",
    }
}

pub(crate) fn account_state_error(state: AccountState) -> ServerError {
    match state {
        AccountState::Pending => {
            ServerError::Forbidden("account is pending admin approval".to_string())
        }
        AccountState::Banned => ServerError::Forbidden("account is banned".to_string()),
        AccountState::Deactivated => ServerError::Forbidden("account is deactivated".to_string()),
        AccountState::Active => ServerError::Internal("unexpected active account error".to_string()),
    }
}

pub(crate) fn is_unique_violation(err: &sqlx::Error) -> bool {
    err.as_database_error().and_then(|d| d.code()).as_deref() == Some("23505")
}

pub(crate) async fn issue_device_and_session(
    conn: &mut PgConnection,
    state: &AppState,
    user_id: Uuid,
    device_name: &str,
    device_platform: &str,
    ip_addr: Option<&str>,
) -> Result<AuthTokens, ServerError> {
    let device_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO devices (id, user_id, name, platform) \
         VALUES ($1, $2, $3, $4)",
    )
    .bind(device_id)
    .bind(user_id)
    .bind(device_name)
    .bind(device_platform)
    .execute(&mut *conn)
    .await?;

    let token_family_id = Uuid::now_v7();
    insert_session_row(conn, state, user_id, device_id, token_family_id, ip_addr).await
}

async fn insert_session_row(
    conn: &mut PgConnection,
    state: &AppState,
    user_id: Uuid,
    device_id: Uuid,
    token_family_id: Uuid,
    ip_addr: Option<&str>,
) -> Result<AuthTokens, ServerError> {
    let session_id = Uuid::now_v7();
    let refresh_token = generate_refresh_token();
    let refresh_hash = hash_token_sha256(&refresh_token);
    let expires_at = OffsetDateTime::now_utc() + Duration::days(state.config.refresh_ttl_days);

    sqlx::query(
        "INSERT INTO sessions (id, user_id, device_id, refresh_token_hash, token_family_id, expires_at, last_ip) \
         VALUES ($1, $2, $3, $4, $5, $6, $7)",
    )
    .bind(session_id)
    .bind(user_id)
    .bind(device_id)
    .bind(&refresh_hash)
    .bind(token_family_id)
    .bind(expires_at)
    .bind(ip_addr)
    .execute(&mut *conn)
    .await?;

    let uid = UserId::from_uuid(user_id);
    let sid = SessionId::from_uuid(session_id);
    let did = DeviceId::from_uuid(device_id);
    let access_token = encode_access_token(
        uid,
        sid,
        did,
        &state.config.jwt_secret,
        state.config.access_ttl_secs,
    )?;

    Ok(AuthTokens {
        access_token,
        refresh_token,
        expires_in_secs: state.config.access_ttl_secs,
        session_id: sid,
        device_id: did,
    })
}

pub(crate) async fn load_user_profile(
    conn: &mut PgConnection,
    user_id: Uuid,
) -> Result<UserProfile, ServerError> {
    let row = sqlx::query(
        "SELECT id, username::text AS username, display_name, email::text AS email, \
                avatar_attachment_id, status_mode::text AS status_mode, custom_status, \
                status_expires_at, account_state::text AS account_state, totp_enabled, created_at \
         FROM users \
         WHERE id = $1",
    )
    .bind(user_id)
    .fetch_optional(&mut *conn)
    .await?
    .ok_or_else(|| ServerError::NotFound("user not found".to_string()))?;

    let role_rows = sqlx::query(
        "SELECT r.id, r.name, r.color, r.position, r.permissions, r.is_default, r.is_system, r.created_at \
         FROM roles r \
         JOIN role_assignments ra ON ra.role_id = r.id \
         WHERE ra.user_id = $1 \
         ORDER BY r.position DESC, r.name ASC",
    )
    .bind(user_id)
    .fetch_all(&mut *conn)
    .await?;

    let roles = role_rows
        .into_iter()
        .map(|r| {
            let perms_raw: i64 = r.get("permissions");
            RoleDto {
                id: RoleId::from_uuid(r.get("id")),
                name: r.get("name"),
                color: r.get("color"),
                position: r.get("position"),
                permissions: Permission::from_bits_truncate(perms_raw as u64),
                is_default: r.get("is_default"),
                is_system: r.get("is_system"),
                created_at: r.get("created_at"),
            }
        })
        .collect();

    Ok(UserProfile {
        id: UserId::from_uuid(row.get("id")),
        username: row.get("username"),
        display_name: row.get("display_name"),
        email: row.get("email"),
        avatar_attachment_id: row
            .get::<Option<Uuid>, _>("avatar_attachment_id")
            .map(grid_proto::AttachmentId::from_uuid),
        status_mode: parse_status_mode(&row.get::<String, _>("status_mode"))?,
        custom_status: row.get("custom_status"),
        status_expires_at: row.get("status_expires_at"),
        account_state: parse_account_state(&row.get::<String, _>("account_state"))?,
        totp_enabled: row.get("totp_enabled"),
        roles,
        created_at: row.get("created_at"),
    })
}

/// Verifies a TOTP code or atomically consumes a single-use recovery code.
/// Returns `Ok(Some(used_recovery_code))` on match, `Ok(None)` on invalid code.
pub(crate) async fn verify_totp_or_recovery_code(
    conn: &mut PgConnection,
    user_id: Uuid,
    username: &str,
    secret_enc: &[u8],
    master_key: &[u8; 32],
    code: &str,
) -> Result<Option<bool>, ServerError> {
    let secret_bytes = decrypt_totp_secret(secret_enc, master_key)?;
    if verify_totp_code(&secret_bytes, username, code)? {
        return Ok(Some(false));
    }

    let code_hash = hash_recovery_code(code);
    let consumed: Option<Uuid> = sqlx::query_scalar(
        "UPDATE user_recovery_codes \
         SET used_at = now() \
         WHERE id = ( \
             SELECT id FROM user_recovery_codes \
             WHERE user_id = $1 AND code_hash = $2 AND used_at IS NULL \
             LIMIT 1 \
             FOR UPDATE \
         ) \
         RETURNING id",
    )
    .bind(user_id)
    .bind(&code_hash)
    .fetch_optional(&mut *conn)
    .await?;

    if consumed.is_some() {
        Ok(Some(true))
    } else {
        Ok(None)
    }
}

pub(crate) async fn append_session_revoked_event(
    conn: &mut PgConnection,
    user_id: Uuid,
    session_id: Uuid,
    reason: &str,
) -> Result<StoredEvent, ServerError> {
    let payload = serde_json::to_value(ServerFrame::SessionRevoked {
        session_id: SessionId::from_uuid(session_id),
        reason: reason.to_string(),
    })
    .map_err(|err| ServerError::Internal(format!("failed to serialize session_revoked: {err}")))?;

    let seq = append_event(
        conn,
        None,
        "user",
        Some(user_id),
        "session_revoked",
        payload.clone(),
    )
    .await?;

    Ok(StoredEvent {
        seq,
        channel_id: None,
        scope: "user".to_string(),
        scope_id: Some(user_id),
        event_type: "session_revoked".to_string(),
        payload,
    })
}

pub async fn register(
    State(state): State<AppState>,
    ClientIp(ip_addr): ClientIp,
    Json(req): Json<RegisterRequest>,
) -> Result<(StatusCode, Json<RegisterResponse>), ServerError> {
    validate_username(&req.username).map_err(|err| ServerError::Validation(err.to_string()))?;
    validate_password(&req.password).map_err(|err| ServerError::Validation(err.to_string()))?;
    let (device_name, device_platform) = validate_device(&req.device)?;
    let display_name = match req.display_name.as_deref() {
        Some(raw) if !raw.trim().is_empty() => validate_display_name(raw)?,
        _ => req.username.clone(),
    };
    let email = normalize_email(req.email.as_deref())?;
    let invite_code = req
        .invite_code
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let password_hash = hash_password(req.password).await?;

    let mut tx = state.pool.begin().await?;
    let mode_raw: String =
        sqlx::query_scalar("SELECT registration_mode::text FROM workspace_settings WHERE id = 1")
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| ServerError::NotFound("workspace is not initialized".to_string()))?;

    let invite_role_id: Option<Uuid> = match (mode_raw.as_str(), invite_code.as_deref()) {
        ("invite_only", None) => {
            return Err(ServerError::Forbidden(
                "registration requires a valid invite code".to_string(),
            ));
        }
        (_, Some(code)) => {
            let invite = sqlx::query(
                "SELECT id, role_id, max_uses, uses, expires_at, revoked_at \
                 FROM invites \
                 WHERE code = $1 \
                 FOR UPDATE",
            )
            .bind(code)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or_else(|| ServerError::Forbidden("invalid invite code".to_string()))?;

            if invite.get::<Option<OffsetDateTime>, _>("revoked_at").is_some() {
                return Err(ServerError::Forbidden(
                    "invite code has been revoked".to_string(),
                ));
            }
            if let Some(expires_at) = invite.get::<Option<OffsetDateTime>, _>("expires_at") {
                if expires_at <= OffsetDateTime::now_utc() {
                    return Err(ServerError::Forbidden("invite code has expired".to_string()));
                }
            }
            let uses: i32 = invite.get("uses");
            if let Some(max_uses) = invite.get::<Option<i32>, _>("max_uses") {
                if uses >= max_uses {
                    return Err(ServerError::Forbidden(
                        "invite code has reached its maximum uses".to_string(),
                    ));
                }
            }

            let invite_id: Uuid = invite.get("id");
            sqlx::query("UPDATE invites SET uses = uses + 1 WHERE id = $1")
                .bind(invite_id)
                .execute(&mut *tx)
                .await?;

            invite.get("role_id")
        }
        ("admin_approval" | "open", None) => None,
        (other, _) => {
            return Err(ServerError::Internal(format!(
                "unknown registration_mode in database: {other}"
            )));
        }
    };

    let (account_state, account_state_sql) = if mode_raw == "admin_approval" {
        (AccountState::Pending, "pending")
    } else {
        (AccountState::Active, "active")
    };

    let user_id = Uuid::now_v7();
    sqlx::query(
        "INSERT INTO users (id, username, display_name, email, password_hash, account_state) \
         VALUES ($1, $2, $3, $4, $5, $6::account_state)",
    )
    .bind(user_id)
    .bind(&req.username)
    .bind(&display_name)
    .bind(&email)
    .bind(&password_hash)
    .bind(account_state_sql)
    .execute(&mut *tx)
    .await
    .map_err(|err| {
        if is_unique_violation(&err) {
            ServerError::Conflict("username or email already exists".to_string())
        } else {
            ServerError::Database(err)
        }
    })?;

    let role_id: Uuid = match invite_role_id {
        Some(id) => id,
        None => sqlx::query_scalar(
            "SELECT id FROM roles \
             WHERE is_default = TRUE OR name = 'Member' \
             ORDER BY is_default DESC, position DESC \
             LIMIT 1",
        )
        .fetch_optional(&mut *tx)
        .await?
        .ok_or_else(|| ServerError::Internal("default Member role is missing".to_string()))?,
    };

    sqlx::query(
        "INSERT INTO role_assignments (user_id, role_id) \
         VALUES ($1, $2) \
         ON CONFLICT (user_id, role_id) DO NOTHING",
    )
    .bind(user_id)
    .bind(role_id)
    .execute(&mut *tx)
    .await?;

    let general_channel_id: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM channels WHERE slug = $1 LIMIT 1")
            .bind(DEFAULT_CHANNEL_SLUG)
            .fetch_optional(&mut *tx)
            .await?;
    if let Some(cid) = general_channel_id {
        sqlx::query(
            "INSERT INTO channel_members (channel_id, user_id) \
             VALUES ($1, $2) \
             ON CONFLICT (channel_id, user_id) DO NOTHING",
        )
        .bind(cid)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    }

    let tokens = if account_state == AccountState::Active {
        Some(
            issue_device_and_session(
                &mut tx,
                &state,
                user_id,
                &device_name,
                &device_platform,
                ip_addr.as_deref(),
            )
            .await?,
        )
    } else {
        None
    };

    record_audit(
        &mut *tx,
        Some(UserId::from_uuid(user_id)),
        "auth.register",
        "user",
        Some(user_id.to_string()),
        serde_json::json!({
            "registration_mode": mode_raw,
            "account_state": account_state_sql,
            "used_invite": invite_code.is_some(),
        }),
        ip_addr,
        tokens.as_ref().map(|t| t.device_id),
    )
    .await?;

    tx.commit().await?;

    Ok((
        StatusCode::CREATED,
        Json(RegisterResponse {
            account_state,
            user: UserSummary {
                id: UserId::from_uuid(user_id),
                username: req.username,
                display_name,
                avatar_attachment_id: None,
                status_mode: StatusMode::Online,
                custom_status: None,
                account_state,
            },
            tokens,
        }),
    ))
}

pub async fn login(
    State(state): State<AppState>,
    ClientIp(ip_addr): ClientIp,
    Json(req): Json<LoginRequest>,
) -> Result<Json<LoginResponse>, ServerError> {
    let (device_name, device_platform) = validate_device(&req.device)?;

    let row = sqlx::query(
        "SELECT id, password_hash \
         FROM users \
         WHERE username = $1::citext",
    )
    .bind(req.username.trim())
    .fetch_optional(&state.pool)
    .await?;

    let Some(row) = row else {
        let dummy_hash = dummy_password_hash().await?;
        let _ = verify_password(req.password, dummy_hash.to_string()).await?;
        return Err(ServerError::Unauthorized("invalid credentials".to_string()));
    };

    let user_id: Uuid = row.get("id");
    let password_hash: String = row.get("password_hash");
    if !verify_password(req.password, password_hash).await? {
        return Err(ServerError::Unauthorized("invalid credentials".to_string()));
    }

    let mut tx = state.pool.begin().await?;
    let locked = sqlx::query(
        "SELECT account_state::text AS account_state, totp_enabled \
         FROM users \
         WHERE id = $1 \
         FOR UPDATE",
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::Unauthorized("invalid credentials".to_string()))?;

    let account_state = parse_account_state(&locked.get::<String, _>("account_state"))?;
    if account_state != AccountState::Active {
        return Err(account_state_error(account_state));
    }

    let totp_enabled: bool = locked.get("totp_enabled");
    if totp_enabled {
        let challenge = encode_totp_challenge_token(
            UserId::from_uuid(user_id),
            &device_name,
            &device_platform,
            &state.config.jwt_secret,
        )?;
        tx.commit().await?;
        return Ok(Json(LoginResponse {
            totp_required: true,
            totp_challenge: Some(challenge),
            tokens: None,
            user: None,
        }));
    }

    let tokens = issue_device_and_session(
        &mut tx,
        &state,
        user_id,
        &device_name,
        &device_platform,
        ip_addr.as_deref(),
    )
    .await?;
    let profile = load_user_profile(&mut tx, user_id).await?;
    record_audit(
        &mut *tx,
        Some(UserId::from_uuid(user_id)),
        "auth.login",
        "session",
        Some(tokens.session_id.to_string()),
        serde_json::json!({ "device_platform": device_platform }),
        ip_addr,
        Some(tokens.device_id),
    )
    .await?;
    tx.commit().await?;

    Ok(Json(LoginResponse {
        totp_required: false,
        totp_challenge: None,
        tokens: Some(tokens),
        user: Some(profile),
    }))
}

pub async fn totp_verify(
    State(state): State<AppState>,
    ClientIp(ip_addr): ClientIp,
    Json(req): Json<TotpVerifyRequest>,
) -> Result<Json<LoginResponse>, ServerError> {
    let challenge = decode_totp_challenge_token(&req.challenge_token, &state.config.jwt_secret)?;
    if state.totp_challenges.is_consumed(challenge.jti) {
        return Err(ServerError::Unauthorized(
            "2FA challenge has already been used".to_string(),
        ));
    }
    let user_id = challenge.user_id.as_uuid();

    let mut tx = state.pool.begin().await?;
    let row = sqlx::query(
        "SELECT username::text AS username, account_state::text AS account_state, \
                totp_enabled, totp_secret_enc \
         FROM users \
         WHERE id = $1 \
         FOR UPDATE",
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::Unauthorized("invalid 2FA challenge".to_string()))?;

    let account_state = parse_account_state(&row.get::<String, _>("account_state"))?;
    if account_state != AccountState::Active {
        return Err(account_state_error(account_state));
    }

    let totp_enabled: bool = row.get("totp_enabled");
    let secret_enc: Option<Vec<u8>> = row.get("totp_secret_enc");
    let secret_enc = match (totp_enabled, secret_enc) {
        (true, Some(bytes)) => bytes,
        _ => {
            return Err(ServerError::Unauthorized(
                "2FA is not enabled for this account".to_string(),
            ));
        }
    };

    let username: String = row.get("username");
    let used_recovery_code = verify_totp_or_recovery_code(
        &mut tx,
        user_id,
        &username,
        &secret_enc,
        &state.config.master_key,
        &req.code,
    )
    .await?
    .ok_or_else(|| ServerError::Unauthorized("invalid 2FA code".to_string()))?;

    let tokens = issue_device_and_session(
        &mut tx,
        &state,
        user_id,
        &challenge.device_name,
        &challenge.device_platform,
        ip_addr.as_deref(),
    )
    .await?;
    let profile = load_user_profile(&mut tx, user_id).await?;
    record_audit(
        &mut *tx,
        Some(UserId::from_uuid(user_id)),
        "auth.totp_verify",
        "session",
        Some(tokens.session_id.to_string()),
        serde_json::json!({ "used_recovery_code": used_recovery_code }),
        ip_addr,
        Some(tokens.device_id),
    )
    .await?;

    if !state
        .totp_challenges
        .consume(challenge.jti, challenge.expires_at)
    {
        return Err(ServerError::Unauthorized(
            "2FA challenge has already been used".to_string(),
        ));
    }

    tx.commit().await?;

    Ok(Json(LoginResponse {
        totp_required: false,
        totp_challenge: None,
        tokens: Some(tokens),
        user: Some(profile),
    }))
}

pub async fn refresh(
    State(state): State<AppState>,
    ClientIp(ip_addr): ClientIp,
    Json(req): Json<RefreshRequest>,
) -> Result<Json<AuthTokens>, ServerError> {
    let token_hash = hash_token_sha256(&req.refresh_token);

    let mut tx = state.pool.begin().await?;
    let row = sqlx::query(
        "SELECT s.id, s.user_id, s.device_id, s.token_family_id, s.expires_at, s.revoked_at, \
                u.account_state::text AS account_state, d.revoked_at AS device_revoked_at \
         FROM sessions s \
         JOIN users u ON u.id = s.user_id \
         JOIN devices d ON d.id = s.device_id \
         WHERE s.refresh_token_hash = $1 \
         FOR UPDATE OF s",
    )
    .bind(&token_hash)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::Unauthorized("invalid refresh token".to_string()))?;

    let session_id: Uuid = row.get("id");
    let user_id: Uuid = row.get("user_id");
    let device_id: Uuid = row.get("device_id");
    let token_family_id: Uuid = row.get("token_family_id");
    let expires_at: OffsetDateTime = row.get("expires_at");
    let revoked_at: Option<OffsetDateTime> = row.get("revoked_at");
    let device_revoked_at: Option<OffsetDateTime> = row.get("device_revoked_at");
    let account_state = parse_account_state(&row.get::<String, _>("account_state"))?;

    if account_state != AccountState::Active {
        return Err(account_state_error(account_state));
    }

    if revoked_at.is_some() {
        let mut revoked_ids: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE sessions \
             SET revoked_at = now() \
             WHERE token_family_id = $1 AND revoked_at IS NULL \
             RETURNING id",
        )
        .bind(token_family_id)
        .fetch_all(&mut *tx)
        .await?;

        if revoked_ids.is_empty() {
            revoked_ids.push(session_id);
        }

        let mut events = Vec::with_capacity(revoked_ids.len());
        for revoked_sid in &revoked_ids {
            events.push(
                append_session_revoked_event(&mut tx, user_id, *revoked_sid, "token_reuse").await?,
            );
        }

        record_audit(
            &mut *tx,
            Some(UserId::from_uuid(user_id)),
            "auth.refresh_reuse_detected",
            "session_family",
            Some(token_family_id.to_string()),
            serde_json::json!({
                "replayed_session_id": session_id.to_string(),
                "revoked_session_count": revoked_ids.len(),
            }),
            ip_addr,
            Some(DeviceId::from_uuid(device_id)),
        )
        .await?;

        // Must commit before returning Unauthorized so family revocation persists.
        tx.commit().await?;
        for ev in events {
            state.event_hub.publish(ev);
        }
        return Err(ServerError::Unauthorized(
            "refresh token reuse detected; session family revoked".to_string(),
        ));
    }

    if device_revoked_at.is_some() || expires_at <= OffsetDateTime::now_utc() {
        return Err(ServerError::Unauthorized(
            "refresh token expired or device revoked".to_string(),
        ));
    }

    sqlx::query("UPDATE sessions SET revoked_at = now() WHERE id = $1")
        .bind(session_id)
        .execute(&mut *tx)
        .await?;

    sqlx::query("UPDATE devices SET last_seen_at = now() WHERE id = $1")
        .bind(device_id)
        .execute(&mut *tx)
        .await?;

    let tokens = insert_session_row(
        &mut tx,
        &state,
        user_id,
        device_id,
        token_family_id,
        ip_addr.as_deref(),
    )
    .await?;

    tx.commit().await?;
    Ok(Json(tokens))
}

pub async fn logout(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    body: Bytes,
) -> Result<StatusCode, ServerError> {
    let req: LogoutRequest = if body.is_empty() {
        LogoutRequest::default()
    } else {
        serde_json::from_slice(&body)
            .map_err(|err| ServerError::Validation(format!("invalid logout payload: {err}")))?
    };

    let user_id = auth.user_id.as_uuid();
    let current_sid = auth.session_id.as_uuid();

    let mut tx = state.pool.begin().await?;
    let mut revoked_ids: Vec<Uuid> = sqlx::query_scalar(
        "UPDATE sessions \
         SET revoked_at = now() \
         WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL \
         RETURNING id",
    )
    .bind(current_sid)
    .bind(user_id)
    .fetch_all(&mut *tx)
    .await?;

    if let Some(refresh_token) = req
        .refresh_token
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        let refresh_hash = hash_token_sha256(refresh_token);
        let extra: Vec<Uuid> = sqlx::query_scalar(
            "UPDATE sessions \
             SET revoked_at = now() \
             WHERE refresh_token_hash = $1 AND user_id = $2 AND revoked_at IS NULL \
             RETURNING id",
        )
        .bind(&refresh_hash)
        .bind(user_id)
        .fetch_all(&mut *tx)
        .await?;
        revoked_ids.extend(extra);
    }

    let mut events = Vec::with_capacity(revoked_ids.len());
    for sid in &revoked_ids {
        events.push(append_session_revoked_event(&mut tx, user_id, *sid, "logout").await?);
    }

    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "auth.logout",
        "session",
        Some(current_sid.to_string()),
        serde_json::json!({ "revoked_count": revoked_ids.len() }),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    for ev in events {
        state.event_hub.publish(ev);
    }

    Ok(StatusCode::NO_CONTENT)
}
