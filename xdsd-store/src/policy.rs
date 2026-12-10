//! 策略配置持久化：草稿 + 发布态、版本历史、发布时展开。
//!
//! 与业务配置（[`crate::config`]）**分表但同骨架**：草稿/发布两态、`draft_rev`
//! 乐观锁、只增不改的版本历史、回滚生成新版本号、审计同事务——都复用配置管理
//! 已经跑通的那套。策略特有的只有两件：
//!
//! 1. **匹配规则**（`priority` + `match`）随内容一起写在同一份 YAML 里；
//! 2. **发布时展开**成 [`policy_target`]——草稿不展开、不推送。
//!
//! 版本分两层，别混：
//!
//! - `policies.version` / `policy_versions.version` 是**配置层**版本（空间级微秒
//!   时间戳），每次发布推进，回滚也往前推；
//! - xDS 的 `version_info` 是**下发层**版本，由快照构建单独分配，永不回退。
//!
//! 两者关联（策略变更让 xDS 版本前进）但互不替代。

use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbBackend, DbErr, QueryResult, Statement, TransactionTrait,
};
use std::fmt;

use crate::audit;

const COLUMNS: &str = r#""id"::text AS "id", "namespace_id"::text AS "namespace_id", "name",
       "draft_source", "draft_parsed"::text AS "draft_parsed", "draft_rev",
       "value_source", "value_parsed"::text AS "value_parsed",
       "priority",
       to_char("published_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "published_at",
       to_char("disabled_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "disabled_at",
       to_char("deleted_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "deleted_at",
       "version", "published_version",
       to_char("expires_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "expires_at",
       ("expires_at" IS NOT NULL AND "expires_at" <= now()) AS "expired",
       to_char("created_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "created_at",
       to_char("updated_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "updated_at""#;

/// 联表查询用（`p` = policies、`t` = policy_target）。
const JOIN_COLUMNS: &str = r#"p."id"::text AS "id", p."namespace_id"::text AS "namespace_id", p."name",
       p."draft_source", p."draft_parsed"::text AS "draft_parsed", p."draft_rev",
       p."value_source", p."value_parsed"::text AS "value_parsed",
       p."priority",
       to_char(p."published_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "published_at",
       to_char(p."disabled_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "disabled_at",
       to_char(p."deleted_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "deleted_at",
       p."version", p."published_version",
       to_char(p."expires_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "expires_at",
       (p."expires_at" IS NOT NULL AND p."expires_at" <= now()) AS "expired",
       to_char(p."created_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "created_at",
       to_char(p."updated_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "updated_at""#;

const VERSION_COLUMNS: &str = r#""id"::text AS "id",
       "namespace_id"::text AS "namespace_id", "policy_id"::text AS "policy_id",
       "version", "change_kind", "source", "priority",
       "targets"::text AS "targets", "rolled_back_from",
       to_char("created_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "created_at""#;

/// 一次变更的类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChangeKind {
    /// 首次发布或改内容后发布
    Publish,
    /// 回滚到历史版本
    Rollback,
    /// 禁用
    Disable,
    /// 重新启用
    Enable,
    /// 软删
    Delete,
}

impl ChangeKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Publish => "publish",
            Self::Rollback => "rollback",
            Self::Disable => "disable",
            Self::Enable => "enable",
            Self::Delete => "delete",
        }
    }
}

/// 展开出来的一个目标。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Target {
    pub service_id: String,
    pub service_name: String,
    /// explicit / label / prefix / all_in_namespace
    pub matched_by: String,
}

/// 只读预演中一项有效字段及其最先生效的策略来源。
#[derive(Debug, Clone)]
pub struct PreviewFieldSource {
    pub service_name: String,
    pub field: String,
    pub value: serde_json::Value,
    pub policy_id: String,
    pub policy_name: String,
    pub from_draft: bool,
}

/// 候选策略替换后的空间级解析结果。
#[derive(Debug)]
pub struct DraftResolution {
    pub policies: std::collections::BTreeMap<String, xdsd_core::policy::Policy>,
    pub targets: Vec<Target>,
    pub effective_fields: Vec<PreviewFieldSource>,
}

impl Target {
    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "serviceId": self.service_id,
            "serviceName": self.service_name,
            "matchedBy": self.matched_by,
        })
    }
}

/// 展开结果 → JSON 数组，写进版本快照。
fn targets_json(targets: &[Target]) -> String {
    serde_json::Value::Array(targets.iter().map(Target::to_json).collect()).to_string()
}

/// 一份策略。
#[derive(Debug, Clone, PartialEq)]
pub struct PolicyRecord {
    pub id: String,
    pub namespace_id: String,
    /// 策略名，空间内唯一；给人看的，不是匹配目标。
    pub name: String,
    /// 草稿 YAML 原文。
    pub draft_source: String,
    /// 草稿归一化 JSON。
    pub draft_parsed: String,
    /// 草稿修订号，编辑接口用它做乐观锁。
    pub draft_rev: i64,
    /// 发布态 YAML；从未发布为 `None`。
    pub value_source: Option<String>,
    /// 发布态归一化 JSON。
    pub value_parsed: Option<String>,
    /// 发布态优先级（从 JSON 冗余，排序用）。
    pub priority: Option<i32>,
    pub published_at: Option<String>,
    pub disabled_at: Option<String>,
    pub deleted_at: Option<String>,
    /// 最近一次任意变更的配置层版本；从未变更为 0。
    pub version: i64,
    /// 最近一次发布/回滚的版本；禁用/删除不推进它。
    pub published_version: i64,
    pub expires_at: Option<String>,
    pub expired: bool,
    pub created_at: String,
    pub updated_at: String,
}

impl PolicyRecord {
    /// 是否对使用侧生效：已发布、未禁用、未删除、未过期。
    pub fn is_live(&self) -> bool {
        self.value_source.is_some()
            && self.disabled_at.is_none()
            && self.deleted_at.is_none()
            && !self.expired
    }
}

/// 一条版本历史。
#[derive(Debug, Clone, PartialEq)]
pub struct VersionRecord {
    pub id: String,
    pub namespace_id: String,
    pub policy_id: String,
    pub version: i64,
    pub change_kind: String,
    pub source: String,
    pub priority: i32,
    /// 当时的展开结果（JSON 数组）。
    pub targets: String,
    pub rolled_back_from: Option<i64>,
    pub created_at: String,
}

/// 策略存储操作失败。
#[derive(Debug)]
pub enum Error {
    Db(DbErr),
    NotFound,
    NamespaceNotFound,
    /// 同名策略已存在。
    DuplicateName,
    /// 策略名不合规。
    InvalidName,
    /// 修订号不匹配（并发编辑冲突）。
    RevConflict,
    /// 内容不符合白名单或匹配规则。
    Invalid(String),
    /// 还没发布过，不能做需要发布态的操作。
    NotPublished,
    /// 匹配规则命中了 0 个服务——发布出去只会空转，不如当场拒。
    NoTarget,
    /// 同优先级、同具体度且目标重叠——运行时无法判断谁赢，写入时就拒。
    TargetConflict(String),
    /// 过期时间无法解析为时间戳（过去时刻是合法的，不在这里拒）
    InvalidExpiry,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(err) => write!(f, "数据库错误: {err}"),
            Self::NotFound => write!(f, "策略不存在"),
            Self::NamespaceNotFound => write!(f, "空间不存在"),
            Self::DuplicateName => write!(f, "同名策略已存在"),
            Self::InvalidName => write!(f, "策略名不合规"),
            Self::RevConflict => write!(f, "草稿修订号不匹配，内容已被他人修改"),
            Self::Invalid(msg) => write!(f, "策略内容不合法: {msg}"),
            Self::NotPublished => write!(f, "策略还没有发布过"),
            Self::NoTarget => write!(f, "匹配规则没有命中任何服务，拒绝发布"),
            Self::TargetConflict(msg) => write!(f, "目标冲突: {msg}"),
            Self::InvalidExpiry => write!(f, "过期时间格式不合法"),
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

// ===== 读取 =====

/// 按 id 取策略（含已禁用、已软删的——管理面要看得到）。
pub async fn get(db: &DatabaseConnection, policy_id: &str) -> Result<Option<PolicyRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(r#"SELECT {COLUMNS} FROM "xdsd"."policies" WHERE "id" = $1::uuid"#),
        [policy_id.into()],
    );
    let row = db.query_one_raw(stmt).await.map_err(Error::Db)?;
    row.as_ref().map(map_row).transpose()
}

/// 按名字取策略（空间内唯一）。
pub async fn find(
    db: &DatabaseConnection,
    namespace_id: &str,
    name: &str,
) -> Result<Option<PolicyRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {COLUMNS} FROM "xdsd"."policies"
                WHERE "namespace_id" = $1::uuid AND "name" = $2"#
        ),
        [namespace_id.into(), name.into()],
    );
    let row = db.query_one_raw(stmt).await.map_err(Error::Db)?;
    row.as_ref().map(map_row).transpose()
}

/// 列出某空间的策略，默认不含已软删的（版本历史里才看得到它们）。
pub async fn list(
    db: &DatabaseConnection,
    namespace_id: &str,
    include_deleted: bool,
) -> Result<Vec<PolicyRecord>, Error> {
    let filter = if include_deleted {
        ""
    } else {
        r#" AND "deleted_at" IS NULL"#
    };
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {COLUMNS} FROM "xdsd"."policies"
                WHERE "namespace_id" = $1::uuid{filter} ORDER BY "name""#
        ),
        [namespace_id.into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter().map(map_row).collect()
}

/// 列出某空间的版本历史，新版本在前。
pub async fn list_versions(
    db: &DatabaseConnection,
    policy_id: &str,
) -> Result<Vec<VersionRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {VERSION_COLUMNS} FROM "xdsd"."policy_versions"
                WHERE "policy_id" = $1::uuid ORDER BY "version" DESC"#
        ),
        [policy_id.into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter().map(map_version_row).collect()
}

/// 取某服务当前命中的全部策略（只算生效的），按 priority 升序。
///
/// 这是翻译层的入口：`policy_target` 已经在发布时展开过，这里只做反查，不现算
/// 匹配规则。
pub async fn for_service(
    db: &DatabaseConnection,
    namespace_id: &str,
    service_id: &str,
) -> Result<Vec<PolicyRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {JOIN_COLUMNS} FROM "xdsd"."policies" p
                JOIN "xdsd"."policy_target" t ON t."policy_id" = p."id"
                WHERE p."namespace_id" = $1::uuid AND t."service_id" = $2::uuid
                  AND p."deleted_at" IS NULL AND p."disabled_at" IS NULL
                  AND p."value_source" IS NOT NULL
                  AND (p."expires_at" IS NULL OR p."expires_at" > now())
                -- 先比 priority（数值小优先），同值再比具体度：
                -- 显式 > 标签 > 前缀 > 全空间。两步都相同则按名字，保证结果可复现
                ORDER BY p."priority",
                         CASE t."matched_by"
                              WHEN 'explicit' THEN 0
                              WHEN 'label' THEN 1
                              WHEN 'prefix' THEN 2
                              ELSE 3
                         END,
                         p."name""#
        ),
        [namespace_id.into(), service_id.into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter().map(map_row).collect()
}

