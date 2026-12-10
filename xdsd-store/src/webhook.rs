//! Webhook 订阅者管理与投递队列（outbox）。
//!
//! 订阅者只有一种：**全局 hook**。管理员在设置页自由创建，从事件目录
//! （[`xdsd_core::webhook::EVENT_DEFS`]）里选事件订阅；事件的名称、说明
//! 与可用上下文变量在代码里，库里只存订阅关系与投递参数（`definition`
//! YAML：url、method、headers、redirect、冷却、body 模板，映射到
//! `xdsd-core::webhook::HookConfig`）。
//!
//! 事件本身带空间信息（空间 id / 空间名在 payload 与 context 里），那是
//! **事件的上下文**，不是订阅范围——hook 要不要收某类事件由它订阅的事件
//! 类型决定，订阅者表里没有空间维度。
//!
//! 两类路径分得很清：
//! - **管理路径**（CRUD、轮换密钥）：审计闸门全覆盖，写事务内落审计，
//!   失败整笔回滚。webhook 不影响 xDS 资源集，**不推进空间版本**。
//! - **投递路径**（`enqueue_one` / `claim_due` / `record_result`）：运行时
//!   高频，不进审计。事件先落 outbox 再由后台任务异步投递，管理写路径
//!   不因对端慢而变慢。投递行带 `context` jsonb——触发时展开的上下文
//!   Map（空间 id/名、主体、动作等），模板替换与排障都以它为准。
//!
//! 冷却窗口靠部分唯一索引（同 `(webhook_id, dedup_key)` 同时只有一条
//! pending）+ upsert：窗口内重复事件不新建记录，给已有那条的
//! `occurrences + 1`，payload 里的计数同步前移（窗口长度保留首次的）。
//! 每订阅者的硬上限（条/分钟）是进程内存态，由调用方在入队**前**执行——
//! 队列堆满注定被丢的记录没有意义。

use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, DbErr, Statement, TransactionTrait};
use serde_json::json;

use crate::audit;
use crate::config::is_unique_violation;
use xdsd_core::webhook::{self, Event, EventKind, HookConfig, HookConfigError};

/// 一次投递的尝试上限。超过后标 `failed`，不再重试。
pub const MAX_ATTEMPTS: u32 = 5;

/// 空间级 webhook 定义里冷却时间的缺省值（YAML 未写 `cooldown_secs` 时）。
pub const DEFAULT_WINDOW_SECS: u32 = 60;

/// 领取后暂缓再次领取的租约；高于 curl 的 5 秒请求超时，进程崩溃后仍可恢复。
const CLAIM_LEASE_SECS: i64 = 10;

/// Webhook 操作失败。
#[derive(Debug)]
pub enum Error {
    Db(DbErr),
    NotFound,
    /// 已有同名 hook。
    DuplicateName,
    /// `name` 为空或超长。
    InvalidName,
    /// 定义 YAML 解析或校验失败。
    InvalidDefinition(HookConfigError),
    /// 签名密钥太短。
    InvalidSecret,
    /// 订阅的事件类型不认识或有重复。
    InvalidEvents(webhook::SubscriptionError),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Db(err) => write!(f, "数据库错误: {err}"),
            Self::NotFound => write!(f, "webhook 不存在"),
            Self::DuplicateName => write!(f, "已有同名 webhook"),
            Self::InvalidName => write!(f, "名称不能为空，且不能超过 {MAX_NAME_CHARS} 个字符"),
            Self::InvalidDefinition(err) => write!(f, "hook 定义不合法：{err}"),
            Self::InvalidSecret => write!(f, "签名密钥至少 16 字节"),
            Self::InvalidEvents(err) => write!(f, "订阅的事件类型不合法: {err}"),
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

/// 一条订阅者记录。**不含 secret**——secret 只在创建与轮换的返回值里出现。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub id: String,
    pub name: String,
    /// hook 详细定义（YAML 原文）。
    pub definition: String,
    /// 订阅的事件类型；空 = 全部。
    pub events: Vec<String>,
    pub created_by: String,
    /// UTC RFC3339
    pub created_at: String,
    /// UTC RFC3339
    pub updated_at: String,
    /// UTC RFC3339；`None` = 启用。
    pub disabled_at: Option<String>,
    /// 最近一次成功投递的时刻（模拟发送不计入）。
    pub last_triggered_at: Option<String>,
}

