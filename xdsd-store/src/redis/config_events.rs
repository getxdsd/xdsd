//! 配置变更事件：只回答「这个空间刚有配置变化」，事件内容不参与下发。
//!
//! 为什么不带 key：**一次变更的影响面不止那一个 key**——改 base 配置会改变引用
//! 它的组合的产出，改密钥会改变所有引用它的配置的解析结果。让订阅方按事件里的
//! key 过滤就得在这里反推影响面，迟早漏。所以事件只说「空间变了」，每个订阅者
//! 自己重读自己关心的 key，内容没变就不推。
//!
//! 同理也不带版本：版本是订阅方重读库时拿到的（`config_versions` 里那一行），
//! 事件里再塞一份只会多一个可能不一致的副本，还得为「删除」造一个假版本号。
//!
//! 流用 `MAXLEN ~` 截断：事件只是「尽快」的手段，丢了大不了等定时兜底。

use redis::AsyncCommands;
use redis::aio::MultiplexedConnection;
use redis::streams::StreamMaxlen;
use redis::{Client, RedisResult};

use crate::redis::keys;
use crate::redis::registry::DERIVED_TTL_SECS;

/// 保留的事件条数上限（近似）。每个订阅者打开时从头读一遍，必须有个上限。
const MAXLEN: usize = 1_024;

/// 事件发布器。持有一条 multiplexed 连接，可跨任务共享。
#[derive(Clone)]
pub struct Publisher {
    conn: MultiplexedConnection,
}

impl Publisher {
    pub async fn connect(url: &str) -> RedisResult<Self> {
        let client = Client::open(url)?;
        Ok(Self {
            conn: client.get_multiplexed_async_connection().await?,
        })
    }

    /// 记一次「该空间的配置变了」。写失败由调用方决定是告警还是忽略——
    /// 事件丢了只会让订阅方晚一点收敛（靠定时兜底），不该阻断写操作。
    pub async fn publish(&self, namespace_id: &str) -> RedisResult<()> {
        let mut conn = self.conn.clone();
        let key = keys::config_events(namespace_id);
        let _: String = conn
            .xadd_maxlen(&key, StreamMaxlen::Approx(MAXLEN), "*", &[("changed", "1")])
            .await?;
        // MAXLEN 管条数，TTL 管「空间长期没人写就整个释放」
        let _: i64 = conn.expire(&key, DERIVED_TTL_SECS).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redis::events::EventStream;

    /// 真 Redis：发布一条事件，配置事件流的读取器必须看到。
    #[tokio::test]
    async fn publish_is_visible_to_config_stream() {
        let url = std::env::var("REDIS_URL").expect("测试需要 REDIS_URL");
        let namespace = format!("t-config-events-{}", std::process::id());

        let mut stream = EventStream::open_config(&url, &namespace)
            .await
            .expect("打开配置事件流失败");
        let publisher = Publisher::connect(&url).await.expect("连接 Redis 失败");
        publisher.publish(&namespace).await.expect("发布失败");

        let seen = tokio::time::timeout(std::time::Duration::from_secs(5), stream.wait())
            .await
            .expect("读取事件超时")
            .expect("读取事件失败");
        assert!(seen, "发布应产生一条事件");

        // MAXLEN 只管条数，键本身还得有存活期：空间长期没人写就该整个释放
        let mut conn = redis::Client::open(url)
            .expect("解析 REDIS_URL 失败")
            .get_multiplexed_async_connection()
            .await
            .expect("连接 Redis 失败");
        let key = keys::config_events(&namespace);
        let ttl: i64 = redis::cmd("TTL")
            .arg(&key)
            .query_async(&mut conn)
            .await
            .expect("取 TTL 失败");
        assert!(
            ttl > 0 && ttl <= DERIVED_TTL_SECS,
            "配置事件流应有存活期，实际 {ttl}"
        );

        let _: i64 = redis::cmd("DEL")
            .arg(&key)
            .query_async(&mut conn)
            .await
            .expect("清理失败");
    }
}
