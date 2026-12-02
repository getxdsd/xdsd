//! 两步验证（TOTP）的存储与状态机。
//!
//! 种子**加密存**（与 `secrets` 表同一把主密钥）：口令能哈希是因为永远不用还原，
//! 而算码必须还原种子，所以它只能加密——拿到库不等于能伪造验证码。主密钥换钥时
//! 这条记录必须一起重加密，见 [`crate::secret::import_master_key`]。
//!
//! 三个防御点在这里落地：
//! - **防重放**：`last_step` 只增不减，同一个码第二次提交按失败处理；
//! - **限速**：失败的计数与锁定统一由 [`crate::login_lock`] 管（口令错与验证码错
//!   共用一个阈值），这里只负责在失败时把账记上去；
//! - **恢复码一次性**：用掉即 `used_at`，重新生成时整批替换。

use anyhow::anyhow;
use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend, DbErr, Statement,
    TransactionTrait,
};

use crate::audit;
use crate::login_lock;
use crate::settings;
use xdsd_core::totp;

#[derive(Debug)]
pub enum Error {
    Db(DbErr),
    /// 种子加解密失败（密钥不对、密文损坏）。属于内部错误，对外只说「验证失败」。
    Crypto(anyhow::Error),
    /// 这个账号没有两步验证记录。
    NotFound,
    /// 已经绑定过：再走一遍绑定流程等于换绑，必须先从已登录状态解绑。
    AlreadyConfirmed,
    /// 绑定流程还没走完（没验过码）。
    NotConfirmed,
    /// 码不对（含重放、恢复码已用过）。调用方按「验证失败」处理。
    ///
    /// **没有「还剩几次」这个字段，也不该加**：告诉对方还能试几次，等于把锁的门槛
    /// 一并交出去，爆破的人可以卡在最后一次之前停手、换个时间继续。连续失败一律
    /// 返回同一个错误，只有真正跨过上限才换成 [`Error::Locked`]。
    InvalidCode,
    /// 错太多次，暂时锁住。
    ///
    /// 只给「还要等多久」——那是使用者自己需要的信息；失败计数与剩余次数一律不外传。
    Locked {
        retry_secs: i64,
    },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Db(err) => write!(f, "数据库错误: {err}"),
            Self::Crypto(err) => write!(f, "种子解密失败: {err}"),
            Self::NotFound => write!(f, "尚未绑定两步验证"),
            Self::AlreadyConfirmed => write!(f, "已经绑定过两步验证"),
            Self::NotConfirmed => write!(f, "两步验证尚未完成绑定"),
            Self::InvalidCode => write!(f, "验证码不正确"),
            Self::Locked { retry_secs } => {
                write!(f, "验证失败次数过多，请 {retry_secs} 秒后再试")
            }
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

/// 当前时刻（Unix 秒）。算码与校验都按它走；测试直接传自己的值。
pub fn now_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or_default()
}

/// 对外状态。**不含种子**——它出了 `start` 那一次就再也不回传。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Status {
    pub confirmed: bool,
    /// UTC，RFC3339
    pub confirmed_at: Option<String>,
    /// 还剩多少个没用过的恢复码
    pub remaining_recovery_codes: i64,
}

/// 绑定流程第一步的结果：种子（base32）与给 Authenticator 扫的地址。
///
/// 种子明文只在这里出现一次。用户扫完码没验通过就重来，得到的是**另一个**种子。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Enrollment {
    pub secret_base32: String,
    pub otpauth_url: String,
}