/// 创建结果：记录 + 明文 secret（只此一次）。
#[derive(Debug)]
pub struct Created {
    pub record: Record,
    pub secret: String,
}

/// 投递路径用的订阅者视图（带 secret：签名要在投递时算）。
#[derive(Debug, Clone)]
pub struct Subscriber {
    pub id: String,
    pub name: String,
    pub definition: String,
    pub secret: String,
}

/// 从队列领出的一条待投递。
#[derive(Debug, Clone)]
pub struct Delivery {
    pub id: String,
    pub webhook_id: String,
    pub webhook_name: String,
    /// hook 定义（YAML 原文），投递方解析成 `HookConfig` 用。
    pub definition: String,
    pub secret: String,
    pub event: String,
    /// 投递体（JSON 文本或模板渲染结果），原样发出。
    pub payload: String,
    /// 触发时展开的上下文 Map（发送日志），模板替换以它为准。
    pub context: serde_json::Map<String, serde_json::Value>,
    pub occurrences: u32,
    pub window_secs: u32,
    /// 本次是第几次尝试（领取时已自增）。
    pub attempts: u32,
}

/// 入队结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// 新建了一条 pending。
    Inserted { delivery_id: String },
    /// 命中冷却窗口：复用已有 pending，`occurrences` 是累计后的次数。
    Merged {
        delivery_id: String,
        occurrences: u32,
    },
}

