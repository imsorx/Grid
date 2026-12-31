use crate::auth::crypto::verify_password;
use crate::auth::middleware::{AuthUser, ClientIp};
use crate::auth::totp::{
    build_otpauth_uri, encrypt_totp_secret, generate_recovery_codes, generate_totp_secret,
};
use crate::error::ServerError;
use crate::routes::auth::{
    append_session_revoked_event, is_unique_violation, load_user_profile, normalize_email,
    status_mode_str, validate_display_name, verify_totp_or_recovery_code,
};
use crate::services::audit::record_audit;
use crate::services::events::{append_event, StoredEvent};
use crate::AppState;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::Json;
use grid_proto::{
    DeviceId, ServerFrame, SessionDto, SessionId, TotpDisableRequest, TotpEnableRequest,
    TotpEnableResponse, TotpSetupResponse, UpdateMeRequest, UserProfile,
};
use sqlx::Row;
use uuid::Uuid;

const MAX_CUSTOM_STATUS_CHARS: usize = 128;

pub async fn get_me(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<UserProfile>, ServerError> {
    let mut conn = state.pool.acquire().await?;
    let profile = load_user_profile(&mut conn, auth.user_id.as_uuid()).await?;
    Ok(Json(profile))
}

pub async fn update_me(
    State(state): State<AppState>,
    auth: AuthUser,
    Json(req): Json<UpdateMeRequest>,
) -> Result<Json<UserProfile>, ServerError> {
    let new_display_name = match req.display_name.as_deref() {
        Some(raw) => Some(validate_display_name(raw)?),
        None => None,
    };
    let new_email: Option<Option<String>> = match req.email {
        None => None,
        Some(None) => Some(None),
        Some(Some(raw)) => Some(normalize_email(Some(&raw))?),
    };
    let new_custom_status: Option<Option<String>> = match req.custom_status {
        None => None,
        Some(None) => Some(None),
        Some(Some(raw)) => {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                Some(None)
            } else if trimmed.chars().count() > MAX_CUSTOM_STATUS_CHARS {
                return Err(ServerError::Validation(format!(
                    "custom status must be at most {MAX_CUSTOM_STATUS_CHARS} characters"
                )));
            } else {
                Some(Some(trimmed.to_string()))
            }
        }
    };

    let mut tx = state.pool.begin().await?;
    let current = sqlx::query(
        "SELECT display_name, email::text AS email, status_mode::text AS status_mode, \
                custom_status, status_expires_at \
         FROM users \
         WHERE id = $1 \
         FOR UPDATE",
    )
    .bind(auth.user_id.as_uuid())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::NotFound("user not found".to_string()))?;

    let old_status_mode: String = current.get("status_mode");
    let old_custom_status: Option<String> = current.get("custom_status");
    let display_name = new_display_name.unwrap_or_else(|| current.get("display_name"));
    let email: Option<String> = new_email.unwrap_or_else(|| current.get("email"));
    let status_mode_sql = match req.status_mode {
        Some(mode) => status_mode_str(mode).to_string(),
        None => old_status_mode.clone(),
    };
    let custom_status: Option<String> =
        new_custom_status.unwrap_or_else(|| old_custom_status.clone());
    let status_expires_at = req
        .status_expires_at
        .unwrap_or_else(|| current.get("status_expires_at"));
    let presence_changed = status_mode_sql != old_status_mode || custom_status != old_custom_status;

    sqlx::query(
        "UPDATE users \
         SET display_name = $1, \
             email = $2, \
             status_mode = $3::status_mode, \
             custom_status = $4, \
             status_expires_at = $5, \
             updated_at = now() \
         WHERE id = $6",
    )
    .bind(&display_name)
    .bind(&email)
    .bind(&status_mode_sql)
    .bind(&custom_status)
    .bind(status_expires_at)
    .bind(auth.user_id.as_uuid())
    .execute(&mut *tx)
    .await
    .map_err(|err| {
        if is_unique_violation(&err) {
            ServerError::Conflict("email is already in use".to_string())
        } else {
            ServerError::Database(err)
        }
    })?;

    let profile = load_user_profile(&mut tx, auth.user_id.as_uuid()).await?;
    let presence_event = if presence_changed {
        let frame = ServerFrame::PresenceUpdated {
            user_id: auth.user_id,
            status_mode: profile.status_mode,
            custom_status: profile.custom_status.clone(),
        };
        let payload = serde_json::to_value(&frame).map_err(|err| {
            ServerError::Internal(format!("failed to serialize presence_updated: {err}"))
        })?;
        let seq = append_event(
            &mut *tx,
            None,
            "workspace",
            None,
            "presence_updated",
            payload.clone(),
        )
        .await?;
        Some(StoredEvent {
            seq,
            channel_id: None,
            scope: "workspace".to_string(),
            scope_id: None,
            event_type: "presence_updated".to_string(),
            payload,
        })
    } else {
        None
    };

    tx.commit().await?;
    if let Some(ev) = presence_event {
        state.event_hub.publish(ev);
    }
    Ok(Json(profile))
}

