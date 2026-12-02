//! 服务与实例的**日汇总**表。
//!
//! 两层同构、都按 UTC 天：`instance_daily` 记「这个实例这一天在线多久、健康多久」，
//! `service_daily` 是它同日同服务的求和，外加只有服务维度才有的统计（当日实例峰值）。
//!
//! 名称刻意不叫 `availability_*`：可用性只是第一组指标。凡是「按天能算出来、且值得
//! 长期保留」的服务级数字都往 `service_daily` 上加列，而不是每来一个指标就开一张表。
//!
//! - `checked_sec` = Σ(实例在线秒)，`healthy_sec` = Σ(实例健康秒)：多实例同时在线时
//!   每一秒被计多次，所以 **`checked_sec` 可以超过 86400**。这个比例回答的是「实例平均
//!   有多健康」，不是「一天里有多少时间可用」。
//! - `peak_instances` = 当天观测到的最大同时在线实例数。它和秒数不同，不能相加，只能取
//!   最大值——所以是单独一列，不是从实例表推出来的。
//!
//! 不存状态位、不存原始采样行：数据源是状态变化事件加定期采样，一天变几次，一张天表
//! 足够，也天然支持「按秒累加、跨天拆分」。
//!
//! `checked_sec = 0` 是「没有实例在线」，界面显示 `—`。控制面停机造成的缺口不补进
//! `checked_sec`——既不补成健康，也不补成故障。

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
                CREATE TABLE "xdsd"."service_daily" (
                    namespace_id uuid        NOT NULL
                                             REFERENCES "xdsd"."namespaces" ("id") ON DELETE CASCADE,
                    service_id   uuid        NOT NULL
                                             REFERENCES "xdsd"."services" ("id") ON DELETE CASCADE,
                    day          date        NOT NULL,
                    -- 这一天有观测的秒数。理论上限 86400，这里不设硬上限：
                    -- 跨天拆分写错时宁可让数字难看，也不要让写入失败丢数据
                    checked_sec  bigint      NOT NULL DEFAULT 0
                                             CHECK (checked_sec >= 0),
                    -- 其中「实例健康」的秒数。与 `checked_sec` 同为实例级汇总值：
                    -- 多个实例同时在线时，两边都会重复计入，所以 checked_sec 可能超过 86400
                    healthy_sec  bigint      NOT NULL DEFAULT 0
                                             CHECK (healthy_sec >= 0
                                                    AND healthy_sec <= checked_sec),
                    -- 当天观测到的最大同时在线实例数。与秒数不同：它不能相加，只能取
                    -- 最大值，所以单独一列而不是从实例表推。0 = 当天没有采样到
                    peak_instances bigint     NOT NULL DEFAULT 0
                                             CHECK (peak_instances >= 0),
                    updated_at   timestamptz NOT NULL DEFAULT now(),
                    -- 主键必须包含分区键
                    PRIMARY KEY (namespace_id, service_id, day)
                ) PARTITION BY RANGE (day);

                CREATE TRIGGER "service_daily_set_updated_at"
                    BEFORE UPDATE ON "xdsd"."service_daily"
                    FOR EACH ROW EXECUTE FUNCTION "xdsd"."set_updated_at"();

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
                        part := 'service_daily_y' || to_char(ts, 'YYYY')
                                || 'm' || to_char(ts, 'MM');
                        from_d := to_char(ts, 'YYYY-MM-DD');
                        to_d := to_char((ts + interval '1 month')::date, 'YYYY-MM-DD');
                        EXECUTE format(
                            'CREATE TABLE IF NOT EXISTS "xdsd".%I
                                 PARTITION OF "xdsd"."service_daily"
                                 FOR VALUES FROM (%L) TO (%L)',
                            part, from_d, to_d);
                    END LOOP;
                END $$;

                -- 实例级原始数据：一行 = 一个实例（一次运行）的一天。
                --
                -- 按 `instance_id` 而不是 `instance_key` 区分：后者跨重启不变，会把多次
                -- 运行粘成一段；前者每次注册重新分配，重启天然切成两段，中间的空白是
                -- 真实的不可用。`instance_key` 只作为冗余列，供「这个 Pod 一共重启了几次、
                -- 累计在线多久」这类跨运行查询。
                --
                -- 按天而不是按区间：一个跨年的实例会被写成 365 行，每行都在自己那天的
                -- 分区里，清理旧分区时不会连带删掉「还活着的那一段」。
                CREATE TABLE "xdsd"."instance_daily" (
                    namespace_id uuid        NOT NULL
                                             REFERENCES "xdsd"."namespaces" ("id") ON DELETE CASCADE,
                    service_id   uuid        NOT NULL
                                             REFERENCES "xdsd"."services" ("id") ON DELETE CASCADE,
                    -- 一次运行的身份（每次注册重新分配）
                    instance_id  text        NOT NULL,
                    -- 逻辑身份的 hash（sha256 前 6 字节），与 Redis 键、instances 表一致
                    instance_key text        NOT NULL,
                    day          date        NOT NULL,
                    -- 这一天该实例在线的秒数
                    checked_sec  bigint      NOT NULL DEFAULT 0
                                             CHECK (checked_sec >= 0),
                    -- 其中健康检查通过的秒数；没配检查的实例按在线即健康算
                    healthy_sec  bigint      NOT NULL DEFAULT 0
                                             CHECK (healthy_sec >= 0 AND healthy_sec <= checked_sec),
                    updated_at   timestamptz NOT NULL DEFAULT now(),
                    PRIMARY KEY (namespace_id, service_id, instance_id, day)
                ) PARTITION BY RANGE (day);

                -- 跨运行聚合：同一个 Pod 历次运行的表现
                CREATE INDEX "instance_daily_key_idx"
                    ON "xdsd"."instance_daily" (namespace_id, instance_key, day DESC);

                CREATE TRIGGER "instance_daily_set_updated_at"
                    BEFORE UPDATE ON "xdsd"."instance_daily"
                    FOR EACH ROW EXECUTE FUNCTION "xdsd"."set_updated_at"();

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
                        part := 'instance_daily_y' || to_char(ts, 'YYYY')
                                || 'm' || to_char(ts, 'MM');
                        from_d := to_char(ts, 'YYYY-MM-DD');
                        to_d := to_char((ts + interval '1 month')::date, 'YYYY-MM-DD');
                        EXECUTE format(
                            'CREATE TABLE IF NOT EXISTS "xdsd".%I
                                 PARTITION OF "xdsd"."instance_daily"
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
                DROP TRIGGER IF EXISTS "service_daily_set_updated_at"
                    ON "xdsd"."service_daily";
                DROP TABLE IF EXISTS "xdsd"."service_daily" CASCADE;
                DROP TRIGGER IF EXISTS "instance_daily_set_updated_at"
                    ON "xdsd"."instance_daily";
                DROP TABLE IF EXISTS "xdsd"."instance_daily" CASCADE;
                "#,
            )
            .await?;
        Ok(())
    }
}
