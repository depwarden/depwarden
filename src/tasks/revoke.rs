//! `revoke` task — remove a manual approval for a package version.
//!
//! Usage:
//! ```text
//! cargo loco task revoke -- --package requests --version 2.32.0
//! cargo loco task revoke -- --package requests          # revokes the package-level (NULL version) approval
//! ```
use async_trait::async_trait;
use loco_rs::{
    app::AppContext,
    task::{self, TaskInfo},
    Error, Result,
};
use sea_orm::{ColumnTrait, EntityTrait, QueryFilter};

use crate::models::_entities::package_approvals;

pub struct Revoke;

// ---------------------------------------------------------------------------
// Business logic
// ---------------------------------------------------------------------------

/// Delete all approval rows matching `(package, version)`.
///
/// `version` may be `None` to revoke the package-level (NULL version) approval.
/// Returns the number of rows deleted.
pub async fn delete_approval(
    db: &sea_orm::DatabaseConnection,
    package: &str,
    version: Option<&str>,
) -> Result<u64, sea_orm::DbErr> {
    let mut query = package_approvals::Entity::delete_many()
        .filter(package_approvals::Column::Package.eq(package));

    query = if let Some(v) = version {
        query.filter(package_approvals::Column::Version.eq(v))
    } else {
        query.filter(package_approvals::Column::Version.is_null())
    };

    let result = query.exec(db).await?;
    Ok(result.rows_affected)
}

// ---------------------------------------------------------------------------
// Task implementation
// ---------------------------------------------------------------------------

#[async_trait]
impl task::Task for Revoke {
    fn task(&self) -> TaskInfo {
        TaskInfo {
            name: "revoke".to_string(),
            detail: "Remove a manual approval (args: package= [version=])".to_string(),
        }
    }

    async fn run(&self, app_context: &AppContext, vars: &task::Vars) -> Result<()> {
        let package = vars
            .cli_arg("package")
            .map_err(|_| Error::Message("missing required argument: package".to_string()))?;
        let version = vars.cli_arg("version").ok();

        let db = &app_context.db;

        let deleted = delete_approval(db, package, version.map(String::as_str))
            .await
            .map_err(|e| Error::Message(format!("db error during revoke: {e}")))?;

        if deleted == 0 {
            match version {
                Some(v) => println!("No approval found for {package}=={v} — nothing to do."),
                None => println!("No package-level approval found for {package} — nothing to do."),
            }
            return Ok(());
        }

        match version {
            Some(v) => println!("Revoked: {package}=={v}"),
            None => println!("Revoked: {package} (package-level approval)"),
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
    use crate::tasks::approve::already_approved;
    use loco_rs::{boot::BootResult, task::Task as _, testing::prelude::boot_test};
    use sea_orm::PaginatorTrait;
    use serial_test::serial;

    // -- unit-style helpers --------------------------------------------------

    /// Deleting from an empty table returns 0 rows affected without error.
    #[tokio::test]
    #[serial]
    async fn test_delete_approval_returns_zero_when_none_exist() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let count = delete_approval(db, "nonexistent", Some("0.0.0"))
            .await
            .expect("delete failed");

        assert_eq!(count, 0);
    }

    /// Deleting an existing approval returns 1 and removes the row.
    #[tokio::test]
    #[serial]
    async fn test_delete_approval_removes_matching_row() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        crate::models::package_approvals::insert(db, "requests", Some("2.32.0"), "alice", None)
            .await
            .expect("insert failed");

        let deleted = delete_approval(db, "requests", Some("2.32.0"))
            .await
            .expect("delete failed");

        assert_eq!(deleted, 1);
        assert!(!already_approved(db, "requests", "2.32.0").await.unwrap());
    }

    /// Only the matching (package, version) rows are deleted; others survive.
    #[tokio::test]
    #[serial]
    async fn test_delete_approval_only_affects_matching_version() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        crate::models::package_approvals::insert(db, "flask", Some("2.0.0"), "bob", None)
            .await
            .expect("first insert failed");
        crate::models::package_approvals::insert(db, "flask", Some("3.0.0"), "bob", None)
            .await
            .expect("second insert failed");

        let deleted = delete_approval(db, "flask", Some("2.0.0"))
            .await
            .expect("delete failed");

