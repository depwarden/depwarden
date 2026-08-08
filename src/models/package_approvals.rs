pub use crate::models::_entities::package_approvals::*;
use std::collections::{HashMap, HashSet};

use sea_orm::{
    ActiveModelTrait, ActiveValue::Set, ColumnTrait, Condition, EntityTrait, QueryFilter,
};

/// The details of a manual approval to insert.
///
/// Groups the row's business fields into one value so `insert` stays a
/// two-argument call (connection + data) instead of a long positional list.
/// `version` must be an exact version string — there is no way to approve
/// every version of a package with a single row.
#[derive(Debug, Clone, Copy)]
pub struct NewApproval<'a> {
    pub package: &'a str,
    pub version: &'a str,
    pub approved_by: &'a str,
    pub note: Option<&'a str>,
}

/// Insert a new `package_approvals` row from a [`NewApproval`].
///
/// Returns the inserted `Model`.
///
/// # Errors
///
/// Returns the `SeaORM` `DbErr` if the INSERT fails (e.g. a `(package, version)`
/// unique-constraint violation or any other database error).
pub async fn insert(
    db: &sea_orm::DatabaseConnection,
    approval: NewApproval<'_>,
) -> Result<Model, sea_orm::DbErr> {
    let active = ActiveModel {
        package: Set(approval.package.to_owned()),
        version: Set(approval.version.to_owned()),
        approved_by: Set(approval.approved_by.to_owned()),
        approved_at: Set(chrono::Utc::now().naive_utc()),
        note: Set(approval.note.map(str::to_owned)),
        ..Default::default()
    };
    active.insert(db).await
}

/// Find all approvals for a given package (any version).
///
/// # Errors
///
/// Returns the `SeaORM` `DbErr` if the SELECT query fails.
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
///
/// # Errors
///
/// Returns the `SeaORM` `DbErr` if the SELECT query fails.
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

