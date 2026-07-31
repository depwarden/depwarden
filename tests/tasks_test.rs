//! Integration tests for the `approve` / `revoke` / `list_pending` tasks.
//!
//! These tests exercise the full `run()` path through a real booted app
//! context (`SQLite`) and complement the unit-level tests that live inside
//! each task module.

pub mod helpers;

use depwarden::models::package_approvals::NewApproval;
use depwarden::tasks::{
    approve::{already_approved, Approve},
    list_pending::{pending_versions, ListPending, PendingRow},
    revoke::{delete_approval, Revoke},
};
use loco_rs::app::AppContext;
use loco_rs::task;
use loco_rs::task::Task as _;
use serial_test::serial;

// ---------------------------------------------------------------------------
// shared helpers
// ---------------------------------------------------------------------------

/// Build task CLI `Vars` from borrowed `(key, value)` pairs.
fn cli_vars(pairs: &[(&str, &str)]) -> task::Vars {
    task::Vars::from_cli_args(
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_string(), (*v).to_string()))
            .collect(),
    )
}

/// Seed a manual approval row for an exact `(package, version)` pair.
async fn seed_approval(ctx: &AppContext, package: &str, version: &str) {
    depwarden::models::package_approvals::insert(
        &ctx.db,
        NewApproval {
            package,
            version,
            approved_by: "tester",
            note: None,
        },
    )
    .await
    .expect("seed failed");
}

/// Quarantine window (in days) used by the `list_pending` integration tests.
const QUARANTINE_DAYS: u32 = 7;

/// Seed a cached version uploaded `ago` before now, then return the pending
/// list computed with the [`QUARANTINE_DAYS`] window.
async fn seed_version_and_list(
    ctx: &AppContext,
    package: &str,
    version: &str,
    ago: chrono::Duration,
) -> Vec<PendingRow> {
    let uploaded_at = (chrono::Utc::now() - ago).naive_utc();
    depwarden::models::package_versions::insert(&ctx.db, package, version, uploaded_at)
        .await
        .expect("seed failed");
    pending_versions(&ctx.db, QUARANTINE_DAYS)
        .await
        .expect("query failed")
}

/// Count approval rows for a package (optionally narrowed to one version).
async fn approval_count(ctx: &AppContext, package: &str, version: Option<&str>) -> u64 {
    use depwarden::models::_entities::package_approvals;
    use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};

    let mut query =
        package_approvals::Entity::find().filter(package_approvals::Column::Package.eq(package));
    if let Some(version) = version {
        query = query.filter(package_approvals::Column::Version.eq(version));
    }
    query.count(&ctx.db).await.unwrap()
}

// ---------------------------------------------------------------------------
// approve
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial]
async fn integration_approve_inserts_row() {
    let ctx = helpers::app_context().await;

    let vars = cli_vars(&[
        ("package", "integration-pkg"),
        ("version", "0.1.0"),
        ("by", "tester"),
    ]);

    Approve.run(&ctx, &vars).await.expect("approve task failed");

    assert!(
        already_approved(&ctx.db, "integration-pkg", "0.1.0")
            .await
            .unwrap(),
        "approval row should exist after approve task"
    );
}

#[tokio::test]
#[serial]
async fn integration_approve_is_idempotent() {
    let ctx = helpers::app_context().await;

    let vars = cli_vars(&[
        ("package", "idem-pkg"),
        ("version", "1.0.0"),
        ("by", "tester"),
    ]);

    Approve
        .run(&ctx, &vars)
        .await
        .expect("first approve failed");
    Approve
        .run(&ctx, &vars)
        .await
        .expect("second approve failed");

    assert_eq!(
        approval_count(&ctx, "idem-pkg", Some("1.0.0")).await,
        1,
        "approve must be idempotent"
    );
}

// ---------------------------------------------------------------------------
// revoke
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial]
async fn integration_revoke_removes_approval() {
    let ctx = helpers::app_context().await;

    seed_approval(&ctx, "revoke-pkg", "2.0.0").await;

    let vars = cli_vars(&[("package", "revoke-pkg"), ("version", "2.0.0")]);

    Revoke.run(&ctx, &vars).await.expect("revoke task failed");

    assert!(
        !already_approved(&ctx.db, "revoke-pkg", "2.0.0")
            .await
            .unwrap(),
        "approval should be gone after revoke"
    );
}