const COLUMNS: &str = r#""id"::text AS "id",
       "name", "definition", "events", "created_by",
       to_char("created_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "created_at",
       to_char("updated_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "updated_at",
       to_char("disabled_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "disabled_at",
       to_char("last_triggered_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "last_triggered_at""#;

fn map_row(row: &sea_orm::QueryResult) -> Result<Record, Error> {
    let events: serde_json::Value = row.try_get("", "events").map_err(Error::Db)?;
    Ok(Record {
        id: row.try_get("", "id").map_err(Error::Db)?,
        name: row.try_get("", "name").map_err(Error::Db)?,
        definition: row.try_get("", "definition").map_err(Error::Db)?,
        events: parse_events(&events),
        created_by: row.try_get("", "created_by").map_err(Error::Db)?,
        created_at: row.try_get("", "created_at").map_err(Error::Db)?,
        updated_at: row.try_get("", "updated_at").map_err(Error::Db)?,
        disabled_at: row.try_get("", "disabled_at").map_err(Error::Db)?,
        last_triggered_at: row.try_get("", "last_triggered_at").map_err(Error::Db)?,
    })
}

/// 订阅列表入库格式是 jsonb 字符串数组；库里的脏数据按空处理而不是炸读取路径。
fn parse_events(value: &serde_json::Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| {
            items
                .iter()
                .filter_map(|item| item.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default()
}

/// 名称的最大字符数。名称只用于显示、唯一性判定与日志，不参与命令拼装，
/// 因此不限制字符集——中文、空格、emoji 都能用，只挡空名和超长名。
pub const MAX_NAME_CHARS: usize = 128;

fn valid_name(name: &str) -> bool {
    let len = name.chars().count();
    (1..=MAX_NAME_CHARS).contains(&len)
}

/// 校验定义 YAML 并返回解析结果。定义里 URL 允许为空（= 未配置，先建
/// 后配），其余字段当场校验，保存时报错而不是投递时才发现。
fn checked_definition(definition: &str, default_cooldown_secs: u32) -> Result<HookConfig, Error> {
    HookConfig::parse(definition, default_cooldown_secs).map_err(Error::InvalidDefinition)
}

/// 校验订阅列表；空列表合法（= 全部订阅），存空数组。
fn checked_events(events: &[String]) -> Result<serde_json::Value, Error> {
    webhook::validate_subscription(events).map_err(Error::InvalidEvents)?;
    Ok(json!(events))
}

/// 签名密钥：32 字节 CSPRNG 的十六进制表示。
fn new_secret() -> String {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("系统随机源不可用");
    let mut hex = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn is_check_violation(err: &DbErr) -> bool {
    err.to_string().contains("23514")
}

/// 新建 hook，返回的 secret 只此一次。
#[allow(clippy::too_many_arguments)]
pub async fn create(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    name: &str,
    definition: &str,
    secret: Option<&str>,
    events: &[String],
) -> Result<Created, Error> {
    if !valid_name(name) {
        return Err(Error::InvalidName);
    }
    checked_definition(definition, DEFAULT_WINDOW_SECS)?;
    let secret = match secret {
        Some(secret) if secret.len() >= 16 => secret.to_owned(),
        Some(_) => return Err(Error::InvalidSecret),
        None => new_secret(),
    };
    let events = checked_events(events)?;
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"INSERT INTO "xdsd"."webhooks"
                   ("name", "definition", "secret", "events", "created_by")
               VALUES ($1::citext, $2, $3, $4::jsonb, $5::citext)
               RETURNING {COLUMNS}"#
        ),
        [
            name.into(),
            definition.into(),
            secret.clone().into(),
            events.to_string().into(),
            meta.actor.clone().into(),
        ],
    );
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        Ok(None) => return Err(Error::Db(DbErr::RecordNotInserted)),
        Err(err) if is_unique_violation(&err) => return Err(Error::DuplicateName),
        Err(err) if is_check_violation(&err) => return Err(Error::InvalidName),
        Err(err) => return Err(Error::Db(err)),
    };
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: None,
            action: audit::action::WEBHOOK_CREATE,
            resource_type: audit::resource::WEBHOOK,
            resource_key: record.id.clone(),
            old_value: None,
            // secret 不进审计：能算签名的密钥少一处暴露是一处
            new_value: Some(
                json!({
                    "name": record.name,
                    "definition": record.definition,
                    "events": record.events,
                })
                .to_string(),
            ),
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(Created { record, secret })
}

/// 列出全部 hook（含禁用的，靠字段区分）。
pub async fn list(db: &DatabaseConnection) -> Result<Vec<Record>, Error> {
    let stmt = Statement::from_string(
        DbBackend::Postgres,
        format!(
            r#"SELECT {COLUMNS} FROM "xdsd"."webhooks"
             ORDER BY "created_at" DESC, "name""#
        ),
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter().map(map_row).collect()
}

/// 按 id 查一条。
pub async fn get(db: &DatabaseConnection, id: &str) -> Result<Record, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(r#"SELECT {COLUMNS} FROM "xdsd"."webhooks" WHERE "id" = $1::uuid"#),
        [id.into()],
    );
    match db.query_one_raw(stmt).await.map_err(Error::Db)? {
        Some(row) => map_row(&row),
        None => Err(Error::NotFound),
    }
}

/// 更新定义、订阅列表与名称。`name` 传 `None` = 保持不变；改名撞上
/// 同范围已有名称时报 `DuplicateName`。secret 走轮换，不在这里改。
pub async fn update(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    id: &str,
    name: Option<&str>,
    definition: &str,
    events: &[String],
) -> Result<Record, Error> {
    if let Some(name) = name
        && !valid_name(name)
    {
        return Err(Error::InvalidName);
    }
    checked_definition(definition, DEFAULT_WINDOW_SECS)?;
    let events = checked_events(events)?;
    let txn = db.begin().await?;
    let old = fetch_for_write(&txn, id).await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"UPDATE "xdsd"."webhooks"
                  SET "name" = COALESCE($1::citext, "name"),
                      "definition" = $2, "events" = $3::jsonb, "updated_at" = now()
                WHERE "id" = $4::uuid
            RETURNING {COLUMNS}"#
        ),
        [
            name.map(str::to_owned).into(),
            definition.into(),
            events.to_string().into(),
            id.into(),
        ],
    );
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        Ok(None) => return Err(Error::Db(DbErr::RecordNotInserted)),
        Err(err) if is_unique_violation(&err) => return Err(Error::DuplicateName),
        Err(err) => return Err(Error::Db(err)),
    };
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: None,
            action: audit::action::WEBHOOK_UPDATE,
            resource_type: audit::resource::WEBHOOK,
            resource_key: record.id.clone(),
            old_value: Some(
                json!({"name": old.name, "definition": old.definition, "events": old.events})
                    .to_string(),
            ),
            new_value: Some(
                json!({"name": record.name, "definition": record.definition, "events": record.events})
                    .to_string(),
            ),
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 启用 / 禁用。禁用后不再入新队，已在队列的继续投完（由投递任务保证）。
pub async fn set_disabled(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    id: &str,
    disabled: bool,
) -> Result<Record, Error> {
    let txn = db.begin().await?;
    let old = fetch_for_write(&txn, id).await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"UPDATE "xdsd"."webhooks"
                  SET "disabled_at" = CASE WHEN $1::bool THEN now() ELSE NULL END,
                      "updated_at" = now()
                WHERE "id" = $2::uuid
            RETURNING {COLUMNS}"#
        ),
        [disabled.into(), id.into()],
    );
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        Ok(None) => return Err(Error::Db(DbErr::RecordNotInserted)),
        Err(err) => return Err(Error::Db(err)),
    };
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: None,
            action: audit::action::WEBHOOK_SET_DISABLED,
            resource_type: audit::resource::WEBHOOK,
            resource_key: record.id.clone(),
            old_value: Some(json!({"disabled": old.disabled_at.is_some()}).to_string()),
            new_value: Some(json!({"disabled": record.disabled_at.is_some()}).to_string()),
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 删除订阅者。投递记录经外键级联删除——对端已经收不到的投递没有留档价值。
pub async fn delete(db: &DatabaseConnection, meta: &audit::Meta, id: &str) -> Result<(), Error> {
    let txn = db.begin().await?;
    let old = fetch_for_write(&txn, id).await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."webhooks" WHERE "id" = $1::uuid"#,
        [id.into()],
    );
    txn.execute_raw(stmt).await.map_err(Error::Db)?;
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: None,
            action: audit::action::WEBHOOK_DELETE,
            resource_type: audit::resource::WEBHOOK,
            resource_key: old.id.clone(),
            old_value: Some(
                json!({
                    "name": old.name,
                    "definition": old.definition,
                    "events": old.events,
                })
                .to_string(),
            ),
            new_value: None,
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(())
}