        assert_eq!(deleted, 1);
        assert!(already_approved(db, "flask", "3.0.0").await.unwrap());
    }

    /// Deleting with `version = None` removes the NULL-version row.
    #[tokio::test]
    #[serial]
    async fn test_delete_approval_null_version() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        crate::models::package_approvals::insert(db, "certifi", None, "bob", None)
            .await
            .expect("insert failed");

        let deleted = delete_approval(db, "certifi", None)
            .await
            .expect("delete failed");

        assert_eq!(deleted, 1);

        let remaining = package_approvals::Entity::find()
            .filter(package_approvals::Column::Package.eq("certifi"))
            .count(db)
            .await
            .expect("count failed");
        assert_eq!(remaining, 0);
    }

    /// Multiple rows for the same (package, version) are all deleted at once.
    #[tokio::test]
    #[serial]
    async fn test_delete_approval_removes_multiple_rows() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        crate::models::package_approvals::insert(db, "urllib3", Some("1.26.0"), "alice", None)
            .await
            .expect("first insert failed");
        crate::models::package_approvals::insert(
            db,
            "urllib3",
            Some("1.26.0"),
            "bob",
            Some("re-review"),
        )
        .await
        .expect("second insert failed");

        let deleted = delete_approval(db, "urllib3", Some("1.26.0"))
            .await
            .expect("delete failed");

        assert_eq!(deleted, 2);
    }

    // -- integration test: run() --------------------------------------------

    /// Running revoke on an existing approval removes it.
    #[tokio::test]
    #[serial]
    async fn test_run_revokes_approval() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        crate::models::package_approvals::insert(&ctx.db, "six", Some("1.16.0"), "alice", None)
            .await
            .expect("seed insert failed");

        let vars = task::Vars::from_cli_args(vec![
            ("package".to_string(), "six".to_string()),
            ("version".to_string(), "1.16.0".to_string()),
        ]);

        Revoke.run(ctx, &vars).await.expect("task failed");

        assert!(!already_approved(&ctx.db, "six", "1.16.0").await.unwrap());
    }

    /// Running revoke when nothing matches completes without error.
    #[tokio::test]
    #[serial]
    async fn test_run_no_match_is_not_an_error() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        let vars = task::Vars::from_cli_args(vec![
            ("package".to_string(), "ghost".to_string()),
            ("version".to_string(), "9.9.9".to_string()),
        ]);

        let result = Revoke.run(ctx, &vars).await;
        assert!(
            result.is_ok(),
            "should succeed even when nothing was revoked"
        );
    }

    /// Running without `version` revokes the package-level (NULL) approval.
    #[tokio::test]
    #[serial]
    async fn test_run_revokes_package_level_approval() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        crate::models::package_approvals::insert(&ctx.db, "pillow", None, "dave", None)
            .await
            .expect("insert failed");

        let vars = task::Vars::from_cli_args(vec![("package".to_string(), "pillow".to_string())]);

        Revoke.run(ctx, &vars).await.expect("task failed");

        let remaining = package_approvals::Entity::find()
            .filter(package_approvals::Column::Package.eq("pillow"))
            .count(&ctx.db)
            .await
            .expect("count failed");
        assert_eq!(remaining, 0);
    }

    /// Missing `package` arg returns an error.
    #[tokio::test]
    #[serial]
    async fn test_run_missing_package_arg_returns_error() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        let vars = task::Vars::from_cli_args(vec![("version".to_string(), "1.0.0".to_string())]);

        let result = Revoke.run(ctx, &vars).await;
        assert!(result.is_err(), "expected error for missing 'package' arg");
    }

    /// `task()` returns correct metadata.
    #[test]
    fn test_task_info() {
        let info = Revoke.task();
        assert_eq!(info.name, "revoke");
        assert!(!info.detail.is_empty());
    }

    /// `delete_approval` propagates a DB error (bare `SQLite` with no schema).
    /// Exercises the `?` error arm on line 42.
    #[tokio::test]
    async fn test_delete_approval_propagates_db_error() {
        // No migrations run → "no such table: package_approvals" → DbErr.
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite failed");
        let result = delete_approval(&db, "pkg", Some("1.0.0")).await;
        assert!(
            result.is_err(),
            "DB error must propagate from delete_approval"
        );
    }

    /// `run()` propagates a DB error from `delete_approval` (line 69 `map_err` closure).
    /// Uses a booted `AppContext` with the DB replaced by a bare schema-less `SQLite`.
    #[tokio::test]
    #[serial]
    async fn test_run_propagates_db_error_from_delete() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let mut ctx = boot.app_context.clone();
        // Replace with bare in-memory SQLite (no schema).
        ctx.db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite failed");

        let vars = task::Vars::from_cli_args(vec![
            ("package".to_string(), "pkg".to_string()),
            ("version".to_string(), "1.0.0".to_string()),
        ]);

        let result = Revoke.run(&ctx, &vars).await;
        assert!(
            result.is_err(),
            "DB error from delete_approval must propagate through run()"
        );
    }
}
