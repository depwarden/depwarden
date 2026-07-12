use axum::{extract::Path as AxumPath, http::StatusCode, response::Json, routing, Router};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

use crate::cache;
use crate::proxy;
use crate::security;

/// API router for DepWarden configuration endpoints
pub fn create_api_router(
    proxy: Arc<proxy::Proxy>,
) -> Router {
    Router::new()
        .route("/api/v1/health", routing::get(health))
        .route("/api/v1/stats", routing::get(stats))
        .route("/api/v1/config/delay", routing::get(get_delay).put(update_delay))
        .route("/api/v1/config/security", routing::get(get_security).put(update_security))
        .route("/api/v1/cache", routing::get(get_cache))
        .route("/api/v1/whitelist", routing::post(add_whitelist).delete(remove_whitelist))
        .with_state(proxy)
}

#[derive(Serialize)]
struct HealthResponse {
    status: String,
    version: String,
}

async fn health() -> Json<HealthResponse> {
    Json(HealthResponse {
        status: "healthy".to_string(),
        version: "1.0.0".to_string(),
    })
}

async fn stats(proxy: axum::extract::State<Arc<proxy::Proxy>>) -> Json<serde_json::Value> {
    let total = proxy.total_requests.load(std::sync::atomic::Ordering::Relaxed);
    let hits = proxy.cache_hits.load(std::sync::atomic::Ordering::Relaxed);
    let hit_rate = if total > 0 {
        (hits as f64 / total as f64) * 100.0
    } else {
        0.0
    };

    Json(serde_json::json!({
        "proxy": {
            "total_requests": total,
            "cache_hits": hits,
            "hit_rate": format!("{:.1}%", hit_rate),
        },
        "cache": proxy.cache.stats(),
        "delay": proxy.delay.stats(),
        "scanner": proxy.scanner.stats(),
        "sfw": proxy.sfw.stats(),
        "malware": proxy.malware.stats(),
    }))
}

async fn get_delay(proxy: axum::extract::State<Arc<proxy::Proxy>>) -> Json<serde_json::Value> {
    Json(proxy.delay.stats())
}

#[derive(Deserialize)]
struct DelayUpdate {
    enabled: Option<bool>,
    duration_seconds: Option<u64>,
}

async fn update_delay(
    proxy: axum::extract::State<Arc<proxy::Proxy>>,
    axum::Json(cfg): axum::Json<DelayUpdate>,
) -> Json<serde_json::Value> {
    if let Some(enabled) = cfg.enabled {
        proxy.delay.set_enabled(enabled);
    }
    if let Some(secs) = cfg.duration_seconds {
        proxy.delay.set_delay(std::time::Duration::from_secs(secs));
    }
    Json(proxy.delay.stats())
}

async fn get_security(proxy: axum::extract::State<Arc<proxy::Proxy>>) -> Json<serde_json::Value> {
    Json(serde_json::json!({
        "block_postinstall": proxy.scanner.stats()["block_enabled"],
        "sfw_enabled": proxy.sfw.stats()["enabled"],
        "malware_scanning": proxy.malware.stats()["enabled"],
    }))
}

#[derive(Deserialize)]
struct SecurityUpdate {
    block_postinstall: Option<bool>,
    sfw_enabled: Option<bool>,
    malware_scanning: Option<bool>,
}

async fn update_security(
    proxy: axum::extract::State<Arc<proxy::Proxy>>,
    axum::Json(cfg): axum::Json<SecurityUpdate>,
) -> Json<serde_json::Value> {
    if let Some(enabled) = cfg.block_postinstall {
        proxy.scanner.set_block_enabled(enabled);
    }
    if let Some(enabled) = cfg.sfw_enabled {
        proxy.sfw.set_enabled(enabled);
    }
    if let Some(enabled) = cfg.malware_scanning {
        proxy.malware.set_enabled(enabled);
    }
    Json(serde_json::json!({
        "block_postinstall": proxy.scanner.stats()["block_enabled"],
        "sfw_enabled": proxy.sfw.stats()["enabled"],
        "malware_scanning": proxy.malware.stats()["enabled"],
    }))
}

async fn get_cache(proxy: axum::extract::State<Arc<proxy::Proxy>>) -> Json<serde_json::Value> {
    Json(serde_json::json!(proxy.cache.stats()))
}

#[derive(Deserialize)]
struct WhitelistRequest {
    packages: Vec<String>,
}

async fn add_whitelist(
    proxy: axum::extract::State<Arc<proxy::Proxy>>,
    axum::Json(req): axum::Json<WhitelistRequest>,
) -> Json<serde_json::Value> {
    proxy.delay.add_to_whitelist(&req.packages);
    Json(serde_json::json!({ "added": req.packages }))
}

async fn remove_whitelist(
    proxy: axum::extract::State<Arc<proxy::Proxy>>,
    axum::Json(req): axum::Json<WhitelistRequest>,
) -> Json<serde_json::Value> {
    proxy.delay.remove_from_whitelist(&req.packages);
    Json(serde_json::json!({ "removed": req.packages }))
}