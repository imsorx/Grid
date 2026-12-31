use crate::auth::crypto::decode_access_token;
use crate::error::ServerError;
use crate::AppState;
use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::header;
use axum::http::request::Parts;
use grid_proto::{DeviceId, SessionId, UserId};
use std::convert::Infallible;
use std::net::SocketAddr;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AuthUser {
    pub user_id: UserId,
    pub device_id: DeviceId,
    pub session_id: SessionId,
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

        let claims = decode_access_token(token, &state.config.jwt_secret)?;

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
        .bind(claims.session_id.as_uuid())
        .bind(claims.user_id.as_uuid())
        .bind(claims.device_id.as_uuid())
        .fetch_optional(&state.pool)
        .await?;

        if active.is_none() {
            return Err(ServerError::Unauthorized(
                "session is invalid or revoked".to_string(),
            ));
        }

        Ok(Self {
            user_id: claims.user_id,
            device_id: claims.device_id,
            session_id: claims.session_id,
        })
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
