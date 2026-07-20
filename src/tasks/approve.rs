//! `approve` task — manually approve a package version.
//!
//! Usage:
//! ```text
//! cargo loco task approve -- --package requests --version 2.32.0 --by alice [--note "verified safe"]
//! ```
use async_trait::async_trait;
use loco_rs::{
    app::AppContext,
    task::{self, TaskInfo},
    Error, Result,
};
use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};

use crate::models::_entities::package_approvals;

pub struct Approve;

// ---------------------------------------------------------------------------
// Business logic (pure / easily testable)
// ---------------------------------------------------------------------------

/// Returns `true` when at least one approval row already exists for the exact
/// given `(package, version)` pair.
pub async fn already_approved(
    db: &sea_orm::DatabaseConnection,
    package: &str,
    version: &str,
) -> Result<bool, sea_orm::DbErr> {
    let count = package_approvals::Entity::find()
        .filter(package_approvals::Column::Package.eq(package))
        .filter(package_approvals::Column::Version.eq(version))
        .count(db)
        .await?;
    Ok(count > 0)
}

// ---------------------------------------------------------------------------
// Task implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl task::Task for Approve {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "approve".to_string(),
            detail: "Manually approve a package version (args: package= version= by= note=)"
                .to_string(),
        }
    }

    async fn run(&self, app_context: &AppContext, vars: &task::Vars) -> Result<()> {
        let package = vars
            .cli_arg("package")
            .map_err(|_| Error::Message("missing required argument: package".to_string()))?;
        let version = vars
            .cli_arg("version")
            .map_err(|_| Error::Message("missing required argument: version".to_string()))?;
        let by = vars
            .cli_arg("by")
            .map_err(|_| Error::Message("missing required argument: by".to_string()))?;
        let note = vars.cli_arg("note").ok();

        let db = &app_context.db;

        if already_approved(db, package, version)
            .await
            .map_err(|e| Error::Message(format!("db error checking existing approval: {e}")))?
        {
            println!("Already approved: {package}=={version} — nothing to do.");
            return Ok(());
        }

        crate::models::package_approvals::insert(
            db,
            package,
            version,
            by,
            note.map(String::as_str),
        )
        .await
        .map_err(|e| Error::Message(format!("failed to insert approval: {e}")))?;

        println!("Approved: {package}=={version} (by {by})");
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

    // -- unit-style helpers --------------------------------------------------

    /// `already_approved` returns false for an empty table.
    #[tokio::test]
    #[serial]
    async fn test_already_approved_returns_false_when_no_rows() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let result = already_approved(db, "requests", "2.32.0")
            .await
            .expect("query failed");

        assert!(!result);
    }

    /// `already_approved` returns true after an approval is inserted.
    #[tokio::test]
    #[serial]
    async fn test_already_approved_returns_true_after_insert() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        crate::models::package_approvals::insert(db, "requests", "2.32.0", "alice", None)
            .await
            .expect("insert failed");

        let result = already_approved(db, "requests", "2.32.0")
            .await
            .expect("query failed");

        assert!(result);
    }

    /// `already_approved` does not match a different version.
    #[tokio::test]
    #[serial]
    async fn test_already_approved_different_version_is_false() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        crate::models::package_approvals::insert(db, "flask", "2.0.0", "bob", None)
            .await
            .expect("insert failed");

        let result = already_approved(db, "flask", "3.0.0")
            .await
            .expect("query failed");

        assert!(!result);
    }

    // -- integration test: run() --------------------------------------------

    /// Running the task inserts a row and prints confirmation.
    #[tokio::test]
    #[serial]
    async fn test_run_inserts_approval() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        let task = Approve;
        let vars = task::Vars::from_cli_args(vec![
            ("package".to_string(), "urllib3".to_string()),
            ("version".to_string(), "1.26.18".to_string()),
            ("by".to_string(), "carol".to_string()),
        ]);

        task.run(ctx, &vars).await.expect("task failed");

        let approved = already_approved(&ctx.db, "urllib3", "1.26.18")
            .await
            .expect("query failed");
        assert!(approved, "row should exist after run()");
    }

    /// Running the task twice is idempotent — no duplicate row is inserted.
    #[tokio::test]
    #[serial]
    async fn test_run_is_idempotent() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        let vars = task::Vars::from_cli_args(vec![
            ("package".to_string(), "certifi".to_string()),
            ("version".to_string(), "2024.2.2".to_string()),
            ("by".to_string(), "dave".to_string()),
        ]);

        let task = Approve;
        task.run(ctx, &vars).await.expect("first run failed");
        task.run(ctx, &vars).await.expect("second run failed");

        let count = package_approvals::Entity::find()
            .filter(package_approvals::Column::Package.eq("certifi"))
            .filter(package_approvals::Column::Version.eq("2024.2.2"))
            .count(&ctx.db)
            .await
            .expect("count query failed");

        assert_eq!(count, 1, "idempotent: only one approval row expected");
    }

    /// Optional note is stored correctly.
    #[tokio::test]
    #[serial]
    async fn test_run_with_note() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        let vars = task::Vars::from_cli_args(vec![
            ("package".to_string(), "six".to_string()),
            ("version".to_string(), "1.16.0".to_string()),
            ("by".to_string(), "eve".to_string()),
            ("note".to_string(), "verified safe".to_string()),
        ]);

        Approve.run(ctx, &vars).await.expect("task failed");

        let rows = crate::models::package_approvals::find_by_package(&ctx.db, "six")
            .await
            .expect("query failed");

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].note, Some("verified safe".to_string()));
    }

    /// Missing required arg returns an error.
    #[tokio::test]
    #[serial]
    async fn test_run_missing_package_arg_returns_error() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        let vars = task::Vars::from_cli_args(vec![
            ("version".to_string(), "1.0.0".to_string()),
            ("by".to_string(), "alice".to_string()),
        ]);

        let result = Approve.run(ctx, &vars).await;
        assert!(result.is_err(), "expected error for missing 'package' arg");
    }

    /// Missing `version` arg returns an error.
    #[tokio::test]
    #[serial]
    async fn test_run_missing_version_arg_returns_error() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        let vars = task::Vars::from_cli_args(vec![
            ("package".to_string(), "requests".to_string()),
            ("by".to_string(), "alice".to_string()),
        ]);

        let result = Approve.run(ctx, &vars).await;
        assert!(result.is_err(), "expected error for missing 'version' arg");
    }

    /// Missing `by` arg returns an error.
    #[tokio::test]
    #[serial]
    async fn test_run_missing_by_arg_returns_error() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        let vars = task::Vars::from_cli_args(vec![
            ("package".to_string(), "requests".to_string()),
            ("version".to_string(), "1.0.0".to_string()),
        ]);

        let result = Approve.run(ctx, &vars).await;
        assert!(result.is_err(), "expected error for missing 'by' arg");
    }

    /// `task()` returns correct metadata.
    #[test]
    fn test_task_info() {
        let info = Approve.task();
        assert_eq!(info.name, "approve");
        assert!(!info.detail.is_empty());
    }

    /// `already_approved` propagates a DB error (bare `SQLite` with no schema).
    /// Exercises the `?` error arm on line 34.
    #[tokio::test]
    async fn test_already_approved_propagates_db_error() {
        // No migrations run → "no such table: package_approvals" → DbErr.
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite failed");
        let result = already_approved(&db, "pkg", "1.0.0").await;
        assert!(
            result.is_err(),
            "DB error must propagate from already_approved"
        );
    }

    /// `run()` propagates a DB error from `insert()` (line 76 `map_err` closure).
    ///
    /// We create a `SQLite` DB where `package_approvals` exists (so `already_approved`
    /// returns `false`) but a BEFORE INSERT trigger raises an error so that the
    /// `insert(db, ...)` call on line 74 fails.
    #[tokio::test]
    #[serial]
    async fn test_run_propagates_db_error_from_insert() {
        use sea_orm::{ConnectionTrait, Statement};

        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let mut ctx = boot.app_context.clone();

        // Build a fresh in-memory SQLite that has the right table for SELECT
        // but a trigger that aborts every INSERT.
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite failed");

        // Create the table so `already_approved` (which does a SELECT count) works.
        db.execute(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "CREATE TABLE package_approvals (
                id          INTEGER PRIMARY KEY AUTOINCREMENT,
                package     TEXT    NOT NULL,
                version     TEXT    NOT NULL,
                approved_by TEXT    NOT NULL,
                approved_at TIMESTAMP NOT NULL DEFAULT CURRENT_TIMESTAMP,
                note        TEXT
            )"
            .to_string(),
        ))
        .await
        .expect("CREATE TABLE failed");

        // Add a trigger that aborts any INSERT so the insert in run() fails.
        db.execute(Statement::from_string(
            sea_orm::DatabaseBackend::Sqlite,
            "CREATE TRIGGER block_insert BEFORE INSERT ON package_approvals
             BEGIN
                 SELECT RAISE(ABORT, 'insert blocked by test trigger');
             END"
            .to_string(),
        ))
        .await
        .expect("CREATE TRIGGER failed");

        ctx.db = db;

        let vars = task::Vars::from_cli_args(vec![
            ("package".to_string(), "testpkg".to_string()),
            ("version".to_string(), "1.0.0".to_string()),
            ("by".to_string(), "tester".to_string()),
        ]);

        let result = Approve.run(&ctx, &vars).await;
        assert!(
            result.is_err(),
            "DB error from insert must propagate through run() (line 76)"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("failed to insert approval"),
            "error message should contain 'failed to insert approval', got: {err_msg}"
        );
    }

    /// `run()` propagates a DB error from `already_approved` (line 68 `map_err` closure).
    /// Uses a booted `AppContext` with the DB replaced by a bare schema-less `SQLite`.
    #[tokio::test]
    #[serial]
    async fn test_run_propagates_db_error_from_already_approved() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let mut ctx = boot.app_context.clone();
        // Replace with bare in-memory SQLite (no schema).
        ctx.db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite failed");

        let vars = task::Vars::from_cli_args(vec![
            ("package".to_string(), "pkg".to_string()),
            ("version".to_string(), "1.0.0".to_string()),
            ("by".to_string(), "tester".to_string()),
        ]);

        let result = Approve.run(&ctx, &vars).await;
        assert!(
            result.is_err(),
            "DB error from already_approved must propagate through run()"
        );
    }
}
