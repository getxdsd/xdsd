//! 实例生命周期表：注册归档、重启累加、巡检下线、分区维护。
//!
//! ```sh
//! DATABASE_URL=postgres://xdsd:xdsd@127.0.0.1:5432/xdsd-test cargo test -p xdsd-store --test instance
//! ```

mod testdb;

use sea_orm::{ConnectionTrait, DbBackend, Statement};
use xdsd_store::instance::{self, Registration};
use xdsd_store::{namespace, service};

/// 建一个隔离空间 + 一个服务，返回 `(空间 id, 服务 id)`。
async fn space(db: &xdsd_store::Db) -> (String, String) {
    let ns = namespace::create(
        db,
        &testdb::meta(),
        &testdb::unique("t-inst"),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");
    let svc = service::ensure(db, &ns.id, "orders")
        .await
        .expect("建服务失败");
    (ns.id, svc.id)
}

/// 一行实例的当前状态。
struct Row {
    runtime_id: String,
    status: String,
    restart_count: i32,
    offline_reason: Option<String>,
}

async fn load(db: &xdsd_store::Db, service_id: &str, key: &str) -> Row {
    let row = db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"SELECT "runtime_id", "status", "restart_count", "offline_reason"
                 FROM "xdsd"."instances"
                WHERE "service_id" = $1::uuid AND "instance_key" = $2"#,
            [service_id.into(), key.into()],
        ))
        .await
        .expect("查实例失败")
        .expect("实例应存在");
    Row {
        runtime_id: row.try_get("", "runtime_id").expect("runtime_id"),
        status: row.try_get("", "status").expect("status"),
        restart_count: row.try_get("", "restart_count").expect("restart_count"),
        offline_reason: row.try_get("", "offline_reason").expect("offline_reason"),
    }
}

async fn events(db: &xdsd_store::Db, namespace_id: &str) -> Vec<String> {
    db.query_all_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "event_type" FROM "xdsd"."instance_events"
            WHERE "namespace_id" = $1::uuid ORDER BY "created_at""#,
        [namespace_id.into()],
    ))
    .await
    .expect("查事件失败")
    .into_iter()
    .map(|row| row.try_get::<String>("", "event_type").expect("event_type"))
    .collect()
}

fn reg<'a>(
    namespace_id: &'a str,
    service_id: &'a str,
    key: &'a str,
    runtime_id: &'a str,
    metadata: &'a serde_json::Value,
) -> Registration<'a> {
    Registration {
        namespace_id,
        service_id,
        instance_key: key,
        client_addr: "10.9.9.9",
        runtime_id,
        host: "10.0.0.1",
        port: 8080,
        metadata,
    }
}

/// 稳定身份的 hash 与原文、注册来源地址都要落进档案。
///
/// hash 进键空间，原文只用于展示——两者不能混，混了界面上就只剩一串 hex，
/// 排障时对不上 Pod 名。
#[tokio::test]
async fn keeps_raw_key_and_client_addr() {
    let db = testdb::db().await;
    let (ns, svc) = space(&db).await;
    let meta_json = serde_json::json!({"weight": 1});

    let hash = "a1b2c3d4e5f6";
    instance::record(&db, &reg(&ns, &svc, hash, "rt-1", &meta_json))
        .await
        .expect("注册");

    let rows = instance::list_lifecycle(&db, &svc).await.expect("查档案");
    let row = rows
        .iter()
        .find(|r| r.instance_key == hash)
        .expect("应有这条档案");
    assert_eq!(row.client_addr, "10.9.9.9", "来源地址要原样落档");
    assert_eq!(row.status, "active");
    assert_eq!(row.restart_count, 0);
    assert!(!row.registered_at.is_empty(), "注册时间要带出来");
    assert!(!row.last_seen_at.is_empty(), "最近心跳要带出来");
}

