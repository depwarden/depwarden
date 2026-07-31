/// `PyPI` upstream HTTP client.
///
/// Provides:
/// - [`fetch_simple_index`] – fetches `/simple/{package}/` (HTML or PEP 691 JSON)
/// - [`fetch_upload_times`] – fetches `/pypi/{package}/json` and returns version→upload-time map
use std::collections::HashMap;

use chrono::{DateTime, Utc};
use percent_encoding::{utf8_percent_encode, AsciiSet, NON_ALPHANUMERIC};
use reqwest::{Client, StatusCode, Url};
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

/// A reference to one package on an upstream registry: the registry base URL
/// plus the (not-yet-encoded) package name. Groups the two values that every
/// upstream request needs so they travel together as one domain value instead
/// of as a pair of loose, interchangeable strings.
#[derive(Debug, Clone, Copy)]
pub struct UpstreamRef<'a> {
    pub base_url: &'a str,
    pub package: &'a str,
}

/// One concrete upstream endpoint for a package: which path family to hit
/// (`/simple/{package}/` vs `/pypi/{package}/json`) bundled with the
/// [`UpstreamRef`] it targets. Replaces the former stringly-typed
/// `prefix`/`suffix` URL parts and the loose `url`/`package` pair that the
/// request helper used to take — the endpoint now *is* the request target, so
/// it can derive its own URL and `Accept` header without any of those escaping
/// as free string arguments.
#[derive(Debug, Clone, Copy)]
enum Endpoint<'a> {
    /// The PEP 503 / PEP 691 simple index. `accept_json` selects the JSON
    /// (`true`) vs HTML (`false`) representation via the `Accept` header.
    SimpleIndex {
        target: UpstreamRef<'a>,
        accept_json: bool,
    },
    /// The legacy `/pypi/{package}/json` release-metadata endpoint.
    ReleaseInfo { target: UpstreamRef<'a> },
}

impl<'a> Endpoint<'a> {
    /// The package this endpoint targets.
    const fn target(&self) -> &UpstreamRef<'a> {
        match self {
            Self::SimpleIndex { target, .. } | Self::ReleaseInfo { target } => target,
        }
    }

    /// Build the upstream URL, carrying the package as a single percent-encoded
    /// path segment (`{base}/{prefix}/{package}/{suffix}`). Encoding always
    /// escapes `/` and `%`, so a package name can never smuggle an extra path
    /// segment upstream. The assembled string is a valid absolute URL by
    /// construction (a valid base plus a percent-encoded segment).
    fn url(&self) -> Url {
        let (target, prefix, suffix) = match self {
            Self::SimpleIndex { target, .. } => (target, "simple", ""),
            Self::ReleaseInfo { target } => (target, "pypi", "json"),
        };
        let encoded = utf8_percent_encode(target.package, PACKAGE_PATH_SEGMENT);
        let raw = format!(
            "{}/{}/{}/{}",
            target.base_url.trim_end_matches('/'),
            prefix,
            encoded,
            suffix
        );
        Url::parse(&raw).expect("valid upstream URL from a valid base and encoded segment")
    }

    /// The `Accept` header to send, if any. Only the simple index negotiates a
    /// representation; the JSON endpoint sends none.
    const fn accept(&self) -> Option<&'static str> {
        match self {
            Self::SimpleIndex {
                accept_json: true, ..
            } => Some("application/vnd.pypi.simple.v1+json"),
            Self::SimpleIndex {
                accept_json: false, ..
            } => Some("text/html"),
            Self::ReleaseInfo { .. } => None,
        }
    }
}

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
        } else if let Some(stem) = strip_sdist_suffix(filename) {
            // sdist: {name}-{version}.ext  – version is everything after the last '-'
            let pos = stem.rfind('-')?;
            Some(stem[pos + 1..].to_string())
        } else {
            None
        }
    }
}

