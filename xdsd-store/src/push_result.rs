//! 推送结果：按 (空间, 版本) 汇总 ACK / NACK。
//!
//! 写入是**累加**的：同一版本被反复推送、进程重启后继续累计，都不会把已有计数改成小值。
//! `nack_summary` 存的是最近一次刷新的窗口摘要（错误信息去重 + 窗口内次数），
//! 累计次数看 `nack_count`。

use sea_orm::sea_query::ArrayType;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, DbErr, Statement, Value};
use std::fmt;

/// 一次落库的推送结果。
#[derive(Debug, Clone)]
pub struct PushResult {
    pub namespace_id: String,
    /// 协议里的 `version_info`：空间级微秒时间戳
    pub version: i64,
    pub ack_count: i64,
    pub nack_count: i64,
    /// JSON 文本：`[{"message": "...", "count": 3}]`，没有 NACK 时为 `None`
    pub nack_summary: Option<String>,
}

/// Service-scoped contribution of one type-level xDS response.
#[derive(Debug, Clone)]
pub struct ServicePushResult {
    pub namespace_id: String,
    pub version: i64,
    pub type_url: String,
    pub service_id: String,
    pub ack_count: i64,
    pub nack_count: i64,
    pub nack_summary: Option<String>,
}

/// 读出的推送结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredPushResult {
    pub namespace_id: String,
    pub version: i64,
    pub ack_count: i64,
    pub nack_count: i64,
    pub nack_summary: Option<String>,
    /// UTC，RFC3339
    pub updated_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredServicePushResult {
    pub service_id: String,
    pub version: i64,
    pub type_url: String,
    pub ack_count: i64,
    pub nack_count: i64,
    pub nack_summary: Option<String>,
    pub updated_at: String,
}

#[derive(Debug)]
pub enum Error {
    Db(DbErr),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(err) => write!(f, "数据库错误: {err}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<DbErr> for Error {
    fn from(err: DbErr) -> Self {
        crate::notify_db_error(&err);
        Self::Db(err)
    }
}

/// 累加一条推送结果。同 (空间, 版本) 已存在则计数相加、摘要整体替换。
pub async fn record(db: &DatabaseConnection, result: &PushResult) -> Result<(), Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."push_results"
               ("namespace_id", "version", "ack_count", "nack_count", "nack_summary")
           VALUES ($1::uuid, $2::bigint, $3, $4, $5::jsonb)
           ON CONFLICT ("namespace_id", "version") DO UPDATE
              SET "ack_count"    = "push_results"."ack_count" + EXCLUDED."ack_count",
                  "nack_count"   = "push_results"."nack_count" + EXCLUDED."nack_count",
                  "nack_summary" = EXCLUDED."nack_summary",
                  "updated_at"   = now()"#,
        [
            result.namespace_id.clone().into(),
            result.version.into(),
            result.ack_count.into(),
            result.nack_count.into(),
            result.nack_summary.clone().into(),
        ],
    );
    db.execute_raw(stmt).await.map_err(Error::Db)?;
    Ok(())
}

/// 把一次类型级响应的回执累加到响应涉及的每个服务上。
pub async fn record_service(
    db: &DatabaseConnection,
    result: &ServicePushResult,
) -> Result<(), Error> {
    record_service_many(db, std::slice::from_ref(result)).await
}

/// 批量累加服务级回执。
///
/// 一次 flush 里同一版本通常有「服务数 × type_url」行，逐行 INSERT 会产生同量级的
/// 数据库往返，所以用数组参数一次性写入；整条语句原子生效，失败时调用方整批重试。
pub async fn record_service_many(
    db: &DatabaseConnection,
    results: &[ServicePushResult],
) -> Result<(), Error> {
    if results.is_empty() {
        return Ok(());
    }
    let namespaces = results
        .iter()
        .map(|row| row.namespace_id.clone().into())
        .collect();
    let versions = results.iter().map(|row| row.version.into()).collect();
    let type_urls = results
        .iter()
        .map(|row| row.type_url.clone().into())
        .collect();
    let services = results
        .iter()
        .map(|row| row.service_id.clone().into())
        .collect();
    let acks = results.iter().map(|row| row.ack_count.into()).collect();
    let nacks = results.iter().map(|row| row.nack_count.into()).collect();
    // 数组元素不能是 SQL NULL（sea-orm 的 `Vec<T>` 绑定遇到 None 会 panic），
    // 所以摘要用「空串 + 有无标记」两列传，SQL 里再用 CASE 折回 NULL。
    let summaries = results
        .iter()
        .map(|row| row.nack_summary.clone().unwrap_or_default().into())
        .collect();
    let has_summaries = results
        .iter()
        .map(|row| row.nack_summary.is_some().into())
        .collect();
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."push_service_results"
               ("namespace_id", "version", "type_url", "service_id",
                "ack_count", "nack_count", "nack_summary")
           SELECT ns, version, type_url, service_id, ack_count, nack_count,
                  CASE WHEN has_summary THEN summary::jsonb END
             FROM UNNEST(
               $1::uuid[], $2::bigint[], $3::text[], $4::uuid[],
               $5::bigint[], $6::bigint[], $7::text[], $8::boolean[]
           ) AS t(ns, version, type_url, service_id, ack_count, nack_count,
                  summary, has_summary)
           ON CONFLICT ("namespace_id", "version", "type_url", "service_id") DO UPDATE
              SET "ack_count"    = "push_service_results"."ack_count" + EXCLUDED."ack_count",
                  "nack_count"   = "push_service_results"."nack_count" + EXCLUDED."nack_count",
                  "nack_summary" = EXCLUDED."nack_summary",
                  "updated_at"   = now()"#,
        [
            array(ArrayType::String, namespaces),
            array(ArrayType::BigInt, versions),
            array(ArrayType::String, type_urls),
            array(ArrayType::String, services),
            array(ArrayType::BigInt, acks),
            array(ArrayType::BigInt, nacks),
            array(ArrayType::String, summaries),
            array(ArrayType::Bool, has_summaries),
        ],
    );
    db.execute_raw(stmt).await.map_err(Error::Db)?;
    Ok(())
}

