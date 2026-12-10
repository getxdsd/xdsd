//! 数据面凭证：代理与 SDK 连 xDS 端口时出示的令牌。
//!
//! 令牌**绑定空间**，不绑单个代理——1.0 不做单代理吊销粒度。作用是两件事：
//! 拦住「知道空间 id 就能拉走全量拓扑」的匿名读，以及拦住「往任意空间注册假
//! 实例把流量导走」的匿名写。
//!
//! 三条口径：
//! - **只存哈希**：`sha256(明文)`，明文只在签发那一刻返回一次，任何列表接口
//!   都不回显（与 `sessions` 同口径）。
//! - **吊销即时生效**：有效与否全靠服务端查表判定，令牌自身不携带有效期。
//! - **过期时间可选**：`None` = 长期有效，靠吊销退役。
//!
//! 鉴权是每次 RPC 一次索引查询（`token_hash` 上有唯一索引）。心跳频率高，
//! 所以 `last_used_at` 只在距上次记录超过 [`LAST_USED_REFRESH_SECS`] 时才写，
//! 避免每 10 秒一次的心跳把这张表打成写热点。
//!
//! **不做使用流水**：令牌是空间级凭据，一个空间下多个代理共用，记「对端 IP」
//! 只会被最后一次调用覆盖，回答不了「哪些机器用过」；而按次记行是千万行/天的
//! 量级。真需要追溯时，代理侧与入口网关的日志更权威。

use sea_orm::sea_query::ArrayType;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DbBackend, DbErr, Statement, TransactionTrait, Value,
};
use sha2::{Digest, Sha256};
use std::fmt;

use crate::audit;
use crate::auth::Token;

/// `last_used_at` 的最小刷新间隔。鉴权本身照常每次查表，只是不每次都写。
const LAST_USED_REFRESH_SECS: i64 = 60;

/// 数据面凭证操作失败。
#[derive(Debug)]
pub enum Error {
    Db(DbErr),
    /// 令牌不存在、已吊销或已过期。对外一律「未认证」，不区分原因。
    NotFound,
    /// 同空间下已有同名令牌。
    DuplicateName,
    /// `name` 不合规（`[A-Za-z0-9._-]{1,64}`）。
    InvalidName,
    /// 过期时间无法解析或不在将来。
    InvalidExpiry,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(err) => write!(f, "数据库错误: {err}"),
            Self::NotFound => write!(f, "凭证不存在、已吊销或已过期"),
            Self::DuplicateName => write!(f, "同空间下已有同名凭证"),
            Self::InvalidName => write!(f, "凭证名不合规（[A-Za-z0-9._-]{{1,64}}）"),
            Self::InvalidExpiry => write!(f, "过期时间必须晚于当前时刻"),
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

/// 一条数据面凭证（不含明文）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub id: String,
    pub namespace_id: String,
    /// 人给的标识，同空间唯一。
    pub name: String,
    /// 明文前 8 位十六进制，供列表辨识。
    pub hint: String,
    pub created_by: String,
    /// UTC RFC3339
    pub created_at: String,
    /// UTC RFC3339；从未用过为 `None`。
    pub last_used_at: Option<String>,
    /// UTC RFC3339；`None` = 长期有效。
    pub expires_at: Option<String>,
    /// UTC RFC3339；`None` = 未吊销。
    pub revoked_at: Option<String>,
}

/// 一枚即将过期的数据面令牌。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Expiring {
    pub id: String,
    pub namespace_id: String,
    pub namespace_name: String,
    pub name: String,
    pub expires_at: String,
}

impl Record {
    /// 当前是否可用：未吊销、未过期。
    pub fn usable(&self, now_rfc3339: &str) -> bool {
        self.revoked_at.is_none()
            && self
                .expires_at
                .as_deref()
                .is_none_or(|expires| expires > now_rfc3339)
    }
}

/// 签发结果：记录 + 明文（明文只此一次）。
#[derive(Debug)]
pub struct Issued {
    pub record: Record,
    /// 明文令牌，只在签发响应里出现，不落库、不进日志。
    pub token: Token,
}

/// 校验通过后的身份：一枚令牌 + 它绑定的空间。
#[derive(Debug, Clone)]
pub struct Scope {
    pub token_id: String,
    pub namespace_id: String,
    pub name: String,
}

