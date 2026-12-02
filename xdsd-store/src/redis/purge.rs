//! 空间删除时的 Redis 清场。
//!
//! 一个空间在 Redis 里的键全部以 `xdsd:{ns}:` 开头，但**服务名与实例 id 不可知**
//! （它们由客户端决定），所以没法逐个拼键名删干净。这里按已知的索引关系枚举：
//!
//! ```text
//! services (SET 服务名) → 每个服务的 idx (SET 实例 id) → 每个实例的详情 HASH
//! ```
//!
//! 不用 `SCAN`：Cluster 下 `SCAN` 只扫当前节点，而同一空间的键虽然落在同一个
//! slot，扫哪个节点却不可控；按列表删则每条命令都由 hash tag 路由，行为一致。
//!
//! **必须在空间被标记 `deleting` 之后调用**：那时 RPC 入口已经拒绝新注册，
//! 枚举期间不会有新键冒出来（已在跑的实例心跳会重新 `SADD` 索引，所以顺序是
//! 「先标 deleting → 等数据面收敛 → 再清」）。

use redis::AsyncCommands;
use redis::aio::ConnectionManager;

use crate::redis::keys;

/// 一批管道里最多塞多少条命令，避免单次请求过大。
const CHUNK: usize = 256;

/// 清掉一个空间在 Redis 里的全部键，返回**实际删除**的键数量。
///
/// 幂等：键不存在时命令返回 0，重复调用不会报错。
pub async fn purge_namespace(
    conn: &mut ConnectionManager,
    namespace_id: &str,
) -> redis::RedisResult<u64> {
    let mut deleted: u64 = 0;

    // 1. 服务名清单（空空间就是空集合，不报错）
    // 服务集合是 hash（field = 服务名，value = 服务 id），只取名字
    let services: Vec<String> = conn.hkeys(keys::services(namespace_id)).await?;

    // 2. 每个服务：删实例详情，再删索引
    for service in &services {
        let index_key = keys::service_index(namespace_id, service);
        let instances: Vec<String> = conn.smembers(&index_key).await?;

        for chunk in instances.chunks(CHUNK) {
            let mut pipe = redis::pipe();
            for instance_id in chunk {
                pipe.cmd("DEL")
                    .arg(keys::instance(namespace_id, service, instance_id));
            }
            let counts: Vec<i64> = pipe.query_async(conn).await?;
            deleted += counts.iter().sum::<i64>() as u64;
        }

        let removed: i64 = conn.del(&index_key).await?;
        deleted += removed as u64;
    }

    // 3. 空间级单例键：服务名集合与两条事件流
    for key in [
        keys::services(namespace_id),
        keys::events(namespace_id),
        keys::config_events(namespace_id),
    ] {
        let removed: i64 = conn.del(&key).await?;
        deleted += removed as u64;
    }

    Ok(deleted)
}

/// 清场通道：控制面只拿这个类型，不直接碰 redis 客户端与连接串。
#[derive(Clone)]
pub struct Channel {
    conn: ConnectionManager,
}

impl Channel {
    pub async fn connect(url: &str) -> redis::RedisResult<Self> {
        let client = redis::Client::open(url)?;
        Ok(Self {
            conn: client.get_connection_manager().await?,
        })
    }

    /// 清掉一个空间在 Redis 里的全部键，返回实际删除的键数量。
    pub async fn purge(&self, namespace_id: &str) -> redis::RedisResult<u64> {
        let mut conn = self.conn.clone();
        purge_namespace(&mut conn, namespace_id).await
    }

