//! 密文的持久化：AEAD 加密落库，写入后任何接口都不回明文。
//!
//! 与业务配置分表（`secrets`），不设版本历史：审计记录写入事件（key、rev、
//! 谁写的），但**绝不记值**。明文只在两处短暂存在——调用方传入的待加密值、
//! 解密后的返回值——不落盘、不进日志。
//!
//! 加密密钥存 `settings`（键 [`MASTER_KEY_SETTINGS_KEY`]，JSON 对象
//! `{key, origin, confirmed}`），**每次加解密前都从库里现取**：无进程内缓存，
//! 密钥换掉下一笔操作立即生效，多副本也不存在缓存不一致。
//!
//! - `origin`：`system_generated`（系统随机生成）或 `user_provided`（由人员指定）。
//! - `confirmed`：初始写入时恒为 true；保留这一位是为了让值形态稳定，也留出「先落库、
//!   后确认」的余地。

use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbBackend, DbErr, QueryResult, Statement, TransactionTrait,
};
use std::fmt;
use xdsd_core::ident;

use crate::audit;
use crate::crypto::SecretKey;
use crate::settings;

/// 密文加密主密钥在 `settings` 表里的键。值是 JSON 对象 `{key, origin, confirmed}`。
pub const MASTER_KEY_SETTINGS_KEY: &str = settings::SECRETS_MASTER_KEY;

/// 密文明文上限（64 KiB）。与业务配置内容同口径，超限在写入前拒绝。
pub const MAX_VALUE_BYTES: usize = 64 * 1024;

