use crate::AppState;
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::Response;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MetricsSnapshot {
    pub http_requests_total: u64,
    pub http_errors_total: u64,
    pub ws_connections_active: u64,
    pub messages_created_total: u64,
    pub uploads_completed_total: u64,
    pub rate_limit_hits_total: u64,
    pub jobs_runs_total: u64,
    pub jobs_deleted_rows_total: u64,
}

#[derive(Default)]
struct MetricsInner {
    http_requests_total: AtomicU64,
    http_errors_total: AtomicU64,
    ws_connections_active: AtomicU64,
    messages_created_total: AtomicU64,
    uploads_completed_total: AtomicU64,
    rate_limit_hits_total: AtomicU64,
    jobs_runs_total: AtomicU64,
    jobs_deleted_rows_total: AtomicU64,
}

/// Lightweight atomic process metrics rendered in Prometheus text exposition format.
#[derive(Clone, Default)]
pub struct Metrics {
    inner: Arc<MetricsInner>,
}

impl Metrics {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn inc_http_requests(&self) {
        self.inner.http_requests_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_http_errors(&self) {
        self.inner.http_errors_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_ws_connections_active(&self) {
        self.inner
            .ws_connections_active
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn dec_ws_connections_active(&self) {
        let _ = self.inner.ws_connections_active.try_update(
            Ordering::Relaxed,
            Ordering::Relaxed,
            |cur| Some(cur.saturating_sub(1)),
        );
    }

    pub fn inc_messages_created(&self) {
        self.inner
            .messages_created_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_uploads_completed(&self) {
        self.inner
            .uploads_completed_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_rate_limit_hits(&self) {
        self.inner
            .rate_limit_hits_total
            .fetch_add(1, Ordering::Relaxed);
    }

    pub fn inc_jobs_runs(&self) {
        self.inner.jobs_runs_total.fetch_add(1, Ordering::Relaxed);
    }

    pub fn add_jobs_deleted_rows(&self, count: u64) {
        if count > 0 {
            self.inner
                .jobs_deleted_rows_total
                .fetch_add(count, Ordering::Relaxed);
        }
    }

    pub fn snapshot(&self) -> MetricsSnapshot {
        MetricsSnapshot {
            http_requests_total: self.inner.http_requests_total.load(Ordering::Relaxed),
            http_errors_total: self.inner.http_errors_total.load(Ordering::Relaxed),
            ws_connections_active: self.inner.ws_connections_active.load(Ordering::Relaxed),
            messages_created_total: self.inner.messages_created_total.load(Ordering::Relaxed),
            uploads_completed_total: self.inner.uploads_completed_total.load(Ordering::Relaxed),
            rate_limit_hits_total: self.inner.rate_limit_hits_total.load(Ordering::Relaxed),
            jobs_runs_total: self.inner.jobs_runs_total.load(Ordering::Relaxed),
            jobs_deleted_rows_total: self.inner.jobs_deleted_rows_total.load(Ordering::Relaxed),
        }
    }

    pub fn render_prometheus(&self) -> String {
        let s = self.snapshot();
        format!(
            "# HELP grid_http_requests_total Total HTTP requests handled.\n\
# TYPE grid_http_requests_total counter\n\
grid_http_requests_total {}\n\
# HELP grid_http_errors_total Total HTTP 5xx error responses.\n\
# TYPE grid_http_errors_total counter\n\
grid_http_errors_total {}\n\
# HELP grid_ws_connections_active Currently active WebSocket connections.\n\
# TYPE grid_ws_connections_active gauge\n\
grid_ws_connections_active {}\n\
# HELP grid_messages_created_total Total messages created.\n\
# TYPE grid_messages_created_total counter\n\
grid_messages_created_total {}\n\
# HELP grid_uploads_completed_total Total chunked uploads completed.\n\
# TYPE grid_uploads_completed_total counter\n\
grid_uploads_completed_total {}\n\
# HELP grid_rate_limit_hits_total Total requests rejected by rate limiting.\n\
# TYPE grid_rate_limit_hits_total counter\n\
grid_rate_limit_hits_total {}\n\
# HELP grid_jobs_runs_total Total background maintenance cycles completed.\n\
# TYPE grid_jobs_runs_total counter\n\
grid_jobs_runs_total {}\n\
# HELP grid_jobs_deleted_rows_total Total database rows deleted by maintenance jobs.\n\
# TYPE grid_jobs_deleted_rows_total counter\n\
grid_jobs_deleted_rows_total {}\n",
            s.http_requests_total,
            s.http_errors_total,
            s.ws_connections_active,
            s.messages_created_total,
            s.uploads_completed_total,
            s.rate_limit_hits_total,
            s.jobs_runs_total,
            s.jobs_deleted_rows_total,
        )
    }
}

pub async fn http_metrics_middleware(
    State(state): State<AppState>,
    req: Request,
    next: Next,
) -> Response {
    state.metrics.inc_http_requests();
    let res = next.run(req).await;
    if res.status().is_server_error() {
        state.metrics.inc_http_errors();
    }
    res
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_and_gauge_render_prometheus_text() {
        let m = Metrics::new();
        m.inc_http_requests();
        m.inc_http_requests();
        m.inc_http_errors();
        m.inc_ws_connections_active();
        m.dec_ws_connections_active();
        m.dec_ws_connections_active(); // saturates at 0
        m.inc_messages_created();
        m.inc_uploads_completed();
        m.inc_rate_limit_hits();
        m.inc_jobs_runs();
        m.add_jobs_deleted_rows(7);

        let rendered = m.render_prometheus();
        assert!(rendered.contains("grid_http_requests_total 2\n"));
        assert!(rendered.contains("grid_http_errors_total 1\n"));
        assert!(rendered.contains("grid_ws_connections_active 0\n"));
        assert!(rendered.contains("grid_messages_created_total 1\n"));
        assert!(rendered.contains("grid_uploads_completed_total 1\n"));
        assert!(rendered.contains("grid_rate_limit_hits_total 1\n"));
        assert!(rendered.contains("grid_jobs_runs_total 1\n"));
        assert!(rendered.contains("grid_jobs_deleted_rows_total 7\n"));
    }
}