/// 轮换签名密钥，明文只出现在返回值里。
pub async fn rotate_secret(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    id: &str,
) -> Result<(Record, String), Error> {
    let secret = new_secret();
    let txn = db.begin().await?;
    let old = fetch_for_write(&txn, id).await?;
    let _ = old;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"UPDATE "xdsd"."webhooks"
                  SET "secret" = $1, "updated_at" = now()
                WHERE "id" = $2::uuid
            RETURNING {COLUMNS}"#
        ),
        [secret.clone().into(), id.into()],
    );
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        Ok(None) => return Err(Error::Db(DbErr::RecordNotInserted)),
        Err(err) => return Err(Error::Db(err)),
    };
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: None,
            action: audit::action::WEBHOOK_ROTATE_SECRET,
            resource_type: audit::resource::WEBHOOK,
            resource_key: record.id.clone(),
            old_value: None,
            new_value: None,
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok((record, secret))
}

/// 管理写路径共用的「存在则取出」。
async fn fetch_for_write(txn: &impl ConnectionTrait, id: &str) -> Result<Record, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {COLUMNS} FROM "xdsd"."webhooks"
                WHERE "id" = $1::uuid
                 FOR UPDATE"#
        ),
        [id.into()],
    );
    match txn.query_one_raw(stmt).await.map_err(Error::Db)? {
        Some(row) => map_row(&row),
        None => Err(Error::NotFound),
    }
}

// ---------------------------------------------------------------------------
// 投递路径
// ---------------------------------------------------------------------------