// ===== 写入 =====

/// 保存草稿：整份替换 `draft_source`，`draft_rev` +1。**不展开、不推送**。
///
/// 内容按白名单严格校验（连草稿也要合法，否则存不进一份「将来能发布」的东西）。
pub async fn save_draft(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    policy_id: &str,
    expected_rev: i64,
    source: &str,
) -> Result<PolicyRecord, Error> {
    let parsed = parse_policy(source)?;
    let parsed_json = xdsd_core::policy::to_json_value(&parsed).to_string();
    let txn = db.begin().await?;
    let cur = lock_policy(&txn, policy_id).await?;
    // 软删的策略在管理面已经"不存在"，不该还能往里写草稿
    if cur.deleted_at.is_some() {
        return Err(Error::NotFound);
    }
    if cur.draft_rev != expected_rev {
        return Err(Error::RevConflict);
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"UPDATE "xdsd"."policies"
                  SET "draft_source" = $2, "draft_parsed" = $3::jsonb,
                      "draft_rev" = "draft_rev" + 1, "updated_at" = now()
                WHERE "id" = $1::uuid AND "draft_rev" = $4::bigint
            RETURNING {COLUMNS}"#
        ),
        [
            policy_id.into(),
            source.into(),
            parsed_json.into(),
            expected_rev.into(),
        ],
    );
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        Ok(None) => return Err(Error::RevConflict),
        Err(err) => return Err(Error::Db(err)),
    };
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(cur.namespace_id.clone()),
            action: audit::action::POLICY_SAVE_DRAFT,
            resource_type: audit::resource::POLICY,
            resource_key: cur.id.clone(),
            old_value: Some(serde_json::json!({ "source": cur.draft_source }).to_string()),
            new_value: Some(serde_json::json!({ "source": source }).to_string()),
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 新建策略：内容直接作为草稿（`draft_rev = 1`），**不发布**。
pub async fn create(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    namespace_id: &str,
    name: &str,
    source: &str,
) -> Result<PolicyRecord, Error> {
    if !xdsd_core::ident::valid(name) {
        return Err(Error::InvalidName);
    }
    let parsed = parse_policy(source)?;
    let parsed_json = xdsd_core::policy::to_json_value(&parsed).to_string();
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"INSERT INTO "xdsd"."policies"
                   ("namespace_id", "name", "draft_source", "draft_parsed")
               VALUES ($1::uuid, $2, $3, $4::jsonb)
               RETURNING {COLUMNS}"#
        ),
        [
            namespace_id.into(),
            name.into(),
            source.into(),
            parsed_json.into(),
        ],
    );
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        Ok(None) => return Err(Error::Db(DbErr::RecordNotInserted)),
        Err(err) if crate::config::is_unique_violation(&err) => return Err(Error::DuplicateName),
        Err(err) if crate::config::is_fk_violation(&err) => return Err(Error::NamespaceNotFound),
        Err(err) => return Err(Error::Db(err)),
    };
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(namespace_id.to_string()),
            action: audit::action::POLICY_SAVE_DRAFT,
            resource_type: audit::resource::POLICY,
            resource_key: record.id.clone(),
            old_value: None,
            new_value: Some(serde_json::json!({ "source": source }).to_string()),
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 发布：把草稿内容变成发布态、展开目标、写版本历史。
///
/// 版本号是**配置层**版本（空间级微秒时间戳），与 xDS 下发层版本是两回事。
pub async fn publish(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    policy_id: &str,
    expected_rev: Option<i64>,
) -> Result<PolicyRecord, Error> {
    let txn = db.begin().await?;
    let cur = lock_policy(&txn, policy_id).await?;
    // 并发发布：两个人都基于同一份草稿发布，后到的必须失败——否则审计只留最后
    // 一次，前一次的变更内容就凭空消失了
    if let Some(expected) = expected_rev
        && cur.draft_rev != expected
    {
        return Err(Error::RevConflict);
    }
    if cur.deleted_at.is_some() {
        return Err(Error::NotFound);
    }
    let parsed: xdsd_core::policy::Policy = xdsd_core::policy::from_json_value(
        serde_json::from_str(&cur.draft_parsed)
            .map_err(|err| Error::Invalid(format!("草稿 JSON 坏了: {err}")))?,
    )
    .map_err(|err| Error::Invalid(err.to_string()))?;
    let targets = expand(&txn, &cur.namespace_id, &parsed).await?;
    // 命中 0 个：发布出去只会空转，管理面还以为治理生效了。`all` 类型不拦——
    // 空间里暂时没服务是正常状态，服务来了自然命中
    if targets.is_empty() && parsed.r#match.r#type != xdsd_core::policy::MatchType::All {
        return Err(Error::NoTarget);
    }
    // 同优先级 + 同具体度 + 目标重叠：排序上完全平手，运行时只能靠名字兜底，
    // 那不是用户能预期的结果——当场拒绝，让他调优先级。
    check_target_conflict(&txn, &cur.namespace_id, policy_id, &parsed, &targets).await?;
    let version = crate::next_version(&txn, &cur.namespace_id, crate::now_us()).await?;

    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"UPDATE "xdsd"."policies"
                  SET "value_source" = "draft_source", "value_parsed" = "draft_parsed",
                      "priority" = $2::integer, "published_at" = now(),
                      "version" = $3::bigint, "published_version" = $3::bigint,
                      "disabled_at" = NULL, "updated_at" = now()
                WHERE "id" = $1::uuid
            RETURNING {COLUMNS}"#
        ),
        [policy_id.into(), parsed.priority.into(), version.into()],
    );
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        Ok(None) => return Err(Error::NotFound),
        Err(err) => return Err(Error::Db(err)),
    };
    write_targets(
        &txn,
        policy_id,
        &record.namespace_id,
        parsed.priority,
        &targets,
    )
    .await?;
    insert_version(
        &txn,
        &record,
        ChangeKind::Publish,
        &record.draft_source,
        parsed.priority,
        &targets,
        version,
        None,
    )
    .await?;
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(cur.namespace_id.clone()),
            action: audit::action::POLICY_PUBLISH,
            resource_type: audit::resource::POLICY,
            resource_key: cur.id.clone(),
            old_value: cur
                .value_source
                .clone()
                .map(|source| serde_json::json!({ "source": source }).to_string()),
            // 只记 match 表达式答不出「这次变更影响了谁」——把展开结果一并落审计。
            // `xds_version` 指的是**下发层**版本，策略发布时还不知道，留空；
            // 配置层版本放在 `policyVersion` 里，两者不混
            new_value: Some(
                serde_json::json!({
                    "source": record.draft_source,
                    "policyVersion": version,
                    "targets": targets.iter().map(|t| t.service_name.as_str()).collect::<Vec<_>>(),
                })
                .to_string(),
            ),
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 回滚：把历史版本的内容写回草稿并重新发布一次。
///
/// **重新展开**而不是复用旧快照——服务可能已经变了，复用它就是在骗人。
/// 新版本行记 `rolled_back_from`，旧版本行原样保留。
pub async fn rollback(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    policy_id: &str,
    target_version: i64,
) -> Result<PolicyRecord, Error> {
    let txn = db.begin().await?;
    let cur = lock_policy(&txn, policy_id).await?;
    let target = txn
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!(
                r#"SELECT {VERSION_COLUMNS} FROM "xdsd"."policy_versions"
                    WHERE "policy_id" = $1::uuid AND "version" = $2::bigint"#
            ),
            [policy_id.into(), target_version.into()],
        ))
        .await
        .map_err(Error::Db)?
        .as_ref()
        .map(map_version_row)
        .transpose()?
        .ok_or(Error::NotFound)?;
    let parsed = parse_policy(&target.source)?;
    let targets = expand(&txn, &cur.namespace_id, &parsed).await?;
    if targets.is_empty() && parsed.r#match.r#type != xdsd_core::policy::MatchType::All {
        return Err(Error::NoTarget);
    }
    let version = crate::next_version(&txn, &cur.namespace_id, crate::now_us()).await?;

    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"UPDATE "xdsd"."policies"
                  SET "draft_source" = $2, "draft_parsed" = $3::jsonb,
                      "value_source" = $2, "value_parsed" = $3::jsonb,
                      "priority" = $4::integer, "published_at" = now(),
                      "version" = $5::bigint, "published_version" = $5::bigint,
                      "disabled_at" = NULL, "deleted_at" = NULL,
                      "draft_rev" = "draft_rev" + 1, "updated_at" = now()
                WHERE "id" = $1::uuid
            RETURNING {COLUMNS}"#
        ),
        [
            policy_id.into(),
            target.source.clone().into(),
            xdsd_core::policy::to_json_value(&parsed).to_string().into(),
            parsed.priority.into(),
            version.into(),
        ],
    );
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        Ok(None) => return Err(Error::NotFound),
        Err(err) => return Err(Error::Db(err)),
    };
    write_targets(
        &txn,
        policy_id,
        &record.namespace_id,
        parsed.priority,
        &targets,
    )
    .await?;
    insert_version(
        &txn,
        &record,
        ChangeKind::Rollback,
        &target.source,
        parsed.priority,
        &targets,
        version,
        Some(target_version),
    )
    .await?;
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(cur.namespace_id.clone()),
            action: audit::action::POLICY_ROLLBACK,
            resource_type: audit::resource::POLICY,
            resource_key: cur.id.clone(),
            old_value: cur
                .value_source
                .clone()
                .map(|source| serde_json::json!({ "source": source }).to_string()),
            new_value: Some(
                serde_json::json!({
                    "source": target.source,
                    "policyVersion": version,
                    "targets": targets.iter().map(|t| t.service_name.as_str()).collect::<Vec<_>>(),
                    "rolledBackFrom": target_version,
                })
                .to_string(),
            ),
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 禁用 / 启用。禁用后立刻清空展开结果，启用后重新展开。
///
/// 两者都写版本行——「这个服务的策略什么时候被关过」必须能查。
pub async fn set_disabled(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    policy_id: &str,
    disabled: bool,
) -> Result<PolicyRecord, Error> {
    let txn = db.begin().await?;
    let cur = lock_policy(&txn, policy_id).await?;
    if cur.deleted_at.is_some() {
        return Err(Error::NotFound);
    }
    if cur.value_source.is_none() {
        return Err(Error::NotPublished);
    }
    let version = crate::next_version(&txn, &cur.namespace_id, crate::now_us()).await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"UPDATE "xdsd"."policies"
                  SET "disabled_at" = CASE WHEN $2 THEN now() ELSE NULL END,
                      "version" = $3::bigint, "updated_at" = now()
                WHERE "id" = $1::uuid
            RETURNING {COLUMNS}"#
        ),
        [policy_id.into(), disabled.into(), version.into()],
    );
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        Ok(None) => return Err(Error::NotFound),
        Err(err) => return Err(Error::Db(err)),
    };
    // 禁用清空目标；启用按当前发布态重新展开
    let targets = if disabled {
        txn.execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"DELETE FROM "xdsd"."policy_target" WHERE "policy_id" = $1::uuid"#,
            [policy_id.into()],
        ))
        .await
        .map_err(Error::Db)?;
        Vec::new()
    } else {
        let parsed: xdsd_core::policy::Policy = xdsd_core::policy::from_json_value(
            serde_json::from_str(record.value_parsed.as_deref().unwrap_or("{}"))
                .map_err(|err| Error::Invalid(format!("发布态 JSON 坏了: {err}")))?,
        )
        .map_err(|err| Error::Invalid(err.to_string()))?;
        let targets = expand(&txn, &record.namespace_id, &parsed).await?;
        write_targets(
            &txn,
            policy_id,
            &record.namespace_id,
            parsed.priority,
            &targets,
        )
        .await?;
        targets
    };
    let source = record.value_source.clone().unwrap_or_default();
    let priority = record.priority.unwrap_or_default();
    insert_version(
        &txn,
        &record,
        if disabled {
            ChangeKind::Disable
        } else {
            ChangeKind::Enable
        },
        &source,
        priority,
        &targets,
        version,
        None,
    )
    .await?;
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(cur.namespace_id.clone()),
            action: audit::action::POLICY_SET_DISABLED,
            resource_type: audit::resource::POLICY,
            resource_key: cur.id.clone(),
            old_value: Some(serde_json::json!({ "disabledAt": cur.disabled_at }).to_string()),
            new_value: Some(serde_json::json!({ "disabledAt": record.disabled_at }).to_string()),
            xds_version: Some(version),
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 删除：软删（`deleted_at`），清空展开结果，写一条 `delete` 版本。
///
/// 行不真删——版本历史要留着，误删靠「回滚到删除前的版本」恢复。
pub async fn delete(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    policy_id: &str,
) -> Result<PolicyRecord, Error> {
    let txn = db.begin().await?;
    let cur = lock_policy(&txn, policy_id).await?;
    if cur.deleted_at.is_some() {
        return Err(Error::NotFound);
    }
    let version = crate::next_version(&txn, &cur.namespace_id, crate::now_us()).await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"UPDATE "xdsd"."policies"
                  SET "deleted_at" = now(), "version" = $2::bigint, "updated_at" = now()
                WHERE "id" = $1::uuid
            RETURNING {COLUMNS}"#
        ),
        [policy_id.into(), version.into()],
    );
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        Ok(None) => return Err(Error::NotFound),
        Err(err) => return Err(Error::Db(err)),
    };
    txn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."policy_target" WHERE "policy_id" = $1::uuid"#,
        [policy_id.into()],
    ))
    .await
    .map_err(Error::Db)?;
    let source = record
        .value_source
        .clone()
        .unwrap_or_else(|| record.draft_source.clone());
    let priority = record.priority.unwrap_or_default();
    insert_version(
        &txn,
        &record,
        ChangeKind::Delete,
        &source,
        priority,
        &[],
        version,
        None,
    )
    .await?;
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(cur.namespace_id.clone()),
            action: audit::action::POLICY_DELETE,
            resource_type: audit::resource::POLICY,
            resource_key: cur.id.clone(),
            old_value: Some(serde_json::json!({ "name": cur.name }).to_string()),
            new_value: Some(serde_json::json!({ "policyVersion": version }).to_string()),
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 设置生效窗口。`published_at` 缺省 = 立即生效；`expires_at` 缺省 = 永不过期。
/// 不动 `draft_rev`——改时间不是改内容。
pub async fn set_window(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    policy_id: &str,
    expires_at: Option<&str>,
) -> Result<PolicyRecord, Error> {
    if let Some(at) = expires_at {
        ensure_valid_expiry(db, at).await?;
    }
    let txn = db.begin().await?;
    let cur = lock_policy(&txn, policy_id).await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"UPDATE "xdsd"."policies"
                  SET "expires_at" = $2::timestamptz, "updated_at" = now()
                WHERE "id" = $1::uuid
            RETURNING {COLUMNS}"#
        ),
        [policy_id.into(), expires_at.map(str::to_string).into()],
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
            action: audit::action::POLICY_SET_WINDOW,
            resource_type: audit::resource::POLICY,
            resource_key: cur.id.clone(),
            old_value: Some(serde_json::json!({ "expiresAt": cur.expires_at }).to_string()),
            new_value: Some(serde_json::json!({ "expiresAt": record.expires_at }).to_string()),
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

