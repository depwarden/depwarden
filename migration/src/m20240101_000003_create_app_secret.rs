use sea_orm_migration::prelude::{
    async_trait, sea_orm, ColumnDef, DbErr, DeriveIden, DeriveMigrationName, Expr, MigrationTrait,
    SchemaManager, Table,
};

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .create_table(
                Table::create()
                    .table(AppSecret::Table)
                    .if_not_exists()
                    .col(
                        ColumnDef::new(AppSecret::Id)
                            .integer()
                            .not_null()
                            .primary_key(),
                    )
                    .col(ColumnDef::new(AppSecret::JwtSecret).text().not_null())
                    .col(
                        ColumnDef::new(AppSecret::CreatedAt)
                            .timestamp()
                            .not_null()
                            .default(Expr::current_timestamp()),
                    )
                    .to_owned(),
            )
            .await
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .drop_table(Table::drop().table(AppSecret::Table).to_owned())
            .await
    }
}

#[derive(DeriveIden)]
enum AppSecret {
    Table,
    Id,
    JwtSecret,
    CreatedAt,
}
