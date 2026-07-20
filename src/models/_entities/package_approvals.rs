//! `SeaORM` entity for the `package_approvals` table.
use sea_orm::entity::prelude::*;
use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, PartialEq, Eq, DeriveEntityModel, Serialize, Deserialize)]
#[sea_orm(table_name = "package_approvals")]
pub struct Model {
    #[sea_orm(primary_key)]
    pub id: i32,
    pub package: String,
    pub version: Option<String>,
    pub approved_by: String,
    pub approved_at: DateTime,
    pub note: Option<String>,
}

#[derive(Copy, Clone, Debug, EnumIter, DeriveRelation)]
pub enum Relation {}

impl ActiveModelBehavior for ActiveModel {}
