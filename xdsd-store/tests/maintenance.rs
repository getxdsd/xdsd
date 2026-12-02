//! 定期清理（`maintenance::purge`）：删该删的，留不该删的。
//!
//! 这里只钉投递记录这一条。会话与推送回执的边界靠时间条件，造「过期」数据要
//! 直接改 `created_at`；投递记录同理，但它的状态区分（终态 vs `pending`）才是
//! 真正容易写错的地方——`pending` 还在队列里，不能按时间一刀切。
//!
//! ```sh
//! DATABASE_URL=postgres://xdsd:xdsd@127.0.0.1:5432/xdsd-test cargo test -p xdsd-store --test maintenance
//! ```

mod testdb;

use sea_orm::{ConnectionTrait, DbBackend, Statement};
use xdsd_core::webhook::{Event, EventKind};
use xdsd_store::maintenance;
use xdsd_store::webhook;

fn event(subject: &str) -> Event {
    Event {
        kind: EventKind::ServiceDegraded,
        subject: Some(subject.to_owned()),
        namespace_id: String::new(),
        namespace_name: String::new(),
        data: serde_json::json!({}),
    }
}

/// 把某条投递记录改成「100 天前创建」，并按需改状态。
async fn age_delivery(db: &xdsd_store::Db, id: &str, status: &str) {
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."webhook_deliveries"
              SET "created_at" = now() - interval '100 days',
                  "status" = $2
            WHERE "id" = $1::uuid"#,
        [id.into(), status.into()],
    ))
    .await
    .expect("调整投递记录失败");
}

async fn delivery_exists(db: &xdsd_store::Db, id: &str) -> bool {
    db.query_one_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT 1 AS "one" FROM "xdsd"."webhook_deliveries" WHERE "id" = $1::uuid"#,
        [id.into()],
    ))
    .await
    .expect("查询投递记录失败")
    .is_some()
}

#[tokio::test]
async fn purge_keeps_pending_deliveries_and_drops_old_finished_ones() {
    let db = testdb::db().await;
    let hook = webhook::create(
        &db,
        &testdb::meta(),
        &testdb::unique("t-maint"),
        "url: https://example.com/hook\n",
        None,
        &[],
    )
    .await
    .expect("建 hook 失败");

    let mut ids = Vec::new();
    for subject in ["alpha", "beta", "gamma"] {
        let out = webhook::enqueue_one(&db, &hook.record.id, &event(subject), 60)
            .await
            .expect("入队失败");
        ids.push(match out {
            webhook::Outcome::Inserted { delivery_id }
            | webhook::Outcome::Merged { delivery_id, .. } => delivery_id,
        });
    }

    // 三条都放到 100 天前：前两条终态，第三条仍在队列里
    age_delivery(&db, &ids[0], "delivered").await;
    age_delivery(&db, &ids[1], "failed").await;
    age_delivery(&db, &ids[2], "pending").await;

    let purged = maintenance::purge(&db).await.expect("清理失败");
    assert!(
        purged.webhook_deliveries >= 2,
        "两条终态记录应被删掉，实际 {}",
        purged.webhook_deliveries
    );
    assert!(!delivery_exists(&db, &ids[0]).await, "delivered 应被清理");
    assert!(!delivery_exists(&db, &ids[1]).await, "failed 应被清理");
    assert!(
        delivery_exists(&db, &ids[2]).await,
        "pending 还在队列里，不能删"
    );

    // 收尾：这条 pending 会一直留着，清掉避免污染后续用例
    webhook::delete(&db, &testdb::meta(), &hook.record.id)
        .await
        .expect("删 hook 失败");
}
