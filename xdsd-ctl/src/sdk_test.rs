//! SDK 全链路用例：真 PostgreSQL + 真 Redis + 进程内 gRPC 面。
//!
//! 这里验证的是 SDK 与控制面的**契约**——令牌怎么带、归属怎么定、配置下发的
//! 内容长什么样、注册与注销在服务端留下什么痕迹。SDK 自己的纯逻辑（令牌来源、
//! 快照映射、间隔推导）在 `xdsd-rust` 内单测，不在这里重复。

use std::time::Duration;

use tokio::time::timeout;
use tonic::Code;
use xdsd::{Client, Config, Error, Kind, Registration, TokenError};
use xdsd_store::namespace;

use crate::testdb;

/// 空间名带 pid 与标签：测试库是共享的，同名会撞唯一约束。
fn space_name(tag: &str) -> String {
    format!("t-sdk-{tag}-{}", std::process::id())
}

fn redis_url() -> String {
    std::env::var(crate::REDIS_URL_KEY).expect("测试需要 REDIS_URL")
}

async fn registry() -> xdsd_store::redis::registry::Registry {
    xdsd_store::redis::registry::Registry::connect(&redis_url())
        .await
        .expect("连接 Redis 失败")
}

/// 取订阅的下一条推送，超时即判失败。
async fn next(watcher: &mut xdsd::Watcher) -> Config {
    timeout(Duration::from_secs(5), watcher.next())
        .await
        .expect("等待推送超时")
        .expect("订阅已结束")
        .expect("订阅出错")
}