/// 重启不产生新行：同一个 key 反复注册只有一行，`restart_count` 累加，事件逐条留痕。
#[tokio::test]
async fn restart_updates_one_row_and_appends_events() {
    let db = testdb::db().await;
    let (ns, svc) = space(&db).await;
    let meta_json = serde_json::json!({"weight": 1});

    let first = instance::record(&db, &reg(&ns, &svc, "pod-a", "rt-1", &meta_json))
        .await
        .expect("首次注册");
    assert_eq!(first, instance::Outcome::Registered);

    let row = load(&db, &svc, "pod-a").await;
    assert_eq!(row.runtime_id, "rt-1");
    assert_eq!(row.status, "active");
    assert_eq!(row.restart_count, 0, "首次不该算重启");

    // 同一个 Pod 重启：runtime_id 换，restart_count 累加，行数不变
    let again = instance::record(&db, &reg(&ns, &svc, "pod-a", "rt-2", &meta_json))
        .await
        .expect("再次注册");
    assert_eq!(again, instance::Outcome::Restarted);

    let row = load(&db, &svc, "pod-a").await;
    assert_eq!(row.runtime_id, "rt-2", "runtime_id 要跟着换");
    assert_eq!(row.restart_count, 1);

    let count: i32 = db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"SELECT count(*)::int AS "n" FROM "xdsd"."instances" WHERE "service_id" = $1::uuid"#,
            [svc.into()],
        ))
        .await
        .expect("计数失败")
        .expect("应有行")
        .try_get("", "n")
        .expect("n");
    assert_eq!(count, 1, "重启不该产生新行");

    assert_eq!(events(&db, &ns).await, vec!["registered", "restarted"]);
}

/// 被巡检标 offline 的实例再注册，记 `recovered` 而不是 `restarted`。
#[tokio::test]
async fn coming_back_from_offline_is_recovered() {
    let db = testdb::db().await;
    let (ns, svc) = space(&db).await;
    let meta_json = serde_json::json!({});

    instance::record(&db, &reg(&ns, &svc, "pod-a", "rt-1", &meta_json))
        .await
        .expect("首次注册");

    // 把 last_seen_at 推到很久以前，让巡检认得出它
    db.execute_unprepared(&format!(
        r#"UPDATE "xdsd"."instances" SET "last_seen_at" = now() - interval '1 hour'
            WHERE "namespace_id" = '{ns}'"#
    ))
    .await
    .expect("改时间失败");

    let gone = instance::mark_offline(&db, &ns, 300, "heartbeat_timeout")
        .await
        .expect("巡检失败");
    assert_eq!(gone, 1);

    let row = load(&db, &svc, "pod-a").await;
    assert_eq!(row.status, "offline");
    assert_eq!(row.offline_reason.as_deref(), Some("heartbeat_timeout"));

    let back = instance::record(&db, &reg(&ns, &svc, "pod-a", "rt-2", &meta_json))
        .await
        .expect("重新注册");
    assert_eq!(back, instance::Outcome::Recovered);

    let row = load(&db, &svc, "pod-a").await;
    assert_eq!(row.status, "active");
    assert!(row.offline_reason.is_none(), "恢复后离线原因要清掉");

    assert_eq!(
        events(&db, &ns).await,
        vec!["registered", "heartbeat_lost", "recovered"]
    );
}

/// 批量刷新只碰 `active` 行：已经归档的实例不该因为一条迟到的心跳又「活过来」。
#[tokio::test]
async fn touch_seen_only_refreshes_active() {
    let db = testdb::db().await;
    let (ns, svc) = space(&db).await;
    let meta_json = serde_json::json!({});

    instance::record(&db, &reg(&ns, &svc, "live", "rt-live", &meta_json))
        .await
        .expect("注册失败");
    instance::record(&db, &reg(&ns, &svc, "gone", "rt-gone", &meta_json))
        .await
        .expect("注册失败");

    // 两条都改旧，然后把 gone 标离线
    db.execute_unprepared(&format!(
        r#"UPDATE "xdsd"."instances" SET "last_seen_at" = now() - interval '1 hour'
            WHERE "namespace_id" = '{ns}'"#
    ))
    .await
    .expect("改时间失败");
    assert!(
        instance::mark_deregistered(&db, &ns, "rt-gone")
            .await
            .expect("注销失败"),
        "注销该命中一行"
    );

    let touched = instance::touch_seen(&db, &ns, &["rt-live".to_string(), "rt-gone".to_string()])
        .await
        .expect("刷新失败");
    // 两条都匹配 runtime_id，但只有 active 那一条会被改
    assert_eq!(touched, 1, "只有 active 行会被刷新");

    let fresh: bool = db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"SELECT ("last_seen_at" > now() - interval '1 minute') AS "fresh"
                 FROM "xdsd"."instances"
                WHERE "service_id" = $1::uuid AND "instance_key" = 'live'"#,
            [svc.clone().into()],
        ))
        .await
        .expect("查询失败")
        .expect("应有一行")
        .try_get("", "fresh")
        .expect("fresh");
    assert!(fresh, "刷新后 last_seen_at 应该接近现在");

    // 空列表不产生语句，也不报错
    assert_eq!(
        instance::touch_seen(&db, &ns, &[]).await.expect("空批"),
        0,
        "空批不该有影响"
    );
}

