//! 定期清理：会话、推送回执、Webhook 投递记录。
//!
//! 三张表都会无限长，而**查询性能并不依赖清理**（会话走 `token_hash` 唯一索引、
//! 回执走 `(namespace_id, updated_at)`、投递历史按 hook 走 `(webhook_id, created_at)`），
//! 所以清理的唯一目的是别让表与索引无界膨胀——影响备份体积、autovacuum 与
//! 「扫一遍」类操作的耗时。
//!
//! 删得太急会毁掉排障证据，所以都留了缓冲期，而不是「过期即删」。

use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, DbErr, Statement};

/// 会话保留期：过期或吊销之后再过这么多天才删。
///
/// 留 7 天是为了回答「我前天是不是被踢了」这类问题；会话列表本身只显示有效的，
/// 所以这段缓冲对界面没有影响。
pub const SESSION_RETENTION_DAYS: i64 = 7;

/// 推送回执保留期。
///
/// 90 天够覆盖「这个空间三个月前推崩过一次」的复盘；更长的趋势看 Prometheus。
pub const PUSH_RESULT_RETENTION_DAYS: i64 = 90;

/// Webhook 投递记录保留期。终态（delivered / failed）超期才删，`pending` 一律不动。
pub const WEBHOOK_DELIVERY_RETENTION_DAYS: i64 = 90;

/// 一次清理的结果，写日志用。
#[derive(Debug, Default, Clone, Copy)]
pub struct Purged {
    pub sessions: u64,
    pub push_results: u64,
    pub webhook_deliveries: u64,
}

/// 删掉过期的会话、过老的推送回执与投递记录。启动时跑一次，之后每天一次。
pub async fn purge(db: &DatabaseConnection) -> Result<Purged, DbErr> {
    // 只删「确定已经不能再用」的：过期满 7 天，或吊销满 7 天
    let sessions = db
        .execute_raw(Statement::from_string(
            DbBackend::Postgres,
            format!(
                r#"DELETE FROM "xdsd"."sessions"
                    WHERE "expires_at" < now() - interval '{SESSION_RETENTION_DAYS} days'
                       OR ("revoked_at" IS NOT NULL
                           AND "revoked_at" < now() - interval '{SESSION_RETENTION_DAYS} days')"#
            ),
        ))
        .await?
        .rows_affected();

    let push_results = db
        .execute_raw(Statement::from_string(
            DbBackend::Postgres,
            format!(
                r#"DELETE FROM "xdsd"."push_results"
                    WHERE "updated_at" < now() - interval '{PUSH_RESULT_RETENTION_DAYS} days'"#
            ),
        ))
        .await?
        .rows_affected();

    // 只删终态：`pending` 还在队列里，可能正被投递任务领取
    let webhook_deliveries = db
        .execute_raw(Statement::from_string(
            DbBackend::Postgres,
            format!(
                r#"DELETE FROM "xdsd"."webhook_deliveries"
                    WHERE "status" <> 'pending'
                      AND "created_at" < now() - interval '{WEBHOOK_DELIVERY_RETENTION_DAYS} days'"#
            ),
        ))
        .await?
        .rows_affected();

    Ok(Purged {
        sessions,
        push_results,
        webhook_deliveries,
    })
}
