//! 实例生命周期表：`instances`（当前状态）+ `instance_events`（只增不改）。
//!
//! **活性权威仍然是 Redis**：心跳只更新 Redis TTL，这里不参与路由判定，也不参与
//! xDS 下发。这张表回答的是「这个实例为什么不见了」，而不是「现在哪些实例能用」。
//!
//! 两个身份刻意分开：
//! - `instance_key` 是**稳定身份**（Pod 名 / hostname），重启不变；
//! - `runtime_id` 是这一轮注册在 Redis 里的实例 id，重启就换。
//!
//! 所以 Redis 键结构一行都不用动（仍是 `i:{runtime_id}`），升级时不会有实例「消失」。
//! 一个 Pod 重启 100 次是 1 行实例 + 100 条事件，不是 100 行。
//!
//! `host` 用 `text` 而不是 `inet`：注册允许域名（`policy::parse_endpoint`），
//! `redis.internal` 这类 host 存不进 `inet`。
//!
//! 状态只落 `active` / `offline` 两态：`draining` / `maintenance` 等 drain 语义定案
//! 之后再加，现在加进 CHECK 约束，将来改枚举就得再开一个迁移。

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
                CREATE TABLE "xdsd"."instances" (
                    id             uuid        PRIMARY KEY DEFAULT uuidv7(),
                    namespace_id   uuid        NOT NULL
                                               REFERENCES "xdsd"."namespaces" ("id") ON DELETE CASCADE,
                    service_id     uuid        NOT NULL
                                               REFERENCES "xdsd"."services" ("id") ON DELETE CASCADE,
                    -- 稳定身份的 **hash**（sha256 前 6 字节），Redis 键与所有关联都用它：
                    -- 原文的长度、字符集、内容都在调用方手里，不该直接进键空间
                    instance_key   text        NOT NULL CHECK (length(instance_key) BETWEEN 1 AND 64),
                    -- 最近一次注册时的客户端地址（展示用，不参与路由）
                    client_addr    text        NOT NULL DEFAULT '',
                    -- 当前这一轮注册在 Redis 里的实例 id（uuidv7），重启就换
                    runtime_id     text        NOT NULL CHECK (length(runtime_id) BETWEEN 1 AND 64),
                    host           text        NOT NULL,
                    port           integer     NOT NULL CHECK (port > 0 AND port <= 65535),
                    -- 注册时上报的标签、权重、健康检查地址等，原样留档
                    metadata       jsonb       NOT NULL DEFAULT '{}'::jsonb,
                    status         text        NOT NULL DEFAULT 'active'
                                               CHECK (status IN ('active', 'offline')),
                    -- 同一 instance_key 反复注册累加，用于看「这个实例抖得厉害吗」
                    restart_count  integer     NOT NULL DEFAULT 0 CHECK (restart_count >= 0),
                    registered_at  timestamptz NOT NULL DEFAULT now(),
                    last_seen_at   timestamptz NOT NULL DEFAULT now(),
                    offline_at     timestamptz,
                    offline_reason text        CHECK (offline_reason IN
                                               ('heartbeat_timeout', 'graceful_shutdown',
                                                'namespace_deleted')),
                    updated_at     timestamptz NOT NULL DEFAULT now(),
                    -- 唯一性按服务划分：不同服务下同名的 Pod 是可能的，全局唯一会撞
                    CONSTRAINT instances_service_key_uid UNIQUE (service_id, instance_key)
                );

                CREATE TRIGGER "instances_set_updated_at"
                    BEFORE UPDATE ON "xdsd"."instances"
                    FOR EACH ROW EXECUTE FUNCTION "xdsd"."set_updated_at"();

                -- 巡检按「这个空间里哪些 active 实例很久没动静」扫，部分索引正好覆盖
                CREATE INDEX "instances_active_last_seen_idx"
                    ON "xdsd"."instances" (namespace_id, last_seen_at)
                    WHERE status = 'active';

                -- 注销时只知道 runtime_id（Redis 键里那一半），要能反查
                CREATE INDEX "instances_runtime_id_idx"
                    ON "xdsd"."instances" (runtime_id);

                -- 实例页按服务取全部生命周期记录，且按最近心跳倒序
                CREATE INDEX "instances_service_seen_idx"
                    ON "xdsd"."instances" ("service_id", "last_seen_at" DESC);

                COMMENT ON TABLE "xdsd"."instances"
                    IS '实例生命周期（当前状态）；活性以 Redis 为准，这张表只做追溯';
                COMMENT ON COLUMN "xdsd"."instances"."instance_key"
                    IS '稳定身份，重启不变；与 runtime_id 解耦，Redis 键仍用 runtime_id';
                COMMENT ON COLUMN "xdsd"."instances"."runtime_id"
                    IS '当前这轮注册的 Redis 实例 id，重启即换';

                -- 事件表：只增不改，按创建时间按月分区
                CREATE TABLE "xdsd"."instance_events" (
                    id           uuid        NOT NULL DEFAULT uuidv7(),
                    namespace_id uuid        NOT NULL
                                             REFERENCES "xdsd"."namespaces" ("id") ON DELETE CASCADE,
                    service_id   uuid        NOT NULL
                                             REFERENCES "xdsd"."services" ("id") ON DELETE CASCADE,
                    instance_key text        NOT NULL,
                    runtime_id   text,
                    event_type   text        NOT NULL CHECK (event_type IN
                                             ('registered', 'restarted', 'recovered',
                                              'heartbeat_lost', 'deregistered')),
                    -- 事件细节：endpoint、offline_reason、上一次的 runtime_id 等
                    detail       jsonb       NOT NULL DEFAULT '{}'::jsonb,
                    created_at   timestamptz NOT NULL DEFAULT now(),
                    -- 分区表的主键必须含分区键
                    PRIMARY KEY (id, created_at)
                ) PARTITION BY RANGE (created_at);

                CREATE INDEX "instance_events_key_idx"
                    ON "xdsd"."instance_events" (namespace_id, instance_key, created_at DESC);

                COMMENT ON TABLE "xdsd"."instance_events"
                    IS '实例生命周期事件，只增不改；不进 audit 哈希链（那是管理员操作的账本）';

                -- 当月 + 次月；之后由 `ensure_partitions` 每天补
                DO $$
                DECLARE
                    ts     date;
                    part   text;
                    from_d text;
                    to_d   text;
                BEGIN
                    FOR i IN 0..1 LOOP
                        ts := (date_trunc('month', now() AT TIME ZONE 'UTC')
                               + make_interval(months => i))::date;
                        part := 'instance_events_y' || to_char(ts, 'YYYY')
                                || 'm' || to_char(ts, 'MM');
                        from_d := to_char(ts, 'YYYY-MM-DD');
                        to_d := to_char((ts + interval '1 month')::date, 'YYYY-MM-DD');
                        EXECUTE format(
                            'CREATE TABLE IF NOT EXISTS "xdsd".%I
                                 PARTITION OF "xdsd"."instance_events"
                                 FOR VALUES FROM (%L) TO (%L)',
                            part, from_d, to_d);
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
                r#"
                DROP TABLE IF EXISTS "xdsd"."instance_events" CASCADE;
                DROP TRIGGER IF EXISTS "instances_set_updated_at" ON "xdsd"."instances";
                DROP TABLE IF EXISTS "xdsd"."instances" CASCADE;
                "#,
            )
            .await?;
        Ok(())
    }
}
