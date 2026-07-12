use axum::{
    body::Body,
    extract::Request,
    http::StatusCode,
    response::IntoResponse,
    routing,
    Router,
};
use std::sync::Arc;
use tracing_subscriber::EnvFilter;

mod api;
mod cache;
mod config;
mod metrics;
mod proxy;
mod security;

#[tokio::main]
async fn main() {
    // Initialize logging
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    // Load configuration
    let cfg = config::AppConfig::from_env();

    tracing::info!("DepWarden v1.0.0 starting...");
    tracing::info!(
        "Cache: dir={}, max_size={}, ttl={:?}",
        cfg.cache_dir,
        cfg.cache_max_size,
        cfg.cache_ttl
    );

    // Initialize cache
    let cache_store = Arc::new(cache::Cache::new(
        &cfg.cache_dir,
        cfg.cache_max_size,
        cfg.cache_ttl,
    ));

    // Initialize security engines
    let delay_engine = Arc::new(security::delay::PackageDelay::new(
        cfg.delay_enabled,
        cfg.delay_duration,
    ));
    let script_scanner = Arc::new(security::script_scanner::ScriptScanner::new(
        cfg.block_postinstall,
    ));
    let sfw_engine = Arc::new(security::sfw::SFW::new(cfg.sfw_enabled, "firejail"));
    let malware_detector = Arc::new(security::malware::MalwareDetector::new(
        cfg.malware_enabled,
    ));

    tracing::info!("Package delay: enabled={}", cfg.delay_enabled);
    tracing::info!("Post-install scanner: block_enabled={}", cfg.block_postinstall);
    tracing::info!("Malware detector: enabled={}", cfg.malware_enabled);

    // Initialize proxy
    let proxy_handler = Arc::new(proxy::Proxy::new(
        cache_store,
        delay_engine,
        script_scanner,
        sfw_engine,
        malware_detector,
    ));

    // Build router
    let app = Router::new()
        // Proxy routes
        .route("/pypi/*path", routing::any(proxy_route))
        .route("/npm/*path", routing::any(proxy_route))
        // API routes
        .nest("/", api::create_api_router(proxy_handler.clone()))
        // Metrics routes
        .nest("/", metrics::create_metrics_router())
        // Health check
        .route("/healthz", routing::get(healthz))
        // Root
        .route("/", routing::get(root))
        .with_state(proxy_handler.clone());

    // Start server
    let addr = format!("{}:{}", cfg.listen_addr, cfg.port);
    tracing::info!("DepWarden proxy listening on {}", addr);

    let listener = tokio::net::TcpListener::bind(&addr).await.unwrap();
    axum::serve(listener, app)
        .with_graceful_shutdown(shutdown_signal())
        .await
        .unwrap();
}

async fn proxy_route(
    proxy: axum::extract::State<Arc<proxy::Proxy>>,
    req: Request,
) -> Response {
    let path = req.uri().path().to_string();
    proxy.total_requests.fetch_add(1, std::sync::atomic::Ordering::Relaxed);

    // Find matching registry
    let registry = match proxy.find_registry(&path) {
        Some(r) => r.clone(),
        None => return (StatusCode::NOT_FOUND, "Not found").into_response(),
    };

    let path_clone = path.clone();

    // Handle package download with caching
    if proxy::Proxy::is_package_download(&path) {
        return handle_package_download(proxy, registry, &path_clone).await;
    }

    // Handle metadata passthrough
    let upstream_result = proxy.handle_request(&registry, &path_clone).await;

    match upstream_result {
        Ok(upstream_resp) => {
            let status = upstream_resp.status();
            let headers = upstream_resp.headers().clone();
            let body = upstream_resp.bytes().await.unwrap_or_default();

            let mut response_builder = Response::builder()
                .status(status)
                .header("X-DepWarden", "proxy");

            for (key, value) in headers.iter() {
                let name = key.as_str();
                if let Ok(val) = value.to_str() {
                    response_builder = response_builder.header(name, val);
                }
            }

            response_builder.body(Body::from(body)).unwrap_or_default()
        }
        Err(_e) => {
            (StatusCode::BAD_GATEWAY, "Upstream error").into_response()
        }
    }
}

