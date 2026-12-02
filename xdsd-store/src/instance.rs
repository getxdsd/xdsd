//! 实例生命周期：当前状态（`instances`）+ 事件流（`instance_events`）。
//!
//! **活性权威是 Redis**：心跳只续 Redis TTL，不写这里。这张表回答「这个实例为什么
//! 不见了」，不回答「现在哪些实例能用」——路由与 xDS 下发一律以 Redis 快照为准。
//!
//! 两个身份刻意分开：`instance_key` 稳定（Pod 名 / hostname），`runtime_id` 每次
//! 重启都换。分开之后 Redis 键仍是 `i:{runtime_id}`，升级不动一行，也就没有实例
//! 「消失」的迁移窗口。
//!
//! 首次注册、重启、从离线恢复，三种情况写三种事件——只记「active」看不出是
//! 第一次来还是第 50 次重启。

use sea_orm::sea_query::ArrayType;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, DbErr, Statement, Value};

/// 一次注册要落档的内容。
pub struct Registration<'a> {
    pub namespace_id: &'a str,
    pub service_id: &'a str,
    /// 稳定身份的 hash（与 Redis 键、所有关联一致）
    pub instance_key: &'a str,
    /// 稳定身份的原文，只用于展示与排障
    /// 注册请求的来源 IP（对端地址），展示用
    pub client_addr: &'a str,
    /// 本轮在 Redis 里的实例 id
    pub runtime_id: &'a str,
    pub host: &'a str,
    pub port: u16,
    /// 标签、权重、健康检查地址等，原样存档（jsonb）
    pub metadata: &'a serde_json::Value,
}

/// 这次注册在生命周期上算什么。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// 第一次见到这个 `instance_key`
    Registered,
    /// 同一个 key 重新注册（进程重启）
    Restarted,
    /// 之前被标 offline，现在又回来了
    Recovered,
}

impl Outcome {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Registered => "registered",
            Self::Restarted => "restarted",
            Self::Recovered => "recovered",
        }
    }
}

/// 记一次注册：UPSERT 当前状态 + 写一条事件，**单条语句原子完成**。
///
/// 分成「查、写、记」三步会有中间态：写成功但事件没写，追溯就断在那一次。用一条
/// CTE 之后，要么三样都成，要么都不成。
///
/// 返回这次注册属于哪种情况，调用方据此决定告警或指标。
pub async fn record(db: &DatabaseConnection, input: &Registration<'_>) -> Result<Outcome, DbErr> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"
        WITH prev AS (
            SELECT "status" FROM "xdsd"."instances"
             WHERE "service_id" = $2::uuid AND "instance_key" = $3
        ),
        upsert AS (
            INSERT INTO "xdsd"."instances"
                ("namespace_id", "service_id", "instance_key",
                 "client_addr", "runtime_id", "host", "port", "metadata")
            VALUES ($1::uuid, $2::uuid, $3, $4, $5, $6, $7, $8::jsonb)
            ON CONFLICT ("service_id", "instance_key") DO UPDATE SET
                "client_addr"      = EXCLUDED."client_addr",
                "runtime_id"     = EXCLUDED."runtime_id",
                "host"           = EXCLUDED."host",
                "port"           = EXCLUDED."port",
                "metadata"       = EXCLUDED."metadata",
                "status"         = 'active',
                "offline_at"     = NULL,
                "offline_reason" = NULL,
                "restart_count"  = "xdsd"."instances"."restart_count" + 1,
                "last_seen_at"   = now()
            RETURNING "id"
        ),
        kind AS (
            SELECT CASE
                     WHEN NOT EXISTS (SELECT 1 FROM prev) THEN 'registered'
                     WHEN (SELECT "status" FROM prev) = 'offline' THEN 'recovered'
                     ELSE 'restarted'
                   END AS "event_type"
              -- 引用一下 upsert：数据修改 CTE 即使没人引用也会执行，但这样读起来更清楚
              FROM upsert
        )
        INSERT INTO "xdsd"."instance_events"
            ("namespace_id", "service_id", "instance_key",
             "runtime_id", "event_type", "detail")
        SELECT $1::uuid, $2::uuid, $3, $5, kind."event_type",
               jsonb_build_object('host', $6::text, 'port', $7::int)
          FROM kind
        RETURNING "event_type"
        "#,
        [
            input.namespace_id.into(),
            input.service_id.into(),
            input.instance_key.into(),
            input.client_addr.into(),
            input.runtime_id.into(),
            input.host.into(),
            i32::from(input.port).into(),
            input.metadata.to_string().into(),
        ],
    );

    let row = db
        .query_one_raw(stmt)
        .await?
        .ok_or_else(|| DbErr::RecordNotInserted)?;
    let event_type: String = row.try_get("", "event_type")?;
    Ok(match event_type.as_str() {
        "recovered" => Outcome::Recovered,
        "restarted" => Outcome::Restarted,
        _ => Outcome::Registered,
    })
}

