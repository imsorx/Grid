use crate::auth::crypto::decode_access_token;
use crate::auth::middleware::{extract_bearer_token, resolve_client_ip};
use crate::error::ServerError;
use crate::AppState;
use axum::extract::{ConnectInfo, Request, State};
use axum::http::Method;
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub const MAX_RATE_LIMIT_BUCKETS: usize = 50_000;
pub const IDLE_BUCKET_TTL: Duration = Duration::from_secs(600);
const EVICTION_INTERVAL: Duration = Duration::from_secs(60);
const OVERFLOW_EVICT_COUNT: usize = 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum RateLimitTier {
    Auth,
    Uploads,
    Search,
    Messages,
    General,
}

#[derive(Debug, Clone, Copy)]
pub struct TierPolicy {
    pub capacity: u32,
    pub refill_per_sec: f64,
}

#[derive(Debug, Clone, Copy)]
pub struct RateLimitConfig {
    pub auth: TierPolicy,
    pub uploads: TierPolicy,
    pub search: TierPolicy,
    pub messages: TierPolicy,
    pub general: TierPolicy,
    pub max_buckets: usize,
    pub idle_ttl: Duration,
}

impl Default for RateLimitConfig {
    fn default() -> Self {
        Self {
            auth: TierPolicy {
                capacity: 20,
                refill_per_sec: 20.0 / 60.0,
            },
            uploads: TierPolicy {
                capacity: 30,
                refill_per_sec: 30.0 / 60.0,
            },
            search: TierPolicy {
                capacity: 30,
                refill_per_sec: 30.0 / 60.0,
            },
            messages: TierPolicy {
                capacity: 60,
                refill_per_sec: 1.0,
            },
            general: TierPolicy {
                capacity: 300,
                refill_per_sec: 5.0,
            },
            max_buckets: MAX_RATE_LIMIT_BUCKETS,
            idle_ttl: IDLE_BUCKET_TTL,
        }
    }
}

impl RateLimitConfig {
    pub fn policy(&self, tier: RateLimitTier) -> TierPolicy {
        match tier {
            RateLimitTier::Auth => self.auth,
            RateLimitTier::Uploads => self.uploads,
            RateLimitTier::Search => self.search,
            RateLimitTier::Messages => self.messages,
            RateLimitTier::General => self.general,
        }
    }
}

struct Bucket {
    tokens: f64,
    last_refill: Instant,
    last_seen: Instant,
}

struct RateLimiterState {
    buckets: HashMap<(RateLimitTier, String), Bucket>,
    last_eviction: Instant,
}

#[derive(Clone)]
pub struct RateLimiter {
    config: RateLimitConfig,
    state: Arc<Mutex<RateLimiterState>>,
}

impl Default for RateLimiter {
    fn default() -> Self {
        Self::new()
    }
}

impl RateLimiter {
    pub fn new() -> Self {
        Self::with_config(RateLimitConfig::default())
    }

    pub fn with_config(config: RateLimitConfig) -> Self {
        Self {
            config,
            state: Arc::new(Mutex::new(RateLimiterState {
                buckets: HashMap::new(),
                last_eviction: Instant::now(),
            })),
        }
    }

    /// Consumes one token for `(tier, key)` or returns `Err(retry_after_secs)`.
    pub fn check(&self, tier: RateLimitTier, key: &str) -> Result<(), u64> {
        self.check_at(tier, key, Instant::now())
    }

    pub fn check_at(&self, tier: RateLimitTier, key: &str, now: Instant) -> Result<(), u64> {
        let policy = self.config.policy(tier);
        let max_tokens = f64::from(policy.capacity.max(1));
        let refill_per_sec = policy.refill_per_sec.max(f64::MIN_POSITIVE);

        let mut guard = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let map_key = (tier, key.to_string());
        let inserting_new = !guard.buckets.contains_key(&map_key);
        let eviction_interval = EVICTION_INTERVAL.min(self.config.idle_ttl);
        let needs_evict = now.saturating_duration_since(guard.last_eviction) >= eviction_interval
            || (inserting_new && guard.buckets.len() >= self.config.max_buckets);
        if needs_evict {
            self.evict(&mut guard, now, inserting_new);
        }

        let bucket = guard.buckets.entry(map_key).or_insert(Bucket {
            tokens: max_tokens,
            last_refill: now,
            last_seen: now,
        });

        let elapsed = now.saturating_duration_since(bucket.last_refill).as_secs_f64();
        bucket.tokens = (bucket.tokens + elapsed * refill_per_sec).min(max_tokens);
        bucket.last_refill = now;
        bucket.last_seen = now;

        if bucket.tokens >= 1.0 {
            bucket.tokens -= 1.0;
            Ok(())
        } else {
            let deficit = 1.0 - bucket.tokens;
            let retry_after = (deficit / refill_per_sec).ceil().max(1.0) as u64;
            Err(retry_after)
        }
    }

