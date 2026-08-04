use sea_orm_migration::prelude::async_trait;
pub use sea_orm_migration::prelude::{MigrationTrait, MigratorTrait, SchemaManager};

pub mod m20240101_000001_create_package_versions;
pub mod m20240101_000002_create_package_approvals;
pub mod m20240101_000003_create_app_secret;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20240101_000001_create_package_versions::Migration),
            Box::new(m20240101_000002_create_package_approvals::Migration),
            Box::new(m20240101_000003_create_app_secret::Migration),
        ]
    }
}