// ===== 内部 =====

/// 解析并按白名单校验。草稿也要合法——存不进一份「将来能发布」的东西没意义。
fn parse_policy(source: &str) -> Result<xdsd_core::policy::Policy, Error> {
    let policy = xdsd_core::policy::parse(source).map_err(|err| Error::Invalid(err.to_string()))?;
    xdsd_core::policy::validate(&policy).map_err(|err| Error::Invalid(err.to_string()))?;
    Ok(policy)
}

/// 取行并加行锁。并发编辑靠 `draft_rev` 兜底，行锁只是让「读-判-写」更干净。
async fn lock_policy(txn: &impl ConnectionTrait, policy_id: &str) -> Result<PolicyRecord, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(r#"SELECT {COLUMNS} FROM "xdsd"."policies" WHERE "id" = $1::uuid FOR UPDATE"#),
        [policy_id.into()],
    );
    txn.query_one_raw(stmt)
        .await
        .map_err(Error::Db)?
        .as_ref()
        .map(map_row)
        .transpose()?
        .ok_or(Error::NotFound)
}

/// 按匹配规则展开成具体服务列表。
///
/// 只认**未被软删**的服务。命中 0 个不报错——策略可以先建着，服务后补；
/// 但管理面要通过 `policy_target` 为空看出来「它现在没管到任何人」。
async fn expand(
    txn: &impl ConnectionTrait,
    namespace_id: &str,
    policy: &xdsd_core::policy::Policy,
) -> Result<Vec<Target>, Error> {
    use xdsd_core::policy::MatchType;
    let matched_by = match policy.r#match.r#type {
        MatchType::Explicit => "explicit",
        MatchType::Label => "label",
        MatchType::Prefix => "prefix",
        MatchType::All => "all_in_namespace",
    };

    // 四类规则拼成一条 SQL，避免四个分支各写一遍查询
    let (clause, params): (&str, Vec<sea_orm::Value>) = match policy.r#match.r#type {
        MatchType::Explicit => (
            r#" AND "name" = ANY($2::text[])"#,
            vec![policy.r#match.services.clone().into()],
        ),
        MatchType::Label => (
            r#" AND "tags" @> $2::jsonb"#,
            vec![
                serde_json::to_string(&policy.r#match.selector)
                    .map_err(|err| Error::Invalid(err.to_string()))?
                    .into(),
            ],
        ),
        // 用 left() 做字面前缀比较：`LIKE` 里 `_` 与 `%` 是通配符，
        // `prefix: order_` 会误伤 `order1`
        MatchType::Prefix => (
            r#" AND left("name", length($2::text)) = $2::text"#,
            vec![policy.r#match.prefix.clone().unwrap_or_default().into()],
        ),
        MatchType::All => ("", Vec::new()),
    };

    let mut all = vec![namespace_id.into()];
    all.extend(params);
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT "id"::text AS "id", "name" FROM "xdsd"."services"
                WHERE "namespace_id" = $1::uuid{clause} ORDER BY "name""#
        ),
        all,
    );
    let rows = txn.query_all_raw(stmt).await.map_err(Error::Db)?;
    let mut targets = Vec::with_capacity(rows.len());
    for row in rows {
        targets.push(Target {
            service_id: row.try_get("", "id").map_err(Error::Db)?,
            service_name: row.try_get("", "name").map_err(Error::Db)?,
            matched_by: matched_by.to_string(),
        });
    }
    Ok(targets)
}