    #[cfg(test)]
    pub(crate) fn bucket_count(&self) -> usize {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).buckets.len()
    }

    fn evict(&self, guard: &mut RateLimiterState, now: Instant, inserting_new: bool) {
        let idle_ttl = self.config.idle_ttl;
        guard.last_eviction = now;
        guard
            .buckets
            .retain(|_, b| now.saturating_duration_since(b.last_seen) < idle_ttl);

        if inserting_new && guard.buckets.len() >= self.config.max_buckets {
            let target_drop = OVERFLOW_EVICT_COUNT
                .min(self.config.max_buckets.saturating_sub(1).max(1))
                .min(guard.buckets.len());
            let mut entries: Vec<((RateLimitTier, String), Instant)> = guard
                .buckets
                .iter()
                .map(|(k, b)| (k.clone(), b.last_seen))
                .collect();
            entries.sort_unstable_by_key(|(_, seen)| *seen);
            for (old_key, _) in entries.into_iter().take(target_drop) {
                guard.buckets.remove(&old_key);
            }
        }
    }
}

pub fn classify_request(method: &Method, path: &str) -> RateLimitTier {
    let rel = path.strip_prefix("/api/v1").unwrap_or(path);
    if *method == Method::POST
        && matches!(rel, "/auth/login" | "/auth/register" | "/auth/totp/verify")
    {
        return RateLimitTier::Auth;
    }
    let is_upload_complete = *method == Method::POST
        && rel
            .strip_prefix("/uploads/")
            .and_then(|rest| rest.strip_suffix("/complete"))
            .is_some_and(|id| !id.is_empty() && !id.contains('/'));
    if (*method == Method::POST && (rel == "/me/avatar" || rel == "/uploads"))
        || is_upload_complete
    {
        return RateLimitTier::Uploads;
    }
    if rel.starts_with("/search/") {
        return RateLimitTier::Search;
    }
    if *method != Method::GET && *method != Method::HEAD {
        if rel.starts_with("/messages/")
            || (rel.starts_with("/channels/") && rel.ends_with("/messages"))
        {
            return RateLimitTier::Messages;
        }
    }
    RateLimitTier::General
}

