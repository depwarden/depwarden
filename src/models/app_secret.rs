pub use crate::models::_entities::app_secret::*;
use sea_orm::{ActiveModelTrait, ActiveValue::Set, ConnectionTrait, EntityTrait};

const SINGLETON_ID: i32 = 1;

/// Return the persisted JWT signing secret, generating and storing a random
/// one in `app_secret` on first use so it survives process restarts (tokens
/// signed before a restart stay valid). Only called when no usable secret was
/// configured — an explicit, strong `JWT_SECRET` is always left untouched.
///
/// Ensures its own table exists first (`CREATE TABLE IF NOT EXISTS`, matching
/// the tracked migration's schema exactly) rather than relying on
/// `auto_migrate` having already run: `Hooks::after_context` — where this is
/// called from — runs *before* Loco applies migrations during boot. Scoped to
/// just this one table rather than running the full migrator, so an operator
/// who has deliberately disabled `auto_migrate` doesn't have unrelated
/// migrations sprung on them as a side effect of resolving a JWT secret.
///
/// # Errors
///
/// Returns the `SeaORM` `DbErr` if creating the table, the lookup, or the
/// insert fails. Two processes racing to create the row on first boot will
/// see one succeed and one fail with a primary-key violation here — that
/// failure is recovered from automatically by re-reading the row the winner
/// just inserted, so only a genuine, non-conflict error propagates.
pub async fn get_or_create_jwt_secret(
    db: &sea_orm::DatabaseConnection,
) -> Result<String, sea_orm::DbErr> {
    db.execute_unprepared(
        "CREATE TABLE IF NOT EXISTS app_secret (
            id INTEGER PRIMARY KEY,
            jwt_secret TEXT NOT NULL,
            created_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP
        );",
    )
    .await?;

    if let Some(existing) = Entity::find_by_id(SINGLETON_ID).one(db).await? {
        return Ok(existing.jwt_secret);
    }

    insert_or_recover_from_race(db, generate_secret()).await
}

/// Inserts `generated` as the singleton row. If another process won the race
/// to create it first, its primary-key violation is recovered from by
/// re-reading the row the winner just committed; any other error propagates.
async fn insert_or_recover_from_race(
    db: &sea_orm::DatabaseConnection,
    generated: String,
) -> Result<String, sea_orm::DbErr> {
    let active = ActiveModel {
        id: Set(SINGLETON_ID),
        jwt_secret: Set(generated.clone()),
        created_at: Set(chrono::Utc::now().naive_utc()),
    };
    match active.insert(db).await {
        Ok(_) => Ok(generated),
        Err(err)
            if matches!(
                err.sql_err(),
                Some(sea_orm::SqlErr::UniqueConstraintViolation(_))
            ) =>
        {
            Entity::find_by_id(SINGLETON_ID)
                .one(db)
                .await?
                .map_or(Err(err), |winner| Ok(winner.jwt_secret))
        }
        Err(err) => Err(err),
    }
}

/// 256 bits of randomness (two concatenated `UUIDv4`s, hyphens stripped) —
/// comfortably above the minimum JWT secret length.
fn generate_secret() -> String {
    format!(
        "{}{}",
        uuid::Uuid::new_v4().simple(),
        uuid::Uuid::new_v4().simple()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use loco_rs::{boot::BootResult, testing::prelude::boot_test};
    use sea_orm::{ConnectionTrait, DatabaseConnection};
    use serial_test::serial;

    #[tokio::test]
    #[serial]
    async fn get_or_create_jwt_secret_generates_then_persists() {
        let boot: BootResult = boot_test::<crate::app::App>().await.expect("boot failed");
        let db = &boot.app_context.db;

        let first = get_or_create_jwt_secret(db)
            .await
            .expect("first call failed");
        let len = first.len();
        assert!(
            len >= 32,
            "generated secret must be at least 32 chars, got {len}"
        );

        let second = get_or_create_jwt_secret(db)
            .await
            .expect("second call failed");
        assert_eq!(first, second, "the secret must survive across calls");
    }

    async fn db_with_insert_abort() -> DatabaseConnection {
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite failed");
        db.execute_unprepared(
            "CREATE TABLE app_secret (
                id INTEGER PRIMARY KEY,
                jwt_secret TEXT NOT NULL,
                created_at DATETIME NOT NULL
            );
            CREATE TRIGGER block_app_secret_insert BEFORE INSERT ON app_secret
            BEGIN
                SELECT RAISE(ABORT, 'insert blocked');
            END;",
        )
        .await
        .expect("create schema failed");
        db
    }

    #[tokio::test]
    async fn get_or_create_jwt_secret_propagates_insert_error() {
        let db = db_with_insert_abort().await;

        let result = get_or_create_jwt_secret(&db).await;

        assert!(
            result.is_err(),
            "an insert failure after a successful lookup must still error"
        );
    }

    const WINNING_ROW_SECRET: &str = "racing-process-won-and-committed-this-secret-first";

    /// Simulates a genuine concurrent-boot race: a competing row is committed
    /// via its own prior statement (as a second real process's insert would
    /// be) *before* `insert_or_recover_from_race` attempts its own insert, so
    /// that insert hits a real, already-persisted primary-key conflict —
    /// then asserts recovery returns the winner's row instead of erroring.
    #[tokio::test]
    async fn insert_or_recover_from_race_returns_the_winners_row() {
        let db = sea_orm::Database::connect("sqlite::memory:")
            .await
            .expect("in-memory SQLite failed");
        db.execute_unprepared(
            "CREATE TABLE app_secret (
                id INTEGER PRIMARY KEY,
                jwt_secret TEXT NOT NULL,
                created_at DATETIME NOT NULL
            );",
        )
        .await
        .expect("create schema failed");
        ActiveModel {
            id: Set(SINGLETON_ID),
            jwt_secret: Set(WINNING_ROW_SECRET.to_string()),
            created_at: Set(chrono::Utc::now().naive_utc()),
        }
        .insert(&db)
        .await
        .expect("seeding the winning row failed");

        let resolved = insert_or_recover_from_race(&db, "our-own-generated-secret".to_string())
            .await
            .expect("must recover from the race, not error");

        assert_eq!(
            resolved, WINNING_ROW_SECRET,
            "must return the row the racing process actually committed first"
        );
    }
}