/// 启用且订阅了该事件的 hook。事件订阅为空数组 = 全部订阅。
pub async fn subscribers(
    db: &DatabaseConnection,
    kind: EventKind,
) -> Result<Vec<Subscriber>, Error> {
    let subscribed = json!([kind.as_str()]).to_string();
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "id"::text AS "id", "name", "definition", "secret"
             FROM "xdsd"."webhooks"
            WHERE "disabled_at" IS NULL
              AND ("events" = '[]'::jsonb OR "events" @> $1::jsonb)
         ORDER BY "created_at", "name""#,
        [subscribed.into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter().map(map_subscriber).collect()
}

/// 按 id 查 hook 的投递视图（带 secret）。**不过滤禁用**：模拟发送要
/// 在开关关闭时也能发（先测后开）。
pub async fn subscriber(db: &DatabaseConnection, id: &str) -> Result<Option<Subscriber>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "id"::text AS "id", "name", "definition", "secret"
             FROM "xdsd"."webhooks"
            WHERE "id" = $1::uuid"#,
        [id.into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter()
        .map(map_subscriber)
        .collect::<Result<Vec<_>, _>>()
        .map(|mut rows| rows.pop())
}

fn map_subscriber(row: &sea_orm::QueryResult) -> Result<Subscriber, Error> {
    Ok(Subscriber {
        id: row.try_get("", "id").map_err(Error::Db)?,
        name: row.try_get("", "name").map_err(Error::Db)?,
        definition: row.try_get("", "definition").map_err(Error::Db)?,
        secret: row.try_get("", "secret").map_err(Error::Db)?,
    })
}

/// 给一个订阅者入队一条事件。冷却窗口内重复事件复用已有 pending：
/// `occurrences` 累加、payload 里的计数同步前移，窗口长度保留首次的。
/// 事件的上下文 Map 一并落进 `context`（发送日志），模板替换与排障
/// 都以它为准。
pub async fn enqueue_one(
    db: &DatabaseConnection,
    webhook_id: &str,
    event: &Event,
    window_secs: u32,
) -> Result<Outcome, Error> {
    let payload = serde_json::to_string(&event.body(1, window_secs)).expect("事件体序列化不会失败");
    let context = json!(webhook::context_of(event));
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"
        INSERT INTO "xdsd"."webhook_deliveries"
            ("webhook_id", "event", "dedup_key", "payload", "window_secs", "context")
        VALUES ($1::uuid, $2, $3, $4::jsonb, $5, $6::jsonb)
        ON CONFLICT ("webhook_id", "dedup_key") WHERE "status" = 'pending'
        DO UPDATE SET "occurrences" = "webhook_deliveries"."occurrences" + 1,
                      "payload" = jsonb_set("webhook_deliveries"."payload",
                                            '{occurrences}',
                                            to_jsonb("webhook_deliveries"."occurrences" + 1))
        RETURNING "id"::text AS "id",
                  "occurrences",
                  (xmax = 0) AS "inserted"
        "#,
        [
            webhook_id.into(),
            event.kind.as_str().into(),
            event.dedup_key().into(),
            payload.into(),
            (window_secs as i32).into(),
            context.to_string().into(),
        ],
    );
    let row = db
        .query_one_raw(stmt)
        .await
        .map_err(Error::Db)?
        .ok_or(Error::Db(DbErr::RecordNotInserted))?;
    let delivery_id: String = row.try_get("", "id").map_err(Error::Db)?;
    let occurrences: i32 = row.try_get("", "occurrences").map_err(Error::Db)?;
    let inserted: bool = row.try_get("", "inserted").map_err(Error::Db)?;
    if inserted {
        Ok(Outcome::Inserted { delivery_id })
    } else {
        Ok(Outcome::Merged {
            delivery_id,
            occurrences: occurrences.max(1) as u32,
        })
    }
}

/// 领起到期的 pending（`FOR UPDATE SKIP LOCKED`，多实例并发领取也安全）。
/// 领取即 `attempts + 1` 并设置短租约：投递期间不会被其他轮询重复领取；
/// 进程崩溃后租约到期可重领，尝试次数不丢。已禁用的订阅者**不**过滤——
/// 关订阅者后已在队列的继续投完。
pub async fn claim_due(db: &DatabaseConnection, limit: u32) -> Result<Vec<Delivery>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"
        WITH due AS (
            SELECT "id" FROM "xdsd"."webhook_deliveries"
             WHERE "status" = 'pending' AND "next_attempt_at" <= now()
             ORDER BY "next_attempt_at"
             LIMIT $1
             FOR UPDATE SKIP LOCKED
        )
        UPDATE "xdsd"."webhook_deliveries" d
           SET "attempts" = d."attempts" + 1,
               "next_attempt_at" = now() + make_interval(secs => $2::double precision)
          FROM due, "xdsd"."webhooks" w
         WHERE d."id" = due."id" AND w."id" = d."webhook_id"
        RETURNING d."id"::text AS "id", d."webhook_id"::text AS "webhook_id",
                  w."name" AS "webhook_name", w."definition" AS "definition",
                  w."secret" AS "secret",
                  d."event" AS "event", d."payload"::text AS "payload",
                  d."context"::text AS "context",
                  d."occurrences", d."window_secs", d."attempts"
        "#,
        [(limit as i32).into(), CLAIM_LEASE_SECS.into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter().map(map_delivery).collect()
}

