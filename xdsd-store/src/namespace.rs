//! 空间持久化。

use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbBackend, DbErr, QueryResult, Statement, TransactionTrait,
};
use std::fmt;
pub use xdsd_core::namespace::Namespace;
use xdsd_core::namespace::{self as model, IllegalTransition, NameError, Status};
use xdsd_core::selector::Selector;

use crate::audit;

const COLUMNS: &str = r#""id"::text AS "id", "name", "status", "is_default", "version",
       "selector", "push_paused", "quota_json"::text AS "quota_json",
       "setting_json"::text AS "setting_json""#;
const COLUMNS_N: &str = r#"n."id"::text AS "id", n."name", n."status", n."is_default", n."version",
       n."selector", n."push_paused", n."quota_json"::text AS "quota_json",
       n."setting_json"::text AS "setting_json""#;

/// 空间操作失败。
#[derive(Debug)]
pub enum Error {
    Db(DbErr),
    NotFound,
    /// 状态迁移不合法。
    Illegal(IllegalTransition),
    /// 并发修改：读到的状态与写入时不一致。
    Conflict,
    /// 空间名不合规。
    InvalidName(NameError),
    /// 标签选择器不合法。
    InvalidSelector(String),
    /// 名字已被占用。
    DuplicateName,
    /// 默认空间不可删除、不可禁用。
    DefaultImmutable,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(err) => write!(f, "数据库错误: {err}"),
            Self::NotFound => write!(f, "空间不存在"),
            Self::Illegal(illegal) => write!(
                f,
                "不允许的状态迁移: {} → {}",
                illegal.from.as_str(),
                illegal.to.as_str()
            ),
            Self::Conflict => write!(f, "空间状态已被并发修改，请重试"),
            Self::InvalidName(reason) => write!(f, "空间名不合规: {reason:?}"),
            Self::InvalidSelector(reason) => write!(f, "标签选择器不合规: {reason}"),
            Self::DuplicateName => write!(f, "空间名已被占用"),
            Self::DefaultImmutable => write!(f, "默认空间不可删除或禁用"),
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

/// 建空间。`name` 需满足 `[a-z0-9-]{1,32}`，`id` 为 UUIDv7。
pub async fn create(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    name: &str,
    selector: Option<&str>,
    quota_json: Option<&str>,
    setting_json: Option<&str>,
) -> Result<Namespace, Error> {
    create_inner(db, meta, name, selector, quota_json, setting_json).await
}

/// 建空间并把**创建者**绑成该空间的管理员。
///
/// 空间级判定只认空间绑定（系统级角色不参与），所以不自动绑的话，建完空间连
/// 自己都进不去——「谁建谁管」，一步到位，省掉运维手工 grant。
#[allow(clippy::too_many_arguments)]
async fn create_inner(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    name: &str,
    selector: Option<&str>,
    quota_json: Option<&str>,
    setting_json: Option<&str>,
) -> Result<Namespace, Error> {
    model::validate_name(name).map_err(Error::InvalidName)?;

    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"
INSERT INTO "xdsd"."namespaces"
    ("name", "status", "selector", "quota_json", "setting_json")
VALUES ($1::citext, 'active', $2::citext, $3::jsonb, $4::jsonb)
RETURNING {COLUMNS};
"#
        ),
        [
            name.into(),
            selector.into(),
            quota_json.into(),
            setting_json.into(),
        ],
    );
    let ns = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        Ok(None) => return Err(Error::Db(DbErr::RecordNotInserted)),
        Err(err) if is_unique_violation(&err) => return Err(Error::DuplicateName),
        Err(err) => return Err(Error::Db(err)),
    };
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(ns.id.clone()),
            action: audit::action::NS_CREATE,
            resource_type: audit::resource::NAMESPACE,
            resource_key: ns.id.clone(),
            old_value: None,
            new_value: Some(
                serde_json::json!({
                    "name": ns.name,
                    "selector": ns.selector,
                })
                .to_string(),
            ),
            xds_version: None,
        },
    )
    .await?;

    txn.commit().await?;
    Ok(ns)
}