/// 连接与归属：正确令牌拿回自己的空间，错误令牌进不来，空令牌在本地就被拦。
#[tokio::test]
async fn connect_resolves_namespace_and_rejects_bad_tokens() {
    let db = testdb::db().await;
    let ns = namespace::create(
        &db,
        &crate::testdb::meta(),
        &space_name("conn"),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");
    let (addr, server) = testdb::grpc_face(db.clone(), true).await;
    let token = testdb::data_plane_token(&db, &ns.id).await;
    let endpoint = format!("http://{addr}");

    let client = Client::builder(endpoint.clone())
        .token(&token)
        .connect()
        .await
        .expect("带正确令牌应能接入");
    assert_eq!(client.namespace_id(), ns.id, "归属应取令牌绑定的空间");
    assert_eq!(client.namespace_name(), ns.name);

    // 伪造令牌：控制面回 UNAUTHENTICATED，SDK 不该把它当可重试
    let error = Client::builder(endpoint.clone())
        .token("0".repeat(64))
        .connect()
        .await
        .expect_err("伪造令牌必须拒绝");
    assert!(!error.is_retryable(), "{error}");
    match &error {
        Error::Rpc { source, .. } => assert_eq!(source.code(), Code::Unauthenticated),
        other => panic!("期望 RPC 错误，得到 {other}"),
    }

    // 空白令牌在本地就被拦，不会发出请求
    let error = Client::builder(endpoint)
        .token("   ")
        .connect()
        .await
        .expect_err("空白令牌必须拒绝");
    assert!(matches!(&error, Error::Token(TokenError::Empty)), "{error}");

    server.abort();
    namespace::delete(&db, &crate::testdb::meta(), &ns.id)
        .await
        .ok();
}

/// 读配置：内容已解析成 YAML、版本来自空间版本线、缺失是可判定的状态。
#[tokio::test]
async fn get_reads_effective_content() {
    let db = testdb::db().await;
    let ns = namespace::create(
        &db,
        &crate::testdb::meta(),
        &space_name("get"),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");
    let (addr, server) = testdb::grpc_face(db.clone(), true).await;
    let token = testdb::data_plane_token(&db, &ns.id).await;
    let client = Client::builder(format!("http://{addr}"))
        .token(&token)
        .connect()
        .await
        .expect("连接失败");

    let key = "db";
    xdsd_store::config::create(
        &db,
        &crate::testdb::meta(),
        &ns.id,
        &crate::testdb::doc(&key, "host: redis.internal\nport: 6379\n"),
        None,
        None,
    )
    .await
    .expect("建配置失败");

    let current = client
        .get(key)
        .await
        .expect("读取失败")
        .expect("配置应存在");
    assert_eq!(current.kind, Kind::Config, "来源应是普通配置");
    assert!(
        current.valid,
        "{}",
        current.error.clone().unwrap_or_default()
    );
    assert!(current.version > 0, "版本应来自空间版本线");

    // 按类型读：SDK 自己按 YAML 反序列化。
    //
    // 内容形态是「单根键 = 这份配置的名字」，所以类型要照着这个形状声明——
    // 客户端拿到的就是整份文档，不是把根键剥掉后的内层。
    #[derive(Debug, serde::Deserialize)]
    struct Conn {
        host: String,
        port: u16,
    }
    #[derive(Debug, serde::Deserialize)]
    struct Doc {
        db: Conn,
    }
    let doc: Doc = client
        .get_as(key)
        .await
        .expect("类型化读取失败")
        .expect("配置应存在");
    assert_eq!(doc.db.host, "redis.internal");
    assert_eq!(doc.db.port, 6379);

    // 不存在的 key 不是错误：两个读接口都回 None
    assert!(client.get("nope").await.expect("读取失败").is_none());
    assert!(
        client
            .get_as::<Conn>("nope")
            .await
            .expect("读取失败")
            .is_none()
    );

    server.abort();
    namespace::delete(&db, &crate::testdb::meta(), &ns.id)
        .await
        .ok();
}

/// 订阅：首帧当前值，改内容推新版本，删除推「空内容」。
#[tokio::test]
async fn watch_streams_changes_and_deletion() {
    let db = testdb::db().await;
    let ns = namespace::create(
        &db,
        &crate::testdb::meta(),
        &space_name("watch"),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");
    let (addr, server) = testdb::grpc_face(db.clone(), true).await;
    let token = testdb::data_plane_token(&db, &ns.id).await;
    let publisher = xdsd_store::redis::config_events::Publisher::connect(&redis_url())
        .await
        .expect("连接 Redis 失败");
    let client = Client::builder(format!("http://{addr}"))
        .token(&token)
        .connect()
        .await
        .expect("连接失败");

    let key = "app";
    let record = xdsd_store::config::create(
        &db,
        &crate::testdb::meta(),
        &ns.id,
        &crate::testdb::doc(&key, "mode: v1\n"),
        None,
        None,
    )
    .await
    .expect("建配置失败");

    let mut watcher = client.watch(key).await.expect("订阅失败");
    let first = next(&mut watcher).await;
    assert_eq!(first.kind, Kind::Config);
    assert!(first.payload.contains("v1"), "{}", first.payload);

    // 改内容 → 新版本
    xdsd_store::config::update(
        &db,
        &crate::testdb::meta(),
        &record.id,
        record.rev,
        &crate::testdb::doc(&key, "mode: v2\n"),
    )
    .await
    .expect("更新失败");
    publisher.publish(&ns.id).await.expect("发布事件失败");
    let second = next(&mut watcher).await;
    assert!(
        second.version > first.version,
        "版本应前进：{} -> {}",
        first.version,
        second.version
    );
    assert!(second.payload.contains("v2"), "{}", second.payload);

    // 删除 → 空内容，客户端据此清缓存
    xdsd_store::config::delete(&db, &crate::testdb::meta(), &record.id)
        .await
        .expect("删除失败");
    publisher.publish(&ns.id).await.expect("发布事件失败");
    let gone = next(&mut watcher).await;
    assert!(gone.is_absent(), "删除应表现为不存在");
    assert!(gone.payload.is_empty());

    drop(watcher);
    server.abort();
    namespace::delete(&db, &crate::testdb::meta(), &ns.id)
        .await
        .ok();
}

/// 注册：实例真实落到 Redis、心跳真的在续期、注销与 Drop 都能让它消失。
#[tokio::test]
async fn register_heartbeats_and_deregisters() {
    let db = testdb::db().await;
    let ns = namespace::create(
        &db,
        &crate::testdb::meta(),
        &space_name("reg"),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");
    // 心跳压到下限：TTL 3 秒，进程若不续期几秒内就掉，不必等 30 秒
    let (addr, server) = testdb::grpc_face_with_heartbeat(db.clone(), true, 1_000).await;
    let token = testdb::data_plane_token(&db, &ns.id).await;
    let client = Client::builder(format!("http://{addr}"))
        .token(&token)
        .connect()
        .await
        .expect("连接失败");

    // 显式给身份：默认值取宿主名，但测试环境（macOS 未 export HOSTNAME、无 /proc）
    // 取不到，控制面会按「必填」拒绝——这正是期望行为，所以这里自己给
    let handle = client
        .register(
            Registration::new("orders", "10.0.0.9:8080")
                .with_instance_key("pod-sdk-test")
                .with_tags(["zone=a"]),
        )
        .await
        .expect("注册失败");
    // 服务端只回 hash（12 位十六进制）：原文不进存储，SDK 拿到的是可以用于心跳的值
    let key = handle.instance_key();
    assert_eq!(key.len(), 12, "身份应是 12 位 hash，实际 {key}");
    assert!(key.chars().all(|c| c.is_ascii_hexdigit()), "{key}");
    assert!(handle.ttl_secs() >= 3, "TTL = 3 × 心跳");

    // 等超过一个 TTL：只有心跳在续期，实例才还在
    tokio::time::sleep(Duration::from_secs(5)).await;
    let instances = alive(&ns.id, "orders").await;
    assert!(
        instances.iter().any(|id| id == &key),
        "心跳没有续期，实例已过期：{instances:?}"
    );

    // 立即摘除
    handle.deregister().await.expect("注销失败");
    assert!(
        alive(&ns.id, "orders").await.is_empty(),
        "注销后不该再有实例"
    );

    // 重复注销安全
    handle.deregister().await.expect("重复注销应安全");

    // 丢弃即停：重新注册后丢掉句柄，等 TTL 到期实例自己消失
    let dropped = client
        .register(Registration::new("orders", "10.0.0.9:8080").with_instance_key("pod-dropped"))
        .await
        .expect("注册失败");
    let dropped_id = dropped.instance_key();
    assert_eq!(alive(&ns.id, "orders").await.len(), 1);
    drop(dropped);
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(
        !alive(&ns.id, "orders").await.contains(&dropped_id),
        "句柄丢弃后心跳停止，实例应在 TTL 内过期"
    );

    server.abort();
    namespace::delete(&db, &crate::testdb::meta(), &ns.id)
        .await
        .ok();
}

/// 同一空间的两个订阅：一次变更，两边都要收到。
///
/// Redis 侧只该有一条订阅（由分发器的单测保证），这里验证扇出没漏、版本一致。
#[tokio::test]
async fn two_watchers_in_one_space_both_receive() {
    let db = testdb::db().await;
    let ns = namespace::create(
        &db,
        &crate::testdb::meta(),
        &space_name("fanout"),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");
    let (addr, server) = testdb::grpc_face(db.clone(), true).await;
    let token = testdb::data_plane_token(&db, &ns.id).await;
    let publisher = xdsd_store::redis::config_events::Publisher::connect(&redis_url())
        .await
        .expect("连接 Redis 失败");
    let client = Client::builder(format!("http://{addr}"))
        .token(&token)
        .connect()
        .await
        .expect("连接失败");

    let key = "app";
    let record = xdsd_store::config::create(
        &db,
        &crate::testdb::meta(),
        &ns.id,
        &crate::testdb::doc(&key, "mode: v1\n"),
        None,
        None,
    )
    .await
    .expect("建配置失败");

    let mut first = client.watch(key).await.expect("订阅失败");
    let mut second = client.watch(key).await.expect("订阅失败");
    let first_a = next(&mut first).await;
    let first_b = next(&mut second).await;
    assert_eq!(first_a.version, first_b.version, "首帧应一致");

    xdsd_store::config::update(
        &db,
        &crate::testdb::meta(),
        &record.id,
        record.rev,
        &crate::testdb::doc(&key, "mode: v2\n"),
    )
    .await
    .expect("更新失败");
    publisher.publish(&ns.id).await.expect("发布事件失败");

    let second_a = next(&mut first).await;
    let second_b = next(&mut second).await;
    assert!(second_a.payload.contains("v2"), "{}", second_a.payload);
    assert!(second_b.payload.contains("v2"), "{}", second_b.payload);
    assert_eq!(
        second_a.version, second_b.version,
        "共享一条事件流，两边看到的版本应一致"
    );

    drop(first);
    drop(second);
    server.abort();
    namespace::delete(&db, &crate::testdb::meta(), &ns.id)
        .await
        .ok();
}

/// 空间删除：Redis 清场会把事件流这个键一起删掉，订阅链路要能接着工作；
/// 而且最终结果必须是 `NOT_FOUND` 而不是「空配置」——客户端据此结束订阅，
/// 不会挂在那儿每 30 秒查一次空库。
#[tokio::test]
async fn namespace_deletion_ends_subscriptions_with_not_found() {
    let db = testdb::db().await;
    let ns = namespace::create(
        &db,
        &crate::testdb::meta(),
        &space_name("del"),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");
    let (addr, server) = testdb::grpc_face(db.clone(), true).await;
    let token = testdb::data_plane_token(&db, &ns.id).await;
    let publisher = xdsd_store::redis::config_events::Publisher::connect(&redis_url())
        .await
        .expect("连接 Redis 失败");
    let client = Client::builder(format!("http://{addr}"))
        .token(&token)
        .connect()
        .await
        .expect("连接失败");

    let key = "app";
    xdsd_store::config::create(
        &db,
        &crate::testdb::meta(),
        &ns.id,
        &crate::testdb::doc(&key, "mode: v1\n"),
        None,
        None,
    )
    .await
    .expect("建配置失败");
    let mut watcher = client.watch(key).await.expect("订阅失败");
    let first = next(&mut watcher).await;
    assert!(!first.is_absent(), "{}", first.payload);

    // 先发一次事件把键建出来，否则清场时没有东西可删
    publisher.publish(&ns.id).await.expect("发布失败");

    // 删除的两半：Redis 清场（连 config-events 这个键一起）+ 库里级联
    let purge = xdsd_store::redis::purge::Channel::connect(&redis_url())
        .await
        .expect("连接 Redis 失败");
    let removed = purge.purge(&ns.id).await.expect("清场失败");
    assert!(removed > 0, "清场应删掉事件流等键");
    namespace::delete(&db, &crate::testdb::meta(), &ns.id)
        .await
        .expect("删空间失败");

    // 键被删了，之后的事件会让 Redis 重建它：订阅者要能继续收到，而不是卡住
    publisher.publish(&ns.id).await.expect("发布失败");

    let outcome = timeout(Duration::from_secs(5), watcher.next())
        .await
        .expect("等待推送超时")
        .expect("订阅不该静默结束");
    let error = outcome.expect_err("空间不存在应报错，而不是返回空配置");
    match &error {
        Error::Rpc { source, .. } => {
            assert_eq!(source.code(), Code::NotFound, "{error}");
        }
        other => panic!("期望 NOT_FOUND，得到 {other}"),
    }

    // 流已经结束
    assert!(
        timeout(Duration::from_secs(2), watcher.next())
            .await
            .expect("超时")
            .is_none(),
        "报错之后流应当结束"
    );

    server.abort();
}

/// 某服务当前存活的实例 ID。
async fn alive(namespace_id: &str, service: &str) -> Vec<String> {
    let mut registry = registry().await;
    registry
        .snapshot(namespace_id)
        .await
        .expect("取快照失败")
        .services
        .get(service)
        .map(|instances| {
            instances
                .iter()
                .map(|instance| instance.instance_key.clone())
                .collect()
        })
        .unwrap_or_default()
}
