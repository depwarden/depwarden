pub use crate::models::_entities::package_versions::*;
use std::collections::HashMap;

use sea_orm::{ActiveModelTrait, ActiveValue::Set, ColumnTrait, EntityTrait, QueryFilter};

/// Insert a new `package_versions` row.
///
/// Returns the inserted `Model`.
///
/// # Errors
///
/// Returns the `SeaORM` `DbErr` if the INSERT fails (e.g. a `(package, version)`
/// unique-constraint violation or any other database error).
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
///
/// # Errors
///
/// Returns the `SeaORM` `DbErr` if the SELECT query fails.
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

/// Batch-resolve upload times for many `versions` of `package` in a single query.
///
/// Returns a map from version string to its `uploaded_at` timestamp, containing
/// only the versions that were found — callers should treat any version absent
/// from the returned map as "unknown" (same semantics as a `None` result from
/// [`find_by_package_version`] for that version).
///
/// An empty `versions` slice short-circuits to an empty map without touching
/// the database.
///
/// # Errors
///
/// Returns the `SeaORM` `DbErr` if the SELECT query fails.
// Concrete `HashMap<_, _>` return type is the simplest shape for callers
// (`filter.rs`, `list_pending.rs`) that just need lookups; genericizing over
pub async fn find_upload_times(
    db: &sea_orm::DatabaseConnection,
    package: &str,
    versions: &[String],
) -> Result<HashMap<String, chrono::NaiveDateTime>, sea_orm::DbErr> {
    if versions.is_empty() {
        return Ok(HashMap::new());
    }

    let rows = Entity::find()
        .filter(Column::Package.eq(package))
        .filter(Column::Version.is_in(versions.iter().cloned()))
        .all(db)
        .await?;

    Ok(rows
        .into_iter()
        .map(|row| (row.version, row.uploaded_at))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use loco_rs::boot::BootResult;
    use loco_rs::testing::prelude::*;
    use serial_test::serial;

    /// A fixed, non-epoch upload timestamp shared by the insert tests.
    fn sample_time() -> chrono::NaiveDateTime {
        chrono::NaiveDateTime::parse_from_str("2024-01-15 10:00:00", "%Y-%m-%d %H:%M:%S").unwrap()
    }

    #[tokio::test]
    #[serial]
    async fn test_insert_and_query() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let uploaded_at = sample_time();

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

    /// The unique constraint is on `(package, version)` together: re-inserting the
    /// same version conflicts, while a different version of the same package does
    /// not.
    #[tokio::test]
    #[serial]
    async fn test_unique_constraint_on_package_version() {
        struct Case {
            package: &'static str,
            first: &'static str,
            second: &'static str,
            second_ok: bool,
            msg: &'static str,
        }

        let cases = [
            Case {
                package: "numpy",
                first: "1.24.0",
                second: "1.24.0",
                second_ok: false,
                msg: "duplicate (package, version) must violate the unique constraint",
            },
            Case {
                package: "scipy",
                first: "1.10.0",
                second: "1.11.0",
                second_ok: true,
                msg: "different versions of the same package must not conflict",
            },
        ];

        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;
        let uploaded_at = sample_time();

        for case in cases {
            insert(db, case.package, case.first, uploaded_at)
                .await
                .expect("first insert failed");

            let result = insert(db, case.package, case.second, uploaded_at).await;

            assert_eq!(result.is_ok(), case.second_ok, "{}", case.msg);
        }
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

    /// `created_at` is set automatically and is not the epoch.
    #[tokio::test]
    #[serial]
    async fn test_created_at_is_set_on_insert() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let uploaded_at = sample_time();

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

    // -- find_upload_times ---------------------------------------------------

    /// `find_upload_times` returns only the subset of requested versions that
    /// exist, resolved in a single query, and leaves out both the version that
    /// was never inserted and the version that belongs to a different package.
    #[tokio::test]
    #[serial]
    async fn test_find_upload_times_returns_found_subset() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let t1 = chrono::NaiveDateTime::parse_from_str("2024-01-01 00:00:00", "%Y-%m-%d %H:%M:%S")
            .unwrap();
        let t2 = chrono::NaiveDateTime::parse_from_str("2024-02-02 00:00:00", "%Y-%m-%d %H:%M:%S")
            .unwrap();

        insert(db, "django", "4.2.0", t1)
            .await
            .expect("insert failed");
        insert(db, "django", "5.0.0", t2)
            .await
            .expect("insert failed");
        // Different package — must never show up in the result even though the
        // version string is requested below.
        insert(db, "flask", "4.2.0", t1)
            .await
            .expect("insert failed");

        let versions = vec![
            "4.2.0".to_string(),
            "5.0.0".to_string(),
            "999.0.0".to_string(), // never inserted for django
        ];

        let found = find_upload_times(db, "django", &versions)
            .await
            .expect("query failed");

        assert_eq!(found.len(), 2, "only the two existing django versions");
        assert_eq!(found.get("4.2.0"), Some(&t1));
        assert_eq!(found.get("5.0.0"), Some(&t2));
        assert!(!found.contains_key("999.0.0"));
    }

    /// An empty `versions` slice returns an empty map without querying the DB.
    #[tokio::test]
    #[serial]
    async fn test_find_upload_times_empty_input_returns_empty_map() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let found = find_upload_times(db, "anypkg", &[])
            .await
            .expect("query failed");

        assert!(found.is_empty());
    }

    /// `find_upload_times` propagates a DB error (bare `SQLite` with no schema).
    #[tokio::test]
    async fn test_find_upload_times_propagates_db_error() {
        // No migrations run → "no such table: package_versions" → DbErr.
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite failed");

        let versions = vec!["1.0.0".to_string()];
        let result = find_upload_times(&db, "pkg", &versions).await;

        assert!(
            result.is_err(),
            "DB error must propagate from find_upload_times"
        );
    }
}
