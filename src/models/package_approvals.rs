pub use crate::models::_entities::package_approvals::*;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};

/// Insert a new `package_approvals` row.
///
/// `version` may be `None` to approve all versions of a package.
/// Returns the inserted `Model`.
pub async fn insert(
    db: &sea_orm::DatabaseConnection,
    package: &str,
    version: Option<&str>,
    approved_by: &str,
    note: Option<&str>,
) -> Result<Model, sea_orm::DbErr> {
    let active = ActiveModel {
        package: Set(package.to_owned()),
        version: Set(version.map(str::to_owned)),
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
            Some("2.28.2"),
            "alice",
            Some("reviewed and approved"),
        )
        .await
        .expect("insert failed");

        assert_eq!(model.package, "requests");
        assert_eq!(model.version, Some("2.28.2".to_owned()));
        assert_eq!(model.approved_by, "alice");
        assert_eq!(model.note, Some("reviewed and approved".to_owned()));
    }

    #[tokio::test]
    #[serial]
    async fn test_insert_with_null_version_approves_all_versions() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let model = insert(db, "certifi", None, "bob", None)
            .await
            .expect("insert failed");

        assert_eq!(model.package, "certifi");
        assert!(
            model.version.is_none(),
            "version should be NULL for blanket approval"
        );
        assert_eq!(model.approved_by, "bob");
        assert!(model.note.is_none());

        // Verify it's persisted and queryable.
        let rows = find_by_package(db, "certifi").await.expect("query failed");

        assert_eq!(rows.len(), 1);
        assert!(rows[0].version.is_none());
    }

    #[tokio::test]
    #[serial]
    async fn test_insert_without_note() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let model = insert(db, "urllib3", Some("1.26.18"), "carol", None)
            .await
            .expect("insert failed");

        assert_eq!(model.package, "urllib3");
        assert_eq!(model.version, Some("1.26.18".to_owned()));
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

        insert(db, "flask", Some("2.3.0"), "alice", None)
            .await
            .expect("first insert failed");
        insert(db, "flask", Some("3.0.0"), "bob", Some("audited"))
            .await
            .expect("second insert failed");
        // A different package — must not appear in results.
        insert(db, "werkzeug", Some("3.0.0"), "carol", None)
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

        let model = insert(db, "six", None, "dave", None)
            .await
            .expect("insert failed");

        let epoch = chrono::DateTime::from_timestamp(0, 0).unwrap().naive_utc();
        assert!(
            model.approved_at > epoch,
            "approved_at should be set to the current time, not the epoch"
        );
    }

    /// The same package+version pair can have multiple approval rows
    /// (approvals are not unique-constrained).
    #[tokio::test]
    #[serial]
    async fn test_duplicate_approval_is_allowed() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        insert(db, "attrs", Some("23.1.0"), "alice", None)
            .await
            .expect("first insert failed");

        let result = insert(db, "attrs", Some("23.1.0"), "bob", Some("re-reviewed")).await;

        assert!(
            result.is_ok(),
            "duplicate approvals for the same package+version should be permitted"
        );
    }
}