/// 校验候选策略是否与已发布策略产生无法预期的同级重叠。
async fn check_target_conflict(
    conn: &impl ConnectionTrait,
    namespace_id: &str,
    policy_id: &str,
    parsed: &xdsd_core::policy::Policy,
    targets: &[Target],
) -> Result<(), Error> {
    if targets.is_empty() {
        return Ok(());
    }
    let matched_by = match parsed.r#match.r#type {
        xdsd_core::policy::MatchType::Explicit => "explicit",
        xdsd_core::policy::MatchType::Label => "label",
        xdsd_core::policy::MatchType::Prefix => "prefix",
        xdsd_core::policy::MatchType::All => "all_in_namespace",
    };
    let conflict = conn
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"SELECT p."name" AS "name", count(*) AS "overlap"
                 FROM "xdsd"."policies" p
                 JOIN "xdsd"."policy_target" t ON t."policy_id" = p."id"
                WHERE p."namespace_id" = $1::uuid
                  AND p."id" <> $2::uuid
                  AND p."deleted_at" IS NULL AND p."disabled_at" IS NULL
                  AND p."priority" = $3::integer
                  AND t."matched_by" = $4
                  AND t."service_id" = ANY($5::uuid[])
                GROUP BY p."name"
                ORDER BY count(*) DESC
                LIMIT 1"#,
            [
                namespace_id.into(),
                policy_id.into(),
                parsed.priority.into(),
                matched_by.into(),
                targets
                    .iter()
                    .map(|target| target.service_id.clone())
                    .collect::<Vec<_>>()
                    .into(),
            ],
        ))
        .await
        .map_err(Error::Db)?;
    if let Some(row) = conflict {
        let other: String = row.try_get("", "name").map_err(Error::Db)?;
        return Err(Error::TargetConflict(format!(
            "与策略 {other} 的优先级（{}）和匹配方式都相同，且目标有重叠；请调整 priority",
            parsed.priority
        )));
    }
    Ok(())
}