/// 读状态。没有记录时返回「未绑定」而不是错误。
pub async fn status(db: &DatabaseConnection, user_id: &str) -> Result<Status, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "confirmed_at" IS NOT NULL AS "confirmed",
                  to_char("confirmed_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "confirmed_at",
                  (SELECT count(*) FROM "xdsd"."user_totp_recovery_codes" rc
                    WHERE rc."user_id" = t."user_id" AND rc."used_at" IS NULL) AS "remaining"
             FROM "xdsd"."user_totp" t
            WHERE t."user_id" = $1::uuid"#,
        [user_id.into()],
    );
    let Some(row) = db.query_one_raw(stmt).await? else {
        return Ok(Status {
            confirmed: false,
            confirmed_at: None,
            remaining_recovery_codes: 0,
        });
    };
    Ok(Status {
        confirmed: row.try_get("", "confirmed")?,
        confirmed_at: row.try_get("", "confirmed_at")?,
        remaining_recovery_codes: row.try_get("", "remaining")?,
    })
}

/// 是否已完成绑定（登录分支用它决定「要不要第二因子」）。
pub async fn is_enrolled(db: &DatabaseConnection, user_id: &str) -> Result<bool, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT 1 FROM "xdsd"."user_totp"
            WHERE "user_id" = $1::uuid AND "confirmed_at" IS NOT NULL"#,
        [user_id.into()],
    );
    Ok(db.query_one_raw(stmt).await?.is_some())
}

/// 强制绑定开关（系统设置）。读取失败必须向认证路径显式传播，不能按关闭处理。
pub async fn required(db: &DatabaseConnection) -> Result<bool, settings::Error> {
    settings::get_bool(db, settings::TOTP_REQUIRED_KEY)
        .await
        .map(|value| value.unwrap_or(false))
}

/// `otpauth://` 里显示的站名：用控制台标题，认证器列表里才认得出是哪套系统。
pub async fn issuer(db: &DatabaseConnection) -> String {
    settings::get_text(db, settings::UI_TITLE_KEY)
        .await
        .ok()
        .flatten()
        .map(|title| title.trim().to_string())
        .filter(|title| !title.is_empty())
        .unwrap_or_else(|| "xdsd".to_string())
}

/// 生成新种子并落库（**未确认**状态）。已绑定的账号直接拒绝——换绑必须先解绑。
pub async fn start(
    db: &DatabaseConnection,
    user_id: &str,
    issuer: &str,
    account: &str,
) -> Result<Enrollment, Error> {
    let existing = status(db, user_id).await?;
    if existing.confirmed {
        return Err(Error::AlreadyConfirmed);
    }

    let mut raw = [0u8; totp::SECRET_BYTES];
    getrandom::fill(&mut raw).map_err(|err| Error::Crypto(anyhow!("取随机数失败：{err}")))?;
    let key = crate::secret::master_key(db)
        .await
        .map_err(|err| Error::Crypto(anyhow!("{err}")))?;
    let sealed = key.encrypt(&raw);

    // 重来一次就换一个种子：旧的那半截记录没有保留价值
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."user_totp"
               ("user_id", "secret", "secret_key_id", "confirmed_at", "last_step")
           VALUES ($1::uuid, $2::bytea, $3, NULL, NULL)
           ON CONFLICT ("user_id") DO UPDATE
              SET "secret" = EXCLUDED."secret",
                  "secret_key_id" = EXCLUDED."secret_key_id",
                  "confirmed_at" = NULL,
                  "last_step" = NULL"#,
        [user_id.into(), sealed.into(), key.key_id().into()],
    );
    db.execute_raw(stmt).await?;

    let secret_base32 = totp::encode_secret(&raw);
    Ok(Enrollment {
        otpauth_url: totp::otpauth_uri(issuer, account, &secret_base32),
        secret_base32,
    })
}

