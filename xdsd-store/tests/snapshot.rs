//! 快照构建验证：内容正确、过期实例被剔除、不依赖 `SCAN`/`KEYS`、规模基线。
//!
//! ```sh
//! REDIS_URL=redis://127.0.0.1:6379/0 cargo test -p xdsd-store --test snapshot
//! ```

use std::time::Instant;

use redis::AsyncCommands;
use xdsd_store::redis::keys;
use xdsd_store::redis::registry::{RegisterInput, Registry};

const NS_BASIC: &str = "t-snapshot-basic";
const NS_EXPIRED: &str = "t-snapshot-expired";
const NS_SCAN: &str = "t-snapshot-scan";
const NS_BENCH: &str = "t-snapshot-bench";

async fn registry() -> Registry {
    let url = std::env::var("REDIS_URL").expect("测试需要 REDIS_URL");
    Registry::connect(&url).await.expect("连接 Redis 失败")
}

async fn raw() -> redis::aio::ConnectionManager {
    let url = std::env::var("REDIS_URL").expect("测试需要 REDIS_URL");
    redis::Client::open(url)
        .expect("解析 REDIS_URL 失败")
        .get_connection_manager()
        .await
        .expect("连接 Redis 失败")
}

/// 清掉命名空间下本测试可能创建的键（服务名与实例 id 固定，逐个删）。
async fn cleanup(ns: &str, services: &[&str], instance_ids: &[&str]) {
    let mut conn = raw().await;
    let mut cmd = redis::cmd("DEL");
    for service in services {
        cmd.arg(keys::service_index(ns, service));
        for id in instance_ids {
            cmd.arg(keys::instance(ns, service, id));
        }
    }
    cmd.arg(keys::services(ns)).arg(keys::events(ns));
    let _: i64 = cmd.query_async(&mut conn).await.expect("清理失败");
}

fn input<'a>(ns: &'a str, service: &'a str, id: &'a str, endpoint: &'a str) -> RegisterInput<'a> {
    RegisterInput {
        namespace_id: ns,
        service,
        service_id: "",
        instance_key: id,
        client_addr: "",
        endpoint,
        health_check_url: "",
        weight: 1,
        tags: &[],
        heartbeat_ms: 10_000,
    }
}

#[tokio::test]
async fn snapshot_reflects_registered_instances() {
    let services = ["orders", "payments"];
    let ids = ["i-1", "i-2", "i-3"];
    cleanup(NS_BASIC, &services, &ids).await;

    let mut registry = registry().await;
    let tags = ["zone=a".to_string(), "canary".to_string()];
    let mut first = input(NS_BASIC, "orders", "i-1", "10.0.0.1:8080");
    first.tags = &tags;
    first.health_check_url = "http://10.0.0.1:8080/healthz";
    first.weight = 5;
    registry.register(&first).await.expect("注册 i-1 失败");
    registry
        .register(&input(NS_BASIC, "orders", "i-2", "10.0.0.2:8080"))
        .await
        .expect("注册 i-2 失败");
    registry
        .register(&input(NS_BASIC, "payments", "i-3", "10.0.0.3:9090"))
        .await
        .expect("注册 i-3 失败");

    let snapshot = registry.snapshot(NS_BASIC).await.expect("构建快照失败");
    assert_eq!(snapshot.namespace_id, NS_BASIC);
    assert_eq!(snapshot.instance_count(), 3);

    let orders = snapshot.services.get("orders").expect("缺少 orders");
    assert_eq!(orders.len(), 2);
    // 实例按 id 升序
    assert_eq!(orders[0].instance_key, "i-1");
    assert_eq!(orders[0].endpoint, "10.0.0.1:8080");
    assert_eq!(orders[0].host, "10.0.0.1");
    assert_eq!(orders[0].port, 8080);
    assert_eq!(orders[0].weight, 5);
    assert_eq!(
        orders[0].tags,
        vec!["zone=a".to_string(), "canary".to_string()]
    );
    assert_eq!(
        orders[0].health_check_url.as_deref(),
        Some("http://10.0.0.1:8080/healthz")
    );
    assert_eq!(orders[1].instance_key, "i-2");

    let payments = snapshot.services.get("payments").expect("缺少 payments");
    assert_eq!(payments[0].port, 9090);

    cleanup(NS_BASIC, &services, &ids).await;
}