const COLUMNS: &str = r#""id"::text AS "id", "namespace_id"::text AS "namespace_id",
       "key", "rev", "key_id",
       to_char("created_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "created_at",
       to_char("updated_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "updated_at""#;

/// 一条密文记录（**只有元数据**，值以密文形态存在于库中，永不回传）。
#[derive(Debug, Clone, PartialEq)]
pub struct SecretRecord {
    pub id: String,
    pub namespace_id: String,
    /// 管理标识，`(namespace_id, key)` 唯一，字符集 `[A-Za-z0-9._-]{1,64}`。
    pub key: String,
    /// 内容修订号，编辑接口用它做乐观锁。
    pub rev: i64,
    /// 当前密文所用密钥的版本标识。
    pub key_id: String,
    /// UTC RFC3339。
    pub created_at: String,
    /// UTC RFC3339。
    pub updated_at: String,
}

/// 密文存储操作失败。
#[derive(Debug)]
pub enum Error {
    Db(DbErr),
    NotFound,
    /// 空间不存在（外键约束失败）。
    NamespaceNotFound,
    /// `(namespace_id, key)` 已被占用。
    DuplicateKey,
    /// key 不合规。
    InvalidKey,
    /// 明文超过 [`MAX_VALUE_BYTES`]。
    ValueTooLarge,
    /// 修订号不匹配（并发编辑冲突）。
    RevConflict,
    /// 加解密失败（密钥缺失/不匹配）。
    Crypto(anyhow::Error),
    /// 主密钥状态不允许该操作（如确认用户导入的密钥、导入相同密钥）。
    MasterKeyState(&'static str),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(err) => write!(f, "数据库错误: {err}"),
            Self::NotFound => write!(f, "密文不存在"),
            Self::NamespaceNotFound => write!(f, "空间不存在"),
            Self::DuplicateKey => write!(f, "同 key 的密文已存在"),
            Self::InvalidKey => write!(f, "密文 key 不合规"),
            Self::ValueTooLarge => write!(f, "密文超过 64KB 上限"),
            Self::RevConflict => write!(f, "修订号不匹配，内容已被他人修改"),
            Self::Crypto(err) => write!(f, "加解密失败: {err}"),
            Self::MasterKeyState(msg) => write!(f, "主密钥状态不允许该操作: {msg}"),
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

impl From<settings::Error> for Error {
    fn from(err: settings::Error) -> Self {
        match err {
            settings::Error::Db(db_err) => Self::Db(db_err),
        }
    }
}

fn check_value_size(value: &str) -> Result<(), Error> {
    if value.len() > MAX_VALUE_BYTES {
        return Err(Error::ValueTooLarge);
    }
    Ok(())
}

/// 从 `settings` 现取加密主密钥。每次加解密都走这里——无缓存，
/// 密钥更新后下一笔操作立即生效。
pub(crate) async fn master_key(db: &impl sea_orm::ConnectionTrait) -> Result<SecretKey, Error> {
    let key_hex = master_key_hex(db).await?;
    SecretKey::parse(&key_hex).map_err(Error::Crypto)
}

/// 主密钥状态（不含原始密钥材料；`key_id` 是可公开的派生标识）。
#[derive(Debug, Clone, PartialEq)]
pub struct MasterKeyStatus {
    /// 来源：`system_generated`（系统生成）或 `user_provided`（手动指定）。
    pub origin: String,
    /// 是否已确认使用。
    pub confirmed: bool,
    /// 当前密钥的派生标识（sha256 前 8 hex）。
    pub key_id: String,
}

/// 读主密钥状态。`settings` 里的值是 JSON 对象 `{key, origin, confirmed}`。
pub async fn master_key_info(db: &impl sea_orm::ConnectionTrait) -> Result<MasterKeyStatus, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "value" ->> 'key' AS "key_hex",
                  "value" ->> 'origin' AS "origin",
                  ("value" ->> 'confirmed')::boolean AS "confirmed"
             FROM "xdsd"."settings" WHERE "key" = $1"#,
        [MASTER_KEY_SETTINGS_KEY.into()],
    );
    let Some(row) = db.query_one_raw(stmt).await.map_err(Error::Db)? else {
        return Err(Error::Crypto(anyhow::anyhow!(
            "密文加密主密钥未初始化（settings.{MASTER_KEY_SETTINGS_KEY} 不存在）：迁移未跑或被清掉"
        )));
    };
    let key_hex: Option<String> = row.try_get("", "key_hex").map_err(Error::Db)?;
    let Some(key_hex) = key_hex else {
        return Err(Error::Crypto(anyhow::anyhow!(
            "主密钥记录缺 `key` 字段：settings 值不是约定形态（{{key, origin, confirmed}}）"
        )));
    };
    // 迁移种的数据 origin/confirmed 恒在；防御式缺省，坏值按系统生成处理
    let origin: Option<String> = row.try_get("", "origin").map_err(Error::Db)?;
    let confirmed: Option<bool> = row.try_get("", "confirmed").map_err(Error::Db)?;
    let key = SecretKey::parse(&key_hex).map_err(Error::Crypto)?;
    Ok(MasterKeyStatus {
        origin: origin.unwrap_or_else(|| settings::MASTER_KEY_ORIGIN_SYSTEM.to_string()),
        confirmed: confirmed.unwrap_or(false),
        key_id: key.key_id().to_string(),
    })
}

/// 测试支撑：读主密钥明文（只在测试里用，绝不进生产代码路径）。
#[doc(hidden)]
pub async fn test_master_key_value(db: &impl sea_orm::ConnectionTrait) -> Result<String, Error> {
    master_key_hex(db).await
}

/// 测试支撑：读取主密钥整条设置值，供测试结束时还原。
#[doc(hidden)]
pub async fn test_snapshot_master_key(db: &impl sea_orm::ConnectionTrait) -> Result<String, Error> {
    let row = db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"SELECT "value"::text AS "value"
                 FROM "xdsd"."settings" WHERE "key" = $1"#,
            [MASTER_KEY_SETTINGS_KEY.into()],
        ))
        .await
        .map_err(Error::Db)?
        .ok_or_else(|| Error::Crypto(anyhow::anyhow!("主密钥设置记录不存在")))?;
    row.try_get("", "value").map_err(Error::Db)
}

