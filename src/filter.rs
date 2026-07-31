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

/// Bundled filter parameters for the approval pipeline. Shared by the public
/// entry points ([`filter_index`], [`approved_versions`]) and the internal
/// [`resolve_approved`] pipeline, so no per-layer re-bundling is needed.
#[derive(Debug, Clone, Copy)]
pub struct FilterEnv<'a> {
    pub db: &'a DatabaseConnection,
    pub pypi_client: &'a reqwest::Client,
    pub config: &'a ProxyConfig,
    pub package: &'a str,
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
///
/// # Errors
///
/// Returns [`FilterError::Database`] if any DB query used to resolve cached
/// upload times or manual approvals fails. The lazy upstream upload-time fetch
/// failing does **not** error (it is logged and treated as "not approved").
pub async fn filter_index(
    env: FilterEnv<'_>,
    index: SimpleIndex,
) -> Result<SimpleIndex, FilterError> {
    if index.files.is_empty() {
        return Ok(index);
    }

    let mut unique_versions: HashSet<String> = HashSet::new();
    for file in &index.files {
        if let Some(v) = SimpleIndex::version_from_filename(&file.filename) {
            unique_versions.insert(v);
        }
    }
    let unique_versions: Vec<String> = unique_versions.into_iter().collect();

    let version_approved = resolve_approved(env, &unique_versions).await?;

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
async fn resolve_approved(
    env: FilterEnv<'_>,
    versions: &[String],
) -> Result<HashMap<String, bool>, FilterError> {
    if versions.is_empty() {
        return Ok(HashMap::new());
    }

    let unique_set: HashSet<String> = versions.iter().cloned().collect();
    let unique_versions: Vec<String> = unique_set.into_iter().collect();

    let mut upload_times =
        package_versions::find_upload_times(env.db, env.package, &unique_versions).await?;

    let missing: HashSet<&str> = unique_versions
        .iter()
        .filter(|v| !upload_times.contains_key(v.as_str()))
        .map(String::as_str)
        .collect();

    if !missing.is_empty() {
        fetch_and_persist_missing(env, &mut upload_times, &missing).await;
    }

    let approved_set =
        package_approvals::find_approved(env.db, env.package, &unique_versions).await?;

    let now = Utc::now().naive_utc();
    let delay = chrono::Duration::days(i64::from(env.config.delay_days));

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

async fn fetch_and_persist_missing(
    env: FilterEnv<'_>,
    upload_times: &mut HashMap<String, chrono::NaiveDateTime>,
    missing: &HashSet<&str>,
) {
    let target = pypi::UpstreamRef {
        base_url: &env.config.upstream_url,
        package: env.package,
    };
    match pypi::fetch_upload_times(env.pypi_client, &target).await {
        Ok(fetched) => {
            for (version, dt) in &fetched {
                let naive = dt.naive_utc();
                upload_times.insert(version.clone(), naive);
                if missing.contains(version.as_str()) {
                    let _ = package_versions::insert(env.db, env.package, version, naive).await;
                }
            }
        }
        Err(err) => {
            tracing::warn!(
                package = env.package,
                error = %err,
                "fetch_upload_times failed; unknown versions treated as not approved"
            );
        }
    }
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
///
/// # Errors
///
/// Returns [`FilterError::Database`] if any DB query used to resolve cached
/// upload times or manual approvals fails. The lazy upstream upload-time fetch
/// failing does **not** error (it is logged and treated as "not approved").
pub async fn approved_versions(
    env: FilterEnv<'_>,
    versions: &[&str],
) -> Result<Vec<String>, FilterError> {
    let owned_versions: Vec<String> = versions.iter().map(|v| (*v).to_owned()).collect();
    let approved = resolve_approved(env, &owned_versions).await?;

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
mod tests {
    use super::*;
    use crate::{
        app::App,
        models::{package_approvals, package_versions},
        pypi::PackageFile,
    };
    use loco_rs::testing::prelude::boot_test;
    use serial_test::serial;

    // ── table-driven case row types ───────────────────────────────────────────

    /// `(package, delay_days, versions, approvals, files, expected_count)`.
    type FilterDbCase = (
        &'static str,
        u32,
        &'static [(&'static str, i64)],
        &'static [&'static str],
        &'static [&'static str],
        usize,
    );

    /// `(package, delay_days, versions, approvals, query, expected)`.
    type ApprovedDbCase = (
        &'static str,
        u32,
        &'static [(&'static str, i64)],
        &'static [&'static str],
        &'static [&'static str],
        &'static [&'static str],
    );

    /// `(package, http_status, releases, files, expected_count, persist)`.
    type FilterFetchCase = (
        &'static str,
        usize,
        &'static [(&'static str, i64)],
        &'static [&'static str],
        usize,
        Option<&'static str>,
    );

    /// `(package, http_status, releases, query, expected, persist)`.
    type ApprovedFetchCase = (
        &'static str,
        usize,
        &'static [(&'static str, i64)],
        &'static [&'static str],
        &'static [&'static str],
        Option<&'static str>,
    );

    // ── shared fixture ────────────────────────────────────────────────────────
    //
    // Every test threads its DB + HTTP client + package through `Fixture`, and
    // all the helpers below either build one, read from one, or act on one, so
    // the whole test module forms a single cohesive unit rather than a scatter
    // of functions poking at unrelated data.

    /// The bundle of state each test case operates on.
    struct Fixture {
        db: DatabaseConnection,
        client: reqwest::Client,
        config: ProxyConfig,
        package: &'static str,
    }

    /// Boot the full app (shared `SQLite` file, migrations applied) and bundle it
    /// with a fresh client, the given delay, upstream URL, and package.
    async fn booted(delay_days: u32, upstream_url: &str, package: &'static str) -> Fixture {
        let boot = boot_test::<App>().await.expect("boot failed");
        Fixture {
            db: boot.app_context.db,
            client: reqwest::Client::new(),
            config: ProxyConfig {
                delay_days,
                upstream_url: upstream_url.to_string(),
            },
            package,
        }
    }

    /// Wrap an already-open DB (e.g. a bare/partial in-memory one) in a
    /// `Fixture`, for the DB-error propagation paths.
    fn wrap(db: DatabaseConnection, upstream_url: &str, package: &'static str) -> Fixture {
        Fixture {
            db,
            client: reqwest::Client::new(),
            config: ProxyConfig {
                delay_days: 7,
                upstream_url: upstream_url.to_string(),
            },
            package,
        }
    }

    impl Fixture {
        /// The `FilterEnv` view onto this fixture.
        fn env(&self) -> FilterEnv<'_> {
            FilterEnv {
                db: &self.db,
                pypi_client: &self.client,
                config: &self.config,
                package: self.package,
            }
        }

        /// Seed version rows (`(version, days_ago)`) and exact approvals.
        async fn seed(&self, versions: &[(&str, i64)], approvals: &[&str]) {
            for &(version, days) in versions {
                package_versions::insert(&self.db, self.package, version, days_past(days))
                    .await
                    .expect("insert failed");
            }
            for &version in approvals {
                package_approvals::insert(
                    &self.db,
                    package_approvals::NewApproval {
                        package: self.package,
                        version,
                        approved_by: "tester",
                        note: None,
                    },
                )
                .await
                .expect("approval failed");
            }
        }

        /// Cache a single version at a specific upload time.
        async fn cache(&self, version: &str, uploaded_at: chrono::NaiveDateTime) {
            package_versions::insert(&self.db, self.package, version, uploaded_at)
                .await
                .expect("seed cached version failed");
        }

        /// Run `filter_index`, unwrapping the happy path.
        async fn filter(&self, files: &[&str]) -> SimpleIndex {
            filter_index(self.env(), make_index(files))
                .await
                .expect("filter failed")
        }

        /// Run `approved_versions`, unwrapping the happy path.
        async fn approved(&self, query: &[&str]) -> Vec<String> {
            approved_versions(self.env(), query)
                .await
                .expect("filter failed")
        }

        /// Assert whether `version` is cached in `package_versions`.
        async fn assert_cached(&self, version: &str, expected: bool) {
            let stored = package_versions::find_by_package_version(&self.db, self.package, version)
                .await
                .expect("DB query failed");
            assert_eq!(
                stored.is_some(),
                expected,
                "[{}] version {version} cache presence mismatch",
                self.package
            );
        }

        /// Return the stored `uploaded_at` for a cached version (must exist).
        async fn cached_uploaded_at(&self, version: &str) -> chrono::NaiveDateTime {
            package_versions::find_by_package_version(&self.db, self.package, version)
                .await
                .expect("query failed")
                .expect("row must still exist")
                .uploaded_at
        }
    }

    // ── pure builders ─────────────────────────────────────────────────────────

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
    fn days_past(days: i64) -> chrono::NaiveDateTime {
        (Utc::now() - chrono::Duration::days(days)).naive_utc()
    }

    /// Format `now - days` as an ISO-8601 upload timestamp.
    fn iso_days_past(days: i64) -> String {
        (Utc::now() - chrono::Duration::days(days))
            .format("%Y-%m-%dT%H:%M:%S%.6fZ")
            .to_string()
    }

    /// Build a `PyPI` `/pypi/{pkg}/json` response body listing each
    /// `(version, days_ago)` release.
    fn pypi_json_body(releases: &[(&str, i64)]) -> String {
        let entries: Vec<String> = releases
            .iter()
            .map(|&(v, days)| {
                format!(
                    r#""{v}":[{{"upload_time_iso_8601":"{}"}}]"#,
                    iso_days_past(days)
                )
            })
            .collect();
        format!(
            r#"{{"info":{{"name":"pkg"}},"releases":{{{}}}}}"#,
            entries.join(",")
        )
    }

    /// Register a mock for `GET /pypi/{package}/json` returning `status`+`body`.
    async fn mock_pypi_json(
        server: &mut mockito::Server,
        package: &str,
        status: usize,
        body: &str,
    ) -> mockito::Mock {
        server
            .mock("GET", format!("/pypi/{package}/json").as_str())
            .with_status(status)
            .with_header("content-type", "application/json")
            .with_body(body)
            .create_async()
            .await
    }

    /// A bare in-memory `SQLite` DB with **no** schema — every `SeaORM` call returns
    /// "no such table", exercising `?` error branches.
    async fn bare_db() -> DatabaseConnection {
        sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("failed to open in-memory SQLite")
    }

    /// A bare in-memory `SQLite` DB with only `package_versions`, so
    /// `find_upload_times` succeeds but `find_approved` fails.
    async fn db_with_versions_only() -> DatabaseConnection {
        use sea_orm::ConnectionTrait;
        let db = bare_db().await;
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

    // ── case tables ───────────────────────────────────────────────────────────

    /// DB-only decision paths for `filter_index`: time-gate approve/block,
    /// exact-version manual approval (and its non-blanket nature), all-files-of-
    /// a-blocked-version stripped, `delay_days = 0`, the empty-index early
    /// return, and unknown-format passthrough. Distinct packages avoid row
    /// collisions in the single shared test DB.
    fn filter_index_db_cases_data() -> &'static [FilterDbCase] {
        &[
            // approved by time: 10 days old clears a 7-day delay.
            (
                "fic-requests",
                7,
                &[("2.28.2", 10)],
                &[],
                &["requests-2.28.2.tar.gz"],
                1,
            ),
            // blocked by time: 3 days old is still inside the 7-day delay.
            (
                "fic-req-blocked",
                7,
                &[("2.31.0", 3)],
                &[],
                &["requests-2.31.0.tar.gz"],
                0,
            ),
            // exact manual approval overrides the delay.
            (
                "fic-numpy",
                7,
                &[("1.26.0", 3)],
                &["1.26.0"],
                &["numpy-1.26.0.tar.gz"],
                1,
            ),
            // approval is not blanket: only the named version passes.
            (
                "fic-certifi",
                7,
                &[("2024.2.2", 1), ("2024.6.2", 0)],
                &["2024.2.2"],
                &["certifi-2024.2.2.tar.gz", "certifi-2024.6.2.tar.gz"],
                1,
            ),
            // all distribution files of a blocked version are stripped together.
            (
                "fic-scipy",
                7,
                &[("1.13.0", 2)],
                &[],
                &[
                    "scipy-1.13.0.tar.gz",
                    "scipy-1.13.0-cp311-cp311-manylinux_2_17_x86_64.manylinux2014_x86_64.whl",
                    "scipy-1.13.0-cp312-cp312-macosx_10_9_x86_64.whl",
                ],
                0,
            ),
            // delay_days = 0 approves a version uploaded moments ago.
            (
                "fic-zero",
                0,
                &[("1.0.0", 0)],
                &[],
                &["fic-zero-1.0.0.tar.gz"],
                1,
            ),
            // an empty index comes back empty without touching DB/upstream
            // (exercises `filter_index`'s early return).
            ("fic-empty", 0, &[], &[], &[], 0),
            // files whose filename doesn't match any known format (here `.rpm`,
            // so `version_from_filename` returns `None`) always pass through.
            ("fic-weird", 7, &[], &[], &["something-weird-1.0.rpm"], 1),
        ]
    }

    /// DB-only decision paths for `approved_versions`: time-gate approve/block,
    /// exact-version manual approval overriding the delay, non-blanket
    /// approvals, a mixed bag (approved subset returned in order), and
    /// `delay_days = 0`.
    fn approved_versions_db_cases_data() -> &'static [ApprovedDbCase] {
        &[
            // approved by time.
            (
                "av-old-pkg",
                7,
                &[("1.0.0", 10)],
                &[],
                &["1.0.0"],
                &["1.0.0"],
            ),
            // within delay → not approved.
            ("av-new-pkg", 7, &[("2.0.0", 2)], &[], &["2.0.0"], &[]),
            // exact manual approval overrides a 30-day delay.
            (
                "av-manual-pkg",
                30,
                &[("3.0.0", 1)],
                &["3.0.0"],
                &["3.0.0"],
                &["3.0.0"],
            ),
            // approval is version-specific, not blanket.
            (
                "av-specific-pkg",
                30,
                &[("1.0.0", 1), ("1.1.0", 1)],
                &["1.0.0"],
                &["1.0.0", "1.1.0"],
                &["1.0.0"],
            ),
            // mixed bag: only the approved subset comes back, in order.
            (
                "av-mix-pkg",
                7,
                &[("1.0.0", 10), ("1.1.0", 1), ("1.2.0", 1)],
                &["1.2.0"],
                &["1.0.0", "1.1.0", "1.2.0"],
                &["1.0.0", "1.2.0"],
            ),
            // delay_days = 0 approves a moments-old version.
            (
                "av-zero-pkg",
                0,
                &[("0.1.0", 0)],
                &[],
                &["0.1.0"],
                &["0.1.0"],
            ),
        ]
    }

    /// Lazy-fetch paths for `filter_index`: a successful fetch that persists an
    /// approved version, and a failed fetch (upstream error swallowed) that
    /// blocks the unknown version.
    fn filter_index_fetch_cases_data() -> &'static [FilterFetchCase] {
        &[
            // 200 + a 10-day-old version → approved and persisted.
            (
                "pillow",
                200,
                &[("10.3.0", 10)],
                &["Pillow-10.3.0.tar.gz"],
                1,
                Some("10.3.0"),
            ),
            // 503 → fetch error swallowed, unknown version blocked.
            (
                "ghost-fi-pkg",
                503,
                &[],
                &["ghost-fi-pkg-3.0.0.tar.gz"],
                0,
                None,
            ),
        ]
    }

    /// Lazy-fetch paths for `approved_versions`: a successful fetch that
    /// approves and persists an unknown version; a failed fetch that leaves the
    /// unknown version not approved; and a successful fetch whose release
    /// history omits the requested version (so it stays unknown).
    fn approved_versions_fetch_cases_data() -> &'static [ApprovedFetchCase] {
        &[
            // 200 + a 10-day-old version → approved and persisted.
            (
                "lazyavpkg",
                200,
                &[("5.0.0", 10)],
                &["5.0.0"],
                &["5.0.0"],
                Some("5.0.0"),
            ),
            // 404 → fetch error swallowed, unknown version not approved.
            ("ghostavpkg", 404, &[], &["9.9.9"], &[], None),
            // 200 but the requested version is absent → stays unknown.
            ("orphanpkg", 200, &[("99.0.0", 3650)], &["1.0.0"], &[], None),
        ]
    }

    // ── table-driven tests ────────────────────────────────────────────────────

    #[tokio::test]
    #[serial]
    async fn filter_index_db_cases() {
        for &(package, delay_days, versions, approvals, files, expected) in
            filter_index_db_cases_data()
        {
            let fx = booted(delay_days, "http://unused.invalid", package).await;
            fx.seed(versions, approvals).await;
            let result = fx.filter(files).await;
            assert_eq!(
                result.files.len(),
                expected,
                "[{package}] unexpected surviving file count"
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn approved_versions_db_cases() {
        for &(package, delay_days, versions, approvals, query, expected) in
            approved_versions_db_cases_data()
        {
            let fx = booted(delay_days, "http://unused.invalid", package).await;
            fx.seed(versions, approvals).await;
            let result = fx.approved(query).await;
            let want: Vec<String> = expected.iter().map(|&v| v.to_owned()).collect();
            assert_eq!(result, want, "[{package}] unexpected approved set");
        }
    }

    #[tokio::test]
    #[serial]
    async fn filter_index_fetch_cases() {
        for &(package, status, releases, files, expected, persist) in
            filter_index_fetch_cases_data()
        {
            let mut server = mockito::Server::new_async().await;
            let mock =
                mock_pypi_json(&mut server, package, status, &pypi_json_body(releases)).await;
            let fx = booted(7, &server.url(), package).await;
            let result = fx.filter(files).await;
            mock.assert_async().await;
            assert_eq!(
                result.files.len(),
                expected,
                "[{package}] unexpected surviving file count"
            );
            if let Some(version) = persist {
                fx.assert_cached(version, true).await;
            }
        }
    }

    #[tokio::test]
    #[serial]
    async fn approved_versions_fetch_cases() {
        for &(package, status, releases, query, expected, persist) in
            approved_versions_fetch_cases_data()
        {
            let mut server = mockito::Server::new_async().await;
            let mock =
                mock_pypi_json(&mut server, package, status, &pypi_json_body(releases)).await;
            let fx = booted(7, &server.url(), package).await;
            let result = fx.approved(query).await;
            mock.assert_async().await;
            let want: Vec<String> = expected.iter().map(|&v| v.to_owned()).collect();
            assert_eq!(result, want, "[{package}] unexpected approved set");
            if let Some(version) = persist {
                fx.assert_cached(version, true).await;
            }
        }
    }

    // ── targeted tests ────────────────────────────────────────────────────────

    /// When `fetch_upload_times` fails, versions already covered by a manual
    /// approval (or cached in the DB) must still be served; only truly-unknown
    /// versions are blocked. The upstream error must not propagate via `?`.
    #[tokio::test]
    #[serial]
    async fn fetch_failure_does_not_block_manual_approvals() {
        let mut server = mockito::Server::new_async().await;
        let mock =
            mock_pypi_json(&mut server, "fi-fetch-fail-pkg", 503, "Service Unavailable").await;

        let fx = booted(7, &server.url(), "fi-fetch-fail-pkg").await;
        // "1.0.0" is cached (old enough to pass the time gate); "2.0.0" is
        // brand-new and NOT in the DB, but has an exact-version approval.
        fx.seed(&[("1.0.0", 10)], &["2.0.0"]).await;

        let result = fx
            .filter(&[
                "fi-fetch-fail-pkg-1.0.0.tar.gz",
                "fi-fetch-fail-pkg-2.0.0.tar.gz",
            ])
            .await;
        mock.assert_async().await;

        // Both files present: 1.0.0 via time-gate, 2.0.0 via exact-version approval.
        assert_eq!(
            result.files.len(),
            2,
            "manually-approved version must be served even when upstream is down"
        );
    }

    /// D2: when some requested versions are cached and others are missing, the
    /// single upstream fetch inserts rows *only* for the missing versions, while
    /// the in-memory approval decision uses the *full* fetched result. The
    /// cached "1.0.0" row (20 days old) must stay untouched even though upstream
    /// reports it fresh; only "2.0.0" is persisted.
    #[tokio::test]
    #[serial]
    async fn filter_index_lazy_fetch_only_inserts_missing_versions() {
        let mut server = mockito::Server::new_async().await;
        let body = pypi_json_body(&[("1.0.0", 1), ("2.0.0", 10)]);
        let mock = mock_pypi_json(&mut server, "d2-pkg", 200, &body).await;

        let fx = booted(7, &server.url(), "d2-pkg").await;
        let original_cached = days_past(20);
        fx.cache("1.0.0", original_cached).await;

        let result = fx
            .filter(&["d2-pkg-1.0.0.tar.gz", "d2-pkg-2.0.0.tar.gz"])
            .await;
        mock.assert_async().await;

        assert_eq!(
            result.files.len(),
            1,
            "only the truly-old version (2.0.0) should be approved"
        );
        assert!(result.files[0].filename.contains("2.0.0"));

        // The already-cached "1.0.0" row must remain untouched (tolerance-based
        // to avoid depending on sub-second SQLite round-trip precision).
        let stored = fx.cached_uploaded_at("1.0.0").await;
        let drift = (stored - original_cached).num_seconds().abs();
        assert!(
            drift < 5,
            "cached version's DB row must not be re-inserted/overwritten \
             (drift: {drift}s, stored: {stored:?}, original: {original_cached:?})"
        );

        // The truly-missing "2.0.0" must now be persisted.
        fx.assert_cached("2.0.0", true).await;
    }

    /// Mirrors [`filter_index_lazy_fetch_only_inserts_missing_versions`] for the
    /// `approved_versions` entry point, confirming the shared `resolve_approved`
    /// helper behaves identically for both callers.
    #[tokio::test]
    #[serial]
    async fn approved_versions_lazy_fetch_only_inserts_missing_versions() {
        let mut server = mockito::Server::new_async().await;
        let body = pypi_json_body(&[("1.0.0", 1), ("2.0.0", 10)]);
        let mock = mock_pypi_json(&mut server, "av-d2-pkg", 200, &body).await;

        let fx = booted(7, &server.url(), "av-d2-pkg").await;
        let original_cached = days_past(20);
        fx.cache("1.0.0", original_cached).await;

        let result = fx.approved(&["1.0.0", "2.0.0"]).await;
        mock.assert_async().await;

        assert_eq!(
            result,
            vec!["2.0.0"],
            "only the truly-old version should be approved; the stale cache \
             entry is superseded by the fresh fetched timestamp"
        );

        let stored = fx.cached_uploaded_at("1.0.0").await;
        let drift = (stored - original_cached).num_seconds().abs();
        assert!(
            drift < 5,
            "cached version's DB row must not be re-inserted/overwritten \
             (drift: {drift}s, stored: {stored:?}, original: {original_cached:?})"
        );

        fx.assert_cached("2.0.0", true).await;
    }

    // ── DB-error propagation ──────────────────────────────────────────────────
    //
    // These wrap bare/partial in-memory SQLite DBs so SeaORM returns genuine
    // `DbErr`s ("no such table"), exercising the `?` error branches without the
    // sea-orm `mock` feature (which is incompatible with loco-rs).

    /// Both public entry points propagate a DB error from the batch
    /// `find_upload_times` call inside `resolve_approved`.
    #[tokio::test]
    async fn find_upload_times_db_error_propagates() {
        let fx = wrap(bare_db().await, "http://unused.invalid", "requests");

        let fi = filter_index(fx.env(), make_index(&["requests-2.32.0.tar.gz"])).await;
        assert!(
            fi.is_err(),
            "filter_index must propagate find_upload_times DB error"
        );

        let av = approved_versions(fx.env(), &["1.0.0"]).await;
        assert!(
            av.is_err(),
            "approved_versions must propagate find_upload_times DB error"
        );
    }

    /// Both public entry points propagate a DB error from `find_approved`
    /// inside `resolve_approved`.
    ///
    /// `find_upload_times` returns an empty map (no row), so the version goes
    /// into `missing` and an upstream fetch is attempted. The upstream 503s so
    /// the fetch error is swallowed (warn only). Then `find_approved` is
    /// called — but `package_approvals` doesn't exist, so it returns a `DbErr`.
    #[tokio::test]
    async fn find_approved_db_error_propagates() {
        let mut server = mockito::Server::new_async().await;
        // Both entry points below trigger a fetch, so the mock is hit more than
        // once; we only need it to answer, not to assert an exact hit count.
        let _mock = mock_pypi_json(&mut server, "mypkg", 503, "Service Unavailable").await;
        let fx = wrap(db_with_versions_only().await, &server.url(), "mypkg");

        let fi = filter_index(fx.env(), make_index(&["mypkg-1.0.0.tar.gz"])).await;
        assert!(
            fi.is_err(),
            "filter_index must propagate find_approved DB error"
        );

        let av = approved_versions(fx.env(), &["1.0.0"]).await;
        assert!(
            av.is_err(),
            "approved_versions must propagate find_approved DB error"
        );
    }
}
