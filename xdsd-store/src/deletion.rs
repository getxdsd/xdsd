//! 空间删除作业：进度可查，且**一旦开始就必须删完**。
//!
//! 一行一次尝试。客户端先拿到作业，再轮询 `steps` 看「跑到哪一步、还剩几步」。
//!
//! 三条口径：
//! - **无外键**：空间会被删掉，作业记录留着供事后追溯，清理归 `OPS-04`；
//! - **一个空间同时只有一个未完成作业**（部分唯一索引兜底）：并发点删除不会起
//!   两个任务互相踩；
//! - **失败也要有个交代**：`failed` 只出现在「删库」这一步（PG 不可用）；其余
//!   阶段超时一律记 `degraded` 并继续——删除是运维的明确意图，卡在中途比删偏更糟。

use sea_orm::sea_query::ArrayType;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, DbErr, Statement, Value};
use serde::{Deserialize, Serialize};
use std::fmt;

/// 删除模式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// 按计划删：先等数据面把该空间推空（有超时，超时转降级）。
    Planned,
    /// 强制删：不等数据面，直接清。
    Forced,
}

impl Mode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Planned => "planned",
            Self::Forced => "forced",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "planned" => Some(Self::Planned),
            "forced" => Some(Self::Forced),
            _ => None,
        }
    }
}

/// 作业整体阶段。`done` / `degraded` / `failed` 是终态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Queued,
    Marking,
    WaitingDataPlane,
    PurgingRedis,
    PurgingDb,
    Done,
    /// 走完了但至少一步降级过（超时/清 Redis 失败）：数据删干净了，过程不完美。
    Degraded,
    Failed,
}

impl Phase {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Marking => "marking",
            Self::WaitingDataPlane => "waiting_data_plane",
            Self::PurgingRedis => "purging_redis",
            Self::PurgingDb => "purging_db",
            Self::Done => "done",
            Self::Degraded => "degraded",
            Self::Failed => "failed",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "queued" => Some(Self::Queued),
            "marking" => Some(Self::Marking),
            "waiting_data_plane" => Some(Self::WaitingDataPlane),
            "purging_redis" => Some(Self::PurgingRedis),
            "purging_db" => Some(Self::PurgingDb),
            "done" => Some(Self::Done),
            "degraded" => Some(Self::Degraded),
            "failed" => Some(Self::Failed),
            _ => None,
        }
    }

    pub const fn finished(self) -> bool {
        matches!(self, Self::Done | Self::Degraded | Self::Failed)
    }
}

/// 单个步骤的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepState {
    /// 还没开始。
    Pending,
    /// 正在跑。
    Running,
    Done,
    /// 走了但降级了（超时、出错但不阻断）。
    Degraded,
    Failed,
}

/// 一步的流水。`detail` 给人看，`ms` 是耗时。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Step {
    pub name: String,
    pub state: StepState,
    pub detail: Option<String>,
    pub ms: Option<u64>,
}

impl Step {
    pub fn pending(name: &str) -> Self {
        Self {
            name: name.to_string(),
            state: StepState::Pending,
            detail: None,
            ms: None,
        }
    }
}

/// 一次删除尝试。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Job {
    pub id: String,
    pub namespace_id: String,
    pub namespace_name: String,
    pub mode: Mode,
    pub phase: Phase,
    pub steps: Vec<Step>,
    pub error: Option<String>,
    /// UTC RFC3339
    pub started_at: String,
    /// UTC RFC3339
    pub updated_at: String,
    /// UTC RFC3339；未结束为 `None`。
    pub finished_at: Option<String>,
}

#[derive(Debug)]
pub enum Error {
    Db(DbErr),
    /// 该空间已有未完成的删除作业。
    InProgress(String),
    NotFound,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(err) => write!(f, "数据库错误: {err}"),
            Self::InProgress(id) => write!(f, "该空间已有删除正在进行中（作业 {id}）"),
            Self::NotFound => write!(f, "删除作业不存在"),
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

const COLUMNS: &str = r#""id"::text AS "id", "namespace_id"::text AS "namespace_id",
       "namespace_name", "mode", "phase", "steps"::text AS "steps", "error",
       to_char("started_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "started_at",
       to_char("updated_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "updated_at",
       to_char("finished_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS"Z"') AS "finished_at""#;

fn map_row(row: &sea_orm::QueryResult) -> Result<Job, Error> {
    let raw_mode: String = row.try_get("", "mode").map_err(Error::Db)?;
    let raw_phase: String = row.try_get("", "phase").map_err(Error::Db)?;
    let raw_steps: String = row.try_get("", "steps").map_err(Error::Db)?;
    Ok(Job {
        id: row.try_get("", "id").map_err(Error::Db)?,
        namespace_id: row.try_get("", "namespace_id").map_err(Error::Db)?,
        namespace_name: row.try_get("", "namespace_name").map_err(Error::Db)?,
        mode: Mode::parse(&raw_mode)
            .ok_or_else(|| Error::Db(DbErr::Type(format!("未知的删除模式 `{raw_mode}`"))))?,
        phase: Phase::parse(&raw_phase)
            .ok_or_else(|| Error::Db(DbErr::Type(format!("未知的删除阶段 `{raw_phase}`"))))?,
        steps: serde_json::from_str(&raw_steps).unwrap_or_default(),
        error: row.try_get("", "error").map_err(Error::Db)?,
        started_at: row.try_get("", "started_at").map_err(Error::Db)?,
        updated_at: row.try_get("", "updated_at").map_err(Error::Db)?,
        finished_at: row.try_get("", "finished_at").map_err(Error::Db)?,
    })
}

/// 建一个作业。该空间已有未完成作业时返回 [`Error::InProgress`]（带那个作业的 id）。
pub async fn start(
    db: &DatabaseConnection,
    namespace: &crate::namespace::Namespace,
    mode: Mode,
    steps: Vec<Step>,
) -> Result<Job, Error> {
    let steps_json = serde_json::to_string(&steps).unwrap_or_else(|_| "[]".to_string());
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"INSERT INTO "xdsd"."namespace_deletions"
                   ("namespace_id", "namespace_name", "mode", "phase", "steps")
               VALUES ($1::uuid, $2::citext, $3, $4, $5::jsonb)
               RETURNING {COLUMNS}"#
        ),
        [
            namespace.id.clone().into(),
            namespace.name.clone().into(),
            mode.as_str().into(),
            Phase::Queued.as_str().into(),
            steps_json.into(),
        ],
    );
    match db.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row),
        Ok(None) => Err(Error::NotFound),
        Err(err) if err.to_string().contains("namespace_deletions_active_key") => {
            match latest_active(db, &namespace.id).await? {
                Some(job) => Err(Error::InProgress(job.id)),
                None => Err(Error::Db(err)),
            }
        }
        Err(err) => Err(Error::Db(err)),
    }
}