/// 绑定第二步：验一次码，通过才算绑定成功，同时下发一批恢复码。
///
/// 恢复码明文只在这里出现一次。旧的一批在任何情况下都不再有效（整批替换），
/// 免得「换绑之后老纸片还能用」。
pub async fn confirm(
    db: &DatabaseConnection,
    user_id: &str,
    code: &str,
    now: i64,
) -> Result<Vec<String>, Error> {
    let row = load(db, user_id).await?.ok_or(Error::NotFound)?;
    if row.confirmed_at.is_some() {
        return Err(Error::AlreadyConfirmed);
    }
    if let Some(locked) = login_lock::check(db, user_id).await? {
        return Err(Error::Locked {
            retry_secs: locked.retry_secs,
        });
    }

    let step = match totp::match_step(&row.secret, code, now) {
        Some(step) => step,
        None => return Err(failed(db, user_id).await?),
    };

    let codes = new_recovery_codes();
    let txn = db.begin().await?;
    txn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."user_totp"
              SET "confirmed_at" = now(), "last_step" = $2
            WHERE "user_id" = $1::uuid"#,
        [user_id.into(), step.into()],
    ))
    .await?;
    replace_recovery_codes(&txn, user_id, &codes).await?;
    txn.commit().await?;

    Ok(codes
        .iter()
        .map(|code| totp::format_recovery_code(code))
        .collect())
}

/// 校验一次验证码（登录第二阶段、敏感操作二次确认都用它）。
///
/// 接受两种形态：6 位 TOTP，或恢复码（自动识别）。成功即消费——TOTP 记 `last_step`，
/// 恢复码记 `used_at`。
pub async fn verify(
    db: &DatabaseConnection,
    user_id: &str,
    code: &str,
    now: i64,
) -> Result<(), Error> {
    let row = load(db, user_id).await?.ok_or(Error::NotFound)?;
    if row.confirmed_at.is_none() {
        return Err(Error::NotConfirmed);
    }
    if let Some(locked) = login_lock::check(db, user_id).await? {
        return Err(Error::Locked {
            retry_secs: locked.retry_secs,
        });
    }

    // TOTP 优先：6 位纯数字才可能是它
    if let Some(step) = totp::match_step(&row.secret, code, now) {
        if step <= row.last_step.unwrap_or(i64::MIN) {
            // 同一个时间步的码被重复使用：不是笔误，是重放
            return Err(failed(db, user_id).await?);
        }
        let stmt = Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"UPDATE "xdsd"."user_totp"
                  SET "last_step" = $2
                WHERE "user_id" = $1::uuid"#,
            [user_id.into(), step.into()],
        );
        db.execute_raw(stmt).await?;
        // 通过即清零：这道闸数的是「连续失败」
        if let Err(err) = login_lock::clear(db, user_id).await {
            tracing::warn!(error = %err, "清除登录失败计数失败");
        }
        return Ok(());
    }

    // 再试恢复码。加盐哈希没法按值查表，只能把「未用过的」取出来逐枚比对；
    // 一个人最多 10 枚，最坏 10 次 argon2（几十毫秒级），只在提交恢复码时发生。
    if let Some(normalized) = totp::normalize_recovery_code(code) {
        let rows = db
            .query_all_raw(Statement::from_sql_and_values(
                DbBackend::Postgres,
                r#"SELECT "id"::text AS "id", "code_hash"
                     FROM "xdsd"."user_totp_recovery_codes"
                    WHERE "user_id" = $1::uuid AND "used_at" IS NULL"#,
                [user_id.into()],
            ))
            .await?;
        for row in rows {
            let id: String = row.try_get("", "id")?;
            let phc: String = row.try_get("", "code_hash")?;
            // 形状不对的 PHC 串（历史脏数据）会让 verify 直接返回 false，跳过即可
            if !crate::auth::verify_password(&normalized, &phc) {
                continue;
            }
            // 条件里带 `used_at IS NULL`：两个人同时用同一枚码，只有一个能标成功
            let marked = db
                .execute_raw(Statement::from_sql_and_values(
                    DbBackend::Postgres,
                    r#"UPDATE "xdsd"."user_totp_recovery_codes"
                          SET "used_at" = now()
                        WHERE "id" = $1::uuid AND "used_at" IS NULL"#,
                    [id.into()],
                ))
                .await?
                .rows_affected();
            if marked == 1 {
                if let Err(err) = login_lock::clear(db, user_id).await {
                    tracing::warn!(error = %err, "清除登录失败计数失败");
                }
                return Ok(());
            }
        }
    }

    Err(failed(db, user_id).await?)
}