#[tokio::test]
async fn expired_instance_is_excluded_and_index_cleaned() {
    cleanup(NS_EXPIRED, &["orders"], &["i-1"]).await;
    let mut registry = registry().await;
    registry
        .register(&input(NS_EXPIRED, "orders", "i-1", "10.0.0.1:8080"))
        .await
        .expect("注册失败");

    // 让详情键立刻过期，模拟实例掉线后索引未清理
    let mut conn = raw().await;
    let _: i64 = redis::cmd("PEXPIRE")
        .arg(keys::instance(NS_EXPIRED, "orders", "i-1"))
        .arg(1)
        .query_async(&mut conn)
        .await
        .expect("设置过期失败");
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;

    let snapshot = registry.snapshot(NS_EXPIRED).await.expect("构建快照失败");
    assert_eq!(snapshot.instance_count(), 0, "过期实例不应出现在快照里");

    // 快照顺带把索引里的残留剔掉
    let indexed: bool = conn
        .sismember(keys::service_index(NS_EXPIRED, "orders"), "i-1")
        .await
        .expect("读索引失败");
    assert!(!indexed, "过期实例应从索引中被清理");

    // 一个实例都不剩的服务，索引键与服务名也要一起消失：空 set 没有 TTL，
    // 不清理就是永久占位
    let index_exists: bool = conn
        .exists(keys::service_index(NS_EXPIRED, "orders"))
        .await
        .expect("检查索引键失败");
    assert!(!index_exists, "空的服务索引应被删除");
    let listed: Option<String> = conn
        .hget(keys::services(NS_EXPIRED), "orders")
        .await
        .expect("读服务集合失败");
    assert!(listed.is_none(), "没有实例的服务名应从空间集合里摘掉");

    cleanup(NS_EXPIRED, &["orders"], &["i-1"]).await;
}

#[tokio::test]
async fn snapshot_never_scans_key_space() {
    cleanup(NS_SCAN, &["orders"], &["i-1"]).await;
    let mut registry = registry().await;
    registry
        .register(&input(NS_SCAN, "orders", "i-1", "10.0.0.1:8080"))
        .await
        .expect("注册失败");

    let mut conn = raw().await;
    let before = (
        calls(&mut conn, "scan").await,
        calls(&mut conn, "keys").await,
    );
    let _ = registry.snapshot(NS_SCAN).await.expect("构建快照失败");
    let after = (
        calls(&mut conn, "scan").await,
        calls(&mut conn, "keys").await,
    );

    assert_eq!(before.0, after.0, "快照构建不应调用 SCAN");
    assert_eq!(before.1, after.1, "快照构建不应调用 KEYS");

    cleanup(NS_SCAN, &["orders"], &["i-1"]).await;
}

#[tokio::test]
async fn snapshot_of_10k_instances_is_fast_enough() {
    const TOTAL: usize = 10_000;
    const SERVICE: &str = "orders";

    let mut conn = raw().await;
    let _: i64 = redis::cmd("DEL")
        .arg(keys::services(NS_BENCH))
        .arg(keys::service_index(NS_BENCH, SERVICE))
        .arg(keys::events(NS_BENCH))
        .query_async(&mut conn)
        .await
        .expect("清理失败");

    // 直接管道写入，避免 10k 次脚本调用把测试拖成分钟级
    let start = Instant::now();
    for chunk_start in (0..TOTAL).step_by(500) {
        let mut pipe = redis::pipe();
        for i in chunk_start..(chunk_start + 500).min(TOTAL) {
            let id = format!("i-{i}");
            pipe.cmd("HSET")
                .arg(keys::instance(NS_BENCH, SERVICE, &id))
                .arg("endpoint")
                .arg(format!("10.0.{}.{}:8080", i / 256, i % 256))
                .arg("host")
                .arg("10.0.0.1")
                .arg("port")
                .arg("8080")
                .arg("weight")
                .arg("1")
                .arg("tags")
                .arg("")
                .ignore();
            pipe.cmd("PEXPIRE")
                .arg(keys::instance(NS_BENCH, SERVICE, &id))
                .arg(60_000)
                .ignore();
            pipe.cmd("SADD")
                .arg(keys::service_index(NS_BENCH, SERVICE))
                .arg(&id)
                .ignore();
        }
        // 服务集合是 hash：value 是服务 id
        pipe.cmd("HSET")
            .arg(keys::services(NS_BENCH))
            .arg(SERVICE)
            .arg("01a20000-0000-7000-8000-000000000000")
            .ignore();
        let _: () = pipe.query_async(&mut conn).await.expect("写入失败");
    }
    let seed = start.elapsed();

    let mut registry = registry().await;
    let start = Instant::now();
    let snapshot = registry.snapshot(NS_BENCH).await.expect("构建快照失败");
    let elapsed = start.elapsed();

    println!(
        "快照基线：{} 实例，构建 {:?}（写入准备 {:?}）",
        snapshot.instance_count(),
        elapsed,
        seed
    );

    assert_eq!(snapshot.instance_count(), TOTAL);
    assert!(
        elapsed < std::time::Duration::from_secs(2),
        "10k 实例快照构建耗时 {elapsed:?}，超出 2s 基线"
    );

    let _: i64 = redis::cmd("DEL")
        .arg(keys::services(NS_BENCH))
        .arg(keys::service_index(NS_BENCH, SERVICE))
        .query_async(&mut conn)
        .await
        .expect("清理失败");
}

/// 读 `INFO commandstats` 里某个命令的调用次数。
async fn calls(conn: &mut redis::aio::ConnectionManager, command: &str) -> u64 {
    let info: String = redis::cmd("INFO")
        .arg("commandstats")
        .query_async(conn)
        .await
        .expect("读取 commandstats 失败");
    let prefix = format!("cmdstat_{command}:calls=");
    info.lines()
        .find_map(|line| line.strip_prefix(&prefix))
        .and_then(|rest| rest.split(',').next())
        .and_then(|value| value.parse().ok())
        .unwrap_or(0)
}
