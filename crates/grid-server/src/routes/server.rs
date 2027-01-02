use crate::auth::middleware::{authenticate_access_token, extract_bearer_token};
use crate::error::ServerError;
use crate::services::permissions::require_workspace_perm;
use crate::AppState;
use axum::body::Body;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::Response;
use axum::Json;
use grid_proto::{
    Permission, RegistrationMode, ServerCapabilities, ServerInfoResponse, WS_PROTOCOL_VERSION,
};
use serde_json::json;
use sqlx::Row;
use std::net::{IpAddr, SocketAddr};

pub async fn healthz() -> (StatusCode, Json<serde_json::Value>) {
    (StatusCode::OK, Json(json!({ "status": "ok" })))
}

pub async fn readyz(State(state): State<AppState>) -> (StatusCode, Json<serde_json::Value>) {
    match sqlx::query("SELECT 1").execute(&state.pool).await {
        Ok(_) => (StatusCode::OK, Json(json!({ "status": "ready" }))),
        Err(err) => {
            tracing::warn!(error = %err, "readiness database check failed");
            (
                StatusCode::SERVICE_UNAVAILABLE,
                Json(json!({ "status": "unavailable" })),
            )
        }
    }
}

pub async fn get_metrics(
    State(state): State<AppState>,
    req: Request,
) -> Result<Response, ServerError> {
    if !state.config.metrics_enabled {
        return Err(ServerError::NotFound("not found".to_string()));
    }

    // Check direct socket peer only; never honor X-Forwarded-For or X-Real-IP.
    let is_loopback = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .is_some_and(|ci| is_direct_loopback(ci.0.ip()));

    if !is_loopback {
        let token = extract_bearer_token(req.headers()).ok_or_else(|| {
            ServerError::Unauthorized("missing authorization header".to_string())
        })?;
        let auth =
            authenticate_access_token(&state.pool, token, &state.config.jwt_secret).await?;
        require_workspace_perm(&state.pool, auth.user_id, Permission::MANAGE_WORKSPACE).await?;
    }

    let mut resp = Response::new(Body::from(state.metrics.render_prometheus()));
    resp.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; version=0.0.4; charset=utf-8"),
    );
    Ok(resp)
}

pub async fn get_server_info(
    State(state): State<AppState>,
) -> Result<Json<ServerInfoResponse>, ServerError> {
    let row = sqlx::query(
        "SELECT name, description, registration_mode::text AS registration_mode, max_upload_bytes \
         FROM workspace_settings \
         WHERE id = 1",
    )
    .fetch_optional(&state.pool)
    .await?
    .ok_or_else(|| ServerError::NotFound("workspace is not initialized".to_string()))?;

    let mode_raw: String = row.get("registration_mode");
    let registration_mode = parse_registration_mode(&mode_raw)?;

    Ok(Json(ServerInfoResponse {
        workspace_name: row.get("name"),
        description: row.get("description"),
        registration_mode,
        protocol_version: WS_PROTOCOL_VERSION,
        max_upload_bytes: row.get("max_upload_bytes"),
        capabilities: ServerCapabilities {
            e2ee_v1: state.config.e2ee_enabled,
            voice_calls: false,
            uploads: true,
        },
        tls_fingerprint: state.tls_fingerprint.clone(),
    }))
}

fn is_direct_loopback(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback(),
        IpAddr::V6(v6) => {
            v6.is_loopback() || v6.to_ipv4_mapped().is_some_and(|v4| v4.is_loopback())
        }
    }
}

fn parse_registration_mode(raw: &str) -> Result<RegistrationMode, ServerError> {
    match raw {
        "invite_only" => Ok(RegistrationMode::InviteOnly),
        "admin_approval" => Ok(RegistrationMode::AdminApproval),
        "open" => Ok(RegistrationMode::Open),
        other => Err(ServerError::Internal(format!(
            "unknown registration_mode in database: {other}"
        ))),
    }
}
