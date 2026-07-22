//! Approval-filter logic for the simple index.
//!
//! Given a [`SimpleIndex`] fetched from upstream, [`filter_index`] strips
//! out any files whose version has not yet cleared the approval gate.
//!
//! A version is **approved** when *either* of the following holds:
//!
//! 1. `uploaded_at + delay_days <= now` (time-based quarantine), **or**
//! 2. An exact row exists in `package_approvals` where `package = X` **and**
//!    `version = V`.
//!
//! There is no package-wide (blanket) approval — every approval row names a
//! specific version.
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
    let unique_versions: Vec<String> = unique_versions.into_iter().collect();

    // 2. Resolve approval for every unique version in one shared pass (batch
    //    DB round-trips + at most one upstream fetch).
    let version_approved =
        resolve_approved(db, pypi_client, config, package, &unique_versions).await?;

    // 3. Build filtered index — keep files whose version is approved or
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
// resolve_approved — shared approval-decision pipeline
// ---------------------------------------------------------------------------

/// Resolve the approval decision for every version in `versions`, for
/// `package`, in one pass.  This is the single implementation of the approval
/// pipeline shared by [`filter_index`] and [`approved_versions`] so the two
/// can never drift.
///
/// Pipeline:
///
/// 1. Batch-resolve cached upload times from `package_versions` (one query
///    for every unique version).
/// 2. For versions still missing an upload time, perform **one** upstream
///    fetch of the package's full release history. Only the versions that
///    were actually missing from the DB are inserted (avoids re-inserting
///    already-cached versions and avoids writing unrelated release history);
///    the in-memory upload-time map is populated from the *entire* fetched
///    result (so a version fetched incidentally, but not requested, is
///    simply ignored later; a version we *did* ask about but that came back
///    with a fresher timestamp than a stale cache entry is still resolved
///    correctly). If the fetch fails, the error is logged (not propagated)
///    and any version still missing an upload time stays **not approved**
///    (safe default).
/// 3. Batch-load manual approvals from `package_approvals` (one query for
///    every unique version). Approvals are exact-version only — there is no
///    package-wide (blanket) approval.
/// 4. A version is approved iff it has a manual approval row, **or** its
///    upload time is old enough to have cleared `config.delay_days`.
// Concrete `HashMap<_, _>` return type mirrors the model-layer batch helpers
// (`find_upload_times`, `find_approved`); genericizing over the hasher would
// add noise for no benefit here.
#[allow(clippy::implicit_hasher)]
async fn resolve_approved(
    db: &DatabaseConnection,
    client: &reqwest::Client,
    config: &ProxyConfig,
    package: &str,
    versions: &[String],
) -> Result<HashMap<String, bool>, FilterError> {
    if versions.is_empty() {
        return Ok(HashMap::new());
    }

    // Dedupe so the DB round-trips and upstream fetch decision operate on the
    // minimal unique set, regardless of duplicates in the caller's slice.
    let unique_set: HashSet<String> = versions.iter().cloned().collect();
    let unique_versions: Vec<String> = unique_set.into_iter().collect();

    // 1. Batch-resolve upload times already cached in the DB.
    let mut upload_times =
        package_versions::find_upload_times(db, package, &unique_versions).await?;

    // 2. Determine which versions are still missing an upload time and, if
    //    any, do a single upstream fetch for the whole package.
    let missing: HashSet<&str> = unique_versions
        .iter()
        .filter(|v| !upload_times.contains_key(v.as_str()))
        .map(String::as_str)
        .collect();

    if !missing.is_empty() {
        match pypi::fetch_upload_times(client, &config.upstream_url, package).await {
            Ok(fetched) => {
                for (version, dt) in &fetched {
                    let naive = dt.naive_utc();
                    // Populate the in-memory map from the full fetched result.
                    upload_times.insert(version.clone(), naive);
                    // Only persist versions that were actually missing from
                    // the DB — do not re-insert (or write unrelated) history.
                    if missing.contains(version.as_str()) {
                        // Best-effort persist; ignore unique-constraint races.
                        let _ = package_versions::insert(db, package, version, naive).await;
                    }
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

    // 3. Batch-load manual approvals for this package (one query).
    let approved_set = package_approvals::find_approved(db, package, &unique_versions).await?;

    // 4. Apply the approval rules.
    let now = Utc::now().naive_utc();
    let delay = chrono::Duration::days(i64::from(config.delay_days));

    let mut result = HashMap::with_capacity(versions.len());
    for version in versions {
        let approved = approved_set.contains(version)
            || upload_times
                .get(version)
                .is_some_and(|&uploaded_at| uploaded_at + delay <= now);
        result.insert(version.clone(), approved);
    }

    Ok(result)
}

// ---------------------------------------------------------------------------
// approved_versions
// ---------------------------------------------------------------------------

/// Return the subset of `versions` that are approved for `package`.
///
/// A version is approved when *either* of the following holds:
///
/// 1. Its `uploaded_at` is older than `now - config.delay_days`.
/// 2. An exact row exists in `package_approvals` where `package = package`
///    AND `version = version`.
///
/// There is no package-wide (blanket) approval — every approval row names a
/// specific version.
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
    let owned_versions: Vec<String> = versions.iter().map(|v| (*v).to_owned()).collect();
    let approved = resolve_approved(db, client, config, package, &owned_versions).await?;

    Ok(versions
        .iter()
        .filter(|&&ver| *approved.get(ver).unwrap_or(&false))
        .map(|&ver| ver.to_owned())
        .collect())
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
                    hashes: std::collections::HashMap::new(),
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
        package_approvals::insert(db, "numpy", "1.26.0", "alice", None)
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

    // ── test_manual_approval_does_not_apply_to_other_versions ─────────────────

    /// A manual approval for one specific version must NOT approve a
    /// different version of the same package — there is no package-wide
    /// (blanket) approval.
    #[tokio::test]
    #[serial]
    async fn test_manual_approval_does_not_apply_to_other_versions() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        // Both versions are brand-new — time-based would block them.
        package_versions::insert(db, "certifi", "2024.2.2", days_ago(1))
            .await
            .expect("insert v1 failed");
        package_versions::insert(db, "certifi", "2024.6.2", days_ago(0))
            .await
            .expect("insert v2 failed");

        // Approval for only one exact version.
        package_approvals::insert(db, "certifi", "2024.2.2", "bob", None)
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
            1,
            "only the exactly-approved version should pass; the other stays blocked"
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
    /// which meant even manually-approved packages would return an error when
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
        // An exact-version approval means it should be served regardless.
        package_approvals::insert(db, "fi-fetch-fail-pkg", "2.0.0", "alice", None)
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

        // Both files must be present: 1.0.0 via time-gate, 2.0.0 via exact-version approval.
        assert_eq!(
            result.files.len(),
            2,
            "manually-approved version must be served even when upstream is down"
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

    // ── test_lazy_fetch_only_inserts_missing_versions (D2) ────────────────────

    /// When some requested versions are already cached and others are
    /// missing, the single upstream fetch (triggered by the missing ones)
    /// must only *insert* rows for the versions that were actually missing
    /// from the DB — not for the one that was already cached — even though
    /// the upstream response contains the package's full release history
    /// (which incidentally includes the already-cached version too). The
    /// in-memory approval decision is still based on the *full* fetched
    /// result, so a stale cache entry is naturally refreshed for the current
    /// request without a redundant DB write.
    #[tokio::test]
    #[serial]
    async fn test_lazy_fetch_only_inserts_missing_versions() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        // "1.0.0" is cached as uploaded 20 days ago (approved under a 7-day delay).
        let original_cached = days_ago(20);
        package_versions::insert(db, "d2-pkg", "1.0.0", original_cached)
            .await
            .expect("seed cached version failed");

        // "2.0.0" is NOT cached — this triggers the upstream fetch.
        let mut server = mockito::Server::new_async().await;
        // Upstream's full release history reports BOTH versions: "1.0.0" with
        // a *fresh* (1-day-old) timestamp that would flip its approval, and
        // "2.0.0" with a 10-day-old timestamp (old enough to clear a 7-day delay).
        let one_day_ago = (Utc::now() - chrono::Duration::days(1))
            .format("%Y-%m-%dT%H:%M:%S%.6fZ")
            .to_string();
        let ten_days_ago = (Utc::now() - chrono::Duration::days(10))
            .format("%Y-%m-%dT%H:%M:%S%.6fZ")
            .to_string();
        let body = format!(
            r#"{{
  "info": {{"name": "d2-pkg"}},
  "releases": {{
    "1.0.0": [{{"upload_time_iso_8601": "{one_day_ago}"}}],
    "2.0.0": [{{"upload_time_iso_8601": "{ten_days_ago}"}}]
  }}
}}"#
        );
        let mock = server
            .mock("GET", "/pypi/d2-pkg/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: server.url(),
        };
        let index = make_index(&["d2-pkg-1.0.0.tar.gz", "d2-pkg-2.0.0.tar.gz"]);
        let client = reqwest::Client::new();

        let result = filter_index(index, "d2-pkg", &config, db, &client)
            .await
            .expect("filter failed");

        mock.assert_async().await;

        // "1.0.0"'s in-memory approval now reflects the *fresh* fetched
        // timestamp (1 day old), so it is blocked despite the stale 20-day-old
        // cache entry; "2.0.0" is approved via the newly fetched, 10-day-old
        // timestamp.
        assert_eq!(
            result.files.len(),
            1,
            "only the truly-old version (2.0.0) should be approved"
        );
        assert!(result.files[0].filename.contains("2.0.0"));

        // The DB row for the already-cached "1.0.0" must remain untouched —
        // the fetch must not have (re-)inserted it. Compare with a tolerance
        // rather than exact equality to avoid depending on sub-second
        // round-trip precision through SQLite storage.
        let row = package_versions::find_by_package_version(db, "d2-pkg", "1.0.0")
            .await
            .expect("query failed")
            .expect("row must still exist");
        let drift = (row.uploaded_at - original_cached).num_seconds().abs();
        assert!(
            drift < 5,
            "cached version's DB row must not be re-inserted/overwritten \
             (drift: {drift}s, stored: {:?}, original: {original_cached:?})",
            row.uploaded_at
        );

        // The truly-missing "2.0.0" must now be persisted with the fetched value.
        let new_row = package_versions::find_by_package_version(db, "d2-pkg", "2.0.0")
            .await
            .expect("query failed");
        assert!(
            new_row.is_some(),
            "missing version must be persisted after the lazy fetch"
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
        package_approvals::insert(db, "av-manual-pkg", "3.0.0", "alice", None)
            .await
            .expect("approval insert failed");

        let result = approved_versions(db, &client, &config, "av-manual-pkg", &["3.0.0"])
            .await
            .expect("filter failed");

        assert_eq!(result, vec!["3.0.0"]);
    }

    // -- approval_is_version_specific_only -----------------------------------

    /// An approval for one version does NOT approve a different version of
    /// the same package — there is no package-wide (blanket) approval.
    #[tokio::test]
    #[serial]
    async fn av_approval_is_version_specific_only() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;
        let client = reqwest::Client::new();
        let config = ProxyConfig {
            delay_days: 30,
            upstream_url: "http://unused.invalid".to_string(),
        };

        // Both recent versions would be blocked by 30-day delay
        package_versions::insert(db, "av-specific-pkg", "1.0.0", from_now(-1))
            .await
            .expect("insert v1 failed");
        package_versions::insert(db, "av-specific-pkg", "1.1.0", from_now(-1))
            .await
            .expect("insert v2 failed");
        // Approval for only "1.0.0" — must not cover "1.1.0".
        package_approvals::insert(db, "av-specific-pkg", "1.0.0", "bob", None)
            .await
            .expect("approval insert failed");

        let result =
            approved_versions(db, &client, &config, "av-specific-pkg", &["1.0.0", "1.1.0"])
                .await
                .expect("filter failed");

        assert_eq!(
            result,
            vec!["1.0.0"],
            "only the exactly-approved version should be approved"
        );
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
        package_approvals::insert(db, "av-mix-pkg", "1.2.0", "carol", None)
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

    // -- lazy_fetch_only_inserts_missing_versions (D2, shared-helper coverage) --

    /// Mirrors `test_lazy_fetch_only_inserts_missing_versions` for the
    /// `approved_versions` entry point, confirming the shared `resolve_approved`
    /// helper behaves identically for both callers: a cached version's DB row
    /// is left untouched by the upstream fetch (only the truly-missing version
    /// is inserted), while the in-memory approval decision for *all* requested
    /// versions is based on the full fetched release history.
    #[tokio::test]
    #[serial]
    async fn av_lazy_fetch_only_inserts_missing_versions() {
        let boot = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;
        let client = reqwest::Client::new();

        let original_cached = days_ago(20);
        package_versions::insert(db, "av-d2-pkg", "1.0.0", original_cached)
            .await
            .expect("seed cached version failed");

        let mut server = mockito::Server::new_async().await;
        let one_day_ago = (Utc::now() - chrono::Duration::days(1))
            .format("%Y-%m-%dT%H:%M:%S%.6fZ")
            .to_string();
        let ten_days_ago = (Utc::now() - chrono::Duration::days(10))
            .format("%Y-%m-%dT%H:%M:%S%.6fZ")
            .to_string();
        let body = format!(
            r#"{{
  "info": {{"name": "av-d2-pkg"}},
  "releases": {{
    "1.0.0": [{{"upload_time_iso_8601": "{one_day_ago}"}}],
    "2.0.0": [{{"upload_time_iso_8601": "{ten_days_ago}"}}]
  }}
}}"#
        );
        let mock = server
            .mock("GET", "/pypi/av-d2-pkg/json")
            .with_status(200)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await;

        let config = ProxyConfig {
            delay_days: 7,
            upstream_url: server.url(),
        };

        let result = approved_versions(db, &client, &config, "av-d2-pkg", &["1.0.0", "2.0.0"])
            .await
            .expect("filter failed");

        mock.assert_async().await;

        assert_eq!(
            result,
            vec!["2.0.0"],
            "only the truly-old version should be approved; the stale cache \
             entry is superseded by the fresh fetched timestamp"
        );

        let row = package_versions::find_by_package_version(db, "av-d2-pkg", "1.0.0")
            .await
            .expect("query failed")
            .expect("row must still exist");
        // Tolerance-based comparison to avoid depending on sub-second
        // round-trip precision through SQLite storage.
        let drift = (row.uploaded_at - original_cached).num_seconds().abs();
        assert!(
            drift < 5,
            "cached version's DB row must not be re-inserted/overwritten \
             (drift: {drift}s, stored: {:?}, original: {original_cached:?})",
            row.uploaded_at
        );

        let new_row = package_versions::find_by_package_version(db, "av-d2-pkg", "2.0.0")
            .await
            .expect("query failed");
        assert!(
            new_row.is_some(),
            "missing version must be persisted after the lazy fetch"
        );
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

    /// `filter_index` propagates a DB error from the batch
    /// `package_versions::find_upload_times` call inside `resolve_approved`.
    #[tokio::test]
    async fn fi_db_error_on_find_by_package_version() {
        let db = bare_db().await;
        let client = reqwest::Client::new();
        let config = ProxyConfig::default();
        let index = make_index(&["requests-2.32.0.tar.gz"]);

        let result = filter_index(index, "requests", &config, &db, &client).await;
        assert!(
            result.is_err(),
            "DB error from find_upload_times must propagate"
        );
    }

    /// `approved_versions` propagates a DB error from the batch
    /// `package_versions::find_upload_times` call inside `resolve_approved`.
    #[tokio::test]
    async fn av_db_error_on_find_by_package_version() {
        let db = bare_db().await;
        let client = reqwest::Client::new();
        let config = ProxyConfig::default();

        let result = approved_versions(&db, &client, &config, "mypkg", &["1.0.0"]).await;
        assert!(
            result.is_err(),
            "DB error from find_upload_times must propagate"
        );
    }

    /// Create a bare `SQLite` DB with only the `package_versions` table and one
    /// row, so `find_upload_times` succeeds but `find_approved`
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

    /// `filter_index` propagates a DB error from `find_approved` inside
    /// `resolve_approved`.
    ///
    /// `find_upload_times` returns an empty map (no row), so the version goes
    /// into `missing` and an upstream fetch is attempted. We make the
    /// upstream 503 so the fetch error is swallowed (warn only). Then
    /// `find_approved` is called — but `package_approvals` doesn't exist in
    /// the bare DB, so it returns a `DbErr`.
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
            "DB error from find_approved must propagate"
        );
    }

    /// `approved_versions` propagates a DB error from `find_approved` inside
    /// `resolve_approved`.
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
            "DB error from find_approved must propagate"
        );
    }

    /// A version is missing from the DB, the upstream fetch succeeds but the
    /// fetched release history does NOT include that version, so it stays
    /// absent from `upload_times` in `resolve_approved` and the version is
    /// not approved.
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

    /// `approved_versions` propagates a DB error from `find_upload_times`
    /// when the database has no schema (bare in-memory `SQLite`). This also
    /// acts as a regression guard for the error-propagation path through
    /// `approved_versions`.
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
