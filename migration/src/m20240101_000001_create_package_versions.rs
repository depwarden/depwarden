#![allow(elided_lifetimes_in_paths)]
#![allow(clippy::wildcard_imports)]
use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(PackageVersions::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(PackageVersions::Id)
                            .integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(PackageVersions::Package).text().not_null())
                    .col(ColumnDef::new(PackageVersions::Version).text().not_null())
                    .col(
                        ColumnDef::new(PackageVersions::UploadedAt)
                            .timestamp()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(PackageVersions::CreatedAt)
                            .timestamp()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .to_owned(),
            )
            .await?;

        manager
            .create_index(
                Index::create()
                    .name("idx_package_versions_package_version_unique")
                    .table(PackageVersions::Table)
                    .col(PackageVersions::Package)
                    .col(PackageVersions::Version)
                    .unique()
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(PackageVersions::Table).to_owned())
            .await
    }
}

#[derive(DeriveIden)]
enum PackageVersions {
    Table,
    Id,
    Package,
    Version,
    UploadedAt,
    CreatedAt,
}
