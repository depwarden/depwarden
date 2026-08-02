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

/// A single row in the pending-versions table.
pub struct PendingRow {
    pub package: String,
    pub version: String,
    pub uploaded_at: NaiveDateTime,
    /// Fractional days remaining in the quarantine window. Always non-negative:
    /// `pending_versions` only returns rows whose deadline is in the future, so
    /// the `Duration::to_std()` conversion behind this value never underflows.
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
///
/// # Errors
///
/// Returns the `SeaORM` `DbErr` if the `package_versions` query or any
/// per-package `find_approved` query fails.
///
/// # Panics
///
/// Panics if a pending version's deadline is not in the future when computing
/// `days_remaining`. This cannot happen in practice: the query only returns
/// rows whose `uploaded_at > cutoff`, so `deadline > now` always holds and the
/// `Duration::to_std()` conversion never fails.
pub async fn pending_versions(
    db: &sea_orm::DatabaseConnection,
    delay_days: u32,
) -> Result<Vec<PendingRow>, sea_orm::DbErr> {
    if delay_days == 0 {
        return Ok(vec![]);
    }

    let now = chrono::Utc::now().naive_utc();
    let quarantine_cutoff = now - chrono::Duration::days(i64::from(delay_days));

    let in_window_versions = package_versions::Entity::find()
        .filter(package_versions::Column::UploadedAt.gt(quarantine_cutoff))
        .order_by_asc(package_versions::Column::UploadedAt)
        .all(db)
        .await?;

    let mut versions_by_package: HashMap<String, Vec<String>> = HashMap::new();
    for pv in &in_window_versions {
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

    let seconds_per_day = 86_400.0;
    let mut rows = Vec::with_capacity(in_window_versions.len());
    for pv in in_window_versions {
        let deadline = pv.uploaded_at + chrono::Duration::days(i64::from(delay_days));
        let days_remaining = (deadline - now)
            .to_std()
            .expect("deadline is in the future for in-window versions")
            .as_secs_f64()
            / seconds_per_day;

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

    /// Boot a fresh app, seed each `(package, version, uploaded_at)` row, and
    /// return the pending versions for `delay_days`.
    async fn pending_after_seeding(
        seeds: &[(&str, &str, NaiveDateTime)],
        delay_days: u32,
    ) -> Vec<PendingRow> {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;
        for &(package, version, uploaded_at) in seeds {
            crate::models::package_versions::insert(db, package, version, uploaded_at)
                .await
                .expect("seed failed");
        }
        pending_versions(db, delay_days)
            .await
            .expect("query failed")
    }

    /// With `delay_days` = 0 the result is always empty.
    #[tokio::test]
    #[serial]
    async fn test_pending_versions_zero_delay_returns_empty() {
        let rows = pending_after_seeding(&[("requests", "2.32.0", hours_ago(1))], 0).await;
        assert!(
            rows.is_empty(),
            "delay_days=0 must always return empty list"
        );
    }

    /// Versions uploaded before the cutoff are not in quarantine.
    #[tokio::test]
    #[serial]
    async fn test_pending_versions_old_upload_not_included() {
        let rows = pending_after_seeding(
            &[
                ("certifi", "2024.2.2", days_ago(10)),
                ("certifi-new", "99.0.0", hours_ago(1)),
            ],
            7,
        )
        .await;
        assert!(
            rows.iter().all(|r| r.package != "certifi"),
            "old version must not appear in pending list"
        );
    }

    /// Recent versions are included.
    #[tokio::test]
    #[serial]
    async fn test_pending_versions_recent_upload_included() {
        let rows = pending_after_seeding(&[("flask", "3.1.0", hours_ago(2))], 7).await;
        assert!(
            rows.iter()
                .any(|r| r.package == "flask" && r.version == "3.1.0"),
            "recent version must appear in pending list"
        );
    }

    /// A single case for the `approved`-flag table test.
    struct ApprovalCase {
        /// `(package, version)` pairs to seed into `package_versions`.
        versions: &'static [(&'static str, &'static str)],
        /// `(package, version)` pairs to seed into `package_approvals`.
        approvals: &'static [(&'static str, &'static str)],
        /// `(package, version, expected_approved)` assertions.
        expect: &'static [(&'static str, &'static str, bool)],
    }

    async fn seed_approval_case(db: &sea_orm::DatabaseConnection, case: &ApprovalCase) {
        for (package, version) in case.versions {
            crate::models::package_versions::insert(db, package, version, hours_ago(1))
                .await
                .expect("seed version failed");
        }
        for (package, version) in case.approvals {
            crate::models::package_approvals::insert(
                db,
                crate::models::package_approvals::NewApproval {
                    package,
                    version,
                    approved_by: "alice",
                    note: None,
                },
            )
            .await
            .expect("seed approval failed");
        }
    }

    fn check_approval_case(rows: &[PendingRow], case: &ApprovalCase) {
        for (package, version, expected) in case.expect {
            let row = rows
                .iter()
                .find(|r| r.package == *package && r.version == *version)
                .expect("version must be in pending list");
            assert_eq!(
                row.approved, *expected,
                "approved flag for {package} {version} should be {expected}"
            );
        }
    }

    /// The `approved` flag reflects manual approvals exactly:
    /// - a version with an exact approval is `approved = true`;
    /// - an approval for a *different* version of the same package does not
    ///   apply (no package-wide/blanket approval);
    /// - a version with no approval is `approved = false`;
    /// - approvals are batched per distinct package and must not leak across
    ///   packages that share the same version string (D4).
    #[tokio::test]
    #[serial]
    async fn test_pending_versions_approved_flag() {
        let exact_approval_is_approved = ApprovalCase {
            versions: &[("numpy", "2.0.0")],
            approvals: &[("numpy", "2.0.0")],
            expect: &[("numpy", "2.0.0", true)],
        };
        let different_version_approval_does_not_apply = ApprovalCase {
            versions: &[("scipy", "1.13.0")],
            approvals: &[("scipy", "1.12.0")],
            expect: &[("scipy", "1.13.0", false)],
        };
        let no_approval_is_not_approved = ApprovalCase {
            versions: &[("pillow", "10.3.0")],
            approvals: &[],
            expect: &[("pillow", "10.3.0", false)],
        };
        let batched_approval_does_not_leak_across_packages = ApprovalCase {
            versions: &[("batch-pkg-a", "1.0.0"), ("batch-pkg-b", "1.0.0")],
            approvals: &[("batch-pkg-a", "1.0.0")],
            expect: &[
                ("batch-pkg-a", "1.0.0", true),
                ("batch-pkg-b", "1.0.0", false),
            ],
        };
        let cases = [
            exact_approval_is_approved,
            different_version_approval_does_not_apply,
            no_approval_is_not_approved,
            batched_approval_does_not_leak_across_packages,
        ];

        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        for case in &cases {
            seed_approval_case(db, case).await;
        }

        let rows = pending_versions(db, 7).await.expect("query failed");

        for case in &cases {
            check_approval_case(&rows, case);
        }
    }

    /// `days_remaining` is positive for a version still inside the window and
    /// correctly reflects the elapsed upload time.
    #[tokio::test]
    #[serial]
    async fn test_pending_versions_days_remaining_is_positive_and_bounded() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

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

    /// `run()` completes without error when no versions are pending.
    #[tokio::test]
    #[serial]
    async fn test_run_empty_table_prints_no_packages_message() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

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

        crate::models::package_versions::insert(&ctx.db, "override-pkg", "1.0.0", hours_ago(1))
            .await
            .expect("seed failed");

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
        let rows = pending_after_seeding(
            &[
                ("closure-old", "0.0.1", days_ago(10)),
                ("closure-new", "0.0.1", hours_ago(1)),
            ],
            7,
        )
        .await;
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
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite failed");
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

        db.execute_unprepared(
            "INSERT INTO package_versions (package, version, uploaded_at, created_at)
             VALUES ('test-pkg', '1.0.0', datetime('now'), datetime('now'))",
        )
        .await
        .expect("insert failed");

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
        ctx.db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite failed");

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
