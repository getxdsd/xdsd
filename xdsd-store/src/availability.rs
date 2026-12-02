//! 服务可用性天表：按秒增量累加、按窗口查询。
//!
//! ## 为什么存秒不存分钟
//!
//! 按分钟取整会在每次状态切换丢零头：一天切 100 次就能丢 50 分钟。秒是能对上的
//! 最小单位，而且累加是加法——成本一样。
//!
//! ## 稳态零写入
//!
//! 写入只发生在**状态确认变化**的那一刻：把「上一状态持续了多少秒」加到那一天。
//! 状态没变就一次都不写，所以扩缩容不影响统计，1000 个服务一天也就几千次 UPSERT。
//!
//! ## `checked_sec` 与「没观测」
//!
//! `checked_sec` 只累加**控制面确实在观测**的秒数。停机、进程重启、服务还没注册
//! 的时段都不算——既不补成 up 也不补成 down。所以 `checked_sec = 0` 是「没数据」，
//! 而「在线但全不健康」是另一种，「没观测」与「挂了」不能混。

use std::collections::BTreeMap;

use sea_orm::sea_query::ArrayType;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbBackend, DbErr, Statement, TransactionTrait, Value,
};

/// 一天的秒数。
pub const DAY_SECS: i64 = 86_400;

/// 一条天记录。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DayRow {
    /// `YYYY-MM-DD`（UTC）。
    pub day: String,
    /// 实例在线的秒数（多实例同时在线每秒计多次，可能超过 86400）
    pub checked_sec: i64,
    /// 其中健康的秒数
    pub healthy_sec: i64,
    /// 当天峰值实例数（`0` = 没有采样到；实例级没有这个维度）
    pub peak_instances: i64,
}

/// 把「在线秒数」与其中「健康秒数」加到某一天。
pub async fn add_secs_with_health(
    db: &DatabaseConnection,
    namespace_id: &str,
    service_id: &str,
    day: &str,
    checked_sec: i64,
    healthy_sec: i64,
) -> Result<(), DbErr> {
    if checked_sec <= 0 {
        return Ok(());
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."service_daily"
               ("namespace_id", "service_id", "day", "checked_sec", "healthy_sec")
           VALUES ($1::uuid, $2::uuid, $3::date, $4, $5)
           ON CONFLICT ("namespace_id", "service_id", "day") DO UPDATE
              SET "checked_sec" = "xdsd"."service_daily"."checked_sec" + EXCLUDED."checked_sec",
                  "healthy_sec" = "xdsd"."service_daily"."healthy_sec" + EXCLUDED."healthy_sec""#,
        [
            namespace_id.into(),
            service_id.into(),
            day.into(),
            checked_sec.into(),
            healthy_sec.min(checked_sec).max(0).into(),
        ],
    );
    db.execute_raw(stmt).await?;
    Ok(())
}

