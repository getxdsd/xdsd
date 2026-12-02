//! 注册 / 心跳 / 注销 / drain 的行为验证。需要真实 Redis：
//!
//! ```sh
//! REDIS_URL=redis://127.0.0.1:6379/0 cargo test -p xdsd-store
//! ```
//!
//! 每个用例用固定的命名空间并在开头清理，避免并行执行时互相串数据。

use redis::AsyncCommands;
use xdsd_store::redis::keys;
use xdsd_store::redis::registry::{Error, RegisterInput, Registry};

const NS_CREATE: &str = "t-registry-create";
const NS_WEIGHT: &str = "t-registry-weight";
const NS_RENEW: &str = "t-registry-renew";
const NS_INVALID: &str = "t-registry-invalid";
const NS_DEREG: &str = "t-registry-dereg";
const NS_DEREG_TWO: &str = "t-registry-dereg2";
const NS_HEARTBEAT: &str = "t-registry-heartbeat";
const SERVICE: &str = "orders";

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

/// 清掉这个命名空间下的所有键。
async fn cleanup(ns: &str) {
    let mut conn = raw().await;
    let mut cmd = redis::cmd("DEL");
    cmd.arg(keys::instance(ns, SERVICE, "i-1"))
        .arg(keys::instance(ns, SERVICE, "i-2"))
        .arg(keys::service_index(ns, SERVICE))
        .arg(keys::services(ns))
        .arg(keys::events(ns));
    let _: i64 = cmd.query_async(&mut conn).await.expect("清理失败");
}
fn input<'a>(ns: &'a str, instance_key: &'a str) -> RegisterInput<'a> {
    RegisterInput {
        namespace_id: ns,
        service: SERVICE,
        service_id: "",
        instance_key,
        client_addr: "",
        endpoint: "10.0.0.1:8080",
        health_check_url: "",
        weight: 1,
        tags: &[],
        heartbeat_ms: 10_000,
    }
}

#[tokio::test]
async fn register_writes_detail_ttl_index_and_event() {
    cleanup(NS_CREATE).await;
    let mut registry = registry().await;
    let tags = ["zone=a".to_string()];
    let mut req = input(NS_CREATE, "i-1");
    req.tags = &tags;
    req.health_check_url = "http://10.0.0.1:8080/healthz";

    let first = registry.register(&req).await.expect("首次注册失败");
    assert_eq!(first.instance_key, "i-1");
    assert_eq!(first.ttl_ms, 30_000, "TTL 应为心跳的 3 倍");
    assert!(first.created, "首次注册应标记为新建");

    let mut conn = raw().await;
    let instance_key = keys::instance(NS_CREATE, SERVICE, "i-1");
    let pttl: i64 = redis::cmd("PTTL")
        .arg(&instance_key)
        .query_async(&mut conn)
        .await
        .expect("取 TTL 失败");
    assert!(
        (0..=30_000).contains(&pttl),
        "TTL 应在 (0, 30000] 内，实际 {pttl}"
    );

    let endpoint: String = conn
        .hget(&instance_key, "endpoint")
        .await
        .expect("读详情失败");
    assert_eq!(endpoint, "10.0.0.1:8080");
    let host: String = conn.hget(&instance_key, "host").await.expect("读详情失败");
    assert_eq!(host, "10.0.0.1");
    let port: String = conn.hget(&instance_key, "port").await.expect("读详情失败");
    assert_eq!(port, "8080");
    let tags: String = conn.hget(&instance_key, "tags").await.expect("读标签失败");
    assert_eq!(tags, "zone=a");
    let health_check_url: String = conn
        .hget(&instance_key, "health_check_url")
        .await
        .expect("读健康检查 URL 失败");
    assert_eq!(health_check_url, "http://10.0.0.1:8080/healthz");

    let indexed: bool = conn
        .sismember(keys::service_index(NS_CREATE, SERVICE), "i-1")
        .await
        .expect("读索引失败");
    assert!(indexed, "实例应进入服务索引");
    // 服务集合是 hash：field = 服务名，value = 服务 id
    let known_service: Option<String> = conn
        .hget(keys::services(NS_CREATE), SERVICE)
        .await
        .expect("读服务集合失败");
    assert!(known_service.is_some(), "服务名应进入空间集合");
    let events: i64 = conn
        .xlen(keys::events(NS_CREATE))
        .await
        .expect("读事件流失败");
    assert_eq!(events, 1, "首次注册应发一条事件");

    // 派生键（服务名集合、事件流）必须有存活期：空间一周没活动就该释放，
    // 否则空壳键永久占位
    for key in [keys::services(NS_CREATE), keys::events(NS_CREATE)] {
        let ttl: i64 = redis::cmd("TTL")
            .arg(&key)
            .query_async(&mut conn)
            .await
            .expect("取 TTL 失败");
        assert!(
            ttl > 0 && ttl <= xdsd_store::redis::registry::DERIVED_TTL_SECS,
            "{key} 的 TTL 应在 (0, 7d] 内，实际 {ttl}"
        );
    }

    cleanup(NS_CREATE).await;
}

