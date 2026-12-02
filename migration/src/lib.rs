//! xdsd 的数据库迁移。

use sea_orm_migration::prelude::*;

pub use sea_orm_migration::MigratorTrait;

mod m000000_init;
mod m000001_create_namespaces;
mod m000002_create_push_results_and_settings;
mod m000003_create_users_sessions;
mod m000004_create_rbac;
mod m000005_create_configs;
mod m000006_create_audits;
mod m000007_create_services;
mod m000008_create_policies;
mod m000009_create_proxy_tokens;
mod m000010_create_namespace_deletions;
mod m000011_create_user_totp;
mod m000012_create_service_daily;
mod m000013_create_instances;
mod m000014_create_webhooks;

pub struct Migrator;

#[async_trait::async_trait]
impl MigratorTrait for Migrator {
    fn migration_table_name() -> DynIden {
        Alias::new("xdsd_migrations").into_iden()
    }

    #[rustfmt::skip]
    fn migrations() -> Vec<Box<dyn MigrationTrait>> {
        vec![
            Box::new(m000000_init::Migration),
            Box::new(m000001_create_namespaces::Migration),
            Box::new(m000002_create_push_results_and_settings::Migration),
            Box::new(m000003_create_users_sessions::Migration),
            Box::new(m000004_create_rbac::Migration),
            Box::new(m000005_create_configs::Migration),
            Box::new(m000006_create_audits::Migration),
            Box::new(m000007_create_services::Migration),
            Box::new(m000008_create_policies::Migration),
            Box::new(m000009_create_proxy_tokens::Migration),
            Box::new(m000010_create_namespace_deletions::Migration),
            Box::new(m000011_create_user_totp::Migration),
            Box::new(m000012_create_service_daily::Migration),
            Box::new(m000013_create_instances::Migration),
            Box::new(m000014_create_webhooks::Migration),
        ]
    }
}
