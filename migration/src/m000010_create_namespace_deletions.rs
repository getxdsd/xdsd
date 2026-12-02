//! 空间删除作业：让「删到哪一步、还剩多少」可查。
//!
//! 删除是长动作（等数据面收敛 + 清 Redis），同步 HTTP 会撞超时、也没有进度；
//! 所以拆成「建作业 → 后台跑 → 客户端轮询」。一行一次尝试，`steps` 是阶段流水。
//!
//! **没有外键**：空间会被删掉，作业记录要留到清理策略把它带走（`OPS-04`）。
//! 每次尝试一行，`namespace_deletions_active_key` 保证一个空间同时只有一个
//! 未完成作业（重复点删除不会起两个任务互相踩）。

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
                CREATE TABLE "xdsd"."namespace_deletions" (
                    id             uuid        PRIMARY KEY DEFAULT uuidv7(),
                    namespace_id   uuid        NOT NULL,
                    namespace_name citext      NOT NULL,
                    mode           text        NOT NULL,
                    phase          text        NOT NULL,
                    -- 阶段流水：[{name, state, detail, ms}]，见 xdsd_store::deletion::Step
                    steps          jsonb       NOT NULL DEFAULT '[]'::jsonb,
                    error          text,
                    started_at     timestamptz NOT NULL DEFAULT now(),
                    updated_at     timestamptz NOT NULL DEFAULT now(),
                    finished_at    timestamptz,
                    CONSTRAINT namespace_deletions_mode_chk
                        CHECK (mode IN ('planned', 'forced')),
                    CONSTRAINT namespace_deletions_phase_chk
                        CHECK (phase IN ('queued', 'marking', 'waiting_data_plane',
                                         'purging_redis', 'purging_db',
                                         'done', 'degraded', 'failed'))
                );

                -- 同一空间同时只能有一个未完成作业：并发点删除会撞唯一约束，
                -- 由调用方转成「已有删除在进行中」
                CREATE UNIQUE INDEX "namespace_deletions_active_key"
                    ON "xdsd"."namespace_deletions" ("namespace_id")
                    WHERE "finished_at" IS NULL;

                CREATE INDEX "namespace_deletions_ns_idx"
                    ON "xdsd"."namespace_deletions" ("namespace_id", "started_at" DESC);

                COMMENT ON TABLE "xdsd"."namespace_deletions"
                    IS '空间删除作业：进度可查；无外键（空间会被删），保留期归 OPS-04';
                "#,
            )
            .await?;
        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(r#"DROP TABLE IF EXISTS "xdsd"."namespace_deletions";"#)
            .await?;
        Ok(())
    }
}
