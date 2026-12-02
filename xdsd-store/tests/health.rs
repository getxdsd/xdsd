//! 探测结果的读写与过期。
//!
//! ```sh
//! REDIS_URL=redis://127.0.0.1:6379/1 cargo test -p xdsd-store --test health
//! ```

mod testdb;

use redis::AsyncCommands;
use xdsd_store::redis::health::{self, Sample};
use xdsd_store::redis::keys;

async fn conn() -> redis::aio::ConnectionManager {
    let url = std::env::var("REDIS_URL").expect("测试需要 REDIS_URL");
    redis::Client::open(url)
        .expect("连接串无效")
        .get_connection_manager()
        .await
        .expect("连接 Redis 失败")
}

fn unique() -> String {
    let hex = uuid::Uuid::now_v7().simple().to_string();
    hex[hex.len() - 10..].to_string()
}

/// 写进去能读出来，且带 TTL——没有 TTL 的话，探测器挂了结论会一直留着。
#[tokio::test]
async fn record_sets_value_and_ttl() {
    let mut conn = conn().await;
    let (ns, svc, id) = (unique(), "orders", "i-1");

    health::record(&mut conn, &ns, svc, id, true)
        .await
        .expect("写入失败");

    let read = health::read_many(&mut conn, &ns, svc, &[id.to_string()])
        .await
        .expect("读取失败");
    assert_eq!(read.get(id), Some(&true));

    let ttl: i64 = conn.ttl(keys::health(&ns, svc, id)).await.expect("读 TTL");
    assert!(ttl > 0, "必须带 TTL，实际 {ttl}");
    assert!(ttl <= health::TTL_SECS as i64);
}

/// **没探过的实例不出现在结果里**：调用方靠「不在 map 里」区分「不知道」和「不健康」。
#[tokio::test]
async fn unprobed_instances_are_absent_not_false() {
    let mut conn = conn().await;
    let (ns, svc) = (unique(), "orders");

    health::record(&mut conn, &ns, svc, "i-known", false)
        .await
        .expect("写入失败");

    let read = health::read_many(
        &mut conn,
        &ns,
        svc,
        &["i-known".to_string(), "i-never-probed".to_string()],
    )
    .await
    .expect("读取失败");

    assert_eq!(read.get("i-known"), Some(&false));
    assert!(
        !read.contains_key("i-never-probed"),
        "没探过的不能伪装成 false"
    );
    assert_eq!(read.len(), 1);
}

/// 批量写覆盖旧值；空批不发命令。
#[tokio::test]
async fn batch_overwrites_and_tolerates_empty() {
    let mut conn = conn().await;
    let (ns, svc) = (unique(), "orders");

    health::record_many(
        &mut conn,
        &[
            Sample {
                namespace_id: &ns,
                service: svc,
                runtime_id: "i-1",
                healthy: true,
            },
            Sample {
                namespace_id: &ns,
                service: svc,
                runtime_id: "i-2",
                healthy: false,
            },
        ],
    )
    .await
    .expect("批量写入失败");

    let read = health::read_many(&mut conn, &ns, svc, &["i-1".to_string(), "i-2".to_string()])
        .await
        .expect("读取失败");
    assert_eq!(read.get("i-1"), Some(&true));
    assert_eq!(read.get("i-2"), Some(&false));

    // 翻转
    health::record(&mut conn, &ns, svc, "i-1", false)
        .await
        .expect("覆盖失败");
    let read = health::read_many(&mut conn, &ns, svc, &["i-1".to_string()])
        .await
        .expect("读取失败");
    assert_eq!(read.get("i-1"), Some(&false));

    assert!(
        health::record_many(&mut conn, &[]).await.is_ok(),
        "空批不该报错"
    );
}

/// 键必须落在空间的 hash tag 里，否则 Cluster 下同一空间的键会散到不同 slot。
#[tokio::test]
async fn key_carries_namespace_hash_tag() {
    let key = keys::health("ns-1", "orders", "i-1");
    assert!(key.contains("{ns-1}"), "{key}");
    assert!(key.contains("health"), "{key}");
    assert!(key.ends_with("i-1"), "{key}");
}