/// Strip a recognized sdist archive suffix, returning the `{name}-{version}`
/// stem, or `None` if `filename` has none of the known sdist extensions.
fn strip_sdist_suffix(filename: &str) -> Option<&str> {
    [".tar.gz", ".zip", ".tar.bz2", ".tgz"]
        .iter()
        .find_map(|suffix| filename.strip_suffix(suffix))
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
///
/// # Errors
///
/// Returns [`PypiError::NotFound`] on a 404, [`PypiError::UnexpectedStatus`]
/// on any other non-success status, [`PypiError::Http`] if the request or body
/// read fails, and [`PypiError::Json`] if a PEP 691 JSON body fails to parse.
pub async fn fetch_simple_index(
    client: &Client,
    target: &UpstreamRef<'_>,
    accept_json: bool,
) -> Result<SimpleIndex> {
    let endpoint = Endpoint::SimpleIndex {
        target: *target,
        accept_json,
    };
    let response = get_checked(client, &endpoint).await?;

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
///
/// # Errors
///
/// Returns [`PypiError::NotFound`] on a 404, [`PypiError::UnexpectedStatus`]
/// on any other non-success status, [`PypiError::Http`] if the request or body
/// read fails, [`PypiError::Json`] if the JSON body fails to parse, and
/// [`PypiError::DateTime`] if an upload timestamp cannot be parsed.
pub async fn fetch_upload_times(
    client: &Client,
    target: &UpstreamRef<'_>,
) -> Result<HashMap<String, DateTime<Utc>>> {
    let endpoint = Endpoint::ReleaseInfo { target: *target };
    let response = get_checked(client, &endpoint).await?;

    let body = response.text().await?;
    let parsed: PypiJsonResponse = serde_json::from_str(&body)?;

    let mut result = HashMap::new();
    for (version, files) in parsed.releases {
        // Releases with no files carry no upload time and are skipped.
        if let Some(earliest) = earliest_upload_time(&files)? {
            result.insert(version, earliest);
        }
    }

    Ok(result)
}

/// Issue the `GET` for `endpoint` — sending its `Accept` header when it has one
/// — and map non-success statuses to typed errors: 404 to
/// [`PypiError::NotFound`], any other non-2xx to [`PypiError::UnexpectedStatus`].
/// Shared by both fetchers so the status handling stays identical.
async fn get_checked(client: &Client, endpoint: &Endpoint<'_>) -> Result<reqwest::Response> {
    let url = endpoint.url();
    let mut request = client.get(url.clone());
    if let Some(accept) = endpoint.accept() {
        request = request.header(reqwest::header::ACCEPT, accept);
    }
    let response = request.send().await?;

    match response.status() {
        StatusCode::NOT_FOUND => Err(PypiError::NotFound {
            package: endpoint.target().package.to_string(),
        }),
        s if !s.is_success() => Err(PypiError::UnexpectedStatus {
            status: s.as_u16(),
            url: url.to_string(),
        }),
        _ => Ok(response),
    }
}

/// Earliest upload time among a release's files, or `None` when the release
/// lists no files. Propagates a [`PypiError::DateTime`] if any timestamp fails
/// to parse.
fn earliest_upload_time(files: &[ReleaseFile]) -> Result<Option<DateTime<Utc>>> {
    let mut earliest: Option<DateTime<Utc>> = None;
    for file in files {
        let dt = parse_upload_time(&file.upload_time_iso_8601)?;
        if earliest.is_none_or(|prev| dt < prev) {
            earliest = Some(dt);
        }
    }
    Ok(earliest)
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
mod tests {
    // Test strategy for this module. Pure parsers (`version_from_filename`,
    // `parse_html_simple_index`, `parse_pep691_json`, `parse_upload_time`) are
    // driven by table-of-cases tests that compare a whole constructed value at
    // once, so each covers many branches without a long run of asserts. The two
    // network fetchers are exercised against a `mockito` upstream via the shared
    // `Stub`/`stub_get` helpers, covering content-type routing, every typed
    // error, reserved-character percent-encoding, and transport failures.
    use super::*;

    // -- version_from_filename -----------------------------------------------

    #[test]
    fn version_from_filename_cases() {
        // Each case pins one behavior of `version_from_filename`; the trailing
        // comment names the branch it exercises.
        let cases = [
            ("requests-2.32.0-py3-none-any.whl", Some("2.32.0")), // wheel: version is 2nd part
            ("package-1.0.0-1-py3-none-any.whl", Some("1.0.0")),  // wheel with build tag
            ("pkg-1.0.0-py3-none-any.WHL", Some("1.0.0")),        // uppercase .WHL still a wheel
            ("nodash.whl", None), // wheel, no '-' → parts.next()? None
            ("requests-2.32.0.tar.gz", Some("2.32.0")), // sdist .tar.gz
            ("Django-5.0.1.zip", Some("5.0.1")), // sdist .zip
            ("numpy-1.26.4.tar.bz2", Some("1.26.4")), // sdist .tar.bz2
            ("mylib-1.2.3.tgz", Some("1.2.3")), // sdist .tgz
            ("mylib-1.0.0b2.tar.gz", Some("1.0.0b2")), // pre-release version
            ("mylib-1!2.3.tar.gz", Some("1!2.3")), // epoch in version
            ("nodash.tar.gz", None), // sdist, no '-' → rfind('-')? None
            ("something.rpm", None), // unknown extension
            ("", None),           // empty string
        ];
        for (filename, expected) in cases {
            assert_eq!(
                SimpleIndex::version_from_filename(filename),
                expected.map(str::to_string),
                "filename: {filename:?}"
            );
        }
    }

    // -- HTML parsing --------------------------------------------------------

    #[test]
    fn parse_html_simple_index_cases() {
        // One document exercising every branch of the anchor filter_map:
        // - a file with hash fragment, `data-requires-python`, not yanked
        // - a yanked file (`data-yanked`) with no hash and no requires-python
        // - an `<a>` with no href           → `attr("href")?` returns None
        // - a directory link ending in '/'  → empty filename → `return None`
        // - a file with neither requires-python nor a hash fragment
        let html = r#"<!DOCTYPE html><html><body>
<a href="/packages/requests-2.31.0.tar.gz#sha256=abc123" data-requires-python=">=3.7">requests-2.31.0.tar.gz</a>
<a href="/packages/bad-1.0.0.tar.gz" data-yanked="security issue">bad-1.0.0.tar.gz</a>
<a>no href at all</a>
<a href="/packages/">directory link</a>
<a href="/packages/old-1.0.0.tar.gz">old-1.0.0.tar.gz</a>
</body></html>"#;

        // The href-less anchor and the directory link are both skipped; the
        // three surviving files are compared whole (every field at once).
        let expected = vec![
            // hash fragment + `data-requires-python`, not yanked
            PackageFile {
                filename: "requests-2.31.0.tar.gz".to_string(),
                url: "/packages/requests-2.31.0.tar.gz#sha256=abc123".to_string(),
                requires_python: Some(">=3.7".to_string()),
                yanked: false,
                hashes: HashMap::from([("sha256".to_string(), "abc123".to_string())]),
            },
            // `data-yanked`, no hash, no requires-python
            PackageFile {
                filename: "bad-1.0.0.tar.gz".to_string(),
                url: "/packages/bad-1.0.0.tar.gz".to_string(),
                requires_python: None,
                yanked: true,
                hashes: HashMap::new(),
            },
            // neither requires-python nor a hash fragment
            PackageFile {
                filename: "old-1.0.0.tar.gz".to_string(),
                url: "/packages/old-1.0.0.tar.gz".to_string(),
                requires_python: None,
                yanked: false,
                hashes: HashMap::new(),
            },
        ];
        assert_eq!(parse_html_simple_index(html).files, expected);

        // A body with no anchors yields no files.
        assert!(parse_html_simple_index("<html><body></body></html>")
            .files
            .is_empty());
    }

    // -- PEP 691 JSON parsing ------------------------------------------------

    #[test]
    fn parse_pep691_json_cases() {
        // Covers requires-python present/absent, hashes present/empty, and every
        // `yanked` encoding: reason string (yanked), `false`, `null`, and absent.
        let json = r#"{
  "meta": {"api-version": "1.0"},
  "name": "requests",
  "files": [
    {"filename": "requests-2.32.0.tar.gz", "url": "https://files.pypi.org/packages/requests-2.32.0.tar.gz", "hashes": {"sha256": "abc123"}, "requires_python": ">=3.8"},
    {"filename": "yanked-str.tar.gz", "url": "https://example.com/yanked-str.tar.gz", "hashes": {}, "yanked": "accidental upload"},
    {"filename": "yanked-false.tar.gz", "url": "https://example.com/yanked-false.tar.gz", "hashes": {}, "yanked": false},
    {"filename": "yanked-null.tar.gz", "url": "https://example.com/yanked-null.tar.gz", "hashes": {}, "yanked": null},
    {"filename": "minimal.tar.gz", "url": "https://example.com/minimal.tar.gz", "hashes": {}}
  ]
}"#;

        // Every file compared whole, so each `yanked` encoding and the
        // present/absent requires-python & hashes are all pinned at once.
        let expected = vec![
            PackageFile {
                filename: "requests-2.32.0.tar.gz".to_string(),
                url: "https://files.pypi.org/packages/requests-2.32.0.tar.gz".to_string(),
                requires_python: Some(">=3.8".to_string()),
                yanked: false,
                hashes: HashMap::from([("sha256".to_string(), "abc123".to_string())]),
            },
            // reason string → yanked
            PackageFile {
                filename: "yanked-str.tar.gz".to_string(),
                url: "https://example.com/yanked-str.tar.gz".to_string(),
                requires_python: None,
                yanked: true,
                hashes: HashMap::new(),
            },
            // `false` → not yanked
            PackageFile {
                filename: "yanked-false.tar.gz".to_string(),
                url: "https://example.com/yanked-false.tar.gz".to_string(),
                requires_python: None,
                yanked: false,
                hashes: HashMap::new(),
            },
            // `null` → not yanked
            PackageFile {
                filename: "yanked-null.tar.gz".to_string(),
                url: "https://example.com/yanked-null.tar.gz".to_string(),
                requires_python: None,
                yanked: false,
                hashes: HashMap::new(),
            },
            // absent → not yanked, no requires-python, empty hashes
            PackageFile {
                filename: "minimal.tar.gz".to_string(),
                url: "https://example.com/minimal.tar.gz".to_string(),
                requires_python: None,
                yanked: false,
                hashes: HashMap::new(),
            },
        ];
        assert_eq!(parse_pep691_json(json).unwrap().files, expected);

        // Invalid JSON surfaces as a parse error.
        let err = parse_pep691_json("{not valid json").unwrap_err();
        assert!(err
            .to_string()
            .starts_with("Failed to parse JSON response:"));
    }

    // -- parse_upload_time ---------------------------------------------------

    #[test]
    fn parse_upload_time_cases() {
        let dt = parse_upload_time("2024-05-29T15:37:02.000000Z").unwrap();
        assert_eq!(dt.to_rfc3339(), "2024-05-29T15:37:02+00:00");

        let err = parse_upload_time("not-a-date").unwrap_err();
        assert!(err.to_string().starts_with("Failed to parse date-time"));
    }

    // -- HTTP integration tests (mockito) ------------------------------------

    /// Build an [`UpstreamRef`] for a test, borrowing the mock server URL.
    fn upstream<'a>(base_url: &'a str, package: &'a str) -> UpstreamRef<'a> {
        UpstreamRef { base_url, package }
    }

    /// A `GET` stub for the mock upstream. `accept`/`content_type` are attached
    /// only when set, so one helper covers every HTTP test's mock setup.
    #[derive(Default)]
    struct Stub<'a> {
        path: &'a str,
        accept: Option<&'a str>,
        status: usize,
        content_type: Option<&'a str>,
        body: &'a str,
    }

    /// Register `stub` on `server` and return the created mock.
    async fn stub_get(server: &mut mockito::Server, stub: &Stub<'_>) -> mockito::Mock {
        let mut mock = server.mock("GET", stub.path).with_status(stub.status);
        if let Some(accept) = stub.accept {
            mock = mock.match_header("accept", accept);
        }
        if let Some(content_type) = stub.content_type {
            mock = mock.with_header("content-type", content_type);
        }
        mock.with_body(stub.body).create_async().await
    }

    const HTML_ONE_FILE: &str = r#"<!DOCTYPE html><html><body>
<a href="/packages/requests-2.32.0.tar.gz#sha256=abc" data-requires-python=">=3.8">requests-2.32.0.tar.gz</a>
</body></html>"#;

    const JSON_ONE_FILE: &str = r#"{
  "files": [
    {
      "filename": "requests-2.32.0.tar.gz",
      "url": "https://files.pypi.org/packages/requests-2.32.0.tar.gz",
      "hashes": {"sha256": "abc"},
      "requires_python": ">=3.8"
    }
  ]
}"#;

    /// The `Accept` header `fetch_simple_index` sends for a given `accept_json`.
    fn expected_accept(accept_json: bool) -> &'static str {
        if accept_json {
            "application/vnd.pypi.simple.v1+json"
        } else {
            "text/html"
        }
    }

    // Content-type routing: an HTML content-type (`text/html` or the PEP 691
    // `+html` variant, a superstring of `application/vnd.pypi.simple`) must use
    // the HTML parser; a JSON content-type (the PEP 691 `+json` vendor type or
    // generic `application/json`) must use the JSON parser. All four resolve to
    // the same single-file index, and the `Accept` header must match the flag.
    #[tokio::test]
    async fn fetch_simple_index_routes_by_content_type() {
        let cases = [
            (false, "text/html", HTML_ONE_FILE),
            (false, "application/vnd.pypi.simple.v1+html", HTML_ONE_FILE),
            (true, "application/vnd.pypi.simple.v1+json", JSON_ONE_FILE),
            (true, "application/json", JSON_ONE_FILE),
        ];
        for (accept_json, content_type, body) in cases {
            let mut server = mockito::Server::new_async().await;
            let mock = stub_get(
                &mut server,
                &Stub {
                    path: "/simple/requests/",
                    accept: Some(expected_accept(accept_json)),
                    status: 200,
                    content_type: Some(content_type),
                    body,
                },
            )
            .await;

            let client = Client::new();
            let index =
                fetch_simple_index(&client, &upstream(&server.url(), "requests"), accept_json)
                    .await
                    .unwrap();

            mock.assert_async().await;
            // Whole shape checked at once, including the version re-extracted
            // from the parsed filename, so the file's version-extraction and
            // fetch paths are exercised together by one case.
            let file = &index.files[0];
            let got = (
                index.files.len(),
                file.filename.as_str(),
                file.requires_python.as_deref(),
                SimpleIndex::version_from_filename(&file.filename),
            );
            assert_eq!(
                got,
                (
                    1,
                    "requests-2.32.0.tar.gz",
                    Some(">=3.8"),
                    Some("2.32.0".to_string())
                ),
                "content-type {content_type}"
            );
        }
    }

    // Non-success upstream statuses map to typed errors: 404 → `NotFound`,
    // any other non-2xx → `UnexpectedStatus`.
    #[tokio::test]
    async fn fetch_simple_index_error_statuses() {
        let cases = [
            (404, "Package not found (404):"),
            (503, "Unexpected HTTP status 503"),
        ];
        for (status, prefix) in cases {
            let mut server = mockito::Server::new_async().await;
            let mock = stub_get(
                &mut server,
                &Stub {
                    path: "/simple/broken/",
                    status,
                    body: "error body",
                    ..Stub::default()
                },
            )
            .await;

            let client = Client::new();
            let result =
                fetch_simple_index(&client, &upstream(&server.url(), "broken"), false).await;

            mock.assert_async().await;
            assert!(result.unwrap_err().to_string().starts_with(prefix));
        }
    }

    /// Run one encoded-path regression case: register `stub` on a fresh server,
    /// invoke `fetch` (which resolves the package against the server URL and
    /// returns whether the result was empty), assert the mock was hit and the
    /// result was empty. Shared so both fetchers test identical encoding once.
    async fn assert_reserved_chars_encoded<F, Fut>(stub: Stub<'_>, fetch: F)
    where
        F: FnOnce(Client, String) -> Fut,
        Fut: std::future::Future<Output = bool>,
    {
        let mut server = mockito::Server::new_async().await;
        let mock = stub_get(&mut server, &stub).await;

        let is_empty = fetch(Client::new(), server.url()).await;

        mock.assert_async().await;
        assert!(is_empty);
    }

    // Regression test for B1: a package name containing a reserved character
    // (here a literal `/`) must be percent-encoded before being interpolated
    // into either upstream URL, so it cannot introduce an extra path segment.
    // Without encoding this would request `/simple/foo/bar/` (or
    // `/pypi/foo/bar/json`) upstream instead of the intended single segment.
    #[tokio::test]
    async fn fetchers_percent_encode_reserved_chars_in_package() {
        // fetch_simple_index → the encoded `/simple/foo%2Fbar/` path.
        assert_reserved_chars_encoded(
            Stub {
                path: "/simple/foo%2Fbar/",
                status: 200,
                content_type: Some("text/html"),
                body: "<!DOCTYPE html><html><body></body></html>",
                ..Stub::default()
            },
            |client, url| async move {
                fetch_simple_index(&client, &upstream(&url, "foo/bar"), false)
                    .await
                    .unwrap()
                    .files
                    .is_empty()
            },
        )
        .await;

        // fetch_upload_times → the encoded `/pypi/foo%2Fbar/json` path.
        assert_reserved_chars_encoded(
            Stub {
                path: "/pypi/foo%2Fbar/json",
                status: 200,
                content_type: Some("application/json"),
                body: r#"{"releases": {}}"#,
                ..Stub::default()
            },
            |client, url| async move {
                fetch_upload_times(&client, &upstream(&url, "foo/bar"))
                    .await
                    .unwrap()
                    .is_empty()
            },
        )
        .await;
    }

    #[tokio::test]
    async fn fetch_upload_times_parses_correctly() {
        // Covers every branch of `earliest_upload_time`:
        // - `2.31.0` — a later file precedes an earlier one, so the earlier one
        //   replaces it (the `dt < prev` true arm).
        // - `2.32.0` — a single file.
        // - `later`  — an earlier file precedes a later one, which is kept (the
        //   `dt < prev` false arm).
        // - `empty`  — no files, so the release is skipped (the `None` return).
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
    ],
    "later": [
      {"upload_time_iso_8601": "2024-01-01T00:00:00.000000Z"},
      {"upload_time_iso_8601": "2024-06-01T00:00:00.000000Z"}
    ],
    "empty": []
  }
}"#;
        let mock = stub_get(
            &mut server,
            &Stub {
                path: "/pypi/requests/json",
                status: 200,
                content_type: Some("application/json"),
                body,
                ..Stub::default()
            },
        )
        .await;

        let client = Client::new();
        let times = fetch_upload_times(&client, &upstream(&server.url(), "requests"))
            .await
            .unwrap();

        mock.assert_async().await;
        // Whole map compared at once: `empty` is skipped, `2.31.0` picks the
        // earlier of its two files, and `later` keeps its earlier first file.
        let got: std::collections::BTreeMap<String, String> = times
            .iter()
            .map(|(k, v)| (k.clone(), v.to_rfc3339()))
            .collect();
        let expected = std::collections::BTreeMap::from([
            (
                "2.31.0".to_string(),
                "2023-05-22T14:10:00+00:00".to_string(),
            ),
            (
                "2.32.0".to_string(),
                "2024-05-29T15:37:02+00:00".to_string(),
            ),
            ("later".to_string(), "2024-01-01T00:00:00+00:00".to_string()),
        ]);
        assert_eq!(got, expected);
    }

    // Non-success statuses and malformed 200 bodies each surface as a distinct
    // typed error: 404 → `NotFound`, other non-2xx → `UnexpectedStatus`,
    // unparseable JSON → `Json`, and an unparseable timestamp → `DateTime`.
    #[tokio::test]
    async fn fetch_upload_times_error_cases() {
        let cases = [
            (404, "Not Found", "Package not found (404):"),
            (503, "Service Unavailable", "Unexpected HTTP status 503"),
            (
                200,
                "not valid json at all",
                "Failed to parse JSON response:",
            ),
            (
                200,
                r#"{"releases": {"1.0.0": [{"upload_time_iso_8601": "not-a-date"}]}}"#,
                "Failed to parse date-time",
            ),
        ];
        for (status, body, prefix) in cases {
            let mut server = mockito::Server::new_async().await;
            let mock = stub_get(
                &mut server,
                &Stub {
                    path: "/pypi/broken/json",
                    status,
                    content_type: Some("application/json"),
                    body,
                    ..Stub::default()
                },
            )
            .await;

            let client = Client::new();
            let result = fetch_upload_times(&client, &upstream(&server.url(), "broken")).await;

            mock.assert_async().await;
            assert!(result.unwrap_err().to_string().starts_with(prefix));
        }
    }

    /// Spawns a one-shot HTTP server that reads the full request headers, then
    /// sends `header` and drops the connection with no body. Reading the request
    /// first ensures reqwest completes `send().await` (response headers received)
    /// before the connection closes, so a body-read failure lands on the
    /// `.text().await?` branch rather than `send().await?`.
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

    // A truncated-body response: 200 headers promising 100 body bytes, then the
    // connection drops. reqwest completes `send()` but fails on `text()`.
    const TRUNCATED_RESPONSE: &[u8] =
        b"HTTP/1.1 200 OK\r\ncontent-length: 100\r\ncontent-type: application/json\r\n\r\n";

    /// Assert every URL makes `f` fail with the transport error `PypiError::Http`.
    async fn assert_all_http_errors<F, Fut, T>(urls: [String; 2], f: F)
    where
        F: Fn(String) -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
        T: std::fmt::Debug,
    {
        for url in urls {
            let msg = f(url).await.unwrap_err().to_string();
            assert!(msg.starts_with("HTTP request failed:"), "got: {msg}");
        }
    }

    // Both transport failures surface as `PypiError::Http` for each fetcher: a
    // refused connection (port 1) fails on `send().await?`; a server that sends
    // headers then drops the connection before the promised body fails on
    // `response.text().await?`. Each truncated case needs its own single-shot
    // server, so a fresh port is spawned per fetcher.
    #[tokio::test]
    async fn transport_failures_surface_as_http_error() {
        let refused = || "http://127.0.0.1:1".to_string();
        let truncated = || {
            let port = truncated_http_server_read_request(TRUNCATED_RESPONSE);
            format!("http://127.0.0.1:{port}")
        };
        let client = Client::new();

        assert_all_http_errors([refused(), truncated()], |url| {
            let client = &client;
            async move { fetch_simple_index(client, &upstream(&url, "pkg"), false).await }
        })
        .await;

        assert_all_http_errors([refused(), truncated()], |url| {
            let client = &client;
            async move { fetch_upload_times(client, &upstream(&url, "pkg")).await }
        })
        .await;
    }
}