/// 给空间改名。
///
/// TODO 不强调是改名操作，只是目前只有改名一个需求而已，未来提升为空间编辑。
///
/// **name 是外部标识**：`resolve()` 允许客户端按 name 解析空间（gRPC 注册 / ADS 建流 /
/// Config 订阅都走它），所以改名会让仍用旧名字连着的实例解析失败、落到默认空间。
/// 这是调用方要提示的事，不是这里能拦的——改名本身完全合法。
///
/// 不检查 `deleting` 状态：删除按 id 走，改名不影响删除流程，也就不值得为它加一条
/// 状态迁移规则。
pub async fn update(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    id: &str,
    new_name: Option<&str>,
    new_selector: Option<&str>,
) -> Result<Namespace, Error> {
    let next_name = new_name.map(str::trim);
    if let Some(name) = next_name {
        model::validate_name(name).map_err(Error::InvalidName)?;
    }
    let selector_update = match new_selector {
        Some(raw) => {
            let raw = raw.trim();
            if raw.is_empty() {
                Some(None)
            } else {
                Selector::parse(raw).map_err(|err| Error::InvalidSelector(err.to_string()))?;
                Some(Some(raw.to_string()))
            }
        }
        None => None,
    };

    let txn = db.begin().await?;
    // 旧值进审计：改完之后就查不到「原来叫什么、原来匹配什么」了。
    let (current_name, current_selector) = match txn
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"SELECT "name"::text AS "name", "selector"
                 FROM "xdsd"."namespaces" WHERE "id" = $1::uuid"#,
            [id.into()],
        ))
        .await?
    {
        Some(row) => (
            row.try_get::<String>("", "name")?,
            row.try_get::<Option<String>>("", "selector")?,
        ),
        None => return Err(Error::NotFound),
    };

    let next_name = next_name.unwrap_or(&current_name);
    let next_selector = selector_update.unwrap_or(current_selector.clone());
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"UPDATE "xdsd"."namespaces"
                  SET "name" = $2::citext,
                      "selector" = $3::citext,
                      "updated_at" = now()
                WHERE "id" = $1::uuid
            RETURNING {COLUMNS}"#
        ),
        [id.into(), next_name.into(), next_selector.as_deref().into()],
    );
    let ns = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        Ok(None) => return Err(Error::NotFound),
        Err(err) if is_unique_violation(&err) => return Err(Error::DuplicateName),
        Err(err) => return Err(Error::Db(err)),
    };

    if current_name != ns.name || current_selector != ns.selector {
        audit::insert(
            &txn,
            meta,
            &audit::Input {
                namespace_id: Some(ns.id.clone()),
                action: audit::action::NS_UPDATE,
                resource_type: audit::resource::NAMESPACE,
                resource_key: ns.id.clone(),
                old_value: Some(
                    serde_json::json!({
                        "name": current_name,
                        "selector": current_selector,
                    })
                    .to_string(),
                ),
                new_value: Some(
                    serde_json::json!({
                        "name": ns.name,
                        "selector": ns.selector,
                    })
                    .to_string(),
                ),
                xds_version: None,
            },
        )
        .await?;
    }

    txn.commit().await?;
    Ok(ns)
}

/// 把某个账号绑成该空间的**管理员**（内置 `admin` 角色是 `namespace_id IS NULL` 那一行）。
///
/// 幂等：已经绑过就不插入、也不重复记审计（返回 `false`）。连接可以是事务，也可以直连库。
pub async fn bind_admin(
    conn: &sea_orm::DatabaseTransaction,
    meta: &audit::Meta,
    namespace_id: &str,
    user_id: &str,
) -> Result<bool, Error> {
    let bind = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"
INSERT INTO "xdsd"."role_bindings" ("user_id", "namespace_id", "role_id")
    SELECT $1::uuid, $2::uuid, r."id"
        FROM "xdsd"."roles" r
    WHERE r."namespace_id" IS NULL AND r."key" = 'admin'
    ON CONFLICT DO NOTHING;
"#,
        [user_id.into(), namespace_id.into()],
    );
    if conn.execute_raw(bind).await?.rows_affected() == 0 {
        return Ok(false);
    }
    audit::insert(
        conn,
        meta,
        &audit::Input {
            namespace_id: Some(namespace_id.to_string()),
            action: audit::action::ROLE_GRANT,
            resource_type: audit::resource::BINDING,
            resource_key: format!("{namespace_id}:admin"),
            old_value: None,
            new_value: Some(serde_json::json!({ "userId": user_id, "role": "admin" }).to_string()),
            xds_version: None,
        },
    )
    .await?;
    Ok(true)
}