/// 重新生成恢复码（要口令 + 当前码，调用方先自己验口令）。
///
/// 旧的一批随之作废——恢复码不是「多几张更安全」，留着一堆来路不明的纸片反而是风险。
pub async fn regenerate_recovery(
    db: &DatabaseConnection,
    user_id: &str,
    code: &str,
    now: i64,
) -> Result<Vec<String>, Error> {
    verify(db, user_id, code, now).await?;

    let codes = new_recovery_codes();
    let txn = db.begin().await?;
    replace_recovery_codes(&txn, user_id, &codes).await?;
    txn.commit().await?;
    Ok(codes
        .iter()
        .map(|code| totp::format_recovery_code(code))
        .collect())
}

/// 解绑：删掉种子与全部恢复码。返回「是否真的删掉了什么」。
pub async fn disable(db: &DatabaseConnection, user_id: &str) -> Result<bool, Error> {
    let txn = db.begin().await?;
    let deleted = txn
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"DELETE FROM "xdsd"."user_totp" WHERE "user_id" = $1::uuid"#,
            [user_id.into()],
        ))
        .await?
        .rows_affected()
        > 0;
    // 恢复码有外键级联，但显式删一遍让「解绑 = 两样都没了」这件事写在代码里
    txn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."user_totp_recovery_codes" WHERE "user_id" = $1::uuid"#,
        [user_id.into()],
    ))
    .await?;
    txn.commit().await?;
    Ok(deleted)
}

/// 管理员重置他人的两步验证：设备丢了、恢复码也丢了，这是唯一出路。
///
/// 这是「管理员对账号的操作」，按既有口径写审计；本人自助解绑不写。
pub async fn reset(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    user_id: &str,
) -> Result<bool, Error> {
    let txn = db.begin().await?;
    let had = txn
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"DELETE FROM "xdsd"."user_totp" WHERE "user_id" = $1::uuid"#,
            [user_id.into()],
        ))
        .await?
        .rows_affected()
        > 0;
    txn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."user_totp_recovery_codes" WHERE "user_id" = $1::uuid"#,
        [user_id.into()],
    ))
    .await?;
    // 重置等于「旧手机上的码从此不算数」，顺带把这个人踢下线，逼他重新绑定
    txn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."sessions" SET "revoked_at" = now()
            WHERE "user_id" = $1::uuid AND "revoked_at" IS NULL"#,
        [user_id.into()],
    ))
    .await?;
    audit::insert(
        &txn,
        meta,
        &audit::Input {
            namespace_id: None,
            action: audit::action::USER_TOTP_RESET,
            resource_type: audit::resource::USER,
            resource_key: user_id.to_string(),
            old_value: Some(serde_json::json!({ "enrolled": had }).to_string()),
            new_value: None,
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(had)
}

/// 一条 `user_totp` 记录（种子已解密）。
struct Row {
    secret: Vec<u8>,
    /// 绑定完成时间（UTC，RFC3339）。**为空即未完成绑定**——用时间本身表达状态，
    /// 不再派生一个布尔：库里怎么存就怎么读。
    confirmed_at: Option<String>,
    last_step: Option<i64>,
}

async fn load(db: &DatabaseConnection, user_id: &str) -> Result<Option<Row>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "secret", "secret_key_id",
                  to_char("confirmed_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "confirmed_at",
                  "last_step"
             FROM "xdsd"."user_totp" WHERE "user_id" = $1::uuid"#,
        [user_id.into()],
    );
    let Some(row) = db.query_one_raw(stmt).await? else {
        return Ok(None);
    };
    let blob: Vec<u8> = row.try_get("", "secret")?;
    let key_id: String = row.try_get("", "secret_key_id")?;
    let key = crate::secret::master_key(db)
        .await
        .map_err(|err| Error::Crypto(anyhow!("{err}")))?;
    if key.key_id() != key_id {
        // 换过主密钥却没重加密这条记录：不做猜测性恢复，直接判不可用
        return Err(Error::Crypto(anyhow!(
            "两步验证种子的 key_id ({key_id}) 与当前主密钥 ({}) 不一致",
            key.key_id()
        )));
    }
    let secret = key
        .decrypt(&blob)
        .map_err(|err| Error::Crypto(anyhow!("{err}")))?;
    Ok(Some(Row {
        secret,
        confirmed_at: row.try_get("", "confirmed_at")?,
        last_step: row.try_get("", "last_step")?,
    }))
}