/// 测试支撑：还原主密钥整条设置值。
#[doc(hidden)]
pub async fn test_restore_master_key(
    db: &impl sea_orm::ConnectionTrait,
    snapshot: &str,
) -> Result<(), Error> {
    let result = db
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"UPDATE "xdsd"."settings"
                  SET "value" = $2::jsonb, "updated_at" = now()
                WHERE "key" = $1"#,
            [MASTER_KEY_SETTINGS_KEY.into(), snapshot.into()],
        ))
        .await
        .map_err(Error::Db)?;
    if result.rows_affected() != 1 {
        return Err(Error::Crypto(anyhow::anyhow!("主密钥设置记录应恰好一行")));
    }
    Ok(())
}

/// 建密文。值用 `settings` 里的主密钥加密落库；审计只记元数据，不记值。
pub async fn create(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    namespace_id: &str,
    key: &str,
    value: &str,
) -> Result<SecretRecord, Error> {
    check_value_size(value)?;
    if !ident::valid(key) {
        return Err(Error::InvalidKey);
    }
    let master = master_key(db).await?;
    let key_id = master.key_id().to_string();
    let blob = master.encrypt(value.as_bytes());
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"INSERT INTO "xdsd"."secrets"
                   ("namespace_id", "key", "value_enc", "key_id")
               VALUES ($1::uuid, $2, $3::bytea, $4)
               RETURNING {COLUMNS}"#
        ),
        [namespace_id.into(), key.into(), blob.into(), key_id.into()],
    );
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        Ok(None) => return Err(Error::Db(DbErr::RecordNotInserted)),
        Err(err) if crate::config::is_unique_violation(&err) => return Err(Error::DuplicateKey),
        Err(err) if crate::config::is_fk_violation(&err) => return Err(Error::NamespaceNotFound),
        Err(err) => return Err(Error::Db(err)),
    };
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(namespace_id.to_string()),
            action: audit::action::SECRET_CREATE,
            resource_type: audit::resource::SECRET,
            resource_key: record.id.clone(),
            // 值绝不进审计：只记元数据
            old_value: None,
            new_value: Some(
                serde_json::json!({ "key": record.key, "rev": record.rev }).to_string(),
            ),
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 更新值：整体替换，`rev` +1（乐观锁），并用 `settings` 里的主密钥重新加密。
pub async fn update(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    id: &str,
    expected_rev: i64,
    key: &str,
    value: Option<&str>,
) -> Result<SecretRecord, Error> {
    if !ident::valid(key) {
        return Err(Error::InvalidKey);
    }
    // 只有真的要换值时才加密；`None` = 只改名，密文原样保留
    let sealed = match value {
        Some(plain) => {
            check_value_size(plain)?;
            let master = master_key(db).await?;
            Some((
                master.encrypt(plain.as_bytes()),
                master.key_id().to_string(),
            ))
        }
        None => None,
    };
    let txn = db.begin().await?;
    let cur = txn
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!(r#"SELECT {COLUMNS} FROM "xdsd"."secrets" WHERE "id" = $1::uuid"#),
            [id.into()],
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
    let stmt = match &sealed {
        Some((blob, key_id)) => Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!(
                r#"UPDATE "xdsd"."secrets"
                      SET "key" = $2::citext, "value_enc" = $3::bytea, "key_id" = $4,
                          "rev" = "rev" + 1, "updated_at" = now()
                    WHERE "id" = $1::uuid AND "rev" = $5::bigint
                RETURNING {COLUMNS}"#
            ),
            [
                id.into(),
                key.into(),
                blob.clone().into(),
                key_id.clone().into(),
                expected_rev.into(),
            ],
        ),
        // 只改名：不碰 value_enc / key_id
        None => Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!(
                r#"UPDATE "xdsd"."secrets"
                      SET "key" = $2::citext, "rev" = "rev" + 1, "updated_at" = now()
                    WHERE "id" = $1::uuid AND "rev" = $3::bigint
                RETURNING {COLUMNS}"#
            ),
            [id.into(), key.into(), expected_rev.into()],
        ),
    };
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        // 并发下 rev 被别人推走了
        Ok(None) => return Err(Error::RevConflict),
        Err(err) if crate::config::is_unique_violation(&err) => return Err(Error::DuplicateKey),
        Err(err) => return Err(Error::Db(err)),
    };
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(cur.namespace_id.clone()),
            action: audit::action::SECRET_UPDATE,
            resource_type: audit::resource::SECRET,
            resource_key: cur.id.clone(),
            // 值绝不进审计：只记元数据（key_id 变更顺带留痕，便于核对轮换）
            old_value: Some(
                serde_json::json!({ "key": cur.key, "rev": cur.rev, "key_id": cur.key_id })
                    .to_string(),
            ),
            new_value: Some(
                serde_json::json!({ "key": record.key, "rev": record.rev, "key_id": record.key_id })
                    .to_string(),
            ),
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(record)
}

