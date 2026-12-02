//! 建 `namespaces` 表。
//!
//! 空间是资源归属与隔离单位：`id` 是对外唯一引用（UUIDv7），`name` 只作展示与
//! 管理标识（改名不影响任何外部引用）。本表一次建全，不再追加 ALTER 补列。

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
                CREATE TABLE "xdsd"."namespaces" (
                    id           uuid        PRIMARY KEY DEFAULT uuidv7(),
                    name         citext      NOT NULL,
                    status       text        NOT NULL,
                    is_default   boolean     NOT NULL DEFAULT false,
                    version      bigint      NOT NULL DEFAULT 0,
                    selector     citext,
                    push_paused  boolean     NOT NULL DEFAULT false,
                    quota_json   jsonb,
                    setting_json jsonb,
                    created_at   timestamptz NOT NULL DEFAULT now(),
                    updated_at   timestamptz NULL,
                    -- 非 NULL = 已冻结：该空间所有策略的 gray 不参与资源生成（等价 weight=0），
                    -- 只能由人解除
                    gray_frozen_at     timestamptz NULL,
                    -- 自动冻结写 NACK 比例，人工冻结写操作人填的说明
                    gray_frozen_reason text        NULL,
                    CONSTRAINT namespaces_name_key UNIQUE (name),
                    CONSTRAINT namespaces_name_chk CHECK (name ~ '^[a-z0-9-]{1,32}$'),
                    CONSTRAINT namespaces_status_chk CHECK (status IN ('active', 'disabling', 'deleting'))
                );

                COMMENT ON TABLE "xdsd"."namespaces"
                    IS '空间基本表';

                COMMENT ON COLUMN "xdsd"."namespaces"."version"
                    IS '空间级版本，微秒时间戳，严格递增';
                COMMENT ON COLUMN "xdsd"."namespaces"."is_default"
                    IS '默认空间标记，全局最多一个';
                COMMENT ON COLUMN "xdsd"."namespaces"."push_paused"
                    IS '是否暂停推送：只停变更推送，新流仍发首份配置';
                COMMENT ON COLUMN "xdsd"."namespaces"."gray_frozen_at"
                    IS '灰度冻结时刻；非 NULL 时该空间的 gray 不参与资源生成';
                COMMENT ON COLUMN "xdsd"."namespaces"."gray_frozen_reason"
                    IS '冻结原因：自动冻结写 NACK 比例，人工冻结写操作人填的说明';

                -- 部分唯一索引：保证同一时刻至多一行 is_default = true
                CREATE UNIQUE INDEX "namespaces_is_default_key"
                    ON "xdsd"."namespaces" ("is_default")
                    WHERE "is_default";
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
                DROP INDEX IF EXISTS "xdsd"."namespaces_is_default_key";
                DROP TABLE IF EXISTS "xdsd"."namespaces";
                "#,
            )
            .await?;
        Ok(())
    }
}
