//! 配置单元与版本历史持久化。
//!
//! 草稿与发布态同表两列；发布 = 把草稿内容复制进发布列并在同一事务写一行
//! 版本历史，`version` 由调用方通过 [`crate::next_version`] 分配（空间级微秒时间戳）。
//! 配置删除时版本行随外键级联删除，`delete` 里仍显式同事务清理，两层保险。

use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbBackend, DbErr, QueryResult, Statement, TransactionTrait,
};
use std::fmt;

use crate::audit;

const COLUMNS: &str = r#""id"::text AS "id", "namespace_id"::text AS "namespace_id",
       "key", "source", "rev",
       to_char("published_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "published_at",
       ("published_at" > now()) AS "pending",
       to_char("expires_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "expires_at",
       ("expires_at" IS NOT NULL AND "expires_at" <= now()) AS "expired",
       to_char("created_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "created_at",
       to_char("updated_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "updated_at""#;

const VERSION_COLUMNS: &str = r#""id"::text AS "id",
       "namespace_id"::text AS "namespace_id",
       "config_id"::text AS "config_id",
       "version", "rolled_back_from",
       "source",
       to_char("created_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "created_at""#;

/// 从内容里取根键；形态不合规时把原因说清楚。
///
/// 「格式错误」这种话对写配置的人没有帮助——每个失败分支都要指出到底哪儿不对。
fn root_key(source: &str) -> Result<String, Error> {
    use xdsd_core::yaml::ContentShape;
    match xdsd_core::yaml::check_content(source) {
        Ok(ContentShape::Ok { key }) => Ok(key),
        Ok(ContentShape::Empty) => Err(Error::InvalidContent(
            "内容为空：需要写成 `名字:\n  字段: 值` 的形式".into(),
        )),
        Ok(ContentShape::NotMapping { found }) => Err(Error::InvalidContent(format!(
            "内容的顶层是{found}，需要一个 mapping：首行写 `名字:`，字段缩进写在下面"
        ))),
        Ok(ContentShape::KeyNotString) => Err(Error::InvalidContent("根键必须是字符串".into())),
        Ok(ContentShape::MultipleKeys { keys }) if keys.len() == 1 && keys[0] == "---" => {
            Err(Error::InvalidContent(
                "内容里有 `---` 或 `...` 文档分隔符：一份配置只能有一个文档".into(),
            ))
        }
        Ok(ContentShape::MultipleKeys { keys }) => Err(Error::InvalidContent(format!(
            "有 {} 个根键（{}），只允许一个：最外层那个键就是这份配置的名字",
            keys.len(),
            keys.join(", ")
        ))),
        Ok(ContentShape::InvalidKey { key }) => Err(Error::InvalidContent(format!(
            "根键 `{key}` 不合规：只能用字母、数字、点、下划线、连字符，长度 1~64"
        ))),
        Err(err) => Err(Error::InvalidContent(format!("YAML 语法错误：{err}"))),
    }
}

/// 一条业务配置记录。
#[derive(Debug, Clone, PartialEq)]
pub struct ConfigRecord {
    pub id: String,
    pub namespace_id: String,
    /// 管理标识，`(namespace_id, key)` 唯一，字符集 `[A-Za-z0-9._-]{1,64}`。
    pub key: String,
    /// 当前内容，原样 YAML。业务 KV 不解读它，只保证能解析。
    pub source: String,
    /// 内容修订号，编辑接口用它做乐观锁。
    pub rev: i64,
    /// 生效起始时刻，UTC RFC3339。等于写入时刻表示「立即生效」，晚于当前则到点才生效。
    pub published_at: String,
    /// 是否还没到生效时刻（定时生效中）。这类配置对使用侧同样隐身。
    pub pending: bool,
    /// 到期时刻，UTC RFC3339；`None` = 永不过期。
    pub expires_at: Option<String>,
    /// 是否已到期（由库内的 `now()` 判定，与读取路径同一时钟）。
    ///
    /// 「已过期」意味着**对使用侧隐身**：翻译、合并都看不到它。但行不删——
    /// 随时可能续期，管理面照常列出并标注，续期后立刻恢复生效。
    pub expired: bool,
    /// UTC RFC3339。
    pub created_at: String,
    /// UTC RFC3339。
    pub updated_at: String,
}

/// 一条版本历史记录。
#[derive(Debug, Clone, PartialEq)]
pub struct VersionRecord {
    pub id: String,
    /// 所属空间
    pub namespace_id: String,
    pub config_id: String,
    /// 该次写入时的空间版本（微秒时间戳）。
    pub version: i64,
    /// 若这一行是回滚产生的，记被回滚到的历史版本号；正常写入为 `None`。
    pub rolled_back_from: Option<i64>,
    /// 该版本的 YAML 原文。
    pub source: String,
    /// 该版本写入的时刻，UTC RFC3339。
    pub created_at: String,
}

/// 配置存储操作失败。
#[derive(Debug)]
pub enum Error {
    Db(DbErr),
    NotFound,
    /// 空间不存在（外键约束失败）。
    NamespaceNotFound,
    /// `(namespace_id, key)` 已被占用。
    DuplicateKey,
    /// 该版本号已写过历史（同 config 的 version 唯一）。
    DuplicateVersion,
    /// key 不合规。
    InvalidKey,
    /// 内容不符合「单根键」形态，附具体原因。
    InvalidContent(String),
    /// 成员 key 不合规或列表中有重复。
    InvalidMembers,
    /// 修订号不匹配（并发编辑冲突）。
    RevConflict,
    /// 过期时间无法解析为时间戳。
    InvalidExpiry,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(err) => write!(f, "数据库错误: {err}"),
            Self::NotFound => write!(f, "配置不存在"),
            Self::NamespaceNotFound => write!(f, "空间不存在"),
            Self::DuplicateKey => write!(f, "同 key 的配置已存在"),
            Self::DuplicateVersion => write!(f, "该版本号已存在于版本历史"),
            Self::InvalidKey => write!(f, "配置 key 不合规"),
            Self::InvalidContent(reason) => write!(f, "{reason}"),
            Self::InvalidMembers => write!(f, "成员 key 不合规或重复"),
            Self::RevConflict => write!(f, "修订号不匹配，内容已被他人修改"),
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

/// 过期时间**只校验格式，不要求是未来时刻**。
///
/// 设成过去是合法语义：等于「立刻下线但保留记录」，比直接删掉更可追溯（版本历史、
/// 审计都还在）。管理面会在选择器下方给一条「这个时间已经过去」的警告，但那是提示，
/// 不是拒绝——把一个写错的时间「改回过去」也应该是允许的。
///
/// 仍然借 PG 的 `timestamptz` 转换做格式校验：非法格式在这里报 `InvalidExpiry`，
/// 而不是留到 INSERT 时变成一句 500。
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
            // 格式非法由 PG 的 timestamptz 转换报出来（SQLSTATE 22007），
            // 与连接/其它数据库错误分开，避免把基础设施故障说成用户输入问题
            let text = err.to_string();
            if text.contains("22007") || text.contains("invalid input syntax for type timestamp") {
                Err(Error::InvalidExpiry)
            } else {
                Err(Error::Db(err))
            }
        }
    }
}

/// 建业务配置单元。`source` 是 YAML 原文——**只要求能解析，不解读内容**
/// （语法检查在调用方用 `xdsd_core::yaml::parse_loose` 做），这里落库。
///
/// 写入即生效：建的同时就写一行版本历史（首个版本），版本号在事务内分配。
/// 审计与插入同事务：审计写不进去，配置就不存在。
pub async fn create(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    namespace_id: &str,
    source: &str,
    published_at: Option<&str>,
    expires_at: Option<&str>,
) -> Result<ConfigRecord, Error> {
    // key 不再由调用方给：内容必须自带唯一根键，那个键就是这份配置的名字
    let key = root_key(source)?;
    if let Some(at) = expires_at {
        ensure_valid_expiry(db, at).await?;
    }
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"INSERT INTO "xdsd"."configs"
                   ("namespace_id", "key", "source", "published_at", "expires_at")
               VALUES ($1::uuid, $2, $3, COALESCE($4::timestamptz, now()), $5::timestamptz)
               RETURNING {COLUMNS}"#
        ),
        [
            namespace_id.into(),
            key.into(),
            source.into(),
            published_at.map(str::to_string).into(),
            expires_at.map(str::to_string).into(),
        ],
    );
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        Ok(None) => return Err(Error::Db(DbErr::RecordNotInserted)),
        Err(err) if is_unique_violation(&err) => return Err(Error::DuplicateKey),
        Err(err) if is_fk_violation(&err) => return Err(Error::NamespaceNotFound),
        Err(err) => return Err(Error::Db(err)),
    };
    let version = crate::next_version(&txn, &record.namespace_id, crate::now_us()).await?;
    insert_version(&txn, &record, &record.source, version, None).await?;
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(namespace_id.to_string()),
            action: audit::action::CONFIG_CREATE,
            resource_type: audit::resource::CONFIG,
            resource_key: record.id.clone(),
            old_value: None,
            new_value: Some(serde_json::json!({ "source": source }).to_string()),
            xds_version: Some(version),
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 写一行版本历史。仅在事务内调用。
async fn insert_version(
    txn: &impl ConnectionTrait,
    record: &ConfigRecord,
    source: &str,
    version: i64,
    rolled_back_from: Option<i64>,
) -> Result<(), Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."config_versions"
               ("namespace_id", "config_id", "version", "source", "rolled_back_from")
           VALUES ($1::uuid, $2::uuid, $3::bigint, $4, $5::bigint)"#,
        [
            record.namespace_id.clone().into(),
            record.id.clone().into(),
            version.into(),
            source.to_string().into(),
            rolled_back_from.into(),
        ],
    );
    txn.execute_raw(stmt).await.map_err(Error::Db)?;
    Ok(())
}