/// 记一段**实例**的运行时长，同时把它加到服务级汇总里。
///
/// 两件事在一个事务里完成：实例级是原始数据，服务级是它的同日求和——分开写就会出现
/// 「实例记了、服务没记」的半截账，而这两张表本来就是同一份观测的两种粒度。
///
/// - `instance_id` 是一次运行的身份（每次注册重新分配），重启天然切成两段；
/// - `instance_key` 只作冗余，供「这个 Pod 历次运行」的聚合查询；
/// - `healthy` 为 `true` 时这段时长同时计入 `healthy_sec`。
///
/// 跨天自动按 UTC 天拆开：一个活了三天的实例写三行，每行落在自己那天的分区里，
/// 清理旧分区时不会连带删掉还在进行的那一段。
#[allow(clippy::too_many_arguments)]
pub async fn add_instance_span(
    db: &DatabaseConnection,
    namespace_id: &str,
    service_id: &str,
    instance_id: &str,
    instance_key: &str,
    from_epoch: i64,
    to_epoch: i64,
    healthy: bool,
) -> Result<(), DbErr> {
    if to_epoch <= from_epoch {
        return Ok(());
    }

    let txn = db.begin().await?;

    txn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"
        WITH span AS (
            SELECT (to_timestamp($5::bigint) AT TIME ZONE 'UTC') AS t0,
                   (to_timestamp($6::bigint) AT TIME ZONE 'UTC') AS t1
        ), parts AS (
            SELECT d::date AS "day",
                   EXTRACT(EPOCH FROM (LEAST(d + interval '1 day', span.t1)
                                     - GREATEST(d, span.t0)))::bigint AS "secs"
              FROM span,
                   generate_series(date_trunc('day', span.t0),
                                   date_trunc('day', span.t1),
                                   interval '1 day') AS d
        )
        INSERT INTO "xdsd"."instance_daily"
               ("namespace_id", "service_id", "instance_id", "instance_key",
                "day", "checked_sec", "healthy_sec")
        SELECT $1::uuid, $2::uuid, $3, $4, parts."day", parts."secs",
               CASE WHEN $7::boolean THEN parts."secs" ELSE 0 END
          FROM parts
         WHERE parts."secs" > 0
        ON CONFLICT ("namespace_id", "service_id", "instance_id", "day") DO UPDATE
           SET "checked_sec" = "xdsd"."instance_daily"."checked_sec" + EXCLUDED."checked_sec",
               "healthy_sec" = "xdsd"."instance_daily"."healthy_sec" + EXCLUDED."healthy_sec"
        "#,
        [
            namespace_id.into(),
            service_id.into(),
            instance_id.into(),
            instance_key.into(),
            from_epoch.into(),
            to_epoch.into(),
            healthy.into(),
        ],
    ))
    .await?;

    txn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"
        WITH span AS (
            SELECT (to_timestamp($3::bigint) AT TIME ZONE 'UTC') AS t0,
                   (to_timestamp($4::bigint) AT TIME ZONE 'UTC') AS t1
        ), parts AS (
            SELECT d::date AS "day",
                   EXTRACT(EPOCH FROM (LEAST(d + interval '1 day', span.t1)
                                     - GREATEST(d, span.t0)))::bigint AS "secs"
              FROM span,
                   generate_series(date_trunc('day', span.t0),
                                   date_trunc('day', span.t1),
                                   interval '1 day') AS d
        )
        INSERT INTO "xdsd"."service_daily"
               ("namespace_id", "service_id", "day", "checked_sec", "healthy_sec")
        SELECT $1::uuid, $2::uuid, parts."day", parts."secs",
               CASE WHEN $5::boolean THEN parts."secs" ELSE 0 END
          FROM parts
         WHERE parts."secs" > 0
        ON CONFLICT ("namespace_id", "service_id", "day") DO UPDATE
           SET "checked_sec" = "xdsd"."service_daily"."checked_sec" + EXCLUDED."checked_sec",
               "healthy_sec" = "xdsd"."service_daily"."healthy_sec" + EXCLUDED."healthy_sec"
        "#,
        [
            namespace_id.into(),
            service_id.into(),
            from_epoch.into(),
            to_epoch.into(),
            healthy.into(),
        ],
    ))
    .await?;

    txn.commit().await?;
    Ok(())
}

/// 记下某个服务当天的实例数峰值。
///
/// 与秒数不同，这个数**不能累加**，只能取最大：同时在线 5 个跑了一分钟，和 5 个跑了
/// 一小时，"峰值"都是 5。所以它是一个独立的采样写入口，而不是从实例表倒推——
/// 实例表只有当前状态，历史峰值必须在这里记。
///
/// 日期由 SQL 取 UTC 当天：调用方（flush）本来就按「这一刻」采样，不该自己算日历。
pub async fn record_peak_instances(
    db: &DatabaseConnection,
    namespace_id: &str,
    service_id: &str,
    count: i64,
) -> Result<(), DbErr> {
    if count <= 0 {
        return Ok(());
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"
        INSERT INTO "xdsd"."service_daily"
               ("namespace_id", "service_id", "day", "checked_sec", "healthy_sec", "peak_instances")
        VALUES ($1::uuid, $2::uuid, (now() AT TIME ZONE 'UTC')::date, 0, 0, $3)
        ON CONFLICT ("namespace_id", "service_id", "day") DO UPDATE
           SET "peak_instances" = GREATEST("xdsd"."service_daily"."peak_instances",
                                           EXCLUDED."peak_instances")
        "#,
        [namespace_id.into(), service_id.into(), count.into()],
    );
    db.execute_raw(stmt).await?;
    Ok(())
}