/// 删除密文。删除后引用它的配置在解析时按缺失处理（走默认值/空串）。
pub async fn delete(db: &DatabaseConnection, meta: &audit::Meta, id: &str) -> Result<(), Error> {
    let txn = db.begin().await?;
    let cur = txn
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            format!(r#"SELECT {COLUMNS} FROM "xdsd"."secrets" WHERE "id" = $1::uuid"#),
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
        r#"DELETE FROM "xdsd"."secrets" WHERE "id" = $1::uuid"#,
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
            action: audit::action::SECRET_DELETE,
            resource_type: audit::resource::SECRET,
            resource_key: cur.id.clone(),
            // 值绝不进审计：只记元数据
            old_value: Some(serde_json::json!({ "key": cur.key }).to_string()),
            new_value: None,
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(())
}

/// 列出空间内全部密文（仅元数据），按 key 排序。
pub async fn list(db: &DatabaseConnection, namespace_id: &str) -> Result<Vec<SecretRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {COLUMNS} FROM "xdsd"."secrets" WHERE "namespace_id" = $1::uuid ORDER BY "key""#
        ),
        [namespace_id.into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter().map(map_row).collect()
}

/// 按 id 取记录（仅元数据）。
pub async fn get(db: &DatabaseConnection, id: &str) -> Result<Option<SecretRecord>, Error> {
    if uuid::Uuid::parse_str(id).is_err() {
        return Ok(None);
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(r#"SELECT {COLUMNS} FROM "xdsd"."secrets" WHERE "id" = $1::uuid"#),
        [id.into()],
    );
    match db.query_one_raw(stmt).await.map_err(Error::Db)? {
        Some(row) => Ok(Some(map_row(&row)?)),
        None => Ok(None),
    }
}

/// 按管理标识取记录（仅元数据）。
pub async fn find(
    db: &DatabaseConnection,
    namespace_id: &str,
    key: &str,
) -> Result<Option<SecretRecord>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {COLUMNS} FROM "xdsd"."secrets"
                WHERE "namespace_id" = $1::uuid AND "key" = $2::citext"#
        ),
        [namespace_id.into(), key.into()],
    );
    match db.query_one_raw(stmt).await.map_err(Error::Db)? {
        Some(row) => Ok(Some(map_row(&row)?)),
        None => Ok(None),
    }
}

/// 解密某条密文（按 id）。供配置解析等使用侧取值；任何列表/查询接口不提供它。
pub async fn decrypt(db: &DatabaseConnection, id: &str) -> Result<String, Error> {
    if uuid::Uuid::parse_str(id).is_err() {
        return Err(Error::NotFound);
    }
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "key_id", "value_enc" FROM "xdsd"."secrets" WHERE "id" = $1::uuid"#,
        [id.into()],
    );
    load_and_decrypt(db, stmt).await
}

/// 解密某条密文（按 `(namespace_id, key)`）。供配置解析按引用名取值。
pub async fn decrypt_by_key(
    db: &DatabaseConnection,
    namespace_id: &str,
    key: &str,
) -> Result<Option<String>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "key_id", "value_enc" FROM "xdsd"."secrets"
            WHERE "namespace_id" = $1::uuid AND "key" = $2::citext"#,
        [namespace_id.into(), key.into()],
    );
    // key 不存在与解密失败要分开：前者是「引用缺失」，后者是基础设施问题
    let row = db.query_one_raw(stmt).await.map_err(Error::Db)?;
    match row {
        None => Ok(None),
        Some(row) => {
            let key_id: String = row.try_get("", "key_id").map_err(Error::Db)?;
            let blob: Vec<u8> = row.try_get("", "value_enc").map_err(Error::Db)?;
            let plain = decrypt_blob(db, &key_id, &blob).await?;
            String::from_utf8(plain)
                .map(Some)
                .map_err(|err| Error::Crypto(anyhow::anyhow!("明文不是 UTF-8: {err}")))
        }
    }
}