    /// 清点这个空间在 Redis 里还有多少键（进度里给「还剩多少」用，不删任何东西）。
    ///
    /// 返回的是**真实存在**的键数，不是估算：清场之后必须是全零，这条性质
    /// 也是测试与控制面「清干净了没有」的唯一判据（调用方不必自己拿 redis 客户端）。
    pub async fn inspect(&self, namespace_id: &str) -> redis::RedisResult<KeyCount> {
        let mut conn = self.conn.clone();
        // 服务集合是 hash（field = 服务名，value = 服务 id），只取名字
        let services: Vec<String> = conn.hkeys(keys::services(namespace_id)).await?;

        // 候选键：3 个空间级单例 + 每个服务的索引 + 每个实例的详情
        let mut candidates = vec![
            keys::services(namespace_id),
            keys::events(namespace_id),
            keys::config_events(namespace_id),
        ];
        let mut instances = 0u64;
        for service in &services {
            candidates.push(keys::service_index(namespace_id, service));
            let ids: Vec<String> = conn
                .smembers(keys::service_index(namespace_id, service))
                .await?;
            instances += ids.len() as u64;
            for instance_id in &ids {
                candidates.push(keys::instance(namespace_id, service, instance_id));
            }
        }

        // 逐个 EXISTS 确认存在性（管道分批，避免单次请求过大）
        let mut keys = 0u64;
        for chunk in candidates.chunks(CHUNK) {
            let mut pipe = redis::pipe();
            for key in chunk {
                pipe.cmd("EXISTS").arg(key);
            }
            let hits: Vec<i64> = pipe.query_async(&mut conn).await?;
            keys += hits.into_iter().filter(|hit| *hit == 1).count() as u64;
        }

        Ok(KeyCount {
            services: services.len() as u64,
            instances,
            keys,
        })
    }
}

/// 一个空间在 Redis 里的规模。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct KeyCount {
    pub services: u64,
    pub instances: u64,
    /// 真实存在的键数（服务集合 + 两条流 + 索引 + 实例详情）。清场后必须是 0
    pub keys: u64,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redis::registry::{RegisterInput, Registry};

    /// 真 Redis：两个服务三个实例，清场后一个键都不剩。
    #[tokio::test]
    async fn purge_removes_every_key_of_the_space() {
        let url = std::env::var("REDIS_URL").expect("测试需要 REDIS_URL");
        let namespace = format!("t-purge-{}", std::process::id());
        let mut registry = Registry::connect(&url).await.expect("连接 Redis 失败");

        for (service, instance) in [("orders", "i-1"), ("orders", "i-2"), ("payments", "i-3")] {
            registry
                .register(&RegisterInput {
                    namespace_id: &namespace,
                    service,
                    service_id: "",
                    instance_key: instance,
                    client_addr: "",
                    endpoint: "10.0.0.1:8080",
                    health_check_url: "",
                    weight: 1,
                    tags: &[],
                    heartbeat_ms: 10_000,
                })
                .await
                .expect("注册失败");
        }
        let mut conn = redis::Client::open(url.as_str())
            .expect("解析 REDIS_URL 失败")
            .get_connection_manager()
            .await
            .expect("连接 Redis 失败");
        // 清点：3 个详情 + 2 个索引 + 服务集合 + 事件流
        let channel = Channel::connect(&url).await.expect("连接清场通道失败");
        assert_eq!(
            channel.inspect(&namespace).await.expect("清点失败").keys,
            7,
            "清点应给出真实存在的键数"
        );

        let report = purge_namespace(&mut conn, &namespace)
            .await
            .expect("清场失败");
        assert_eq!(report, 7, "应删掉 7 个键，实际 {report}");

        let mut cmd = redis::cmd("EXISTS");
        for key in [
            keys::services(&namespace),
            keys::events(&namespace),
            keys::config_events(&namespace),
            keys::service_index(&namespace, "orders"),
            keys::service_index(&namespace, "payments"),
            keys::instance(&namespace, "orders", "i-1"),
            keys::instance(&namespace, "orders", "i-2"),
            keys::instance(&namespace, "payments", "i-3"),
        ] {
            cmd.arg(key);
        }
        let exists: i64 = cmd.query_async(&mut conn).await.expect("检查失败");
        assert_eq!(exists, 0, "清场后不该还有该空间的键");

        // 清点也必须是零：这是「清干净了没有」的唯一判据
        let left = channel.inspect(&namespace).await.expect("清点失败");
        assert_eq!(left, KeyCount::default(), "清场后不该还有键");

        // 幂等：再清一次删 0 个键，不报错
        assert_eq!(
            purge_namespace(&mut conn, &namespace)
                .await
                .expect("重复清场失败"),
            0
        );
    }
}
