//! 服务声明持久化。
//!
//! 服务与实例是两回事：**实例易失**（注册/TTL/下线都在 Redis），**服务是声明式
//! 实体**（名字、标签、谁建的），要落库——策略按服务匹配、备份要保住服务的
//! uptime 归属，都靠这张表。
//!
//! **唯一创建入口是实例注册**（[`ensure`]）：服务不存在就建一行，不打断注册。
//! 管理面只能在服务登记之后改标签或删掉它——没有实例的服务不是服务，
//! 不提供「预先声明」。

use sea_orm::sea_query::ArrayType;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbBackend, DbErr, QueryResult, Statement,
    TransactionTrait, Value,
};
use std::fmt;

use crate::audit;

const COLUMNS: &str = r#""id"::text AS "id", "namespace_id"::text AS "namespace_id",
       "name", "tags"::text AS "tags", "description",
       to_char("created_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "created_at",
       to_char("updated_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "updated_at""#;

/// 删掉的服务：调用方拿 `namespace_id` 去重算该空间的策略展开。
#[derive(Debug, Clone)]
pub struct Deleted {
    pub namespace_id: String,
    pub name: String,
}

/// 一条服务声明。
#[derive(Debug, Clone, PartialEq)]
pub struct ServiceRecord {
    pub id: String,
    pub namespace_id: String,
    /// 服务名，空间内唯一；xDS 资源命名也用它。
    pub name: String,
    /// 服务标签（JSON 对象），策略的标签选择器按它匹配。
    pub tags: String,
    pub description: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

impl ServiceRecord {
    /// 标签解析成键值对。库里的 JSON 坏了时返回空表——标签只影响策略匹配，
    /// 不值得让整条读路径失败。
    pub fn tag_map(&self) -> std::collections::BTreeMap<String, String> {
        serde_json::from_str(&self.tags).unwrap_or_default()
    }
}

/// 服务存储操作失败。
#[derive(Debug)]
pub enum Error {
    Db(DbErr),
    NotFound,
    NamespaceNotFound,
    /// 服务名不合规。
    InvalidName,
    /// `(namespace_id, name)` 已存在。
    Duplicate,
    /// 标签不是合法 JSON 对象。
    InvalidTags(String),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(err) => write!(f, "数据库错误: {err}"),
            Self::NotFound => write!(f, "服务不存在"),
            Self::NamespaceNotFound => write!(f, "空间不存在"),
            Self::InvalidName => write!(f, "服务名不合规"),
            Self::Duplicate => write!(f, "同名服务已存在"),
            Self::InvalidTags(msg) => write!(f, "标签不合法: {msg}"),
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

/// **服务登记的唯一入口**：注册时不存在就建一行，存在就直接返回。
///
/// 审计只在真的建了行时写一条 `service.create`——高频路径不该每次注册都留痕，
/// 但「这个服务第一次出现」值得记。
pub async fn ensure(
    db: &DatabaseConnection,
    namespace_id: &str,
    name: &str,
) -> Result<ServiceRecord, Error> {
    if let Some(existing) = find(db, namespace_id, name).await? {
        return Ok(existing);
    }
    if !xdsd_core::ident::valid(name) {
        return Err(Error::InvalidName);
    }
    let txn = db.begin().await?;
    let record = match insert(&txn, namespace_id, name, "{}", None).await {
        Ok(record) => record,
        // 并发注册：另一个连接先建了
        Err(Error::Duplicate) => {
            txn.rollback().await.ok();
            return find(db, namespace_id, name).await?.ok_or(Error::NotFound);
        }
        Err(err) => return Err(err),
    };
    audit::insert(
        &txn,
        &audit::Meta {
            actor: "registry".to_string(),
            client_ip: None,
        },
        &audit::Input {
            namespace_id: Some(namespace_id.to_string()),
            action: audit::action::SERVICE_CREATE,
            resource_type: audit::resource::SERVICE,
            resource_key: record.id.clone(),
            old_value: None,
            new_value: Some(serde_json::json!({ "name": name }).to_string()),
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 改标签或描述。`tags` 为 `None` 表示不动。
pub async fn update(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    service_id: &str,
    tags: Option<&str>,
    description: Option<Option<&str>>,
) -> Result<ServiceRecord, Error> {
    if let Some(tags) = tags {
        ensure_tags(tags)?;
    }
    let txn = db.begin().await?;
    let cur = txn
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!(r#"SELECT {COLUMNS} FROM "xdsd"."services" WHERE "id" = $1::uuid"#),
            [service_id.into()],
        ))
        .await
        .map_err(Error::Db)?
        .as_ref()
        .map(map_row)
        .transpose()?
        .ok_or(Error::NotFound)?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"UPDATE "xdsd"."services"
                  SET "tags" = COALESCE($2::jsonb, "tags"),
                      "description" = CASE WHEN $3 THEN $4 ELSE "description" END,
                      "updated_at" = now()
                WHERE "id" = $1::uuid
            RETURNING {COLUMNS}"#
        ),
        [
            service_id.into(),
            tags.map(str::to_string).into(),
            description.is_some().into(),
            description.flatten().map(str::to_string).into(),
        ],
    );
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        Ok(None) => return Err(Error::NotFound),
        Err(err) => return Err(Error::Db(err)),
    };
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(cur.namespace_id.clone()),
            action: audit::action::SERVICE_UPDATE,
            resource_type: audit::resource::SERVICE,
            resource_key: cur.id.clone(),
            old_value: Some(
                serde_json::json!({ "tags": cur.tags, "description": cur.description }).to_string(),
            ),
            new_value: Some(
                serde_json::json!({ "tags": record.tags, "description": record.description })
                    .to_string(),
            ),
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 删服务。策略的 `policy_target` 随外键级联删，相关策略需要重算展开结果
/// （由调用方在删完后触发）。
pub async fn delete(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    service_id: &str,
) -> Result<Deleted, Error> {
    let txn = db.begin().await?;
    let cur = txn
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!(r#"SELECT {COLUMNS} FROM "xdsd"."services" WHERE "id" = $1::uuid"#),
            [service_id.into()],
        ))
        .await
        .map_err(Error::Db)?
        .as_ref()
        .map(map_row)
        .transpose()?
        .ok_or(Error::NotFound)?;
    txn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."services" WHERE "id" = $1::uuid"#,
        [service_id.into()],
    ))
    .await
    .map_err(Error::Db)?;
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(cur.namespace_id.clone()),
            action: audit::action::SERVICE_DELETE,
            resource_type: audit::resource::SERVICE,
            resource_key: cur.id.clone(),
            old_value: Some(serde_json::json!({ "name": cur.name }).to_string()),
            new_value: None,
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(Deleted {
        namespace_id: cur.namespace_id,
        name: cur.name,
    })
}

/// 按名字取服务。
pub async fn find(
    db: &DatabaseConnection,
    namespace_id: &str,
    name: &str,
) -> Result<Option<ServiceRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {COLUMNS} FROM "xdsd"."services"
                WHERE "namespace_id" = $1::uuid AND "name" = $2"#
        ),
        [namespace_id.into(), name.into()],
    );
    let row = db.query_one_raw(stmt).await.map_err(Error::Db)?;
    row.as_ref().map(map_row).transpose()
}