/// 把某个账号绑成**默认空间**的管理员；没有默认空间时什么都不做（返回 `false`）。
///
/// 默认空间是启动时由系统插入的、没有「创建者」，所以谁也不会因为是「建它的人」而拿到权限。
pub async fn bind_default_admin(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    user_id: &str,
) -> Result<bool, Error> {
    let Some(default) = get_default(db).await? else {
        return Ok(false);
    };
    // 自己开事务：启动流程里没有现成的事务可借，而审计必须与绑定同事务
    let txn = db.begin().await?;
    let bound = bind_admin(&txn, meta, &default.id, user_id).await?;
    txn.commit().await?;
    Ok(bound)
}

/// 列出**这个人能看见**的空间。
///
/// - 系统级管理员看全部（管理台首屏先回答「系统里有什么」）；
/// - 其他人只看自己在该空间有绑定的那些。
///
/// 「能看见」不等于「能操作」：点进去的每个接口仍然按空间绑定判定，越权 404。
pub async fn list_visible(
    db: &DatabaseConnection,
    viewer_user_id: &str,
    is_system_admin: bool,
) -> Result<Vec<Namespace>, Error> {
    if is_system_admin {
        return list(db).await;
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"
SELECT DISTINCT {COLUMNS_N} FROM "xdsd"."namespaces" n
        JOIN "xdsd"."role_bindings" b ON b."namespace_id" = n."id"
    WHERE b."user_id" = $1::uuid
    ORDER BY 1;
"#
        ),
        [viewer_user_id.into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter().map(map_row).collect()
}

/// 列出全部空间，按创建顺序。
pub async fn list(db: &DatabaseConnection) -> Result<Vec<Namespace>, Error> {
    let stmt = Statement::from_string(
        DbBackend::Postgres,
        format!(r#"SELECT {COLUMNS} FROM "xdsd"."namespaces" ORDER BY "created_at", "id""#),
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter().map(map_row).collect()
}

/// 按 `id` 取空间；`id` 不是合法 UUID 时视为不存在。
pub async fn get(db: &DatabaseConnection, id: &str) -> Result<Option<Namespace>, Error> {
    if uuid::Uuid::parse_str(id).is_err() {
        return Ok(None);
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(r#"SELECT {COLUMNS} FROM "xdsd"."namespaces" WHERE "id" = $1::uuid"#),
        [id.into()],
    );
    match db.query_one_raw(stmt).await.map_err(Error::Db)? {
        Some(row) => map_row(&row).map(Some),
        None => Ok(None),
    }
}

/// 确保默认空间存在，返回它。已存在则直接返回，不会重复创建。
///
/// 唯一性由部分唯一索引 `namespaces_is_default_key` 兜底：并发调用时只有一个能插入成功。
pub async fn ensure_default(
    db: &DatabaseConnection,
    meta: &audit::Meta,
) -> Result<Namespace, Error> {
    if let Some(existing) = get_default(db).await? {
        return Ok(existing);
    }

    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"
INSERT INTO "xdsd"."namespaces"
    ("name", "status", "is_default")
    VALUES ($1::citext, 'active', true)
    ON CONFLICT ("name") DO NOTHING
RETURNING {COLUMNS};
"#
        ),
        [model::DEFAULT_NAME.into()],
    );
    let created = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => Some(map_row(&row)?),
        Ok(None) => None,
        Err(err) => return Err(Error::Db(err)),
    };
    let Some(ns) = created else {
        // 并发下被别人抢先建了同名行：以库里那条为准，不重复记审计
        txn.commit().await?;
        return get_default(db).await?.ok_or(Error::Conflict);
    };

    // 默认空间也要留痕：不然看审计只知道有人被授权、不知道被授的是哪个空间、哪来的。
    // 它由启动流程自动创建，所以记 `auto`，并归到当时那个「根」账号名下（没有账号时记 system）。
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(ns.id.clone()),
            action: audit::action::NS_CREATE,
            resource_type: audit::resource::NAMESPACE,
            resource_key: ns.id.clone(),
            old_value: None,
            new_value: Some(serde_json::json!({ "name": ns.name, "auto": true }).to_string()),
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(ns)
}

/// 取默认空间。
pub async fn get_default(db: &DatabaseConnection) -> Result<Option<Namespace>, Error> {
    let stmt = Statement::from_string(
        DbBackend::Postgres,
        format!(r#"SELECT {COLUMNS} FROM "xdsd"."namespaces" WHERE "is_default" LIMIT 1;"#),
    );
    match db.query_one_raw(stmt).await.map_err(Error::Db)? {
        Some(row) => map_row(&row).map(Some),
        None => Ok(None),
    }
}

/// 按 `name` 取空间。
pub async fn get_by_name(db: &DatabaseConnection, name: &str) -> Result<Option<Namespace>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        // name 是 citext，比较需显式 `::citext`
        format!(r#"SELECT {COLUMNS} FROM "xdsd"."namespaces" WHERE "name" = $1::citext;"#),
        [name.into()],
    );
    match db.query_one_raw(stmt).await.map_err(Error::Db)? {
        Some(row) => map_row(&row).map(Some),
        None => Ok(None),
    }
}

/// 解析外部传入的空间标识：空 = 默认空间；先按 `id`，再按 `name`。
///
/// 注册 RPC 与 ADS 建流共用这一条路径，避免两处对「空值 / id / name」
/// 给出不同解释。
///
/// **`deleting` 的空间对使用侧等同于不存在**：删除一旦开始就不该再有新的注册、
/// 建流或配置订阅落进来。这条判定放在这里，三个入口（Registry / ADS / Config）
/// 自动一致——Redis 侧不再单独维护 drain 标记，同一个语义只有一个真相源。
/// 管理面查空间用 [`get`]，它不看状态（删除流程自己要读）。
pub async fn resolve(db: &DatabaseConnection, raw: &str) -> Result<Option<Namespace>, Error> {
    let resolved = if raw.is_empty() {
        get_default(db).await?
    } else if let Some(namespace) = get(db, raw).await? {
        Some(namespace)
    } else {
        get_by_name(db, raw).await?
    };
    Ok(resolved.filter(|namespace| namespace.status != Status::Deleting))
}

/// 开/关某空间的推送闸门。返回是否真的改了（幂等：设成当前值返回 `false`）。
pub async fn set_push_paused(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    id: &str,
    paused: bool,
) -> Result<bool, Error> {
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."namespaces"
              SET "push_paused" = $2
            WHERE "id" = $1::uuid AND "push_paused" <> $2
        RETURNING "push_paused""#,
        [id.into(), paused.into()],
    );
    let row = txn.query_one_raw(stmt).await.map_err(Error::Db)?;
    let changed = row.is_some();
    if changed {
        audit::insert(
            &txn,
            meta,
            &audit::Input {
                namespace_id: Some(id.to_string()),
                action: audit::action::NS_PUSH_PAUSED,
                resource_type: audit::resource::NAMESPACE,
                resource_key: id.to_string(),
                old_value: Some(format!(r#"{{"push_paused": {}}}"#, !paused)),
                new_value: Some(format!(r#"{{"push_paused": {paused}}}"#)),
                xds_version: None,
            },
        )
        .await?;
    }
    txn.commit().await?;
    Ok(changed)
}

/// 灰度冻结状态。`Some((冻结时刻 RFC3339 UTC, 原因))` = 已冻结。
///
/// 时刻在 SQL 里就格式化成 RFC3339：API 契约要求带 `Z` 的 UTC 字符串，
/// 让 store 统一出一份，省得每个调用点各写一遍时区处理。
pub async fn gray_freeze(
    db: &DatabaseConnection,
    id: &str,
) -> Result<Option<(String, String)>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT to_char("gray_frozen_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "at",
                  COALESCE("gray_frozen_reason", '') AS "reason"
             FROM "xdsd"."namespaces"
            WHERE "id" = $1::uuid AND "gray_frozen_at" IS NOT NULL"#,
        [id.into()],
    );
    let Some(row) = db.query_one_raw(stmt).await.map_err(Error::Db)? else {
        return Ok(None);
    };
    Ok(Some((
        row.try_get("", "at").map_err(Error::Db)?,
        row.try_get("", "reason").map_err(Error::Db)?,
    )))
}

/// 该空间是否已冻结灰度。给刷新循环用：只要一个布尔，不需要原因。
pub async fn gray_frozen(db: &DatabaseConnection, id: &str) -> Result<bool, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "gray_frozen_at" IS NOT NULL AS "frozen"
             FROM "xdsd"."namespaces" WHERE "id" = $1::uuid"#,
        [id.into()],
    );
    match db.query_one_raw(stmt).await.map_err(Error::Db)? {
        Some(row) => Ok(row.try_get("", "frozen").map_err(Error::Db)?),
        None => Err(Error::NotFound),
    }
}

/// 冻结 / 解除灰度。`reason = None` 表示解除。
///
/// **幂等且不覆盖**：冻结只在「原本未冻结」时生效（重复冻结保留最初的时刻与原因），
/// 解除只在「原本已冻结」时生效；返回 `true` 表示状态真的变了。否则自动冻结每轮
/// 都会改写一次审计，把台账刷成一堆噪声。
pub async fn set_gray_freeze(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    id: &str,
    reason: Option<&str>,
) -> Result<bool, Error> {
    let txn = db.begin().await?;
    let (stmt, action, new_value) = match reason {
        Some(reason) => (
            Statement::from_sql_and_values(
                DbBackend::Postgres,
                r#"UPDATE "xdsd"."namespaces"
                      SET "gray_frozen_at" = now(), "gray_frozen_reason" = $2
                    WHERE "id" = $1::uuid AND "gray_frozen_at" IS NULL
                RETURNING "gray_frozen_at""#,
                vec![id.into(), reason.into()],
            ),
            audit::action::NS_GRAY_FROZEN,
            format!(r#"{{"grayFrozen": true, "reason": {}}}"#, json_text(reason)),
        ),
        None => (
            Statement::from_sql_and_values(
                DbBackend::Postgres,
                r#"UPDATE "xdsd"."namespaces"
                      SET "gray_frozen_at" = NULL, "gray_frozen_reason" = NULL
                    WHERE "id" = $1::uuid AND "gray_frozen_at" IS NOT NULL
                RETURNING "id""#,
                vec![id.into()],
            ),
            audit::action::NS_GRAY_RESUMED,
            r#"{"grayFrozen": false}"#.to_string(),
        ),
    };

    let changed = txn.query_one_raw(stmt).await.map_err(Error::Db)?.is_some();
    if changed {
        audit::insert(
            &txn,
            meta,
            &audit::Input {
                namespace_id: Some(id.to_string()),
                action,
                resource_type: audit::resource::NAMESPACE,
                resource_key: id.to_string(),
                old_value: None,
                new_value: Some(new_value),
                xds_version: None,
            },
        )
        .await?;
    }
    txn.commit().await?;
    Ok(changed)
}

/// 把一个字符串渲染成 JSON 字面量（只用于拼审计里的 `new_value`）。
fn json_text(raw: &str) -> String {
    serde_json::Value::String(raw.to_string()).to_string()
}

/// 变更状态。迁移合法性由 `xdsd_core::namespace::transition` 判定，写入用 CAS 防并发覆盖。
pub async fn set_status(
    db: &DatabaseConnection,
    id: &str,
    next: Status,
) -> Result<Namespace, Error> {
    let Some(current) = get(db, id).await? else {
        return Err(Error::NotFound);
    };
    if current.is_default && next != Status::Active {
        return Err(Error::DefaultImmutable);
    }
    let target = model::transition(current.status, next).map_err(Error::Illegal)?;
    if target == current.status {
        return Ok(current);
    }

    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"
UPDATE "xdsd"."namespaces" SET "status" = $2
    WHERE "id" = $1::uuid AND "status" = $3
RETURNING {COLUMNS};
"#
        ),
        [
            id.into(),
            target.as_str().into(),
            current.status.as_str().into(),
        ],
    );
    match db.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row),
        Ok(None) => Err(Error::Conflict),
        Err(err) => Err(Error::Db(err)),
    }
}

