//! HTTP handlers for the PEP 503 / PEP 691 simple index proxy routes.
//!
//! Routes registered here:
//!
//! | Method | Path | Description |
//! |--------|------|-------------|
//! | GET    | `/simple/`            | Proxy root index from upstream, no filtering |
//! | GET    | `/simple/{package}/`  | Package version list, filtered by quarantine |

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
    filter::{filter_index, FilterEnv},
    pypi::{fetch_simple_index, PackageFile, PypiError, UpstreamRef},
};

/// Wrapper so `reqwest::Client` can live in Loco's `SharedStore`.
#[derive(Clone)]
pub struct HttpClient(pub reqwest::Client);

/// Proxy the `PyPI` root simple index to the caller without filtering.
///
/// The response body is streamed and the `Content-Type` is forwarded verbatim
/// from upstream, so bytes reach the caller as they arrive rather than being
/// buffered in full.
///
/// # Errors
///
/// Returns a `loco_rs::Error::Message` if the upstream request fails to send.
/// A failure while reading the response body surfaces mid-stream to the caller
/// rather than as an error from this handler.
pub async fn root_index(
    SharedStore(config): SharedStore<ProxyConfig>,
    SharedStore(http): SharedStore<HttpClient>,
    headers: HeaderMap,
) -> Result<Response> {
    let url = format!("{}/simple/", config.upstream_url.trim_end_matches('/'));

    let mut request = http.0.get(&url);
    if let Some(accept) = headers.get(header::ACCEPT) {
        request = request.header(header::ACCEPT, accept);
    }
    let upstream = request
        .send()
        .await
        .map_err(|e| loco_rs::Error::Message(format!("upstream request failed: {e}")))?;

    let content_type = upstream
        .headers()
        .get(header::CONTENT_TYPE)
        .cloned()
        .unwrap_or_else(|| header::HeaderValue::from_static("text/html; charset=utf-8"));

    let status = upstream.status();
    let body = axum::body::Body::from_stream(upstream.bytes_stream());

    let mut headers = HeaderMap::new();
    headers.insert(header::CONTENT_TYPE, content_type);

    Ok((status, headers, body).into_response())
}

/// Serve a filtered package index.
///
/// Steps:
/// 1. Inspect the `Accept` header to decide HTML vs. `PEP 691` JSON.
/// 2. Fetch the index from upstream via [`fetch_simple_index`].
/// 3. Apply the approval filter via [`filter_index`].
/// 4. Return 404 if no files survive; otherwise serialise and respond.
///
/// # Errors
///
/// Returns a `loco_rs::Error::Message` if the approval [`filter_index`] step
/// returns a [`crate::filter::FilterError`]. Upstream fetch failures are mapped to responses,
/// not errors: `NotFound` becomes a 404 and any other [`PypiError`] becomes a
/// 502 `Bad Gateway`.
pub async fn package_index(
    State(ctx): State<AppContext>,
    SharedStore(config): SharedStore<ProxyConfig>,
    SharedStore(http): SharedStore<HttpClient>,
    Path(package): Path<String>,
    headers: HeaderMap,
) -> Result<Response> {
    let accept_json = accept_prefers_json(&headers);

    let normalized_package = crate::pypi::normalize_package_name(&package);

    let target = UpstreamRef {
        base_url: &config.upstream_url,
        package: &normalized_package,
    };
    let index = match fetch_simple_index(&http.0, &target, accept_json).await {
        Ok(idx) => idx,
        Err(PypiError::NotFound { .. }) => {
            return Ok((StatusCode::NOT_FOUND, "Not Found").into_response())
        }
        Err(_) => return Ok((StatusCode::BAD_GATEWAY, "Bad Gateway").into_response()),
    };

    let filtered = filter_index(
        FilterEnv {
            db: &ctx.db,
            pypi_client: &http.0,
            config: &config,
            package: &normalized_package,
        },
        index,
    )
    .await
    .map_err(|e| loco_rs::Error::Message(format!("filter error: {e}")))?;

    if filtered.files.is_empty() {
        return Ok((StatusCode::NOT_FOUND, "Not Found").into_response());
    }

    if accept_json {
        Ok(render_json(&normalized_package, &filtered.files).into_response())
    } else {
        Ok(render_html(&normalized_package, &filtered.files).into_response())
    }
}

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
    #[serde(skip_serializing_if = "Option::is_none", rename = "requires-python")]
    requires_python: Option<&'a str>,
}