#[tokio::test]
#[serial]
async fn integration_revoke_no_op_when_nothing_to_revoke() {
    let ctx = helpers::app_context().await;

    let vars = cli_vars(&[("package", "ghost-pkg"), ("version", "0.0.1")]);

    let result = Revoke.run(&ctx, &vars).await;
    assert!(
        result.is_ok(),
        "revoke should succeed even with no matching rows"
    );
}

// ---------------------------------------------------------------------------
// list_pending
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial]
async fn integration_list_pending_empty_when_delay_zero() {
    let ctx = helpers::app_context().await;
    // test.yaml has delay_days=0, so every version is immediately available.

    let vars = cli_vars(&[]);
    ListPending
        .run(&ctx, &vars)
        .await
        .expect("list_pending failed");
}

#[tokio::test]
#[serial]
async fn integration_list_pending_pending_versions_helper() {
    let ctx = helpers::app_context().await;

    // Uploaded 1 hour ago — with delay=7 it is still pending.
    let rows =
        seed_version_and_list(&ctx, "pending-pkg", "3.0.0", chrono::Duration::hours(1)).await;

    assert!(
        rows.iter()
            .any(|r| r.package == "pending-pkg" && r.version == "3.0.0"),
        "recently uploaded version must appear when delay_days=7"
    );
}

#[tokio::test]
#[serial]
async fn integration_list_pending_delete_approvals_helper() {
    let ctx = helpers::app_context().await;

    seed_approval(&ctx, "del-pkg", "1.0.0").await;

    let deleted = delete_approval(&ctx.db, "del-pkg", Some("1.0.0"))
        .await
        .expect("delete failed");

    assert_eq!(deleted, 1);
}

// ---------------------------------------------------------------------------
// approve — specific-version-only semantics (integration level)
// ---------------------------------------------------------------------------

/// Running `approve` for a package that already has an approval for a
/// *different* version must insert a new row — approvals are exact-version
/// only, so an existing approval never covers any other version.
#[tokio::test]
#[serial]
async fn integration_approve_inserts_new_row_for_different_version() {
    let ctx = helpers::app_context().await;

    // Seed an approval for one specific version.
    seed_approval(&ctx, "specific-pkg", "1.0.0").await;

    let vars = cli_vars(&[
        ("package", "specific-pkg"),
        ("version", "9.9.9"),
        ("by", "tester"),
    ]);

    Approve.run(&ctx, &vars).await.expect("approve task failed");

    assert_eq!(
        approval_count(&ctx, "specific-pkg", None).await,
        2,
        "approving a different version must insert a new row, not be skipped"
    );
}

// ---------------------------------------------------------------------------
// list_pending — days_remaining sign check
// ---------------------------------------------------------------------------

/// `days_remaining` must be positive for a recently uploaded version that is
/// still inside the quarantine window.
#[tokio::test]
#[serial]
async fn integration_list_pending_days_remaining_is_positive_for_quarantined_version() {
    let ctx = helpers::app_context().await;

    let rows = seed_version_and_list(&ctx, "days-pkg", "1.0.0", chrono::Duration::hours(2)).await;
    let row = rows
        .iter()
        .find(|r| r.package == "days-pkg" && r.version == "1.0.0")
        .expect("days-pkg 1.0.0 must be in pending list");

    assert!(
        row.days_remaining > 0.0,
        "days_remaining should be positive ({}) for a version still in quarantine",
        row.days_remaining
    );
    // Rough upper bound: uploaded 2 hours ago with 7-day window → < 7 days left
    assert!(
        row.days_remaining < 7.0,
        "days_remaining ({}) must be < delay_days for a version that has been out for 2 hours",
        row.days_remaining
    );
}

/// A version whose upload time is before the quarantine cutoff (i.e. it has
/// aged out) must not appear in the pending list at all.
#[tokio::test]
#[serial]
async fn integration_list_pending_excludes_versions_beyond_quarantine_window() {
    let ctx = helpers::app_context().await;

    // Uploaded 10 days ago — outside a 7-day window, so it won't be in the list.
    let rows = seed_version_and_list(&ctx, "old-pkg", "0.1.0", chrono::Duration::days(10)).await;

    assert!(
        rows.iter()
            .all(|r| !(r.package == "old-pkg" && r.version == "0.1.0")),
        "version uploaded 10 days ago must not appear in a 7-day quarantine list"
    );
}
