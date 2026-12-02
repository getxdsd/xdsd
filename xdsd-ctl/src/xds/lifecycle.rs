//! 实例生命周期的两个后台动作：心跳「最后见过」的攒批刷新，和巡检下线。
//!
//! 这两件必须成对存在。只上巡检不上刷新的话，`last_seen_at` 停在注册那一刻，
//! 任何活过阈值的在线实例都会被判成心跳超时——上线即全量误报。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

/// 多久没心跳算「下线」。
///
/// 固定 5 分钟，**不跟着心跳间隔走**：归档只有追溯价值，晚几分钟无所谓；跟着心跳走
/// 反而会在有人把心跳调到 1 秒时，用 3 秒的阈值把正常抖动的实例判死。
pub const STALE_SECS: i64 = 300;

/// 攒批落库间隔。必须显著小于 [`STALE_SECS`]，否则在线实例会被判成离线。
pub const FLUSH_INTERVAL: Duration = Duration::from_secs(30);

/// 巡检间隔。
pub const PATROL_INTERVAL: Duration = Duration::from_secs(60);

/// 待刷队列上限。PG 长时间不可用时不能把内存吃光——丢一批「最后见过」的精度，
/// 比 OOM 好。
pub const MAX_PENDING: usize = 20_000;

/// 周期关系的编译期检查：漏了这条，调参时会静默制造假离线。
const _: () = assert!(FLUSH_INTERVAL.as_secs() * 3 < STALE_SECS as u64);

/// 「最后见过」的攒批器。
///
/// 心跳是热路径（300 实例 × 每 10 秒），逐条 UPDATE 会把 PG 写成瓶颈。这里只往内存
/// 集合里插一个 id，由后台任务定期批量落库。
#[derive(Clone)]
pub struct SeenTracker {
    db: xdsd_store::Db,
    /// 空间 → 待刷的 runtime_id。按空间分组是因为落库要带 namespace 条件，
    /// 一次一条 `UPDATE ... WHERE namespace_id = $1 AND runtime_id = ANY($2)`。
    pending: Arc<Mutex<HashMap<String, HashSet<String>>>>,
}

impl SeenTracker {
    pub fn new(db: xdsd_store::Db) -> Self {
        Self {
            db,
            pending: Arc::new(Mutex::new(HashMap::new())),
        }
    }

    /// 记一次心跳。只碰内存，不发 SQL。
    pub async fn touch(&self, namespace_id: &str, runtime_id: &str) {
        if namespace_id.is_empty() || runtime_id.is_empty() {
            return;
        }
        let mut pending = self.pending.lock().await;
        if Self::size_of(&pending) >= MAX_PENDING {
            return;
        }
        pending
            .entry(namespace_id.to_string())
            .or_default()
            .insert(runtime_id.to_string());
    }

    fn size_of(pending: &HashMap<String, HashSet<String>>) -> usize {
        pending.values().map(HashSet::len).sum()
    }

    /// 把攒下的 id 刷进库，返回这一批的条数。
    ///
    /// 失败时把 id 放回队列下次再试：丢一批的代价是这些实例可能被巡检提前判离线，
    /// 而放回去最多让队列大一点。
    pub async fn flush(&self) -> Result<usize, String> {
        let batches: Vec<(String, Vec<String>)> = {
            let mut pending = self.pending.lock().await;
            if pending.is_empty() {
                return Ok(0);
            }
            pending
                .drain()
                .map(|(ns, ids)| (ns, ids.into_iter().collect()))
                .collect()
        };

        let mut flushed = 0;
        let mut failed: Vec<(String, Vec<String>)> = Vec::new();
        for (namespace_id, ids) in batches {
            match xdsd_store::instance::touch_seen(&self.db, &namespace_id, &ids).await {
                Ok(_) => flushed += ids.len(),
                Err(err) => {
                    tracing::warn!(error = %err, namespace = %namespace_id, "心跳时间刷新失败，下一轮重试");
                    failed.push((namespace_id, ids));
                }
            }
        }

        if !failed.is_empty() {
            // 放回队列下次再试：丢一批的代价是这些实例可能被巡检提前判离线
            let mut pending = self.pending.lock().await;
            for (namespace_id, ids) in failed {
                let mut room = MAX_PENDING.saturating_sub(Self::size_of(&pending));
                let entry = pending.entry(namespace_id).or_default();
                for id in ids {
                    if room == 0 {
                        break;
                    }
                    entry.insert(id);
                    room -= 1;
                }
            }
            return Err("部分空间的心跳时间未能刷新".to_string());
        }
        Ok(flushed)
    }

    /// 待刷条数。目前只有测试用；将来接上指标时去掉这个 `cfg(test)`。
    #[cfg(test)]
    pub async fn pending(&self) -> usize {
        let pending = self.pending.lock().await;
        Self::size_of(&pending)
    }
}