/// Render the approved files as a `PEP 691` JSON simple index.
fn render_json<'a>(package: &'a str, files: &'a [PackageFile]) -> impl IntoResponse + 'a {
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
        axum::Json(body),
    )
}

const JSON_MEDIA_TYPE: (&str, &str) = ("application", "vnd.pypi.simple.v1+json");
const HTML_MEDIA_TYPE: (&str, &str) = ("text", "html");

struct MediaRange {
    media_type: String,
    subtype: String,
    quality: f64,
}

fn parse_accept(accept: &str) -> Vec<MediaRange> {
    accept
        .split(',')
        .filter_map(|entry| {
            let mut parts = entry.split(';');
            let media = parts.next().unwrap_or("").trim();
            let (media_type, subtype) = media.split_once('/')?;
            let quality = parts
                .filter_map(|p| {
                    let (name, value) = p.split_once('=')?;
                    name.trim()
                        .eq_ignore_ascii_case("q")
                        .then_some(value.trim())
                })
                .next_back()
                .map_or(1.0, |v| v.parse().unwrap_or(0.0));
            Some(MediaRange {
                media_type: media_type.trim().to_ascii_lowercase(),
                subtype: subtype.trim().to_ascii_lowercase(),
                quality,
            })
        })
        .collect()
}

/// The highest q-value among ranges matching `media_type`/`subtype`, using
/// only the *most specific* matching range per RFC 7231 §5.3.2 (exact match,
/// else `type/*`, else `*/*`) — never blending across specificity levels, so
/// a broad wildcard's quality can't override an explicit, more specific
/// (and possibly lower) preference for this exact type.
fn media_quality(ranges: &[MediaRange], media_type: &str, subtype: &str) -> f64 {
    let best = |pred: &dyn Fn(&MediaRange) -> bool| -> Option<f64> {
        ranges
            .iter()
            .filter(|r| pred(r))
            .map(|r| r.quality)
            .reduce(f64::max)
    };
    best(&|r| r.media_type == media_type && r.subtype == subtype)
        .or_else(|| best(&|r| r.media_type == media_type && r.subtype == "*"))
        .or_else(|| best(&|r| r.media_type == "*" && r.subtype == "*"))
        .unwrap_or(0.0)
}

/// Decide whether the `Accept` header prefers `PEP 691` JSON over HTML.
///
/// Merges all `Accept` header fields, parses media ranges with q-values
/// (case-insensitive `q`), and selects JSON only when its effective quality is
/// positive and strictly greater than the served `text/html` alternative,
/// honouring `q=0` exclusions and defaulting to HTML on ties or when no
/// `Accept` header is present. Ranges the proxy cannot serve (e.g.
/// `application/vnd.pypi.simple.v1+html`) do not count against JSON.
fn accept_prefers_json(headers: &HeaderMap) -> bool {
    let accept = headers
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .collect::<Vec<_>>()
        .join(",");
    if accept.is_empty() {
        return false;
    }
    let ranges = parse_accept(&accept);
    let json_quality = media_quality(&ranges, JSON_MEDIA_TYPE.0, JSON_MEDIA_TYPE.1);
    let html_quality = media_quality(&ranges, HTML_MEDIA_TYPE.0, HTML_MEDIA_TYPE.1);
    json_quality > 0.0 && json_quality > html_quality
}