/// 整体替换某策略的展开结果（先删后插，同一事务内）。
async fn write_targets(
    txn: &impl ConnectionTrait,
    policy_id: &str,
    namespace_id: &str,
    priority: i32,
    targets: &[Target],
) -> Result<(), Error> {
    txn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."policy_target" WHERE "policy_id" = $1::uuid"#,
        [policy_id.into()],
    ))
    .await
    .map_err(Error::Db)?;
    for target in targets {
        txn.execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"INSERT INTO "xdsd"."policy_target"
                   ("policy_id", "namespace_id", "service_id", "matched_by", "priority")
               VALUES ($1::uuid, $2::uuid, $3::uuid, $4, $5)"#,
            [
                policy_id.into(),
                namespace_id.to_string().into(),
                target.service_id.clone().into(),
                target.matched_by.clone().into(),
                // 冗余策略优先级：反查候选策略时直接排序，不必 join policies
                priority.into(),
            ],
        ))
        .await
        .map_err(Error::Db)?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn insert_version(
    txn: &impl ConnectionTrait,
    record: &PolicyRecord,
    kind: ChangeKind,
    source: &str,
    priority: i32,
    targets: &[Target],
    version: i64,
    rolled_back_from: Option<i64>,
) -> Result<(), Error> {
    txn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."policy_versions"
               ("namespace_id", "policy_id", "version", "change_kind",
                "source", "priority", "targets", "rolled_back_from")
           VALUES ($1::uuid, $2::uuid, $3::bigint, $4, $5, $6::integer, $7::jsonb, $8::bigint)"#,
        [
            record.namespace_id.clone().into(),
            record.id.clone().into(),
            version.into(),
            kind.as_str().into(),
            source.to_string().into(),
            priority.into(),
            targets_json(targets).into(),
            rolled_back_from.into(),
        ],
    ))
    .await
    .map_err(Error::Db)?;
    Ok(())
}