fn array(kind: ArrayType, values: Vec<Value>) -> Value {
    Value::Array(kind, Some(Box::new(values)))
}

/// 读取某个服务近期的类型级响应回执。
pub async fn list_service(
    db: &DatabaseConnection,
    namespace_id: &str,
    service_id: &str,
    since: Option<&str>,
    limit: u64,
) -> Result<Vec<StoredServicePushResult>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "service_id"::text AS "service_id", "version"::bigint AS "version",
                  "type_url", "ack_count"::bigint AS "ack_count",
                  "nack_count"::bigint AS "nack_count", "nack_summary"::text AS "nack_summary",
                  to_char("updated_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "updated_at"
             FROM "xdsd"."push_service_results"
            WHERE "namespace_id" = $1::uuid
              AND "service_id" = $2::uuid
              AND ($3::timestamptz IS NULL OR "updated_at" >= $3::timestamptz)
            ORDER BY "updated_at" DESC, "version" DESC
            LIMIT $4"#,
        [
            namespace_id.into(),
            service_id.into(),
            since.map(str::to_string).into(),
            (limit as i64).into(),
        ],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter()
        .map(|row| {
            Ok(StoredServicePushResult {
                service_id: row.try_get("", "service_id")?,
                version: row.try_get("", "version")?,
                type_url: row.try_get("", "type_url")?,
                ack_count: row.try_get("", "ack_count")?,
                nack_count: row.try_get("", "nack_count")?,
                nack_summary: row.try_get("", "nack_summary")?,
                updated_at: row.try_get("", "updated_at")?,
            })
        })
        .collect::<Result<Vec<_>, DbErr>>()
        .map_err(Error::Db)
}

/// 按空间列推送结果，`since` 为空表示不限时间。按 `updated_at` 倒序。
pub async fn list(
    db: &DatabaseConnection,
    namespace_id: &str,
    since: Option<&str>,
    limit: u64,
) -> Result<Vec<StoredPushResult>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "namespace_id"::text AS "namespace_id", "version"::bigint AS "version",
                  "ack_count"::bigint AS "ack_count", "nack_count"::bigint AS "nack_count",
                  "nack_summary"::text AS "nack_summary",
                  to_char("updated_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "updated_at"
             FROM "xdsd"."push_results"
            WHERE "namespace_id" = $1::uuid
              AND ($2::timestamptz IS NULL OR "updated_at" >= $2::timestamptz)
            ORDER BY "updated_at" DESC
            LIMIT $3"#,
        [
            namespace_id.into(),
            since.map(str::to_string).into(),
            (limit as i64).into(),
        ],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter()
        .map(|row| {
            Ok(StoredPushResult {
                namespace_id: row.try_get("", "namespace_id")?,
                version: row.try_get("", "version")?,
                ack_count: row.try_get("", "ack_count")?,
                nack_count: row.try_get("", "nack_count")?,
                nack_summary: row.try_get("", "nack_summary")?,
                updated_at: row.try_get("", "updated_at")?,
            })
        })
        .collect::<Result<Vec<_>, DbErr>>()
        .map_err(Error::Db)
}

/// 读取可见空间里最近仍带 NACK 摘要的版本。
///
/// 调用方只传自己可读的空间 id；一次有界查询即可，前端不必逐空间发请求，
/// 也不会读到其它作用域的行。
pub async fn recent_nacks(
    db: &DatabaseConnection,
    namespace_ids: &[String],
    limit: u64,
) -> Result<Vec<StoredPushResult>, Error> {
    if namespace_ids.is_empty() || limit == 0 {
        return Ok(Vec::new());
    }
    let ids = Value::Array(
        ArrayType::String,
        Some(Box::new(
            namespace_ids
                .iter()
                .map(|id| Value::from(id.clone()))
                .collect(),
        )),
    );
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "namespace_id"::text AS "namespace_id", "version"::bigint AS "version",
                  "ack_count"::bigint AS "ack_count", "nack_count"::bigint AS "nack_count",
                  "nack_summary"::text AS "nack_summary",
                  to_char("updated_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "updated_at"
             FROM "xdsd"."push_results"
            WHERE "namespace_id" = ANY($1::uuid[])
              AND "updated_at" >= now() - interval '7 days'
              AND jsonb_typeof("nack_summary") = 'array'
              AND jsonb_array_length("nack_summary") > 0
            ORDER BY "updated_at" DESC, "namespace_id", "version" DESC
            LIMIT $2"#,
        [ids, (limit.min(100) as i64).into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter()
        .map(|row| {
            Ok(StoredPushResult {
                namespace_id: row.try_get("", "namespace_id")?,
                version: row.try_get("", "version")?,
                ack_count: row.try_get("", "ack_count")?,
                nack_count: row.try_get("", "nack_count")?,
                nack_summary: row.try_get("", "nack_summary")?,
                updated_at: row.try_get("", "updated_at")?,
            })
        })
        .collect::<Result<Vec<_>, DbErr>>()
        .map_err(Error::Db)
}