/// 返回最近一条 pending 投递距离可领取的秒数；到期项返回 `0`。
/// 投递循环据此等待到重试时间，而不是固定频率扫描队列。
pub async fn next_due_in_secs(db: &DatabaseConnection) -> Result<Option<i64>, Error> {
    let stmt = Statement::from_string(
        DbBackend::Postgres,
        r#"
        SELECT GREATEST(
                   CEIL(EXTRACT(EPOCH FROM ("next_attempt_at" - now())))::bigint,
                   0
               ) AS "seconds"
          FROM "xdsd"."webhook_deliveries"
         WHERE "status" = 'pending'
         ORDER BY "next_attempt_at"
         LIMIT 1
        "#,
    );
    let Some(row) = db.query_one_raw(stmt).await.map_err(Error::Db)? else {
        return Ok(None);
    };
    row.try_get("", "seconds").map(Some).map_err(Error::Db)
}

fn map_delivery(row: &sea_orm::QueryResult) -> Result<Delivery, Error> {
    // context 是 jsonb 物化成 text 出来的；解析失败按空上下文处理，
    // 不炸投递路径（payload 才是发出的体，context 只喂模板）
    let context: String = row.try_get("", "context").map_err(Error::Db)?;
    let context = serde_json::from_str::<serde_json::Value>(&context)
        .map(|value| value.as_object().cloned().unwrap_or_default())
        .unwrap_or_default();
    Ok(Delivery {
        id: row.try_get("", "id").map_err(Error::Db)?,
        webhook_id: row.try_get("", "webhook_id").map_err(Error::Db)?,
        webhook_name: row.try_get("", "webhook_name").map_err(Error::Db)?,
        definition: row.try_get("", "definition").map_err(Error::Db)?,
        secret: row.try_get("", "secret").map_err(Error::Db)?,
        event: row.try_get("", "event").map_err(Error::Db)?,
        payload: row.try_get("", "payload").map_err(Error::Db)?,
        context,
        occurrences: (row.try_get::<i32>("", "occurrences").map_err(Error::Db)?).max(1) as u32,
        window_secs: (row.try_get::<i32>("", "window_secs").map_err(Error::Db)?).max(0) as u32,
        attempts: (row.try_get::<i32>("", "attempts").map_err(Error::Db)?).max(1) as u32,
    })
}

/// 回写一次投递结果。成功 → `delivered` 且把 `webhooks.last_triggered_at`
/// 前移到 now；失败且 `retry_secs` 有值 → 保持 pending、`now + retry_secs`
/// 后可重领；失败且 `retry_secs` 为 `None`（重试次数用尽）→ `failed`。
/// 模拟发送不走这里，不影响 last_triggered_at。
pub async fn record_result(
    db: &DatabaseConnection,
    delivery_id: &str,
    delivered: bool,
    error: Option<&str>,
    http_code: Option<i32>,
    retry_secs: Option<i64>,
) -> Result<(), Error> {
    let txn = db.begin().await.map_err(Error::Db)?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"
        UPDATE "xdsd"."webhook_deliveries"
           SET "status" = CASE
                   WHEN $2::bool THEN 'delivered'
                   WHEN $4::bigint IS NULL THEN 'failed'
                   ELSE 'pending' END,
               "delivered_at" = CASE WHEN $2::bool THEN now() ELSE "delivered_at" END,
               "result_at" = now(),
               "last_error" = CASE WHEN $2::bool THEN NULL ELSE $3 END,
               "http_code" = $5,
               "next_attempt_at" = CASE
                   WHEN NOT $2::bool AND $4::bigint IS NOT NULL
                       THEN now() + make_interval(secs => $4)
                   ELSE "next_attempt_at" END
         WHERE "id" = $1::uuid AND "status" = 'pending'
        "#,
        [
            delivery_id.into(),
            delivered.into(),
            error.map(str::to_owned).into(),
            retry_secs.into(),
            http_code.into(),
        ],
    );
    txn.execute_raw(stmt).await.map_err(Error::Db)?;
    if delivered {
        let stmt = Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"
            UPDATE "xdsd"."webhooks"
               SET "last_triggered_at" = now()
             WHERE "id" = (SELECT "webhook_id" FROM "xdsd"."webhook_deliveries"
                            WHERE "id" = $1::uuid)
            "#,
            [delivery_id.into()],
        );
        txn.execute_raw(stmt).await.map_err(Error::Db)?;
    }
    txn.commit().await.map_err(Error::Db)?;
    Ok(())
}

