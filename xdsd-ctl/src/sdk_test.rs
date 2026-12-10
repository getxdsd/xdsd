//! SDK 全链路用例：真 PostgreSQL + 真 Redis + 进程内 gRPC 面。
//!
//! 这里验证的是 SDK 与控制面的**契约**——令牌怎么带、归属怎么定、配置下发的
//! 内容长什么样、注册与注销在服务端留下什么痕迹。SDK 自己的纯逻辑（令牌来源、
//! 快照映射、间隔推导）在 `xdsd-rust` 内单测，不在这里重复。

use std::time::Duration;

use tokio::time::timeout;
use tonic::Code;
use xdsd::{Client, Config, Error, TokenError};
use xdsd_store::namespace;

use crate::testdb;

/// 空间名带 pid 与标签：测试库是共享的，同名会撞唯一约束。
fn space_name(tag: &str) -> String {
    format!("t-sdk-{tag}-{}", std::process::id())
}

fn redis_url() -> String {
    std::env::var(crate::REDIS_URL_KEY).expect("测试需要 REDIS_URL")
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
