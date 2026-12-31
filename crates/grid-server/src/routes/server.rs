use crate::error::ServerError;
use crate::AppState;
use axum::extract::State;
use axum::http::StatusCode;
use axum::Json;
use grid_proto::{RegistrationMode, ServerCapabilities, ServerInfoResponse, WS_PROTOCOL_VERSION};
use serde_json::json;
use sqlx::Row;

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
    }))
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
