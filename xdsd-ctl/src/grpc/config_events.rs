//! 配置变更事件的进程内分发。
//!
//! **一个空间一条 Redis 订阅**，空间内的所有订阅者共享它。事件到达后按空间
//! 扇出到各自的等待者。
//!
//! 为什么不给每个订阅各开一条：`XREAD BLOCK` 独占连接，订阅数直接等于 Redis
//! 连接数（3000 个订阅 = 3000 条连接，逼近 Redis 默认的 `maxclients`）。而且
//! 每个新读者都从流头开始读（`last_id = "0"`），多个订阅同时建流会把同一段
//! 事件重放多遍。
//!
//! 用 `watch` 而不是 `broadcast`：`send_replace` 只改版本号并唤醒等待者，
//! 连续多个事件在消费端自然合并成一次「有变化」，正好对上「事件只是叫醒信号、
//! 内容永远从库里重读」的语义。
//!
//! 最后一个订阅者离开后，reader 会退出并从表里摘掉自己——不留下空转的连接。

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;
use tracing::warn;
use xdsd_store::redis::events::EventStream;

/// 事件流断开后的重连间隔。
const RETRY: Duration = Duration::from_secs(1);

/// 空间 id → 该空间的变更信号。
type Spaces = Arc<Mutex<HashMap<String, Arc<watch::Sender<()>>>>>;

/// 配置变更的分发器。整个进程一个，可跨任务共享。
pub struct ConfigEvents {
    redis_url: String,
    spaces: Spaces,
}