/// 过期时间**只校验格式，不要求是未来时刻**。
///
/// 设成过去是合法语义：等于「立刻让这条策略失效」，比直接删掉更可追溯。管理面会
/// 在选择器下方给警告，但那是提示，不是拒绝。
async fn ensure_valid_expiry(db: &impl ConnectionTrait, expires_at: &str) -> Result<(), Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT ($1::timestamptz IS NOT NULL) AS "ok""#,
        [expires_at.to_string().into()],
    );
    match db.query_one_raw(stmt).await {
        Ok(Some(_)) => Ok(()),
        Ok(None) => Ok(()),
        Err(err) => {
            let text = err.to_string();
            if text.contains("22007") || text.contains("invalid input syntax for type timestamp") {
                Err(Error::InvalidExpiry)
            } else {
                Err(Error::Db(err))
            }
        }
    }
}

fn map_row(row: &QueryResult) -> Result<PolicyRecord, Error> {
    Ok(PolicyRecord {
        id: row.try_get("", "id").map_err(Error::Db)?,
        namespace_id: row.try_get("", "namespace_id").map_err(Error::Db)?,
        name: row.try_get("", "name").map_err(Error::Db)?,
        draft_source: row.try_get("", "draft_source").map_err(Error::Db)?,
        draft_parsed: row.try_get("", "draft_parsed").map_err(Error::Db)?,
        draft_rev: row.try_get("", "draft_rev").map_err(Error::Db)?,
        value_source: row.try_get("", "value_source").map_err(Error::Db)?,
        value_parsed: row.try_get("", "value_parsed").map_err(Error::Db)?,
        priority: row.try_get("", "priority").map_err(Error::Db)?,
        published_at: row.try_get("", "published_at").map_err(Error::Db)?,
        disabled_at: row.try_get("", "disabled_at").map_err(Error::Db)?,
        deleted_at: row.try_get("", "deleted_at").map_err(Error::Db)?,
        version: row.try_get("", "version").map_err(Error::Db)?,
        published_version: row.try_get("", "published_version").map_err(Error::Db)?,
        expires_at: row.try_get("", "expires_at").map_err(Error::Db)?,
        expired: row.try_get("", "expired").map_err(Error::Db)?,
        created_at: row.try_get("", "created_at").map_err(Error::Db)?,
        updated_at: row.try_get("", "updated_at").map_err(Error::Db)?,
    })
}

fn map_version_row(row: &QueryResult) -> Result<VersionRecord, Error> {
    Ok(VersionRecord {
        id: row.try_get("", "id").map_err(Error::Db)?,
        namespace_id: row.try_get("", "namespace_id").map_err(Error::Db)?,
        policy_id: row.try_get("", "policy_id").map_err(Error::Db)?,
        version: row.try_get("", "version").map_err(Error::Db)?,
        change_kind: row.try_get("", "change_kind").map_err(Error::Db)?,
        source: row.try_get("", "source").map_err(Error::Db)?,
        priority: row.try_get("", "priority").map_err(Error::Db)?,
        targets: row.try_get("", "targets").map_err(Error::Db)?,
        rolled_back_from: row.try_get("", "rolled_back_from").map_err(Error::Db)?,
        created_at: row.try_get("", "created_at").map_err(Error::Db)?,
    })
}

