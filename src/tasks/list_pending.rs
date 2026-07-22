//! `list_pending` task — show package versions still inside the quarantine window.
//!
//! Usage:
//! ```text
//! cargo loco task list_pending
//! ```
use std::collections::{HashMap, HashSet};

use async_trait::async_trait;
use chrono::NaiveDateTime;
use loco_rs::{
    app::AppContext,
    task::{self, TaskInfo},
    Error, Result,
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter, QueryOrder};

use crate::{
    config::Settings,
    models::{_entities::package_versions, package_approvals},
};

pub struct ListPending;

// ---------------------------------------------------------------------------
// Business logic
// ---------------------------------------------------------------------------

/// A single row in the pending-versions table.
pub struct PendingRow {
    pub package: String,
    pub version: String,
    pub uploaded_at: NaiveDateTime,
    /// Fractional days remaining in the quarantine window (may be negative for
    /// versions whose window opened after `delay_days` was changed).
    pub days_remaining: f64,
    pub approved: bool,
}

/// Query `package_versions` for all entries still inside the quarantine window
/// and annotate each with whether a manual approval exists.
///
/// A version is "pending" when:
/// `uploaded_at > now - delay_days`
///
/// If `delay_days` is 0 every version is immediately available; this function
/// returns an empty list in that case.
pub async fn pending_versions(
    db: &sea_orm::DatabaseConnection,
    delay_days: u32,
) -> Result<Vec<PendingRow>, sea_orm::DbErr> {
    if delay_days == 0 {
        return Ok(vec![]);
    }

    let now = chrono::Utc::now().naive_utc();
    let cutoff = now - chrono::Duration::days(i64::from(delay_days));

    // Fetch versions whose upload time is more recent than the cutoff.
    let versions = package_versions::Entity::find()
        .filter(package_versions::Column::UploadedAt.gt(cutoff))
        .order_by_asc(package_versions::Column::UploadedAt)
        .all(db)
        .await?;

    // Batch-check manual approvals: group the pending rows by package, then
    // issue one `find_approved` query per distinct package instead of one
    // query per pending row (N+1).
    let mut versions_by_package: HashMap<String, Vec<String>> = HashMap::new();
    for pv in &versions {
        versions_by_package
            .entry(pv.package.clone())
            .or_default()
            .push(pv.version.clone());
    }

    let mut approved_by_package: HashMap<String, HashSet<String>> =
        HashMap::with_capacity(versions_by_package.len());
    for (package, pkg_versions) in &versions_by_package {
        let approved = package_approvals::find_approved(db, package, pkg_versions).await?;
        approved_by_package.insert(package.clone(), approved);
    }

    let mut rows = Vec::with_capacity(versions.len());
    for pv in versions {
        let deadline = pv.uploaded_at + chrono::Duration::days(i64::from(delay_days));
        #[allow(clippy::cast_precision_loss)]
        let days_remaining = (deadline - now).num_seconds() as f64 / 86_400.0;

        // Look up whether a manual approval exists for this exact version,
        // matched in memory against the batch-loaded approvals.
        let approved = approved_by_package
            .get(&pv.package)
            .is_some_and(|set| set.contains(&pv.version));

        rows.push(PendingRow {
            package: pv.package,
            version: pv.version,
            uploaded_at: pv.uploaded_at,
            days_remaining,
            approved,
        });
    }

    Ok(rows)
}

