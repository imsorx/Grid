use crate::bootstrap::BootstrapError;
use axum::http::{header, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use grid_proto::{ApiError, ErrorCode};
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ServerError {
    #[error("{0}")]
    LastAdminProtected(String),
    #[error("{0}")]
    Unauthorized(String),
    #[error("{0}")]
    Forbidden(String),
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Conflict(String),
    #[error("{0}")]
    Validation(String),
    #[error("{0}")]
    FeatureDisabled(String),
    #[error("{0}")]
    PayloadTooLarge(String),
    #[error("{message}")]
    RateLimited {
        message: String,
        retry_after_secs: u64,
    },
    #[error("internal server error: {0}")]
    Internal(String),
    #[error(transparent)]
    Bootstrap(#[from] BootstrapError),
    #[error("database error: {0}")]
    Database(#[from] sqlx::Error),
}

impl ServerError {
    pub fn status_and_body(&self) -> (StatusCode, ApiError) {
        match self {
            Self::LastAdminProtected(msg) => (
                StatusCode::CONFLICT,
                ApiError::new(ErrorCode::LastAdminProtected, msg.clone()),
            ),
            Self::Unauthorized(msg) => (
                StatusCode::UNAUTHORIZED,
                ApiError::new(ErrorCode::Unauthorized, msg.clone()),
            ),
            Self::Forbidden(msg) => (
                StatusCode::FORBIDDEN,
                ApiError::new(ErrorCode::Forbidden, msg.clone()),
            ),
            Self::NotFound(msg) => (
                StatusCode::NOT_FOUND,
                ApiError::new(ErrorCode::NotFound, msg.clone()),
            ),
            Self::Conflict(msg) => (
                StatusCode::CONFLICT,
                ApiError::new(ErrorCode::Conflict, msg.clone()),
            ),
            Self::Validation(msg) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                ApiError::new(ErrorCode::Validation, msg.clone()),
            ),
            Self::FeatureDisabled(msg) => (
                StatusCode::BAD_REQUEST,
                ApiError::new(ErrorCode::FeatureDisabled, msg.clone()),
            ),
            Self::PayloadTooLarge(msg) => (
                StatusCode::PAYLOAD_TOO_LARGE,
                ApiError::new(ErrorCode::PayloadTooLarge, msg.clone()),
            ),
            Self::RateLimited { message, .. } => (
                StatusCode::TOO_MANY_REQUESTS,
                ApiError::new(ErrorCode::RateLimited, message.clone()),
            ),
            Self::Internal(msg) => {
                tracing::error!(error = %msg, "internal server error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ApiError::new(ErrorCode::Internal, "internal server error"),
                )
            }
            Self::Bootstrap(err) => {
                tracing::error!(error = %err, "bootstrap error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ApiError::new(ErrorCode::Internal, "internal server error"),
                )
            }
            Self::Database(err) => {
                tracing::error!(error = %err, "database error");
                (
                    StatusCode::INTERNAL_SERVER_ERROR,
                    ApiError::new(ErrorCode::Internal, "internal server error"),
                )
            }
        }
    }
}

impl IntoResponse for ServerError {
    fn into_response(self) -> Response {
        let retry_after_secs = match &self {
            Self::RateLimited {
                retry_after_secs, ..
            } => Some((*retry_after_secs).max(1)),
            _ => None,
        };
        let (status, body) = self.status_and_body();
        let mut response = (status, Json(body)).into_response();
        if let Some(secs) = retry_after_secs {
            if let Ok(value) = HeaderValue::from_str(&secs.to_string()) {
                response.headers_mut().insert(header::RETRY_AFTER, value);
            }
        }
        response
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_variants_to_expected_http_status_and_error_code() {
        let cases = vec![
            (
                ServerError::LastAdminProtected("cannot demote".into()),
                StatusCode::CONFLICT,
                ErrorCode::LastAdminProtected,
                "cannot demote",
            ),
            (
                ServerError::Unauthorized("bad token".into()),
                StatusCode::UNAUTHORIZED,
                ErrorCode::Unauthorized,
                "bad token",
            ),
            (
                ServerError::Forbidden("no access".into()),
                StatusCode::FORBIDDEN,
                ErrorCode::Forbidden,
                "no access",
            ),
            (
                ServerError::NotFound("missing".into()),
                StatusCode::NOT_FOUND,
                ErrorCode::NotFound,
                "missing",
            ),
            (
                ServerError::Conflict("already exists".into()),
                StatusCode::CONFLICT,
                ErrorCode::Conflict,
                "already exists",
            ),
            (
                ServerError::Validation("invalid input".into()),
                StatusCode::UNPROCESSABLE_ENTITY,
                ErrorCode::Validation,
                "invalid input",
            ),
            (
                ServerError::FeatureDisabled("e2ee disabled".into()),
                StatusCode::BAD_REQUEST,
                ErrorCode::FeatureDisabled,
                "e2ee disabled",
            ),
            (
                ServerError::PayloadTooLarge("quota exceeded".into()),
                StatusCode::PAYLOAD_TOO_LARGE,
                ErrorCode::PayloadTooLarge,
                "quota exceeded",
            ),
            (
                ServerError::RateLimited {
                    message: "slow down".into(),
                    retry_after_secs: 5,
                },
                StatusCode::TOO_MANY_REQUESTS,
                ErrorCode::RateLimited,
                "slow down",
            ),
            (
                ServerError::Internal("secret db details".into()),
                StatusCode::INTERNAL_SERVER_ERROR,
                ErrorCode::Internal,
                "internal server error",
            ),
            (
                ServerError::Database(sqlx::Error::Protocol("pg internal secret".into())),
                StatusCode::INTERNAL_SERVER_ERROR,
                ErrorCode::Internal,
                "internal server error",
            ),
        ];

        for (err, expected_status, expected_code, expected_msg) in cases {
            let (status, body) = err.status_and_body();
            assert_eq!(status, expected_status);
            assert_eq!(body.code, expected_code);
            assert_eq!(body.message, expected_msg);
        }
    }
}
