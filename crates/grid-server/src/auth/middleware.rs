use crate::auth::crypto::decode_access_token;
use crate::error::ServerError;
use crate::AppState;
use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::header;
use axum::http::request::Parts;
use grid_proto::{DeviceId, SessionId, UserId};
use sqlx::PgPool;
use std::convert::Infallible;
use std::net::SocketAddr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthUser {
    pub user_id: UserId,
    pub device_id: DeviceId,
    pub session_id: SessionId,
}

pub(crate) async fn is_session_active(
    pool: &PgPool,
    user_id: UserId,
    session_id: SessionId,
    device_id: DeviceId,
) -> Result<bool, ServerError> {
    let active: Option<uuid::Uuid> = sqlx::query_scalar(
        "SELECT s.id \
         FROM sessions s \
         JOIN users u ON u.id = s.user_id \
         JOIN devices d ON d.id = s.device_id \
         WHERE s.id = $1 \
           AND s.user_id = $2 \
           AND s.device_id = $3 \
           AND s.revoked_at IS NULL \
           AND s.expires_at > now() \
           AND d.revoked_at IS NULL \
           AND u.account_state = 'active'",
    )
    .bind(session_id.as_uuid())
    .bind(user_id.as_uuid())
    .bind(device_id.as_uuid())
    .fetch_optional(pool)
    .await?;
    Ok(active.is_some())
}

pub(crate) async fn authenticate_access_token(
    pool: &PgPool,
    token: &str,
    jwt_secret: &str,
) -> Result<AuthUser, ServerError> {
    let claims = decode_access_token(token, jwt_secret)?;
    if !is_session_active(pool, claims.user_id, claims.session_id, claims.device_id).await? {
        return Err(ServerError::Unauthorized(
            "session is invalid or revoked".to_string(),
        ));
    }
    Ok(AuthUser {
        user_id: claims.user_id,
        device_id: claims.device_id,
        session_id: claims.session_id,
    })
}

impl FromRequestParts<AppState> for AuthUser {
    type Rejection = ServerError;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let raw_header = parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok())
            .ok_or_else(|| ServerError::Unauthorized("missing authorization header".to_string()))?;

        let token = raw_header
            .strip_prefix("Bearer ")
            .or_else(|| raw_header.strip_prefix("bearer "))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| {
                ServerError::Unauthorized("invalid authorization header format".to_string())
            })?;

        authenticate_access_token(&state.pool, token, &state.config.jwt_secret).await
    }
}

#[derive(Debug, Clone)]
pub struct ClientIp(pub Option<String>);

impl<S> FromRequestParts<S> for ClientIp
where
    S: Send + Sync,
{
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let ip = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0.ip().to_string());
        Ok(Self(ip))
    }
}
