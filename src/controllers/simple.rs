//! HTTP handlers for the PEP 503 / PEP 691 simple index proxy routes.
//!
//! Routes registered here:
//!
//! | Method | Path | Description |
//! |--------|------|-------------|
//! | GET    | `/simple/`            | Proxy root index from upstream, no filtering |
//! | GET    | `/simple/{package}/`  | Package version list, filtered by quarantine |

// `#[debug_handler]` expands to a diverging helper fn that trips two nursery
// lints.  Suppress them for this module only.
#![allow(clippy::diverging_sub_expression)]
#![allow(clippy::items_after_statements)]

use std::fmt::Write as _;

use axum::{
    extract::Path,
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
};
use loco_rs::prelude::*;
use serde::Serialize;

use crate::{
    config::ProxyConfig,
    filter::filter_index,
    pypi::{fetch_simple_index, PackageFile, PypiError},
};

// ---------------------------------------------------------------------------
// Shared HTTP client — stored in SharedStore so it is reused across requests.
// ---------------------------------------------------------------------------

/// Wrapper so `reqwest::Client` can live in Loco's `SharedStore`.
#[derive(Clone)]
pub struct HttpClient(pub reqwest::Client);

// ---------------------------------------------------------------------------
// Route registration
// ---------------------------------------------------------------------------

pub fn routes() -> Routes {
    Routes::new()
        .add("/simple//", get(root_index))
        .add("/simple/{package}//", get(package_index))
}

// ---------------------------------------------------------------------------
// GET /simple/
// ---------------------------------------------------------------------------

/// Proxy the `PyPI` root simple index to the caller without filtering.
///
/// The response body and `Content-Type` are forwarded verbatim from upstream.
#[debug_handler]
pub async fn root_index(
    State(ctx): State<AppContext>,
    SharedStore(config): SharedStore<ProxyConfig>,
    SharedStore(http): SharedStore<HttpClient>,
) -> Result<Response> {
    let url = format!("{}/simple/", config.upstream_url.trim_end_matches('/'));

    let upstream = http
        .0
        .get(&url)
        .send()
        .await
        .map_err(|e| loco_rs::Error::Message(format!("upstream request failed: {e}")))?;

    let content_type = upstream
        .headers()
        .get(header::CONTENT_TYPE)
        .cloned()
        .unwrap_or_else(|| header::HeaderValue::from_static("text/html; charset=utf-8"));

    let status = upstream.status();
    let body = upstream
        .bytes()
        .await
        .map_err(|e| loco_rs::Error::Message(format!("upstream read failed: {e}")))?;

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, content_type);

    // ctx is kept in the signature so Loco's SharedStore extractors compile
    // against the same `AppContext` state type.
    drop(ctx);

    Ok((
        StatusCode::from_u16(status.as_u16()).unwrap_or(StatusCode::BAD_GATEWAY),
        headers,
        body,
    )
        .into_response())
}

// ---------------------------------------------------------------------------
// GET /simple/{package}/
// ---------------------------------------------------------------------------

/// Serve a filtered package index.
///
/// Steps:
/// 1. Inspect the `Accept` header to decide HTML vs. `PEP 691` JSON.
/// 2. Fetch the index from upstream via [`fetch_simple_index`].
/// 3. Apply the approval filter via [`filter_index`].
/// 4. Return 404 if no files survive; otherwise serialise and respond.
#[debug_handler]
pub async fn package_index(
    State(ctx): State<AppContext>,
    SharedStore(config): SharedStore<ProxyConfig>,
    SharedStore(http): SharedStore<HttpClient>,
    Path(package): Path<String>,
    headers: HeaderMap,
) -> Result<Response> {
    // 1. Decide format from Accept header.
    let accept_json = headers
        .get(header::ACCEPT)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| v.contains("application/vnd.pypi.simple.v1+json"));

    // 2. Fetch from upstream.
    let index = match fetch_simple_index(&http.0, &config.upstream_url, &package, accept_json).await
    {
        Ok(idx) => idx,
        Err(PypiError::NotFound { .. }) => {
            return Ok((StatusCode::NOT_FOUND, "Not Found").into_response())
        }
        Err(e) => return Err(loco_rs::Error::Message(format!("upstream error: {e}"))),
    };

    // 3. Apply approval filter.
    let filtered = filter_index(index, &package, &config, &ctx.db, &http.0)
        .await
        .map_err(|e| loco_rs::Error::Message(format!("filter error: {e}")))?;

    // 4. If nothing remains, the package is effectively invisible.
    if filtered.files.is_empty() {
        return Ok((StatusCode::NOT_FOUND, "Not Found").into_response());
    }

    // 5. Serialise.
    if accept_json {
        Ok(render_json(&package, &filtered.files).into_response())
    } else {
        Ok(render_html(&package, &filtered.files).into_response())
    }
}

