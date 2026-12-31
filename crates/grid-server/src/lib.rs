//! Grid v3 backend server library.

pub mod admin;
pub mod auth;
pub mod backup;
pub mod bootstrap;
pub mod config;
pub mod db;
pub mod error;
pub mod net;
pub mod routes;
pub mod services;
pub mod storage;
pub mod ws;

use axum::Router;
use sqlx::PgPool;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use time::{Duration, OffsetDateTime};
use uuid::Uuid;

pub use bootstrap::{bootstrap_workspace, BootstrapAdmin, BootstrapError, BootstrapOutcome};
pub use config::{Config, ConfigError};
pub use db::connect_and_migrate;
pub use error::ServerError;
pub use grid_proto;
pub use services::events::EventHub;
pub use services::metrics::Metrics;
pub use services::rate_limit::RateLimiter;

const MAX_CONSUMED_TOTP_CHALLENGES: usize = 10_000;

#[derive(Clone, Default)]
pub struct TotpChallengeCache {
    consumed: Arc<Mutex<HashMap<Uuid, OffsetDateTime>>>,
}

impl TotpChallengeCache {
    pub fn is_consumed(&self, jti: Uuid) -> bool {
        let now = OffsetDateTime::now_utc();
        let guard = self.consumed.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(&jti).is_some_and(|exp| *exp > now)
    }

    pub fn consume(&self, jti: Uuid, expires_at: OffsetDateTime) -> bool {
        let now = OffsetDateTime::now_utc();
        let keep_until =
            expires_at + Duration::seconds(auth::crypto::TOTP_CHALLENGE_LEEWAY_SECS as i64);
        let mut guard = self.consumed.lock().unwrap_or_else(|e| e.into_inner());
        guard.retain(|_, exp| *exp > now);
        if guard.contains_key(&jti) {
            return false;
        }
        if guard.len() >= MAX_CONSUMED_TOTP_CHALLENGES {
            if let Some(oldest_key) = guard
                .iter()
                .min_by_key(|(_, exp)| **exp)
                .map(|(k, _)| *k)
            {
                guard.remove(&oldest_key);
            }
        }
        guard.insert(jti, keep_until);
        true
    }
}

#[derive(Clone)]
pub struct AppState {
    pub pool: PgPool,
    pub config: Config,
    pub event_hub: EventHub,
    pub totp_challenges: TotpChallengeCache,
    pub rate_limiter: RateLimiter,
    pub metrics: Metrics,
    pub tls_fingerprint: Option<String>,
}

impl AppState {
    pub fn new(pool: PgPool, config: Config) -> Self {
        Self {
            pool,
            config,
            event_hub: EventHub::new(),
            totp_challenges: TotpChallengeCache::default(),
            rate_limiter: RateLimiter::new(),
            metrics: Metrics::new(),
            tls_fingerprint: None,
        }
    }

    pub fn with_tls_fingerprint(mut self, fingerprint: Option<String>) -> Self {
        self.tls_fingerprint = fingerprint;
        self
    }
}

pub fn build_router(state: AppState) -> Router {
    routes::router(state)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn totp_challenge_cache_is_single_use_and_prunes_expired() {
        let cache = TotpChallengeCache::default();
        let expired = OffsetDateTime::now_utc() - Duration::seconds(10);
        let valid = OffsetDateTime::now_utc() + Duration::seconds(60);

        let stale_jti = Uuid::now_v7();
        let jti = Uuid::now_v7();

        assert!(cache.consume(stale_jti, expired));
        assert!(!cache.is_consumed(stale_jti));

        assert!(cache.consume(jti, valid));
        assert!(cache.is_consumed(jti));
        assert!(!cache.consume(jti, valid));

        let guard = cache.consumed.lock().unwrap();
        assert!(!guard.contains_key(&stale_jti));
        assert!(guard.contains_key(&jti));
    }
}
