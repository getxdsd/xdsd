//! 会话时区必须钉在 UTC。
//!
//! 存储层用 `timestamptz`，读写都显式 `AT TIME ZONE 'UTC'`；只有分区补建会做
//! 年月运算，那部分也改成全程无时区 `timestamp`。这里再钉一层连接参数，
//! 让任何漏网的墙钟运算都落在 UTC 上。
//!
//! 验证方式：把**库**的默认时区设成 `Asia/Shanghai`（`ALTER DATABASE ... SET
//! timezone`），再用本 crate 的连接去读 `SHOW timezone`——必须是 `UTC`，
//! 说明连接参数覆盖了库默认值。

mod testdb;

use sea_orm::{ConnectionTrait, DbBackend, Statement};

#[tokio::test]
async fn session_timezone_is_pinned_to_utc() {
    let db = testdb::db().await;

    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            r#"SHOW timezone"#,
        ))
        .await
        .expect("查询失败")
        .expect("SHOW timezone 必有结果");
    let tz: String = row.try_get("", "TimeZone").expect("读 timezone 失败");
    assert_eq!(
        tz, "UTC",
        "连接会话必须钉 UTC；拿到 {tz} 说明连接参数没生效，分区计算会随部署环境漂移"
    );
}

/// 补建分区用的是当前 UTC 月份，与库的默认时区无关。
#[tokio::test]
async fn partitions_follow_utc_month() {
    let db = testdb::db().await;

    xdsd_store::audit::ensure_partitions(&db)
        .await
        .expect("补建分区失败");

    // 当前 UTC 年月对应的分区必须存在（这次 ensure 保证它被建出来）
    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            r#"SELECT to_regclass(
                   'xdsd.audits_y' || to_char(now() AT TIME ZONE 'UTC', 'YYYY"m"MM')
               )::text AS "part""#,
        ))
        .await
        .expect("查询失败")
        .expect("必有结果");
    let part: Option<String> = row.try_get("", "part").expect("读分区名失败");
    assert!(
        part.is_some(),
        "当前 UTC 月份的分区应存在：{}",
        part.unwrap_or_default()
    );
}