/// 批量取多条策略的展开结果，返回 `policy_id → targets`。
///
/// 列表接口用它，避免「每条策略查一次」的 N+1。
pub async fn targets_of_many(
    db: &DatabaseConnection,
    policy_ids: &[String],
) -> Result<std::collections::HashMap<String, Vec<Target>>, Error> {
    if policy_ids.is_empty() {
        return Ok(Default::default());
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT t."policy_id"::text AS "policy_id",
                  t."service_id"::text AS "service_id", s."name" AS "service_name",
                  t."matched_by"
             FROM "xdsd"."policy_target" t
             JOIN "xdsd"."services" s ON s."id" = t."service_id"
            WHERE t."policy_id" = ANY($1::uuid[])
            ORDER BY s."name""#,
        [policy_ids.to_vec().into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    let mut out: std::collections::HashMap<String, Vec<Target>> = Default::default();
    for row in &rows {
        let policy_id: String = row.try_get("", "policy_id").map_err(Error::Db)?;
        out.entry(policy_id).or_default().push(Target {
            service_id: row.try_get("", "service_id").map_err(Error::Db)?,
            service_name: row.try_get("", "service_name").map_err(Error::Db)?,
            matched_by: row.try_get("", "matched_by").map_err(Error::Db)?,
        });
    }
    Ok(out)
}

/// 取某策略当前的展开结果（管理面展示「它现在管到谁」）。
pub async fn targets_of(db: &DatabaseConnection, policy_id: &str) -> Result<Vec<Target>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT t."service_id"::text AS "service_id", s."name" AS "service_name",
                  t."matched_by"
             FROM "xdsd"."policy_target" t
             JOIN "xdsd"."services" s ON s."id" = t."service_id"
            WHERE t."policy_id" = $1::uuid
            ORDER BY s."name""#,
        [policy_id.into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter()
        .map(|row| {
            Ok(Target {
                service_id: row.try_get("", "service_id").map_err(Error::Db)?,
                service_name: row.try_get("", "service_name").map_err(Error::Db)?,
                matched_by: row.try_get("", "matched_by").map_err(Error::Db)?,
            })
        })
        .collect()
}

/// 某服务当前生效的**逐字段**结果。
///
/// 关键语义（与验收文档 3.1 / 3.2 对齐）：
///
/// - 同一个字段只有一个生效值——取优先级最高（同优先级取更具体）的那份策略；
/// - 不同字段可以来自不同策略，互不覆盖；
/// - 被覆盖的策略不删，记在 `shadowed_by` 里，回显时能说清「为什么我设的没生效」。
#[derive(Debug, Clone)]
pub struct EffectiveField {
    /// 字段路径，与 `xdsd_core::policy` 的归一化 JSON 键一致（`timeout_ms` / `retry.attempts`）。
    pub field: String,
    pub value: serde_json::Value,
    /// 提供这个值的策略。
    pub policy_id: String,
    pub policy_name: String,
    /// 来源策略的**配置层**版本——排障时要能回答「当时生效的是哪一版」。
    pub version: i64,
    pub priority: i32,
    /// 同样设置了该字段但被压下去的其它策略（名字）。
    pub shadowed_by: Vec<String>,
}

/// 某服务的生效结果：命中的策略链 + 逐字段的值。
pub struct Effective {
    /// 命中的全部策略，按生效顺序（priority → 具体度）。
    pub policies: Vec<PolicyRecord>,
    /// 逐字段的结果。
    pub fields: Vec<EffectiveField>,
}

/// 计算某服务的逐字段生效结果。
///
/// 这是「生效回显」与翻译层共用的唯一入口：翻译层按字段取值，管理面按字段展示，
/// 两边的结论不会分叉。命中的策略链一并返回，调用方不用再查一次。
pub async fn effective(
    db: &DatabaseConnection,
    namespace_id: &str,
    service_id: &str,
) -> Result<Effective, Error> {
    // 已按 priority + 具体度排好序，第一个设置该字段的就是赢家
    let policies = for_service(db, namespace_id, service_id).await?;
    let mut out: std::collections::BTreeMap<String, EffectiveField> =
        std::collections::BTreeMap::new();
    for record in &policies {
        let parsed = match record.value_parsed.as_deref() {
            Some(json) => xdsd_core::policy::from_json_value(
                serde_json::from_str(json)
                    .map_err(|err| Error::Invalid(format!("发布态 JSON 坏了: {err}")))?,
            )
            .map_err(|err| Error::Invalid(err.to_string()))?,
            None => continue,
        };
        let value = xdsd_core::policy::to_json_value(&parsed);
        let Some(map) = value.as_object() else {
            continue;
        };
        for (field, raw) in map {
            // 匹配规则与优先级本身不是「施加到服务上的字段」
            if field == "priority" || field == "match" {
                continue;
            }
            match out.get_mut(field) {
                None => {
                    out.insert(
                        field.clone(),
                        EffectiveField {
                            field: field.clone(),
                            value: raw.clone(),
                            policy_id: record.id.clone(),
                            policy_name: record.name.clone(),
                            version: record.published_version,
                            priority: record.priority.unwrap_or_default(),
                            shadowed_by: Vec::new(),
                        },
                    );
                }
                Some(existing) => existing.shadowed_by.push(record.name.clone()),
            }
        }
    }
    Ok(Effective {
        policies,
        fields: out.into_values().collect(),
    })
}

/// 丢弃草稿：把 `draft_*` 恢复成发布态，`draft_rev` +1。
///
/// **不写审计**——草稿删除不是治理动作，写进去会淹没真正的变更。从未发布过的
/// 策略保持草稿不动（没东西可恢复）。
pub async fn discard_draft(
    db: &DatabaseConnection,
    policy_id: &str,
) -> Result<PolicyRecord, Error> {
    let txn = db.begin().await?;
    let cur = lock_policy(&txn, policy_id).await?;
    if cur.deleted_at.is_some() {
        return Err(Error::NotFound);
    }
    let Some(value_source) = cur.value_source.as_deref() else {
        // 没发布过：草稿就是全部内容，没有「恢复」的目标
        txn.commit().await?;
        return Ok(cur);
    };
    let value_parsed = cur.value_parsed.clone().unwrap_or_else(|| "{}".into());
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"UPDATE "xdsd"."policies"
                  SET "draft_source" = $2, "draft_parsed" = $3::jsonb,
                      "draft_rev" = "draft_rev" + 1, "updated_at" = now()
                WHERE "id" = $1::uuid
            RETURNING {COLUMNS}"#
        ),
        [
            policy_id.into(),
            value_source.to_string().into(),
            value_parsed.into(),
        ],
    );
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        Ok(None) => return Err(Error::NotFound),
        Err(err) => return Err(Error::Db(err)),
    };
    txn.commit().await?;
    Ok(record)
}

/// 重算某空间所有已发布策略的展开结果（服务目录变了之后调用）。
///
/// 服务新建 / 删标签 / 被删时，标签与前缀策略的命中集合会变。这里只覆盖
/// `policy_target`，**不生成新的策略版本**——服务目录变化不是策略变更，
/// 不该在策略的版本历史里留痕。
///
/// 返回受影响的策略数。
pub async fn reparse_namespace(
    db: &DatabaseConnection,
    namespace_id: &str,
) -> Result<usize, Error> {
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {COLUMNS} FROM "xdsd"."policies"
                WHERE "namespace_id" = $1::uuid
                  AND "value_source" IS NOT NULL
                  AND "deleted_at" IS NULL
                  AND "disabled_at" IS NULL
                ORDER BY "name""#
        ),
        [namespace_id.into()],
    );
    let rows = txn.query_all_raw(stmt).await.map_err(Error::Db)?;
    let mut count = 0;
    for row in &rows {
        let record = map_row(row)?;
        let Some(json) = record.value_parsed.as_deref() else {
            continue;
        };
        let parsed = xdsd_core::policy::from_json_value(
            serde_json::from_str(json)
                .map_err(|err| Error::Invalid(format!("发布态 JSON 坏了: {err}")))?,
        )
        .map_err(|err| Error::Invalid(err.to_string()))?;
        let targets = expand(&txn, namespace_id, &parsed).await?;
        write_targets(&txn, &record.id, namespace_id, parsed.priority, &targets).await?;
        count += 1;
    }
    txn.commit().await?;
    Ok(count)
}