#[tokio::test]
async fn weight_zero_is_stored_as_one() {
    cleanup(NS_WEIGHT).await;
    let mut registry = registry().await;
    let mut req = input(NS_WEIGHT, "i-1");
    req.weight = 0;
    registry.register(&req).await.expect("注册失败");

    let mut conn = raw().await;
    let weight: String = conn
        .hget(keys::instance(NS_WEIGHT, SERVICE, "i-1"), "weight")
        .await
        .expect("读权重失败");
    assert_eq!(weight, "1", "权重 0 应按 1 处理");

    cleanup(NS_WEIGHT).await;
}

#[tokio::test]
async fn heartbeat_renews_without_duplicating() {
    cleanup(NS_RENEW).await;
    let mut registry = registry().await;
    let req = input(NS_RENEW, "i-1");

    let first = registry.register(&req).await.expect("首次注册失败");
    assert!(first.created);

    let second = registry.register(&req).await.expect("续约失败");
    assert!(!second.created, "续约不应标记为新建");

    let mut conn = raw().await;
    let indexed: i64 = conn
        .scard(keys::service_index(NS_RENEW, SERVICE))
        .await
        .expect("读索引基数失败");
    assert_eq!(indexed, 1, "续约不应产生第二份索引");
    let events: i64 = conn
        .xlen(keys::events(NS_RENEW))
        .await
        .expect("读事件流失败");
    assert_eq!(events, 1, "续约不应重复发事件");

    cleanup(NS_RENEW).await;
}

#[tokio::test]
async fn renew_extends_ttl_and_reports_missing_instance() {
    cleanup(NS_HEARTBEAT).await;
    let mut registry = registry().await;
    registry
        .register(&input(NS_HEARTBEAT, "i-1"))
        .await
        .expect("注册失败");

    let ttl = registry
        .renew(NS_HEARTBEAT, SERVICE, "i-1", 10_000)
        .await
        .expect("续期失败");
    assert_eq!(ttl, 30_000);

    let mut conn = raw().await;
    let pttl: i64 = redis::cmd("PTTL")
        .arg(keys::instance(NS_HEARTBEAT, SERVICE, "i-1"))
        .query_async(&mut conn)
        .await
        .expect("取 TTL 失败");
    assert!(
        (0..=30_000).contains(&pttl),
        "续期后 TTL 应刷新，实际 {pttl}"
    );

    let err = registry
        .renew(NS_HEARTBEAT, SERVICE, "missing", 10_000)
        .await
        .expect_err("不存在的实例应报 NotFound");
    assert!(matches!(err, Error::NotFound), "实际: {err}");

    cleanup(NS_HEARTBEAT).await;
}

