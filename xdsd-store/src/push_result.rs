//! 推送结果：按 (空间, 版本) 汇总 ACK / NACK。
//!
//! 写入是**累加**的：同一版本被反复推送、进程重启后继续累计，都不会把已有计数改成小值。
//! `nack_summary` 存的是最近一次刷新的窗口摘要（错误信息去重 + 窗口内次数），
//! 累计次数看 `nack_count`。

use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, DbErr, Statement};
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