impl ConfigEvents {
    pub fn new(redis_url: impl Into<String>) -> Self {
        Self {
            redis_url: redis_url.into(),
            spaces: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 订阅某空间的变更。返回的接收者丢弃即退订。
    ///
    /// 该空间第一个订阅者到达时启动 reader，之后所有订阅者复用同一条。
    pub fn subscribe(&self, namespace_id: &str) -> watch::Receiver<()> {
        let mut spaces = lock(&self.spaces);
        if let Some(sender) = spaces.get(namespace_id) {
            return sender.subscribe();
        }

        let (sender, _) = watch::channel(());
        let sender = Arc::new(sender);
        // 先把接收者占上再 spawn：否则 reader 第一轮就可能判定「无人订阅」而退出
        let receiver = sender.subscribe();
        spaces.insert(namespace_id.to_string(), Arc::clone(&sender));
        tokio::spawn(drive(
            self.redis_url.clone(),
            namespace_id.to_string(),
            Arc::clone(&sender),
            Arc::clone(&self.spaces),
        ));
        receiver
    }

    /// 还有订阅者的空间数，等于 Redis 订阅连接数。
    #[cfg(test)]
    fn reading_spaces(&self) -> usize {
        lock(&self.spaces).len()
    }
}

impl std::fmt::Debug for ConfigEvents {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigEvents")
            .field("spaces", &lock(&self.spaces).len())
            .finish()
    }
}

/// reader：开流、读事件、扇出，断了重连。
async fn drive(url: String, namespace_id: String, sender: Arc<watch::Sender<()>>, spaces: Spaces) {
    loop {
        if retire(&spaces, &namespace_id, &sender) {
            return;
        }

        match EventStream::open_config(&url, &namespace_id).await {
            Ok(mut stream) => loop {
                match stream.wait().await {
                    Ok(true) => {
                        sender.send_replace(());
                    }
                    // 阻塞超时、没有事件
                    Ok(false) => {}
                    Err(err) => {
                        warn!(
                            namespace = %namespace_id,
                            error = %err,
                            "配置事件流读取失败，准备重连"
                        );
                        break;
                    }
                }
                if retire(&spaces, &namespace_id, &sender) {
                    return;
                }
            },
            Err(err) => {
                warn!(
                    namespace = %namespace_id,
                    error = %err,
                    "配置事件流连接失败，稍后重试"
                );
                tokio::time::sleep(RETRY).await;
            }
        }
    }
}

/// 没有订阅者时把自己从表里摘掉。
///
/// 判定与移除必须在同一把锁内完成：否则「刚判定无人订阅」与「新订阅者复用
/// 这个 sender」会撞在一起，新订阅者会挂在一个没人读的信号上，只能等兜底重读。
fn retire(spaces: &Spaces, namespace_id: &str, me: &Arc<watch::Sender<()>>) -> bool {
    let mut spaces = lock(spaces);
    let is_me = spaces
        .get(namespace_id)
        .is_some_and(|sender| Arc::ptr_eq(sender, me));
    if is_me && me.receiver_count() == 0 {
        spaces.remove(namespace_id);
        return true;
    }
    false
}

fn lock(spaces: &Spaces) -> std::sync::MutexGuard<'_, HashMap<String, Arc<watch::Sender<()>>>> {
    match spaces.lock() {
        Ok(guard) => guard,
        // 中毒只可能来自别的持有者 panic，表本身仍然可用
        Err(poisoned) => poisoned.into_inner(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::time::Duration;

    use tokio::time::timeout;
    use xdsd_store::redis::config_events::Publisher;

    /// 唯一空间名：测试库共享，且事件键有 7 天存活期。
    fn space(tag: &str) -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        format!("t-bus-{tag}-{}-{nanos}", std::process::id())
    }

    fn redis_url() -> String {
        std::env::var(crate::REDIS_URL_KEY).expect("测试需要 REDIS_URL")
    }

    /// 同空间多个订阅共用一条 reader；一个事件唤醒全部；别的空间不受影响。
    #[tokio::test]
    async fn one_reader_per_space_feeds_every_subscriber() {
        let url = redis_url();
        let bus = ConfigEvents::new(&url);
        let first_space = space("shared");
        let other_space = space("other");

        let mut a = bus.subscribe(&first_space);
        let mut b = bus.subscribe(&first_space);
        assert_eq!(bus.reading_spaces(), 1, "同空间只该有一条 Redis 订阅");

        let mut c = bus.subscribe(&other_space);
        assert_eq!(bus.reading_spaces(), 2, "不同空间各一条");

        let publisher = Publisher::connect(&url).await.expect("连接 Redis 失败");
        publisher.publish(&first_space).await.expect("发布失败");

        timeout(Duration::from_secs(5), a.changed())
            .await
            .expect("订阅者 A 等超时")
            .expect("订阅者 A 的通道已关闭");
        timeout(Duration::from_secs(5), b.changed())
            .await
            .expect("订阅者 B 等超时")
            .expect("订阅者 B 的通道已关闭");
        assert!(
            timeout(Duration::from_millis(300), c.changed())
                .await
                .is_err(),
            "别的空间不该被唤醒"
        );

        drop(a);
        drop(b);
        drop(c);

        // reader 在阻塞读里最多待 1 秒，再给一拍余量
        tokio::time::sleep(Duration::from_millis(2_500)).await;
        assert_eq!(
            bus.reading_spaces(),
            0,
            "没人订阅后 reader 应退出，不留空转连接"
        );
    }

    /// 一个读者仍在时，新订阅者复用同一条流；先走一个不影响剩下的。
    #[tokio::test]
    async fn subscriber_leaving_keeps_reader_alive() {
        let url = redis_url();
        let bus = ConfigEvents::new(&url);
        let namespace = space("partial");

        let mut keep = bus.subscribe(&namespace);
        let leaving = bus.subscribe(&namespace);
        assert_eq!(bus.reading_spaces(), 1);

        drop(leaving);
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert_eq!(bus.reading_spaces(), 1, "还有订阅者时 reader 不该退出");

        publisher_publish(&url, &namespace).await;
        timeout(Duration::from_secs(5), keep.changed())
            .await
            .expect("留下的订阅者应收到信号")
            .expect("通道已关闭");
    }

    async fn publisher_publish(url: &str, namespace: &str) {
        Publisher::connect(url)
            .await
            .expect("连接 Redis 失败")
            .publish(namespace)
            .await
            .expect("发布失败");
    }
}