/// 按 id 取服务。
pub async fn get(
    db: &DatabaseConnection,
    service_id: &str,
) -> Result<Option<ServiceRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(r#"SELECT {COLUMNS} FROM "xdsd"."services" WHERE "id" = $1::uuid"#),
        [service_id.into()],
    );
    let row = db.query_one_raw(stmt).await.map_err(Error::Db)?;
    row.as_ref().map(map_row).transpose()
}

/// 列出某空间全部服务，按名字排序。
pub async fn list(
    db: &DatabaseConnection,
    namespace_id: &str,
) -> Result<Vec<ServiceRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {COLUMNS} FROM "xdsd"."services"
                WHERE "namespace_id" = $1::uuid ORDER BY "name""#
        ),
        [namespace_id.into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter().map(map_row).collect()
}

/// 列出多个空间的服务，供有权限过滤的跨空间汇总使用。
pub async fn list_for_namespaces(
    db: &DatabaseConnection,
    namespace_ids: &[String],
) -> Result<Vec<ServiceRecord>, Error> {
    if namespace_ids.is_empty() {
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
            r#"SELECT {COLUMNS} FROM "xdsd"."services"
                WHERE "namespace_id" = ANY($1::uuid[])
                ORDER BY "namespace_id", "name""#
        ),
        [ids],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter().map(map_row).collect()
}

