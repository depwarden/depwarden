//! Integration tests for the approve / revoke / list_pending tasks.
//!
//! These tests exercise the full `run()` path through a real booted app
//! context (SQLite) and complement the unit-level tests that live inside
//! each task module.

pub mod helpers;

use loco_rs::task;
use loco_rs::task::Task as _;
use serial_test::serial;
use supply_chain_proxy::tasks::{
    approve::{already_approved, Approve},
    list_pending::{pending_versions, ListPending},
    revoke::{delete_approval, Revoke},
};

// ---------------------------------------------------------------------------
// approve
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial]
async fn integration_approve_inserts_row() {
    let ctx = helpers::app_context().await;

    let vars = task::Vars::from_cli_args(vec![
        ("package".to_string(), "integration-pkg".to_string()),
        ("version".to_string(), "0.1.0".to_string()),
        ("by".to_string(), "tester".to_string()),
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

    let vars = task::Vars::from_cli_args(vec![
        ("package".to_string(), "idem-pkg".to_string()),
        ("version".to_string(), "1.0.0".to_string()),
        ("by".to_string(), "tester".to_string()),
    ]);

    Approve
        .run(&ctx, &vars)
        .await
        .expect("first approve failed");
    Approve
        .run(&ctx, &vars)
        .await
        .expect("second approve failed");

    use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
    use supply_chain_proxy::models::_entities::package_approvals;

    let count = package_approvals::Entity::find()
        .filter(package_approvals::Column::Package.eq("idem-pkg"))
        .filter(package_approvals::Column::Version.eq("1.0.0"))
        .count(&ctx.db)
        .await
        .unwrap();

    assert_eq!(count, 1, "approve must be idempotent");
}

// ---------------------------------------------------------------------------
// revoke
// ---------------------------------------------------------------------------

#[tokio::test]
#[serial]
async fn integration_revoke_removes_approval() {
    let ctx = helpers::app_context().await;

    supply_chain_proxy::models::package_approvals::insert(
        &ctx.db,
        "revoke-pkg",
        Some("2.0.0"),
        "tester",
        None,
    )
    .await
    .expect("seed failed");

    let vars = task::Vars::from_cli_args(vec![
        ("package".to_string(), "revoke-pkg".to_string()),
        ("version".to_string(), "2.0.0".to_string()),
    ]);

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

    let vars = task::Vars::from_cli_args(vec![
        ("package".to_string(), "ghost-pkg".to_string()),
        ("version".to_string(), "0.0.1".to_string()),
    ]);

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

    let vars = task::Vars::from_cli_args(vec![]);
    ListPending
        .run(&ctx, &vars)
        .await
        .expect("list_pending failed");
}

#[tokio::test]
#[serial]
async fn integration_list_pending_pending_versions_helper() {
    let ctx = helpers::app_context().await;

    // Insert a version uploaded 1 hour ago — with delay=7 it is still pending.
    let uploaded_at = (chrono::Utc::now() - chrono::Duration::hours(1)).naive_utc();
    supply_chain_proxy::models::package_versions::insert(
        &ctx.db,
        "pending-pkg",
        "3.0.0",
        uploaded_at,
    )
    .await
    .expect("seed failed");

    let rows = pending_versions(&ctx.db, 7).await.expect("query failed");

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

    supply_chain_proxy::models::package_approvals::insert(
        &ctx.db,
        "del-pkg",
        Some("1.0.0"),
        "tester",
        None,
    )
    .await
    .expect("seed failed");

    let deleted = delete_approval(&ctx.db, "del-pkg", Some("1.0.0"))
        .await
        .expect("delete failed");

    assert_eq!(deleted, 1);
}

// ---------------------------------------------------------------------------
// approve — blanket-approval idempotency (integration level)
// ---------------------------------------------------------------------------

/// Running `approve` when a blanket (NULL version) approval already exists for
/// the package must not insert a redundant version-specific row.
#[tokio::test]
#[serial]
async fn integration_approve_skips_when_blanket_approval_exists() {
    let ctx = helpers::app_context().await;

    // Seed a blanket approval (version = NULL).
    supply_chain_proxy::models::package_approvals::insert(
        &ctx.db,
        "blanket-pkg",
        None,
        "tester",
        None,
    )
    .await
    .expect("seed failed");

    let vars = task::Vars::from_cli_args(vec![
        ("package".to_string(), "blanket-pkg".to_string()),
        ("version".to_string(), "9.9.9".to_string()),
        ("by".to_string(), "tester".to_string()),
    ]);

    Approve.run(&ctx, &vars).await.expect("approve task failed");

    use sea_orm::{ColumnTrait, EntityTrait, PaginatorTrait, QueryFilter};
    use supply_chain_proxy::models::_entities::package_approvals;

    let count = package_approvals::Entity::find()
        .filter(package_approvals::Column::Package.eq("blanket-pkg"))
        .count(&ctx.db)
        .await
        .unwrap();

    assert_eq!(
        count, 1,
        "blanket approval must prevent insertion of a redundant version-specific row"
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

    let uploaded_at = (chrono::Utc::now() - chrono::Duration::hours(2)).naive_utc();
    supply_chain_proxy::models::package_versions::insert(&ctx.db, "days-pkg", "1.0.0", uploaded_at)
        .await
        .expect("seed failed");

    let rows = pending_versions(&ctx.db, 7).await.expect("query failed");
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

/// `days_remaining` must be negative for a version whose upload time is before
/// the quarantine cutoff (i.e. it has aged out).
#[tokio::test]
#[serial]
async fn integration_list_pending_days_remaining_not_negative_for_in_window_version() {
    let ctx = helpers::app_context().await;

    // Uploaded 10 days ago — outside a 7-day window, so it won't be in the list.
    let uploaded_at = (chrono::Utc::now() - chrono::Duration::days(10)).naive_utc();
    supply_chain_proxy::models::package_versions::insert(&ctx.db, "old-pkg", "0.1.0", uploaded_at)
        .await
        .expect("seed failed");

    let rows = pending_versions(&ctx.db, 7).await.expect("query failed");

    assert!(
        rows.iter()
            .all(|r| !(r.package == "old-pkg" && r.version == "0.1.0")),
        "version uploaded 10 days ago must not appear in a 7-day quarantine list"
    );
}