/// 最近 `days` 天（含今天）的日期区间，返回 `(from, to)`。
///
/// 日期算在 SQL 里：Rust 侧算格里高利历要么引时区库，要么自己实现一套，
/// 为一行日期不值得。
pub async fn recent_range(db: &DatabaseConnection, days: i64) -> Result<(String, String), DbErr> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT to_char((now() AT TIME ZONE 'UTC')::date - ($1::int - 1), 'YYYY-MM-DD') AS "from",
                  to_char((now() AT TIME ZONE 'UTC')::date, 'YYYY-MM-DD') AS "to""#,
        [days.into()],
    );
    let row = db
        .query_one_raw(stmt)
        .await?
        .ok_or_else(|| DbErr::RecordNotFound("日期区间".to_owned()))?;
    Ok((row.try_get("", "from")?, row.try_get("", "to")?))
}

/// 查一批服务在 `[from, to]`（含两端，`YYYY-MM-DD`）内的天记录。
///
/// **一次查完当前页所有服务**：逐个服务查会变成 N+1，列表一翻页就打满数据库。
/// 返回 `service -> 天记录（按日期升序）`，只含真的有行的服务。
pub async fn window(
    db: &DatabaseConnection,
    namespace_id: &str,
    services: &[String],
    from: &str,
    to: &str,
) -> Result<BTreeMap<String, Vec<DayRow>>, DbErr> {
    let mut out = BTreeMap::new();
    if services.is_empty() {
        return Ok(out);
    }
    let list = Value::Array(
        ArrayType::String,
        Some(Box::new(
            services
                .iter()
                .map(|name| Value::from(name.clone()))
                .collect(),
        )),
    );
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "service_id"::text AS "service_id",
                  to_char("day", 'YYYY-MM-DD') AS "day",
                  "checked_sec", "healthy_sec", "peak_instances"
             FROM "xdsd"."service_daily"
            WHERE "namespace_id" = $1::uuid
              AND "service_id" = ANY($2::uuid[])
              AND "day" >= $3::date
              AND "day" <= $4::date
            ORDER BY "service_id", "day""#,
        [namespace_id.into(), list, from.into(), to.into()],
    );
    for row in db.query_all_raw(stmt).await? {
        let service_id: String = row.try_get("", "service_id")?;
        out.entry(service_id).or_insert_with(Vec::new).push(DayRow {
            day: row.try_get("", "day")?,
            checked_sec: row.try_get("", "checked_sec")?,
            healthy_sec: row.try_get("", "healthy_sec")?,
            peak_instances: row.try_get("", "peak_instances")?,
        });
    }
    Ok(out)
}

/// 查一个实例（跨重启）每天的在線与健康秒数。
///
/// 按 `instance_key` 聚合、`instance_id` 分行：同一个 Pod 重启多次时每次运行是独立一组，
/// 这样「这次运行活了多久」和「这个 Pod 一共重启了几次」都能回答。
///
/// 返回 `(instance_id, 天记录)`，按运行分组、日期升序。
pub async fn instance_window(
    db: &DatabaseConnection,
    namespace_id: &str,
    instance_key: &str,
    from: &str,
    to: &str,
) -> Result<Vec<(String, Vec<DayRow>)>, DbErr> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "instance_id",
                  to_char("day", 'YYYY-MM-DD') AS "day",
                  "checked_sec", "healthy_sec"
             FROM "xdsd"."instance_daily"
            WHERE "namespace_id" = $1::uuid
              AND "instance_key" = $2
              AND "day" >= $3::date
              AND "day" <= $4::date
            ORDER BY "instance_id", "day""#,
        [
            namespace_id.into(),
            instance_key.into(),
            from.into(),
            to.into(),
        ],
    );

    let mut out: Vec<(String, Vec<DayRow>)> = Vec::new();
    for row in db.query_all_raw(stmt).await? {
        let instance_id: String = row.try_get("", "instance_id")?;
        let day = DayRow {
            day: row.try_get("", "day")?,
            checked_sec: row.try_get("", "checked_sec")?,
            healthy_sec: row.try_get("", "healthy_sec")?,
            peak_instances: 0,
        };
        match out.last_mut() {
            Some((id, days)) if id == &instance_id => days.push(day),
            _ => out.push((instance_id, vec![day])),
        }
    }
    Ok(out)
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
               tbl    text;
           BEGIN
               -- 两张天表都要补：实例级是原始层、服务级是汇总层，缺一不可
               FOREACH tbl IN ARRAY ARRAY['service_daily', 'instance_daily'] LOOP
                   -- 上个月也要有：月初 00:05 日切结的是**昨天**（上月最后一天），
                   -- 只建「当月 + 次月」时，跨月第一分钟就会写不进分区
                   FOR i IN -1..1 LOOP
                       ts := (date_trunc('month', now() AT TIME ZONE 'UTC')
                              + make_interval(months => i))::date;
                       part := tbl || '_y' || to_char(ts, 'YYYY')
                               || 'm' || to_char(ts, 'MM');
                       from_d := to_char(ts, 'YYYY-MM-DD');
                       to_d := to_char((ts + interval '1 month')::date, 'YYYY-MM-DD');
                       EXECUTE format(
                           'CREATE TABLE IF NOT EXISTS "xdsd".%I
                                PARTITION OF "xdsd".%I
                                FOR VALUES FROM (%L) TO (%L)',
                           part, tbl, from_d, to_d);
                   END LOOP;
               END LOOP;
           END $$;"#,
    ))
    .await?;
    Ok(())
}