async fn insert(
    txn: &impl ConnectionTrait,
    namespace_id: &str,
    name: &str,
    tags: &str,
    description: Option<&str>,
) -> Result<ServiceRecord, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"INSERT INTO "xdsd"."services"
                   ("namespace_id", "name", "tags", "description")
               VALUES ($1::uuid, $2, $3::jsonb, $4)
               RETURNING {COLUMNS}"#
        ),
        [
            namespace_id.into(),
            name.into(),
            tags.into(),
            description.map(str::to_string).into(),
        ],
    );
    match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row),
        Ok(None) => Err(Error::Db(DbErr::RecordNotInserted)),
        Err(err) if crate::config::is_unique_violation(&err) => Err(Error::Duplicate),
        Err(err) if crate::config::is_fk_violation(&err) => Err(Error::NamespaceNotFound),
        Err(err) => Err(Error::Db(err)),
    }
}

/// 标签必须是 JSON 对象（允许空对象）。
fn ensure_tags(tags: &str) -> Result<(), Error> {
    match serde_json::from_str::<serde_json::Value>(tags) {
        Ok(serde_json::Value::Object(_)) => Ok(()),
        Ok(_) => Err(Error::InvalidTags("必须是 JSON 对象".into())),
        Err(err) => Err(Error::InvalidTags(err.to_string())),
    }
}

/// 需要主动探测的服务：`(namespace_id, 服务名)`，排除 `health_probe_mode = 'off'`。
///
/// 探测器每轮只问一次，不在内存里缓存开关：改开关是低频操作，一次全表扫比维护
/// 一份可能过期的缓存省事，也不会出现「改了开关要重启才生效」。
pub async fn probe_enabled(db: &DatabaseConnection) -> Result<Vec<(String, String)>, Error> {
    let stmt = Statement::from_string(
        DbBackend::Postgres,
        r#"SELECT "namespace_id"::text AS "namespace_id", "name" AS "name"
             FROM "xdsd"."services"
            WHERE "health_probe_mode" <> 'off'"#,
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter()
        .map(|row| {
            Ok((
                row.try_get::<String>("", "namespace_id")
                    .map_err(Error::Db)?,
                row.try_get::<String>("", "name").map_err(Error::Db)?,
            ))
        })
        .collect::<Result<Vec<(String, String)>, Error>>()
}

fn map_row(row: &QueryResult) -> Result<ServiceRecord, Error> {
    Ok(ServiceRecord {
        id: row.try_get("", "id").map_err(Error::Db)?,
        namespace_id: row.try_get("", "namespace_id").map_err(Error::Db)?,
        name: row.try_get("", "name").map_err(Error::Db)?,
        tags: row.try_get("", "tags").map_err(Error::Db)?,
        description: row.try_get("", "description").map_err(Error::Db)?,
        created_at: row.try_get("", "created_at").map_err(Error::Db)?,
        updated_at: row.try_get("", "updated_at").map_err(Error::Db)?,
    })
}
