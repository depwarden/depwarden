#![allow(elided_lifetimes_in_paths)]
#![allow(clippy::wildcard_imports)]
pub use sea_orm_migration::prelude::*;

mod m20240101_000001_create_package_versions;
mod m20240101_000002_create_package_approvals;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m20240101_000001_create_package_versions::Migration),
            Box::new(m20240101_000002_create_package_approvals::Migration),
            // inject-above (do not remove this comment)
        ]
    }
}
