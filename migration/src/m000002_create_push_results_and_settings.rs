//! 建 `push_results` 与 `settings` 两张表。
//!
//! `push_results`：按 (空间, 版本) 汇总的推送回执。`version` 是协议里的 `version_info`，
//! 即空间级微秒时间戳（`bigint`）——客户端 ACK/NACK 回带的就是它。
//!
//! `settings`：系统级键值表（如全局暂停开关 `push.paused`），值统一 jsonb。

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
                CREATE TABLE "xdsd"."push_results" (
                    id           uuid        PRIMARY KEY DEFAULT uuidv7(),
                    namespace_id uuid        NOT NULL,
                    version      bigint      NOT NULL,
                    ack_count    bigint      NOT NULL DEFAULT 0,
                    nack_count   bigint      NOT NULL DEFAULT 0,
                    nack_summary jsonb,
                    created_at   timestamptz NOT NULL DEFAULT now(),
                    updated_at   timestamptz NOT NULL DEFAULT now(),
                    CONSTRAINT push_results_namespace_version_key UNIQUE (namespace_id, version),
                    CONSTRAINT push_results_counts_chk CHECK (ack_count >= 0 AND nack_count >= 0)
                );
                -- 页面按空间看最近几轮
                CREATE INDEX push_results_namespace_updated_idx
                    ON "xdsd"."push_results" (namespace_id, updated_at DESC);
                -- 定期清理是全局条件（不分空间），上面那条以 namespace_id 打头用不上
                CREATE INDEX push_results_updated_idx
                    ON "xdsd"."push_results" ("updated_at");

                CREATE TABLE "xdsd"."settings" (
                    key        text        PRIMARY KEY,
                    value      jsonb       NOT NULL,
                    updated_at timestamptz NOT NULL DEFAULT now()
                );
                "#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"
                DROP TABLE IF EXISTS "xdsd"."settings";
                DROP TABLE IF EXISTS "xdsd"."push_results";
                "#,
            )
            .await?;
        Ok(())
    }
}