/// 设置生效窗口的两端。
///
/// - `published_at`：生效起始时刻，`None` = 立即生效（`now()`）；
/// - `expires_at`：到期时刻，`None` = 永不过期。
///
/// 只动这两列与 `updated_at`，**不动 `rev`**：改生效时间不是改内容，
/// 不该把正在编辑的人的乐观锁撞掉。
pub async fn set_window(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    config_id: &str,
    published_at: Option<&str>,
    expires_at: Option<&str>,
) -> Result<ConfigRecord, Error> {
    if let Some(at) = expires_at {
        ensure_valid_expiry(db, at).await?;
    }
    let txn = db.begin().await?;
    let cur = txn
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!(r#"SELECT {COLUMNS} FROM "xdsd"."configs" WHERE "id" = $1::uuid"#),
            [config_id.into()],
        ))
        .await
        .map_err(Error::Db)?;
    let cur = match cur {
        Some(row) => map_row(&row)?,
        None => return Err(Error::NotFound),
    };
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"UPDATE "xdsd"."configs"
                  SET "published_at" = COALESCE($2::timestamptz, now()),
                      "expires_at" = $3::timestamptz,
                      "updated_at" = now()
                WHERE "id" = $1::uuid
            RETURNING {COLUMNS}"#
        ),
        [
            config_id.into(),
            published_at.map(str::to_string).into(),
            expires_at.map(str::to_string).into(),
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
            namespace_id: Some(record.namespace_id.clone()),
            action: audit::action::CONFIG_SET_WINDOW,
            resource_type: audit::resource::CONFIG,
            resource_key: record.id.clone(),
            old_value: Some(
                serde_json::json!({
                    "publishedAt": cur.published_at,
                    "expiresAt": cur.expires_at,
                })
                .to_string(),
            ),
            new_value: Some(
                serde_json::json!({
                    "publishedAt": record.published_at,
                    "expiresAt": record.expires_at,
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

/// 取某空间的**生效**配置：已过期的对使用侧隐身，等同于不存在。
///
/// 翻译与组合合并走这条；管理列表用 [`list`]，后者会把这些行一并返回并标注
/// `expired`——看不见就没法续期，所以隐身只对使用侧生效。
pub async fn list_effective(
    db: &DatabaseConnection,
    namespace_id: &str,
) -> Result<Vec<ConfigRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {COLUMNS} FROM "xdsd"."configs"
                WHERE "namespace_id" = $1::uuid
                  AND "published_at" <= now()
                  AND ("expires_at" IS NULL OR "expires_at" > now())
                ORDER BY "key""#
        ),
        [namespace_id.into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter().map(map_row).collect()
}

/// 按 id 取配置。
pub async fn get(db: &DatabaseConnection, id: &str) -> Result<Option<ConfigRecord>, Error> {
    if uuid::Uuid::parse_str(id).is_err() {
        return Ok(None);
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(r#"SELECT {COLUMNS} FROM "xdsd"."configs" WHERE "id" = $1::uuid"#),
        [id.into()],
    );
    query_one(db, stmt).await
}

/// 按管理标识取配置。
pub async fn find(
    db: &DatabaseConnection,
    namespace_id: &str,
    key: &str,
) -> Result<Option<ConfigRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {COLUMNS} FROM "xdsd"."configs"
                WHERE "namespace_id" = $1::uuid AND "key" = $2::citext"#
        ),
        [namespace_id.into(), key.into()],
    );
    query_one(db, stmt).await
}

/// 按管理标识取**生效**配置：未到生效时刻或已过期的都当作不存在。
///
/// 使用侧（下发路径）走这条；管理面用 [`find`]，它不看窗口——看不见就没法续期。
pub async fn find_effective(
    db: &DatabaseConnection,
    namespace_id: &str,
    key: &str,
) -> Result<Option<ConfigRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {COLUMNS} FROM "xdsd"."configs"
                WHERE "namespace_id" = $1::uuid AND "key" = $2::citext
                  AND "published_at" <= now()
                  AND ("expires_at" IS NULL OR "expires_at" > now())"#
        ),
        [namespace_id.into(), key.into()],
    );
    query_one(db, stmt).await
}

