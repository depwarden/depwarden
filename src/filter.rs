//! Approval-filter logic for the simple index.
//!
//! Given a [`SimpleIndex`] fetched from upstream, [`filter_index`] strips
//! out any files whose version has not yet cleared the approval gate.
//!
//! A version is **approved** when *either* of the following holds:
//!
//! 1. `uploaded_at + delay_days <= now` (time-based quarantine), **or**
//! 2. A row exists in `package_approvals` where `package = X` **and**
//!    (`version = V` **or** `version IS NULL`).
//!
//! Files whose version cannot be parsed are passed through unchanged (safe
//! default — we never block what we cannot identify).

use std::collections::{HashMap, HashSet};

use chrono::Utc;
use sea_orm::DatabaseConnection;
use thiserror::Error;

use crate::{
    config::ProxyConfig,
    models::{package_approvals, package_versions},
    pypi::{self, SimpleIndex},
};

// ---------------------------------------------------------------------------
// Error type
// ---------------------------------------------------------------------------

/// Errors that can occur during index filtering.
#[derive(Debug, Error)]
pub enum FilterError {
    #[error("database error: {0}")]
    Database(#[from] sea_orm::DbErr),

    #[error("upstream PyPI error: {0}")]
    Upstream(#[from] pypi::PypiError),
}

// ---------------------------------------------------------------------------
// Public API
// ---------------------------------------------------------------------------

/// Filter a [`SimpleIndex`], removing files for versions not yet approved.
///
/// Upload times are fetched from the upstream `PyPI` JSON API for any version
/// that is not yet recorded in the local DB, and stored for future requests.
/// If that fetch fails, the unknown versions are treated as **not approved**
/// (safe default) and the error is logged but not propagated.
///
/// Files whose version cannot be parsed are **always** included.
pub async fn filter_index(
    index: SimpleIndex,
    package: &str,
    config: &ProxyConfig,
    db: &DatabaseConnection,
    pypi_client: &reqwest::Client,
) -> Result<SimpleIndex, FilterError> {
    if index.files.is_empty() {
        return Ok(index);
    }

    // 1. Collect unique, parse-able versions present in the index.
    let mut unique_versions: HashSet<String> = HashSet::new();
    for file in &index.files {
        if let Some(v) = SimpleIndex::version_from_filename(&file.filename) {
            unique_versions.insert(v);
        }
    }

    // 2. For each version, try to find its upload time in the DB.
    //    Collect the ones that are missing so we can do a single upstream fetch.
    let mut upload_times: HashMap<String, chrono::NaiveDateTime> = HashMap::new();
    let mut missing_versions: HashSet<String> = HashSet::new();

    for version in &unique_versions {
        match package_versions::find_by_package_version(db, package, version).await? {
            Some(row) => {
                upload_times.insert(version.clone(), row.uploaded_at);
            }
            None => {
                missing_versions.insert(version.clone());
            }
        }
    }

    // 3. If any versions are missing, fetch all upload times from upstream
    //    and store them.  On failure we warn and continue: versions whose
    //    upload time remains unknown will be treated as not-yet-approved, but
    //    versions that already have a manual approval or a cached upload time
    //    are still served correctly.
    if !missing_versions.is_empty() {
        match pypi::fetch_upload_times(pypi_client, &config.upstream_url, package).await {
            Ok(fetched) => {
                for (version, dt) in &fetched {
                    let naive = dt.naive_utc();
                    // Store in DB; ignore conflicts (another request may have raced us).
                    let _ = package_versions::insert(db, package, version, naive).await;
                    // Also populate our local map for this request.
                    upload_times.insert(version.clone(), naive);
                }
            }
            Err(err) => {
                // Safe default: unknown versions stay absent → not approved.
                // Versions already in the DB or with manual approvals are
                // unaffected and will still be evaluated correctly below.
                tracing::warn!(
                    package,
                    error = %err,
                    "fetch_upload_times failed; unknown versions treated as not approved"
                );
            }
        }
    }

    // 4. Load all manual approvals for this package (one DB round-trip).
    let approvals = package_approvals::find_by_package(db, package).await?;

    // Build a set of explicitly approved specific versions.
    let mut approved_versions: HashSet<String> = HashSet::new();
    let mut blanket_approved = false; // true when a NULL-version approval exists

    for approval in &approvals {
        match &approval.version {
            None => blanket_approved = true,
            Some(v) => {
                approved_versions.insert(v.clone());
            }
        }
    }

    // 5. Decide approval for each unique version.
    let now = Utc::now().naive_utc();
    let delay = chrono::Duration::days(i64::from(config.delay_days));

    let mut version_approved: HashMap<String, bool> = HashMap::new();
    for version in &unique_versions {
        let approved = if blanket_approved || approved_versions.contains(version) {
            true
        } else if let Some(&uploaded_at) = upload_times.get(version) {
            uploaded_at + delay <= now
        } else {
            // Upload time still unknown after the fetch attempt — block safely.
            false
        };
        version_approved.insert(version.clone(), approved);
    }

    // 6. Build filtered index — keep files whose version is approved or
    //    whose version cannot be parsed at all.
    let files = index
        .files
        .into_iter()
        .filter(|f| {
            SimpleIndex::version_from_filename(&f.filename)
                .as_ref()
                .is_none_or(|v| *version_approved.get(v).unwrap_or(&false))
        })
        .collect();

    Ok(SimpleIndex { files })
}

// ---------------------------------------------------------------------------
// approved_versions
// ---------------------------------------------------------------------------

/// Return the subset of `versions` that are approved for `package`.
///
/// A version is approved when *either* of the following holds:
///
/// 1. Its `uploaded_at` is older than `now - config.delay_days`.
/// 2. A row exists in `package_approvals` where `package = package` AND
///    (`version = version` OR `version IS NULL`).
///
/// Upload times for versions not yet in the local DB are resolved lazily by
/// calling [`pypi::fetch_upload_times`].  If that call fails the unknown
/// versions are treated as *not approved* (safe default) and the error is
/// logged but not propagated.
pub async fn approved_versions(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    config: &ProxyConfig,
    package: &str,
    versions: &[&str],
) -> Result<Vec<String>, FilterError> {
    if versions.is_empty() {
        return Ok(Vec::new());
    }

    // -- Step 1: resolve upload times from DB ---------------------------------
    let mut upload_times: HashMap<String, chrono::NaiveDateTime> = HashMap::new();
    let mut missing: Vec<&str> = Vec::new();

    for &ver in versions {
        match package_versions::find_by_package_version(db, package, ver).await? {
            Some(row) => {
                upload_times.insert(ver.to_owned(), row.uploaded_at);
            }
            None => {
                missing.push(ver);
            }
        }
    }

    // -- Step 2: lazy-fetch unknown versions from upstream --------------------
    if !missing.is_empty() {
        match pypi::fetch_upload_times(client, &config.upstream_url, package).await {
            Ok(remote_times) => {
                for ver in &missing {
                    if let Some(&remote_dt) = remote_times.get(*ver) {
                        let naive = remote_dt.naive_utc();
                        // Best-effort persist; ignore unique-constraint races.
                        let _ = package_versions::insert(db, package, ver, naive).await;
                        upload_times.insert((*ver).to_owned(), naive);
                    }
                }
            }
            Err(err) => {
                // Safe default: unknown versions stay absent -> not approved.
                tracing::warn!(
                    package,
                    error = %err,
                    "fetch_upload_times failed; unknown versions treated as not approved"
                );
            }
        }
    }

    // -- Step 3: load manual approvals ----------------------------------------
    let approvals = package_approvals::find_by_package(db, package).await?;

    let package_approved = approvals.iter().any(|a| a.version.is_none());
    let version_approved: HashSet<&str> = approvals
        .iter()
        .filter_map(|a| a.version.as_deref())
        .collect();

    // -- Step 4: apply rules --------------------------------------------------
    let cutoff = Utc::now().naive_utc() - chrono::Duration::days(i64::from(config.delay_days));

    let result = versions
        .iter()
        .filter(|&&ver| {
            if package_approved || version_approved.contains(ver) {
                return true;
            }
            upload_times
                .get(ver)
                .is_some_and(|&uploaded_at| uploaded_at <= cutoff)
        })
        .map(|&ver| ver.to_owned())
        .collect();

    Ok(result)
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
#[allow(clippy::significant_drop_tightening)]
mod tests {
    use super::*;
    use crate::{
        app::App,
        models::{package_approvals, package_versions},
        pypi::PackageFile,
    };
    use loco_rs::testing::prelude::boot_test;
    use serial_test::serial;

    // ── helpers ──────────────────────────────────────────────────────────────

    /// Build a minimal [`SimpleIndex`] from a list of filenames.
    fn make_index(filenames: &[&str]) -> SimpleIndex {
        SimpleIndex {
            files: filenames
                .iter()
                .map(|name| PackageFile {
                    filename: name.to_string(),
                    url: format!("https://files.pypi.org/packages/{name}"),
                    requires_python: None,
                    yanked: false,
                })
                .collect(),
        }
    }

    /// Return a [`NaiveDateTime`] for `now - days`.
    fn days_ago(days: i64) -> chrono::NaiveDateTime {
        (Utc::now() - chrono::Duration::days(days)).naive_utc()
    }

    // ── test_approved_by_time ─────────────────────────────────────────────────

    /// A version uploaded 10 days ago passes a 7-day quarantine without any
    /// manual approval.
    #[tokio::test]
    #[serial]
    async fn test_approved_by_time() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        package_versions::insert(db, "requests", "2.28.2", days_ago(10))
            .await
            .expect("insert failed");

        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: "https://pypi.org".to_string(),
        };
        let index = make_index(&["requests-2.28.2.tar.gz"]);
        let client = reqwest::Client::new();

        let result = filter_index(index, "requests", &config, db, &client)
            .await
            .expect("filter failed");

        assert_eq!(result.files.len(), 1, "version should be approved by time");
    }

    // ── test_blocked_by_time ──────────────────────────────────────────────────

    /// A version uploaded only 3 days ago does not pass a 7-day quarantine.
    #[tokio::test]
    #[serial]
    async fn test_blocked_by_time() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        package_versions::insert(db, "requests", "2.31.0", days_ago(3))
            .await
            .expect("insert failed");

        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: "https://pypi.org".to_string(),
        };
        let index = make_index(&["requests-2.31.0.tar.gz"]);
        let client = reqwest::Client::new();