// ---------------------------------------------------------------------------
// Serialisers
// ---------------------------------------------------------------------------

/// Render the approved files as a minimal PEP 503 HTML simple index.
fn render_html(package: &str, files: &[PackageFile]) -> impl IntoResponse {
    let escaped_pkg = html_escape(package);
    let mut body = format!(
        "<!DOCTYPE html>\n<html>\n  <head><title>Links for {escaped_pkg}</title></head>\n  \
         <body>\n    <h1>Links for {escaped_pkg}</h1>\n"
    );
    for f in files {
        let yanked_attr = if f.yanked { " data-yanked=\"\"" } else { "" };
        let requires_python_attr = f.requires_python.as_ref().map_or_else(String::new, |rp| {
            format!(" data-requires-python=\"{}\"", html_escape(rp))
        });
        let _ = writeln!(
            body,
            "    <a href=\"{}\"{}{}>{}</a>",
            html_escape(&f.url),
            yanked_attr,
            requires_python_attr,
            html_escape(&f.filename)
        );
    }
    body.push_str("  </body>\n</html>");

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        body,
    )
}

/// `PEP 691` JSON response body.
#[derive(Serialize)]
struct JsonIndex<'a> {
    meta: JsonMeta,
    name: &'a str,
    files: Vec<JsonFile<'a>>,
}

#[derive(Serialize)]
struct JsonMeta {
    #[serde(rename = "api-version")]
    api_version: &'static str,
}

#[derive(Serialize)]
struct JsonFile<'a> {
    filename: &'a str,
    url: &'a str,
    hashes: &'a std::collections::HashMap<String, String>,
    yanked: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    requires_python: Option<&'a str>,
}

/// Render the approved files as a `PEP 691` JSON simple index.
fn render_json(package: &str, files: &[PackageFile]) -> impl IntoResponse {
    let body = JsonIndex {
        meta: JsonMeta { api_version: "1.0" },
        name: package,
        files: files
            .iter()
            .map(|f| JsonFile {
                filename: &f.filename,
                url: &f.url,
                hashes: &f.hashes,
                yanked: f.yanked,
                requires_python: f.requires_python.as_deref(),
            })
            .collect(),
    };

    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, "application/vnd.pypi.simple.v1+json")],
        serde_json::to_string(&body).unwrap_or_default(),
    )
}

// ---------------------------------------------------------------------------
// Helper
// ---------------------------------------------------------------------------

/// Minimal HTML escaping for attribute values and text content.
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::significant_drop_tightening)]
mod tests {
    use super::*;
    use crate::{app::App, models::package_versions};
    use axum_test::{TestResponse, TestServer};
    use chrono::Utc;
    use loco_rs::testing::prelude::boot_test;
    use serial_test::serial;

    // ── helpers ──────────────────────────────────────────────────────────────

    /// Return a [`chrono::NaiveDateTime`] that is `days` days before now (UTC).
    fn days_ago(days: i64) -> chrono::NaiveDateTime {
        (Utc::now() - chrono::Duration::days(days)).naive_utc()
    }

    /// Build a minimal PEP 503 HTML simple-index body for `files`.
    fn html_index(pkg: &str, files: &[(&str, &str)]) -> String {
        let mut body =
            format!("<!DOCTYPE html><html><head><title>Links for {pkg}</title></head><body>\n");
        for (name, href) in files {
            let _ = writeln!(
                body,
                "<a href=\"{href}\" data-requires-python=\">=3.8\">{name}</a>"
            );
        }
        body.push_str("</body></html>");
        body
    }

    // ── test: root_index proxies verbatim ────────────────────────────────────

    #[tokio::test]
    #[serial]
    async fn root_index_proxies_response_verbatim() {
        let mut upstream = mockito::Server::new_async().await;
        let mock = upstream
            .mock("GET", "/simple/")
            .with_status(200)
            .with_header("content-type", "text/html; charset=utf-8")
            .with_body(
                "<!DOCTYPE html><html><body><a href=\"/simple/requests/\">requests</a></body></html>",
            )
            .create_async()
            .await;

        let boot = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        // Override the upstream URL in the shared store so the handler
        // points at our mockito server.
        ctx.shared_store.insert(ProxyConfig {
            delay_days: 7,
            upstream_url: upstream.url(),
        });
        ctx.shared_store.insert(HttpClient(reqwest::Client::new()));

        let server = TestServer::new(boot.router.clone().unwrap()).unwrap();
        let resp: TestResponse = server.get("/simple/").await;

        mock.assert_async().await;
        assert_eq!(resp.status_code(), StatusCode::OK);
        let body = resp.text();
        assert!(
            body.contains("requests"),
            "root index body should be proxied"
        );
    }

    // ── test: all versions in quarantine → 404 ───────────────────────────────

