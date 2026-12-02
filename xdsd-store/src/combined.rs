//! 组合配置持久化。
//!
//! 组合是纯关系单元，不持有内容：成员只按 key 名称引用（[`combined_refs` 表]，
//! 对 `configs` 无外键），base 删除后引用悬空，合并时按缺失跳过。直接生效无草
//! 稿——编辑成员/顺序即原子更新并推进 `version`（调用方通过 [`crate::next_version`]
//! 分配的空间级微秒时间戳）；`rev` 做编辑乐观锁。禁用（`disabled_at`）在读取路
//! 径上等价于不存在。组合只准引用 base，禁嵌套。

use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbBackend, QueryResult, Statement, TransactionTrait,
};
use std::collections::HashSet;
use xdsd_core::ident;

use crate::audit;

/// 错误类型与 base 配置共用一套（[`crate::config::Error`]）。
pub use crate::config::Error;

/// 单表查询列（不含成员）。
const ROW_COLUMNS: &str = "\"id\"::text AS \"id\", \"namespace_id\"::text AS \"namespace_id\",\n\
       \"key\", \"version\", \"rev\",\n\
       to_char(\"disabled_at\" AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS \"disabled_at\",\n\
       to_char(\"created_at\" AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS \"created_at\",\n\
       to_char(\"updated_at\" AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS \"updated_at\"";

/// 带成员的联表查询列。`c` = combined_configs，`r` = combined_refs；
/// 两表都有 `id` 列，必须限定表名。
const JOIN_COLUMNS: &str = "c.\"id\"::text AS \"id\", c.\"namespace_id\"::text AS \"namespace_id\",\n\
       c.\"key\", c.\"version\", c.\"rev\",\n\
       to_char(c.\"disabled_at\" AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS \"disabled_at\",\n\
       to_char(c.\"created_at\" AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS \"created_at\",\n\
       to_char(c.\"updated_at\" AT TIME ZONE 'UTC', 'YYYY-MM-DD\"T\"HH24:MI:SS.US\"Z\"') AS \"updated_at\",\n\
       r.\"member_key\" AS \"member_key\",\n\
       (cf.\"id\" IS NOT NULL) AS \"member_exists\",\n\
       (cf.\"id\" IS NOT NULL AND cf.\"expires_at\" IS NOT NULL\n\
        AND cf.\"expires_at\" <= now()) AS \"member_expired\"";

/// 组合成员在读取时的状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MemberState {
    /// 存在且未过期，参与合并
    Active,
    /// 存在但已过期：**对合并侧隐身**，不参与合并；管理面仍可见，续期后恢复
    Expired,
    /// 不存在（被删或从未存在）：不参与合并
    Missing,
}

/// 组合的一个成员。`key` 是引用时的快照，成员后来被删也仍保留。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub key: String,
    pub state: MemberState,
}

/// 一条组合配置记录（含按合并顺序排列的成员）。
#[derive(Debug, Clone, PartialEq)]
pub struct CombinedRecord {
    pub id: String,
    pub namespace_id: String,
    /// 管理标识，`(namespace_id, key)` 唯一，可与 base 配置同名。
    pub key: String,
    /// 最近一次关系变更时推进出的空间级版本（微秒时间戳）。
    pub version: i64,
    /// 关系修订号，编辑接口用它做乐观锁。
    pub rev: i64,
    /// 禁用时刻，UTC RFC3339；`None` = 启用中。
    pub disabled_at: Option<String>,
    /// 成员列表，按合并顺序（position）排列。
    ///
    /// 引用悬空或已过期的成员**原样保留**并带上状态——它们对合并侧隐身，
    /// 但管理面必须看得见（过期还能续期，删了只能重建）。
    pub members: Vec<Member>,
    /// UTC RFC3339。
    pub created_at: String,
    /// UTC RFC3339。
    pub updated_at: String,
}

