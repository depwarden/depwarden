pub use crate::models::_entities::package_versions::*;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};

/// Insert a new `package_versions` row.
///
/// Returns the inserted `Model`.
pub async fn insert(
    db: &sea_orm::DatabaseConnection,
    package: &str,
    version: &str,
    uploaded_at: chrono::NaiveDateTime,
) -> Result<Model, sea_orm::DbErr> {
    let active = ActiveModel {
        package: Set(package.to_owned()),
        version: Set(version.to_owned()),
        uploaded_at: Set(uploaded_at),
        created_at: Set(chrono::Utc::now().naive_utc()),
        ..Default::default()
    };
    active.insert(db).await
}

/// Find a row by `(package, version)`.
pub async fn find_by_package_version(
    db: &sea_orm::DatabaseConnection,
    package: &str,
    version: &str,
) -> Result<Option<Model>, sea_orm::DbErr> {
    Entity::find()
        .filter(Column::Package.eq(package))
        .filter(Column::Version.eq(version))
        .one(db)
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
    async fn test_insert_and_query() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let uploaded_at =
            chrono::NaiveDateTime::parse_from_str("2024-01-15 10:00:00", "%Y-%m-%d %H:%M:%S")
                .unwrap();

        let model = insert(db, "requests", "2.28.2", uploaded_at)
            .await
            .expect("insert failed");

        assert_eq!(model.package, "requests");
        assert_eq!(model.version, "2.28.2");
        assert_eq!(model.uploaded_at, uploaded_at);

        let found = find_by_package_version(db, "requests", "2.28.2")
            .await
            .expect("query failed");

        assert!(found.is_some(), "expected row not found");
        let found = found.unwrap();
        assert_eq!(found.id, model.id);
        assert_eq!(found.package, "requests");
        assert_eq!(found.version, "2.28.2");
    }

    #[tokio::test]
    #[serial]
    async fn test_unique_constraint_on_package_version() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let uploaded_at =
            chrono::NaiveDateTime::parse_from_str("2024-01-15 10:00:00", "%Y-%m-%d %H:%M:%S")
                .unwrap();

        insert(db, "numpy", "1.24.0", uploaded_at)
            .await
            .expect("first insert failed");

        let result = insert(db, "numpy", "1.24.0", uploaded_at).await;

        assert!(
            result.is_err(),
            "expected unique constraint violation, got Ok"
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_find_returns_none_for_missing_row() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let found = find_by_package_version(db, "nonexistent-pkg", "0.0.0")
            .await
            .expect("query failed");

        assert!(found.is_none());
    }

    /// The unique constraint is on (package, version) together — different versions
    /// of the same package must be allowed.
    #[tokio::test]
    #[serial]
    async fn test_same_package_different_version_is_allowed() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let uploaded_at =
            chrono::NaiveDateTime::parse_from_str("2024-01-15 10:00:00", "%Y-%m-%d %H:%M:%S")
                .unwrap();

        insert(db, "scipy", "1.10.0", uploaded_at)
            .await
            .expect("first insert failed");

        let result = insert(db, "scipy", "1.11.0", uploaded_at).await;

        assert!(
            result.is_ok(),
            "different versions of the same package should not conflict"
        );
    }

    /// `created_at` is set automatically and is not the epoch.
    #[tokio::test]
    #[serial]
    async fn test_created_at_is_set_on_insert() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let uploaded_at =
            chrono::NaiveDateTime::parse_from_str("2024-01-15 10:00:00", "%Y-%m-%d %H:%M:%S")
                .unwrap();

        let model = insert(db, "pillow", "10.0.0", uploaded_at)
            .await
            .expect("insert failed");

        // created_at must be a recent timestamp, not the epoch (default zero).
        let epoch = chrono::DateTime::from_timestamp(0, 0).unwrap().naive_utc();
        assert!(
            model.created_at > epoch,
            "created_at should be set to the current time, not the epoch"
        );
    }
}