    #[tokio::test]
    #[serial]
    async fn package_index_all_in_quarantine_returns_404() {
        let pkg = "requests";
        // Version uploaded yesterday — within 7-day quarantine.
        let files = [(
            "requests-2.32.0.tar.gz",
            "/packages/requests-2.32.0.tar.gz#sha256=abc",
        )];

        let mut upstream = mockito::Server::new_async().await;
        let index_mock = upstream
            .mock("GET", "/simple/requests/")
            .with_status(200)
            .with_header("content-type", "text/html; charset=utf-8")
            .with_body(html_index(pkg, &files))
            .create_async()
            .await;

        // The upload-time JSON endpoint — returns "uploaded 1 day ago".
        let one_day_ago = (Utc::now() - chrono::Duration::days(1))
            .format("%Y-%m-%dT%H:%M:%S%.6fZ")
            .to_string();
        let json_body = format!(
            r#"{{"info":{{"name":"{pkg}"}},"releases":{{"2.32.0":[{{"upload_time_iso_8601":"{one_day_ago}"}}]}}}}"#
        );
        let json_mock = upstream
            .mock("GET", "/pypi/requests/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(json_body)
            .create_async()
            .await;

        let boot = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        ctx.shared_store.insert(ProxyConfig {
            delay_days: 7,
            upstream_url: upstream.url(),
        });
        ctx.shared_store.insert(HttpClient(reqwest::Client::new()));

        let server = TestServer::new(boot.router.clone().unwrap()).unwrap();
        let resp: TestResponse = server.get("/simple/requests/").await;

        index_mock.assert_async().await;
        json_mock.assert_async().await;
        assert_eq!(resp.status_code(), StatusCode::NOT_FOUND);
    }

    // ── test: some versions approved → 200 with only approved versions ────────

    #[tokio::test]
    #[serial]
    async fn package_index_partial_approval_returns_filtered_html() {
        let pkg = "requests";

        // v2.31.0 uploaded 10 days ago (approved), v2.32.0 uploaded 1 day ago (blocked).
        let boot = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;
        package_versions::insert(&ctx.db, pkg, "2.31.0", days_ago(10))
            .await
            .expect("insert failed");

        let files = [
            (
                "requests-2.31.0.tar.gz",
                "/packages/requests-2.31.0.tar.gz#sha256=old",
            ),
            (
                "requests-2.32.0.tar.gz",
                "/packages/requests-2.32.0.tar.gz#sha256=new",
            ),
        ];

        let mut upstream = mockito::Server::new_async().await;
        let index_mock = upstream
            .mock("GET", "/simple/requests/")
            .with_status(200)
            .with_header("content-type", "text/html; charset=utf-8")
            .with_body(html_index(pkg, &files))
            .create_async()
            .await;

        // Upload-time for 2.32.0 (1 day ago) — 2.31.0 already in DB.
        let one_day_ago = (Utc::now() - chrono::Duration::days(1))
            .format("%Y-%m-%dT%H:%M:%S%.6fZ")
            .to_string();
        let ten_days_ago = days_ago(10).format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string();
        let json_body = format!(
            r#"{{"info":{{"name":"{pkg}"}},"releases":{{"2.31.0":[{{"upload_time_iso_8601":"{ten_days_ago}"}}],"2.32.0":[{{"upload_time_iso_8601":"{one_day_ago}"}}]}}}}"#
        );
        let json_mock = upstream
            .mock("GET", "/pypi/requests/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(json_body)
            .create_async()
            .await;

        ctx.shared_store.insert(ProxyConfig {
            delay_days: 7,
            upstream_url: upstream.url(),
        });
        ctx.shared_store.insert(HttpClient(reqwest::Client::new()));

        let server = TestServer::new(boot.router.clone().unwrap()).unwrap();
        let resp: TestResponse = server.get("/simple/requests/").await;

        index_mock.assert_async().await;
        json_mock.assert_async().await;
        assert_eq!(resp.status_code(), StatusCode::OK);

        let body = resp.text();
        assert!(
            body.contains("requests-2.31.0.tar.gz"),
            "approved version must appear"
        );
        assert!(
            !body.contains("requests-2.32.0.tar.gz"),
            "quarantined version must be absent"
        );
    }

    // ── test: JSON Accept header → PEP 691 JSON response ────────────────────

    #[tokio::test]
    #[serial]
    async fn package_index_json_accept_returns_pep691_json() {
        let pkg = "requests";

        let boot = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;
        // Pre-load version as old enough.
        package_versions::insert(&ctx.db, pkg, "2.31.0", days_ago(10))
            .await
            .expect("insert failed");

        let json_index_body = r#"{
  "meta": {"api-version": "1.0"},
  "name": "requests",
  "files": [
    {
      "filename": "requests-2.31.0.tar.gz",
      "url": "https://files.pypi.org/packages/requests-2.31.0.tar.gz",
      "hashes": {"sha256": "abc"},
      "requires_python": ">=3.8"
    }
  ]
}"#;

        let mut upstream = mockito::Server::new_async().await;
        let index_mock = upstream
            .mock("GET", "/simple/requests/")
            .match_header("accept", "application/vnd.pypi.simple.v1+json")
            .with_status(200)
            .with_header("content-type", "application/vnd.pypi.simple.v1+json")
            .with_body(json_index_body)
            .create_async()
            .await;

        // Version 2.31.0 is already in the DB (10 days old) so no upload-time
        // fetch will happen.

        ctx.shared_store.insert(ProxyConfig {
            delay_days: 7,
            upstream_url: upstream.url(),
        });
        ctx.shared_store.insert(HttpClient(reqwest::Client::new()));

        let server = TestServer::new(boot.router.clone().unwrap()).unwrap();
        let resp: TestResponse = server
            .get("/simple/requests/")
            .add_header(
                header::ACCEPT,
                axum::http::HeaderValue::from_static("application/vnd.pypi.simple.v1+json"),
            )
            .await;

        index_mock.assert_async().await;
        assert_eq!(resp.status_code(), StatusCode::OK);

        let ct = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v: &axum::http::HeaderValue| v.to_str().ok())
            .unwrap_or("");
        assert!(
            ct.contains("application/vnd.pypi.simple.v1+json"),
            "content-type must be PEP 691 JSON, got: {ct}"
        );

        let body = resp.text();
        let parsed: serde_json::Value =
            serde_json::from_str(&body).expect("response must be valid JSON");
        assert_eq!(parsed["name"], "requests");
        assert!(
            parsed["files"].as_array().is_some_and(|a| !a.is_empty()),
            "files array must be present and non-empty"
        );
    }

