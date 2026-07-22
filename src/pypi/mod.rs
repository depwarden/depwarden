/// `PyPI` upstream HTTP client.
///
/// Provides:
/// - [`fetch_simple_index`] – fetches `/simple/{package}/` (HTML or PEP 691 JSON)
/// - [`fetch_upload_times`] – fetches `/pypi/{package}/json` and returns version→upload-time map
use std::collections::HashMap;

use chrono::{DateTime, Utc};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use reqwest::{Client, StatusCode};
use scraper::{Html, Selector};
use serde::Deserialize;
use thiserror::Error;

// ---------------------------------------------------------------------------
// Package name encoding
// ---------------------------------------------------------------------------

/// Percent-encode set for a package name embedded as a single upstream URL
/// path segment. Starts from "every non-alphanumeric ASCII character" and
/// puts back the four characters RFC 3986 defines as unreserved (`-_.~`), so
/// only genuinely reserved/special characters are escaped. In particular this
/// always encodes `/` and `%`, which prevents a package name from smuggling
/// an extra path segment (e.g. via an encoded slash) or a raw percent
/// sequence into the upstream request path.
const PACKAGE_PATH_SEGMENT: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'_')
    .remove(b'.')
    .remove(b'~');

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Errors that can arise when talking to a PyPI-compatible registry.
#[derive(Debug, Error)]
pub enum PypiError {
    #[error("HTTP request failed: {0}")]
    Http(#[from] reqwest::Error),

    #[error("Package not found (404): {package}")]
    NotFound { package: String },

    #[error("Unexpected HTTP status {status} for {url}")]
    UnexpectedStatus { status: u16, url: String },

    #[error("Failed to parse JSON response: {0}")]
    Json(#[from] serde_json::Error),

    #[error("Failed to parse date-time '{value}': {source}")]
    DateTime {
        value: String,
        source: chrono::ParseError,
    },
}

pub type Result<T> = std::result::Result<T, PypiError>;

// ---------------------------------------------------------------------------
// Public data types
// ---------------------------------------------------------------------------

/// A single file listed in a simple index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PackageFile {
    pub filename: String,
    pub url: String,
    pub requires_python: Option<String>,
    pub yanked: bool,
    /// Content hashes keyed by algorithm (e.g. `sha256`). Parsed from the PEP 691
    /// `hashes` object or the PEP 503 URL `#<algo>=<hex>` fragment, and surfaced
    /// so downstream `pip --require-hashes` verification keeps working.
    pub hashes: HashMap<String, String>,
}

/// The parsed simple index for one package.
#[derive(Debug, Clone)]
pub struct SimpleIndex {
    pub files: Vec<PackageFile>,
}

impl SimpleIndex {
    /// Extract the version string from a wheel or sdist filename.
    ///
    /// ```
    /// use depwarden::pypi::SimpleIndex;
    /// assert_eq!(SimpleIndex::version_from_filename("requests-2.32.0.tar.gz"), Some("2.32.0".to_string()));
    /// assert_eq!(SimpleIndex::version_from_filename("requests-2.32.0-py3-none-any.whl"), Some("2.32.0".to_string()));
    /// ```
    #[must_use]
    pub fn version_from_filename(filename: &str) -> Option<String> {
        let path = std::path::Path::new(filename);
        let extension = path.extension();
        let is_whl = extension.is_some_and(|ext| ext.eq_ignore_ascii_case("whl"));
        if is_whl {
            // Wheel filename: {distribution}-{version}(-{build})?-{python}-{abi}-{platform}.whl
            // Parts are separated by '-', version is always the second component.
            //
            // Strip the extension using its real byte length (the path stem)
            // rather than a lowercase literal `.whl` suffix. `is_whl` above is
            // case-insensitive, so a `.WHL` file is recognized as a wheel here
            // but a case-sensitive `strip_suffix(".whl")` would then fail to
            // strip it and return `None` — the two checks must agree.
            let ext_len = extension.map_or(0, std::ffi::OsStr::len);
            let without_ext = &filename[..filename.len() - ext_len - 1];
            let mut parts = without_ext.splitn(3, '-');
            parts.next(); // distribution
            let version = parts.next()?;
            Some(version.to_string())
        } else if let Some(stem) = filename
            .strip_suffix(".tar.gz")
            .or_else(|| filename.strip_suffix(".zip"))
            .or_else(|| filename.strip_suffix(".tar.bz2"))
            .or_else(|| filename.strip_suffix(".tgz"))
        {
            // sdist: {name}-{version}.ext  – version is everything after the last '-'
            let pos = stem.rfind('-')?;
            Some(stem[pos + 1..].to_string())
        } else {
            None
        }
    }
}

// ---------------------------------------------------------------------------
// Internal serde models for PEP 691 JSON
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct Pep691Response {
    files: Vec<Pep691File>,
}

#[derive(Deserialize)]
struct Pep691File {
    filename: String,
    url: String,
    #[serde(default)]
    requires_python: Option<String>,
    /// PEP 700 – a yanked file has a non-null `yanked` field (string reason or empty string).
    #[serde(default)]
    yanked: Option<serde_json::Value>,
    #[serde(default)]
    hashes: HashMap<String, String>,
}

// ---------------------------------------------------------------------------
// Internal serde models for the /pypi/{package}/json endpoint
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct PypiJsonResponse {
    releases: HashMap<String, Vec<ReleaseFile>>,
}

#[derive(Deserialize)]
struct ReleaseFile {
    upload_time_iso_8601: String,
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Fetch the simple index for `package` from `base_url`.
///
/// Pass `accept_json = true` to request PEP 691 JSON; `false` for legacy HTML.
pub async fn fetch_simple_index(
    client: &Client,
    base_url: &str,
    package: &str,
    accept_json: bool,
) -> Result<SimpleIndex> {
    let url = format!(
        "{}/simple/{}/",
        base_url.trim_end_matches('/'),
        utf8_percent_encode(package, PACKAGE_PATH_SEGMENT)
    );

    let accept = if accept_json {
        "application/vnd.pypi.simple.v1+json"
    } else {
        "text/html"
    };

    let response = client
        .get(&url)
        .header(reqwest::header::ACCEPT, accept)
        .send()
        .await?;

    match response.status() {
        StatusCode::NOT_FOUND => {
            return Err(PypiError::NotFound {
                package: package.to_string(),
            })
        }
        s if !s.is_success() => {
            return Err(PypiError::UnexpectedStatus {
                status: s.as_u16(),
                url,
            })
        }
        _ => {}
    }

    let content_type = response
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();

    let body = response.text().await?;

    // Route on the JSON media types only. PEP 691 JSON types all carry a
    // `+json` suffix (`application/vnd.pypi.simple.v1+json`, `…latest+json`,
    // future `…v2+json`), plus the generic `application/json`. The HTML
    // variant `application/vnd.pypi.simple.v1+html` is a superstring of
    // `application/vnd.pypi.simple`, so the old looser check misrouted it to
    // the JSON parser; matching `+json` keeps `+html`/`text/html` on the HTML
    // path while staying correct across PEP 691 version aliases.
    let is_json = content_type.contains("+json") || content_type.contains("application/json");

    if is_json {
        parse_pep691_json(&body)
    } else {
        Ok(parse_html_simple_index(&body))
    }
}

/// Fetch upload times for all releases of `package`.
///
/// Returns a map of `version -> earliest upload time`.
pub async fn fetch_upload_times(
    client: &Client,
    base_url: &str,
    package: &str,
) -> Result<HashMap<String, DateTime<Utc>>> {
    let url = format!(
        "{}/pypi/{}/json",
        base_url.trim_end_matches('/'),
        utf8_percent_encode(package, PACKAGE_PATH_SEGMENT)
    );

    let response = client.get(&url).send().await?;

    match response.status() {
        StatusCode::NOT_FOUND => {
            return Err(PypiError::NotFound {
                package: package.to_string(),
            })
        }
        s if !s.is_success() => {
            return Err(PypiError::UnexpectedStatus {
                status: s.as_u16(),
                url,
            })
        }
        _ => {}
    }

    let body = response.text().await?;
    let parsed: PypiJsonResponse = serde_json::from_str(&body)?;

    let mut result = HashMap::new();

    for (version, files) in parsed.releases {
        if files.is_empty() {
            continue;
        }
        let mut earliest: Option<DateTime<Utc>> = None;
        for file in &files {
            let dt = parse_upload_time(&file.upload_time_iso_8601)?;
            match &earliest {
                None => earliest = Some(dt),
                Some(prev) if dt < *prev => earliest = Some(dt),
                _ => {}
            }
        }
        // SAFETY: files is non-empty (guarded above), so earliest is always Some.
        result.insert(version, earliest.unwrap());
    }

    Ok(result)
}

// ---------------------------------------------------------------------------
// Parsing helpers
// ---------------------------------------------------------------------------

fn parse_pep691_json(body: &str) -> Result<SimpleIndex> {
    let parsed: Pep691Response = serde_json::from_str(body)?;
    let files = parsed
        .files
        .into_iter()
        .map(|f| {
            // PyPI returns `"yanked": false` for non-yanked files and a reason
            // string (e.g. `"yanked": "CVE-..."`) for yanked files.
            // Treat absent, null, and boolean false as not-yanked.
            let yanked = f
                .yanked
                .as_ref()
                .is_some_and(|v| !v.is_null() && v.as_bool() != Some(false));
            PackageFile {
                filename: f.filename,
                url: f.url,
                requires_python: f.requires_python,
                yanked,
                hashes: f.hashes,
            }
        })
        .collect();
    Ok(SimpleIndex { files })
}

fn parse_html_simple_index(body: &str) -> SimpleIndex {
    let document = Html::parse_document(body);
    let selector = Selector::parse("a").expect("valid CSS selector");

    let files = document
        .select(&selector)
        .filter_map(|element| {
            let href = element.value().attr("href")?;
            // The href may contain a fragment (#sha256=...) — strip it for a clean URL
            // but keep the full href as the canonical URL (PyPI clients use the fragment
            // to verify integrity).
            let url = href.to_string();
            // Filename: last path segment before any '#'
            let path_part = href.split('#').next().unwrap_or(href);
            let filename = path_part.split('/').next_back().unwrap_or("").to_string();
            if filename.is_empty() {
                return None;
            }
            let requires_python = element
                .value()
                .attr("data-requires-python")
                .map(str::to_string);
            let yanked = element.value().attr("data-yanked").is_some();
            // PEP 503 encodes the hash in the URL fragment: `...#<algo>=<hex>`.
            let hashes = href
                .split_once('#')
                .and_then(|(_, frag)| frag.split_once('='))
                .map(|(algo, hex)| {
                    let mut m = HashMap::new();
                    m.insert(algo.to_string(), hex.to_string());
                    m
                })
                .unwrap_or_default();
            Some(PackageFile {
                filename,
                url,
                requires_python,
                yanked,
                hashes,
            })
        })
        .collect();

    SimpleIndex { files }
}

fn parse_upload_time(s: &str) -> Result<DateTime<Utc>> {
    // PyPI uses "2024-05-29T15:37:02.000000Z" or similar RFC 3339 variants.
    DateTime::parse_from_rfc3339(s)
        .map(|dt| dt.with_timezone(&Utc))
        .map_err(|e| PypiError::DateTime {
            value: s.to_string(),
            source: e,
        })
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
// mockito's `Mock` communicates back to the `Server` via an internal channel
// for `assert_async()`, so `server` must live until after all assertions.
// Early-dropping it (as `significant_drop_tightening` suggests) shuts down
// that channel and panics.  The lint is correct in principle but inapplicable
// to this specific mockito usage pattern.
#[allow(clippy::significant_drop_tightening)]
mod tests {
    use super::*;

    // -- version_from_filename -----------------------------------------------

    #[test]
    fn version_from_wheel_simple() {
        assert_eq!(
            SimpleIndex::version_from_filename("requests-2.32.0-py3-none-any.whl"),
            Some("2.32.0".to_string())
        );
    }

    #[test]
    fn version_from_wheel_with_build_tag() {
        // Build tag between version and python tag: name-ver-build-py-abi-plat.whl
        // The spec says version is always index 1 (0-based) in the '-' split.
        assert_eq!(
            SimpleIndex::version_from_filename("package-1.0.0-1-py3-none-any.whl"),
            Some("1.0.0".to_string())
        );
    }

    #[test]
    fn version_from_sdist_tar_gz() {
        assert_eq!(
            SimpleIndex::version_from_filename("requests-2.32.0.tar.gz"),
            Some("2.32.0".to_string())
        );
    }

    #[test]
    fn version_from_sdist_zip() {
        assert_eq!(
            SimpleIndex::version_from_filename("Django-5.0.1.zip"),
            Some("5.0.1".to_string())
        );
    }

    #[test]
    fn version_from_sdist_tar_bz2() {
        assert_eq!(
            SimpleIndex::version_from_filename("numpy-1.26.4.tar.bz2"),
            Some("1.26.4".to_string())
        );
    }

    #[test]
    fn version_from_unknown_extension_returns_none() {
        assert_eq!(SimpleIndex::version_from_filename("something.rpm"), None);
    }

    #[test]
    fn version_from_empty_string_returns_none() {
        assert_eq!(SimpleIndex::version_from_filename(""), None);
    }

    // Regression test: an uppercase `.WHL` extension is recognized as a wheel
    // by the case-insensitive `is_whl` check, and the version must still be
    // extracted correctly (previously the case-sensitive `strip_suffix(".whl")`
    // disagreed with that check and silently returned `None` for such files).
    #[test]
    fn version_from_wheel_uppercase_ext_extracts_version() {
        assert_eq!(
            SimpleIndex::version_from_filename("pkg-1.0.0-py3-none-any.WHL"),
            Some("1.0.0".to_string())
        );
    }

    // Exercises the None arm of `parts.next()?`:
    // after stripping ".whl" the stem contains no '-' so the second `splitn`
    // part is absent.
    #[test]
    fn version_from_wheel_no_dash_returns_none() {
        assert_eq!(SimpleIndex::version_from_filename("nodash.whl"), None);
    }

    // Exercises the None arm of `stem.rfind('-')?`:
    // the file is a valid ".tar.gz" but the stem has no '-'.
    #[test]
    fn version_from_sdist_no_dash_in_stem_returns_none() {
        assert_eq!(SimpleIndex::version_from_filename("nodash.tar.gz"), None);
    }

    // Exercises the `.tgz` suffix branch.
    #[test]
    fn version_from_sdist_tgz() {
        assert_eq!(
            SimpleIndex::version_from_filename("mylib-1.2.3.tgz"),
            Some("1.2.3".to_string())
        );
    }

    #[test]
    fn version_from_filename_with_pre_release() {
        assert_eq!(
            SimpleIndex::version_from_filename("mylib-1.0.0b2.tar.gz"),
            Some("1.0.0b2".to_string())
        );
    }

    #[test]
    fn version_from_filename_with_epoch() {
        assert_eq!(
            SimpleIndex::version_from_filename("mylib-1!2.3.tar.gz"),
            Some("1!2.3".to_string())
        );
    }

    // -- HTML parsing --------------------------------------------------------

    #[test]
    fn parse_html_extracts_files() {
        let html = r#"<!DOCTYPE html>
<html>
  <head><title>Links for requests</title></head>
  <body>
    <h1>Links for requests</h1>
    <a href="/packages/requests-2.31.0.tar.gz#sha256=abc123"
       data-requires-python=">=3.7">requests-2.31.0.tar.gz</a>
    <a href="/packages/requests-2.32.0-py3-none-any.whl#sha256=def456"
       data-requires-python=">=3.8">requests-2.32.0-py3-none-any.whl</a>
    <a href="/packages/requests-2.32.0.tar.gz#sha256=ghi789"
       data-requires-python=">=3.8">requests-2.32.0.tar.gz</a>
  </body>
</html>"#;

        let index = parse_html_simple_index(html);
        assert_eq!(index.files.len(), 3);

        let first = &index.files[0];
        assert_eq!(first.filename, "requests-2.31.0.tar.gz");
        assert_eq!(first.url, "/packages/requests-2.31.0.tar.gz#sha256=abc123");
        assert_eq!(
            first.hashes.get("sha256").map(String::as_str),
            Some("abc123")
        );
        assert_eq!(first.requires_python, Some(">=3.7".to_string()));
        assert!(!first.yanked);

        let second = &index.files[1];
        assert_eq!(second.filename, "requests-2.32.0-py3-none-any.whl");
        assert_eq!(second.requires_python, Some(">=3.8".to_string()));
    }

    #[test]
    fn parse_html_yanked_file() {
        let html = r#"<!DOCTYPE html><html><body>
<a href="/packages/bad-1.0.0.tar.gz" data-yanked="security issue">bad-1.0.0.tar.gz</a>
</body></html>"#;

        let index = parse_html_simple_index(html);
        assert_eq!(index.files.len(), 1);
        assert!(index.files[0].yanked);
    }

    #[test]
    fn parse_html_no_requires_python() {
        let html = r#"<!DOCTYPE html><html><body>
<a href="/packages/old-1.0.0.tar.gz">old-1.0.0.tar.gz</a>
</body></html>"#;

        let index = parse_html_simple_index(html);
        assert_eq!(index.files[0].requires_python, None);
        // No `#<algo>=<hex>` fragment → no hashes.
        assert!(index.files[0].hashes.is_empty());
    }

    #[test]
    fn parse_html_empty_body() {
        let html = "<html><body></body></html>";
        let index = parse_html_simple_index(html);
        assert!(index.files.is_empty());
    }

    // -- PEP 691 JSON parsing ------------------------------------------------

    #[test]
    fn parse_pep691_extracts_files() {
        let json = r#"{
  "meta": {"api-version": "1.0"},
  "name": "requests",
  "files": [
    {
      "filename": "requests-2.32.0.tar.gz",
      "url": "https://files.pypi.org/packages/requests-2.32.0.tar.gz",
      "hashes": {"sha256": "abc123"},
      "requires_python": ">=3.8"
    },
    {
      "filename": "requests-2.32.0-py3-none-any.whl",
      "url": "https://files.pypi.org/packages/requests-2.32.0-py3-none-any.whl",
      "hashes": {"sha256": "def456"},
      "requires_python": ">=3.8",
      "yanked": "accidental upload"
    }
  ]
}"#;

        let index = parse_pep691_json(json).unwrap();
        assert_eq!(index.files.len(), 2);

        let first = &index.files[0];
        assert_eq!(first.filename, "requests-2.32.0.tar.gz");
        assert_eq!(
            first.url,
            "https://files.pypi.org/packages/requests-2.32.0.tar.gz"
        );
        assert_eq!(first.requires_python, Some(">=3.8".to_string()));
        assert_eq!(
            first.hashes.get("sha256").map(String::as_str),
            Some("abc123")
        );
        assert!(!first.yanked);

        let second = &index.files[1];
        assert!(second.yanked);
    }

    #[test]
    fn parse_pep691_minimal_file_entry() {
        let json = r#"{"files": [{"filename": "pkg-1.0.tar.gz", "url": "https://example.com/pkg-1.0.tar.gz", "hashes": {}}]}"#;
        let index = parse_pep691_json(json).unwrap();
        assert_eq!(index.files.len(), 1);
        assert_eq!(index.files[0].requires_python, None);
        assert!(!index.files[0].yanked);
        // Empty PEP 691 `hashes` object → empty map.
        assert!(index.files[0].hashes.is_empty());
    }

    #[test]
    fn parse_pep691_yanked_false_is_not_yanked() {
        // PyPI returns `"yanked": false` for non-yanked files in its JSON API.
        // This must NOT be treated as yanked — it's the real-world format.
        let json = r#"{
  "files": [
    {"filename": "pkg-1.0.tar.gz", "url": "https://example.com/pkg-1.0.tar.gz", "hashes": {}, "yanked": false},
    {"filename": "pkg-0.9.tar.gz", "url": "https://example.com/pkg-0.9.tar.gz", "hashes": {}, "yanked": "bad release"},
    {"filename": "pkg-0.8.tar.gz", "url": "https://example.com/pkg-0.8.tar.gz", "hashes": {}, "yanked": null}
  ]
}"#;
        let index = parse_pep691_json(json).unwrap();
        assert!(!index.files[0].yanked, "yanked: false should not be yanked");
        assert!(index.files[1].yanked, "yanked: string should be yanked");
        assert!(!index.files[2].yanked, "yanked: null should not be yanked");
    }