/// 优雅下线立刻归档，不等巡检；重复注销是幂等的。
#[tokio::test]
async fn deregister_archives_immediately_and_is_idempotent() {
    let db = testdb::db().await;
    let (ns, svc) = space(&db).await;

    instance::record(
        &db,
        &reg(&ns, &svc, "pod-a", "rt-byebye", &serde_json::json!({})),
    )
    .await
    .expect("注册失败");

    assert!(
        instance::mark_deregistered(&db, &ns, "rt-byebye")
            .await
            .expect("注销失败"),
        "首次注销该命中一行"
    );

    let row = load(&db, &svc, "pod-a").await;
    assert_eq!(row.status, "offline");
    assert_eq!(row.offline_reason.as_deref(), Some("graceful_shutdown"));

    // 幂等：第二次不再产生事件，否则界面上的「下线记录」会被刷成一串重复
    assert!(
        !instance::mark_deregistered(&db, &ns, "rt-byebye")
            .await
            .expect("重复注销"),
        "重复注销不该再命中"
    );
    assert_eq!(events(&db, &ns).await, vec!["registered", "deregistered"]);
}

/// 巡检只碰「很久没动静」的 active 实例，刚注册的不动。
#[tokio::test]
async fn patrol_leaves_fresh_instances_alone() {
    let db = testdb::db().await;
    let (ns, svc) = space(&db).await;
    let meta_json = serde_json::json!({});

    instance::record(&db, &reg(&ns, &svc, "fresh", "rt-1", &meta_json))
        .await
        .expect("注册失败");

    let gone = instance::mark_offline(&db, &ns, 300, "heartbeat_timeout")
        .await
        .expect("巡检失败");
    assert_eq!(gone, 0, "刚注册的实例不该被标离线");
    assert_eq!(load(&db, &svc, "fresh").await.status, "active");
}

/// 分区维护：补建幂等，且清理只丢真正过期的月份。
///
/// 这条是防回归的：按固定偏移切分区名会切出 `26m11` 解析成 0026 年，于是「所有分区都
/// 早于 cutoff」，当月分区被一起删掉——写入随后就会因为没有分区而失败。
#[tokio::test]
async fn partitions_are_idempotent_and_never_drop_current() {
    let db = testdb::db().await;
    instance::ensure_partitions(&db).await.expect("补建失败");
    instance::ensure_partitions(&db)
        .await
        .expect("重复补建应幂等");

    // 造一个 2000 年的分区，它才是该被丢掉的
    db.execute_unprepared(
        r#"CREATE TABLE IF NOT EXISTS "xdsd"."instance_events_y2000m01"
               PARTITION OF "xdsd"."instance_events"
               FOR VALUES FROM ('2000-01-01') TO ('2000-02-01')"#,
    )
    .await
    .expect("建旧分区失败");

    let dropped = instance::drop_old_partitions(&db, 90)
        .await
        .expect("清理失败");
    assert_eq!(dropped, 1, "只该丢掉 2000 年那个");

    // 当月分区必须还在——否则写入会直接失败
    let (ns, svc) = space(&db).await;
    instance::record(
        &db,
        &reg(&ns, &svc, "pod-a", "rt-1", &serde_json::json!({})),
    )
    .await
    .expect("清理之后仍要能写入");
}

/// 空间删除时实例与事件跟着走（外键级联），不留孤儿行。
#[tokio::test]
async fn namespace_deletion_cascades() {
    let db = testdb::db().await;
    let (ns, svc) = space(&db).await;
    instance::record(
        &db,
        &reg(&ns, &svc, "pod-a", "rt-1", &serde_json::json!({})),
    )
    .await
    .expect("注册失败");

    namespace::delete(&db, &testdb::meta(), &ns)
        .await
        .expect("删空间失败");

    let left: i64 = db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"SELECT count(*) AS "n" FROM "xdsd"."instances" WHERE "namespace_id" = $1::uuid"#,
            [ns.into()],
        ))
        .await
        .expect("计数失败")
        .expect("应有行")
        .try_get("", "n")
        .expect("n");
    assert_eq!(left, 0);
}