/// 批量刷新 `last_seen_at`。
///
/// 心跳不逐条写 PG：300 个实例每 10 秒一次就是 30 写/秒，纯属浪费。控制面在内存里
/// 攒一批 `runtime_id`，隔一会儿刷一次——这也是「心跳不写 PG」那条底线唯一的例外，
/// 而且它写的是同一行的同一列，不产生新行、不涨表。
///
/// 只更新 `active` 行：已经下线的实例不该因为一条迟到的心跳又变成「刚见过」。
///
/// 按 `(namespace_id, runtime_id)` 定位而不是只用后者：`runtime_id` 本身是全局唯一的
/// uuid，但在测试、迁移脚本或人工塞数据时完全可能重复，那时跨空间误更新是很难查的 bug。
pub async fn touch_seen(
    db: &DatabaseConnection,
    namespace_id: &str,
    runtime_ids: &[String],
) -> Result<u64, DbErr> {
    if runtime_ids.is_empty() {
        return Ok(0);
    }
    let list = Value::Array(
        ArrayType::String,
        Some(Box::new(
            runtime_ids
                .iter()
                .map(|id| Value::from(id.clone()))
                .collect(),
        )),
    );
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."instances"
              SET "last_seen_at" = now()
            WHERE "namespace_id" = $1::uuid
              AND "runtime_id" = ANY($2)
              AND "status" = 'active'"#,
        [namespace_id.into(), list],
    );
    let result = db.execute_raw(stmt).await?;
    Ok(result.rows_affected())
}

/// 优雅下线：客户端主动注销，立刻标 offline 并记事件。
///
/// 这条**不能等巡检**：客户端已经明说自己要走了，再等五分钟才归档，这段时间里
/// 界面上会显示一个已经不在的实例。巡检只负责「没打招呼就消失」的那一种。
///
/// 按 `(namespace_id, runtime_id)` 定位：注销请求带的是 Redis 里那一半身份。
/// 返回是否命中一行（幂等注销时可能是 0）。
pub async fn mark_deregistered(
    db: &DatabaseConnection,
    namespace_id: &str,
    runtime_id: &str,
) -> Result<bool, DbErr> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"
        WITH gone AS (
            UPDATE "xdsd"."instances"
               SET "status"         = 'offline',
                   "offline_at"     = now(),
                   "offline_reason" = 'graceful_shutdown'
             WHERE "namespace_id" = $1::uuid
               AND "runtime_id" = $2
               AND "status" = 'active'
            RETURNING "service_id", "instance_key"
        ),
        ev AS (
            INSERT INTO "xdsd"."instance_events"
                ("namespace_id", "service_id", "instance_key", "runtime_id",
                 "event_type", "detail")
            SELECT $1::uuid, "service_id", "instance_key", $2, 'deregistered', '{}'::jsonb
              FROM gone
            RETURNING 1 AS "one"
        )
        SELECT count(*) AS "n" FROM ev
        "#,
        [namespace_id.into(), runtime_id.into()],
    );
    let row = db
        .query_one_raw(stmt)
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("注销结果".to_owned()))?;
    Ok(row.try_get::<i64>("", "n")? > 0)
}

