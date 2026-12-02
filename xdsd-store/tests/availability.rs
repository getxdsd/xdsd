//! 可用性天表：累加、窗口查询、分区补建。
//!
//! ```sh
//! DATABASE_URL=postgres://xdsd:xdsd@127.0.0.1:5432/xdsd-test cargo test -p xdsd-store --test availability
//! ```

mod testdb;

use xdsd_store::availability::{self, add_secs_with_health, window};
use xdsd_store::namespace;

/// 建一个隔离空间，返回 id。
async fn space(db: &xdsd_store::Db) -> String {
    namespace::create(
        db,
        &testdb::meta(),
        &testdb::unique("t-avail"),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败")
    .id
}

/// 建一个服务，返回 id。天表按 `service_id` 关联，测试不能直接传服务名。
async fn service(db: &xdsd_store::Db, namespace_id: &str, name: &str) -> String {
    xdsd_store::service::ensure(db, namespace_id, name)
        .await
        .expect("建服务失败")
        .id
}

/// 今天（UTC）的 `YYYY-MM-DD`，直接问库，避免在测试里自己算日历。
async fn today(db: &xdsd_store::Db) -> String {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};
    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            r#"SELECT to_char((now() AT TIME ZONE 'UTC')::date, 'YYYY-MM-DD') AS "day""#,
        ))
        .await
        .expect("读当天失败")
        .expect("应有一行");
    row.try_get("", "day").expect("取 day 失败")
}

#[tokio::test]
async fn accumulates_and_queries_a_window() {
    let db = testdb::db().await;
    let ns = space(&db).await;
    let svc = service(&db, &ns, "orders").await;
    let other = service(&db, &ns, "payments").await;
    let day = today(&db).await;

    add_secs_with_health(&db, &ns, &svc, &day, 3_600, 3_600)
        .await
        .expect("写入失败");
    add_secs_with_health(&db, &ns, &svc, &day, 600, 0)
        .await
        .expect("写入失败");
    add_secs_with_health(&db, &ns, &other, &day, 1_200, 1_200)
        .await
        .expect("写入失败");

    let rows = window(&db, &ns, &[svc.clone(), other.clone()], &day, &day)
        .await
        .expect("查询失败");

    let orders = rows.get(&svc).expect("应有 orders");
    assert_eq!(orders.len(), 1);
    assert_eq!(orders[0].checked_sec, 4_200, "两次写入应累加");
    assert_eq!(orders[0].healthy_sec, 3_600);
    assert_eq!(rows[&other][0].checked_sec, 1_200);
    assert!(!rows.contains_key("nothing"), "不该凭空多出服务");

    namespace::delete(&db, &testdb::meta(), &ns).await.ok();
}

/// 零秒写入是空操作：不该建出一行「有记录但没数据」的天。
#[tokio::test]
async fn zero_seconds_is_a_noop() {
    let db = testdb::db().await;
    let ns = space(&db).await;
    let day = today(&db).await;

    // 不存在的服务 id：零秒写入应该直接返回，不碰库
    add_secs_with_health(&db, &ns, "01a20000-0000-7000-8000-000000000000", &day, 0, 0)
        .await
        .expect("空写入失败");

    let rows = window(
        &db,
        &ns,
        &["01a20000-0000-7000-8000-000000000000".to_string()],
        &day,
        &day,
    )
    .await
    .expect("查询失败");
    assert!(rows.is_empty(), "零秒不该建行");

    namespace::delete(&db, &testdb::meta(), &ns).await.ok();
}