pub async fn list_sessions(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<Vec<SessionDto>>, ServerError> {
    let current_sid = auth.session_id.as_uuid();
    let rows = sqlx::query(
        "SELECT s.id, s.device_id, d.name AS device_name, d.platform, s.last_ip, \
                d.last_seen_at, s.created_at \
         FROM sessions s \
         JOIN devices d ON d.id = s.device_id \
         WHERE s.user_id = $1 \
           AND s.revoked_at IS NULL \
           AND s.expires_at > now() \
           AND d.revoked_at IS NULL \
         ORDER BY d.last_seen_at DESC, s.created_at DESC",
    )
    .bind(auth.user_id.as_uuid())
    .fetch_all(&state.pool)
    .await?;

    let sessions = rows
        .into_iter()
        .map(|r| {
            let sid: Uuid = r.get("id");
            SessionDto {
                id: SessionId::from_uuid(sid),
                device_id: DeviceId::from_uuid(r.get("device_id")),
                device_name: r.get("device_name"),
                platform: r.get("platform"),
                last_ip: r.get("last_ip"),
                last_seen_at: r.get("last_seen_at"),
                created_at: r.get("created_at"),
                is_current: sid == current_sid,
            }
        })
        .collect();

    Ok(Json(sessions))
}

pub async fn revoke_session(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Path(target_session_id): Path<SessionId>,
) -> Result<StatusCode, ServerError> {
    let user_id = auth.user_id.as_uuid();
    let target_sid = target_session_id.as_uuid();

    let mut tx = state.pool.begin().await?;
    let row = sqlx::query(
        "UPDATE sessions \
         SET revoked_at = now() \
         WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL \
         RETURNING id, device_id",
    )
    .bind(target_sid)
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::NotFound("session not found".to_string()))?;

    let device_id: Uuid = row.get("device_id");
    sqlx::query(
        "UPDATE devices \
         SET revoked_at = now() \
         WHERE id = $1 \
           AND revoked_at IS NULL \
           AND NOT EXISTS ( \
               SELECT 1 FROM sessions WHERE device_id = $1 AND revoked_at IS NULL \
           )",
    )
    .bind(device_id)
    .execute(&mut *tx)
    .await?;

    let event = append_session_revoked_event(&mut tx, user_id, target_sid, "user_revoked").await?;
    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "auth.session_revoked",
        "session",
        Some(target_sid.to_string()),
        serde_json::json!({ "device_id": device_id.to_string() }),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    state.event_hub.publish(event);
    Ok(StatusCode::NO_CONTENT)
}

pub async fn totp_setup(
    State(state): State<AppState>,
    auth: AuthUser,
) -> Result<Json<TotpSetupResponse>, ServerError> {
    let (secret_bytes, secret_base32) = generate_totp_secret()?;
    let secret_enc = encrypt_totp_secret(&secret_bytes, &state.config.master_key)?;

    let mut tx = state.pool.begin().await?;
    let row = sqlx::query(
        "SELECT username::text AS username, totp_enabled \
         FROM users \
         WHERE id = $1 \
         FOR UPDATE",
    )
    .bind(auth.user_id.as_uuid())
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::NotFound("user not found".to_string()))?;

    if row.get::<bool, _>("totp_enabled") {
        return Err(ServerError::Conflict("TOTP is already enabled".to_string()));
    }
    let username: String = row.get("username");
    let otpauth_uri = build_otpauth_uri(&secret_bytes, &username)?;

    sqlx::query(
        "UPDATE users \
         SET totp_secret_enc = $1, totp_enabled = FALSE, updated_at = now() \
         WHERE id = $2",
    )
    .bind(&secret_enc)
    .bind(auth.user_id.as_uuid())
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;

    Ok(Json(TotpSetupResponse {
        secret_base32,
        otpauth_uri,
    }))
}