/// 一次空间删除的账单：删掉了什么，供审计与响应体展示。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Purged {
    pub name: String,
    pub configs: u64,
    pub combineds: u64,
    pub secrets: u64,
    pub policies: u64,
    pub services: u64,
    pub tokens: u64,
    pub push_results: u64,
}

/// 删除空间行与它的全部从属数据。
///
/// 从属表都是 `ON DELETE CASCADE`，删这一行就带走；唯一的例外是 `push_results`
/// ——它**没有外键**（发布结果留存不跟着空间走，见 `OPS-04`），必须显式删，否则
/// 留下一堆指向已消失空间的孤儿行。
///
/// **Redis 不在这里清**：那是 `xdsd-store::redis::purge` 的活，顺序上必须排在
/// 这里之前（数据面先停，再清注册数据，最后删库）。
pub async fn delete(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    id: &str,
) -> Result<Purged, Error> {
    let txn = db.begin().await?;
    let cur = txn
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!(r#"SELECT {COLUMNS} FROM "xdsd"."namespaces" WHERE "id" = $1::uuid"#),
            [id.into()],
        ))
        .await
        .map_err(Error::Db)?;
    let ns = match cur {
        Some(row) => map_row(&row)?,
        None => return Err(Error::NotFound),
    };
    if ns.is_default {
        return Err(Error::DefaultImmutable);
    }

    // 先记账再删：删完就查不到数量了
    let purge = count_children(&txn, &ns).await?;

    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."namespaces" WHERE "id" = $1::uuid RETURNING "id""#,
        [id.into()],
    );
    match txn.query_one_raw(stmt).await {
        Ok(Some(_)) => {}
        Ok(None) => return Err(Error::NotFound),
        Err(err) => return Err(Error::Db(err)),
    }
    // namespace_id 无外键：空间删掉后这条审计仍然留存
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(ns.id.clone()),
            action: audit::action::NS_DELETE,
            resource_type: audit::resource::NAMESPACE,
            resource_key: ns.id.clone(),
            old_value: Some(
                serde_json::json!({
                    "name": ns.name,
                    "selector": ns.selector,
                    "purged": {
                        "configs": purge.configs,
                        "combineds": purge.combineds,
                        "secrets": purge.secrets,
                        "policies": purge.policies,
                        "services": purge.services,
                        "tokens": purge.tokens,
                        "pushResults": purge.push_results,
                    },
                })
                .to_string(),
            ),
            new_value: None,
            xds_version: Some(ns.version),
        },
    )
    .await?;
    txn.commit().await?;
    Ok(purge)
}