async fn load_and_decrypt(db: &DatabaseConnection, stmt: Statement) -> Result<String, Error> {
    let row = db.query_one_raw(stmt).await.map_err(Error::Db)?;
    let Some(row) = row else {
        return Err(Error::NotFound);
    };
    let key_id: String = row.try_get("", "key_id").map_err(Error::Db)?;
    let blob: Vec<u8> = row.try_get("", "value_enc").map_err(Error::Db)?;
    let plain = decrypt_blob(db, &key_id, &blob).await?;
    String::from_utf8(plain).map_err(|err| Error::Crypto(anyhow::anyhow!("明文不是 UTF-8: {err}")))
}

/// 现取主密钥并解密一段密文。行上的 `key_id` 与当前密钥派生值不一致 =
/// 数据不是当前密钥加密的（密钥被换过而存量未重加密），fail closed。
async fn decrypt_blob(
    db: &DatabaseConnection,
    key_id: &str,
    blob: &[u8],
) -> Result<Vec<u8>, Error> {
    let master = master_key(db).await?;
    if master.key_id() != key_id {
        return Err(Error::Crypto(anyhow::anyhow!(
            "密文密钥版本 {key_id} 与当前密钥（{}）不匹配：密钥已变更而存量未重加密",
            master.key_id()
        )));
    }
    master.decrypt(blob).map_err(Error::Crypto)
}

/// 校验 `settings` 里的加密主密钥存在且可解析，返回派生标识。启动检查用：
/// 密钥缺失或非法 = 密文功能整体不可用，调用方应拒绝启动。
pub async fn verify_master_key(db: &DatabaseConnection) -> Result<String, Error> {
    let key = master_key(db).await?;
    Ok(key.key_id().to_string())
}