const COLUMNS: &str = r#""id"::text AS "id", "namespace_id"::text AS "namespace_id",
       "name", "token_hint", "created_by",
       to_char("created_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "created_at",
       to_char("last_used_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "last_used_at",
       to_char("expires_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "expires_at",
       to_char("revoked_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "revoked_at""#;

fn map_row(row: &sea_orm::QueryResult) -> Result<Record, Error> {
    Ok(Record {
        id: row.try_get("", "id").map_err(Error::Db)?,
        namespace_id: row.try_get("", "namespace_id").map_err(Error::Db)?,
        name: row.try_get("", "name").map_err(Error::Db)?,
        hint: row.try_get("", "token_hint").map_err(Error::Db)?,
        created_by: row.try_get("", "created_by").map_err(Error::Db)?,
        created_at: row.try_get("", "created_at").map_err(Error::Db)?,
        last_used_at: row.try_get("", "last_used_at").map_err(Error::Db)?,
        expires_at: row.try_get("", "expires_at").map_err(Error::Db)?,
        revoked_at: row.try_get("", "revoked_at").map_err(Error::Db)?,
    })
}

fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

/// 生成明文：32 字节 CSPRNG 的十六进制表示，与 `sessions` 的令牌同格式。
fn new_token() -> Token {
    let mut bytes = [0u8; 32];
    getrandom::fill(&mut bytes).expect("系统随机源不可用");
    let mut hex = String::with_capacity(64);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    Token::parse(&hex).expect("64 位十六进制必然合法")
}

fn hash_of(token: &Token) -> Vec<u8> {
    Sha256::digest(token.expose().as_bytes()).to_vec()
}

/// 签发一枚凭证。明文只出现在返回值里。
pub async fn issue(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    namespace_id: &str,
    name: &str,
    expires_at: Option<&str>,
) -> Result<Issued, Error> {
    if !valid_name(name) {
        return Err(Error::InvalidName);
    }
    let token = new_token();
    let hint = token.expose()[..8].to_string();
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"INSERT INTO "xdsd"."proxy_tokens"
                   ("namespace_id", "name", "created_by", "token_hash", "token_hint", "expires_at")
               VALUES ($1::uuid, $2::citext, $3::citext, $4, $5, $6::timestamptz)
               RETURNING {COLUMNS}"#
        ),
        [
            namespace_id.into(),
            name.into(),
            meta.actor.clone().into(),
            hash_of(&token).into(),
            hint.into(),
            expires_at.map(str::to_string).into(),
        ],
    );
    let record = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => map_row(&row)?,
        Ok(None) => return Err(Error::Db(DbErr::RecordNotInserted)),
        Err(err) if is_unique_violation(&err) => return Err(Error::DuplicateName),
        // 过期时间在库侧判定：调用方传什么字符串都行，库不认就是坏输入
        Err(err) if is_check_or_range_violation(&err) => return Err(Error::InvalidExpiry),
        Err(err) => return Err(Error::Db(err)),
    };
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(namespace_id.to_string()),
            action: audit::action::TOKEN_ISSUE,
            resource_type: audit::resource::TOKEN,
            resource_key: record.id.clone(),
            old_value: None,
            // 只记元数据：明文与哈希都不进审计
            new_value: Some(
                serde_json::json!({
                    "name": record.name,
                    "hint": record.hint,
                    "expiresAt": record.expires_at,
                })
                .to_string(),
            ),
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(Issued { record, token })
}

/// 列出某空间签发的全部凭证（含已吊销与已过期的，靠字段区分）。
pub async fn list(db: &DatabaseConnection, namespace_id: &str) -> Result<Vec<Record>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT {COLUMNS} FROM "xdsd"."proxy_tokens"
                WHERE "namespace_id" = $1::uuid
             ORDER BY "created_at" DESC, "name""#
        ),
        [namespace_id.into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter().map(map_row).collect()
}