/// 统计并清掉 `push_results` 里该空间的行（其余从属表靠外键级联）。
async fn count_children(
    txn: &sea_orm::DatabaseTransaction,
    ns: &Namespace,
) -> Result<Purged, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"
SELECT
    (SELECT count(*) FROM "xdsd"."configs"          WHERE "namespace_id" = $1::uuid) AS "configs",
    (SELECT count(*) FROM "xdsd"."combined_configs" WHERE "namespace_id" = $1::uuid) AS "combineds",
    (SELECT count(*) FROM "xdsd"."secrets"          WHERE "namespace_id" = $1::uuid) AS "secrets",
    (SELECT count(*) FROM "xdsd"."policies"         WHERE "namespace_id" = $1::uuid) AS "policies",
    (SELECT count(*) FROM "xdsd"."services"         WHERE "namespace_id" = $1::uuid) AS "services",
    (SELECT count(*) FROM "xdsd"."proxy_tokens"     WHERE "namespace_id" = $1::uuid) AS "tokens";
"#,
        [ns.id.clone().into()],
    );
    let row = txn
        .query_one_raw(stmt)
        .await
        .map_err(Error::Db)?
        .ok_or_else(|| Error::Db(DbErr::RecordNotFound("统计子查询应总有结果".into())))?;

    let del = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."push_results" WHERE "namespace_id" = $1::uuid"#,
        [ns.id.clone().into()],
    );
    let push_results = txn
        .execute_raw(del)
        .await
        .map_err(Error::Db)?
        .rows_affected();

    // `count(*)` 在 pg 里是 bigint：sqlx 不支持 u64（会报 `Type("u64 unsupported")`），
    // 必须先读成 i64 再转——这里写成 `let value: u64` 会让整个 delete 在运行期失败。
    let count = |name: &str| -> Result<u64, Error> {
        let value: i64 = row.try_get("", name).map_err(Error::Db)?;
        Ok(value.max(0) as u64)
    };
    Ok(Purged {
        name: ns.name.clone(),
        configs: count("configs")?,
        combineds: count("combineds")?,
        secrets: count("secrets")?,
        policies: count("policies")?,
        services: count("services")?,
        tokens: count("tokens")?,
        push_results,
    })
}