pub async fn totp_enable(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Json(req): Json<TotpEnableRequest>,
) -> Result<Json<TotpEnableResponse>, ServerError> {
    let user_id = auth.user_id.as_uuid();
    let mut tx = state.pool.begin().await?;
    let row = sqlx::query(
        "SELECT username::text AS username, totp_enabled, totp_secret_enc \
         FROM users \
         WHERE id = $1 \
         FOR UPDATE",
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::NotFound("user not found".to_string()))?;

    if row.get::<bool, _>("totp_enabled") {
        return Err(ServerError::Conflict("TOTP is already enabled".to_string()));
    }
    let secret_enc: Vec<u8> = row
        .get::<Option<Vec<u8>>, _>("totp_secret_enc")
        .ok_or_else(|| ServerError::Validation("TOTP setup has not been initiated".to_string()))?;
    let username: String = row.get("username");

    let secret_bytes = crate::auth::totp::decrypt_totp_secret(&secret_enc, &state.config.master_key)?;
    if !crate::auth::totp::verify_totp_code(&secret_bytes, &username, &req.code)? {
        return Err(ServerError::Unauthorized("invalid TOTP code".to_string()));
    }

    sqlx::query(
        "UPDATE users \
         SET totp_enabled = TRUE, updated_at = now() \
         WHERE id = $1",
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query("DELETE FROM user_recovery_codes WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;

    let generated = generate_recovery_codes();
    let mut plaintext_codes = Vec::with_capacity(generated.len());
    for (plain, hash) in generated {
        sqlx::query(
            "INSERT INTO user_recovery_codes (id, user_id, code_hash) \
             VALUES ($1, $2, $3)",
        )
        .bind(Uuid::now_v7())
        .bind(user_id)
        .bind(&hash)
        .execute(&mut *tx)
        .await?;
        plaintext_codes.push(plain);
    }

    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "auth.totp_enabled",
        "user",
        Some(user_id.to_string()),
        serde_json::json!({ "recovery_codes_issued": plaintext_codes.len() }),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;

    Ok(Json(TotpEnableResponse {
        recovery_codes: plaintext_codes,
    }))
}

pub async fn totp_disable(
    State(state): State<AppState>,
    auth: AuthUser,
    ClientIp(ip_addr): ClientIp,
    Json(req): Json<TotpDisableRequest>,
) -> Result<StatusCode, ServerError> {
    let user_id = auth.user_id.as_uuid();
    let password_hash: String =
        sqlx::query_scalar("SELECT password_hash FROM users WHERE id = $1")
            .bind(user_id)
            .fetch_optional(&state.pool)
            .await?
            .ok_or_else(|| ServerError::NotFound("user not found".to_string()))?;

    if !verify_password(req.password, password_hash).await? {
        return Err(ServerError::Unauthorized("invalid password".to_string()));
    }

    let mut tx = state.pool.begin().await?;
    let row = sqlx::query(
        "SELECT username::text AS username, totp_enabled, totp_secret_enc \
         FROM users \
         WHERE id = $1 \
         FOR UPDATE",
    )
    .bind(user_id)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or_else(|| ServerError::NotFound("user not found".to_string()))?;

    let totp_enabled: bool = row.get("totp_enabled");
    let secret_enc = match (totp_enabled, row.get::<Option<Vec<u8>>, _>("totp_secret_enc")) {
        (true, Some(bytes)) => bytes,
        _ => return Err(ServerError::Conflict("TOTP is not enabled".to_string())),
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

    sqlx::query(
        "UPDATE users \
         SET totp_enabled = FALSE, totp_secret_enc = NULL, updated_at = now() \
         WHERE id = $1",
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await?;

    sqlx::query("DELETE FROM user_recovery_codes WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;

    record_audit(
        &mut *tx,
        Some(auth.user_id),
        "auth.totp_disabled",
        "user",
        Some(user_id.to_string()),
        serde_json::json!({ "used_recovery_code": used_recovery_code }),
        ip_addr,
        Some(auth.device_id),
    )
    .await?;

    tx.commit().await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn put_device_keys(
    State(state): State<AppState>,
    auth: AuthUser,
    Path(device_id): Path<DeviceId>,
    _body: Bytes,
) -> Result<StatusCode, ServerError> {
    let owned: Option<Uuid> = sqlx::query_scalar(
        "SELECT id FROM devices WHERE id = $1 AND user_id = $2 AND revoked_at IS NULL",
    )
    .bind(device_id.as_uuid())
    .bind(auth.user_id.as_uuid())
    .fetch_optional(&state.pool)
    .await?;

    if owned.is_none() {
        return Err(ServerError::NotFound("device not found".to_string()));
    }

    if !state.config.e2ee_enabled {
        return Err(ServerError::FeatureDisabled(
            "end-to-end encryption is disabled on this server".to_string(),
        ));
    }

    Err(ServerError::FeatureDisabled(
        "device key upload is not yet implemented".to_string(),
    ))
}