async fn handle_package_download(
    proxy: Arc<proxy::Proxy>,
    registry: proxy::RegistryConfig,
    path: &str,
) -> Response {
    let pkg_path = path.trim_start_matches(&registry.proxy_path);
    let pkg_name = if let Some(idx) = pkg_path.rfind('/') {
        &pkg_path[idx + 1..]
    } else {
        pkg_path
    };
    let version = ""; // Extracted from path in production

    // Check cache first
    if let Some(_entry) = proxy.cache.get(&registry.name, pkg_name, version) {
        proxy.cache_hits.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        if let Ok(data) = tokio::fs::read(&_entry.path).await {
            return Response::builder()
                .status(200)
                .header("X-Cache", "HIT")
                .header("X-DepWarden", "cached")
                .body(Body::from(data))
                .unwrap_or_default();
        }
    }

    // Check delay
    let (is_delayed, remaining) = proxy.delay.is_delayed(&registry.name, pkg_name, version);
    if is_delayed {
        return Response::builder()
            .status(StatusCode::TOO_EARLY)
            .header("Retry-After", format!("{:.0}", remaining.as_secs_f64()))
            .header("X-DepWarden", "delayed")
            .body(Body::from(format!(
                "Package delayed for zero-day protection. Retry after {}s.",
                remaining.as_secs()
            )))
            .unwrap_or_default();
    }

    // Mark as seen
    proxy.delay.record_seen(&registry.name, pkg_name, version);

    // Fetch from upstream
    match proxy.handle_request(&registry, path).await {
        Ok(upstream_resp) => {
            let status = upstream_resp.status();
            if status != StatusCode::OK {
                let headers = upstream_resp.headers().clone();
                let body = upstream_resp.bytes().await.unwrap_or_default();
                let mut response = Response::builder().status(status);
                for (key, value) in headers.iter() {
                    let name = key.as_str();
                    if let Ok(val) = value.to_str() {
                        response = response.header(name, val);
                    }
                }
                return response.body(Body::from(body)).unwrap_or_default();
            }

            let body_bytes = upstream_resp.bytes().await.unwrap_or_default();

            // Malware scanning
            let (findings, is_malware) = proxy
                .malware
                .scan_package(&body_bytes, pkg_name, version);
            if is_malware {
                proxy.malware_detected
                    .fetch_add(findings.len() as u64, std::sync::atomic::Ordering::Relaxed);
                return (StatusCode::FORBIDDEN, "Package blocked by malware detection").into_response();
            }

            // Post-install script scanning
            if path.ends_with("package.json") {
                let content = String::from_utf8_lossy(&body_bytes);
                let (_script_findings, should_block) = proxy.scanner.scan_npm_scripts(pkg_name, version, &content);
                if should_block {
                    return (StatusCode::FORBIDDEN, "Package blocked: dangerous install scripts detected").into_response();
                }
            }

            // Store in cache
            let _ = proxy
                .cache
                .store(&registry.name, pkg_name, version, &body_bytes)
                .await;

            Response::builder()
                .status(200)
                .header("X-Cache", "MISS")
                .header("X-DepWarden", "cached")
                .body(Body::from(body_bytes))
                .unwrap_or_default()
        }
        Err(_e) => {
            (StatusCode::BAD_GATEWAY, "Upstream error").into_response()
        }
    }
}

async fn healthz() -> &'static str {
    "ok"
}

async fn root() -> impl IntoResponse {
    let body = serde_json::json!({
        "service": "DepWarden",
        "version": "1.0.0",
        "endpoints": {
            "pypi_proxy": "/pypi/",
            "npm_proxy": "/npm/",
            "api": "/api/v1/",
            "metrics": "/metrics",
            "health": "/healthz"
        }
    });
    (StatusCode::OK, [("Content-Type", "application/json")], serde_json::to_string(&body).unwrap())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        tokio::signal::ctrl_c()
            .await
            .expect("Failed to install Ctrl+C handler");
    };

    let terminate = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("Failed to install SIGTERM handler")
            .recv()
            .await;
    };

    tokio::select! {
        _ = ctrl_c => {},
        _ = terminate => {},
    }

    tracing::info!("Shutting down...");
}