/// 该空间最近一次作业（含已完成的历史）。
pub async fn latest(db: &DatabaseConnection, namespace_id: &str) -> Result<Option<Job>, Error> {
    if uuid::Uuid::parse_str(namespace_id).is_err() {
        return Ok(None);
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {COLUMNS} FROM "xdsd"."namespace_deletions"
                WHERE "namespace_id" = $1::uuid
             ORDER BY "started_at" DESC
                LIMIT 1"#
        ),
        [namespace_id.into()],
    );
    match db.query_one_raw(stmt).await.map_err(Error::Db)? {
        Some(row) => Ok(Some(map_row(&row)?)),
        None => Ok(None),
    }
}

/// 最近仍在进行或已降级的删除作业，每个可见空间至多返回最近一条。
pub async fn recent_active_or_degraded(
    db: &DatabaseConnection,
    namespace_ids: &[String],
    include_all: bool,
    limit: u64,
) -> Result<Vec<Job>, Error> {
    if (!include_all && namespace_ids.is_empty()) || limit == 0 {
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
        format!(
            r#"SELECT * FROM (
                   SELECT DISTINCT ON ("namespace_id") {COLUMNS}
                     FROM "xdsd"."namespace_deletions"
                    WHERE $1::boolean OR "namespace_id" = ANY($2::uuid[])
                    ORDER BY "namespace_id", "started_at" DESC
               ) latest
               WHERE latest."finished_at" IS NULL OR latest."phase" = 'degraded'
               ORDER BY latest."updated_at" DESC
               LIMIT $3"#
        ),
        [include_all.into(), ids, (limit.min(100) as i64).into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter().map(map_row).collect()
}

async fn latest_active(db: &DatabaseConnection, namespace_id: &str) -> Result<Option<Job>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {COLUMNS} FROM "xdsd"."namespace_deletions"
                WHERE "namespace_id" = $1::uuid AND "finished_at" IS NULL"#
        ),
        [namespace_id.into()],
    );
    match db.query_one_raw(stmt).await.map_err(Error::Db)? {
        Some(row) => Ok(Some(map_row(&row)?)),
        None => Ok(None),
    }
}

/// 写回进度。调用方改完 `job.phase` / `job.steps` / `job.error` 后调一次。
pub async fn save(db: &DatabaseConnection, job: &Job) -> Result<(), Error> {
    let steps_json = serde_json::to_string(&job.steps).unwrap_or_else(|_| "[]".to_string());
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."namespace_deletions"
              SET "phase" = $2,
                  "steps" = $3::jsonb,
                  "error" = $4,
                  "updated_at" = now(),
                  "finished_at" = CASE WHEN $5 THEN now() ELSE "finished_at" END
            WHERE "id" = $1::uuid"#,
        [
            job.id.clone().into(),
            job.phase.as_str().into(),
            steps_json.into(),
            job.error.clone().into(),
            job.phase.finished().into(),
        ],
    );
    db.execute_raw(stmt).await.map_err(Error::Db)?;
    Ok(())
}

/// 起点：把 todo 阶段流水一次性排好，客户端一拿到作业就能看到「一共几步、还差几步」。
pub fn plan_steps(mode: Mode) -> Vec<Step> {
    let mut steps = vec![Step::pending("mark_deleting")];
    if mode == Mode::Planned {
        steps.push(Step::pending("wait_data_plane"));
    }
    steps.push(Step::pending("purge_redis"));
    steps.push(Step::pending("purge_db"));
    steps
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn phases_round_trip() {
        for phase in [
            Phase::Queued,
            Phase::Marking,
            Phase::WaitingDataPlane,
            Phase::PurgingRedis,
            Phase::PurgingDb,
            Phase::Done,
            Phase::Degraded,
            Phase::Failed,
        ] {
            assert_eq!(Phase::parse(phase.as_str()), Some(phase));
        }
        assert_eq!(Phase::parse("running"), None);
        assert!(Phase::Done.finished() && Phase::Failed.finished());
        assert!(!Phase::PurgingDb.finished());
    }

    #[test]
    fn planned_has_the_data_plane_step_forced_does_not() {
        let planned: Vec<_> = plan_steps(Mode::Planned)
            .into_iter()
            .map(|step| step.name)
            .collect();
        assert_eq!(
            planned,
            [
                "mark_deleting",
                "wait_data_plane",
                "purge_redis",
                "purge_db"
            ]
        );
        let forced: Vec<_> = plan_steps(Mode::Forced)
            .into_iter()
            .map(|step| step.name)
            .collect();
        assert_eq!(forced, ["mark_deleting", "purge_redis", "purge_db"]);
    }
}