pub async fn rate_limit_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    if !state.config.rate_limit_enabled || *req.method() == Method::OPTIONS {
        return next.run(req).await;
    }

    let tier = classify_request(req.method(), req.uri().path());
    let connect_addr = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|ci| ci.0);
    let client_ip = resolve_client_ip(req.headers(), connect_addr, &state.config.trusted_proxies)
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "unknown".to_string());

    let key = if tier == RateLimitTier::Auth {
        format!("ip:{client_ip}")
    } else if let Some(token) = extract_bearer_token(req.headers()) {
        match decode_access_token(token, &state.config.jwt_secret) {
            Ok(claims) => format!("user:{}", claims.user_id),
            Err(_) => format!("ip:{client_ip}"),
        }
    } else {
        format!("ip:{client_ip}")
    };

    if let Err(retry_after_secs) = state.rate_limiter.check(tier, &key) {
        state.metrics.inc_rate_limit_hits();
        return ServerError::RateLimited {
            message: "rate limit exceeded".to_string(),
            retry_after_secs,
        }
        .into_response();
    }

    next.run(req).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_bucket_enforces_burst_refill_and_retry_after() {
        let limiter = RateLimiter::with_config(RateLimitConfig {
            auth: TierPolicy {
                capacity: 2,
                refill_per_sec: 0.5,
            },
            ..RateLimitConfig::default()
        });
        let start = Instant::now();

        assert_eq!(limiter.check_at(RateLimitTier::Auth, "ip:1.2.3.4", start), Ok(()));
        assert_eq!(limiter.check_at(RateLimitTier::Auth, "ip:1.2.3.4", start), Ok(()));
        assert_eq!(limiter.check_at(RateLimitTier::Auth, "ip:1.2.3.4", start), Err(2));

        // After 1 second, only 0.5 tokens refilled, so 1 second remains.
        let t1 = start + Duration::from_secs(1);
        assert_eq!(limiter.check_at(RateLimitTier::Auth, "ip:1.2.3.4", t1), Err(1));

        // After 2 seconds total, 1 token is available again.
        let t2 = start + Duration::from_secs(2);
        assert_eq!(limiter.check_at(RateLimitTier::Auth, "ip:1.2.3.4", t2), Ok(()));
        assert_eq!(limiter.check_at(RateLimitTier::Auth, "ip:1.2.3.4", t2), Err(2));
    }

    #[test]
    fn evicts_idle_buckets_and_caps_map_size() {
        let limiter = RateLimiter::with_config(RateLimitConfig {
            max_buckets: 3,
            idle_ttl: Duration::from_secs(10),
            ..RateLimitConfig::default()
        });
        let start = Instant::now();
        limiter.check_at(RateLimitTier::General, "k1", start).unwrap();
        limiter
            .check_at(RateLimitTier::General, "k2", start + Duration::from_secs(1))
            .unwrap();
        limiter
            .check_at(RateLimitTier::General, "k3", start + Duration::from_secs(2))
            .unwrap();
        assert_eq!(limiter.bucket_count(), 3);

        // Inserting a 4th key while none are idle evicts oldest entries (max_buckets - 1 = 2).
        limiter
            .check_at(RateLimitTier::General, "k4", start + Duration::from_secs(3))
            .unwrap();
        assert_eq!(limiter.bucket_count(), 2);

        // After idle_ttl elapses, stale buckets are evicted on the next check.
        limiter
            .check_at(RateLimitTier::General, "k5", start + Duration::from_secs(30))
            .unwrap();
        assert_eq!(limiter.bucket_count(), 1);
    }

    #[test]
    fn classifies_routes_into_expected_tiers() {
        assert_eq!(
            classify_request(&Method::POST, "/api/v1/auth/login"),
            RateLimitTier::Auth
        );
        assert_eq!(
            classify_request(&Method::POST, "/auth/register"),
            RateLimitTier::Auth
        );
        assert_eq!(
            classify_request(&Method::POST, "/auth/totp/verify"),
            RateLimitTier::Auth
        );
        assert_eq!(
            classify_request(&Method::GET, "/auth/login"),
            RateLimitTier::General
        );
        assert_eq!(
            classify_request(&Method::POST, "/uploads"),
            RateLimitTier::Uploads
        );
        assert_eq!(
            classify_request(&Method::POST, "/api/v1/uploads"),
            RateLimitTier::Uploads
        );
        assert_eq!(
            classify_request(&Method::POST, "/api/v1/uploads/abc/complete"),
            RateLimitTier::Uploads
        );
        assert_eq!(
            classify_request(&Method::PUT, "/api/v1/uploads/abc/chunks/0"),
            RateLimitTier::General
        );
        assert_eq!(
            classify_request(&Method::GET, "/api/v1/uploads/abc"),
            RateLimitTier::General
        );
        assert_eq!(
            classify_request(&Method::POST, "/api/v1/me/avatar"),
            RateLimitTier::Uploads
        );
        assert_eq!(
            classify_request(&Method::GET, "/search/messages"),
            RateLimitTier::Search
        );
        assert_eq!(
            classify_request(&Method::GET, "/search/files"),
            RateLimitTier::Search
        );
        assert_eq!(
            classify_request(&Method::POST, "/channels/123/messages"),
            RateLimitTier::Messages
        );
        assert_eq!(
            classify_request(&Method::GET, "/channels/123/messages"),
            RateLimitTier::General
        );
        assert_eq!(
            classify_request(&Method::PATCH, "/messages/123"),
            RateLimitTier::Messages
        );
        assert_eq!(
            classify_request(&Method::PUT, "/messages/123/reactions/ok"),
            RateLimitTier::Messages
        );
        assert_eq!(
            classify_request(&Method::GET, "/server/info"),
            RateLimitTier::General
        );
    }
}
