//! 登录失败计数与账号锁定。
//!
//! **一道闸，管所有因子**：口令错、验证码错、恢复码错都记在同一列上，共用一个阈值
//! （系统设置 `security.login.max_failures`）。分两条线各算一半是自欺欺人——
//! 攻破任意一个因子就够了。
//!
//! 计数放在 `users` 行上而不是 `user_totp`：没绑两步验证的账号也要能被锁，
//! 那种情况 `user_totp` 里根本没有行。
//!
//! 两条硬约定：
//! - **锁定期间不验任何凭据**。否则「锁住」只锁了结果，没锁 CPU——每次尝试照样跑一遍
//!   argon2，等于把爆破换成了另一种打法。
//! - **不告诉对方还剩几次**。响应里只有「码/口令不对」和「锁到什么时候」两种。

use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, DbErr, Statement, TransactionTrait};

use crate::settings;

/// 锁定时长（秒）。
///
/// 不跟着阈值做成设置：阈值决定「试几次」，这里决定「罚多久」。后者没有按环境调整的
/// 必要，多一个旋钮只会多一种配错的方式。
pub const LOCK_SECS: i64 = 300;

/// 设置项缺失或读不到时的默认失败上限。
pub const DEFAULT_MAX_FAILURES: i64 = 5;

/// 账号正处于锁定中，`retry_secs` 是剩余秒数（对外只给这个，不给失败次数）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Locked {
    pub retry_secs: i64,
}

/// 当前生效的失败上限（`security.login.max_failures`）。
///
/// 每次失败现读一次库：这是低频路径，换来「改了立刻生效」，不必为它加缓存与失效逻辑。
/// 值缺失或不合法（≤0、非整数）时退回默认；存储读取失败则向调用方传播，避免静默放宽策略。
pub async fn max_failures(db: &DatabaseConnection) -> Result<i64, DbErr> {
    Ok(settings::get_json(db, settings::LOGIN_MAX_FAILURES_KEY)
        .await
        .map_err(|settings::Error::Db(err)| err)?
        .and_then(|value| value.as_i64())
        .filter(|limit| *limit >= 1)
        .unwrap_or(DEFAULT_MAX_FAILURES))
}

/// 这个账号还锁着吗？锁着返回剩余秒数。
///
/// 登录入口的第一件事就是它：在锁定期间**不要**再去验口令或验证码。
pub async fn check(db: &DatabaseConnection, user_id: &str) -> Result<Option<Locked>, DbErr> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT GREATEST(0, extract(epoch from "locked_until" - now()))::bigint AS "retry_secs"
             FROM "xdsd"."users"
            WHERE "id" = $1::uuid
              AND "locked_until" IS NOT NULL
              AND "locked_until" > now()"#,
        [user_id.into()],
    );
    let Some(row) = db.query_one_raw(stmt).await? else {
        return Ok(None);
    };
    Ok(Some(Locked {
        retry_secs: row.try_get("", "retry_secs")?,
    }))
}

/// 读当前状态：失败次数 + 解锁时刻（UTC，RFC3339；未锁为 `None`）。给管理面展示用。
pub async fn state(db: &DatabaseConnection, user_id: &str) -> Result<(i64, Option<String>), DbErr> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "failed_logins"::bigint AS "failed",
                  to_char("locked_until" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "locked_until"
             FROM "xdsd"."users" WHERE "id" = $1::uuid"#,
        [user_id.into()],
    );
    let Some(row) = db.query_one_raw(stmt).await? else {
        return Ok((0, None));
    };
    Ok((row.try_get("", "failed")?, row.try_get("", "locked_until")?))
}

/// 记一次失败；返回 `Some(剩余秒数)` 表示**这一次**把账号锁上了。
///
/// 「加一 / 到点清零 / 上锁」三件事一条语句做完：分成两步在并发下会漏记，
/// 而多点并发正是爆破的常态。每个列只能赋值一次（PG 会报 multiple assignments），
/// 所以两处都基于**旧值**判断。
pub async fn record_failure(
    db: &DatabaseConnection,
    user_id: &str,
) -> Result<Option<Locked>, DbErr> {
    let max = max_failures(db).await?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."users"
              SET "failed_logins" = CASE
                      WHEN "failed_logins" + 1 >= $2 THEN 0
                      ELSE "failed_logins" + 1 END,
                  "locked_until" = CASE
                      WHEN "failed_logins" + 1 >= $2
                          THEN now() + ($3::bigint * interval '1 second')
                      ELSE "locked_until" END
            WHERE "id" = $1::uuid
        RETURNING ("failed_logins" = 0 AND "locked_until" > now()) AS "tripped""#,
        [user_id.into(), max.into(), LOCK_SECS.into()],
    );
    match db.query_one_raw(stmt).await? {
        Some(row) if row.try_get::<bool>("", "tripped")? => Ok(Some(Locked {
            retry_secs: LOCK_SECS,
        })),
        _ => Ok(None),
    }
}

/// 登录成功：清掉计数与锁定。
///
/// 写失败不影响登录结论（这只是一份观测/风控状态），所以调用方可以忽略错误。
pub async fn clear(db: &DatabaseConnection, user_id: &str) -> Result<(), DbErr> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."users"
              SET "failed_logins" = 0, "locked_until" = NULL
            WHERE "id" = $1::uuid
              AND ("failed_logins" <> 0 OR "locked_until" IS NOT NULL)"#,
        [user_id.into()],
    );
    db.execute_raw(stmt).await?;
    Ok(())
}

/// 管理员解锁：清计数 + 立即解除锁定，并写一条审计。
///
/// 这是「管理员对账号的动作」，按既有口径记审计。返回「之前是否真的锁着或计过数」。
pub async fn unlock(
    db: &DatabaseConnection,
    meta: &crate::audit::Meta,
    user_id: &str,
) -> Result<bool, DbErr> {
    let txn = db.begin().await?;
    let affected = txn
        .execute_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"UPDATE "xdsd"."users"
                  SET "failed_logins" = 0, "locked_until" = NULL
                WHERE "id" = $1::uuid
                  AND ("failed_logins" <> 0 OR "locked_until" IS NOT NULL)"#,
            [user_id.into()],
        ))
        .await?
        .rows_affected();
    crate::audit::insert(
        &txn,
        meta,
        &crate::audit::Input {
            namespace_id: None,
            action: crate::audit::action::USER_UNLOCK,
            resource_type: crate::audit::resource::USER,
            resource_key: user_id.to_string(),
            old_value: Some(serde_json::json!({ "wasLocked": affected > 0 }).to_string()),
            new_value: None,
            xds_version: None,
        },
    )
    .await?;
    txn.commit().await?;
    Ok(affected > 0)
}

#[cfg(test)]
mod tests {
    /// 阈值必须 ≥1：0 会让「加一即达标」，任何一次手滑都直接把账号锁死。
    #[test]
    fn lock_duration_is_short_enough_to_be_bearable() {
        assert!(super::LOCK_SECS > 0 && super::LOCK_SECS <= 3_600);
        assert!(super::DEFAULT_MAX_FAILURES >= 1);
    }
}
