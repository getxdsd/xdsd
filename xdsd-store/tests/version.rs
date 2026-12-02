//! 版本号分配的行为验证。需要真实 PostgreSQL：
//!
//! ```sh
//! DATABASE_URL=postgres://xdsd:xdsd@127.0.0.1:5432/xdsd-test cargo test -p xdsd-store
//! ```
//!
//! 未设置该环境变量时整体跳过，避免无库环境跑挂。

mod testdb;
use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};

async fn create_namespace(db: &DatabaseConnection) -> String {
    // 名字必须唯一（≤ 32 字符、只含 a-z0-9-）。v7 的**前**若干位是毫秒时间戳
    // 加版本号，同一毫秒内会撞；取尾部 12 位随机段才不重复。
    let stmt = Statement::from_string(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."namespaces" ("id", "name", "status")
           VALUES (uuidv7(), 'test-' || right(replace(uuidv7()::text, '-', ''), 12), 'active')
           RETURNING "id"::text"#,
    );
    let row = db
        .query_one_raw(stmt)
        .await
        .expect("插入空间失败")
        .expect("无返回行");
    row.try_get::<String>("", "id").expect("取 id 失败")
}

async fn drop_namespace(db: &DatabaseConnection, id: &str) {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."namespaces" WHERE "id" = $1::uuid"#,
        [id.into()],
    );
    db.execute_raw(stmt).await.expect("清理空间失败");
}

#[tokio::test]
async fn advances_with_wall_clock() {
    let db = testdb::db().await;
    let id = create_namespace(&db).await;

    let first = xdsd_store::next_version(&db, &id, 1_700_000_000_000_000)
        .await
        .expect("分配失败");
    let second = xdsd_store::next_version(&db, &id, 1_700_000_000_000_001)
        .await
        .expect("分配失败");

    assert_eq!(first, 1_700_000_000_000_000);
    assert_eq!(second, 1_700_000_000_000_001);
    drop_namespace(&db, &id).await;
}

#[tokio::test]
async fn stays_monotonic_when_clock_rolls_back() {
    let db = testdb::db().await;
    let id = create_namespace(&db).await;

    let now = 1_700_000_000_000_000;
    let first = xdsd_store::next_version(&db, &id, now)
        .await
        .expect("分配失败");
    // 时钟往回拨 60 秒
    let second = xdsd_store::next_version(&db, &id, now - 60_000_000)
        .await
        .expect("分配失败");

    assert_eq!(first, now);
    assert_eq!(second, now + 1);
    drop_namespace(&db, &id).await;
}

#[tokio::test]
async fn concurrent_calls_never_collide() {
    let db = testdb::db().await;
    let id = create_namespace(&db).await;

    let mut handles = Vec::new();
    for _ in 0..32 {
        let db = db.clone();
        let id = id.clone();
        handles.push(tokio::spawn(async move {
            xdsd_store::next_version(&db, &id, 1_700_000_000_000_000)
                .await
                .expect("并发分配失败")
        }));
    }

    let mut versions = Vec::new();
    for handle in handles {
        versions.push(handle.await.expect("任务 panic"));
    }
    versions.sort_unstable();
    let mut unique = versions.clone();
    unique.dedup();

    assert_eq!(versions.len(), unique.len(), "出现重复版本号: {versions:?}");
    assert!(versions.windows(2).all(|w| w[0] < w[1]), "版本不是严格递增");

    drop_namespace(&db, &id).await;
}

#[tokio::test]
async fn unknown_namespace_is_reported() {
    let db = testdb::db().await;

    let err = xdsd_store::next_version(&db, "00000000-0000-0000-0000-000000000000", 1)
        .await
        .expect_err("不存在的空间应当报错");
    assert!(
        matches!(err, sea_orm::DbErr::RecordNotFound(_)),
        "实际: {err:?}"
    );
}
