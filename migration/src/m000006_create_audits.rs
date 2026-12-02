//! 审计表：只增不改，按 `created_at` 月分区。
//!
//! - 主键 `(id, created_at)`：分区键必须进主键。
//! - `namespace_id` 无外键：空间是真删，审计必须在其被删后仍然留存。
//! - `chain_key` 是哈希链的键：`namespace_id::text`，全局动作（账号/角色/空间管理）
//!   没有空间归属，统一落 `''`，自成一条全局链。链列（`prev_hash`/`curr_hash`）
//!   随表建立，写入侧哈希链从第一天就接上；校验工具 2.0 再做。
//! - 迁移只建当月 + 次月，之后由 `audit::ensure_partitions` 在启动与日切时补建。

use sea_orm_migration::prelude::*;

#[derive(DeriveMigrationName)]
pub struct Migration;

#[async_trait::async_trait]
impl MigrationTrait for Migration {
    async fn up(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        let conn = manager.get_connection();

        conn.execute_unprepared(
            r#"
            -- 插入顺序计数：链尾查询按它排序。created_at 用事务时间戳，与拿锁
            -- 顺序可能不一致（先开的事务可能后拿到锁），不能用来定链序；
            -- 序列由语句执行顺序赋值，绝对单调。
            CREATE SEQUENCE "xdsd"."audits_seq";

            CREATE TABLE "xdsd"."audits" (
                id            uuid        NOT NULL,
                seq           bigint      NOT NULL DEFAULT nextval('xdsd.audits_seq'),
                -- 哈希链键：空间 id 的文本；全局动作统一 ''
                chain_key     text        NOT NULL,
                -- 无外键：空间删除后审计留存
                namespace_id  uuid        NULL,
                actor         text        NOT NULL,
                -- TCP 对端地址，不读 X-Forwarded-For
                client_ip     inet        NULL,
                action        text        NOT NULL,
                resource_type text        NOT NULL,
                resource_key  text        NOT NULL DEFAULT '',
                old_value     jsonb       NULL,
                new_value     jsonb       NULL,
                result        text        NOT NULL DEFAULT 'ok',
                -- 本次变更时的空间级版本（微秒时间戳）；与空间无关的动作或未发布场景为 NULL
                xds_version   bigint      NULL,
                -- 哈希链：首行 prev_hash = ''
                prev_hash     text        NOT NULL DEFAULT '',
                curr_hash     text        NOT NULL,
                created_at    timestamptz NOT NULL DEFAULT now(),
                PRIMARY KEY (id, created_at)
            ) PARTITION BY RANGE (created_at);

            -- 链尾查询：WHERE chain_key = ? ORDER BY seq DESC LIMIT 1
            CREATE INDEX "audits_chain_idx"
                ON "xdsd"."audits" ("chain_key", "seq" DESC);

            -- 列表查询：WHERE namespace_id = ? ORDER BY created_at DESC, id DESC
            -- 与上面那个不是一回事（chain_key 是空间 id 的文本形态且排序键是 seq），
            -- 缺了它查询就是全分区 Seq Scan + Sort
            CREATE INDEX "audits_ns_time_idx"
                ON "xdsd"."audits" ("namespace_id", "created_at" DESC, "id" DESC);

            -- 不带空间筛选的列表（审计页默认就是全量）：上面的索引以 namespace_id 打头，
            -- 用不上；缺了这条，每个分区都要各自 top-N 再归并
            CREATE INDEX "audits_time_idx"
                ON "xdsd"."audits" ("created_at" DESC, "id" DESC);

            -- 当月 + 次月；分区键是 timestamptz，边界必须带时刻与时区
            DO $$
            DECLARE
                ts      timestamp;
                part    text;
                from_ts text;
                to_ts   text;
            BEGIN
                FOR i IN 0..1 LOOP
                    ts := date_trunc('month', now() AT TIME ZONE 'UTC')
                          + make_interval(months => i);
                    part := 'audits_y' || to_char(ts, 'YYYY')
                            || 'm' || to_char(ts, 'MM');
                    from_ts := to_char(ts, 'YYYY-MM-DD HH24:MI:SS.US') || ' +00';
                    to_ts   := to_char(ts + interval '1 month',
                                       'YYYY-MM-DD HH24:MI:SS.US') || ' +00';
                    EXECUTE format(
                        'CREATE TABLE IF NOT EXISTS "xdsd".%I
                             PARTITION OF "xdsd"."audits"
                             FOR VALUES FROM (%L) TO (%L)', part, from_ts, to_ts);
                END LOOP;
            END $$;
            "#,
        )
        .await?;

        Ok(())
    }

    async fn down(&self, manager: &SchemaManager) -> Result<(), DbErr> {
        manager
            .get_connection()
            .execute_unprepared(
                r#"DROP TABLE IF EXISTS "xdsd"."audits";
                   DROP SEQUENCE IF EXISTS "xdsd"."audits_seq";"#,
            )
            .await?;
        Ok(())
    }
}
