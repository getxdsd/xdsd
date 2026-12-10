//! Webhook 订阅者与投递队列（outbox）。
//!
//! 控制面之外的系统通过 webhook 知道「发生了什么」。两张表分工：
//! - `webhooks`：订阅者本身。管理员在设置页自由创建，按事件目录订阅
//!   事件。投递参数不散列成列，存一份 YAML 文本（`definition`：url、
//!   method、headers、redirect、冷却时间等），映射到结构体后既用于发起
//!   请求，也用于导出可直接执行的命令；校验在解析时做，不在 SQL 里做。
//!   `secret` 是 HMAC 签名密钥——投递时每次都要重算签名，必须可逆读回，
//!   不存哈希；主密钥本就同库存放，再包一层加密没有实质收益。表里没有
//!   空间维度：空间信息是**事件的上下文**（在 payload 与 context 里），
//!   不是订阅范围。
//! - `webhook_deliveries`：outbox。事件先落这里再由后台任务异步投递，
//!   管理写路径不因对端慢而变慢。`occurrences` 是冷却窗口内重复事件
//!   的计数：窗口内不新建投递，只给最近一条 pending 的记录 +1，接收方
//!   能看出「这一窗口抖了五次」而不是只收到一条。
//!
//! `dedup_key` 是合并窗口的键（事件类型 + 事件主体物化成列，避免每次
//! 从 payload 里拆）：部分唯一索引保证同键同时只有一条 pending，重复
//! 事件走 upsert 递增计数。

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
                CREATE TABLE "xdsd"."webhooks" (
                    id           uuid        PRIMARY KEY DEFAULT uuidv7(),
                    name         citext      NOT NULL,
                    -- hook 详细定义，YAML 文本：url、method、headers、redirect、
                    -- cooldown_secs、body 模板；结构体映射见 xdsd-core
                    definition   text        NOT NULL,
                    -- HMAC-SHA256 签名密钥；签名需要明文，见文件头注释
                    secret       text        NOT NULL,
                    -- 订阅的事件类型集合，jsonb 数组；空数组 = 全部订阅
                    events       jsonb       NOT NULL DEFAULT '[]'::jsonb,
                    created_by   citext      NOT NULL,
                    created_at   timestamptz NOT NULL DEFAULT now(),
                    updated_at   timestamptz NOT NULL DEFAULT now(),
                    disabled_at  timestamptz,
                    -- 最近一次成功投递的时刻（模拟发送不计入）
                    last_triggered_at timestamptz,
                    CONSTRAINT webhooks_name_key UNIQUE (name),
                    CONSTRAINT webhooks_name_chk CHECK (length(name) BETWEEN 1 AND 128),
                    CONSTRAINT webhooks_secret_chk CHECK (length(secret) >= 16)
                );

                COMMENT ON TABLE "xdsd"."webhooks"
                    IS 'Webhook 订阅者：设置页创建，按事件目录订阅事件';
                COMMENT ON COLUMN "xdsd"."webhooks"."definition"
                    IS 'hook 详细定义（YAML）：url/method/headers/redirect/cooldown/body 模板';
                COMMENT ON COLUMN "xdsd"."webhooks"."secret"
                    IS 'HMAC-SHA256 密钥，明文存放；签名计算需要读回，不存哈希';
                COMMENT ON COLUMN "xdsd"."webhooks"."events"
                    IS '订阅的事件类型 jsonb 数组，空数组 = 全部';

                CREATE TABLE "xdsd"."webhook_deliveries" (
                    id              uuid        PRIMARY KEY DEFAULT uuidv7(),
                    webhook_id      uuid        NOT NULL
                                                 REFERENCES "xdsd"."webhooks" ("id") ON DELETE CASCADE,
                    event           text        NOT NULL,
                    -- 冷却窗口键：事件类型 + 事件主体（服务名或空），窗口判断按列查
                    dedup_key       text        NOT NULL,
                    -- 投递体（已序列化的事件 JSON，或模板渲染结果），投递时原样发出
                    payload         jsonb       NOT NULL,
                    status          text        NOT NULL DEFAULT 'pending',
                    attempts        int         NOT NULL DEFAULT 0,
                    -- 下次可被投递任务领取的时间；失败退避或领取租约时前移
                    next_attempt_at timestamptz NOT NULL DEFAULT now(),
                    occurrences     int         NOT NULL DEFAULT 1,
                    window_secs     int         NOT NULL,
                    -- 触发时展开的上下文 Map（空间 id/名、主体、动作等标量），
                    -- 模板替换与排障都以它为准；与 payload 互补，payload 是
                    -- 发出去的体，context 是替换变量时的取值来源
                    context         jsonb       NOT NULL DEFAULT '{}'::jsonb,
                    last_error      text,
                    -- 对端返回的 HTTP 状态码；连不上时为空。排障第一眼要看它：
                    -- 429 限流、401 鉴权错、503 对端挂了，处置方式完全不同
                    http_code       int,
                    created_at      timestamptz NOT NULL DEFAULT now(),
                    delivered_at    timestamptz,
                    result_at       timestamptz,
                    CONSTRAINT webhook_deliveries_status_chk
                        CHECK (status IN ('pending', 'delivered', 'failed')),
                    CONSTRAINT webhook_deliveries_event_chk
                        CHECK (event IN ('config.updated', 'policy.published',
                                         'service.degraded', 'namespace.deleted',
                                         'auth.login.anomaly'))
                );

                -- 冷却窗口：同键同时只有一条 pending；重复事件经 upsert 落在
                -- 这一行的 occurrences 上，不新建记录
                CREATE UNIQUE INDEX "webhook_deliveries_window_key"
                    ON "xdsd"."webhook_deliveries" ("webhook_id", "dedup_key")
                    WHERE "status" = 'pending';

                -- 投递任务领取：按到期时间取 pending
                CREATE INDEX "webhook_deliveries_due_idx"
                    ON "xdsd"."webhook_deliveries" ("next_attempt_at")
                    WHERE "status" = 'pending';

                -- 页面看某个 hook 的投递历史：按 hook 取最近的记录
                CREATE INDEX "webhook_deliveries_hook_idx"
                    ON "xdsd"."webhook_deliveries" ("webhook_id", "created_at" DESC);

                -- 定期清理按创建时间全局删终态记录，上面那条以 webhook_id 打头用不上
                CREATE INDEX "webhook_deliveries_created_idx"
                    ON "xdsd"."webhook_deliveries" ("created_at")
                    WHERE "status" <> 'pending';

                -- 时间线按空间上下文与终态结果时间筛选；只保存投递尝试实际产生结果的时间
                CREATE INDEX "webhook_deliveries_namespace_result_idx"
                    ON "xdsd"."webhook_deliveries"
                       (("context"->>'namespace_id'),
                        COALESCE("result_at", "delivered_at") DESC, "id" DESC)
                    WHERE "status" IN ('delivered', 'failed');

                -- 时间线按空间和时间读取实例历史及服务日汇总
                CREATE INDEX "instance_events_namespace_time_idx"
                    ON "xdsd"."instance_events" ("namespace_id", "created_at" DESC, "id" DESC);
                CREATE INDEX "service_daily_namespace_day_idx"
                    ON "xdsd"."service_daily" ("namespace_id", "day" DESC, "service_id");

                CREATE TABLE "xdsd"."push_service_results" (
                    namespace_id uuid        NOT NULL,
                    version      bigint      NOT NULL,
                    type_url     text        NOT NULL,
                    service_id   uuid        NOT NULL,
                    ack_count    bigint      NOT NULL DEFAULT 0,
                    nack_count   bigint      NOT NULL DEFAULT 0,
                    nack_summary jsonb,
                    created_at   timestamptz NOT NULL DEFAULT now(),
                    updated_at   timestamptz NOT NULL DEFAULT now(),
                    CONSTRAINT push_service_results_pkey
                        PRIMARY KEY (namespace_id, version, type_url, service_id),
                    CONSTRAINT push_service_results_parent_fkey
                        FOREIGN KEY (namespace_id, version)
                        REFERENCES "xdsd"."push_results" (namespace_id, version)
                        ON DELETE CASCADE,
                    CONSTRAINT push_service_results_counts_chk
                        CHECK (ack_count >= 0 AND nack_count >= 0),
                    CONSTRAINT push_service_results_type_url_chk
                        CHECK (length(type_url) BETWEEN 1 AND 512)
                );

                CREATE INDEX "push_service_results_service_updated_idx"
                    ON "xdsd"."push_service_results"
                       (namespace_id, service_id, updated_at DESC);

                COMMENT ON TABLE "xdsd"."push_service_results"
                    IS '按服务记录其参与的 xDS type_url 响应回执；NACK 仍是整份响应级别';

                COMMENT ON TABLE "xdsd"."webhook_deliveries"
                    IS 'Webhook 投递队列（outbox）：先落库再异步投递，对端慢不拖管理写路径';
                COMMENT ON COLUMN "xdsd"."webhook_deliveries"."occurrences"
                    IS '冷却窗口内累计的事件次数（含首次）；投递体原样带出';
                COMMENT ON COLUMN "xdsd"."webhook_deliveries"."window_secs"
                    IS '入队时的冷却窗口长度（秒），投递体带出供接收方判断';
                COMMENT ON COLUMN "xdsd"."webhook_deliveries"."result_at"
                    IS '最近一次投递尝试产生当前结果的时刻；历史记录保持 NULL，避免伪造结果时间';

                -- 鉴权矩阵：webhook hook 是系统级治理对象，只给 admin
                INSERT INTO "xdsd"."casbin_rule" ("ptype", "v0", "v1", "v2", "v3")
                VALUES
                    ('p', 'admin',    '*', 'webhook_hook', '*');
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
                DROP INDEX IF EXISTS "xdsd"."instance_events_namespace_time_idx";
                DROP INDEX IF EXISTS "xdsd"."service_daily_namespace_day_idx";
                DROP TABLE IF EXISTS "xdsd"."push_service_results";
                DROP TABLE IF EXISTS "xdsd"."webhook_deliveries";
                DROP TABLE IF EXISTS "xdsd"."webhooks";
                DELETE FROM "xdsd"."casbin_rule"
                      WHERE "ptype" = 'p' AND "v2" = 'webhook_hook';
                "#,
            )
            .await?;
        Ok(())
    }
}