    #[test]
    fn parse_pep691_invalid_json_returns_error() {
        let result = parse_pep691_json("{not valid json");
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .starts_with("Failed to parse JSON response:"));
    }

    // -- parse_upload_time ---------------------------------------------------

    #[test]
    fn parse_upload_time_standard() {
        let dt = parse_upload_time("2024-05-29T15:37:02.000000Z").unwrap();
        assert_eq!(dt.to_rfc3339(), "2024-05-29T15:37:02+00:00");
    }

    #[test]
    fn parse_upload_time_invalid_returns_error() {
        let result = parse_upload_time("not-a-date");
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .starts_with("Failed to parse date-time"));
    }

    // -- HTTP integration tests (mockito) ------------------------------------

    #[tokio::test]
    async fn fetch_simple_index_html() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/simple/requests/")
            .match_header("accept", "text/html")
            .with_status(200)
            .with_header("content-type", "text/html")
            .with_body(
                r#"<!DOCTYPE html><html><body>
<a href="/packages/requests-2.32.0.tar.gz#sha256=abc" data-requires-python=">=3.8">requests-2.32.0.tar.gz</a>
</body></html>"#,
            )
            .create_async()
            .await;

        let client = Client::new();
        let index = fetch_simple_index(&client, &server.url(), "requests", false)
            .await
            .unwrap();

        mock.assert_async().await;
        assert_eq!(index.files.len(), 1);
        assert_eq!(index.files[0].filename, "requests-2.32.0.tar.gz");
        assert_eq!(index.files[0].requires_python, Some(">=3.8".to_string()));
    }

    #[tokio::test]
    async fn fetch_simple_index_pep691_json() {
        let mut server = mockito::Server::new_async().await;
        let body = r#"{
  "files": [
    {
      "filename": "requests-2.32.0.tar.gz",
      "url": "https://files.pypi.org/packages/requests-2.32.0.tar.gz",
      "hashes": {"sha256": "abc"},
      "requires_python": ">=3.8"
    }
  ]
}"#;
        let mock = server
            .mock("GET", "/simple/requests/")
            .match_header("accept", "application/vnd.pypi.simple.v1+json")
            .with_status(200)
            .with_header("content-type", "application/vnd.pypi.simple.v1+json")
            .with_body(body)
            .create_async()
            .await;

        let client = Client::new();
        let index = fetch_simple_index(&client, &server.url(), "requests", true)
            .await
            .unwrap();

        mock.assert_async().await;
        assert_eq!(index.files.len(), 1);
        assert_eq!(index.files[0].filename, "requests-2.32.0.tar.gz");
    }

    // Regression test for the content-type routing bug: the PEP 691 HTML
    // variant `application/vnd.pypi.simple.v1+html` is a superstring of
    // `application/vnd.pypi.simple`, so a naive `.contains("application/vnd.pypi.simple")`
    // check would wrongly route it to the JSON parser (which would then fail
    // to parse the HTML body). It must be routed to the HTML parser.
    #[tokio::test]
    async fn fetch_simple_index_vnd_pypi_simple_html_uses_html_parser() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/simple/requests/")
            .match_header("accept", "text/html")
            .with_status(200)
            .with_header("content-type", "application/vnd.pypi.simple.v1+html")
            .with_body(
                r#"<!DOCTYPE html><html><body>
<a href="/packages/requests-2.32.0.tar.gz#sha256=abc" data-requires-python=">=3.8">requests-2.32.0.tar.gz</a>
</body></html>"#,
            )
            .create_async()
            .await;

        let client = Client::new();
        let index = fetch_simple_index(&client, &server.url(), "requests", false)
            .await
            .unwrap();

        mock.assert_async().await;
        assert_eq!(index.files.len(), 1);
        assert_eq!(index.files[0].filename, "requests-2.32.0.tar.gz");
    }

    // A generic `application/json` content-type (not the PEP 691 vendor type)
    // must also be routed to the JSON parser.
    #[tokio::test]
    async fn fetch_simple_index_generic_application_json_uses_json_parser() {
        let mut server = mockito::Server::new_async().await;
        let body = r#"{
  "files": [
    {
      "filename": "requests-2.32.0.tar.gz",
      "url": "https://files.pypi.org/packages/requests-2.32.0.tar.gz",
      "hashes": {"sha256": "abc"}
    }
  ]
}"#;
        let mock = server
            .mock("GET", "/simple/requests/")
            .match_header("accept", "application/vnd.pypi.simple.v1+json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = Client::new();
        let index = fetch_simple_index(&client, &server.url(), "requests", true)
            .await
            .unwrap();

        mock.assert_async().await;
        assert_eq!(index.files.len(), 1);
        assert_eq!(index.files[0].filename, "requests-2.32.0.tar.gz");
    }

    #[tokio::test]
    async fn fetch_simple_index_404_returns_not_found() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/simple/no-such-package/")
            .with_status(404)
            .with_body("Not Found")
            .create_async()
            .await;

        let client = Client::new();
        let result = fetch_simple_index(&client, &server.url(), "no-such-package", false).await;

        mock.assert_async().await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .starts_with("Package not found (404):"));
    }

    // Regression test for B1: a package name containing a reserved character
    // (here a literal `/`) must be percent-encoded before being interpolated
    // into the upstream URL, so it cannot introduce an extra path segment.
    // Without encoding this would request `/simple/foo/bar/` upstream instead
    // of the intended single-segment path.
    #[tokio::test]
    async fn fetch_simple_index_percent_encodes_reserved_chars_in_package() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/simple/foo%2Fbar/")
            .match_header("accept", "text/html")
            .with_status(200)
            .with_header("content-type", "text/html")
            .with_body("<!DOCTYPE html><html><body></body></html>")
            .create_async()
            .await;

        let client = Client::new();
        let index = fetch_simple_index(&client, &server.url(), "foo/bar", false)
            .await
            .unwrap();

        mock.assert_async().await;
        assert!(index.files.is_empty());
    }

    #[tokio::test]
    async fn fetch_upload_times_parses_correctly() {
        let mut server = mockito::Server::new_async().await;
        let body = r#"{
  "info": {"name": "requests"},
  "releases": {
    "2.31.0": [
      {"upload_time_iso_8601": "2023-05-22T14:12:00.000000Z"},
      {"upload_time_iso_8601": "2023-05-22T14:10:00.000000Z"}
    ],
    "2.32.0": [
      {"upload_time_iso_8601": "2024-05-29T15:37:02.000000Z"}
    ]
  }
}"#;
        let mock = server
            .mock("GET", "/pypi/requests/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = Client::new();
        let times = fetch_upload_times(&client, &server.url(), "requests")
            .await
            .unwrap();

        mock.assert_async().await;
        assert_eq!(times.len(), 2);

        // For 2.31.0, earliest of the two times should be selected.
        let t_231 = times["2.31.0"];
        assert_eq!(t_231.to_rfc3339(), "2023-05-22T14:10:00+00:00");

        let t_232 = times["2.32.0"];
        assert_eq!(t_232.to_rfc3339(), "2024-05-29T15:37:02+00:00");
    }

    #[tokio::test]
    async fn fetch_upload_times_404_returns_not_found() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/pypi/ghost-package/json")
            .with_status(404)
            .with_body("Not Found")
            .create_async()
            .await;

        let client = Client::new();
        let result = fetch_upload_times(&client, &server.url(), "ghost-package").await;

        mock.assert_async().await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .starts_with("Package not found (404):"));
    }

    // Regression test for B1 (same as `fetch_simple_index`'s): a package name
    // containing a reserved character must be percent-encoded the same way
    // before being interpolated into the `/pypi/{package}/json` upstream URL.
    #[tokio::test]
    async fn fetch_upload_times_percent_encodes_reserved_chars_in_package() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/pypi/foo%2Fbar/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(r#"{"releases": {}}"#)
            .create_async()
            .await;

        let client = Client::new();
        let times = fetch_upload_times(&client, &server.url(), "foo/bar")
            .await
            .unwrap();

        mock.assert_async().await;
        assert!(times.is_empty());
    }

    #[tokio::test]
    async fn fetch_simple_index_unexpected_status_returns_error() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/simple/broken/")
            .with_status(503)
            .with_body("Service Unavailable")
            .create_async()
            .await;

        let client = Client::new();
        let result = fetch_simple_index(&client, &server.url(), "broken", false).await;

        mock.assert_async().await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .starts_with("Unexpected HTTP status 503"));
    }

    /// Like `truncated_http_server_read_request` — reads the full HTTP request headers
    /// before sending the response headers.  This ensures reqwest has fully
    /// received the response headers (completing `send().await`) before the
    /// connection is dropped, so the body-read failure lands on the
    /// `.text().await?` branch rather than the `send().await?` branch.
    fn truncated_http_server_read_request(header: &'static [u8]) -> u16 {
        use std::io::{BufRead as _, BufReader, Write as _};
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind failed");
        let port = listener.local_addr().expect("local_addr").port();
        std::thread::spawn(move || {
            let (stream, _) = listener.accept().expect("accept failed");
            // Read HTTP request line-by-line until the empty line that ends headers.
            let mut reader = BufReader::new(stream.try_clone().expect("clone failed"));
            let mut line = String::new();
            loop {
                line.clear();
                reader.read_line(&mut line).unwrap_or(0);
                if line == "\r\n" || line.is_empty() {
                    break;
                }
            }
            // Send the response headers, then drop — body never arrives.
            let mut writer = stream;
            let _ = writer.write_all(header);
            // `writer` drops here, closing the TCP connection with no body.
        });
        port
    }

    // Exercises the `send().await?` error path in `fetch_simple_index` (line 184)
    // by using a URL that is guaranteed to fail at the TCP level.
    #[tokio::test]
    async fn fetch_simple_index_connection_error() {
        let client = Client::new();
        // Port 1 on localhost is reserved/refused on all platforms.
        let result = fetch_simple_index(&client, "http://127.0.0.1:1", "pkg", false).await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .starts_with("HTTP request failed:"));
    }

    // Exercises the `response.text().await?` error path in `fetch_simple_index`
    // (line 209).  The server reads the full request then sends HTTP 200 headers
    // claiming a 100-byte body but closes the connection before the body —
    // reqwest completes `send()` (headers received) but fails on `text()`.
    #[tokio::test]
    async fn fetch_simple_index_truncated_body_returns_error() {
        // Use truncated_http_server_read_request so the server reads the full
        // GET request before sending response headers.  This ensures send()
        // succeeds and the error lands on text().await?.
        let port = truncated_http_server_read_request(
            b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\ncontent-type: text/html\r\n\r\n",
        );
        let client = Client::new();
        let url = format!("http://127.0.0.1:{port}");
        let result = fetch_simple_index(&client, &url, "pkg", false).await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .starts_with("HTTP request failed:"));
    }

    // Exercises the `send().await?` error path in `fetch_upload_times` (line 241).
    #[tokio::test]
    async fn fetch_upload_times_connection_error() {
        let client = Client::new();
        let result = fetch_upload_times(&client, "http://127.0.0.1:1", "pkg").await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .starts_with("HTTP request failed:"));
    }

    // Exercises the `response.text().await?` error path in `fetch_upload_times`
    // (line 258).  Same technique: server sends 200 headers then drops connection.
    // Exercises the `.text().await?` error branch in `fetch_upload_times` (line 258).
    // Uses `truncated_http_server_read_request` so reqwest receives the full
    // response headers (completing `send()`) before the connection drops, ensuring
    // the error is attributed to the body-read rather than the initial send.
    #[tokio::test]
    async fn fetch_upload_times_truncated_body_returns_error() {
        let port = truncated_http_server_read_request(
            b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\ncontent-type: application/json\r\n\r\n",
        );
        let client = Client::new();
        let url = format!("http://127.0.0.1:{port}");
        let result = fetch_upload_times(&client, &url, "pkg").await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .starts_with("HTTP request failed:"));
    }

    // Exercises the unexpected-status branch of `fetch_upload_times`.
    #[tokio::test]
    async fn fetch_upload_times_unexpected_status() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/pypi/broken/json")
            .with_status(503)
            .with_body("Service Unavailable")
            .create_async()
            .await;

        let client = Client::new();
        let result = fetch_upload_times(&client, &server.url(), "broken").await;
        mock.assert_async().await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .starts_with("Unexpected HTTP status 503"));
    }

    // Exercises line 259: `serde_json::from_str` fails on invalid JSON body.
    #[tokio::test]
    async fn fetch_upload_times_invalid_json_body() {
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/pypi/badjson/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body("not valid json at all")
            .create_async()
            .await;

        let client = Client::new();
        let result = fetch_upload_times(&client, &server.url(), "badjson").await;
        mock.assert_async().await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .starts_with("Failed to parse JSON response:"));
    }

    // Exercises line 265: the `continue` branch when a release version has an
    // empty files list — such versions are skipped silently.
    #[tokio::test]
    async fn fetch_upload_times_skips_empty_release() {
        let mut server = mockito::Server::new_async().await;
        let body = r#"{
  "info": {"name": "mypkg"},
  "releases": {
    "1.0.0": [],
    "2.0.0": [{"upload_time_iso_8601": "2024-01-01T00:00:00.000000Z"}]
  }
}"#;
        let mock = server
            .mock("GET", "/pypi/mypkg/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = Client::new();
        let times = fetch_upload_times(&client, &server.url(), "mypkg")
            .await
            .unwrap();
        mock.assert_async().await;
        // 1.0.0 is skipped (empty files), only 2.0.0 is present.
        assert!(!times.contains_key("1.0.0"));
        assert!(times.contains_key("2.0.0"));
    }

    // Exercises line 269: `parse_upload_time` returns an error via `?` when the
    // timestamp string in a release file is not valid RFC 3339.
    #[tokio::test]
    async fn fetch_upload_times_invalid_timestamp() {
        let mut server = mockito::Server::new_async().await;
        let body = r#"{
  "info": {"name": "badts"},
  "releases": {
    "1.0.0": [{"upload_time_iso_8601": "not-a-date"}]
  }
}"#;
        let mock = server
            .mock("GET", "/pypi/badts/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = Client::new();
        let result = fetch_upload_times(&client, &server.url(), "badts").await;
        mock.assert_async().await;
        assert!(result.is_err());
        assert!(result
            .unwrap_err()
            .to_string()
            .starts_with("Failed to parse date-time"));
    }

    // Exercises the `_ => {}` arm (line 273) in the "find earliest" loop:
    // when a subsequent file's timestamp is LATER than the current earliest,
    // it is skipped via the catch-all arm.
    #[tokio::test]
    async fn fetch_upload_times_keeps_earliest_of_multiple_files() {
        let mut server = mockito::Server::new_async().await;
        // Two files: the FIRST has an earlier time, the SECOND has a later time.
        // We want to guarantee that the second time is LATER so the `_ => {}` arm fires.
        let body = r#"{
  "info": {"name": "multi"},
  "releases": {
    "1.0.0": [
      {"upload_time_iso_8601": "2024-01-01T00:00:00.000000Z"},
      {"upload_time_iso_8601": "2024-06-01T00:00:00.000000Z"}
    ]
  }
}"#;
        let mock = server
            .mock("GET", "/pypi/multi/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let client = Client::new();
        let times = fetch_upload_times(&client, &server.url(), "multi")
            .await
            .unwrap();
        mock.assert_async().await;
        // Earliest must be 2024-01-01, not 2024-06-01.
        assert_eq!(times["1.0.0"].to_rfc3339(), "2024-01-01T00:00:00+00:00");
    }

    // Exercises line 318: the `?` on `attr("href")` — an `<a>` element with no
    // href attribute causes the filter_map closure to return None.
    #[test]
    fn parse_html_anchor_without_href_is_skipped() {
        let html = r#"<!DOCTYPE html><html><body>
<a>no href at all</a>
<a href="/packages/real-2.0.tar.gz">real-2.0.tar.gz</a>
</body></html>"#;
        let index = parse_html_simple_index(html);
        assert_eq!(index.files.len(), 1);
        assert_eq!(index.files[0].filename, "real-2.0.tar.gz");
    }

    // Exercises the HTML parse path where `<a>` has an empty href after
    // stripping the path (line 327: `return None`).
    #[test]
    fn parse_html_empty_href_filename_is_skipped() {
        // An <a> whose href ends with '/' yields an empty filename after
        // `split('/').next_back()` — the filter_map closure returns None.
        let html = r#"<!DOCTYPE html><html><body>
<a href="/packages/">directory link</a>
<a href="/packages/real-1.0.tar.gz">real-1.0.tar.gz</a>
</body></html>"#;
        let index = parse_html_simple_index(html);
        // The directory-link entry is skipped; only the real file is present.
        assert_eq!(index.files.len(), 1);
        assert_eq!(index.files[0].filename, "real-1.0.tar.gz");
    }
}