/// 窗口边界：区间外的天不返回。
#[tokio::test]
async fn window_excludes_days_outside_the_range() {
    let db = testdb::db().await;
    let ns = space(&db).await;
    let svc = service(&db, &ns, "orders").await;

    // 用「今天」和「很久以前」两个点，避开分区是否存在的影响：
    // 太久远的天没有分区，写入会失败，所以选上月同一天
    let bounds = {
        use sea_orm::{ConnectionTrait, DbBackend, Statement};
        let row = db
            .query_one_raw(Statement::from_string(
                DbBackend::Postgres,
                r#"SELECT to_char((now() AT TIME ZONE 'UTC')::date, 'YYYY-MM-DD') AS "today",
                          to_char((now() AT TIME ZONE 'UTC')::date - 1, 'YYYY-MM-DD') AS "yesterday""#,
            ))
            .await
            .expect("读日期失败")
            .expect("应有一行");
        (
            row.try_get::<String>("", "today").expect("today"),
            row.try_get::<String>("", "yesterday").expect("yesterday"),
        )
    };
    let (today, yesterday) = bounds;

    add_secs_with_health(&db, &ns, &svc, &yesterday, 100, 0)
        .await
        .expect("写入昨天失败");
    add_secs_with_health(&db, &ns, &svc, &today, 200, 200)
        .await
        .expect("写入今天失败");

    // 只查今天：昨天的行不该出现
    let rows = window(&db, &ns, &[svc.clone()], &today, &today)
        .await
        .expect("查询失败");
    assert_eq!(rows[&svc].len(), 1, "{rows:?}");
    assert_eq!(rows[&svc][0].checked_sec, 200);

    // 查两天：两行都在，且按日期升序
    let rows = window(&db, &ns, &[svc.clone()], &yesterday, &today)
        .await
        .expect("查询失败");
    let days: Vec<&str> = rows[&svc].iter().map(|row| row.day.as_str()).collect();
    assert_eq!(days, vec![yesterday.as_str(), today.as_str()]);

    namespace::delete(&db, &testdb::meta(), &ns).await.ok();
}

/// 分区补建幂等；当月与次月的分区必须存在（否则写入直接报错）。
#[tokio::test]
async fn ensure_partitions_is_idempotent() {
    let db = testdb::db().await;
    availability::ensure_partitions(&db)
        .await
        .expect("补建失败");
    availability::ensure_partitions(&db)
        .await
        .expect("重复补建应幂等");

    use sea_orm::{ConnectionTrait, DbBackend, Statement};
    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            r#"SELECT count(*)::bigint AS "parts"
                 FROM pg_class c
                 JOIN pg_inherits i ON i.inhrelid = c.oid
                 JOIN pg_class p ON p.oid = i.inhparent
                WHERE p.relname = 'service_daily'
                  AND p.relnamespace = '"xdsd"'::regnamespace"#,
        ))
        .await
        .expect("查分区失败")
        .expect("应有一行");
    let parts: i64 = row.try_get("", "parts").expect("取分区数失败");
    assert!(parts >= 2, "至少应有当月与次月两个分区，实际 {parts}");
}

/// 跨午夜的状态段要拆到各自那一天：22:00→次日 02:00 = 各 2 小时。
#[tokio::test]
async fn span_across_midnight_is_split_by_day() {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};

    let db = testdb::db().await;
    let ns = space(&db).await;
    let svc = service(&db, &ns, "orders").await;

    // 昨天 22:00 与今天 02:00 的 Unix 秒，直接问库，避免在测试里算日历
    let row = db
        .query_one_raw(Statement::from_string(
            DbBackend::Postgres,
            r#"SELECT EXTRACT(EPOCH FROM (date_trunc('day', now() AT TIME ZONE 'UTC')
                                          - interval '2 hours'))::bigint AS "from_e",
                      EXTRACT(EPOCH FROM (date_trunc('day', now() AT TIME ZONE 'UTC')
                                          + interval '2 hours'))::bigint AS "to_e",
                      to_char((now() AT TIME ZONE 'UTC')::date - 1, 'YYYY-MM-DD') AS "yesterday",
                      to_char((now() AT TIME ZONE 'UTC')::date, 'YYYY-MM-DD') AS "today""#,
        ))
        .await
        .expect("读时间失败")
        .expect("应有一行");
    let from: i64 = row.try_get("", "from_e").expect("from");
    let to: i64 = row.try_get("", "to_e").expect("to");
    let yesterday: String = row.try_get("", "yesterday").expect("yesterday");
    let today: String = row.try_get("", "today").expect("today");

    // 用实例级写入：它同时累加到服务级，跨天拆分逻辑一致
    xdsd_store::availability::add_instance_span(
        &db,
        &ns,
        &svc,
        "rt-cross",
        "pod-cross",
        from,
        to,
        false,
    )
    .await
    .expect("结账失败");

    let rows = window(&db, &ns, &[svc.clone()], &yesterday, &today)
        .await
        .expect("查询失败");
    let days = &rows[&svc];
    assert_eq!(days.len(), 2, "{days:?}");
    assert_eq!(days[0].day, yesterday);
    assert_eq!(days[0].checked_sec, 7_200, "昨天只该分到 22:00-24:00");
    assert_eq!(days[0].healthy_sec, 0, "这段不健康，healthy 应为 0");
    assert_eq!(days[1].day, today);
    assert_eq!(days[1].checked_sec, 7_200, "今天只该分到 00:00-02:00");

    namespace::delete(&db, &testdb::meta(), &ns).await.ok();
}

