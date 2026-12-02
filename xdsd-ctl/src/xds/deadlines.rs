//! 到期闹钟：**本机算，本机醒**，不靠轮询。
//!
//! 实例的 TTL 是 ctl 自己下发的（`3 × 心跳`），所以「哪个空间最早什么时候到期」
//! 本来就在进程手里——没必要为此每隔几秒去问一遍 Redis 或数据库。这里就两样东西：
//!
//! - `deadlines`：实例键 → 到期时刻（真相，按实例去重，续约就地更新）；
//! - `heap`：只做「谁最先到点」的索引，允许有陈旧条目（续约前的旧时刻），
//!   弹出时用 `deadlines` 校验，过期的旧条目直接丢掉。
//!
//! 刷新循环据此 `sleep_until(最早到点)`：空闲时零查询，醒来时刻精确等于最早那个
//! 实例的到期时间。Redis 仍然是快照的存储与真相，这里只是**叫醒自己的闹钟**——
//! 醒了照样重读 Redis，所以闹钟偏早（陈旧条目）不会造成误判，只多一次廉价刷新。

use std::cmp::Reverse;
use std::collections::{BinaryHeap, HashMap};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::sync::Notify;

/// 一条到点记录。`Ord` 只比时刻，堆顶就是最早到期的那个。
#[derive(Debug, PartialEq, Eq)]
struct Entry {
    at: Instant,
    namespace_id: String,
    /// 实例键（`service/instance`）：同一个实例续约会更新 `deadlines` 里的时刻，
    /// 堆里的旧条目靠它认出来并丢弃。
    key: String,
}

impl Ord for Entry {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.at.cmp(&other.at)
    }
}

impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

/// 共享的到期闹钟。注册/续约时 `touch`，刷新循环 `next` + `take_due`。
#[derive(Debug, Default)]
pub struct Deadlines {
    inner: Mutex<Inner>,
    /// 有新条目时叫醒等待者：刷新循环可能正睡在一个「比新实例更晚」的时刻上
    wake: Notify,
}

#[derive(Debug, Default)]
struct Inner {
    /// 实例键 → (空间 id, 到期时刻)
    current: HashMap<String, (String, Instant)>,
    heap: BinaryHeap<Reverse<Entry>>,
}

impl Deadlines {
    pub fn new() -> Self {
        Self::default()
    }

    /// 记下（或续约）一个实例的到期时刻。
    ///
    /// 热路径调用（每次注册/心跳一次），只做一次 map 插入 + 一次堆插入，无 IO。
    pub fn touch(&self, namespace_id: &str, service: &str, instance_key: &str, ttl: Duration) {
        let at = Instant::now() + ttl;
        let key = format!("{service}/{instance_key}");
        {
            let mut inner = self.inner.lock().expect("到期闹钟锁中毒");
            inner
                .current
                .insert(key.clone(), (namespace_id.to_string(), at));
            inner.heap.push(Reverse(Entry {
                at,
                namespace_id: namespace_id.to_string(),
                key,
            }));
            // 陈旧条目太多就重排一次，防止长时间运行后堆无限长
            if inner.heap.len() > inner.current.len().saturating_mul(4) + 64 {
                inner.heap = inner
                    .current
                    .iter()
                    .map(|(key, (namespace_id, at))| {
                        Reverse(Entry {
                            at: *at,
                            namespace_id: namespace_id.clone(),
                            key: key.clone(),
                        })
                    })
                    .collect();
            }
        }
        self.wake.notify_one();
    }

    /// 最早到点时刻；没有实例时为 `None`。
    pub fn next(&self) -> Option<Instant> {
        let inner = self.inner.lock().expect("到期闹钟锁中毒");
        inner.heap.peek().map(|entry| entry.0.at)
    }

    /// 取出所有已到点的空间 id（去重）。陈旧条目顺手丢弃。
    pub fn take_due(&self, now: Instant) -> Vec<String> {
        let mut inner = self.inner.lock().expect("到期闹钟锁中毒");
        let mut due: Vec<String> = Vec::new();
        while let Some(Reverse(entry)) = inner.heap.peek() {
            if entry.at > now {
                break;
            }
            let Reverse(entry) = inner.heap.pop().expect("刚 peek 过");
            // 续约过的实例：这个时刻已经过时，丢掉即可
            let Some((namespace_id, at)) = inner.current.get(&entry.key) else {
                continue; // 已经弹出过的旧记录
            };
            if *at > now {
                continue; // 续约到了更晚的时刻
            }
            let namespace_id = namespace_id.clone();
            inner.current.remove(&entry.key);
            if !due.contains(&namespace_id) {
                due.push(namespace_id);
            }
        }
        due
    }

    /// 在册实例数量（测试用）
    #[cfg(test)]
    pub fn tracked(&self) -> usize {
        self.inner.lock().expect("到期闹钟锁中毒").current.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tracks_earliest_and_answers_due() {
        let board = Deadlines::new();
        assert_eq!(board.next(), None);

        let now = Instant::now();
        board.touch("ns-a", "svc", "i-1", Duration::from_millis(50));
        board.touch("ns-b", "svc", "i-2", Duration::from_millis(200));
        assert_eq!(board.tracked(), 2);

        // 最早到点属于 ns-a
        let next = board.next().expect("应有到点时刻");
        assert!(next >= now, "到点时刻不该早于登记时间");

        // 立刻取：一个都不该到点
        assert!(board.take_due(Instant::now()).is_empty());
        // 时间推到 100ms 之后：只有 ns-a 到期
        assert_eq!(
            board.take_due(Instant::now() + Duration::from_millis(100)),
            vec!["ns-a".to_string()]
        );
        assert_eq!(board.tracked(), 1);
    }

    #[test]
    fn renew_moves_deadline_and_drops_stale_entry() {
        let board = Deadlines::new();
        board.touch("ns", "svc", "i-1", Duration::from_millis(50));
        // 同一个实例续约到更晚：旧条目仍在堆里，但不该让它提前报到期
        board.touch("ns", "svc", "i-1", Duration::from_secs(60));
        assert_eq!(board.tracked(), 1, "同一实例只算一条");
        assert!(
            board
                .take_due(Instant::now() + Duration::from_millis(100))
                .is_empty(),
            "续约后旧时刻不该再报到"
        );
    }

    #[test]
    fn dedupes_namespaces_in_one_batch() {
        let board = Deadlines::new();
        board.touch("ns", "svc", "i-1", Duration::from_millis(10));
        board.touch("ns", "svc", "i-2", Duration::from_millis(10));
        let due = board.take_due(Instant::now() + Duration::from_secs(1));
        assert_eq!(due, vec!["ns".to_string()], "同一批只报一次");
    }
}