/// 换掉主密钥：写入新密钥，并在同一事务内把存量密文全部重加密——新钥落库而
/// 旧密文没跟上的话，那些记录永久解不开（`key_id` 校验会 fail closed）。
/// 任何一条解不开都整体回滚。
///
/// 密钥格式：64 位 hex 或 base64（解码后 32 字节）。与当前密钥相同则拒绝。
/// 写进来的密钥一律记为 `user_provided`：`system_generated` 只由迁移产生。
pub async fn import_master_key(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    key: &str,
) -> Result<MasterKeyStatus, Error> {
    let new_key = SecretKey::parse(key).map_err(Error::Crypto)?;
    let txn = db.begin().await?;

    // 锁住主密钥这条设置项：并发确认/导入串行
    txn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT pg_advisory_xact_lock(hashtext('secrets.master_key'))"#,
        [],
    ))
    .await?;

    let current = master_key_info(&txn).await?;
    if current.key_id == new_key.key_id() {
        return Err(Error::MasterKeyState("新密钥与当前密钥相同"));
    }

    // 存量重加密：全部用旧钥解、新钥重加密；一条失败整体回滚
    let rows = txn
        .query_all_raw(Statement::from_string(
            DbBackend::Postgres,
            r#"SELECT "id"::text AS "id", "key_id", "value_enc" FROM "xdsd"."secrets""#,
        ))
        .await?;
    let old_key = SecretKey::parse(&master_key_hex(&txn).await?).map_err(Error::Crypto)?;
    let mut reencrypted = 0i64;
    for row in &rows {
        let id: String = row.try_get("", "id").map_err(Error::Db)?;
        let blob: Vec<u8> = row.try_get("", "value_enc").map_err(Error::Db)?;
        let plain = old_key.decrypt(&blob).map_err(Error::Crypto)?;
        let new_blob = new_key.encrypt(&plain);
        txn.execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"UPDATE "xdsd"."secrets"
                  SET "value_enc" = $2::bytea, "key_id" = $3
                WHERE "id" = $1::uuid"#,
            [id.into(), new_blob.into(), new_key.key_id().into()],
        ))
        .await?;
        reencrypted += 1;
    }

    // 两步验证种子用的是同一把主密钥：漏掉这一步，换钥之后所有人的验证码都会失效，
    // 而症状（「码一直不对」）离原因（换过一次密钥）非常远。
    let totp_rows = txn
        .query_all_raw(Statement::from_string(
            DbBackend::Postgres,
            r#"SELECT "user_id"::text AS "user_id", "secret" FROM "xdsd"."user_totp""#,
        ))
        .await?;
    for row in &totp_rows {
        let user_id: String = row.try_get("", "user_id").map_err(Error::Db)?;
        let blob: Vec<u8> = row.try_get("", "secret").map_err(Error::Db)?;
        let plain = old_key.decrypt(&blob).map_err(Error::Crypto)?;
        let new_blob = new_key.encrypt(&plain);
        txn.execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"UPDATE "xdsd"."user_totp"
                  SET "secret" = $2::bytea, "secret_key_id" = $3
                WHERE "user_id" = $1::uuid"#,
            [user_id.into(), new_blob.into(), new_key.key_id().into()],
        ))
        .await?;
        reencrypted += 1;
    }

    // 值形态保持 `{key, origin, confirmed}`：对象是这一项的存储事实，不因为
    // 设置接口把它当标量就改掉
    txn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."settings" ("key", "value")
           VALUES ($1, jsonb_build_object(
                      'key', $2::text,
                      'origin', 'user_provided',
                      'confirmed', true))
           ON CONFLICT ("key") DO UPDATE
              SET "value" = EXCLUDED."value", "updated_at" = now()"#,
        [
            MASTER_KEY_SETTINGS_KEY.into(),
            key.trim().to_string().into(),
        ],
    ))
    .await?;
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: None,
            action: audit::action::SECRET_KEY_IMPORT,
            resource_type: audit::resource::SECRET,
            resource_key: MASTER_KEY_SETTINGS_KEY.to_string(),
            old_value: Some(
                serde_json::json!({
                    "origin": current.origin,
                    "key_id": current.key_id,
                })
                .to_string(),
            ),
            new_value: Some(
                serde_json::json!({
                    "origin": settings::MASTER_KEY_ORIGIN_USER,
                    "key_id": new_key.key_id(),
                    "reencrypted": reencrypted,
                })
                .to_string(),
            ),
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(MasterKeyStatus {
        origin: settings::MASTER_KEY_ORIGIN_USER.to_string(),
        confirmed: true,
        key_id: new_key.key_id().to_string(),
    })
}

/// 取主密钥的原始字符串（仅内部换钥用；不进日志、不进审计）。
async fn master_key_hex(txn: &impl sea_orm::ConnectionTrait) -> Result<String, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "value" ->> 'key' AS "key_hex" FROM "xdsd"."settings" WHERE "key" = $1"#,
        [MASTER_KEY_SETTINGS_KEY.into()],
    );
    let Some(row) = txn.query_one_raw(stmt).await.map_err(Error::Db)? else {
        return Err(Error::Crypto(anyhow::anyhow!(
            "密文加密主密钥未初始化：迁移未跑或被清掉"
        )));
    };
    row.try_get::<Option<String>>("", "key_hex")
        .map_err(Error::Db)?
        .ok_or_else(|| Error::Crypto(anyhow::anyhow!("主密钥记录缺 `key` 字段")))
}

fn map_row(row: &QueryResult) -> Result<SecretRecord, Error> {
    Ok(SecretRecord {
        id: row.try_get("", "id").map_err(Error::Db)?,
        namespace_id: row.try_get("", "namespace_id").map_err(Error::Db)?,
        key: row.try_get("", "key").map_err(Error::Db)?,
        rev: row.try_get("", "rev").map_err(Error::Db)?,
        key_id: row.try_get("", "key_id").map_err(Error::Db)?,
        created_at: row.try_get("", "created_at").map_err(Error::Db)?,
        updated_at: row.try_get("", "updated_at").map_err(Error::Db)?,
    })
}
