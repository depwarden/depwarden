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
                    .table(PackageApprovals::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(PackageApprovals::Id)
                            .integer()
                            .not_null()
                            .auto_increment()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(PackageApprovals::Package).text().not_null())
                    .col(ColumnDef::new(PackageApprovals::Version).text().not_null())
                    .col(
                        ColumnDef::new(PackageApprovals::ApprovedBy)
                            .text()
                            .not_null(),
                    )
                    .col(
                        ColumnDef::new(PackageApprovals::ApprovedAt)
                            .timestamp()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .col(ColumnDef::new(PackageApprovals::Note).text().null())
                    .to_owned(),
            )
            .await?;

        // Composite unique index on (package, version). Its leftmost prefix
        // (package) also serves package-only lookups (find_by_package /
        // find_approved), so no separate standalone `package` index is needed.
        manager
            .create_index(
                Index::create()
                    .name("idx_package_approvals_package_version_unique")
                    .table(PackageApprovals::Table)
                    .col(PackageApprovals::Package)
                    .col(PackageApprovals::Version)
                    .unique()
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(PackageApprovals::Table).to_owned())
            .await
    }
}

#[derive(DeriveIden)]
enum PackageApprovals {
    Table,
    Id,
    Package,
    Version,
    ApprovedBy,
    ApprovedAt,
    Note,
}