/// 校验成员列表：每个 key 都要合规、不得重复（member_key 是 citext，比对
/// 大小写不敏感——`APP` 与 `app` 视为同一成员，库里的唯一约束同样不区分）。
/// 成员列表允许为空（合并层产出空内容），引用悬空也合法。
fn validate_members(members: &[&str]) -> Result<(), Error> {
    let mut seen = HashSet::new();
    for m in members {
        if !ident::valid(m) || !seen.insert(m.to_ascii_lowercase()) {
            return Err(Error::InvalidMembers);
        }
    }
    Ok(())
}

/// 校验 key 与成员列表。
fn validate(key: &str, members: &[&str]) -> Result<(), Error> {
    if !ident::valid(key) {
        return Err(Error::InvalidKey);
    }
    validate_members(members)
}

/// 建组合。`members` 即初始成员顺序（position 从 1 起）。
pub async fn create(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    namespace_id: &str,
    key: &str,
    members: &[&str],
    version: i64,
) -> Result<CombinedRecord, Error> {
    validate(key, members)?;
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."combined_configs"
               ("namespace_id", "key", "version")
           VALUES ($1::uuid, $2, $3::bigint)
           RETURNING "id"::text AS "id""#,
        [namespace_id.into(), key.into(), version.into()],
    );
    let id: String = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => row.try_get("", "id").map_err(Error::Db)?,
        Ok(None) => return Err(Error::Db(sea_orm::DbErr::RecordNotInserted)),
        Err(err) => {
            txn.rollback().await?;
            if crate::config::is_unique_violation(&err) {
                return Err(Error::DuplicateKey);
            }
            if crate::config::is_fk_violation(&err) {
                return Err(Error::NamespaceNotFound);
            }
            return Err(Error::Db(err));
        }
    };
    insert_refs(&txn, &id, namespace_id, members).await?;
    let record = query_joined(&txn, r#"WHERE "c"."id" = $1::uuid"#, &[id.into()])
        .await?
        .into_iter()
        .next()
        .expect("刚插入的组合行必须能查到");
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(namespace_id.to_string()),
            action: audit::action::COMBINED_CREATE,
            resource_type: audit::resource::COMBINED,
            resource_key: record.id.clone(),
            old_value: None,
            new_value: Some(members_json(&record.members)),
            xds_version: Some(version),
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 按 id 取组合（含成员）。
pub async fn get(db: &DatabaseConnection, id: &str) -> Result<Option<CombinedRecord>, Error> {
    if uuid::Uuid::parse_str(id).is_err() {
        return Ok(None);
    }
    query_joined_opt(db, r#"WHERE "c"."id" = $1::uuid"#, &[id.into()]).await
}

/// 按管理标识取组合（含成员）。
pub async fn find(
    db: &DatabaseConnection,
    namespace_id: &str,
    key: &str,
) -> Result<Option<CombinedRecord>, Error> {
    query_joined_opt(
        db,
        r#"WHERE "c"."namespace_id" = $1::uuid AND "c"."key" = $2::citext"#,
        [namespace_id.into(), key.into()].as_slice(),
    )
    .await
}

/// 列出空间内全部组合（含成员），按 key 排序。禁用与启用的都列出，
/// 由 `disabled_at` 区分。
pub async fn list(
    db: &DatabaseConnection,
    namespace_id: &str,
) -> Result<Vec<CombinedRecord>, Error> {
    query_joined(
        db,
        r#"WHERE "c"."namespace_id" = $1::uuid"#,
        [namespace_id.into()].as_slice(),
    )
    .await
}

/// 更新成员与顺序：整体替换成员列表，`rev` +1，`version` 推进为调用方分配的
/// 空间级版本。`expected_rev` 不匹配返回 [`Error::RevConflict`]。
pub async fn update(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    id: &str,
    expected_rev: i64,
    key: &str,
    members: &[&str],
    version: i64,
) -> Result<CombinedRecord, Error> {
    if !ident::valid(key) {
        return Err(Error::InvalidKey);
    }
    validate_members(members)?;
    let txn = db.begin().await?;
    // 先取当前行：区分「不存在」与「rev 冲突」两种失败
    let cur = txn
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!(r#"SELECT {ROW_COLUMNS} FROM "xdsd"."combined_configs" WHERE "id" = $1::uuid"#),
            [id.into()],
        ))
        .await
        .map_err(Error::Db)?;
    let cur = match cur {
        Some(row) => row,
        None => return Err(Error::NotFound),
    };
    let cur_rev: i64 = cur.try_get("", "rev").map_err(Error::Db)?;
    let old_key: String = cur.try_get("", "key").map_err(Error::Db)?;
    if cur_rev != expected_rev {
        return Err(Error::RevConflict);
    }
    let namespace_id: String = cur.try_get("", "namespace_id").map_err(Error::Db)?;
    let old_members = load_members(&txn, id).await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."combined_configs"
              SET "key" = $2::citext, "rev" = $3::bigint, "version" = $4::bigint,
                  "updated_at" = now()
            WHERE "id" = $1::uuid AND "rev" = $5::bigint"#,
        [
            id.into(),
            key.into(),
            (expected_rev + 1).into(),
            version.into(),
            expected_rev.into(),
        ],
    );
    // SELECT 检查与 UPDATE 之间没有锁：并发编辑者可能在此间隙推走 rev。
    // 写语句自带 rev 条件，靠受影响行数判定胜负——0 行说明输了，必须在此
    // 拒绝，否则后续「删成员 → 插成员 → 审计」会静默覆盖赢家的修改。
    let result = txn.execute_raw(stmt).await.map_err(Error::Db)?;
    if result.rows_affected() == 0 {
        txn.rollback().await?;
        return Err(Error::RevConflict);
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."combined_refs" WHERE "combined_id" = $1::uuid"#,
        [id.into()],
    );
    txn.execute_raw(stmt).await?;
    insert_refs(&txn, id, &namespace_id, members).await?;
    let record = query_joined(&txn, r#"WHERE "c"."id" = $1::uuid"#, &[id.into()])
        .await?
        .into_iter()
        .next()
        .expect("刚更新的组合行必须能查到");
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(namespace_id),
            action: audit::action::COMBINED_UPDATE,
            resource_type: audit::resource::COMBINED,
            resource_key: record.id.clone(),
            old_value: Some(
                serde_json::json!({ "key": old_key, "members": old_members }).to_string(),
            ),
            new_value: Some(format!(
                r#"{{"key":{},"members":{}}}"#,
                serde_json::json!(record.key),
                members_json(&record.members)
            )),
            xds_version: Some(version),
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 禁用或启用组合：禁用记 `disabled_at = now()`，启用清空；两者都推进
/// `rev` 与 `version`。
pub async fn set_disabled(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    id: &str,
    disabled: bool,
    version: i64,
) -> Result<CombinedRecord, Error> {
    let txn = db.begin().await?;
    let cur = txn
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!(r#"SELECT {ROW_COLUMNS} FROM "xdsd"."combined_configs" WHERE "id" = $1::uuid"#),
            [id.into()],
        ))
        .await
        .map_err(Error::Db)?;
    let cur = match cur {
        Some(row) => row,
        None => return Err(Error::NotFound),
    };
    let namespace_id: String = cur.try_get("", "namespace_id").map_err(Error::Db)?;
    let was_disabled: Option<String> = cur.try_get("", "disabled_at").map_err(Error::Db)?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."combined_configs"
              SET "disabled_at" = CASE WHEN $2 THEN now() ELSE NULL END,
                  "rev" = "rev" + 1,
                  "version" = $3::bigint,
                  "updated_at" = now()
            WHERE "id" = $1::uuid"#,
        [id.into(), disabled.into(), version.into()],
    );
    let result = txn.execute_raw(stmt).await.map_err(Error::Db)?;
    if result.rows_affected() == 0 {
        txn.rollback().await?;
        return Err(Error::NotFound);
    }
    let record = query_joined(&txn, r#"WHERE "c"."id" = $1::uuid"#, &[id.into()])
        .await?
        .into_iter()
        .next()
        .expect("刚更新的组合行必须能查到");
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(namespace_id),
            action: audit::action::COMBINED_SET_DISABLED,
            resource_type: audit::resource::COMBINED,
            resource_key: record.id.clone(),
            old_value: Some(format!(r#"{{"disabled": {}}}"#, was_disabled.is_some())),
            new_value: Some(format!(r#"{{"disabled": {disabled}}}"#)),
            xds_version: Some(version),
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 删除组合。成员引用行随外键级联删除；组合不存在返回 [`Error::NotFound`]。
pub async fn delete(db: &DatabaseConnection, meta: &audit::Meta, id: &str) -> Result<(), Error> {
    let txn = db.begin().await?;
    // 先取整行：审计要留旧值
    let cur = query_joined(&txn, r#"WHERE "c"."id" = $1::uuid"#, &[id.into()])
        .await?
        .into_iter()
        .next()
        .ok_or(Error::NotFound)?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."combined_refs" WHERE "combined_id" = $1::uuid"#,
        [id.into()],
    );
    txn.execute_raw(stmt).await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."combined_configs" WHERE "id" = $1::uuid"#,
        [id.into()],
    );
    let result = txn.execute_raw(stmt).await?;
    if result.rows_affected() == 0 {
        return Err(Error::NotFound);
    }
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(cur.namespace_id.clone()),
            action: audit::action::COMBINED_DELETE,
            resource_type: audit::resource::COMBINED,
            resource_key: cur.id.clone(),
            old_value: Some(members_json(&cur.members)),
            new_value: None,
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(())
}

/// 成员列表的审计 JSON：只记 key，状态是读取时的派生信息，不进审计。
fn members_json(members: &[Member]) -> String {
    let keys: Vec<&str> = members.iter().map(|member| member.key.as_str()).collect();
    serde_json::json!({ "members": keys }).to_string()
}

/// 取一批成员 key 对应的 base 配置内容，**只返回存在且未过期的**。
///
/// 管理面的拼接预览用这条：它回答「这份组合会长成什么样」，所以未到生效时刻的
/// 成员也算（预览不是为了下发）。下发路径要的是「现在真正生效的内容」，走
/// [`effective_member_sources`]——两者的差别就是 `published_at`。
pub async fn member_sources(
    db: &DatabaseConnection,
    namespace_id: &str,
    keys: &[&str],
) -> Result<Vec<(String, String)>, Error> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "key", "source" FROM "xdsd"."configs"
            WHERE "namespace_id" = $1::uuid
              AND "key" = ANY($2::citext[])
              AND ("expires_at" IS NULL OR "expires_at" > now())"#,
        [
            namespace_id.into(),
            keys.iter()
                .map(|key| (*key).to_string())
                .collect::<Vec<_>>()
                .into(),
        ],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.into_iter()
        .map(|row| {
            Ok((
                row.try_get("", "key").map_err(Error::Db)?,
                row.try_get("", "source").map_err(Error::Db)?,
            ))
        })
        .collect()
}

/// 取一批成员 key 对应的**生效中**内容：未到生效时刻与已过期的都不返回。
///
/// 下发路径用这条：对使用侧隐身的东西不能拼进产出里，否则「定时生效」形同虚设。
pub async fn effective_member_sources(
    db: &DatabaseConnection,
    namespace_id: &str,
    keys: &[&str],
) -> Result<Vec<(String, String)>, Error> {
    if keys.is_empty() {
        return Ok(Vec::new());
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "key", "source" FROM "xdsd"."configs"
            WHERE "namespace_id" = $1::uuid
              AND "key" = ANY($2::citext[])
              AND "published_at" <= now()
              AND ("expires_at" IS NULL OR "expires_at" > now())"#,
        [
            namespace_id.into(),
            keys.iter()
                .map(|key| (*key).to_string())
                .collect::<Vec<_>>()
                .into(),
        ],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.into_iter()
        .map(|row| {
            Ok((
                row.try_get("", "key").map_err(Error::Db)?,
                row.try_get("", "source").map_err(Error::Db)?,
            ))
        })
        .collect()
}

/// 取组合的当前成员列表（按 position）。仅在事务内调用。
async fn load_members(txn: &impl ConnectionTrait, combined_id: &str) -> Result<Vec<String>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "member_key" FROM "xdsd"."combined_refs"
            WHERE "combined_id" = $1::uuid ORDER BY "position""#,
        [combined_id.into()],
    );
    let rows = txn.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter()
        .map(|row| row.try_get("", "member_key").map_err(Error::Db))
        .collect()
}

/// 成员引用整体写入（position 从 1 起）。仅在新事务内调用。
async fn insert_refs(
    txn: &impl ConnectionTrait,
    combined_id: &str,
    namespace_id: &str,
    members: &[&str],
) -> Result<(), Error> {
    for (idx, member) in members.iter().enumerate() {
        let stmt = Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"INSERT INTO "xdsd"."combined_refs"
                   ("combined_id", "namespace_id", "member_key", "position")
               VALUES ($1::uuid, $2::uuid, $3, $4::int)"#,
            [
                combined_id.into(),
                namespace_id.into(),
                (*member).into(),
                ((idx + 1) as i32).into(),
            ],
        );
        txn.execute_raw(stmt).await?;
    }
    Ok(())
}

/// 联表查询并把行按组合分组（同组行相邻：ORDER BY c.key, r.position）。
async fn query_joined(
    db: &impl ConnectionTrait,
    where_clause: &str,
    params: &[sea_orm::Value],
) -> Result<Vec<CombinedRecord>, Error> {
    let sql = format!(
        r#"SELECT {JOIN_COLUMNS} FROM "xdsd"."combined_configs" c
            LEFT JOIN "xdsd"."combined_refs" r ON "r"."combined_id" = "c"."id"
            LEFT JOIN "xdsd"."configs" cf
                   ON cf."namespace_id" = c."namespace_id" AND cf."key" = r."member_key"::citext
            {where_clause}
            ORDER BY "c"."key", "r"."position""#
    );
    let stmt = Statement::from_sql_and_values(DbBackend::Postgres, sql, params.to_vec());
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    map_joined(&rows)
}

/// 联表查询，期望零或一行。
async fn query_joined_opt(
    db: &DatabaseConnection,
    where_clause: &str,
    params: &[sea_orm::Value],
) -> Result<Option<CombinedRecord>, Error> {
    let records = query_joined(db, where_clause, params).await?;
    Ok(records.into_iter().next())
}

fn map_joined(rows: &[QueryResult]) -> Result<Vec<CombinedRecord>, Error> {
    let mut out: Vec<CombinedRecord> = Vec::new();
    for row in rows {
        let member_key: Option<String> = row.try_get("", "member_key").map_err(Error::Db)?;
        // 没有成员行的组合（空组合）这两列是 NULL
        let member = match member_key {
            Some(key) => {
                let exists: Option<bool> = row.try_get("", "member_exists").map_err(Error::Db)?;
                let expired: Option<bool> = row.try_get("", "member_expired").map_err(Error::Db)?;
                let state = match (exists.unwrap_or(false), expired.unwrap_or(false)) {
                    (false, _) => MemberState::Missing,
                    (true, true) => MemberState::Expired,
                    (true, false) => MemberState::Active,
                };
                Some(Member { key, state })
            }
            None => None,
        };
        let id: String = row.try_get("", "id").map_err(Error::Db)?;
        if let Some(rec) = out.iter_mut().find(|r| r.id == id) {
            if let Some(member) = member {
                rec.members.push(member);
            }
        } else {
            let mut rec = map_row(row)?;
            rec.members = member.into_iter().collect();
            out.push(rec);
        }
    }
    Ok(out)
}

fn map_row(row: &QueryResult) -> Result<CombinedRecord, Error> {
    Ok(CombinedRecord {
        id: row.try_get("", "id").map_err(Error::Db)?,
        namespace_id: row.try_get("", "namespace_id").map_err(Error::Db)?,
        key: row.try_get("", "key").map_err(Error::Db)?,
        version: row.try_get("", "version").map_err(Error::Db)?,
        rev: row.try_get("", "rev").map_err(Error::Db)?,
        disabled_at: row.try_get("", "disabled_at").map_err(Error::Db)?,
        members: Vec::new(),
        created_at: row.try_get("", "created_at").map_err(Error::Db)?,
        updated_at: row.try_get("", "updated_at").map_err(Error::Db)?,
    })
}