/// 配置当前内容的版本号 = 最近一行版本历史里的空间版本。
///
/// 没有历史行（理论上不会发生：写入即写一行）返回 `None`，调用方按 0 处理。
pub async fn current_version(
    db: &DatabaseConnection,
    config_id: &str,
) -> Result<Option<i64>, Error> {
    if uuid::Uuid::parse_str(config_id).is_err() {
        return Ok(None);
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "version" FROM "xdsd"."config_versions"
            WHERE "config_id" = $1::uuid
         ORDER BY "version" DESC
            LIMIT 1"#,
        [config_id.into()],
    );
    let row = db.query_one_raw(stmt).await.map_err(Error::Db)?;
    match row {
        Some(row) => Ok(Some(row.try_get("", "version").map_err(Error::Db)?)),
        None => Ok(None),
    }
}

/// 列出空间内全部配置，按 key 排序。
pub async fn list(db: &DatabaseConnection, namespace_id: &str) -> Result<Vec<ConfigRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {COLUMNS} FROM "xdsd"."configs" WHERE "namespace_id" = $1::uuid ORDER BY "key""#
        ),
        [namespace_id.into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter().map(map_row).collect()
}

/// 删除配置。版本历史在同一事务内一并删除；配置不存在返回 [`Error::NotFound`]。
pub async fn delete(db: &DatabaseConnection, meta: &audit::Meta, id: &str) -> Result<(), Error> {
    let txn = db.begin().await?;
    // 先取整行：审计要留旧值
    let cur = txn
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!(r#"SELECT {COLUMNS} FROM "xdsd"."configs" WHERE "id" = $1::uuid"#),
            [id.into()],
        ))
        .await
        .map_err(Error::Db)?;
    let cur = match cur {
        Some(row) => map_row(&row)?,
        None => return Err(Error::NotFound),
    };
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."config_versions" WHERE "config_id" = $1::uuid"#,
        [id.into()],
    );
    txn.execute_raw(stmt).await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."configs" WHERE "id" = $1::uuid"#,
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
            action: audit::action::CONFIG_DELETE,
            resource_type: audit::resource::CONFIG,
            resource_key: cur.id.clone(),
            // 业务配置的审计留内容本身：包一层 JSON，YAML 原文不是合法 JSON
            old_value: Some(
                serde_json::json!({
                    "source": cur.source,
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

/// 更新内容：整体替换，`rev` +1（乐观锁）。写入即生效，同时写一行版本历史。
///
/// `expected_rev` 不匹配返回 [`Error::RevConflict`]（并发编辑冲突，调用方转 409）；
/// 配置不存在返回 [`Error::NotFound`]。
pub async fn update(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    config_id: &str,
    expected_rev: i64,
    source: &str,
) -> Result<ConfigRecord, Error> {
    // 改内容是改整份文档：根键变了就等于改名，key 跟着内容走
    let key = root_key(source)?;
    let txn = db.begin().await?;
    let cur = txn
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!(r#"SELECT {COLUMNS} FROM "xdsd"."configs" WHERE "id" = $1::uuid"#),
            [config_id.into()],
        ))
        .await
        .map_err(Error::Db)?;
    let cur = match cur {
        Some(row) => map_row(&row)?,
        None => return Err(Error::NotFound),
    };
    if cur.rev != expected_rev {
        return Err(Error::RevConflict);
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"UPDATE "xdsd"."configs"
                  SET "key" = $2::citext, "source" = $3, "rev" = "rev" + 1,
                      "updated_at" = now()
                WHERE "id" = $1::uuid AND "rev" = $4::bigint
            RETURNING {COLUMNS}"#
        ),
        [
            config_id.into(),
            key.clone().into(),
            source.into(),
            expected_rev.into(),
        ],
    );
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        // 并发下 rev 被别人推走了
        Ok(None) => return Err(Error::RevConflict),
        Err(err) if is_unique_violation(&err) => return Err(Error::DuplicateKey),
        Err(err) => return Err(Error::Db(err)),
    };

    // 组合配置按 key 引用 base。key 改了而引用不同步，那些组合会凭空少一段内容，
    // 且失败是静默的（合并时按缺失跳过）。这里跟着改，把「改名」做成原子操作。
    if !cur.key.eq_ignore_ascii_case(&key) {
        txn.query_all_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"UPDATE "xdsd"."combined_refs"
                  SET "member_key" = $1::citext
                WHERE "namespace_id" = $2::uuid AND "member_key" = $3::citext"#,
            [
                key.clone().into(),
                cur.namespace_id.clone().into(),
                cur.key.clone().into(),
            ],
        ))
        .await?;
    }
    let version = crate::next_version(&txn, &record.namespace_id, crate::now_us()).await?;
    insert_version(&txn, &record, &record.source, version, None).await?;
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(cur.namespace_id.clone()),
            action: audit::action::CONFIG_UPDATE,
            resource_type: audit::resource::CONFIG,
            resource_key: cur.id.clone(),
            old_value: Some(
                serde_json::json!({ "key": cur.key, "source": cur.source }).to_string(),
            ),
            new_value: Some(serde_json::json!({ "key": key, "source": source }).to_string()),
            xds_version: Some(version),
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 回滚：把某个历史版本的内容写回当前值。
///
/// **不是篡改历史**——旧版本行原样保留，这里覆盖 `source`（`rev` +1）并新增一条
/// 版本行（新版本号），行上记 `rolled_back_from` 指向来源版本。
pub async fn rollback(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    config_id: &str,
    target_version: i64,
) -> Result<ConfigRecord, Error> {
    let txn = db.begin().await?;
    let cur = txn
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!(r#"SELECT {COLUMNS} FROM "xdsd"."configs" WHERE "id" = $1::uuid"#),
            [config_id.into()],
        ))
        .await
        .map_err(Error::Db)?;
    let cur = match cur {
        Some(row) => map_row(&row)?,
        None => return Err(Error::NotFound),
    };
    let target = txn
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!(
                r#"SELECT {VERSION_COLUMNS} FROM "xdsd"."config_versions"
                    WHERE "config_id" = $1::uuid AND "version" = $2::bigint"#
            ),
            [config_id.into(), target_version.into()],
        ))
        .await
        .map_err(Error::Db)?;
    let target = target
        .map(|row| map_version_row(&row))
        .transpose()?
        .ok_or(Error::NotFound)?;

    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"UPDATE "xdsd"."configs"
                  SET "source" = $2, "rev" = "rev" + 1, "updated_at" = now()
                WHERE "id" = $1::uuid
            RETURNING {COLUMNS}"#
        ),
        [config_id.into(), target.source.clone().into()],
    );
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        Ok(None) => return Err(Error::NotFound),
        Err(err) => return Err(Error::Db(err)),
    };
    let version = crate::next_version(&txn, &record.namespace_id, crate::now_us()).await?;
    insert_version(&txn, &record, &target.source, version, Some(target_version)).await?;
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(cur.namespace_id.clone()),
            action: audit::action::CONFIG_ROLLBACK,
            resource_type: audit::resource::CONFIG,
            resource_key: cur.id.clone(),
            old_value: Some(serde_json::json!({ "source": cur.source }).to_string()),
            new_value: Some(serde_json::json!({ "source": target.source }).to_string()),
            xds_version: Some(version),
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 列出配置的版本历史，新版本在前。
pub async fn list_versions(
    db: &DatabaseConnection,
    config_id: &str,
) -> Result<Vec<VersionRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {VERSION_COLUMNS} FROM "xdsd"."config_versions"
                WHERE "config_id" = $1::uuid ORDER BY "version" DESC"#
        ),
        [config_id.into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter().map(map_version_row).collect()
}