/// 扫一遍所有空间，把「很久没动静」的实例标成 offline，返回标记总数。
///
/// 按空间循环而不是一条全局 SQL：部分索引是 `(namespace_id, last_seen_at)`，
/// 带上第一列才用得上；空间数量本来不多，多几次往返比全表扫划算。
pub async fn patrol(db: &xdsd_store::Db, stale_secs: i64) -> usize {
    let spaces = match xdsd_store::namespace::list(db).await {
        Ok(spaces) => spaces,
        Err(err) => {
            tracing::warn!(error = %err, "巡检读取空间列表失败");
            return 0;
        }
    };

    let mut total = 0;
    for ns in spaces {
        match xdsd_store::instance::mark_offline(db, &ns.id, stale_secs, "heartbeat_timeout").await
        {
            Ok(count) => {
                if count > 0 {
                    tracing::info!(namespace = %ns.name, count, "实例心跳超时，已归档为离线");
                }
                total += count as usize;
            }
            Err(err) => {
                tracing::warn!(error = %err, namespace = %ns.name, "实例巡检失败");
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 周期关系写死在常量里，这条测试是文档之外的第二道保险。
    #[test]
    fn flush_is_much_faster_than_the_stale_window() {
        assert!(
            FLUSH_INTERVAL.as_secs() * 3 < STALE_SECS as u64,
            "刷新间隔必须小于阈值的三分之一，否则在线实例会被判离线"
        );
    }

    /// 攒批：同一实例的重复心跳只占一个位置、按空间分组、刷完清空。
    ///
    /// 这里只走 `store` 的公开接口，不碰 SQL——控制面不该知道表长什么样，
    /// 「更新了哪几行」由 `xdsd-store` 自己的用例负责。
    #[tokio::test]
    async fn seen_tracker_batches_then_drains() {
        let db = crate::testdb::db().await;
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };

        let (ns_a, svc_a) = space(&db).await;
        let (ns_b, svc_b) = space(&db).await;
        register(&db, &ns_a, &svc_a, "pod-a", "rt-a").await;
        register(&db, &ns_b, &svc_b, "pod-b", "rt-b").await;

        let tracker = SeenTracker::new(db.clone());
        tracker.touch(&ns_a, "rt-a").await;
        tracker.touch(&ns_a, "rt-a").await; // 同一个 id 只占一个位置
        tracker.touch(&ns_b, "rt-b").await;
        assert_eq!(tracker.pending().await, 2, "两个空间各一条");

        assert_eq!(tracker.flush().await.expect("刷新失败"), 2);
        assert_eq!(tracker.pending().await, 0, "刷完队列该清空");
        assert_eq!(tracker.flush().await.expect("空批"), 0, "没东西可刷");

        // 空 id 不该进队列
        tracker.touch(&ns_a, "").await;
        assert_eq!(tracker.pending().await, 0);

        let _ = xdsd_store::namespace::delete(&db, &meta, &ns_a).await;
        let _ = xdsd_store::namespace::delete(&db, &meta, &ns_b).await;
    }

    /// 巡检能跑完。
    ///
    /// 断言只看「不 panic」：它扫全库，返回的数量会被别的用例留下的残留影响，
    /// 用具体数字断言等于让用例互相干扰。「哪些实例该被标」由 `xdsd-store` 的
    /// `mark_offline` 用例负责。
    #[tokio::test]
    async fn patrol_completes() {
        let db = crate::testdb::db().await;
        let _ = patrol(&db, STALE_SECS).await;
    }

    async fn register(
        db: &xdsd_store::Db,
        namespace_id: &str,
        service_id: &str,
        key: &str,
        runtime_id: &str,
    ) {
        xdsd_store::instance::record(
            db,
            &xdsd_store::instance::Registration {
                namespace_id,
                service_id,
                instance_key: key,
                client_addr: "",
                runtime_id,
                host: "10.0.0.1",
                port: 8080,
                metadata: &serde_json::json!({}),
            },
        )
        .await
        .expect("注册失败");
    }

    /// 建一个隔离空间 + 服务，返回 `(空间 id, 服务 id)`。
    async fn space(db: &xdsd_store::Db) -> (String, String) {
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let ns = xdsd_store::namespace::create(db, &meta, &unique_name(), None, None, None)
            .await
            .expect("建空间失败");
        let svc = xdsd_store::service::ensure(db, &ns.id, "orders")
            .await
            .expect("建服务失败");
        (ns.id, svc.id)
    }

    /// 不引 uuid：进程号 + 纳秒足够区分同一进程里的连续调用。
    fn unique_name() -> String {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.subsec_nanos())
            .unwrap_or_default();
        format!("t-life-{}-{nanos}", std::process::id())
    }
}
