use axum::{http::StatusCode, response::IntoResponse, routing, Router};
use std::sync::atomic::AtomicU64;
use std::time::Instant;

/// Prometheus-style metrics endpoint
pub struct Metrics {
    pub start_time: Instant,
    pub total_requests: AtomicU64,
    pub cache_hits: AtomicU64,
    pub cache_misses: AtomicU64,
    pub upstream_errors: AtomicU64,
    pub packages_scanned: AtomicU64,
    pub packages_blocked: AtomicU64,
    pub malware_detected: AtomicU64,
}

impl Metrics {
    pub fn new() -> Self {
        Self {
            start_time: Instant::now(),
            total_requests: AtomicU64::new(0),
            cache_hits: AtomicU64::new(0),
            cache_misses: AtomicU64::new(0),
            upstream_errors: AtomicU64::new(0),
            packages_scanned: AtomicU64::new(0),
            packages_blocked: AtomicU64::new(0),
            malware_detected: AtomicU64::new(0),
        }
    }
}

pub fn create_metrics_router() -> Router {
    Router::new().route("/metrics", routing::get(metrics_handler))
}

async fn metrics_handler() -> impl IntoResponse {
    let uptime = Instant::now()
        .duration_since(Instant::now() - std::time::Duration::MAX)
        .as_secs();

    let body = format!(
        "# HELP depwarden_uptime_seconds Server uptime\n\
         # TYPE depwarden_uptime_seconds gauge\n\
         depwarden_uptime_seconds {}\n",
        uptime
    );

    (StatusCode::OK, [("Content-Type", "text/plain; charset=utf-8")], body)
}