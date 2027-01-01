use grid_proto::ApiError;
use thiserror::Error;

/// Convenience result alias for `grid-client-core`.
pub type Result<T> = std::result::Result<T, ClientError>;

/// Errors produced by `grid-client-core` storage, networking, TLS verification, and sync.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ClientError {
    #[error("HTTP {status}: {}", api.as_ref().map(|a| a.message.as_str()).unwrap_or("request failed"))]
    Http { status: u16, api: Option<ApiError> },

    #[error("network error: {0}")]
    Network(String),

    #[error("TLS certificate fingerprint mismatch: expected {expected}, got {actual}")]
    TlsFingerprintMismatch { expected: String, actual: String },

    #[error("untrusted TLS certificate for {host} (SHA-256: {fingerprint_sha256})")]
    TlsUntrusted {
        host: String,
        fingerprint_sha256: String,
    },

    #[error("authentication required")]
    AuthRequired,

    #[error("storage error: {0}")]
    Storage(String),

    #[error("protocol error: {0}")]
    Protocol(String),

    #[error("operation cancelled")]
    Cancelled,
}