#[tokio::test]
async fn invalid_input_is_rejected_before_touching_redis() {
    cleanup(NS_INVALID).await;
    let mut registry = registry().await;

    let mut bad_heartbeat = input(NS_INVALID, "i-1");
    bad_heartbeat.heartbeat_ms = 10;
    let err = registry
        .register(&bad_heartbeat)
        .await
        .expect_err("过短心跳应被拒");
    assert!(matches!(err, Error::Invalid(_)), "实际: {err}");

    let mut bad_endpoint = input(NS_INVALID, "i-1");
    bad_endpoint.endpoint = "10.0.0.1";
    let err = registry
        .register(&bad_endpoint)
        .await
        .expect_err("缺少端口应被拒");
    assert!(matches!(err, Error::Invalid(_)), "实际: {err}");

    let mut conn = raw().await;
    let exists: bool = conn
        .exists(keys::instance(NS_INVALID, SERVICE, "i-1"))
        .await
        .expect("检查键失败");
    assert!(!exists, "被拒的注册不应留下任何键");
}

#[tokio::test]
async fn deregister_removes_detail_index_and_emits_once() {
    cleanup(NS_DEREG).await;
    let mut registry = registry().await;
    registry
        .register(&input(NS_DEREG, "i-1"))
        .await
        .expect("注册失败");

    let removed = registry
        .deregister(NS_DEREG, SERVICE, "i-1")
        .await
        .expect("注销失败");
    assert!(removed, "首次注销应真的删掉实例");

    let mut conn = raw().await;
    let exists: bool = conn
        .exists(keys::instance(NS_DEREG, SERVICE, "i-1"))
        .await
        .expect("检查详情键失败");
    assert!(!exists, "详情键应被删除");

    let indexed: bool = conn
        .sismember(keys::service_index(NS_DEREG, SERVICE), "i-1")
        .await
        .expect("读索引失败");
    assert!(!indexed, "索引里的实例应被移除");

    let known_service: bool = conn
        .sismember(keys::services(NS_DEREG), SERVICE)
        .await
        .expect("读服务集合失败");
    assert!(!known_service, "没有实例后服务名应被清掉");

    let events: i64 = conn
        .xlen(keys::events(NS_DEREG))
        .await
        .expect("读事件流失败");
    assert_eq!(events, 2, "注册 + 注销各一条事件");

    let again = registry
        .deregister(NS_DEREG, SERVICE, "i-1")
        .await
        .expect("重复注销不应失败");
    assert!(!again, "重复注销应返回 false");
    let events_after: i64 = conn
        .xlen(keys::events(NS_DEREG))
        .await
        .expect("读事件流失败");
    assert_eq!(events_after, 2, "重复注销不应再发事件");

    cleanup(NS_DEREG).await;
}

#[tokio::test]
async fn deregister_keeps_service_while_other_instances_remain() {
    cleanup(NS_DEREG_TWO).await;
    let mut registry = registry().await;
    registry
        .register(&input(NS_DEREG_TWO, "i-1"))
        .await
        .expect("注册 i-1 失败");
    registry
        .register(&input(NS_DEREG_TWO, "i-2"))
        .await
        .expect("注册 i-2 失败");

    registry
        .deregister(NS_DEREG_TWO, SERVICE, "i-1")
        .await
        .expect("注销 i-1 失败");

    let mut conn = raw().await;
    let remaining: i64 = conn
        .scard(keys::service_index(NS_DEREG_TWO, SERVICE))
        .await
        .expect("读索引基数失败");
    assert_eq!(remaining, 1, "另一个实例应保留");
    let known_service: Option<String> = conn
        .hget(keys::services(NS_DEREG_TWO), SERVICE)
        .await
        .expect("读服务集合失败");
    assert!(known_service.is_some(), "还有实例时服务名不应被清掉");

    cleanup(NS_DEREG_TWO).await;
}
