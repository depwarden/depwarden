//! `approve` task — manually approve a package version.
//!
//! Usage:
//! ```text
//! cargo loco task approve package:requests version:2.32.0 by:alice [note:"verified safe"]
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

/// Returns `true` when at least one approval row already exists for the exact
/// given `(package, version)` pair.
///
/// # Errors
///
/// Returns the `SeaORM` `DbErr` if the count query fails.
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

/// What an [`approve_version`] call did.
///
/// Reported as data so the delivery layer (CLI now, a future HTTP handler
/// later) can decide how to phrase the result without re-implementing the
/// idempotency rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApproveOutcome {
    /// A new approval row was created.
    Inserted,
    /// An approval for this exact `(package, version)` already existed; the
    /// call was a no-op.
    AlreadyApproved,
}

/// Approve an exact `(package, version)` pair, idempotently.
///
/// Normalizes `approval.package` per PEP 503 before storing, so every caller —
/// the CLI task below or any future delivery mechanism — persists the same
/// canonical key `package_versions`/the proxy filter already uses, regardless
/// of the casing/separators the caller happened to pass in.
///
/// Attempts the insert directly and lets the `(package, version)` unique index
/// be the single source of truth for "already approved": a unique-constraint
/// violation means another approval already exists, so re-approving is a clean
/// no-op. This avoids the race window inherent in a separate check-then-insert
/// (two concurrent approvals could both pass a pre-insert existence check
/// before either has written its row). Any other DB error propagates.
///
/// # Errors
///
/// Returns the `SeaORM` `DbErr` if the INSERT fails for any reason other than a
/// unique-constraint violation (which is reported as
/// [`ApproveOutcome::AlreadyApproved`], not an error).
pub async fn approve_version(
    db: &sea_orm::DatabaseConnection,
    approval: crate::models::package_approvals::NewApproval<'_>,
) -> Result<ApproveOutcome, sea_orm::DbErr> {
    let normalized_package = crate::pypi::normalize_package_name(approval.package);
    let approval = crate::models::package_approvals::NewApproval {
        package: &normalized_package,
        ..approval
    };
    match crate::models::package_approvals::insert(db, approval).await {
        Ok(_) => Ok(ApproveOutcome::Inserted),
        Err(err)
            if matches!(
                err.sql_err(),
                Some(sea_orm::SqlErr::UniqueConstraintViolation(_))
            ) =>
        {
            Ok(ApproveOutcome::AlreadyApproved)
        }
        Err(err) => Err(err),
    }
}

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
        let raw_package = vars
            .cli_arg("package")
            .map_err(|_| Error::Message("missing required argument: package".to_string()))?;
        let package = crate::pypi::normalize_package_name(raw_package);
        let version = vars
            .cli_arg("version")
            .map_err(|_| Error::Message("missing required argument: version".to_string()))?;
        let by = vars
            .cli_arg("by")
            .map_err(|_| Error::Message("missing required argument: by".to_string()))?;
        let note = vars.cli_arg("note").ok();

        let db = &app_context.db;

        let approval = crate::models::package_approvals::NewApproval {
            package: &package,
            version,
            approved_by: by,
            note: note.map(String::as_str),
        };
        let outcome = approve_version(db, approval)
            .await
            .map_err(|err| Error::Message(format!("failed to insert approval: {err}")))?;

        match outcome {
            ApproveOutcome::Inserted => println!("Approved: {package}=={version} (by {by})"),
            ApproveOutcome::AlreadyApproved => {
                println!("Already approved: {package}=={version} — nothing to do.");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use crate::models::package_approvals::NewApproval;
    use loco_rs::{boot::BootResult, task::Task as _, testing::prelude::boot_test};
    use serial_test::serial;

    /// Build a `NewApproval` with less positional noise at the call sites.
    fn approval<'a>(
        package: &'a str,
        version: &'a str,
        by: &'a str,
        note: Option<&'a str>,
    ) -> NewApproval<'a> {
        NewApproval {
            package,
            version,
            approved_by: by,
            note,
        }
    }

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

    /// `already_approved` matches only the exact inserted `(package, version)`
    /// pair: true for the same version, false for a different one.
    #[tokio::test]
    #[serial]
    async fn test_already_approved_matches_exact_pair() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        crate::models::package_approvals::insert(db, approval("flask", "2.0.0", "bob", None))
            .await
            .expect("insert failed");

        for (version, expected) in [("2.0.0", true), ("3.0.0", false)] {
            let result = already_approved(db, "flask", version)
                .await
                .expect("query failed");
            assert_eq!(result, expected, "version {version} match mismatch");
        }
    }

    /// `approve_version` inserts a new row and reports `Inserted`.
    #[tokio::test]
    #[serial]
    async fn test_approve_version_inserts_and_reports_inserted() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let outcome = approve_version(db, approval("requests", "2.32.0", "alice", Some("ok")))
            .await
            .expect("approve failed");

        assert_eq!(outcome, ApproveOutcome::Inserted);
        assert!(already_approved(db, "requests", "2.32.0").await.unwrap());
    }

    /// `approve_version` itself normalizes the package name — a caller that
    /// bypasses the CLI task (e.g. a future HTTP delivery mechanism) and
    /// passes a non-canonical name still ends up with a canonically-stored
    /// row, so approvals match the proxy filter regardless of entry point.
    #[tokio::test]
    #[serial]
    async fn test_approve_version_normalizes_package_name() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        approve_version(db, approval("Flask_Foo", "1.0.0", "alice", None))
            .await
            .expect("approve failed");

        assert!(
            already_approved(db, "flask-foo", "1.0.0").await.unwrap(),
            "the row must be stored under the canonical PEP 503 name"
        );
        assert!(
            !already_approved(db, "Flask_Foo", "1.0.0").await.unwrap(),
            "the row must not be stored under the raw, non-canonical name"
        );
    }

    /// Re-approving the same `(package, version)` reports `AlreadyApproved`
    /// and does not create a duplicate row (the unique-constraint arm).
    #[tokio::test]
    #[serial]
    async fn test_approve_version_duplicate_reports_already_approved() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        approve_version(db, approval("flask", "3.0.0", "alice", None))
            .await
            .expect("first approve failed");
        let outcome = approve_version(db, approval("flask", "3.0.0", "bob", None))
            .await
            .expect("second approve must be a clean no-op");

        assert_eq!(outcome, ApproveOutcome::AlreadyApproved);

        let count = package_approvals::Entity::find()
            .filter(package_approvals::Column::Package.eq("flask"))
            .filter(package_approvals::Column::Version.eq("3.0.0"))
            .count(db)
            .await
            .expect("count failed");
        assert_eq!(count, 1, "duplicate approve must not add a row");
    }

    async fn assert_propagates_db_error<T, F, Fut>(operation: &str, call: F)
    where
        F: FnOnce(sea_orm::DatabaseConnection) -> Fut,
        Fut: std::future::Future<Output = Result<T, sea_orm::DbErr>>,
    {
        let schemaless_db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite failed");
        assert!(
            call(schemaless_db).await.is_err(),
            "DB error must propagate from {operation}"
        );
    }

    /// `approve_version` propagates a non-unique-constraint DB error rather
    /// than misclassifying it as an idempotent no-op (bare schema-less `SQLite`).
    #[tokio::test]
    async fn test_approve_version_propagates_db_error() {
        assert_propagates_db_error("approve_version", |db| async move {
            approve_version(&db, approval("pkg", "1.0.0", "tester", None)).await
        })
        .await;
    }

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

    /// Each of the three required args (`package`, `version`, `by`), when
    /// omitted, makes `run()` return an error. One case per missing arg.
    #[tokio::test]
    #[serial]
    async fn test_run_missing_required_arg_returns_error() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        let cases = [
            ("package", vec![("version", "1.0.0"), ("by", "alice")]),
            ("version", vec![("package", "requests"), ("by", "alice")]),
            ("by", vec![("package", "requests"), ("version", "1.0.0")]),
        ];

        for (missing, supplied) in cases {
            let vars = task::Vars::from_cli_args(
                supplied
                    .into_iter()
                    .map(|(k, v)| (k.to_string(), v.to_string()))
                    .collect(),
            );

            let result = Approve.run(ctx, &vars).await;
            assert!(
                result.is_err(),
                "expected error for missing '{missing}' arg"
            );
        }
    }

    /// The task normalizes the package name (PEP 503) before persisting, so a
    /// non-canonical spelling like `Flask_Foo` is stored — and queryable — under
    /// the canonical `flask-foo` key that the proxy filter also uses.
    #[tokio::test]
    #[serial]
    async fn test_run_normalizes_package_name() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        let vars = task::Vars::from_cli_args(vec![
            ("package".to_string(), "Flask_Foo".to_string()),
            ("version".to_string(), "1.0.0".to_string()),
            ("by".to_string(), "alice".to_string()),
        ]);
        Approve.run(ctx, &vars).await.expect("task failed");

        assert!(
            already_approved(&ctx.db, "flask-foo", "1.0.0")
                .await
                .expect("query failed"),
            "approval must be stored under the normalized package key"
        );
        assert!(
            !already_approved(&ctx.db, "Flask_Foo", "1.0.0")
                .await
                .expect("query failed"),
            "the raw, non-normalized spelling must not be stored verbatim"
        );
    }

    /// `task()` returns correct metadata.
    #[test]
    fn test_task_info() {
        let info = Approve.task();
        assert_eq!(info.name, "approve");
        assert!(!info.detail.is_empty());
    }

    /// `already_approved` propagates a DB error (bare `SQLite` with no schema),
    /// exercising the `?` error arm in the count query.
    #[tokio::test]
    async fn test_already_approved_propagates_db_error() {
        assert_propagates_db_error("already_approved", |db| async move {
            already_approved(&db, "pkg", "1.0.0").await
        })
        .await;
    }

    /// `run()` propagates a DB error from the atomic `insert()` attempt when
    /// the failure is a genuine (non-unique-constraint) error.
    ///
    /// We give `run()` a `package_approvals` table that exists but is opened
    /// read-only (via the real migration's own schema builder, then reopened
    /// read-only), so the insert genuinely fails with a non-constraint
    /// "attempt to write a readonly database" error — a reason `sql_err()`
    /// does not classify as a unique violation — and the error must
    /// propagate rather than be swallowed.
    #[tokio::test]
    #[serial]
    async fn test_run_propagates_db_error_from_insert() {
        use migration::MigrationTrait;

        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let mut ctx = boot.app_context.clone();

        let path = std::env::temp_dir().join(format!(
            "depwarden-test-approve-insert-error-{}.sqlite",
            uuid::Uuid::new_v4().simple()
        ));
        let path = path.display();
        let rw = sea_orm::Database::connect(format!("sqlite://{path}?mode=rwc"))
            .await
            .expect("open read-write SQLite failed");
        migration::m20240101_000002_create_package_approvals::Migration
            .up(&migration::SchemaManager::new(&rw))
            .await
            .expect("migration failed");
        drop(rw);
        let db = sea_orm::Database::connect(format!("sqlite://{path}?mode=ro"))
            .await
            .expect("reopen read-only SQLite failed");

        ctx.db = db;

        let vars = task::Vars::from_cli_args(vec![
            ("package".to_string(), "testpkg".to_string()),
            ("version".to_string(), "1.0.0".to_string()),
            ("by".to_string(), "tester".to_string()),
        ]);

        let result = Approve.run(&ctx, &vars).await;
        assert!(
            result.is_err(),
            "non-unique-constraint DB error from insert must propagate through run()"
        );
        let err_msg = result.unwrap_err().to_string();
        assert!(
            err_msg.contains("failed to insert approval"),
            "error message should contain 'failed to insert approval', got: {err_msg}"
        );
    }

    /// `run()` propagates a non-conflict DB error from the atomic insert
    /// attempt when the table doesn't even exist (bare schema-less `SQLite`).
    /// This is not a unique-constraint violation, so `sql_err()` returns
    /// `None` and the error must propagate rather than be treated as an
    /// idempotent no-op.
    #[tokio::test]
    #[serial]
    async fn test_run_propagates_db_error_from_insert_on_missing_table() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let mut ctx = boot.app_context.clone();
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
            "DB error from the atomic insert attempt must propagate through run()"
        );
    }

    /// The unique-constraint-violation branch of `run()`'s atomic insert is
    /// reached directly: approving the same `(package, version)` twice must
    /// not error and must not create a duplicate row — this exercises the
    /// `sql_err()`-guarded match arm specifically (as opposed to
    /// `test_run_is_idempotent`, which only asserts the end-to-end outcome).
    #[tokio::test]
    #[serial]
    async fn test_run_conflict_branch_is_idempotent_no_op() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let ctx = &boot.app_context;

        crate::models::package_approvals::insert(
            &ctx.db,
            crate::models::package_approvals::NewApproval {
                package: "conflict-pkg",
                version: "1.0.0",
                approved_by: "alice",
                note: None,
            },
        )
        .await
        .expect("seed insert failed");

        let vars = task::Vars::from_cli_args(vec![
            ("package".to_string(), "conflict-pkg".to_string()),
            ("version".to_string(), "1.0.0".to_string()),
            ("by".to_string(), "bob".to_string()),
        ]);

        let result = Approve.run(ctx, &vars).await;
        assert!(
            result.is_ok(),
            "re-approving the same (package, version) must be a clean no-op, not an error"
        );

        let count = package_approvals::Entity::find()
            .filter(package_approvals::Column::Package.eq("conflict-pkg"))
            .filter(package_approvals::Column::Version.eq("1.0.0"))
            .count(&ctx.db)
            .await
            .expect("count query failed");
        assert_eq!(
            count, 1,
            "conflicting insert must not create a duplicate row"
        );
    }
}