// ---------------------------------------------------------------------------
// Task implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl task::Task for ListPending {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "list_pending".to_string(),
            detail: "List package versions currently inside the quarantine window".to_string(),
        }
    }

    async fn run(&self, app_context: &AppContext, vars: &task::Vars) -> Result<()> {
        let settings = Settings::from_json(app_context.config.settings.as_ref())
            .map_err(|e| Error::Message(format!("invalid proxy settings: {e}")))?;

        // Allow the caller to override the quarantine window via `delay-days=N`.
        let delay_days = if let Ok(s) = vars.cli_arg("delay-days") {
            s.parse::<u32>().map_err(|_| {
                Error::Message(format!(
                    "invalid value for delay-days: '{s}' (expected integer)"
                ))
            })?
        } else {
            settings.proxy.delay_days
        };

        let rows = pending_versions(&app_context.db, delay_days)
            .await
            .map_err(|e| Error::Message(format!("db error listing pending versions: {e}")))?;

        if rows.is_empty() {
            println!("No packages currently in quarantine.");
            return Ok(());
        }

        // Header
        println!(
            "{:<30} {:<20} {:<22} {:<16} APPROVED",
            "PACKAGE", "VERSION", "UPLOADED_AT", "DAYS_REMAINING"
        );
        println!("{}", "-".repeat(100));

        for row in &rows {
            println!(
                "{:<30} {:<20} {:<22} {:<16.1} {}",
                row.package,
                row.version,
                row.uploaded_at.format("%Y-%m-%d %H:%M:%S"),
                row.days_remaining,
                if row.approved { "yes" } else { "no" },
            );
        }

        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use loco_rs::{boot::BootResult, task::Task as _, testing::prelude::boot_test};
    use serial_test::serial;

    fn days_ago(n: i64) -> NaiveDateTime {
        (chrono::Utc::now() - chrono::Duration::days(n)).naive_utc()
    }

    fn hours_ago(n: i64) -> NaiveDateTime {
        (chrono::Utc::now() - chrono::Duration::hours(n)).naive_utc()
    }

    // -- unit-style helpers --------------------------------------------------

    /// With `delay_days` = 0 the result is always empty.
    #[tokio::test]
    #[serial]
    async fn test_pending_versions_zero_delay_returns_empty() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        // Seed a very recent version — should be ignored when delay = 0.
        crate::models::package_versions::insert(db, "requests", "2.32.0", hours_ago(1))
            .await
            .expect("seed failed");

        let rows = pending_versions(db, 0).await.expect("query failed");
        assert!(
            rows.is_empty(),
            "delay_days=0 must always return empty list"
        );
    }

    /// Versions uploaded before the cutoff are not in quarantine.
    #[tokio::test]
    #[serial]
    async fn test_pending_versions_old_upload_not_included() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        // Uploaded 10 days ago with a 7-day window — already out of quarantine.
        crate::models::package_versions::insert(db, "certifi", "2024.2.2", days_ago(10))
            .await
            .expect("seed old version failed");

        // Also seed a very recent version so that `rows` is non-empty and the
        // closure body inside `all(...)` actually executes.
        crate::models::package_versions::insert(db, "certifi-new", "99.0.0", hours_ago(1))
            .await
            .expect("seed new version failed");

        let rows = pending_versions(db, 7).await.expect("query failed");
        assert!(
            rows.iter().all(|r| r.package != "certifi"),
            "old version must not appear in pending list"
        );
    }

    /// Recent versions are included.
    #[tokio::test]
    #[serial]
    async fn test_pending_versions_recent_upload_included() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        crate::models::package_versions::insert(db, "flask", "3.1.0", hours_ago(2))
            .await
            .expect("seed failed");

        let rows = pending_versions(db, 7).await.expect("query failed");
        assert!(
            rows.iter()
                .any(|r| r.package == "flask" && r.version == "3.1.0"),
            "recent version must appear in pending list"
        );
    }

    /// An approved version shows `approved = true`.
    #[tokio::test]
    #[serial]
    async fn test_pending_versions_approved_flag_set_when_approval_exists() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        crate::models::package_versions::insert(db, "numpy", "2.0.0", hours_ago(3))
            .await
            .expect("seed version failed");
        crate::models::package_approvals::insert(db, "numpy", "2.0.0", "alice", None)
            .await
            .expect("seed approval failed");

        let rows = pending_versions(db, 7).await.expect("query failed");
        let row = rows
            .iter()
            .find(|r| r.package == "numpy" && r.version == "2.0.0")
            .expect("numpy 2.0.0 must be in pending list");

        assert!(row.approved, "approved flag should be true");
    }

    /// An approval for a *different* version of the same package does not set
    /// `approved = true` — approvals only cover the exact version approved,
    /// there is no package-wide (blanket) approval anymore.
    #[tokio::test]
    #[serial]
    async fn test_pending_versions_approval_for_other_version_does_not_apply() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        crate::models::package_versions::insert(db, "scipy", "1.13.0", hours_ago(4))
            .await
            .expect("seed version failed");
        // Approval for a different version of the same package.
        crate::models::package_approvals::insert(db, "scipy", "1.12.0", "bob", None)
            .await
            .expect("seed approval failed");

        let rows = pending_versions(db, 7).await.expect("query failed");
        let row = rows
            .iter()
            .find(|r| r.package == "scipy" && r.version == "1.13.0")
            .expect("scipy 1.13.0 must be in pending list");

        assert!(
            !row.approved,
            "approval for a different version must not mark this version approved"
        );
    }

    /// Unapproved version shows `approved = false`.
    #[tokio::test]
    #[serial]
    async fn test_pending_versions_unapproved_flag_false() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        crate::models::package_versions::insert(db, "pillow", "10.3.0", hours_ago(5))
            .await
            .expect("seed failed");

        let rows = pending_versions(db, 7).await.expect("query failed");
        let row = rows
            .iter()
            .find(|r| r.package == "pillow" && r.version == "10.3.0")
            .expect("pillow 10.3.0 must be in pending list");

        assert!(
            !row.approved,
            "unapproved version should have approved=false"
        );
    }

    /// Multiple distinct packages among the pending rows must each get their
    /// own batched approval lookup (D4): an approval for one package's
    /// version must not leak into a *different* package that happens to
    /// share the same version string, and the per-package grouping loop must
    /// run once for every distinct package present.
    #[tokio::test]
    #[serial]
    async fn test_pending_versions_batches_approvals_across_multiple_packages() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        // Two distinct packages, sharing the same version string.
        crate::models::package_versions::insert(db, "batch-pkg-a", "1.0.0", hours_ago(1))
            .await
            .expect("seed a failed");
        crate::models::package_versions::insert(db, "batch-pkg-b", "1.0.0", hours_ago(1))
            .await
            .expect("seed b failed");

        // Approve only "batch-pkg-a"'s "1.0.0" — must not leak to "batch-pkg-b".
        crate::models::package_approvals::insert(db, "batch-pkg-a", "1.0.0", "alice", None)
            .await
            .expect("seed approval failed");

        let rows = pending_versions(db, 7).await.expect("query failed");

        let row_a = rows
            .iter()
            .find(|r| r.package == "batch-pkg-a" && r.version == "1.0.0")
            .expect("batch-pkg-a must be in pending list");
        let row_b = rows
            .iter()
            .find(|r| r.package == "batch-pkg-b" && r.version == "1.0.0")
            .expect("batch-pkg-b must be in pending list");

        assert!(row_a.approved, "batch-pkg-a's approval must apply");
        assert!(
            !row_b.approved,
            "batch-pkg-a's approval must not leak into batch-pkg-b"
        );
    }

    /// `days_remaining` is positive for a version still inside the window and
    /// correctly reflects the elapsed upload time.
    #[tokio::test]
    #[serial]
    async fn test_pending_versions_days_remaining_is_positive_and_bounded() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        // Uploaded 2 hours ago: 7-day window → ~6.9 days remaining.
        crate::models::package_versions::insert(db, "boto3", "1.34.0", hours_ago(2))
            .await
            .expect("seed failed");

        let rows = pending_versions(db, 7).await.expect("query failed");
        let row = rows
            .iter()
            .find(|r| r.package == "boto3" && r.version == "1.34.0")
            .expect("boto3 1.34.0 must be in pending list");

        assert!(
            row.days_remaining > 0.0,
            "days_remaining ({}) must be positive for a version still in quarantine",
            row.days_remaining
        );
        assert!(
            row.days_remaining < 7.0,
            "days_remaining ({}) must be less than delay_days for a recently uploaded version",
            row.days_remaining
        );
    }

    // -- integration test: run() --------------------------------------------

    /// `run()` completes without error when no versions are pending.
    #[tokio::test]
    #[serial]
    async fn test_run_empty_table_prints_no_packages_message() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        // test.yaml has delay_days=0 so this always returns the empty-list branch.
        let vars = task::Vars::from_cli_args(vec![]);
        let result = ListPending.run(ctx, &vars).await;
        assert!(result.is_ok());
    }

    /// `task()` returns correct metadata.
    #[test]
    fn test_task_info() {
        let info = ListPending.task();
        assert_eq!(info.name, "list_pending");
        assert!(!info.detail.is_empty());
    }

    /// Passing a valid `delay-days` CLI arg overrides the config value.
    #[tokio::test]
    #[serial]
    async fn test_run_with_delay_days_arg_overrides_config() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        // Seed a very recent version — will be pending with a 7-day window.
        crate::models::package_versions::insert(&ctx.db, "override-pkg", "1.0.0", hours_ago(1))
            .await
            .expect("seed failed");

        // Explicitly pass delay-days=7 (overrides the test config delay_days=0).
        let vars = task::Vars::from_cli_args(vec![("delay-days".to_string(), "7".to_string())]);
        let result = ListPending.run(ctx, &vars).await;
        assert!(
            result.is_ok(),
            "run() with explicit delay-days should succeed"
        );
    }

    /// Passing a non-numeric `delay-days` arg returns an error.
    #[tokio::test]
    #[serial]
    async fn test_run_invalid_delay_days_returns_error() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        let vars =
            task::Vars::from_cli_args(vec![("delay-days".to_string(), "not-a-number".to_string())]);
        let result = ListPending.run(ctx, &vars).await;
        assert!(
            result.is_err(),
            "non-numeric delay-days should return an error"
        );
    }

    /// `rows.iter().all(...)` closure is exercised when there are no pending
    /// rows to iterate (empty vec — closure is never called, but the `all`
    /// short-circuit hits the empty-iterator fast-path).  To drive the closure
    /// body we need at least one non-matching row — use `days_ago(10)` with a
    /// 7-day window so no rows exist, then seed a fresh row outside the window.
    #[tokio::test]
    #[serial]
    async fn test_pending_versions_old_upload_closure_exercised() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        // Seed TWO packages: one old (outside window), one recent (inside window).
        // The old one will NOT be in the result, but the recent one will — so
        // the closure body runs at least once with a non-matching package name.
        crate::models::package_versions::insert(db, "closure-old", "0.0.1", days_ago(10))
            .await
            .expect("seed old version failed");
        crate::models::package_versions::insert(db, "closure-new", "0.0.1", hours_ago(1))
            .await
            .expect("seed new version failed");

        let rows = pending_versions(db, 7).await.expect("query failed");
        // closure-new IS in the results; closure-old is NOT.
        assert!(
            rows.iter().all(|r| r.package != "closure-old"),
            "old version must not appear"
        );
        assert!(
            rows.iter().any(|r| r.package == "closure-new"),
            "recent version must appear"
        );
    }

    /// `pending_versions` propagates a DB error (bare `SQLite` with no schema)
    /// from the initial `package_versions` query.
    #[tokio::test]
    async fn test_pending_versions_propagates_db_error() {
        // No migrations run → "no such table: package_versions" → DbErr.
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite failed");
        // delay_days > 0 so we do not short-circuit before hitting the DB.
        let result = pending_versions(&db, 7).await;
        assert!(
            result.is_err(),
            "DB error must propagate from pending_versions"
        );
    }

    /// `pending_versions` propagates a DB error from the batched
    /// `find_approved` call. Uses a partial-schema DB: `package_versions`
    /// exists and has a recent row (so the per-package approvals loop is
    /// entered), but `package_approvals` is missing (→ "no such table" when
    /// looking up approvals).
    #[tokio::test]
    async fn test_pending_versions_propagates_approvals_db_error() {
        use sea_orm::ConnectionTrait;

        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite failed");

        // Create only the package_versions table (no package_approvals).
        db.execute_unprepared(
            "CREATE TABLE package_versions (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                package     TEXT    NOT NULL,
                version     TEXT    NOT NULL,
                uploaded_at TEXT    NOT NULL,
                created_at  TEXT    NOT NULL DEFAULT (datetime('now'))
            )",
        )
        .await
        .expect("create table failed");

        // Insert a very recent row so the cutoff filter keeps it.
        db.execute_unprepared(
            "INSERT INTO package_versions (package, version, uploaded_at, created_at)
             VALUES ('test-pkg', '1.0.0', datetime('now'), datetime('now'))",
        )
        .await
        .expect("insert failed");

        // delay_days=7: the versions query succeeds (returns our row), then the
        // approvals count fails because package_approvals does not exist.
        let result = pending_versions(&db, 7).await;
        assert!(
            result.is_err(),
            "DB error on approvals count must propagate from pending_versions"
        );
    }

    /// `run()` propagates a DB error from `pending_versions` (the `map_err` closure).
    /// Override delay-days via CLI arg so the DB is actually queried.
    #[tokio::test]
    #[serial]
    async fn test_run_propagates_db_error_from_pending_versions() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let mut ctx = boot.app_context.clone();
        // Replace with bare in-memory SQLite (no schema) so the DB query fails.
        ctx.db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite failed");

        // Override delay-days to 7 so pending_versions actually queries the DB
        // (test config has delay_days=0 which would short-circuit and return empty).
        let vars = task::Vars::from_cli_args(vec![("delay-days".to_string(), "7".to_string())]);

        let result = ListPending.run(&ctx, &vars).await;
        assert!(
            result.is_err(),
            "DB error from pending_versions must propagate through run()"
        );
    }

    /// `run()` returns an error when `Settings::from_json` fails (the `map_err` closure).
    /// Achieved by setting `config.settings` to a JSON value with a wrong type.
    #[tokio::test]
    #[serial]
    async fn test_run_returns_error_for_invalid_settings() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let mut ctx = boot.app_context.clone();
        // Override settings with an object where proxy.delay_days is a string
        // (not a u32) so serde_json::from_value fails.
        ctx.config.settings = Some(serde_json::json!({
            "proxy": {
                "delay_days": "not-a-number",
                "upstream_url": "https://pypi.org"
            }
        }));

        let vars = task::Vars::from_cli_args(vec![]);
        let result = ListPending.run(&ctx, &vars).await;
        assert!(
            result.is_err(),
            "invalid settings must cause run() to return an error"
        );
    }
}
