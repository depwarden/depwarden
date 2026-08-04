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
/// approval-resolution pipeline, so no per-layer re-bundling is needed.
#[derive(Debug, Clone, Copy)]
pub struct FilterEnv<'a> {
    pub db: &'a DatabaseConnection,
    pub pypi_client: &'a reqwest::Client,
    pub config: &'a ProxyConfig,
    pub package: &'a str,
}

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
///    the in-memory upload-time map is updated *only* for those missing
///    versions, so an upstream fetch triggered by one version never
///    overwrites the cached timestamp of an unrelated, already-resolved
///    version. If the fetch fails, the error is logged (not propagated)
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

    let approved_set =
        package_approvals::find_approved(env.db, env.package, &unique_versions).await?;

    let mut upload_times =
        package_versions::find_upload_times(env.db, env.package, &unique_versions).await?;

    // A manually approved version is served regardless of its upload time, so
    // it never needs to wait on an upstream fetch just to resolve one.
    let missing: HashSet<&str> = unique_versions
        .iter()
        .filter(|v| !upload_times.contains_key(v.as_str()) && !approved_set.contains(v.as_str()))
        .map(String::as_str)
        .collect();

    if !missing.is_empty() {
        fetch_and_persist_missing(env, &mut upload_times, &missing).await;
    }

    let now = Utc::now().naive_utc();
    let delay = chrono::Duration::days(i64::from(env.config.delay_days));

    let mut result = HashMap::with_capacity(versions.len());
    for version in versions {
        let approved = approved_set.contains(version)
            || upload_times.get(version).is_some_and(|&uploaded_at| {
                uploaded_at
                    .checked_add_signed(delay)
                    .is_some_and(|deadline| deadline <= now)
            });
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
                if missing.contains(version.as_str()) {
                    let naive = dt.naive_utc();
                    upload_times.insert(version.clone(), naive);
                    if let Err(err) =
                        package_versions::insert(env.db, env.package, version, naive).await
                    {
                        tracing::warn!(
                            package = env.package,
                            version = %version,
                            error = %err,
                            "caching fetched upload time failed; timestamp still available for this request only"
                        );
                    }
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        app::App,
        models::{package_approvals, package_versions},
        pypi::PackageFile,
    };
    use loco_rs::testing::prelude::boot_test;
    use migration::MigrationTrait;
    use serial_test::serial;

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
    /// `(package, http_status, releases, query, expected_approved, persist, entry)`.
    type FetchCase = (
        &'static str,
        usize,
        &'static [(&'static str, i64)],
        &'static [&'static str],
        &'static [&'static str],
        Option<&'static str>,
        EntryPoint,
    );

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

    /// Which public entry point a shared test drives.
    #[derive(Clone, Copy)]
    enum EntryPoint {
        FilterIndex,
        ApprovedVersions,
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

        /// The approved subset of `versions`, obtained through whichever public
        /// entry point `entry` selects, normalised to a version list so
        /// `filter_index` and `approved_versions` can be asserted identically.
        async fn approved_via(&self, entry: EntryPoint, versions: &[&str]) -> Vec<String> {
            match entry {
                EntryPoint::ApprovedVersions => self.approved(versions).await,
                EntryPoint::FilterIndex => {
                    let filenames: Vec<String> = versions
                        .iter()
                        .map(|version| format!("{}-{version}.tar.gz", self.package))
                        .collect();
                    let filename_refs: Vec<&str> = filenames.iter().map(String::as_str).collect();
                    self.filter(&filename_refs)
                        .await
                        .files
                        .iter()
                        .filter_map(|file| SimpleIndex::version_from_filename(&file.filename))
                        .collect()
                }
            }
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

    /// A `package_versions`-only schema (via the real migration's own schema
    /// builder — no hand-written SQL), so `find_upload_times` succeeds but a
    /// query against the still-absent `package_approvals` fails.
    async fn db_with_versions_only() -> DatabaseConnection {
        let db = bare_db().await;
        migration::m20240101_000001_create_package_versions::Migration
            .up(&migration::SchemaManager::new(&db))
            .await
            .expect("migration failed");
        db
    }

    /// Applies the real `package_versions` + `package_approvals` migrations
    /// against a fresh temp-file `SQLite` DB, then reopens it read-only:
    /// `SELECT`s (e.g. `find_approved`) still succeed, but any write (e.g.
    /// caching a fetched upload time) genuinely fails, without needing an
    /// artificial trigger to force it.
    async fn db_with_insert_abort() -> (crate::test_support::TempSqliteFile, DatabaseConnection) {
        let path = crate::test_support::temp_sqlite_path("filter-insert-abort");
        let guard = crate::test_support::TempSqliteFile(path.clone());
        let path = path.display();
        let rw = sea_orm::Database::connect(format!("sqlite://{path}?mode=rwc"))
            .await
            .expect("open read-write SQLite failed");
        let manager = migration::SchemaManager::new(&rw);
        migration::m20240101_000001_create_package_versions::Migration
            .up(&manager)
            .await
            .expect("package_versions migration failed");
        migration::m20240101_000002_create_package_approvals::Migration
            .up(&manager)
            .await
            .expect("package_approvals migration failed");
        drop(rw);

        let db = sea_orm::Database::connect(format!("sqlite://{path}?mode=ro"))
            .await
            .expect("reopen read-only SQLite failed");
        (guard, db)
    }

    /// A failed cache insert of a freshly-fetched upload time is swallowed: the
    /// version is still served this request, and no row is persisted.
    #[tokio::test]
    async fn insert_failure_still_serves_fetched_version() {
        let mut server = mockito::Server::new_async().await;
        let mock = mock_pypi_json(
            &mut server,
            "insfail-pkg",
            200,
            &pypi_json_body(&[("1.0.0", 10)]),
        )
        .await;
        let (_guard, db) = db_with_insert_abort().await;
        let fx = wrap(db, &server.url(), "insfail-pkg");

        let approved = fx.approved(&["1.0.0"]).await;
        mock.assert_async().await;

        assert_eq!(
            approved,
            vec!["1.0.0"],
            "an old fetched version must still be served even when caching its upload time fails"
        );
        fx.assert_cached("1.0.0", false).await;
    }

    /// DB-only decision paths for `filter_index`: time-gate approve/block,
    /// exact-version manual approval (and its non-blanket nature), all-files-of-
    /// a-blocked-version stripped, `delay_days = 0`, the empty-index early
    /// return, and unknown-format passthrough. Distinct packages avoid row
    /// collisions in the single shared test DB.
    fn filter_index_db_cases_data() -> &'static [FilterDbCase] {
        &[
            (
                "fic-requests",
                7,
                &[("2.28.2", 10)],
                &[],
                &["requests-2.28.2.tar.gz"],
                1,
            ),
            (
                "fic-req-blocked",
                7,
                &[("2.31.0", 3)],
                &[],
                &["requests-2.31.0.tar.gz"],
                0,
            ),
            (
                "fic-numpy",
                7,
                &[("1.26.0", 3)],
                &["1.26.0"],
                &["numpy-1.26.0.tar.gz"],
                1,
            ),
            (
                "fic-certifi",
                7,
                &[("2024.2.2", 1), ("2024.6.2", 0)],
                &["2024.2.2"],
                &["certifi-2024.2.2.tar.gz", "certifi-2024.6.2.tar.gz"],
                1,
            ),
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
            (
                "fic-zero",
                0,
                &[("1.0.0", 0)],
                &[],
                &["fic-zero-1.0.0.tar.gz"],
                1,
            ),
            ("fic-empty", 0, &[], &[], &[], 0),
            ("fic-weird", 7, &[], &[], &["something-weird-1.0.rpm"], 1),
        ]
    }

    /// DB-only decision paths for `approved_versions`: time-gate approve/block,
    /// exact-version manual approval overriding the delay, non-blanket
    /// approvals, a mixed bag (approved subset returned in order), and
    /// `delay_days = 0`.
    fn approved_versions_db_cases_data() -> &'static [ApprovedDbCase] {
        &[
            (
                "av-old-pkg",
                7,
                &[("1.0.0", 10)],
                &[],
                &["1.0.0"],
                &["1.0.0"],
            ),
            ("av-new-pkg", 7, &[("2.0.0", 2)], &[], &["2.0.0"], &[]),
            (
                "av-manual-pkg",
                30,
                &[("3.0.0", 1)],
                &["3.0.0"],
                &["3.0.0"],
                &["3.0.0"],
            ),
            (
                "av-specific-pkg",
                30,
                &[("1.0.0", 1), ("1.1.0", 1)],
                &["1.0.0"],
                &["1.0.0", "1.1.0"],
                &["1.0.0"],
            ),
            (
                "av-mix-pkg",
                7,
                &[("1.0.0", 10), ("1.1.0", 1), ("1.2.0", 1)],
                &["1.2.0"],
                &["1.0.0", "1.1.0", "1.2.0"],
                &["1.0.0", "1.2.0"],
            ),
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

    /// Lazy-fetch paths across both entry points: a successful fetch that
    /// approves and persists a version; failed fetches (upstream 503/404 error
    /// swallowed) that block the unknown version; and a successful fetch whose
    /// release history omits the requested version (so it stays unknown).
    fn fetch_cases_data() -> &'static [FetchCase] {
        &[
            (
                "pillow",
                200,
                &[("10.3.0", 10)],
                &["10.3.0"],
                &["10.3.0"],
                Some("10.3.0"),
                EntryPoint::FilterIndex,
            ),
            (
                "ghost-fi-pkg",
                503,
                &[],
                &["3.0.0"],
                &[],
                None,
                EntryPoint::FilterIndex,
            ),
            (
                "lazyavpkg",
                200,
                &[("5.0.0", 10)],
                &["5.0.0"],
                &["5.0.0"],
                Some("5.0.0"),
                EntryPoint::ApprovedVersions,
            ),
            (
                "ghostavpkg",
                404,
                &[],
                &["9.9.9"],
                &[],
                None,
                EntryPoint::ApprovedVersions,
            ),
            (
                "orphanpkg",
                200,
                &[("99.0.0", 3650)],
                &["1.0.0"],
                &[],
                None,
                EntryPoint::ApprovedVersions,
            ),
        ]
    }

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

    /// A `delay_days` large enough that `uploaded_at + delay` overflows
    /// `NaiveDateTime`'s representable range must block the version rather
    /// than panic — the deadline is unrepresentable, so it can't have passed.
    #[tokio::test]
    #[serial]
    async fn filter_index_blocks_on_delay_overflow_instead_of_panicking() {
        let fx = booted(u32::MAX, "http://unused.invalid", "overflow-pkg").await;
        fx.seed(&[("1.0.0", 3650)], &[]).await;

        let result = fx.filter(&["overflow-pkg-1.0.0.tar.gz"]).await;

        assert_eq!(
            result.files.len(),
            0,
            "an unrepresentable deadline must not be treated as approved"
        );
    }

    #[tokio::test]
    #[serial]
    async fn fetch_cases() {
        for &(package, status, releases, query, expected, persist, entry) in fetch_cases_data() {
            let mut server = mockito::Server::new_async().await;
            let mock =
                mock_pypi_json(&mut server, package, status, &pypi_json_body(releases)).await;
            let fx = booted(7, &server.url(), package).await;
            let approved = fx.approved_via(entry, query).await;
            mock.assert_async().await;
            let want: Vec<String> = expected.iter().map(|&v| v.to_owned()).collect();
            assert_eq!(approved, want, "[{package}] unexpected approved set");
            if let Some(version) = persist {
                fx.assert_cached(version, true).await;
            }
        }
    }

    /// When `fetch_upload_times` fails, versions already covered by a manual
    /// approval (or cached in the DB) must still be served; only truly-unknown
    /// versions are blocked. The upstream error must not propagate via `?`.
    /// `3.0.0` is neither cached nor approved, so it's the one version that
    /// actually needs the upstream fetch — proving the fetch genuinely
    /// happened (and its failure was swallowed) without also proving the
    /// wastefully-unnecessary fetch a purely-approved version would trigger.
    #[tokio::test]
    #[serial]
    async fn fetch_failure_does_not_block_manual_approvals() {
        let mut server = mockito::Server::new_async().await;
        let mock =
            mock_pypi_json(&mut server, "fi-fetch-fail-pkg", 503, "Service Unavailable").await;

        let fx = booted(7, &server.url(), "fi-fetch-fail-pkg").await;
        fx.seed(&[("1.0.0", 10)], &["2.0.0"]).await;

        let result = fx
            .filter(&[
                "fi-fetch-fail-pkg-1.0.0.tar.gz",
                "fi-fetch-fail-pkg-2.0.0.tar.gz",
                "fi-fetch-fail-pkg-3.0.0.tar.gz",
            ])
            .await;
        mock.assert_async().await;

        assert_eq!(
            result.files.len(),
            2,
            "manually-approved and old-cached versions must be served even when upstream is down, \
             but the truly-unknown version must not"
        );
    }

    /// A manually approved version that isn't yet cached must not wait on an
    /// upstream fetch to resolve: the mock is registered with `expect(0)`, so
    /// asserting it afterward fails the test if the fetch happened at all.
    #[tokio::test]
    #[serial]
    async fn approved_uncached_version_skips_upstream_fetch() {
        let mut server = mockito::Server::new_async().await;
        let mock = mock_pypi_json(&mut server, "fi-no-fetch-pkg", 200, "{}")
            .await
            .expect(0);

        let fx = booted(7, &server.url(), "fi-no-fetch-pkg").await;
        fx.seed(&[], &["1.0.0"]).await;

        let result = fx.filter(&["fi-no-fetch-pkg-1.0.0.tar.gz"]).await;
        mock.assert_async().await;

        assert_eq!(
            result.files.len(),
            1,
            "the manually-approved version must still be served"
        );
    }

    /// D2: when some requested versions are cached and others are missing, the
    /// single upstream fetch inserts rows *only* for the missing versions, and
    /// the in-memory approval decision for the cached version keeps using its
    /// own cached timestamp. The cached "1.0.0" row (20 days old) must stay
    /// untouched even though upstream reports it fresh: its approval must be
    /// independent of the fetch triggered by the missing "2.0.0". Asserted
    /// identically for both public entry points via `resolve_approved`.
    async fn lazy_fetch_only_inserts_missing_versions(package: &'static str, entry: EntryPoint) {
        let mut server = mockito::Server::new_async().await;
        let body = pypi_json_body(&[("1.0.0", 1), ("2.0.0", 10)]);
        let mock = mock_pypi_json(&mut server, package, 200, &body).await;

        let fx = booted(7, &server.url(), package).await;
        let cached_upload_time = days_past(20);
        fx.cache("1.0.0", cached_upload_time).await;

        let approved = fx.approved_via(entry, &["1.0.0", "2.0.0"]).await;
        mock.assert_async().await;
        assert_eq!(
            approved,
            vec!["1.0.0", "2.0.0"],
            "[{package}] both old versions should be approved; the cached 1.0.0 \
             keeps its 20-day-old timestamp and is not perturbed by the fetch \
             triggered by the missing 2.0.0"
        );

        let stored = fx.cached_uploaded_at("1.0.0").await;
        let drift = (stored - cached_upload_time).num_seconds().abs();
        assert!(
            drift < 5,
            "[{package}] cached version's DB row must not be re-inserted/overwritten \
             (drift: {drift}s, stored: {stored:?}, original: {cached_upload_time:?})"
        );

        fx.assert_cached("2.0.0", true).await;
    }

    #[tokio::test]
    #[serial]
    async fn filter_index_lazy_fetch_only_inserts_missing_versions() {
        lazy_fetch_only_inserts_missing_versions("d2-pkg", EntryPoint::FilterIndex).await;
    }

    #[tokio::test]
    #[serial]
    async fn approved_versions_lazy_fetch_only_inserts_missing_versions() {
        lazy_fetch_only_inserts_missing_versions("av-d2-pkg", EntryPoint::ApprovedVersions).await;
    }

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
    /// inside `resolve_approved`. `find_approved` runs before any upload-time
    /// lookup or upstream fetch, so `package_approvals` not existing errors
    /// out immediately — the upstream client URL is never dereferenced.
    #[tokio::test]
    async fn find_approved_db_error_propagates() {
        let fx = wrap(
            db_with_versions_only().await,
            "http://unused.invalid",
            "mypkg",
        );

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