/// 健康秒数独立累加，且不会越过「有存活实例的秒数」这条线。
///
/// 越过的话，`checked - down - healthy` 会变负数，「有实例但都不健康」那段的秒数
/// 就成了负数——所以写入时按上限截断，schema 里还有一条 CHECK 兜底。
#[tokio::test]
async fn healthy_seconds_accumulate_within_the_bound() {
    let db = testdb::db().await;
    let ns = space(&db).await;
    let svc = service(&db, &ns, "orders").await;
    let day = today(&db).await;

    add_secs_with_health(&db, &ns, &svc, &day, 1_000, 800)
        .await
        .expect("写入失败");

    let rows = window(&db, &ns, &[svc.clone()], &day, &day)
        .await
        .expect("查询失败");
    let row = &rows[&svc][0];
    assert_eq!(row.checked_sec, 1_000);
    assert_eq!(row.healthy_sec, 800);

    // 故意超限：healthy 大于「有存活」的秒数，写入时被截断
    add_secs_with_health(&db, &ns, &svc, &day, 1_000, 5_000)
        .await
        .expect("写入失败");

    let rows = window(&db, &ns, &[svc.clone()], &day, &day)
        .await
        .expect("查询失败");
    let row = &rows[&svc][0];
    assert_eq!(row.checked_sec, 2_000);
    assert_eq!(row.healthy_sec, 1_800, "超出的部分被截断到在线秒数");
    assert!(
        row.healthy_sec <= row.checked_sec,
        "健康秒数不能越过在线秒数"
    );
}

/// 空间删除时天记录跟着走（外键级联），不会留下孤儿行。
#[tokio::test]
async fn rows_disappear_with_the_namespace() {
    let db = testdb::db().await;
    let ns = space(&db).await;
    let svc = service(&db, &ns, "orders").await;
    let day = today(&db).await;
    add_secs_with_health(&db, &ns, &svc, &day, 60, 60)
        .await
        .expect("写入失败");

    namespace::delete(&db, &testdb::meta(), &ns)
        .await
        .expect("删空间失败");

    let rows = window(&db, &ns, &[svc.clone()], &day, &day)
        .await
        .expect("查询失败");
    assert!(rows.is_empty(), "空间删掉后不该还有天记录");
}

/// 分区清理能跑通（**不是**「能删对分区」，那要手工造 90 天前的分区，收益不足）。
///
/// 这条守的是一个真实故障：`DO` 块里写过 `$1::int`，但 `DO` 块用不了协议层的绑定
/// 参数（`$1` 是 PL/pgSQL 自己的参数占位），于是每次执行都以
/// 「there is no parameter $1」失败——**分区清理从来没生效过**，而失败只进日志，
/// 没人会发现。现在保留天数直接拼进 SQL（先 `clamp` 到 [1, 3650]）。
#[tokio::test]
async fn drop_old_partitions_runs() {
    let db = testdb::db().await;
    availability::drop_old_partitions(&db, 90)
        .await
        .expect("清理旧分区失败");
    // 非法值被夹住：传 0 也不会把当月分区当成「过期」删掉
    availability::drop_old_partitions(&db, 0)
        .await
        .expect("清理旧分区失败");
}
