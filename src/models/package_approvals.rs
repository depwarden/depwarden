pub use crate::models::_entities::package_approvals::*;
use std::collections::HashSet;

use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};

/// Insert a new `package_approvals` row.
///
/// `version` must be an exact version string — there is no way to approve
/// every version of a package with a single row.
/// Returns the inserted `Model`.
pub async fn insert(
    db: &sea_orm::DatabaseConnection,
    package: &str,
    version: &str,
    approved_by: &str,
    note: Option<&str>,
) -> Result<Model, sea_orm::DbErr> {
    let active = ActiveModel {
        package: Set(package.to_owned()),
        version: Set(version.to_owned()),
        approved_by: Set(approved_by.to_owned()),
        approved_at: Set(chrono::Utc::now().naive_utc()),
        note: Set(note.map(str::to_owned)),
        ..Default::default()
    };
    active.insert(db).await
}

/// Find all approvals for a given package (any version).
pub async fn find_by_package(
    db: &sea_orm::DatabaseConnection,
    package: &str,
) -> Result<Vec<Model>, sea_orm::DbErr> {
    Entity::find()
        .filter(Column::Package.eq(package))
        .all(db)
        .await
}

/// Batch-check which of `versions` are manually approved for `package`, in a
/// single query.
///
/// Returns the subset of `versions` for which an exact `(package, version)`
/// approval row exists. There is no package-wide (blanket) approval — a
/// version not present in the returned set is simply not (yet) approved.
///
/// An empty `versions` slice short-circuits to an empty set without touching
/// the database.
// Concrete `HashSet<_>` return type is the simplest shape for callers
// (`filter.rs`, `list_pending.rs`) that just need membership checks;
// genericizing over the hasher would add noise for no benefit here.
#[allow(clippy::implicit_hasher)]
pub async fn find_approved(
    db: &sea_orm::DatabaseConnection,
    package: &str,
    versions: &[String],
) -> Result<HashSet<String>, sea_orm::DbErr> {
    if versions.is_empty() {
        return Ok(HashSet::new());
    }

    let rows = Entity::find()
        .filter(Column::Package.eq(package))
        .filter(Column::Version.is_in(versions.iter().cloned()))
        .all(db)
        .await?;

    Ok(rows.into_iter().map(|row| row.version).collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use loco_rs::boot::BootResult;
    use loco_rs::testing::prelude::*;
    use serial_test::serial;

    #[tokio::test]
    #[serial]
    async fn test_insert_with_specific_version() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let model = insert(
            db,
            "requests",
            "2.28.2",
            "alice",
            Some("reviewed and approved"),
        )
        .await
        .expect("insert failed");

        assert_eq!(model.package, "requests");
        assert_eq!(model.version, "2.28.2");
        assert_eq!(model.approved_by, "alice");
        assert_eq!(model.note, Some("reviewed and approved".to_owned()));
    }

    #[tokio::test]
    #[serial]
    async fn test_insert_requires_exact_version() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let model = insert(db, "certifi", "2024.6.2", "bob", None)
            .await
            .expect("insert failed");

        assert_eq!(model.package, "certifi");
        assert_eq!(
            model.version, "2024.6.2",
            "version must be the exact approved version"
        );
        assert_eq!(model.approved_by, "bob");
        assert!(model.note.is_none());

        // Verify it's persisted and queryable.
        let rows = find_by_package(db, "certifi").await.expect("query failed");

        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].version, "2024.6.2");
    }

    #[tokio::test]
    #[serial]
    async fn test_insert_without_note() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let model = insert(db, "urllib3", "1.26.18", "carol", None)
            .await
            .expect("insert failed");

        assert_eq!(model.package, "urllib3");
        assert_eq!(model.version, "1.26.18");
        assert_eq!(model.approved_by, "carol");
        assert!(model.note.is_none());
    }

    /// `find_by_package` returns an empty vec when no approvals exist for a package.
    #[tokio::test]
    #[serial]
    async fn test_find_by_package_returns_empty_for_unknown_package() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let rows = find_by_package(db, "no-such-package")
            .await
            .expect("query failed");

        assert!(rows.is_empty(), "expected no approvals for unknown package");
    }

    /// Multiple approvals for the same package are all returned by `find_by_package`.
    #[tokio::test]
    #[serial]
    async fn test_find_by_package_returns_all_rows() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        insert(db, "flask", "2.3.0", "alice", None)
            .await
            .expect("first insert failed");
        insert(db, "flask", "3.0.0", "bob", Some("audited"))
            .await
            .expect("second insert failed");
        // A different package — must not appear in results.
        insert(db, "werkzeug", "3.0.0", "carol", None)
            .await
            .expect("third insert failed");

        let rows = find_by_package(db, "flask").await.expect("query failed");

        assert_eq!(rows.len(), 2, "expected exactly 2 flask approvals");
        assert!(
            rows.iter().all(|r| r.package == "flask"),
            "all returned rows must belong to flask"
        );
    }

    /// `approved_at` is persisted and is not the epoch.
    #[tokio::test]
    #[serial]
    async fn test_approved_at_is_set_on_insert() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let model = insert(db, "six", "1.16.0", "dave", None)
            .await
            .expect("insert failed");

        let epoch = chrono::DateTime::from_timestamp(0, 0).unwrap().naive_utc();
        assert!(
            model.approved_at > epoch,
            "approved_at should be set to the current time, not the epoch"
        );
    }

    /// A second approval row for the same exact `(package, version)` pair is
    /// now rejected at the DB layer by the `UNIQUE(package, version)` index —
    /// approvals are idempotent: re-approving an already-approved version
    /// must not create a duplicate row.
    #[tokio::test]
    #[serial]
    async fn test_duplicate_approval_violates_unique_constraint() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        insert(db, "attrs", "23.1.0", "alice", None)
            .await
            .expect("first insert failed");

        let result = insert(db, "attrs", "23.1.0", "bob", Some("re-reviewed")).await;

        assert!(
            result.is_err(),
            "duplicate approvals for the same package+version must be rejected by the unique index"
        );
    }

    // -- find_approved --------------------------------------------------------

    /// `find_approved` returns only the subset of requested versions that
    /// have an approval row, resolved in a single query, excluding both a
    /// version that was never approved and one approved for a different
    /// package.
    #[tokio::test]
    #[serial]
    async fn test_find_approved_returns_found_subset() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        insert(db, "pandas", "2.1.0", "alice", None)
            .await
            .expect("insert failed");
        insert(db, "pandas", "2.2.0", "bob", None)
            .await
            .expect("insert failed");
        // Different package, same version string — must not leak into result.
        insert(db, "polars", "2.3.0", "carol", None)
            .await
            .expect("insert failed");

        let versions = vec![
            "2.1.0".to_string(),
            "2.2.0".to_string(),
            "2.3.0".to_string(), // not approved for pandas
        ];

        let found = find_approved(db, "pandas", &versions)
            .await
            .expect("query failed");

        assert_eq!(found.len(), 2);
        assert!(found.contains("2.1.0"));
        assert!(found.contains("2.2.0"));
        assert!(!found.contains("2.3.0"));
    }

    /// An empty `versions` slice returns an empty set without querying the DB.
    #[tokio::test]
    #[serial]
    async fn test_find_approved_empty_input_returns_empty_set() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let found = find_approved(db, "anypkg", &[])
            .await
            .expect("query failed");

        assert!(found.is_empty());
    }

    /// `find_approved` propagates a DB error (bare `SQLite` with no schema).
    #[tokio::test]
    async fn test_find_approved_propagates_db_error() {
        // No migrations run → "no such table: package_approvals" → DbErr.
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite failed");

        let versions = vec!["1.0.0".to_string()];
        let result = find_approved(&db, "pkg", &versions).await;

        assert!(
            result.is_err(),
            "DB error must propagate from find_approved"
        );
    }
}