/// 把一次失败记到账号上，并把结果翻译成本模块的错误。
///
/// 计数与锁定归 [`crate::login_lock`] 管：口令错与验证码错共用同一个阈值，
/// 这里只决定「这一次算不算失败」。
async fn failed(db: &DatabaseConnection, user_id: &str) -> Result<Error, Error> {
    Ok(match login_lock::record_failure(db, user_id).await? {
        Some(locked) => Error::Locked {
            retry_secs: locked.retry_secs,
        },
        None => Error::InvalidCode,
    })
}

/// 生成一批恢复码（归一化形态，未加连字符）。随机源来自系统熵。
fn new_recovery_codes() -> Vec<String> {
    (0..totp::RECOVERY_CODE_COUNT)
        .map(|_| {
            let mut bytes = [0u8; totp::RECOVERY_CODE_CHARS];
            // 系统熵不可用时宁可 panic：静默退化成可预测的恢复码是安全事故
            getrandom::fill(&mut bytes).expect("系统随机源不可用，无法生成恢复码");
            totp::recovery_code_from_bytes(&bytes)
        })
        .collect()
}

async fn replace_recovery_codes(
    txn: &DatabaseTransaction,
    user_id: &str,
    codes: &[String],
) -> Result<(), Error> {
    txn.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."user_totp_recovery_codes" WHERE "user_id" = $1::uuid"#,
        [user_id.into()],
    ))
    .await?;
    for code in codes {
        let hashed = hash_recovery_code(code)?;
        txn.execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"INSERT INTO "xdsd"."user_totp_recovery_codes" ("user_id", "code_hash")
               VALUES ($1::uuid, $2)"#,
            [user_id.into(), hashed.into()],
        ))
        .await?;
    }
    Ok(())
}

/// 恢复码 → argon2id PHC 串（约 97 字符，列类型就是 `text`）。
///
/// **不能用裸 sha256**：恢复码是 80 位熵的短口令，库外泄后 GPU 能在可接受时间内
/// 把没用过的那几枚全部还原出来（等于绕过第二因子）。密码学上这是「低熵口令」，
/// 该走口令那套慢哈希——代价只在生成（10 枚一次）与提交时（逐枚比对）。
fn hash_recovery_code(normalized: &str) -> Result<String, Error> {
    crate::auth::hash_password(normalized)
        .map_err(|err| Error::Crypto(anyhow!("恢复码哈希失败：{err}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 恢复码走加盐慢哈希：同一个码两次哈希不同（盐不同），但都能验过；
    /// 归一化形态（大小写、连字符、空格）不该影响校验结果。
    #[test]
    fn recovery_hash_is_salted_and_verifies_normalized_forms() {
        let plain = totp::normalize_recovery_code("abcd-efgh-jkmn-pqrs").expect("合法码");
        let messy = totp::normalize_recovery_code("ABCD EFGH JKMN PQRS").expect("合法码");
        let phc = hash_recovery_code(&plain).expect("哈希失败");
        assert!(
            crate::auth::verify_password(&messy, &phc),
            "归一化后应能验过"
        );
        assert!(!crate::auth::verify_password("ABCDEFGHJKMNPQRT", &phc));

        let again = hash_recovery_code(&plain).expect("哈希失败");
        assert_ne!(phc, again, "加盐后同一输入两次哈希必须不同");
        assert!(crate::auth::verify_password(&plain, &again));
    }
}
