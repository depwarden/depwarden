pub use sea_orm_migration::prelude::{async_trait, MigrationTrait, MigratorTrait};

mod m20240101_000001_create_package_versions;
mod m20240101_000002_create_package_approvals;
mod m20240101_000003_create_app_secret;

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