    // ── test: upstream 404 → proxy 404 ───────────────────────────────────────

    #[tokio::test]
    #[serial]
    async fn package_index_unknown_package_returns_404() {
        let mut upstream = mockito::Server::new_async().await;
        let mock = upstream
            .mock("GET", "/simple/no-such-package/")
            .with_status(404)
            .with_body("Not Found")
            .create_async()
            .await;

        let boot = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;
        ctx.shared_store.insert(ProxyConfig {
            delay_days: 7,
            upstream_url: upstream.url(),
        });
        ctx.shared_store.insert(HttpClient(reqwest::Client::new()));

        let server = TestServer::new(boot.router.clone().unwrap()).unwrap();
        let resp: TestResponse = server.get("/simple/no-such-package/").await;

        mock.assert_async().await;
        assert_eq!(resp.status_code(), StatusCode::NOT_FOUND);
    }

    // ── test_get_simple_package_html ─────────────────────────────────────────

    /// GET /simple/requests/ with HTML Accept, delay=0 → 200 HTML with all
    /// versions present and using the correct PEP 503 HTML structure.
    #[tokio::test]
    #[serial]
    async fn test_get_simple_package_html() {
        let pkg = "requests";
        let files = [
            (
                "requests-2.31.0.tar.gz",
                "/packages/requests-2.31.0.tar.gz#sha256=old",
            ),
            (
                "requests-2.32.0.tar.gz",
                "/packages/requests-2.32.0.tar.gz#sha256=new",
            ),
        ];

        let mut upstream = mockito::Server::new_async().await;
        let index_mock = upstream
            .mock("GET", "/simple/requests/")
            .with_status(200)
            .with_header("content-type", "text/html; charset=utf-8")
            .with_body(html_index(pkg, &files))
            .create_async()
            .await;

        // delay=0 — all versions approved regardless of upload time, but the
        // filter still fetches upload times for versions absent from the DB.
        let two_days_ago = days_ago(2).format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string();
        let three_days_ago = days_ago(3).format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string();
        let json_body = format!(
            r#"{{"info":{{"name":"{pkg}"}},"releases":{{"2.31.0":[{{"upload_time_iso_8601":"{three_days_ago}"}}],"2.32.0":[{{"upload_time_iso_8601":"{two_days_ago}"}}]}}}}"#
        );
        let json_mock = upstream
            .mock("GET", "/pypi/requests/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(json_body)
            .create_async()
            .await;

        let boot = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        ctx.shared_store.insert(ProxyConfig {
            delay_days: 0,
            upstream_url: upstream.url(),
        });
        ctx.shared_store.insert(HttpClient(reqwest::Client::new()));

        let server = TestServer::new(boot.router.clone().unwrap()).unwrap();
        let resp: TestResponse = server.get("/simple/requests/").await;

        index_mock.assert_async().await;
        json_mock.assert_async().await;

        assert_eq!(resp.status_code(), StatusCode::OK);
        let ct = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            ct.contains("text/html"),
            "content-type must be HTML, got: {ct}"
        );

        let body = resp.text();
        // Both versions must appear (delay=0).
        assert!(
            body.contains("requests-2.31.0.tar.gz"),
            "old version must be present"
        );
        assert!(
            body.contains("requests-2.32.0.tar.gz"),
            "new version must be present (delay=0)"
        );
        // Verify PEP 503 structure.
        assert!(
            body.contains("<title>Links for requests</title>"),
            "must have title"
        );
        assert!(body.contains("<h1>Links for requests</h1>"), "must have h1");
    }