/// 一条生命周期事件。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EventRow {
    pub id: String,
    pub service_id: String,
    pub instance_key: String,
    /// 稳定身份的原文（展示用）
    /// 这一轮注册在 Redis 里的实例 id；重启就换
    pub runtime_id: Option<String>,
    pub event_type: String,
    /// 事件细节的 JSON 文本（endpoint、offline_reason 等）
    pub detail: String,
    /// UTC，RFC3339
    pub created_at: String,
}

/// 查一个实例的历史事件，新的在前。
///
/// 按 `instance_key` 而不是 `runtime_id`：后者每次重启都换，用它查只能看到一轮，
/// 而「为什么重启了三次」恰恰要跨轮看。
/// 一个实例在存储侧的完整档案（生命周期部分）。
///
/// 与 Redis 快照是两份数据、各管一段：快照给「现在长什么样」（endpoint、权重、标签），
/// 这里给「它经历了什么」（首次注册、最近心跳、重启次数、下线原因）。展示层要的是
/// 两者合并后的视图，缺哪一半都会让人追问「怎么没有这个字段」。
#[derive(Debug, Clone)]
pub struct Lifecycle {
    pub instance_key: String,
    pub client_addr: String,
    pub runtime_id: String,
    /// `active` / `offline`
    pub status: String,
    /// 客户端主动注销的原因；`None` = 没下线或还在线
    pub offline_reason: Option<String>,
    pub restart_count: i32,
    pub registered_at: String,
    pub last_seen_at: String,
    pub offline_at: Option<String>,
}

/// 列出某个服务下所有实例的生命周期记录，按最近心跳倒序。
pub async fn list_lifecycle(
    db: &DatabaseConnection,
    service_id: &str,
) -> Result<Vec<Lifecycle>, DbErr> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "instance_key", "client_addr", "runtime_id", "status",
                  "offline_reason", "restart_count",
                  to_char("registered_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"') AS "registered_at",
                  to_char("last_seen_at"  AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"') AS "last_seen_at",
                  to_char("offline_at"    AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"') AS "offline_at"
             FROM "xdsd"."instances"
            WHERE "service_id" = $1::uuid
            ORDER BY "last_seen_at" DESC"#,
        [service_id.into()],
    );
    let mut out = Vec::new();
    for row in db.query_all_raw(stmt).await? {
        out.push(Lifecycle {
            instance_key: row.try_get("", "instance_key")?,
            client_addr: row.try_get("", "client_addr")?,
            runtime_id: row.try_get("", "runtime_id")?,
            status: row.try_get("", "status")?,
            offline_reason: row.try_get("", "offline_reason").ok(),
            restart_count: row.try_get("", "restart_count")?,
            registered_at: row.try_get("", "registered_at")?,
            last_seen_at: row.try_get("", "last_seen_at")?,
            offline_at: row.try_get("", "offline_at").ok(),
        });
    }
    Ok(out)
}

pub async fn events(
    db: &DatabaseConnection,
    namespace_id: &str,
    instance_key: &str,
    limit: u64,
) -> Result<Vec<EventRow>, DbErr> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "id"::text AS "id", "service_id"::text AS "service_id",
                  "instance_key", "runtime_id", "event_type",
                  "detail"::text AS "detail",
                  to_char("created_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "created_at"
             FROM "xdsd"."instance_events"
            WHERE "namespace_id" = $1::uuid
              AND "instance_key" = $2
            ORDER BY "created_at" DESC
            LIMIT $3"#,
        [namespace_id.into(), instance_key.into(), limit.into()],
    );
    let rows = db.query_all_raw(stmt).await?;
    rows.iter()
        .map(|row| {
            Ok(EventRow {
                id: row.try_get("", "id")?,
                service_id: row.try_get("", "service_id")?,
                instance_key: row.try_get("", "instance_key")?,
                runtime_id: row.try_get("", "runtime_id")?,
                event_type: row.try_get("", "event_type")?,
                detail: row.try_get("", "detail")?,
                created_at: row.try_get("", "created_at")?,
            })
        })
        .collect()
}

