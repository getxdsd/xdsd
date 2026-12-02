//! 注册变更事件流：只回答「这个空间刚有变更」，事件内容不参与快照构建。
//!
//! 每个空间用一条专属连接：`XREAD BLOCK` 会独占连接，不能与注册、快照读共用。

use redis::AsyncCommands;
use redis::aio::MultiplexedConnection;
use redis::streams::{StreamReadOptions, StreamReadReply};
use redis::{AsyncConnectionConfig, Client};

use crate::redis::keys;

/// 一次阻塞读的等待上限。超时返回，调用方借此检查退出信号与连接健康。
const BLOCK_MS: usize = 1_000;
/// 单次最多取多少条事件：事件只用于触发刷新，多取无益。
const COUNT: usize = 16;

/// 某个空间的事件流读取器。
pub struct EventStream {
    conn: MultiplexedConnection,
    key: String,
    /// 下一次读取的起点。首次用 `0` 而不是 `$`：`$` 只认「发出 XREAD 之后」的新事件，
    /// 打开连接与第一次读取之间发生的变更会被漏掉；从头读最多多触发一次刷新。
    last_id: String,
}

impl EventStream {
    /// 注册变更事件流。
    pub async fn open(url: &str, namespace_id: &str) -> redis::RedisResult<Self> {
        Self::open_key(url, keys::events(namespace_id)).await
    }

    /// 配置变更事件流（业务配置 / 组合 / 密钥的写操作）。
    pub async fn open_config(url: &str, namespace_id: &str) -> redis::RedisResult<Self> {
        Self::open_key(url, keys::config_events(namespace_id)).await
    }

    async fn open_key(url: &str, key: String) -> redis::RedisResult<Self> {
        let client = Client::open(url)?;
        // 默认响应超时 500ms，比阻塞读短，会把每次等待都判成读失败
        let config = AsyncConnectionConfig::new().set_response_timeout(None);
        let conn = client
            .get_multiplexed_async_connection_with_config(&config)
            .await?;
        Ok(Self {
            conn,
            key,
            last_id: "0".to_string(),
        })
    }

    /// 阻塞等待新事件：`true` = 有新事件，`false` = 等待超时（无事件）。
    ///
    /// 只关心「有没有」，事件内容不解析——快照永远从活性数据重新构建。
    pub async fn wait(&mut self) -> redis::RedisResult<bool> {
        let opts = StreamReadOptions::default().block(BLOCK_MS).count(COUNT);
        let reply: Option<StreamReadReply> = self
            .conn
            .xread_options(&[&self.key], &[&self.last_id], &opts)
            .await?;

        let Some(reply) = reply else {
            return Ok(false);
        };

        let mut seen = false;
        for stream in reply.keys {
            for entry in stream.ids {
                self.last_id = entry.id;
                seen = true;
            }
        }
        Ok(seen)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::redis::registry::{RegisterInput, Registry};

    /// 真 Redis：注册一个新实例会写一条事件，读取器必须看到。
    #[tokio::test]
    async fn register_produces_event() {
        let url = std::env::var("REDIS_URL").expect("测试需要 REDIS_URL");
        let namespace = format!("t-events-{}", std::process::id());

        // 先打开（起点 `$`），再产生事件，才能证明读到的是新事件
        let mut stream = EventStream::open(&url, &namespace)
            .await
            .expect("打开事件流失败");

        let mut registry = Registry::connect(&url).await.expect("连接 Redis 失败");
        registry
            .register(&RegisterInput {
                namespace_id: &namespace,
                service: "orders",
                service_id: "",
                instance_key: "i-1",
                client_addr: "",
                endpoint: "10.0.0.1:8080",
                health_check_url: "",
                weight: 1,
                tags: &[],
                heartbeat_ms: 10_000,
            })
            .await
            .expect("注册失败");

        let seen = tokio::time::timeout(std::time::Duration::from_secs(5), stream.wait())
            .await
            .expect("读取事件超时")
            .expect("读取事件失败");
        assert!(seen, "注册应产生一条事件");
    }

    /// 没有变更时不能凭空报警：一次超时读必须返回 `false`。
    #[tokio::test]
    async fn quiet_namespace_times_out() {
        let url = std::env::var("REDIS_URL").expect("测试需要 REDIS_URL");
        let namespace = format!("t-events-quiet-{}", std::process::id());
        let mut stream = EventStream::open(&url, &namespace)
            .await
            .expect("打开事件流失败");

        let seen = stream.wait().await.expect("读取事件失败");
        assert!(!seen, "没有事件时应超时返回 false");
    }
}
