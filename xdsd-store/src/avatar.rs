//! 账号头像：**每人一张**，二进制直接存 PG。

use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, DbErr, Statement, TransactionTrait};
use sha2::{Digest, Sha256};
use std::fmt::{self, Write as _};

/// 单张头像的字节上限，与迁移里的 `ck_user_avatar_size` 一致。
pub const MAX_BYTES: usize = 200 * 1024;

/// 接受的图片类型。**白名单**：未知类型一律不收——响应头里的 `Content-Type`
/// 由我们决定，放进来一个奇怪的类型等于把它当图片喂给浏览器。
pub const MIME_TYPES: [&str; 3] = ["image/webp", "image/jpeg", "image/png"];

/// 不含二进制的头像元数据。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Meta {
    pub id: String,
    pub mime_type: String,
    /// UTC，RFC3339
    pub updated_at: String,
}

/// 头像本体 + 元数据。
#[derive(Debug, Clone)]
pub struct Avatar {
    pub data: Vec<u8>,
    pub meta: Meta,
}

#[derive(Debug)]
pub enum Error {
    Db(DbErr),
    /// 空数据。
    Empty,
    /// 超过 [`MAX_BYTES`]。
    TooLarge,
    /// 不在 [`MIME_TYPES`] 里。
    UnsupportedType,
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(err) => write!(f, "数据库错误: {err}"),
            Self::Empty => write!(f, "头像是空的"),
            Self::TooLarge => write!(f, "头像不能超过 {} KB", MAX_BYTES / 1024),
            Self::UnsupportedType => write!(f, "头像只支持 PNG / JPEG / WebP"),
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

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 元数据的查询列（不带 `data`：列表与会话探测都不该把二进制读上来）。
const META_COLUMNS: &str = r#""id"::text AS "id", "mime_type",
       to_char("updated_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "updated_at""#;

/// `Content-Type` 里可能带参数（`image/png; charset=binary`），只取媒体类型部分。
fn normalize_mime(raw: &str) -> String {
    raw.split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase()
}

/// 写入（或替换）某人的头像。类型与大小先校验，不合规一个字节都不落库。
///
/// **先删后插**：一人一张
pub async fn put(
    db: &DatabaseConnection,
    user_id: &str,
    mime_type: &str,
    data: &[u8],
) -> Result<Meta, Error> {
    let mime_type = normalize_mime(mime_type);
    if !MIME_TYPES.contains(&mime_type.as_str()) {
        return Err(Error::UnsupportedType);
    }
    if data.is_empty() {
        return Err(Error::Empty);
    }
    if data.len() > MAX_BYTES {
        return Err(Error::TooLarge);
    }
    let sha256 = hex(&Sha256::digest(data));

    let txn = db.begin().await?;
    let clear = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."user_avatar" WHERE "user_id" = $1::uuid"#,
        [user_id.into()],
    );
    txn.execute_raw(clear).await?;

    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"INSERT INTO "xdsd"."user_avatar" ("user_id", "data", "mime_type", "sha256")
               VALUES ($1::uuid, $2::bytea, $3, $4)
            RETURNING {META_COLUMNS}"#
        ),
        [
            user_id.into(),
            data.to_vec().into(),
            mime_type.as_str().into(),
            sha256.as_str().into(),
        ],
    );
    let row = txn
        .query_one_raw(stmt)
        .await?
        .ok_or(DbErr::RecordNotInserted)?;
    let stored = Meta {
        id: row.try_get("", "id")?,
        mime_type: row.try_get("", "mime_type")?,
        updated_at: row.try_get("", "updated_at")?,
    };
    txn.commit().await?;
    Ok(stored)
}

/// 读某人当前的元数据（`data` 不动）。没有头像返回 `None`。
pub async fn meta(db: &DatabaseConnection, user_id: &str) -> Result<Option<Meta>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(r#"SELECT {META_COLUMNS} FROM "xdsd"."user_avatar" WHERE "user_id" = $1::uuid"#),
        [user_id.into()],
    );
    let Some(row) = db.query_one_raw(stmt).await? else {
        return Ok(None);
    };
    Ok(Some(Meta {
        id: row.try_get("", "id")?,
        mime_type: row.try_get("", "mime_type")?,
        updated_at: row.try_get("", "updated_at")?,
    }))
}

/// 按 id 读元数据。
pub async fn meta_by_id(db: &DatabaseConnection, id: &str) -> Result<Option<Meta>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(r#"SELECT {META_COLUMNS} FROM "xdsd"."user_avatar" WHERE "id" = $1::uuid"#),
        [id.into()],
    );
    let Some(row) = db.query_one_raw(stmt).await? else {
        return Ok(None);
    };
    Ok(Some(Meta {
        id: row.try_get("", "id")?,
        mime_type: row.try_get("", "mime_type")?,
        updated_at: row.try_get("", "updated_at")?,
    }))
}

/// 按 id 读整张头像。
pub async fn get_by_id(db: &DatabaseConnection, id: &str) -> Result<Option<Avatar>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(r#"SELECT "data", {META_COLUMNS} FROM "xdsd"."user_avatar" WHERE "id" = $1::uuid"#),
        [id.into()],
    );
    let Some(row) = db.query_one_raw(stmt).await? else {
        return Ok(None);
    };
    Ok(Some(Avatar {
        data: row.try_get("", "data")?,
        meta: Meta {
            id: row.try_get("", "id")?,
            mime_type: row.try_get("", "mime_type")?,
            updated_at: row.try_get("", "updated_at")?,
        },
    }))
}

/// 删除头像。
pub async fn delete(db: &DatabaseConnection, user_id: &str) -> Result<bool, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."user_avatar" WHERE "user_id" = $1::uuid"#,
        [user_id.into()],
    );
    Ok(db.execute_raw(stmt).await?.rows_affected() > 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_normalization_and_whitelist() {
        assert_eq!(normalize_mime("IMAGE/PNG; charset=binary"), "image/png");
        assert_eq!(normalize_mime(" image/webp "), "image/webp");
        assert!(!MIME_TYPES.contains(&normalize_mime("image/gif").as_str()));
        assert!(!MIME_TYPES.contains(&normalize_mime("text/html").as_str()));
    }

    #[test]
    fn sha_is_lowercase_hex() {
        assert_eq!(
            hex(&Sha256::digest(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
    }
}