        let result = filter_index(index, "requests", &config, db, &client)
            .await
            .expect("filter failed");

        assert_eq!(result.files.len(), 0, "version should be blocked by time");
    }

    // ── test_approved_by_manual_approval ──────────────────────────────────────

    /// A version uploaded 3 days ago (inside quarantine) is served when a
    /// manual approval row exists for that specific version.
    #[tokio::test]
    #[serial]
    async fn test_approved_by_manual_approval() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        package_versions::insert(db, "numpy", "1.26.0", days_ago(3))
            .await
            .expect("insert failed");
        package_approvals::insert(db, "numpy", Some("1.26.0"), "alice", None)
            .await
            .expect("approval insert failed");

        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: "https://pypi.org".to_string(),
        };
        let index = make_index(&["numpy-1.26.0.tar.gz"]);
        let client = reqwest::Client::new();

        let result = filter_index(index, "numpy", &config, db, &client)
            .await
            .expect("filter failed");

        assert_eq!(
            result.files.len(),
            1,
            "version should be approved via manual approval"
        );
    }

    // ── test_manual_approval_with_null_version ────────────────────────────────

    /// A package-level approval (version IS NULL) approves every version of
    /// that package regardless of upload age.
    #[tokio::test]
    #[serial]
    async fn test_manual_approval_with_null_version() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        // Both versions are brand-new — time-based would block them.
        package_versions::insert(db, "certifi", "2024.2.2", days_ago(1))
            .await
            .expect("insert v1 failed");
        package_versions::insert(db, "certifi", "2024.6.2", days_ago(0))
            .await
            .expect("insert v2 failed");

        // Blanket (NULL-version) approval for the whole package.
        package_approvals::insert(db, "certifi", None, "bob", None)
            .await
            .expect("approval insert failed");

        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: "https://pypi.org".to_string(),
        };
        let index = make_index(&["certifi-2024.2.2.tar.gz", "certifi-2024.6.2.tar.gz"]);
        let client = reqwest::Client::new();

        let result = filter_index(index, "certifi", &config, db, &client)
            .await
            .expect("filter failed");

        assert_eq!(
            result.files.len(),
            2,
            "blanket approval should pass all versions"
        );
    }

    // ── test_multiple_files_same_version_all_blocked ──────────────────────────

    /// When a version is blocked, *all* of its distribution files (wheel,
    /// sdist, …) must be stripped together.
    #[tokio::test]
    #[serial]
    async fn test_multiple_files_same_version_all_blocked() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        package_versions::insert(db, "scipy", "1.13.0", days_ago(2))
            .await
            .expect("insert failed");

        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: "https://pypi.org".to_string(),
        };
        // Three files for the same version.
        let index = make_index(&[
            "scipy-1.13.0.tar.gz",
            "scipy-1.13.0-cp311-cp311-manylinux_2_17_x86_64.manylinux2014_x86_64.whl",
            "scipy-1.13.0-cp312-cp312-macosx_10_9_x86_64.whl",
        ]);
        let client = reqwest::Client::new();

        let result = filter_index(index, "scipy", &config, db, &client)
            .await
            .expect("filter failed");

        assert_eq!(
            result.files.len(),
            0,
            "all files for a blocked version must be stripped"
        );
    }

    // ── test_empty_index_returns_empty ────────────────────────────────────────

    /// An empty [`SimpleIndex`] must come back empty without touching the DB
    /// or upstream.
    #[tokio::test]
    #[serial]
    async fn test_empty_index_returns_empty() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let config = ProxyConfig::default();
        let index = make_index(&[]);
        let client = reqwest::Client::new();

        let result = filter_index(index, "empty-pkg", &config, db, &client)
            .await
            .expect("filter failed");

        assert!(result.files.is_empty());
    }

    // ── test_unknown_format_files_pass_through ────────────────────────────────

    /// Files whose filename doesn't match any known format (so
    /// `version_from_filename` returns `None`) must be included in the
    /// filtered result unchanged.
    #[tokio::test]
    #[serial]
    async fn test_unknown_format_files_pass_through() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let config = ProxyConfig::default();
        // ".rpm" has no version-extraction logic — it must pass through.
        let index = make_index(&["something-weird-1.0.rpm"]);
        let client = reqwest::Client::new();

        let result = filter_index(index, "weird-pkg", &config, db, &client)
            .await
            .expect("filter failed");

        assert_eq!(
            result.files.len(),
            1,
            "files with unknown formats must pass through"
        );
    }

    // ── test_upload_time_fetched_lazily ───────────────────────────────────────

    /// When a version's upload time is not in the DB, `filter_index` must call
    /// the upstream `/pypi/{package}/json` endpoint, store the result, and
    /// then evaluate the approval gate.
    ///
    /// The mock returns a time that is 10 days old, so with `delay_days = 7`
    /// the version should be approved.
    #[tokio::test]
    #[serial]
    async fn test_upload_time_fetched_lazily() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        // Nothing in the DB for this package+version.
        let mut server = mockito::Server::new_async().await;

        // The mock returns a version uploaded 10 days ago.
        let ten_days_ago = Utc::now() - chrono::Duration::days(10);
        let upload_time_str = ten_days_ago.format("%Y-%m-%dT%H:%M:%S%.6fZ").to_string();

        let body = format!(
            r#"{{
  "info": {{"name": "pillow"}},
  "releases": {{
    "10.3.0": [
      {{"upload_time_iso_8601": "{upload_time_str}"}}
    ]
  }}
}}"#
        );

        let mock = server
            .mock("GET", "/pypi/pillow/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: server.url(),
        };
        let index = make_index(&["Pillow-10.3.0.tar.gz"]);
        let client = reqwest::Client::new();

        let result = filter_index(index, "pillow", &config, db, &client)
            .await
            .expect("filter failed");

        // The mock must have been called exactly once.
        mock.assert_async().await;

        // The version should have been approved (10 days > 7-day delay).
        assert_eq!(
            result.files.len(),
            1,
            "lazily-fetched version should be approved after storing upload time"
        );

        // The upload time must now be persisted in the DB.
        let stored = package_versions::find_by_package_version(db, "pillow", "10.3.0")
            .await
            .expect("DB query failed");
        assert!(
            stored.is_some(),
            "upload time must be stored in DB after lazy fetch"
        );
    }

    // ── test_fetch_failure_does_not_block_manual_approvals ────────────────────

    /// When `fetch_upload_times` fails, versions that are already covered by a
    /// manual approval (or whose upload time is cached in the DB) must still be
    /// served.  Only the truly *unknown* versions (not in DB, not manually
    /// approved) are blocked.
    ///
    /// Before the fix, `filter_index` propagated the fetch error via `?`,
    /// which meant even blanket-approved packages would return an error when
    /// upstream was unreachable and any version was missing from the DB.
    #[tokio::test]
    #[serial]
    async fn test_fetch_failure_does_not_block_manual_approvals() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        // "1.0.0" is cached in the DB (old enough to pass time gate).
        package_versions::insert(db, "fi-fetch-fail-pkg", "1.0.0", days_ago(10))
            .await
            .expect("insert failed");

        // "2.0.0" is brand-new and NOT in the DB — normally requires a fetch.
        // Blanket approval means it should be served regardless.
        package_approvals::insert(db, "fi-fetch-fail-pkg", None, "alice", None)
            .await
            .expect("approval insert failed");

        let mut server = mockito::Server::new_async().await;
        // Upstream returns 503 for the JSON endpoint.
        let mock = server
            .mock("GET", "/pypi/fi-fetch-fail-pkg/json")
            .with_status(503)
            .with_body("Service Unavailable")
            .create_async()
            .await;

        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: server.url(),
        };
        let index = make_index(&[
            "fi-fetch-fail-pkg-1.0.0.tar.gz",
            "fi-fetch-fail-pkg-2.0.0.tar.gz",
        ]);
        let client = reqwest::Client::new();

        // Must succeed (not propagate the upstream error).
        let result = filter_index(index, "fi-fetch-fail-pkg", &config, db, &client)
            .await
            .expect("filter_index should not fail on upstream error");

        mock.assert_async().await;

        // Both files must be present: 1.0.0 via time-gate, 2.0.0 via blanket approval.
        assert_eq!(
            result.files.len(),
            2,
            "blanket-approved package must be fully served even when upstream is down"
        );
    }

    // ── test_fetch_failure_blocks_unknown_version ─────────────────────────────

    /// When the upstream fetch fails and the version is not in the DB (and has
    /// no manual approval), `filter_index` must block it — not propagate an
    /// error to the caller.
    #[tokio::test]
    #[serial]
    async fn test_fetch_failure_blocks_unknown_version() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        // "3.0.0" is NOT in the DB and has no manual approval.
        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/pypi/ghost-fi-pkg/json")
            .with_status(503)
            .with_body("Service Unavailable")
            .create_async()
            .await;

        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: server.url(),
        };
        let index = make_index(&["ghost-fi-pkg-3.0.0.tar.gz"]);
        let client = reqwest::Client::new();

        let result = filter_index(index, "ghost-fi-pkg", &config, db, &client)
            .await
            .expect("filter_index should not fail on upstream error");

        mock.assert_async().await;

        assert_eq!(
            result.files.len(),
            0,
            "version with unknown upload time and failed fetch must be blocked"
        );
    }

    // ── test_delay_days_zero_filter_index ─────────────────────────────────────

    /// With `delay_days = 0` every version whose upload time is in the DB is
    /// immediately approved, including one uploaded moments ago.
    #[tokio::test]
    #[serial]
    async fn test_delay_days_zero_filter_index() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        package_versions::insert(db, "fi-zero-pkg", "1.0.0", days_ago(0))
            .await
            .expect("insert failed");

        let config = ProxyConfig {
            delay_days: 0,
            upstream_url: "http://unused.invalid".to_string(),
        };
        let index = make_index(&["fi-zero-pkg-1.0.0.tar.gz"]);
        let client = reqwest::Client::new();

        let result = filter_index(index, "fi-zero-pkg", &config, db, &client)
            .await
            .expect("filter failed");

        assert_eq!(
            result.files.len(),
            1,
            "delay_days=0 should approve all versions with a known upload time"
        );
    }

    // ========================================================================
    // Tests for approved_versions
    // ========================================================================

    /// Helper: naive datetime  in the future (positive) or past (negative).
    fn from_now(days: i64) -> chrono::NaiveDateTime {
        (Utc::now() + chrono::Duration::days(days)).naive_utc()
    }

    // -- approved_by_time ---------------------------------------------------

    /// A version whose `uploaded_at` is older than the delay window is approved.
    #[tokio::test]
    #[serial]
    async fn av_approved_by_time() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;
        let client = reqwest::Client::new();
        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: "http://unused.invalid".to_string(),
        };

        // 10 days old -> older than 7-day delay
        package_versions::insert(db, "av-old-pkg", "1.0.0", days_ago(10))
            .await
            .expect("insert failed");

        let result = approved_versions(db, &client, &config, "av-old-pkg", &["1.0.0"])
            .await
            .expect("filter failed");

        assert_eq!(result, vec!["1.0.0"]);
    }

    // -- not_approved_within_delay ------------------------------------------

    /// A version uploaded within the delay window is NOT approved by time alone.
    #[tokio::test]
    #[serial]
    async fn av_not_approved_within_delay() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;
        let client = reqwest::Client::new();
        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: "http://unused.invalid".to_string(),
        };

        // Only 2 days old -> within 7-day delay
        package_versions::insert(db, "av-new-pkg", "2.0.0", from_now(-2))
            .await
            .expect("insert failed");

        let result = approved_versions(db, &client, &config, "av-new-pkg", &["2.0.0"])
            .await
            .expect("filter failed");

        assert!(result.is_empty(), "recent version should not be approved");
    }

    // -- manual_version_approval --------------------------------------------

    /// A version-specific manual approval overrides the delay window.
    #[tokio::test]
    #[serial]
    async fn av_manual_version_approval() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;
        let client = reqwest::Client::new();
        let config = ProxyConfig {
            delay_days: 30,
            upstream_url: "http://unused.invalid".to_string(),
        };

        // 1 day old -> would be blocked by 30-day delay
        package_versions::insert(db, "av-manual-pkg", "3.0.0", from_now(-1))
            .await
            .expect("insert failed");
        package_approvals::insert(db, "av-manual-pkg", Some("3.0.0"), "alice", None)
            .await
            .expect("approval insert failed");

        let result = approved_versions(db, &client, &config, "av-manual-pkg", &["3.0.0"])
            .await
            .expect("filter failed");

        assert_eq!(result, vec!["3.0.0"]);
    }

    // -- package_level_approval ---------------------------------------------

    /// A package-level approval (version IS NULL) approves all versions.
    #[tokio::test]
    #[serial]
    async fn av_package_level_approval() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;
        let client = reqwest::Client::new();
        let config = ProxyConfig {
            delay_days: 30,
            upstream_url: "http://unused.invalid".to_string(),
        };

        // Both recent versions would be blocked by 30-day delay
        package_versions::insert(db, "av-blanket-pkg", "1.0.0", from_now(-1))
            .await
            .expect("insert v1 failed");
        package_versions::insert(db, "av-blanket-pkg", "1.1.0", from_now(-1))
            .await
            .expect("insert v2 failed");
        // Blanket approval (version IS NULL)
        package_approvals::insert(db, "av-blanket-pkg", None, "bob", None)
            .await
            .expect("approval insert failed");

        let result = approved_versions(db, &client, &config, "av-blanket-pkg", &["1.0.0", "1.1.0"])
            .await
            .expect("filter failed");

        assert_eq!(result.len(), 2, "both versions should be approved");
        assert!(result.contains(&"1.0.0".to_owned()));
        assert!(result.contains(&"1.1.0".to_owned()));
    }

    // -- mixed_versions -----------------------------------------------------

    /// Mixed bag: only the approved subset is returned.
    #[tokio::test]
    #[serial]
    async fn av_mixed_versions() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;
        let client = reqwest::Client::new();
        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: "http://unused.invalid".to_string(),
        };

        // old: 10 days -> approved by time
        package_versions::insert(db, "av-mix-pkg", "1.0.0", days_ago(10))
            .await
            .expect("insert v1 failed");
        // recent: 1 day -> blocked
        package_versions::insert(db, "av-mix-pkg", "1.1.0", from_now(-1))
            .await
            .expect("insert v2 failed");
        // recent + manual approval -> approved
        package_versions::insert(db, "av-mix-pkg", "1.2.0", from_now(-1))
            .await
            .expect("insert v3 failed");
        package_approvals::insert(db, "av-mix-pkg", Some("1.2.0"), "carol", None)
            .await
            .expect("approval insert failed");

        let result = approved_versions(
            db,
            &client,
            &config,
            "av-mix-pkg",
            &["1.0.0", "1.1.0", "1.2.0"],
        )
        .await
        .expect("filter failed");

        assert_eq!(result.len(), 2);
        assert!(result.contains(&"1.0.0".to_owned()));
        assert!(!result.contains(&"1.1.0".to_owned()));
        assert!(result.contains(&"1.2.0".to_owned()));
    }

    // -- lazy_fetch_unknown_version -----------------------------------------

    /// A version not in the DB is resolved lazily via the mocked HTTP endpoint.
    #[tokio::test]
    #[serial]
    async fn av_lazy_fetch_unknown_version() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;
        let client = reqwest::Client::new();

        let old_dt = (Utc::now() - chrono::Duration::days(10))
            .format("%Y-%m-%dT%H:%M:%S%.6fZ")
            .to_string();

        let mut server = mockito::Server::new_async().await;
        let body = format!(
            r#"{{"info":{{"name":"lazyavpkg"}},"releases":{{"5.0.0":[{{"upload_time_iso_8601":"{old_dt}"}}]}}}}"#
        );
        let mock = server
            .mock("GET", "/pypi/lazyavpkg/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(&body)
            .create_async()
            .await;

        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: server.url(),
        };

        // "5.0.0" is NOT in the DB
        let result = approved_versions(db, &client, &config, "lazyavpkg", &["5.0.0"])
            .await
            .expect("filter failed");

        mock.assert_async().await;
        assert_eq!(
            result,
            vec!["5.0.0"],
            "10-day-old version should be approved"
        );

        // Verify persistence
        let row = package_versions::find_by_package_version(db, "lazyavpkg", "5.0.0")
            .await
            .expect("query failed");
        assert!(row.is_some(), "version should have been persisted to DB");
    }

    // -- fetch_failure_treats_unknown_as_not_approved -----------------------

    /// When `fetch_upload_times` fails, unknown versions are not approved.
    #[tokio::test]
    #[serial]
    async fn av_fetch_failure_not_approved() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;
        let client = reqwest::Client::new();

        let mut server = mockito::Server::new_async().await;
        let mock = server
            .mock("GET", "/pypi/ghostavpkg/json")
            .with_status(404)
            .with_body("Not Found")
            .create_async()
            .await;

        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: server.url(),
        };

        // "9.9.9" not in DB, upstream returns 404
        let result = approved_versions(db, &client, &config, "ghostavpkg", &["9.9.9"])
            .await
            .expect("filter failed");

        mock.assert_async().await;
        assert!(
            result.is_empty(),
            "unknown version with fetch failure should not be approved"
        );
    }

    // -- delay_days_zero ----------------------------------------------------

    /// With `delay_days` = 0, all versions with a known upload time are approved.
    #[tokio::test]
    #[serial]
    async fn av_delay_days_zero() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;
        let client = reqwest::Client::new();
        let config = ProxyConfig {
            delay_days: 0,
            upstream_url: "http://unused.invalid".to_string(),
        };

        // Uploaded a few seconds ago (days_ago(0))
        package_versions::insert(db, "av-zero-pkg", "0.1.0", days_ago(0))
            .await
            .expect("insert failed");

        let result = approved_versions(db, &client, &config, "av-zero-pkg", &["0.1.0"])
            .await
            .expect("filter failed");

        assert_eq!(result, vec!["0.1.0"]);
    }

    // -- empty_version_list -------------------------------------------------

    /// An empty version list returns an empty result immediately.
    #[tokio::test]
    #[serial]
    async fn av_empty_version_list() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;
        let client = reqwest::Client::new();
        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: "http://unused.invalid".to_string(),
        };

        let result = approved_versions(db, &client, &config, "anyavpkg", &[])
            .await
            .expect("filter failed");

        assert!(result.is_empty());
    }

    // ── db_error_paths ────────────────────────────────────────────────────────
    //
    // The helpers below connect to a fresh in-memory SQLite database that has
    // *no* schema.  Every call to SeaORM will return "no such table: …",
    // which is a genuine DbErr — enough to exercise the `?` error branches
    // without needing the sea-orm `mock` feature (which is incompatible with
    // loco-rs because it removes Clone from DatabaseConnection).

    async fn bare_db() -> sea_orm::DatabaseConnection {
        sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("failed to open in-memory SQLite")
    }

    /// `filter_index` propagates a DB error from `find_by_package_version`
    /// (exercises the `?` error branch on line 78).
    #[tokio::test]
    async fn fi_db_error_on_find_by_package_version() {
        let db = bare_db().await;
        let client = reqwest::Client::new();
        let config = ProxyConfig::default();
        let index = make_index(&["requests-2.32.0.tar.gz"]);

        let result = filter_index(index, "requests", &config, &db, &client).await;
        assert!(
            result.is_err(),
            "DB error from find_by_package_version must propagate"
        );
    }

    /// `approved_versions` propagates a DB error from `find_by_package_version`
    /// (exercises the `?` error branch on line 197).
    #[tokio::test]
    async fn av_db_error_on_find_by_package_version() {
        let db = bare_db().await;
        let client = reqwest::Client::new();
        let config = ProxyConfig::default();

        let result = approved_versions(&db, &client, &config, "mypkg", &["1.0.0"]).await;
        assert!(
            result.is_err(),
            "DB error from find_by_package_version must propagate"
        );
    }

    /// Create a bare `SQLite` DB with only the `package_versions` table and one
    /// row, so `find_by_package_version` succeeds but `find_by_package`
    /// (`package_approvals`) fails with "no such table".
    async fn db_with_versions_only() -> sea_orm::DatabaseConnection {
        use sea_orm::ConnectionTrait;
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("failed to open in-memory SQLite");
        db.execute_unprepared(
            "CREATE TABLE package_versions (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                package TEXT NOT NULL,
                version TEXT NOT NULL,
                uploaded_at DATETIME NOT NULL,
                created_at DATETIME NOT NULL,
                UNIQUE(package, version)
            )",
        )
        .await
        .expect("create table failed");
        db
    }

    /// `filter_index` propagates a DB error from `find_by_package`
    /// (exercises the `?` error branch on line 118).
    ///
    /// `find_by_package_version` must return `None` (no row), so the version
    /// goes into `missing_versions` and an upstream fetch is attempted.
    /// We make the upstream 503 so the fetch error is swallowed (warn only).
    /// Then `find_by_package` is called — but `package_approvals` doesn't
    /// exist in the bare DB, so it returns a `DbErr`.
    #[tokio::test]
    async fn fi_db_error_on_find_by_package() {
        // DB has package_versions but NOT package_approvals.
        let db = db_with_versions_only().await;
        let client = reqwest::Client::new();

        // Upstream that returns 503 — fetch_upload_times will fail gracefully.
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/pypi/mypkg/json")
            .with_status(503)
            .with_body("Service Unavailable")
            .create_async()
            .await;

        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: server.url(),
        };
        let index = make_index(&["mypkg-1.0.0.tar.gz"]);

        let result = filter_index(index, "mypkg", &config, &db, &client).await;
        assert!(
            result.is_err(),
            "DB error from find_by_package must propagate"
        );
    }

    /// `approved_versions` propagates a DB error from `find_by_package`
    /// (exercises the `?` error branch on line 232).
    #[tokio::test]
    async fn av_db_error_on_find_by_package() {
        // DB has package_versions but NOT package_approvals.
        let db = db_with_versions_only().await;
        let client = reqwest::Client::new();

        // Upstream that returns 503 — fetch_upload_times will fail gracefully.
        let mut server = mockito::Server::new_async().await;
        let _mock = server
            .mock("GET", "/pypi/mypkg2/json")
            .with_status(503)
            .with_body("Service Unavailable")
            .create_async()
            .await;

        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: server.url(),
        };

        let result = approved_versions(&db, &client, &config, "mypkg2", &["1.0.0"]).await;
        assert!(
            result.is_err(),
            "DB error from find_by_package must propagate"
        );
    }

    /// Exercises line 217 (the `None` arm of `if let Some(&remote_dt)`):
    /// a version is missing from the DB, the upstream fetch succeeds but does
    /// NOT include that version in its response, so `remote_times.get(ver)`
    /// returns `None` and the version stays absent from `upload_times`.
    #[tokio::test]
    #[serial]
    async fn av_version_missing_from_upstream_response() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;
        let client = reqwest::Client::new();

        let mut server = mockito::Server::new_async().await;
        // Upstream returns 200 but with a DIFFERENT version than what we asked for.
        let body = r#"{
  "info": {"name": "orphanpkg"},
  "releases": {
    "99.0.0": [{"upload_time_iso_8601": "2020-01-01T00:00:00.000000Z"}]
  }
}"#;
        let mock = server
            .mock("GET", "/pypi/orphanpkg/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: server.url(),
        };

        // "1.0.0" is NOT in the DB and NOT returned by upstream.
        let result = approved_versions(db, &client, &config, "orphanpkg", &["1.0.0"])
            .await
            .expect("filter failed");

        mock.assert_async().await;
        // "1.0.0" remains unknown → not approved.
        assert!(
            result.is_empty(),
            "version absent from upstream response should not be approved"
        );
    }

    /// `approved_versions` propagates a DB error — exercises the `?` error
    /// branch on line 197 (`find_by_package_version`) when the database has no
    /// schema (bare in-memory `SQLite`).  This also acts as a regression guard
    /// for the error-propagation path through `approved_versions`.
    #[tokio::test]
    async fn av_db_error_on_find_by_package_bare() {
        let db = bare_db().await;
        let client = reqwest::Client::new();
        let config = ProxyConfig::default();

        let result = approved_versions(&db, &client, &config, "mypkg2", &["1.0.0"]).await;
        assert!(
            result.is_err(),
            "DB error must propagate from approved_versions"
        );
    }
}
