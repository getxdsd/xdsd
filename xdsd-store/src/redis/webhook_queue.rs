//! Webhook outbox 的 Redis Streams 唤醒队列。
//!
//! PostgreSQL 仍是投递状态与重试时间的权威来源；Stream 只负责让其他进程
//! 及时发现新增工作，消息消费后即可确认。消息丢失或 Redis 暂不可用时，
//! 调用方仍可通过 outbox 对账恢复。

use std::time::Duration;

use redis::aio::{ConnectionManager, MultiplexedConnection};
use redis::streams::{StreamMaxlen, StreamReadReply};
use redis::{AsyncCommands, AsyncConnectionConfig, Client, RedisResult};
use tokio::sync::Mutex;

use crate::redis::keys;

const GROUP: &str = "webhook-workers";
// 共用逻辑 consumer 名称，使新进程能读取上个进程遗留的 pending 消息。
// 并发重复唤醒由 PostgreSQL 的领取租约去重。
const CONSUMER: &str = "xdsd-ctl";
const MAXLEN: usize = 10_000;
const COUNT: usize = 64;

/// Webhook Redis Stream 发布器与消费者。
///
/// 发布走 `ConnectionManager`（断线自动重连）；阻塞读必须用 `MultiplexedConnection`
/// （连接管理器会把长时间阻塞的命令当成死连接踢掉），所以读连接在出错后丢弃，
/// 下一次 `wait` 重新建立——Redis 重启不能让唤醒通道永久失效。
pub struct WebhookQueue {
    client: Client,
    publisher: ConnectionManager,
    reader: Mutex<Option<MultiplexedConnection>>,
    key: String,
}

impl WebhookQueue {
    pub async fn connect(url: &str) -> RedisResult<Self> {
        let client = Client::open(url)?;
        let publisher = client.get_connection_manager().await?;
        let key = keys::webhook_queue();
        let reader = open_reader(&client, &key).await?;

        Ok(Self {
            client,
            publisher,
            reader: Mutex::new(Some(reader)),
            key,
        })
    }

    /// 发布一个轻量唤醒信号。投递记录必须先成功写入 PostgreSQL。
    pub async fn publish(&self) -> RedisResult<()> {
        let mut conn = self.publisher.clone();
        let _: String = conn
            .xadd_maxlen(
                &self.key,
                StreamMaxlen::Approx(MAXLEN),
                "*",
                &[("wake", "1")],
            )
            .await?;
        Ok(())
    }

    /// 阻塞等待唤醒信号，确认已读消息后返回。pending 先于新消息处理。
    pub async fn wait(&self, timeout: Duration) -> RedisResult<bool> {
        let mut reader = self.reader.lock().await;
        if reader.is_none() {
            *reader = Some(open_reader(&self.client, &self.key).await?);
        }
        let conn = reader.as_mut().expect("读者连接刚补上");
        let result = self.read_once(conn, timeout).await;
        if result.is_err() {
            *reader = None;
        }
        result
    }

    async fn read_once(
        &self,
        conn: &mut MultiplexedConnection,
        timeout: Duration,
    ) -> RedisResult<bool> {
        if let Some(reply) = read_group(conn, &self.key, "0", None).await? {
            if acknowledge(conn, &self.key, reply).await? {
                return Ok(true);
            }
        }

        let block_ms = timeout.as_millis().clamp(1, usize::MAX as u128) as usize;
        let Some(reply) = read_group(conn, &self.key, ">", Some(block_ms)).await? else {
            return Ok(false);
        };
        acknowledge(conn, &self.key, reply).await
    }
}

/// 建一条不设响应超时的阻塞读连接，并确保消费组存在。
async fn open_reader(client: &Client, key: &str) -> RedisResult<MultiplexedConnection> {
    let config = AsyncConnectionConfig::new().set_response_timeout(None);
    let mut conn = client
        .get_multiplexed_async_connection_with_config(&config)
        .await?;
    ensure_group(&mut conn, key).await?;
    Ok(conn)
}

async fn ensure_group(conn: &mut impl redis::aio::ConnectionLike, key: &str) -> RedisResult<()> {
    let result: RedisResult<String> = redis::cmd("XGROUP")
        .arg("CREATE")
        .arg(key)
        .arg(GROUP)
        .arg("0")
        .arg("MKSTREAM")
        .query_async(conn)
        .await;
    match result {
        Ok(_) => Ok(()),
        Err(err) if err.to_string().contains("BUSYGROUP") => Ok(()),
        Err(err) => Err(err),
    }
}

async fn read_group(
    conn: &mut MultiplexedConnection,
    key: &str,
    id: &str,
    block_ms: Option<usize>,
) -> RedisResult<Option<StreamReadReply>> {
    let mut command = redis::cmd("XREADGROUP");
    command
        .arg("GROUP")
        .arg(GROUP)
        .arg(CONSUMER)
        .arg("COUNT")
        .arg(COUNT);
    if let Some(block_ms) = block_ms {
        command.arg("BLOCK").arg(block_ms);
    }
    command.arg("STREAMS").arg(key).arg(id);
    command.query_async(conn).await
}

async fn acknowledge(
    conn: &mut MultiplexedConnection,
    key: &str,
    reply: StreamReadReply,
) -> RedisResult<bool> {
    let ids = reply
        .keys
        .into_iter()
        .flat_map(|stream| stream.ids.into_iter().map(|entry| entry.id))
        .collect::<Vec<_>>();
    if ids.is_empty() {
        return Ok(false);
    }

    let mut pipeline = redis::pipe();
    pipeline.atomic();
    for id in ids {
        pipeline.cmd("XACK").arg(key).arg(GROUP).arg(&id).ignore();
        pipeline.cmd("XDEL").arg(key).arg(id).ignore();
    }
    let _: () = pipeline.query_async(conn).await?;
    Ok(true)
}
