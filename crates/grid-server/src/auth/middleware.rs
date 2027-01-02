use crate::auth::crypto::decode_access_token;
use crate::error::ServerError;
use crate::AppState;
use axum::extract::{ConnectInfo, FromRequestParts};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap};
use grid_proto::{DeviceId, SessionId, UserId};
use sqlx::PgPool;
use std::convert::Infallible;
use std::net::{IpAddr, SocketAddr};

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

pub fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw_header = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    raw_header
        .strip_prefix("Bearer ")
        .or_else(|| raw_header.strip_prefix("bearer "))
        .map(str::trim)
        .filter(|s| !s.is_empty())
}

/// Resolves the client IP address from peer `ConnectInfo`, honoring
/// `X-Forwarded-For` (right-to-left skipping trusted hops) and `X-Real-IP`
/// only when the peer IP is explicitly listed in `trusted_proxies`.
pub fn resolve_client_ip(
    headers: &HeaderMap,
    connect_addr: Option<SocketAddr>,
    trusted_proxies: &[IpAddr],
) -> Option<IpAddr> {
    let peer_ip = connect_addr?.ip();
    if !trusted_proxies.contains(&peer_ip) {
        return Some(peer_ip);
    }

    let mut xff_entries = Vec::new();
    let mut xff_valid_utf8 = true;
    for value in headers.get_all("x-forwarded-for") {
        let Ok(raw) = value.to_str() else {
            xff_valid_utf8 = false;
            break;
        };
        for part in raw.split(',') {
            let trimmed = part.trim();
            if !trimmed.is_empty() {
                xff_entries.push(trimmed);
            }
        }
    }

    if xff_valid_utf8 {
        for entry in xff_entries.into_iter().rev() {
            let Ok(ip) = entry.parse::<IpAddr>() else {
                break;
            };
            if !trusted_proxies.contains(&ip) {
                return Some(ip);
            }
        }
    }

    if let Some(real_ip) = headers
        .get("x-real-ip")
        .and_then(|v| v.to_str().ok())
        .and_then(|s| s.trim().parse::<IpAddr>().ok())
    {
        return Some(real_ip);
    }

    Some(peer_ip)
}

#[derive(Debug, Clone)]
pub struct ClientIp(pub Option<String>);

impl FromRequestParts<AppState> for ClientIp {
    type Rejection = Infallible;

    async fn from_request_parts(
        parts: &mut Parts,
        state: &AppState,
    ) -> Result<Self, Self::Rejection> {
        let connect_addr = parts
            .extensions
            .get::<ConnectInfo<SocketAddr>>()
            .map(|ci| ci.0);
        let ip = resolve_client_ip(&parts.headers, connect_addr, &state.config.trusted_proxies)
            .map(|addr| addr.to_string());
        Ok(Self(ip))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn resolve_client_ip_respects_trusted_proxies_and_walks_right_to_left() {
        let proxy_a: IpAddr = "127.0.0.1".parse().unwrap();
        let proxy_b: IpAddr = "10.0.0.1".parse().unwrap();
        let trusted = vec![proxy_a, proxy_b];
        let proxy_addr: SocketAddr = "127.0.0.1:4444".parse().unwrap();
        let direct_addr: SocketAddr = "203.0.113.5:5555".parse().unwrap();

        let mut headers = HeaderMap::new();
        headers.insert(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.99, 203.0.113.10"),
        );
        headers.insert("x-real-ip", HeaderValue::from_static("198.51.100.50"));

        // Without ConnectInfo, forwarding headers are never trusted.
        assert_eq!(resolve_client_ip(&headers, None, &trusted), None);

        // From an untrusted peer, forwarding headers are ignored.
        assert_eq!(
            resolve_client_ip(&headers, Some(direct_addr), &trusted),
            Some("203.0.113.5".parse().unwrap())
        );

        // From a trusted proxy, rightmost untrusted XFF hop wins.
        assert_eq!(
            resolve_client_ip(&headers, Some(proxy_addr), &trusted),
            Some("203.0.113.10".parse().unwrap())
        );

        // Chained trusted hops across multiple XFF header lines are skipped.
        let mut chain_headers = HeaderMap::new();
        chain_headers.append(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.7, 10.0.0.1"),
        );
        chain_headers.append("x-forwarded-for", HeaderValue::from_static("127.0.0.1"));
        assert_eq!(
            resolve_client_ip(&chain_headers, Some(proxy_addr), &trusted),
            Some("198.51.100.7".parse().unwrap())
        );

        // Malformed rightmost XFF stops walking and falls back to X-Real-IP, then peer.
        let mut malformed = HeaderMap::new();
        malformed.insert(
            "x-forwarded-for",
            HeaderValue::from_static("198.51.100.7, garbage"),
        );
        malformed.insert("x-real-ip", HeaderValue::from_static("192.0.2.9"));
        assert_eq!(
            resolve_client_ip(&malformed, Some(proxy_addr), &trusted),
            Some("192.0.2.9".parse().unwrap())
        );

        let mut all_trusted = HeaderMap::new();
        all_trusted.insert("x-forwarded-for", HeaderValue::from_static("10.0.0.1"));
        assert_eq!(
            resolve_client_ip(&all_trusted, Some(proxy_addr), &trusted),
            Some(proxy_a)
        );
    }
}