// ---------------------------------------------------------------------------
// 投递记录查询
// ---------------------------------------------------------------------------

/// 一条投递记录（页面展示用）。
#[derive(Debug, Clone)]
pub struct DeliveryRecord {
    pub id: String,
    pub webhook_id: String,
    pub event: String,
    /// `pending` / `delivered` / `failed`
    pub status: String,
    pub attempts: u32,
    /// 冷却窗口内合并的事件次数
    pub occurrences: u32,
    /// 对端返回的 HTTP 状态码；连不上时为空
    pub http_code: Option<i32>,
    /// 最近一次失败的原因
    pub last_error: Option<String>,
    /// 入队时刻
    pub created_at: String,
    /// 下次可被领取的时刻（退避时前移）
    pub next_attempt_at: String,
    /// 成功投递的时刻
    pub delivered_at: Option<String>,
}

/// 首页可操作的终态失败投递摘要；不包含可能泄漏目标地址或凭据的错误原文。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecentFailure {
    pub delivery_id: String,
    pub webhook_id: String,
    pub webhook_name: String,
    pub event: String,
    pub attempts: u32,
    pub http_code: Option<i32>,
    pub created_at: String,
}

const DELIVERY_COLUMNS: &str = r#""id"::text AS "id", "webhook_id"::text AS "webhook_id",
       "event", "status", "attempts", "occurrences", "http_code", "last_error",
       to_char("created_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "created_at",
       to_char("next_attempt_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "next_attempt_at",
       to_char("delivered_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "delivered_at""#;

fn map_delivery_record(row: &sea_orm::QueryResult) -> Result<DeliveryRecord, Error> {
    Ok(DeliveryRecord {
        id: row.try_get("", "id").map_err(Error::Db)?,
        webhook_id: row.try_get("", "webhook_id").map_err(Error::Db)?,
        event: row.try_get("", "event").map_err(Error::Db)?,
        status: row.try_get("", "status").map_err(Error::Db)?,
        attempts: (row.try_get::<i32>("", "attempts").map_err(Error::Db)?).max(0) as u32,
        occurrences: (row.try_get::<i32>("", "occurrences").map_err(Error::Db)?).max(1) as u32,
        http_code: row.try_get("", "http_code").map_err(Error::Db)?,
        last_error: row.try_get("", "last_error").map_err(Error::Db)?,
        created_at: row.try_get("", "created_at").map_err(Error::Db)?,
        next_attempt_at: row.try_get("", "next_attempt_at").map_err(Error::Db)?,
        delivered_at: row.try_get("", "delivered_at").map_err(Error::Db)?,
    })
}

/// 某个 hook 的最近投递记录（页面展开看历史）。
pub async fn list_deliveries(
    db: &DatabaseConnection,
    webhook_id: &str,
    limit: u32,
) -> Result<Vec<DeliveryRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {DELIVERY_COLUMNS} FROM "xdsd"."webhook_deliveries"
                WHERE "webhook_id" = $1::uuid
             ORDER BY "created_at" DESC
                LIMIT $2"#
        ),
        [webhook_id.into(), (limit as i32).into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter().map(map_delivery_record).collect()
}

/// 全局最近的终态失败投递，供有 webhook 读取权限的首页工作台使用。
pub async fn recent_failures(
    db: &DatabaseConnection,
    limit: u64,
) -> Result<Vec<RecentFailure>, Error> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT d."id"::text AS "delivery_id",
                  d."webhook_id"::text AS "webhook_id",
                  h."name" AS "webhook_name", d."event",
                  GREATEST(d."attempts", 0) AS "attempts", d."http_code",
                  to_char(d."created_at" AT TIME ZONE 'UTC',
                          'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "created_at"
             FROM "xdsd"."webhook_deliveries" d
             JOIN "xdsd"."webhooks" h ON h."id" = d."webhook_id"
            WHERE d."status" = 'failed'
            ORDER BY d."created_at" DESC, d."id" DESC
            LIMIT $1"#,
        [(limit.min(100) as i64).into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter()
        .map(|row| {
            Ok(RecentFailure {
                delivery_id: row.try_get("", "delivery_id").map_err(Error::Db)?,
                webhook_id: row.try_get("", "webhook_id").map_err(Error::Db)?,
                webhook_name: row.try_get("", "webhook_name").map_err(Error::Db)?,
                event: row.try_get("", "event").map_err(Error::Db)?,
                attempts: row
                    .try_get::<i32>("", "attempts")
                    .map_err(Error::Db)?
                    .max(0) as u32,
                http_code: row.try_get("", "http_code").map_err(Error::Db)?,
                created_at: row.try_get("", "created_at").map_err(Error::Db)?,
            })
        })
        .collect()
}

/// 列表页用：一次拿到多个 hook 各自最近一条投递记录。
pub async fn last_deliveries(
    db: &DatabaseConnection,
    webhook_ids: &[String],
) -> Result<std::collections::HashMap<String, DeliveryRecord>, Error> {
    if webhook_ids.is_empty() {
        return Ok(std::collections::HashMap::new());
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT DISTINCT ON ("webhook_id") {DELIVERY_COLUMNS}
                 FROM "xdsd"."webhook_deliveries"
                WHERE "webhook_id" = ANY(string_to_array($1, ',')::uuid[])
             ORDER BY "webhook_id", "created_at" DESC"#
        ),
        [webhook_ids.join(",").into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    let mut out = std::collections::HashMap::new();
    for row in rows {
        let record = map_delivery_record(&row)?;
        out.insert(record.webhook_id.clone(), record);
    }
    Ok(out)
}

/// 手动重试一条终态失败投递：回到 pending、尝试次数归零、立即可领取。
/// 已成功或仍处于 pending（含领取租约）的记录不重投。
pub async fn retry_delivery(db: &DatabaseConnection, delivery_id: &str) -> Result<bool, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."webhook_deliveries"
              SET "status" = 'pending',
                  "attempts" = 0,
                  "last_error" = NULL,
                  "http_code" = NULL,
                  "next_attempt_at" = now()
            WHERE "id" = $1::uuid AND "status" = 'failed'"#,
        [delivery_id.into()],
    );
    let result = db.execute_raw(stmt).await.map_err(Error::Db)?;
    Ok(result.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 事件订阅列表里放个不存在的类型必须被拒：拼错的字段报出来，不静默吞。
    #[test]
    fn rejects_unknown_subscription() {
        let err = checked_events(&["config.published".to_owned()]).unwrap_err();
        assert!(matches!(err, Error::InvalidEvents(_)));
    }

    #[test]
    fn empty_subscription_means_all() {
        assert_eq!(checked_events(&[]).unwrap(), json!([]));
        assert_eq!(parse_events(&json!([])), Vec::<String>::new());
        assert_eq!(
            parse_events(&json!(["config.updated"])),
            vec!["config.updated"]
        );
        // 库里的脏数据（非数组）按空处理
        assert_eq!(parse_events(&json!("garbage")), Vec::<String>::new());
    }

    #[test]
    fn name_and_definition_rules() {
        assert!(valid_name("ops-alert"));
        // 名称不限制字符集：中文、空格都合法，只挡空名与超长名
        assert!(valid_name("生产环境 告警"));
        assert!(valid_name("告警/主通道"));
        assert!(!valid_name(""));
        assert!(!valid_name(&"x".repeat(MAX_NAME_CHARS + 1)));
        // 定义校验：URL 允许为空（先建后配），其余字段当场拦
        assert!(checked_definition("", DEFAULT_WINDOW_SECS).is_ok());
        assert!(checked_definition("url: https://a.example.com/h\n", DEFAULT_WINDOW_SECS).is_ok());
        assert!(matches!(
            checked_definition("url: ftp://x\n", DEFAULT_WINDOW_SECS),
            Err(Error::InvalidDefinition(HookConfigError::Url))
        ));
    }

    #[test]
    fn empty_url_definition_is_not_deliverable() {
        // 建了 hook 但还没配 URL：合法，投递路径按失败记账
        let config =
            HookConfig::parse("cooldown_secs: 60\n", DEFAULT_WINDOW_SECS).expect("应解析成功");
        assert!(!config.deliverable());
        assert_eq!(
            config.cooldown_secs(DEFAULT_WINDOW_SECS),
            DEFAULT_WINDOW_SECS
        );
    }
}