/// Minimal HTML escaping for attribute values and text content.
fn html_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{app::App, models::package_versions};
    use axum_test::{TestResponse, TestServer};
    use chrono::Utc;
    use loco_rs::testing::prelude::boot_test;
    use serial_test::serial;

    /// Return a [`chrono::NaiveDateTime`] that is `days` days before now (UTC).
    fn days_ago(days: i64) -> chrono::NaiveDateTime {
        (Utc::now() - chrono::Duration::days(days)).naive_utc()
    }

    /// `PyPI`'s ISO-8601 upload-time format for a timestamp `days` days before now.
    fn iso_days_ago(days: i64) -> String {
        days_ago(days).format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string()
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

    /// A PEP 691 JSON simple-index body listing a single `requests-2.31.0` file.
    const JSON_INDEX_BODY: &str = r#"{
  "meta": {"api-version": "1.0"},
  "name": "requests",
  "files": [
    {
      "filename": "requests-2.31.0.tar.gz",
      "url": "https://files.pypi.org/packages/requests-2.31.0.tar.gz",
      "hashes": {"sha256": "abc"},
      "requires-python": ">=3.8"
    }
  ]
}"#;

    /// Register a mock for the upstream HTML simple index of `pkg`.
    async fn mock_html_index(
        upstream: &mut mockito::Server,
        pkg: &str,
        files: &[(&str, &str)],
    ) -> mockito::Mock {
        upstream
            .mock("GET", format!("/simple/{pkg}/").as_str())
            .with_status(200)
            .with_header("content-type", "text/html; charset=utf-8")
            .with_body(html_index(pkg, files))
            .create_async()
            .await
    }

    /// Register a mock for the `/pypi/{pkg}/json` upload-times endpoint.
    ///
    /// `releases` maps each version to how many days ago it was uploaded.
    async fn mock_upload_json(
        upstream: &mut mockito::Server,
        pkg: &str,
        releases: &[(&str, i64)],
    ) -> mockito::Mock {
        let entries = releases
            .iter()
            .map(|(ver, days)| {
                format!(
                    r#""{ver}":[{{"upload_time_iso_8601":"{}"}}]"#,
                    iso_days_ago(*days)
                )
            })
            .collect::<Vec<_>>()
            .join(",");
        let json_body = format!(r#"{{"info":{{"name":"{pkg}"}},"releases":{{{entries}}}}}"#);
        upstream
            .mock("GET", format!("/pypi/{pkg}/json").as_str())
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(json_body)
            .create_async()
            .await
    }

    /// Insert the proxy config + a fresh HTTP client into the shared store and
    /// build a [`TestServer`] over the booted router.
    fn build_server(
        boot: &loco_rs::boot::BootResult,
        delay_days: u32,
        upstream_url: String,
    ) -> TestServer {
        boot.app_context.shared_store.insert(ProxyConfig {
            delay_days,
            upstream_url,
        });
        boot.app_context
            .shared_store
            .insert(HttpClient(reqwest::Client::new()));
        TestServer::new(boot.router.clone().unwrap()).unwrap()
    }

    /// Content-type of a [`TestResponse`], or `""` if absent / non-ASCII.
    fn content_type(resp: &TestResponse) -> String {
        resp.headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string()
    }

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
        let index_mock = mock_html_index(&mut upstream, pkg, &files).await;
        let json_mock = mock_upload_json(&mut upstream, pkg, &[("2.31.0", 3), ("2.32.0", 2)]).await;

        let boot = boot_test::<App>().await.expect("boot failed");
        let server = build_server(&boot, 0, upstream.url());
        let resp: TestResponse = server.get("/simple/requests/").await;

        index_mock.assert_async().await;
        json_mock.assert_async().await;

        assert_eq!(resp.status_code(), StatusCode::OK);
        let ct = content_type(&resp);
        assert!(
            ct.contains("text/html"),
            "content-type must be HTML, got: {ct}"
        );

        let body = resp.text();
        for needle in [
            "requests-2.31.0.tar.gz",
            "requests-2.32.0.tar.gz",
            "<title>Links for requests</title>",
            "<h1>Links for requests</h1>",
        ] {
            assert!(body.contains(needle), "HTML index missing {needle}: {body}");
        }
    }

    /// GET /simple/requests/ with PEP 691 JSON Accept → 200 JSON with correct
    /// Content-Type, api-version, name, files array including hashes and yanked.
    #[tokio::test]
    #[serial]
    async fn test_get_simple_package_json() {
        let pkg = "requests";

        let boot = boot_test::<App>().await.expect("boot failed");
        package_versions::insert(&boot.app_context.db, pkg, "2.31.0", days_ago(10))
            .await
            .expect("insert failed");

        let mut upstream = mockito::Server::new_async().await;
        let index_mock = upstream
            .mock("GET", "/simple/requests/")
            .match_header("accept", "application/vnd.pypi.simple.v1+json")
            .with_status(200)
            .with_header("content-type", "application/vnd.pypi.simple.v1+json")
            .with_body(JSON_INDEX_BODY)
            .create_async()
            .await;

        let server = build_server(&boot, 7, upstream.url());
        let resp: TestResponse = server
            .get("/simple/requests/")
            .add_header(
                header::ACCEPT,
                axum::http::HeaderValue::from_static("application/vnd.pypi.simple.v1+json"),
            )
            .await;

        index_mock.assert_async().await;
        assert_eq!(resp.status_code(), StatusCode::OK);

        let ct = content_type(&resp);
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
        let first_file = &files[0];
        assert_eq!(
            first_file["hashes"]["sha256"], "abc",
            "the upstream sha256 hash must be passed through, not dropped"
        );
        assert_eq!(
            first_file["requires-python"], ">=3.8",
            "requires-python must round-trip under its real PEP 691 (hyphenated) key"
        );
        for (field, present) in [
            ("filename", first_file["filename"].is_string()),
            ("url", first_file["url"].is_string()),
            ("hashes", first_file["hashes"].is_object()),
            ("yanked", first_file["yanked"].is_boolean()),
        ] {
            assert!(present, "{field} must be present in {first_file}");
        }
    }

    /// delay=7, one version uploaded 1 day ago (blocked), one 10 days ago
    /// (approved) → only the old one appears in the response.
    #[tokio::test]
    #[serial]
    async fn test_get_simple_package_filters_new_version() {
        let pkg = "requests";

        let boot = boot_test::<App>().await.expect("boot failed");
        package_versions::insert(&boot.app_context.db, pkg, "2.31.0", days_ago(10))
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
        let index_mock = mock_html_index(&mut upstream, pkg, &files).await;
        let json_mock =
            mock_upload_json(&mut upstream, pkg, &[("2.31.0", 10), ("2.32.0", 1)]).await;

        let server = build_server(&boot, 7, upstream.url());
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
        let index_mock = mock_html_index(&mut upstream, pkg, &files).await;
        let json_mock = mock_upload_json(&mut upstream, pkg, &[("2.99.0", 1)]).await;

        let boot = boot_test::<App>().await.expect("boot failed");
        let server = build_server(&boot, 7, upstream.url());
        let resp: TestResponse = server.get("/simple/requests/").await;

        index_mock.assert_async().await;
        json_mock.assert_async().await;
        assert_eq!(resp.status_code(), StatusCode::NOT_FOUND);
    }

    /// How an upstream error status for the simple index maps onto the proxy
    /// response:
    /// - `404` → `PypiError::NotFound`, proxied verbatim as `404`.
    /// - `503` → `PypiError::UnexpectedStatus`, an unhandled `Err(_)` → `502`
    ///   `Bad Gateway` with a concise body.
    #[tokio::test]
    #[serial]
    async fn test_get_simple_package_maps_upstream_error() {
        let cases = [
            ("ghost-pkg", 404, StatusCode::NOT_FOUND, "Not Found"),
            ("broken-pkg", 503, StatusCode::BAD_GATEWAY, "Bad Gateway"),
        ];

        for (pkg, upstream_status, expected, expected_body) in cases {
            let mut upstream = mockito::Server::new_async().await;
            let mock = upstream
                .mock("GET", format!("/simple/{pkg}/").as_str())
                .with_status(upstream_status)
                .with_body("upstream error body")
                .create_async()
                .await;

            let boot = boot_test::<App>().await.expect("boot failed");
            let server = build_server(&boot, 7, upstream.url());
            let resp: TestResponse = server.get(&format!("/simple/{pkg}/")).await;

            mock.assert_async().await;
            assert_eq!(resp.status_code(), expected, "package {pkg}");
            assert_eq!(resp.text(), expected_body, "package {pkg} body");
        }
    }

    /// A non-canonical package spelling in the request path (`Flask_Foo`) is
    /// normalized (PEP 503) before anything downstream sees it: the upstream is
    /// fetched at the canonical `/simple/flask-foo/` path and the rendered index
    /// names the package `flask-foo`, identically to requesting `flask-foo`
    /// directly.
    #[tokio::test]
    #[serial]
    async fn test_get_simple_package_normalizes_name() {
        let files = [(
            "flask-foo-1.0.0.tar.gz",
            "/packages/flask-foo-1.0.0.tar.gz#sha256=old",
        )];

        for request_name in ["Flask_Foo", "flask-foo"] {
            let mut upstream = mockito::Server::new_async().await;
            let index_mock = mock_html_index(&mut upstream, "flask-foo", &files).await;
            let json_mock = mock_upload_json(&mut upstream, "flask-foo", &[("1.0.0", 10)]).await;

            let boot = boot_test::<App>().await.expect("boot failed");
            let server = build_server(&boot, 7, upstream.url());
            let resp: TestResponse = server.get(&format!("/simple/{request_name}/")).await;

            index_mock.assert_async().await;
            json_mock.assert_async().await;

            assert_eq!(resp.status_code(), StatusCode::OK, "request {request_name}");
            let body = resp.text();
            assert!(
                body.contains("<title>Links for flask-foo</title>"),
                "index must be rendered under the normalized name for {request_name}: {body}"
            );
        }
    }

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
        let server = build_server(&boot, 7, upstream.url());
        let resp: TestResponse = server.get("/simple/").await;

        mock.assert_async().await;
        assert_eq!(resp.status_code(), StatusCode::OK);
        let body = resp.text();
        assert!(body.contains("requests"), "root index must list packages");
        assert!(body.contains("flask"), "root index must list all packages");
    }

    #[tokio::test]
    #[serial]
    async fn root_index_forwards_accept_header() {
        let mut upstream = mockito::Server::new_async().await;
        let mock = upstream
            .mock("GET", "/simple/")
            .match_header("accept", "application/vnd.pypi.simple.v1+json")
            .with_status(200)
            .with_header("content-type", "application/vnd.pypi.simple.v1+json")
            .with_body(r#"{"meta":{"api-version":"1.0"},"projects":[]}"#)
            .create_async()
            .await;

        let boot = boot_test::<App>().await.expect("boot failed");
        let server = build_server(&boot, 7, upstream.url());
        let resp: TestResponse = server
            .get("/simple/")
            .add_header(
                header::ACCEPT,
                axum::http::HeaderValue::from_static("application/vnd.pypi.simple.v1+json"),
            )
            .await;

        mock.assert_async().await;
        assert_eq!(resp.status_code(), StatusCode::OK);
    }

    /// GET /simple/ forwards an upstream `503` verbatim rather than collapsing
    /// it to a `500`.
    #[tokio::test]
    #[serial]
    async fn test_get_simple_root_forwards_upstream_error_status() {
        let mut upstream = mockito::Server::new_async().await;
        let mock = upstream
            .mock("GET", "/simple/")
            .with_status(503)
            .with_header("content-type", "text/html; charset=utf-8")
            .with_body("upstream unavailable")
            .create_async()
            .await;

        let boot = boot_test::<App>().await.expect("boot failed");
        let server = build_server(&boot, 7, upstream.url());
        let resp: TestResponse = server.get("/simple/").await;

        mock.assert_async().await;
        assert_eq!(resp.status_code(), StatusCode::SERVICE_UNAVAILABLE);
    }

    /// `accept_prefers_json` performs q-value media-type negotiation: JSON wins
    /// only with the strictly highest positive preference; ties, `q=0`, absent
    /// headers, and unsupported/malformed ranges all fall back to HTML.
    #[test]
    fn test_accept_prefers_json_negotiation() {
        fn accept(value: &str) -> bool {
            let mut headers = HeaderMap::new();
            headers.insert(
                header::ACCEPT,
                axum::http::HeaderValue::from_str(value).unwrap(),
            );
            accept_prefers_json(&headers)
        }

        for (value, expected) in [
            ("application/vnd.pypi.simple.v1+json", true),
            (
                "application/vnd.pypi.simple.v1+json;q=0.9, text/html;q=0.8",
                true,
            ),
            (
                "application/vnd.pypi.simple.v1+json, application/vnd.pypi.simple.v1+html",
                true,
            ),
            ("application/*", true),
            (
                "application/vnd.pypi.simple.v1+json;q=0.5, text/html;q=0.5",
                false,
            ),
            ("application/vnd.pypi.simple.v1+json;q=0, */*", false),
            ("application/vnd.pypi.simple.v1+json;Q=0", false),
            ("text/html, */*", false),
            ("application/vnd.pypi.simple.v1+html", false),
            ("garbage-without-slash", false),
            ("application/vnd.pypi.simple.v1+json;q=notanumber", false),
            ("APPLICATION/VND.PYPI.SIMPLE.V1+JSON", true),
            (
                "application/*;q=0.9, application/vnd.pypi.simple.v1+json;q=0.3, text/html;q=0.5",
                false,
            ),
        ] {
            assert_eq!(accept(value), expected, "accept({value:?})");
        }

        assert!(!accept_prefers_json(&HeaderMap::new()));

        let mut repeated = HeaderMap::new();
        repeated.append(
            header::ACCEPT,
            axum::http::HeaderValue::from_static("text/html;q=0.5"),
        );
        repeated.append(
            header::ACCEPT,
            axum::http::HeaderValue::from_static("application/vnd.pypi.simple.v1+json;q=0.9"),
        );
        assert!(
            accept_prefers_json(&repeated),
            "repeated Accept fields must be merged before negotiation"
        );
    }

    /// Verify that `render_html` escapes special characters in the URL (href),
    /// filename (link text), and data-requires-python attribute, and that
    /// data-yanked and data-requires-python are emitted correctly.
    ///
    /// This is a pure unit test of the render path — no upstream / DB needed.
    #[tokio::test]
    async fn test_render_html_escaping_and_attributes() {
        use crate::pypi::PackageFile;
        use axum::body::to_bytes;

        let files = vec![
            PackageFile {
                filename: "my-pkg-1.0.tar.gz".to_string(),
                url: "/packages/my-pkg-1.0.tar.gz#sha256=ab\"cd".to_string(),
                requires_python: Some(">=3.8,<4".to_string()),
                yanked: true,
                hashes: std::collections::HashMap::new(),
            },
            PackageFile {
                filename: "pkg&name-2.0.tar.gz".to_string(),
                url: "/packages/pkg&name-2.0.tar.gz".to_string(),
                requires_python: None,
                yanked: false,
                hashes: std::collections::HashMap::new(),
            },
        ];

        let response = render_html("my-pkg", &files).into_response();
        let body_bytes = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        let body = std::str::from_utf8(&body_bytes).unwrap();

        for needle in [
            "<title>Links for my-pkg</title>",
            "<h1>Links for my-pkg</h1>",
            "href=\"/packages/my-pkg-1.0.tar.gz#sha256=ab&quot;cd\"",
            "data-yanked=\"\"",
            "data-requires-python=\"&gt;=3.8,&lt;4\"",
            "pkg&amp;name-2.0.tar.gz",
        ] {
            assert!(
                body.contains(needle),
                "rendered HTML missing {needle}: {body}"
            );
        }

        for forbidden in ["sha256=ab\"cd", "pkg&amp;name-2.0.tar.gz\" data-yanked"] {
            assert!(
                !body.contains(forbidden),
                "rendered HTML must not contain {forbidden}: {body}"
            );
        }
    }

    /// When the upstream host is unreachable the `root_index` handler must
    /// return a Loco `Error::Message` (exercising the `.map_err` on the
    /// upstream request send in `root_index`).
    #[tokio::test]
    #[serial]
    async fn root_index_upstream_unreachable_returns_error() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let unreachable_upstream = "http://127.0.0.1:1".to_string();
        let server = build_server(&boot, 7, unreachable_upstream);
        let resp = server.get("/simple/").await;

        assert_eq!(resp.status_code(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// When the upstream response has no `Content-Type` header the handler
    /// must fall back to `text/html; charset=utf-8` (exercising the
    /// content-type fallback in `root_index`).
    #[tokio::test]
    #[serial]
    async fn root_index_no_content_type_uses_default() {
        let mut upstream = mockito::Server::new_async().await;
        let mock = upstream
            .mock("GET", "/simple/")
            .with_status(200)
            .with_body("<html><body>index</body></html>")
            .create_async()
            .await;

        let boot = boot_test::<App>().await.expect("boot failed");
        let server = build_server(&boot, 7, upstream.url());
        let resp = server.get("/simple/").await;

        mock.assert_async().await;
        assert_eq!(resp.status_code(), StatusCode::OK);
        let ct = content_type(&resp);
        assert!(
            ct.contains("text/html"),
            "must fall back to text/html content-type, got: {ct}"
        );
    }

    /// When the upstream closes the connection before sending the full body,
    /// the handler has already returned a `200 OK` response whose body streams
    /// from upstream, so the truncation surfaces mid-stream while the body is
    /// collected rather than as a `500` from the handler.
    ///
    /// We spin up a raw TCP listener that sends valid HTTP headers advertising
    /// a 1000-byte body but then sends only a partial body and closes the
    /// socket. We call `root_index` directly so we can observe the streamed
    /// body erroring partway through instead of the HTTP test client panicking
    /// on the incomplete response.
    #[tokio::test]
    #[serial]
    async fn root_index_truncated_body_returns_error() {
        use axum::body::to_bytes;
        use tokio::io::AsyncWriteExt as _;
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1000\r\n\r\npartial")
                .await;
        });

        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: format!("http://{addr}"),
        };
        let http = HttpClient(reqwest::Client::builder().no_proxy().build().unwrap());

        let response = root_index(SharedStore(config), SharedStore(http), HeaderMap::new())
            .await
            .expect("handler must stream a 200 response before the body fails");

        assert_eq!(response.status(), StatusCode::OK);

        let collected = to_bytes(response.into_body(), usize::MAX).await;
        assert!(
            collected.is_err(),
            "truncated upstream body must error mid-stream"
        );
    }

    /// When the database has no schema, `filter_index` returns a
    /// `FilterError::Database` error, which hits the `.map_err` on the
    /// `filter_index` call in `package_index`.
    ///
    /// We call `package_index` directly (bypassing the HTTP layer) so we can
    /// inject a bare in-memory `SQLite` (no schema) into the `AppContext`.
    #[tokio::test]
    #[serial]
    async fn package_index_db_error_returns_error() {
        let pkg = "requests";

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