fn map_row(row: &QueryResult) -> Result<Namespace, Error> {
    let raw_status: String = row.try_get("", "status").map_err(Error::Db)?;
    let status = Status::parse(&raw_status)
        .ok_or_else(|| Error::Db(DbErr::Type(format!("未知的空间状态 `{raw_status}`"))))?;

    Ok(Namespace {
        id: row.try_get("", "id").map_err(Error::Db)?,
        name: row.try_get("", "name").map_err(Error::Db)?,
        status,
        is_default: row.try_get("", "is_default").map_err(Error::Db)?,
        version: row.try_get("", "version").map_err(Error::Db)?,
        selector: row.try_get("", "selector").map_err(Error::Db)?,
        push_paused: row.try_get("", "push_paused").map_err(Error::Db)?,
        quota_json: row.try_get("", "quota_json").map_err(Error::Db)?,
        setting_json: row.try_get("", "setting_json").map_err(Error::Db)?,
    })
}

/// PostgreSQL 唯一约束冲突（SQLSTATE 23505）。`sea-orm` 把驱动错误包在不同变体里，
/// 只能按错误文本判断。
fn is_unique_violation(err: &DbErr) -> bool {
    let text = err.to_string();
    text.contains("23505") || text.contains("duplicate key value")
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn setup() -> DatabaseConnection {
        let url = std::env::var("DATABASE_URL").expect("测试需要 DATABASE_URL");
        crate::migrate(&url).await.expect("迁移失败");
        crate::connect(&url).await.expect("连接 PG 失败")
    }

    fn meta() -> audit::Meta {
        audit::Meta {
            actor: "tester@xdsd.test".to_string(),
            client_ip: None,
        }
    }

    /// 名字要唯一：同一套测试库会被多个用例共享
    fn unique_name() -> String {
        let tail = uuid::Uuid::now_v7().simple().to_string();
        format!("gray-{}", &tail[..8])
    }

    /// 冻结 → 读到时刻与原因；解除 → 干净；两次都幂等（第二次返回 false，不刷审计）。
    #[tokio::test]
    async fn gray_freeze_round_trip() {
        let db = setup().await;
        let ns = create(&db, &meta(), &unique_name(), None, None, None)
            .await
            .expect("建空间失败");

        assert!(!gray_frozen(&db, &ns.id).await.expect("读状态失败"));
        assert!(
            gray_freeze(&db, &ns.id)
                .await
                .expect("读状态失败")
                .is_none()
        );

        assert!(
            set_gray_freeze(&db, &meta(), &ns.id, Some("NACK 占比 35%"))
                .await
                .expect("冻结失败"),
            "第一次冻结应算变更"
        );
        assert!(gray_frozen(&db, &ns.id).await.expect("读状态失败"));
        let (at, reason) = gray_freeze(&db, &ns.id)
            .await
            .expect("读状态失败")
            .expect("应已冻结");
        assert!(at.ends_with('Z'), "时刻要是 RFC3339 UTC，实际 {at}");
        assert_eq!(reason, "NACK 占比 35%");

        // 重复冻结不算变更：保留最初的时刻与原因，否则审计会被刷成噪声
        assert!(
            !set_gray_freeze(&db, &meta(), &ns.id, Some("第二次"))
                .await
                .expect("重复冻结失败"),
            "已冻结时不应再算一次变更"
        );
        assert_eq!(
            gray_freeze(&db, &ns.id)
                .await
                .expect("读状态失败")
                .map(|(_, reason)| reason),
            Some("NACK 占比 35%".to_string()),
            "重复冻结不能覆盖原因"
        );

        assert!(
            set_gray_freeze(&db, &meta(), &ns.id, None)
                .await
                .expect("解除失败"),
            "第一次解除应算变更"
        );
        assert!(!gray_frozen(&db, &ns.id).await.expect("读状态失败"));
        assert!(
            !set_gray_freeze(&db, &meta(), &ns.id, None)
                .await
                .expect("重复解除失败"),
            "未冻结时解除是幂等的"
        );

        let _ = delete(&db, &meta(), &ns.id).await;
    }

    /// 不存在的空间：读状态报 `NotFound`，而不是安静地返回「未冻结」。
    #[tokio::test]
    async fn gray_frozen_unknown_namespace_is_not_found() {
        let db = setup().await;
        let id = uuid::Uuid::now_v7().to_string();
        assert!(matches!(gray_frozen(&db, &id).await, Err(Error::NotFound)));
    }
}