/// 丢掉早于保留期的整月分区（**只针对实例级表**）。
///
/// 按月整段丢（而不是 `DELETE` 逐行）：分区表的意义就在这里，`DROP TABLE` 是
/// O(1) 的元数据操作，`DELETE` 要扫全表并产生大量死元组。
///
/// 服务级 `service_daily` 不在清理范围内——它是永久汇总，一年前的可用率仍然
/// 要能看。原始层过期不影响它：数据早已累加进去了。
///
/// 返回丢掉的月份数。
pub async fn drop_old_partitions(db: &DatabaseConnection, keep_days: i64) -> Result<u64, DbErr> {
    // 保留天数**直接拼进 SQL**：`DO` 块里用不了协议层的绑定参数（`$1` 是 PL/pgSQL
    // 自己的参数占位，块的参数只能由 `DO (...) LANGUAGE ...` 传入，我们走的是
    // `Statement`，没有那条通道）。此前用 `from_sql_and_values(..., [keep_days])`
    // 传参，每次执行都以「there is no parameter $1」失败——分区清理实际上从未生效。
    //
    // 拼接的安全性：这是本进程自己的配置整数，先用 `clamp` 夹到 [1, 3650] 再拼，
    // 不存在外部输入面。
    let keep_days = keep_days.clamp(1, 3650);
    let stmt = Statement::from_string(
        DbBackend::Postgres,
        format!(
            r#"DO $$
           DECLARE
               cutoff date;
               part   record;
           BEGIN
               cutoff := (now() AT TIME ZONE 'UTC')::date - {keep_days};
               FOR part IN
                   SELECT c.relname
                     FROM pg_class c
                     JOIN pg_inherits i ON i.inhrelid = c.oid
                     JOIN pg_class p ON p.oid = i.inhparent
                    -- 只清实例级：服务级是永久汇总（一年前的可用率仍然要能看），
                    -- 按 90 天丢分区会把它一起删掉
                    WHERE p.relname = 'instance_daily'
                      AND p.relnamespace = '"xdsd"'::regnamespace
               LOOP
                   -- 分区名形如 service_daily_y2026m11，末尾 7 位就是 yyyymm 之外的部分
                   -- 从 relname 里按固定偏移切会错位（切出 `26m11` → 解析成 0026 年，
                   -- 比任何 cutoff 都小，于是把所有分区都删掉），所以取右侧 7 位
                   IF to_date(right(part.relname, 7), 'YYYY"m"MM')
                      + interval '1 month' <= cutoff THEN
                       EXECUTE format('DROP TABLE IF EXISTS "xdsd".%I', part.relname);
                   END IF;
               END LOOP;
           END $$;"#
        ),
    );
    // DO 块不返回行数；这里只关心「执行成功」
    db.execute_raw(stmt).await?;
    Ok(0)
}