/// 把「很久没有动静」的 active 实例标成 offline，并逐条写事件。
///
/// **巡检是唯一的下线发现路径**：Redis 的 TTL 过期是静默的，没有可靠回调
/// （keyspace notification 不保证送达）。所以「下线时刻」的精度就是巡检间隔。
///
/// 判定条件是 `last_seen_at` 早于 `stale_secs`，所以 `last_seen_at` 的批量刷新
/// 间隔必须显著小于它，否则会把在线实例误判成离线。
///
/// 返回被标记的实例数。
pub async fn mark_offline(
    db: &DatabaseConnection,
    namespace_id: &str,
    stale_secs: i64,
    reason: &str,
) -> Result<u64, DbErr> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"
        WITH gone AS (
            UPDATE "xdsd"."instances"
               SET "status"         = 'offline',
                   "offline_at"     = now(),
                   "offline_reason" = $3
             WHERE "namespace_id" = $1::uuid
               AND "status" = 'active'
               AND "last_seen_at" < now() - ($2::bigint * interval '1 second')
            RETURNING "service_id", "instance_key", "runtime_id"
        ),
        ev AS (
            INSERT INTO "xdsd"."instance_events"
                ("namespace_id", "service_id", "instance_key", "runtime_id",
                 "event_type", "detail")
            SELECT $1::uuid, "service_id", "instance_key", "runtime_id",
                   'heartbeat_lost', jsonb_build_object('reason', $3::text)
              FROM gone
            RETURNING 1 AS "one"
        )
        SELECT count(*) AS "n" FROM ev
        "#,
        [namespace_id.into(), stale_secs.into(), reason.into()],
    );
    let row = db
        .query_one_raw(stmt)
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("巡检结果".to_owned()))?;
    Ok(row.try_get::<i64>("", "n")?.max(0) as u64)
}

/// 补建当月与次月的分区。启动时与每日各跑一次，幂等。
pub async fn ensure_partitions(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(Statement::from_string(
        DbBackend::Postgres,
        r#"DO $$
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
           END $$;"#,
    ))
    .await?;
    Ok(())
}

/// 丢掉早于保留期的整月分区。返回丢掉的月份数。
///
/// 分区名末尾 7 位是 `yyyymm`：按固定偏移切前缀会错位（切出 `26m11` 解析成 0026 年，
/// 于是所有分区都满足「早于 cutoff」被全删），所以一律从右侧取。
pub async fn drop_old_partitions(db: &DatabaseConnection, keep_days: i64) -> Result<u64, DbErr> {
    // 先列出该丢的，再逐个 DROP：DO 块拿不到删除数量，分两步才能给出计数
    let rows = db
        .query_all_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"SELECT c.relname AS "name"
                 FROM pg_class c
                 JOIN pg_inherits i ON i.inhrelid = c.oid
                 JOIN pg_class p ON p.oid = i.inhparent
                WHERE p.relname = 'instance_events'
                  AND p.relnamespace = '"xdsd"'::regnamespace
                  AND to_date(right(c.relname, 7), 'YYYY"m"MM') + interval '1 month'
                      <= (now() AT TIME ZONE 'UTC')::date - ($1::int)"#,
            [keep_days.into()],
        ))
        .await?;

    let mut dropped = 0u64;
    for row in rows {
        let name: String = row.try_get("", "name")?;
        // 名字来自系统表，正常只含 `[a-z0-9_]`；仍然校验一遍再拼 DDL
        if !name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
        {
            continue;
        }
        db.execute_unprepared(&format!(r#"DROP TABLE IF EXISTS "xdsd"."{name}""#))
            .await?;
        dropped += 1;
    }
    Ok(dropped)
}