/// 取某一版本；不存在返回 `None`。
pub async fn get_version(
    db: &DatabaseConnection,
    config_id: &str,
    version: i64,
) -> Result<Option<VersionRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {VERSION_COLUMNS} FROM "xdsd"."config_versions"
                WHERE "config_id" = $1::uuid AND "version" = $2::bigint"#
        ),
        [config_id.into(), version.into()],
    );
    let row = db.query_one_raw(stmt).await.map_err(Error::Db)?;
    match row {
        Some(row) => Ok(Some(map_version_row(&row)?)),
        None => Ok(None),
    }
}

async fn query_one(
    db: &DatabaseConnection,
    stmt: Statement,
) -> Result<Option<ConfigRecord>, Error> {
    match db.query_one_raw(stmt).await.map_err(Error::Db)? {
        Some(row) => Ok(Some(map_row(&row)?)),
        None => Ok(None),
    }
}

fn map_row(row: &QueryResult) -> Result<ConfigRecord, Error> {
    Ok(ConfigRecord {
        id: row.try_get("", "id").map_err(Error::Db)?,
        namespace_id: row.try_get("", "namespace_id").map_err(Error::Db)?,
        key: row.try_get("", "key").map_err(Error::Db)?,
        source: row.try_get("", "source").map_err(Error::Db)?,
        rev: row.try_get("", "rev").map_err(Error::Db)?,
        published_at: row.try_get("", "published_at").map_err(Error::Db)?,
        pending: row.try_get("", "pending").map_err(Error::Db)?,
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
        config_id: row.try_get("", "config_id").map_err(Error::Db)?,
        version: row.try_get("", "version").map_err(Error::Db)?,
        rolled_back_from: row.try_get("", "rolled_back_from").map_err(Error::Db)?,
        source: row.try_get("", "source").map_err(Error::Db)?,
        created_at: row.try_get("", "created_at").map_err(Error::Db)?,
    })
}

/// PostgreSQL 唯一约束冲突（SQLSTATE 23505）。`sea-orm` 把驱动错误包在不同变体里，
/// 只能按错误文本判断。
pub(crate) fn is_unique_violation(err: &DbErr) -> bool {
    let text = err.to_string();
    text.contains("23505") || text.contains("duplicate key value")
}

/// PostgreSQL 外键约束冲突（SQLSTATE 23503）。
pub(crate) fn is_fk_violation(err: &DbErr) -> bool {
    let text = err.to_string();
    text.contains("23503") || text.contains("violates foreign key constraint")
}
