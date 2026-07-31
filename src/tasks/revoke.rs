//! `revoke` task — remove a manual approval for a package version.
//!
//! Usage:
//! ```text
//! cargo loco task revoke package:requests version:2.32.0
//! cargo loco task revoke package:requests          # revokes every version approval for the package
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

/// Delete approval rows for `package`.
///
/// When `version` is `Some`, only the rows matching that exact
/// `(package, version)` pair are deleted. When `version` is `None`, **every**
/// approval row for the package is deleted — a convenience "revoke all".
/// Returns the number of rows deleted.
///
/// # Errors
///
/// Returns the `SeaORM` `DbErr` if the DELETE query fails.
pub async fn delete_approval(
    db: &sea_orm::DatabaseConnection,
    package: &str,
    version: Option<&str>,
) -> Result<u64, sea_orm::DbErr> {
    let mut query = package_approvals::Entity::delete_many()
        .filter(package_approvals::Column::Package.eq(package));

    if let Some(v) = version {
        query = query.filter(package_approvals::Column::Version.eq(v));
    }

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
            detail: "Remove a manual approval (args: package= [version=]); omitting version \
                     revokes every approval for the package"
                .to_string(),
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
                None => println!("No approvals found for {package} — nothing to do."),
            }
            return Ok(());
        }

        match version {
            Some(v) => println!("Revoked: {package}=={v}"),
            None => println!("Revoked all {deleted} approval(s) for {package}"),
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
    use sea_orm::PaginatorTrait;
    use serial_test::serial;

    // -- shared helpers ------------------------------------------------------

    /// Insert one approval row for `(package, version)`.
    async fn seed(db: &sea_orm::DatabaseConnection, package: &str, version: &str) {
        crate::models::package_approvals::insert(
            db,
            crate::models::package_approvals::NewApproval {
                package,
                version,
                approved_by: "tester",
                note: None,
            },
        )
        .await
        .expect("seed insert failed");
    }

    /// Count remaining approval rows for `package`.
    async fn remaining(db: &sea_orm::DatabaseConnection, package: &str) -> u64 {
        package_approvals::Entity::find()
            .filter(package_approvals::Column::Package.eq(package))
            .count(db)
            .await
            .expect("count failed")
    }

    /// Build `task::Vars` from a package and optional version.
    fn vars_for(package: &str, version: Option<&str>) -> task::Vars {
        let mut args = vec![("package".to_string(), package.to_string())];
        if let Some(v) = version {
            args.push(("version".to_string(), v.to_string()));
        }
        task::Vars::from_cli_args(args)
    }

    // -- unit-style tests: delete_approval ----------------------------------

    /// A table of `delete_approval` scenarios. Each case seeds a distinct
    /// package, deletes with `target`, and asserts both the deleted count and
    /// the rows that survive — covering the `Some` (version filter) and `None`
    /// (revoke-all) branches plus the zero-rows-affected path.
    #[tokio::test]
    #[serial]
    async fn test_delete_approval_scenarios() {
        struct Case {
            package: &'static str,
            seed: &'static [&'static str],
            target: Option<&'static str>,
            expect_deleted: u64,
            expect_remaining: u64,
        }
        let cases = [
            // Empty table → 0 rows affected, no error.
            Case {
                package: "nonexistent",
                seed: &[],
                target: Some("0.0.0"),
                expect_deleted: 0,
                expect_remaining: 0,
            },
            // Exact match removes the single row.
            Case {
                package: "requests",
                seed: &["2.32.0"],
                target: Some("2.32.0"),
                expect_deleted: 1,
                expect_remaining: 0,
            },
            // Only the matching version is removed; the other survives.
            Case {
                package: "flask",
                seed: &["2.0.0", "3.0.0"],
                target: Some("2.0.0"),
                expect_deleted: 1,
                expect_remaining: 1,
            },
            // `None` version deletes every row for the package.
            Case {
                package: "certifi",
                seed: &["2024.2.2", "2024.6.2"],
                target: None,
                expect_deleted: 2,
                expect_remaining: 0,
            },
        ];

        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        for case in cases {
            for v in case.seed {
                seed(db, case.package, v).await;
            }
            let deleted = delete_approval(db, case.package, case.target)
                .await
                .expect("delete failed");
            assert_eq!(deleted, case.expect_deleted, "deleted for {}", case.package);
            assert_eq!(
                remaining(db, case.package).await,
                case.expect_remaining,
                "remaining for {}",
                case.package
            );
        }
    }

    // -- integration tests: run() -------------------------------------------

    /// A table of `run()` scenarios covering all four success branches: revoke
    /// a specific version, no-match with a version, no-match revoke-all, and a
    /// revoke-all that clears multiple rows. Each completes without error and
    /// leaves no rows for the package.
    #[tokio::test]
    #[serial]
    async fn test_run_scenarios() {
        struct Case {
            package: &'static str,
            seed: &'static [&'static str],
            version: Option<&'static str>,
        }
        let cases = [
            // Revoke an existing approval by version.
            Case {
                package: "six",
                seed: &["1.16.0"],
                version: Some("1.16.0"),
            },
            // Nothing matches the given version → success, nothing revoked.
            Case {
                package: "ghost",
                seed: &[],
                version: Some("9.9.9"),
            },
            // Revoke-all on a package with no approvals → success.
            Case {
                package: "ghost-all",
                seed: &[],
                version: None,
            },
            // Revoke-all removes every version for the package.
            Case {
                package: "pillow",
                seed: &["10.2.0", "10.3.0"],
                version: None,
            },
        ];

        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        for case in cases {
            for v in case.seed {
                seed(&ctx.db, case.package, v).await;
            }
            let vars = vars_for(case.package, case.version);
            Revoke.run(ctx, &vars).await.expect("task failed");
            assert_eq!(
                remaining(&ctx.db, case.package).await,
                0,
                "no rows should remain for {}",
                case.package
            );
        }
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