/// 某空间内「服务名 → 合并后的策略」，供 xDS 构建直接使用。
///
/// 合并规则与 [`effective`] 同源：按 `priority` → 具体度排序，**逐字段取第一个**。
/// 区别只是这里按空间批量算，一次查完所有服务。
///
/// 没有策略的服务不出现在结果里——`ResourceSet::build_with_policies` 对缺项走默认。
pub async fn resolved_namespace(
    db: &DatabaseConnection,
    namespace_id: &str,
) -> Result<std::collections::BTreeMap<String, xdsd_core::policy::Policy>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT s."name" AS "service_name", p."value_parsed"::text AS "value_parsed"
             FROM "xdsd"."policies" p
             JOIN "xdsd"."policy_target" t ON t."policy_id" = p."id"
             JOIN "xdsd"."services" s ON s."id" = t."service_id"
            WHERE p."namespace_id" = $1::uuid
              AND p."deleted_at" IS NULL AND p."disabled_at" IS NULL
              AND p."value_source" IS NOT NULL
              AND (p."expires_at" IS NULL OR p."expires_at" > now())
            ORDER BY s."name", p."priority",
                     CASE t."matched_by"
                          WHEN 'explicit' THEN 0
                          WHEN 'label' THEN 1
                          WHEN 'prefix' THEN 2
                          ELSE 3
                     END,
                     p."name""#,
        [namespace_id.into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;

    // 逐服务累计：先到的字段赢，后来的只在字段缺省时补
    let mut merged: std::collections::BTreeMap<String, serde_json::Map<String, serde_json::Value>> =
        std::collections::BTreeMap::new();
    for row in &rows {
        let service: String = row.try_get("", "service_name").map_err(Error::Db)?;
        let raw: String = row.try_get("", "value_parsed").map_err(Error::Db)?;
        let value: serde_json::Value = serde_json::from_str(&raw)
            .map_err(|err| Error::Invalid(format!("发布态 JSON 坏了: {err}")))?;
        let Some(map) = value.as_object() else {
            continue;
        };
        let entry = merged.entry(service).or_default();
        for (field, field_value) in map {
            // 匹配规则与优先级不是施加到资源上的字段
            if field == "priority" || field == "match" {
                continue;
            }
            entry
                .entry(field.clone())
                .or_insert_with(|| field_value.clone());
        }
    }

    let mut out = std::collections::BTreeMap::new();
    for (service, mut fields) in merged {
        // `Policy` 的 `match` 是必填，但合并结果只用于「施加字段」，
        // 匹配信息在展开阶段已经用完——补一个中性占位
        fields
            .entry("match".to_string())
            .or_insert_with(|| serde_json::json!({ "type": "all" }));
        let policy = xdsd_core::policy::from_json_value(serde_json::Value::Object(fields))
            .map_err(|err| Error::Invalid(err.to_string()))?;
        out.insert(service, policy);
    }
    Ok(out)
}

/// 只读地以候选草稿替换一条策略，重新解析空间内每个服务的有效策略。
///
/// 不写 `policy_target`、版本、审计或事件；候选规则和真实发布共用同一目标展开与
/// 同级冲突校验逻辑。
pub async fn resolved_namespace_with_draft(
    db: &DatabaseConnection,
    namespace_id: &str,
    replaced_policy_id: &str,
    candidate_name: &str,
    source: &str,
) -> Result<DraftResolution, Error> {
    let candidate = parse_policy(source)?;
    let targets = expand(db, namespace_id, &candidate).await?;
    if targets.is_empty() && candidate.r#match.r#type != xdsd_core::policy::MatchType::All {
        return Err(Error::NoTarget);
    }
    check_target_conflict(db, namespace_id, replaced_policy_id, &candidate, &targets).await?;

    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT s."name" AS "service_name", p."id"::text AS "policy_id",
                  p."name" AS "policy_name",
                  COALESCE(p."priority", 0) AS "priority", t."matched_by",
                  p."value_parsed"::text AS "value_parsed"
             FROM "xdsd"."policies" p
             JOIN "xdsd"."policy_target" t ON t."policy_id" = p."id"
             JOIN "xdsd"."services" s ON s."id" = t."service_id"
            WHERE p."namespace_id" = $1::uuid
              AND p."id" <> $2::uuid
              AND p."deleted_at" IS NULL AND p."disabled_at" IS NULL
              AND p."value_source" IS NOT NULL
              AND (p."expires_at" IS NULL OR p."expires_at" > now())
            ORDER BY s."name", p."priority",
                     CASE t."matched_by"
                          WHEN 'explicit' THEN 0
                          WHEN 'label' THEN 1
                          WHEN 'prefix' THEN 2
                          ELSE 3
                     END,
                     p."name""#,
        [namespace_id.into(), replaced_policy_id.into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    let mut ranked: std::collections::BTreeMap<
        String,
        Vec<(i32, u8, String, String, bool, serde_json::Value)>,
    > = std::collections::BTreeMap::new();

    for row in &rows {
        let service: String = row.try_get("", "service_name").map_err(Error::Db)?;
        let policy_id: String = row.try_get("", "policy_id").map_err(Error::Db)?;
        let name: String = row.try_get("", "policy_name").map_err(Error::Db)?;
        let priority: i32 = row.try_get("", "priority").map_err(Error::Db)?;
        let matched_by: String = row.try_get("", "matched_by").map_err(Error::Db)?;
        let raw: String = row.try_get("", "value_parsed").map_err(Error::Db)?;
        let parsed = serde_json::from_str(&raw)
            .map_err(|err| Error::Invalid(format!("发布态 JSON 坏了: {err}")))?;
        ranked.entry(service).or_default().push((
            priority,
            specificity(&matched_by),
            name,
            policy_id,
            false,
            parsed,
        ));
    }

    let matched_by = match candidate.r#match.r#type {
        xdsd_core::policy::MatchType::Explicit => "explicit",
        xdsd_core::policy::MatchType::Label => "label",
        xdsd_core::policy::MatchType::Prefix => "prefix",
        xdsd_core::policy::MatchType::All => "all_in_namespace",
    };
    let candidate_json = xdsd_core::policy::to_json_value(&candidate);
    for target in &targets {
        ranked
            .entry(target.service_name.clone())
            .or_default()
            .push((
                candidate.priority,
                specificity(matched_by),
                candidate_name.to_string(),
                replaced_policy_id.to_string(),
                true,
                candidate_json.clone(),
            ));
    }

    let mut out = std::collections::BTreeMap::new();
    let mut effective_fields = Vec::new();
    for (service, mut policies) in ranked {
        policies.sort_by(|left, right| {
            left.0
                .cmp(&right.0)
                .then_with(|| left.1.cmp(&right.1))
                .then_with(|| left.2.cmp(&right.2))
        });
        let mut fields = serde_json::Map::new();
        for (_, _, policy_name, policy_id, from_draft, value) in policies {
            let Some(map) = value.as_object() else {
                continue;
            };
            for (field, field_value) in map {
                if field != "priority" && field != "match" {
                    if !fields.contains_key(field) {
                        fields.insert(field.clone(), field_value.clone());
                        effective_fields.push(PreviewFieldSource {
                            service_name: service.clone(),
                            field: field.clone(),
                            value: field_value.clone(),
                            policy_id: policy_id.clone(),
                            policy_name: policy_name.clone(),
                            from_draft,
                        });
                    }
                }
            }
        }
        fields.insert("match".into(), serde_json::json!({ "type": "all" }));
        let policy = xdsd_core::policy::from_json_value(serde_json::Value::Object(fields))
            .map_err(|err| Error::Invalid(err.to_string()))?;
        out.insert(service, policy);
    }
    effective_fields.sort_by(|left, right| {
        left.service_name
            .cmp(&right.service_name)
            .then_with(|| left.field.cmp(&right.field))
    });
    Ok(DraftResolution {
        policies: out,
        targets,
        effective_fields,
    })
}

fn specificity(matched_by: &str) -> u8 {
    match matched_by {
        "explicit" => 0,
        "label" => 1,
        "prefix" => 2,
        _ => 3,
    }
}