/// 列出未来 30 天内到期、仍有效且未吊销的令牌。
pub async fn expiring(
    db: &DatabaseConnection,
    namespace_ids: &[String],
    limit: u64,
) -> Result<Vec<Expiring>, Error> {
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
        r#"SELECT p."id"::text AS "id",
                  p."namespace_id"::text AS "namespace_id",
                  n."name" AS "namespace_name",
                  p."name",
                  to_char(p."expires_at" AT TIME ZONE 'UTC',
                          'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "expires_at"
             FROM "xdsd"."proxy_tokens" p
             JOIN "xdsd"."namespaces" n ON n."id" = p."namespace_id"
            WHERE p."namespace_id" = ANY($1::uuid[])
              AND p."revoked_at" IS NULL
              AND p."expires_at" > now()
              AND p."expires_at" <= now() + interval '30 days'
            ORDER BY p."expires_at", p."id"
            LIMIT $2"#,
        [ids, (limit.min(100) as i64).into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    rows.iter()
        .map(|row| {
            Ok(Expiring {
                id: row.try_get("", "id").map_err(Error::Db)?,
                namespace_id: row.try_get("", "namespace_id").map_err(Error::Db)?,
                namespace_name: row.try_get("", "namespace_name").map_err(Error::Db)?,
                name: row.try_get("", "name").map_err(Error::Db)?,
                expires_at: row.try_get("", "expires_at").map_err(Error::Db)?,
            })
        })
        .collect()
}

/// 吊销一枚凭证。已经吊销过返回 `Ok(false)`（幂等），不存在返回 `NotFound`。
pub async fn revoke(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    namespace_id: &str,
    id: &str,
) -> Result<bool, Error> {
    if uuid::Uuid::parse_str(id).is_err() {
        return Err(Error::NotFound);
    }
    let txn = db.begin().await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"UPDATE "xdsd"."proxy_tokens"
                  SET "revoked_at" = now()
                WHERE "id" = $1::uuid AND "namespace_id" = $2::uuid
                  AND "revoked_at" IS NULL
            RETURNING {COLUMNS}"#
        ),
        [id.into(), namespace_id.into()],
    );
    let revoked = match txn.query_one_raw(stmt).await {
        Ok(Some(row)) => Some(map_row(&row)?),
        Ok(None) => None,
        Err(err) => return Err(Error::Db(err)),
    };

    let Some(record) = revoked else {
        // 区分「已经吊销」与「压根不存在」：前者幂等成功，后者 404
        let exists = txn
            .query_one_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                r#"SELECT 1 AS "n" FROM "xdsd"."proxy_tokens"
                    WHERE "id" = $1::uuid AND "namespace_id" = $2::uuid"#,
                [id.into(), namespace_id.into()],
            ))
            .await
            .map_err(Error::Db)?;
        txn.commit().await?;
        return if exists.is_some() {
            Ok(false)
        } else {
            Err(Error::NotFound)
        };
    };

    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: Some(namespace_id.to_string()),
            action: audit::action::TOKEN_REVOKE,
            resource_type: audit::resource::TOKEN,
            resource_key: record.id.clone(),
            old_value: Some(serde_json::json!({ "name": record.name }).to_string()),
            new_value: None,
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(true)
}

/// 校验一枚令牌：返回它绑定的空间；无效（不存在 / 吊销 / 过期）返回 `None`。
///
/// 无效与「库里查不到」不区分：调用方只能回「未认证」，多余信息没有用处。
pub async fn authenticate(db: &DatabaseConnection, raw: &str) -> Result<Option<Scope>, Error> {
    // 格式不对的令牌不值得查库
    let Some(token) = Token::parse(raw) else {
        return Ok(None);
    };
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "id"::text AS "id", "namespace_id"::text AS "namespace_id", "name"
             FROM "xdsd"."proxy_tokens"
            WHERE "token_hash" = $1
              AND "revoked_at" IS NULL
              AND ("expires_at" IS NULL OR "expires_at" > now())"#,
        [hash_of(&token).into()],
    );
    let row = db.query_one_raw(stmt).await.map_err(Error::Db)?;
    let Some(row) = row else {
        return Ok(None);
    };
    let scope = Scope {
        token_id: row.try_get("", "id").map_err(Error::Db)?,
        namespace_id: row.try_get("", "namespace_id").map_err(Error::Db)?,
        name: row.try_get("", "name").map_err(Error::Db)?,
    };

    // 节流写：心跳每 10 秒一次，每次都写会把这张表变成写热点
    let touch = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"UPDATE "xdsd"."proxy_tokens" SET "last_used_at" = now()
                WHERE "id" = $1::uuid
                  AND ("last_used_at" IS NULL
                       OR "last_used_at" < now() - interval '{LAST_USED_REFRESH_SECS} seconds')"#
        ),
        [scope.token_id.clone().into()],
    );
    // 记录「最近使用」失败不影响本次鉴权结果，只写日志
    if let Err(err) = db.execute_raw(touch).await {
        tracing::debug!(error = %err, "更新凭证最近使用时间失败");
    }

    Ok(Some(scope))
}

fn is_unique_violation(err: &DbErr) -> bool {
    err.to_string().contains("duplicate key value")
}

fn is_check_or_range_violation(err: &DbErr) -> bool {
    let text = err.to_string();
    text.contains("violates check constraint") || text.contains("out of range")
}