    // ── test_get_simple_package_json ─────────────────────────────────────────

    /// GET /simple/requests/ with PEP 691 JSON Accept → 200 JSON with correct
    /// Content-Type, api-version, name, files array including hashes and yanked.
    #[tokio::test]
    #[serial]
    async fn test_get_simple_package_json() {
        let pkg = "requests";

        let boot = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;
        // Pre-load version as old enough to pass any delay gate.
        package_versions::insert(&ctx.db, pkg, "2.31.0", days_ago(10))
            .await
            .expect("insert failed");

        let json_index_body = r#"{
  "meta": {"api-version": "1.0"},
  "name": "requests",
  "files": [
    {
      "filename": "requests-2.31.0.tar.gz",
      "url": "https://files.pypi.org/packages/requests-2.31.0.tar.gz",
      "hashes": {"sha256": "abc"},
      "requires_python": ">=3.8"
    }
  ]
}"#;

        let mut upstream = mockito::Server::new_async().await;
        let index_mock = upstream
            .mock("GET", "/simple/requests/")
            .match_header("accept", "application/vnd.pypi.simple.v1+json")
            .with_status(200)
            .with_header("content-type", "application/vnd.pypi.simple.v1+json")
            .with_body(json_index_body)
            .create_async()
            .await;

        ctx.shared_store.insert(ProxyConfig {
            delay_days: 7,
            upstream_url: upstream.url(),
        });
        ctx.shared_store.insert(HttpClient(reqwest::Client::new()));

        let server = TestServer::new(boot.router.clone().unwrap()).unwrap();
        let resp: TestResponse = server
            .get("/simple/requests/")
            .add_header(
                header::ACCEPT,
                axum::http::HeaderValue::from_static("application/vnd.pypi.simple.v1+json"),
            )
            .await;

        index_mock.assert_async().await;
        assert_eq!(resp.status_code(), StatusCode::OK);