/// Batched form of [`find_approved`] for multiple packages in one query.
///
/// Builds a single `WHERE (package = p1 AND version IN (...)) OR (package =
/// p2 AND version IN (...)) OR ...` — each package's versions stay scoped to
/// that package's own `AND` branch, so a version approved for one package can
/// never be mistaken for an approval of the same version string under a
/// different package (no cross-package leakage), exactly as the per-package
/// [`find_approved`] guarantees, but in one round trip instead of one per
/// package.
///
/// Packages absent from the returned map have no approved versions.
///
/// # Errors
///
/// Returns the `SeaORM` `DbErr` if the SELECT query fails.
pub async fn find_approved_batch<S: std::hash::BuildHasher>(
    db: &sea_orm::DatabaseConnection,
    versions_by_package: &HashMap<String, Vec<String>, S>,
) -> Result<HashMap<String, HashSet<String>>, sea_orm::DbErr> {
    if versions_by_package.values().all(Vec::is_empty) {
        return Ok(HashMap::new());
    }

    let condition =
        versions_by_package
            .iter()
            .fold(Condition::any(), |condition, (package, versions)| {
                condition.add(
                    Condition::all()
                        .add(Column::Package.eq(package.as_str()))
                        .add(Column::Version.is_in(versions.iter().cloned())),
                )
            });

    let rows = Entity::find().filter(condition).all(db).await?;

    let mut approved_by_package: HashMap<String, HashSet<String>> = HashMap::new();
    for row in rows {
        approved_by_package
            .entry(row.package)
            .or_default()
            .insert(row.version);
    }
    Ok(approved_by_package)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::App;
    use loco_rs::boot::BootResult;
    use loco_rs::testing::prelude::*;
    use serial_test::serial;

    type Fields<'a> = (&'a str, &'a str, &'a str, Option<&'a str>);

    fn fields(model: &Model) -> Fields<'_> {
        (
            &model.package,
            &model.version,
            &model.approved_by,
            model.note.as_deref(),
        )
    }

    #[tokio::test]
    #[serial]
    async fn test_insert_persists_all_fields() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let cases = [
            NewApproval {
                package: "requests",
                version: "2.28.2",
                approved_by: "alice",
                note: Some("reviewed and approved"),
            },
            NewApproval {
                package: "urllib3",
                version: "1.26.18",
                approved_by: "carol",
                note: None,
            },
        ];

        for case in cases {
            let model = insert(db, case).await.expect("insert failed");
            assert_eq!(
                fields(&model),
                (case.package, case.version, case.approved_by, case.note),
                "inserted row must round-trip every field for {case:?}"
            );
        }
    }

    #[tokio::test]
    #[serial]
    async fn test_insert_requires_exact_version() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        insert(
            db,
            NewApproval {
                package: "certifi",
                version: "2024.6.2",
                approved_by: "bob",
                note: None,
            },
        )
        .await
        .expect("insert failed");

        let rows = find_by_package(db, "certifi").await.expect("query failed");
        let versions: Vec<&str> = rows.iter().map(|r| r.version.as_str()).collect();

        assert_eq!(
            versions,
            vec!["2024.6.2"],
            "approval must persist under the exact approved version"
        );
    }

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

    #[tokio::test]
    #[serial]
    async fn test_find_by_package_returns_all_rows() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        for case in [
            NewApproval {
                package: "flask",
                version: "2.3.0",
                approved_by: "alice",
                note: None,
            },
            NewApproval {
                package: "flask",
                version: "3.0.0",
                approved_by: "bob",
                note: Some("audited"),
            },
            NewApproval {
                package: "werkzeug",
                version: "3.0.0",
                approved_by: "carol",
                note: None,
            },
        ] {
            insert(db, case).await.expect("insert failed");
        }

        let rows = find_by_package(db, "flask").await.expect("query failed");
        let mut versions: Vec<&str> = rows.iter().map(|r| r.version.as_str()).collect();
        versions.sort_unstable();

        assert_eq!(
            versions,
            vec!["2.3.0", "3.0.0"],
            "exactly the two flask approvals must be returned"
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_approved_at_is_set_on_insert() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let model = insert(
            db,
            NewApproval {
                package: "six",
                version: "1.16.0",
                approved_by: "dave",
                note: None,
            },
        )
        .await
        .expect("insert failed");

        let epoch = chrono::DateTime::from_timestamp(0, 0).unwrap().naive_utc();
        assert!(
            model.approved_at > epoch,
            "approved_at should be set to the current time, not the epoch"
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_duplicate_approval_violates_unique_constraint() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let first = NewApproval {
            package: "attrs",
            version: "23.1.0",
            approved_by: "alice",
            note: None,
        };
        insert(db, first).await.expect("first insert failed");

        let result = insert(
            db,
            NewApproval {
                approved_by: "bob",
                note: Some("re-reviewed"),
                ..first
            },
        )
        .await;

        assert!(
            result.is_err(),
            "duplicate approvals for the same package+version must be rejected by the unique index"
        );
    }

    #[tokio::test]
    #[serial]
    async fn test_find_approved_returns_found_subset() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        for case in [
            NewApproval {
                package: "pandas",
                version: "2.1.0",
                approved_by: "alice",
                note: None,
            },
            NewApproval {
                package: "pandas",
                version: "2.2.0",
                approved_by: "bob",
                note: None,
            },
            NewApproval {
                package: "polars",
                version: "2.3.0",
                approved_by: "carol",
                note: None,
            },
        ] {
            insert(db, case).await.expect("insert failed");
        }

        let versions = vec![
            "2.1.0".to_string(),
            "2.2.0".to_string(),
            "2.3.0".to_string(),
        ];

        let found = find_approved(db, "pandas", &versions)
            .await
            .expect("query failed");
        let mut found: Vec<String> = found.into_iter().collect();
        found.sort();

        assert_eq!(
            found,
            vec!["2.1.0".to_string(), "2.2.0".to_string()],
            "only the versions approved for pandas must be returned"
        );

        let rows = Entity::find()
            .filter(Column::Version.is_in(found.clone()))
            .all(db)
            .await
            .expect("row lookup failed");
        assert!(
            rows.iter().all(|row| row.package == "pandas"),
            "every returned row must belong to the pandas package, not a same-version row from another package"
        );
    }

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

    /// A bare in-memory `SQLite` DB with no schema — any query against it
    /// returns a `DbErr`.
    async fn schemaless_db() -> sea_orm::DatabaseConnection {
        sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite failed")
    }

    #[tokio::test]
    async fn test_find_approved_propagates_db_error() {
        let db = schemaless_db().await;

        let versions = vec!["1.0.0".to_string()];
        let result = find_approved(&db, "pkg", &versions).await;

        assert!(
            result.is_err(),
            "DB error must propagate from find_approved"
        );
    }

    /// `find_approved_batch` resolves several packages in one query and, in
    /// particular, must not leak a same-version approval across packages:
    /// `pandas` and `polars` both have a `2.1.0` row here, but only `pandas`
    /// is approved at that version.
    #[tokio::test]
    #[serial]
    async fn test_find_approved_batch_returns_per_package_subset_without_leakage() {
        let boot: BootResult = boot_test::<App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        for case in [
            NewApproval {
                package: "pandas",
                version: "2.1.0",
                approved_by: "alice",
                note: None,
            },
            NewApproval {
                package: "pandas",
                version: "2.2.0",
                approved_by: "bob",
                note: None,
            },
            NewApproval {
                package: "polars",
                version: "2.3.0",
                approved_by: "carol",
                note: None,
            },
        ] {
            insert(db, case).await.expect("insert failed");
        }

        let mut versions_by_package = HashMap::new();
        versions_by_package.insert(
            "pandas".to_string(),
            vec!["2.1.0".to_string(), "2.2.0".to_string()],
        );
        versions_by_package.insert(
            "polars".to_string(),
            vec!["2.1.0".to_string(), "2.3.0".to_string()],
        );
        versions_by_package.insert("numpy".to_string(), vec!["1.0.0".to_string()]);

        let found = find_approved_batch(db, &versions_by_package)
            .await
            .expect("query failed");

        assert_eq!(
            found.get("pandas").cloned().unwrap_or_default(),
            HashSet::from(["2.1.0".to_string(), "2.2.0".to_string()])
        );
        assert_eq!(
            found.get("polars").cloned().unwrap_or_default(),
            HashSet::from(["2.3.0".to_string()]),
            "polars' 2.1.0 must not be reported approved via pandas' same-version approval"
        );
        assert!(
            !found.contains_key("numpy"),
            "a package with no approved versions must be absent from the map"
        );
    }

    #[tokio::test]
    async fn test_find_approved_batch_empty_input_returns_empty_map() {
        let db = schemaless_db().await;

        let found = find_approved_batch(&db, &HashMap::new())
            .await
            .expect("query failed");

        assert!(found.is_empty());
    }

    #[tokio::test]
    async fn test_find_approved_batch_all_empty_candidate_lists_returns_empty_map() {
        let db = schemaless_db().await;

        let mut versions_by_package = HashMap::new();
        versions_by_package.insert("pkg".to_string(), Vec::new());

        let found = find_approved_batch(&db, &versions_by_package)
            .await
            .expect("query failed");

        assert!(found.is_empty());
    }

    #[tokio::test]
    async fn test_find_approved_batch_propagates_db_error() {
        let db = schemaless_db().await;

        let mut versions_by_package = HashMap::new();
        versions_by_package.insert("pkg".to_string(), vec!["1.0.0".to_string()]);

        let result = find_approved_batch(&db, &versions_by_package).await;

        assert!(
            result.is_err(),
            "DB error must propagate from find_approved_batch"
        );
    }
}
