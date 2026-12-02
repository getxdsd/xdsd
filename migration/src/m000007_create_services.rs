//! 服务表：服务的声明式实体。
//!
//! **唯一创建入口是实例注册**：注册时服务不存在就建一行，不打断注册，保持
//! 「注册即发现」的顺手。管理面不提供「预先声明」——没有实例的服务不是服务，
//! 提前建一行只会让人以为它存在。
//!
//! 建出来的行之后可以补标签（`PUT /services/{id}`）与删掉（`DELETE`）；
//! 服务本身不会因为实例全部下线而消失，那是运维该显式清理的事。
//!

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
                CREATE TABLE "xdsd"."services" (
                    id            uuid        PRIMARY KEY DEFAULT uuidv7(),
                    namespace_id  uuid        NOT NULL
                                              REFERENCES "xdsd"."namespaces" ("id") ON DELETE CASCADE,
                    name          text        NOT NULL,
                    -- 服务标签，供策略的标签选择器匹配；没有标签时为空对象
                    tags          jsonb       NOT NULL DEFAULT '{}'::jsonb,
                    description   text,
                    -- 控制面主动探测开关：off 不探 / auto 有 URL 才探 / on 必须有健康数据。
                    -- `on` 目前与 `auto` 同行为，差别要等策略级探针接上才体现
                    health_probe_mode text   NOT NULL DEFAULT 'auto'
                                             CHECK (health_probe_mode IN ('off', 'auto', 'on')),
                    created_at    timestamptz NOT NULL DEFAULT now(),
                    updated_at    timestamptz NOT NULL DEFAULT now(),
                    CONSTRAINT services_ns_name_key UNIQUE (namespace_id, name),
                    CONSTRAINT services_name_chk CHECK (name ~ '^[A-Za-z0-9._-]{1,64}$')
                );

                COMMENT ON TABLE "xdsd"."services"
                    IS '服务声明：名字唯一';
                COMMENT ON COLUMN "xdsd"."services"."tags"
                    IS '服务标签（k8s 风格字符串键值），策略的标签选择器按它匹配';

                "#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(r#"DROP TABLE IF EXISTS "xdsd"."services";"#)
            .await?;
        Ok(())
    }
}