        let ct = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            ct.contains("application/vnd.pypi.simple.v1+json"),
            "content-type must be PEP 691 JSON, got: {ct}"
        );

        let body = resp.text();
        let parsed: serde_json::Value =
            serde_json::from_str(&body).expect("response must be valid JSON");
        assert_eq!(parsed["meta"]["api-version"], "1.0");
        assert_eq!(parsed["name"], "requests");
        let files = parsed["files"].as_array().expect("files must be array");
        assert!(!files.is_empty(), "files array must be non-empty");
        // Verify required PEP 691 fields are present.
        let first_file = &files[0];
        assert!(
            first_file["filename"].is_string(),
            "filename must be present"
        );
        assert!(first_file["url"].is_string(), "url must be present");
        assert!(first_file["hashes"].is_object(), "hashes must be present");
        assert_eq!(
            first_file["hashes"]["sha256"], "abc",
            "the upstream sha256 hash must be passed through, not dropped"
        );
        assert!(first_file["yanked"].is_boolean(), "yanked must be present");
    }

    // ── test_get_simple_package_filters_new_version ──────────────────────────

    /// delay=7, one version uploaded 1 day ago (blocked), one 10 days ago
    /// (approved) → only the old one appears in the response.
    #[tokio::test]
    #[serial]
    async fn test_get_simple_package_filters_new_version() {
        let pkg = "requests";

        let boot = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;
        // Pre-populate the old version so it is already known to the DB.
        package_versions::insert(&ctx.db, pkg, "2.31.0", days_ago(10))
            .await
            .expect("insert failed");

        let files = [
            (
                "requests-2.31.0.tar.gz",
                "/packages/requests-2.31.0.tar.gz#sha256=old",
            ),
            (
                "requests-2.32.0.tar.gz",
                "/packages/requests-2.32.0.tar.gz#sha256=new",
            ),
        ];

        let mut upstream = mockito::Server::new_async().await;
        let index_mock = upstream
            .mock("GET", "/simple/requests/")
            .with_status(200)
            .with_header("content-type", "text/html; charset=utf-8")
            .with_body(html_index(pkg, &files))
            .create_async()
            .await;

        // Upload time for the new version (1 day ago — within quarantine).
        let one_day_ago = days_ago(1).format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string();
        let ten_days_ago = days_ago(10).format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string();
        let json_body = format!(
            r#"{{"info":{{"name":"{pkg}"}},"releases":{{"2.31.0":[{{"upload_time_iso_8601":"{ten_days_ago}"}}],"2.32.0":[{{"upload_time_iso_8601":"{one_day_ago}"}}]}}}}"#
        );
        let json_mock = upstream
            .mock("GET", "/pypi/requests/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(json_body)
            .create_async()
            .await;

        ctx.shared_store.insert(ProxyConfig {
            delay_days: 7,
            upstream_url: upstream.url(),
        });
        ctx.shared_store.insert(HttpClient(reqwest::Client::new()));

        let server = TestServer::new(boot.router.clone().unwrap()).unwrap();
        let resp: TestResponse = server.get("/simple/requests/").await;

        index_mock.assert_async().await;
        json_mock.assert_async().await;
        assert_eq!(resp.status_code(), StatusCode::OK);

        let body = resp.text();
        assert!(
            body.contains("requests-2.31.0.tar.gz"),
            "old (approved) version must appear"
        );
        assert!(
            !body.contains("requests-2.32.0.tar.gz"),
            "new (quarantined) version must be absent"
        );
    }

    // ── test_get_simple_package_404_when_all_filtered ────────────────────────

    /// delay=7, all listed versions are newer than 7 days → 404.
    #[tokio::test]
    #[serial]
    async fn test_get_simple_package_404_when_all_filtered() {
        let pkg = "requests";
        let files = [(
            "requests-2.99.0.tar.gz",
            "/packages/requests-2.99.0.tar.gz#sha256=abc",
        )];

        let mut upstream = mockito::Server::new_async().await;
        let index_mock = upstream
            .mock("GET", "/simple/requests/")
            .with_status(200)
            .with_header("content-type", "text/html; charset=utf-8")
            .with_body(html_index(pkg, &files))
            .create_async()
            .await;

        let one_day_ago = days_ago(1).format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string();
        let json_body = format!(
            r#"{{"info":{{"name":"{pkg}"}},"releases":{{"2.99.0":[{{"upload_time_iso_8601":"{one_day_ago}"}}]}}}}"#
        );
        let json_mock = upstream
            .mock("GET", "/pypi/requests/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(json_body)
            .create_async()
            .await;

        let boot = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;
        ctx.shared_store.insert(ProxyConfig {
            delay_days: 7,
            upstream_url: upstream.url(),
        });
        ctx.shared_store.insert(HttpClient(reqwest::Client::new()));

        let server = TestServer::new(boot.router.clone().unwrap()).unwrap();
        let resp: TestResponse = server.get("/simple/requests/").await;

        index_mock.assert_async().await;
        json_mock.assert_async().await;
        assert_eq!(resp.status_code(), StatusCode::NOT_FOUND);
    }

    // ── test_get_simple_package_upstream_404 ────────────────────────────────

    /// When upstream returns 404 for a package, the proxy also returns 404.
    #[tokio::test]
    #[serial]
    async fn test_get_simple_package_upstream_404() {
        let mut upstream = mockito::Server::new_async().await;
        let mock = upstream
            .mock("GET", "/simple/ghost-pkg/")
            .with_status(404)
            .with_body("Not Found")
            .create_async()
            .await;

        let boot = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;
        ctx.shared_store.insert(ProxyConfig {
            delay_days: 7,
            upstream_url: upstream.url(),
        });
        ctx.shared_store.insert(HttpClient(reqwest::Client::new()));

        let server = TestServer::new(boot.router.clone().unwrap()).unwrap();
        let resp: TestResponse = server.get("/simple/ghost-pkg/").await;

        mock.assert_async().await;
        assert_eq!(resp.status_code(), StatusCode::NOT_FOUND);
    }

    // ── test_get_simple_root ─────────────────────────────────────────────────

    /// GET /simple/ proxies the upstream root index verbatim.
    #[tokio::test]
    #[serial]
    async fn test_get_simple_root() {
        let mut upstream = mockito::Server::new_async().await;
        let mock = upstream
            .mock("GET", "/simple/")
            .with_status(200)
            .with_header("content-type", "text/html; charset=utf-8")
            .with_body(
                "<!DOCTYPE html><html><body>\
                 <a href=\"/simple/requests/\">requests</a>\
                 <a href=\"/simple/flask/\">flask</a>\
                 </body></html>",
            )
            .create_async()
            .await;

        let boot = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;
        ctx.shared_store.insert(ProxyConfig {
            delay_days: 7,
            upstream_url: upstream.url(),
        });
        ctx.shared_store.insert(HttpClient(reqwest::Client::new()));

        let server = TestServer::new(boot.router.clone().unwrap()).unwrap();
        let resp: TestResponse = server.get("/simple/").await;

        mock.assert_async().await;
        assert_eq!(resp.status_code(), StatusCode::OK);
        let body = resp.text();
        assert!(body.contains("requests"), "root index must list packages");
        assert!(body.contains("flask"), "root index must list all packages");
    }

    // ── test_render_html_escaping ─────────────────────────────────────────────

    /// Verify that `render_html` escapes special characters in the URL (href),
    /// filename (link text), and data-requires-python attribute, and that
    /// data-yanked and data-requires-python are emitted correctly.
    ///
    /// This is a pure unit test of the render path — no upstream / DB needed.
    #[test]
    fn test_render_html_escaping_and_attributes() {
        use crate::pypi::PackageFile;

        let files = vec![
            // File with a quote in the URL (potential attribute injection), yanked,
            // and a requires-python with a < character.
            PackageFile {
                filename: "my-pkg-1.0.tar.gz".to_string(),
                url: "/packages/my-pkg-1.0.tar.gz#sha256=ab\"cd".to_string(),
                requires_python: Some(">=3.8,<4".to_string()),
                yanked: true,
                hashes: std::collections::HashMap::new(),
            },
            // File with an ampersand in filename and no requires-python.
            PackageFile {
                filename: "pkg&name-2.0.tar.gz".to_string(),
                url: "/packages/pkg&name-2.0.tar.gz".to_string(),
                requires_python: None,
                yanked: false,
                hashes: std::collections::HashMap::new(),
            },
        ];

        // Call render_html and collect the response body via IntoResponse.
        use axum::body::to_bytes;
        let response = render_html("my-pkg", &files).into_response();
        let body_bytes = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(to_bytes(response.into_body(), usize::MAX))
            .unwrap();
        let body = std::str::from_utf8(&body_bytes).unwrap();

        // Title and h1 must use the package name.
        assert!(
            body.contains("<title>Links for my-pkg</title>"),
            "title missing: {body}"
        );
        assert!(
            body.contains("<h1>Links for my-pkg</h1>"),
            "h1 missing: {body}"
        );

        // The quote in the URL must be HTML-escaped so it cannot break out of
        // the href attribute.
        assert!(
            body.contains("href=\"/packages/my-pkg-1.0.tar.gz#sha256=ab&quot;cd\""),
            "href quote must be escaped: {body}"
        );
        // The raw un-escaped quote must NOT appear inside an attribute value.
        assert!(
            !body.contains("sha256=ab\"cd"),
            "raw quote must not appear in href: {body}"
        );

        // data-yanked must be present for the yanked file.
        assert!(
            body.contains("data-yanked=\"\""),
            "data-yanked missing: {body}"
        );

        // data-requires-python with < and > must be escaped.
        assert!(
            body.contains("data-requires-python=\"&gt;=3.8,&lt;4\""),
            "data-requires-python not escaped: {body}"
        );

        // Ampersand in filename must be escaped in link text.
        assert!(
            body.contains("pkg&amp;name-2.0.tar.gz"),
            "ampersand in filename must be escaped: {body}"
        );

        // The not-yanked file must not have data-yanked.
        assert!(
            !body.contains("pkg&amp;name-2.0.tar.gz\" data-yanked"),
            "non-yanked file must not have data-yanked: {body}"
        );
    }

    // ── test_routes_returns_handlers ─────────────────────────────────────────

    /// Directly call `routes()` to verify it is exercised and returns two
    /// handlers (the root-index route and the package-index route).
    #[test]
    fn test_routes_returns_handlers() {
        let r = routes();
        assert_eq!(
            r.handlers.len(),
            2,
            "routes() must register exactly 2 handlers"
        );
    }

    // ── test_root_index_upstream_unreachable_returns_error ───────────────────

    /// When the upstream host is unreachable the `root_index` handler must
    /// return a Loco `Error::Message` (exercising the `.map_err` on line 69).
    #[tokio::test]
    #[serial]
    async fn root_index_upstream_unreachable_returns_error() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        // Point at an invalid address so `send()` fails immediately.
        ctx.shared_store.insert(ProxyConfig {
            delay_days: 7,
            upstream_url: "http://127.0.0.1:1".to_string(), // port 1 is always refused
        });
        ctx.shared_store.insert(HttpClient(reqwest::Client::new()));

        let server = TestServer::new(boot.router.clone().unwrap()).unwrap();
        let resp = server.get("/simple/").await;

        // Loco converts unhandled errors to 500.
        assert_eq!(resp.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    // ── test_root_index_no_content_type_uses_default ─────────────────────────

    /// When the upstream response has no `Content-Type` header the handler
    /// must fall back to `text/html; charset=utf-8` (exercising line 75).
    #[tokio::test]
    #[serial]
    async fn root_index_no_content_type_uses_default() {
        let mut upstream = mockito::Server::new_async().await;
        let mock = upstream
            .mock("GET", "/simple/")
            .with_status(200)
            // Deliberately omit `with_header("content-type", ...)` so the
            // upstream response has no Content-Type.
            .with_body("<html><body>index</body></html>")
            .create_async()
            .await;

        let boot = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;
        ctx.shared_store.insert(ProxyConfig {
            delay_days: 7,
            upstream_url: upstream.url(),
        });
        ctx.shared_store.insert(HttpClient(reqwest::Client::new()));

        let server = TestServer::new(boot.router.clone().unwrap()).unwrap();
        let resp = server.get("/simple/").await;

        mock.assert_async().await;
        assert_eq!(resp.status_code(), StatusCode::OK);
        let ct = resp
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            ct.contains("text/html"),
            "must fall back to text/html content-type, got: {ct}"
        );
    }

    // ── test_root_index_truncated_body_returns_error ─────────────────────────

    /// When the upstream closes the connection before sending the full body,
    /// `bytes()` fails and the handler returns an error (exercising line 81).
    ///
    /// We spin up a raw TCP listener that sends valid HTTP headers advertising
    /// a 1000-byte body but then immediately closes the socket so `bytes()`
    /// sees a truncated stream.
    #[tokio::test]
    #[serial]
    async fn root_index_truncated_body_returns_error() {
        use tokio::io::AsyncWriteExt as _;
        use tokio::net::TcpListener;

        // Bind on an OS-assigned port.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Spawn a task: accept one connection, write headers only, then drop.
        tokio::spawn(async move {
            // unwrap: accept always succeeds on a just-bound local listener.
            let (mut stream, _) = listener.accept().await.unwrap();
            // Send a response that claims 1000 bytes of body but sends none.
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\n")
                .await;
            // Dropping `stream` closes the connection → reqwest bytes() fails.
        });

        let boot = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;
        ctx.shared_store.insert(ProxyConfig {
            delay_days: 7,
            upstream_url: format!("http://{addr}"),
        });
        ctx.shared_store.insert(HttpClient(
            reqwest::Client::builder().no_proxy().build().unwrap(),
        ));

        let server = TestServer::new(boot.router.clone().unwrap()).unwrap();
        let resp = server.get("/simple/").await;

        assert_eq!(resp.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    // ── test_package_index_upstream_5xx_returns_error ────────────────────────

    /// When upstream returns a non-404 error status (e.g. 503) for the simple
    /// index, `fetch_simple_index` returns `PypiError::UnexpectedStatus`, which
    /// is neither `NotFound` nor `Ok` — it hits the `Err(e)` arm at line 130.
    #[tokio::test]
    #[serial]
    async fn package_index_upstream_5xx_returns_error() {
        let mut upstream = mockito::Server::new_async().await;
        let mock = upstream
            .mock("GET", "/simple/broken-pkg/")
            .with_status(503)
            .with_body("Service Unavailable")
            .create_async()
            .await;

        let boot = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;
        ctx.shared_store.insert(ProxyConfig {
            delay_days: 7,
            upstream_url: upstream.url(),
        });
        ctx.shared_store.insert(HttpClient(reqwest::Client::new()));

        let server = TestServer::new(boot.router.clone().unwrap()).unwrap();
        let resp = server.get("/simple/broken-pkg/").await;

        mock.assert_async().await;
        assert_eq!(resp.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    // ── test_package_index_db_error_returns_error ────────────────────────────

    /// When the database has no schema, `filter_index` returns a
    /// `FilterError::Database` error, which hits the `.map_err` at line 136.
    ///
    /// We call `package_index` directly (bypassing the HTTP layer) so we can
    /// inject a bare in-memory `SQLite` (no schema) into the `AppContext`.
    #[tokio::test]
    #[serial]
    async fn package_index_db_error_returns_error() {
        let pkg = "requests";

        // Build a mock upstream that returns a valid simple-index response so
        // the fetch step succeeds and we reach the filter step.
        let mut upstream = mockito::Server::new_async().await;
        let files = [(
            "requests-2.31.0.tar.gz",
            "/packages/requests-2.31.0.tar.gz#sha256=abc",
        )];
        let _mock = upstream
            .mock("GET", "/simple/requests/")
            .with_status(200)
            .with_header("content-type", "text/html; charset=utf-8")
            .with_body(html_index(pkg, &files))
            .create_async()
            .await;

        // Boot normally to get a valid AppContext template, then swap the DB with
        // a bare in-memory SQLite (no schema) so filter_index fails on the first
        // table access.
        let boot = boot_test::<App>().await.expect("boot failed");
        let mut ctx = boot.app_context.clone();
        ctx.db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite failed");

        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: upstream.url(),
        };
        let http = HttpClient(reqwest::Client::new());
        let headers = HeaderMap::new();

        // Call the handler directly — it must return Err because the DB has no schema.
        let result = package_index(
            axum::extract::State(ctx),
            SharedStore(config),
            SharedStore(http),
            Path(pkg.to_string()),
            headers,
        )
        .await;

        assert!(
            result.is_err(),
            "handler must return Err when DB has no schema"
        );
    }
}
