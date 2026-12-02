//! 各空间的当前资源集：ADS 流的资源视图 + 变更广播。
//!
//! 写入方只有快照刷新循环；读取方是每条 ADS 流。内容没变就不广播，
//! 否则定时兜底刷新会把「每秒一次」放大成「每秒一次全量重推」。

use std::collections::HashMap;
use std::sync::{Arc, RwLock};

use tokio::sync::broadcast;
use xdsd_core::ads::SnapshotProvider;
use xdsd_core::resources::ResourceSet;

/// 广播容量：一条流落后 64 次变更才会丢事件，丢了就按「全量重推」兜底。
const CHANNEL_CAPACITY: usize = 64;

/// 进程内的空间资源集索引。
pub struct Hub {
    resources: RwLock<HashMap<String, Arc<ResourceSet>>>,
    changed: broadcast::Sender<String>,
}

impl Default for Hub {
    fn default() -> Self {
        Self::new()
    }
}

impl Hub {
    pub fn new() -> Self {
        let (changed, _) = broadcast::channel(CHANNEL_CAPACITY);
        Self {
            resources: RwLock::new(HashMap::new()),
            changed,
        }
    }

    /// 写入某空间的资源集；内容有变化才广播。返回是否发生变化。
    pub fn store(&self, namespace_id: &str, resources: Arc<ResourceSet>) -> bool {
        let changed = {
            let mut map = self.resources.write().expect("资源集索引锁未被毒化");
            let changed = match map.get(namespace_id) {
                Some(previous) => !same_content(previous, &resources),
                None => true,
            };
            if changed {
                map.insert(namespace_id.to_string(), resources);
            }
            changed
        };

        if changed {
            // 没有订阅者时发送会失败，这属于正常情况（还没有代理连上来）
            let _ = self.changed.send(namespace_id.to_string());
        }
        changed
    }

    /// 撤销某空间的资源集（空间被删）。订阅它的流会收到通知并结束。
    pub fn remove(&self, namespace_id: &str) -> bool {
        let removed = self
            .resources
            .write()
            .expect("资源集索引锁未被毒化")
            .remove(namespace_id)
            .is_some();
        if removed {
            let _ = self.changed.send(namespace_id.to_string());
        }
        removed
    }

    /// 订阅变更广播（每条 ADS 流一份）。
    pub fn subscribe(&self) -> broadcast::Receiver<String> {
        self.changed.subscribe()
    }
}

impl SnapshotProvider for Hub {
    fn resources(&self, namespace_id: &str) -> Option<Arc<ResourceSet>> {
        self.resources
            .read()
            .expect("资源集索引锁未被毒化")
            .get(namespace_id)
            .cloned()
    }
}

/// 四个 `type_url` 的编码字节全部一致才算「内容没变」——版本是时间戳，
/// 只在大范围里单调，不能用来判断内容是否相同。
fn same_content(a: &ResourceSet, b: &ResourceSet) -> bool {
    a.same_content(b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use xdsd_core::resources::Limits;
    use xdsd_core::snapshot::{InstanceView, Snapshot};

    const NS: &str = "01a1fd80-a232-7287-b44d-179af2807f7c";

    fn instance(id: &str) -> InstanceView {
        // 端口跟着 id 变：同一 host:port 会被合并成一个端点，测不出内容差异
        let port = 8080 + id.trim_start_matches("i-").parse::<u16>().unwrap_or(0);
        InstanceView {
            instance_key: id.to_string(),
            runtime_id: String::new(),
            endpoint: format!("10.0.0.1:{port}"),
            host: "10.0.0.1".into(),
            port,
            health_check_url: None,
            weight: 1,
            tags: vec![],
        }
    }

    fn build(ids: &[&str]) -> Arc<ResourceSet> {
        let mut snapshot = Snapshot::new(NS);
        snapshot
            .services
            .insert("orders".into(), ids.iter().map(|id| instance(id)).collect());
        Arc::new(ResourceSet::build_with_limits(&snapshot, Limits::default()).0)
    }

    #[test]
    fn first_store_is_a_change() {
        let hub = Hub::new();
        assert!(hub.store(NS, build(&["i-1"])));
        assert!(hub.resources(NS).is_some());
    }

    #[test]
    fn identical_content_is_silent() {
        let hub = Hub::new();
        assert!(hub.store(NS, build(&["i-1"])));
        let mut events = hub.subscribe();

        assert!(!hub.store(NS, build(&["i-1"])), "内容相同不应算变更");
        assert!(
            events.try_recv().is_err(),
            "内容相同不应广播，否则定时刷新会变成每秒全量重推"
        );
    }

    #[test]
    fn changed_content_broadcasts() {
        let hub = Hub::new();
        hub.store(NS, build(&["i-1"]));
        let mut events = hub.subscribe();

        assert!(hub.store(NS, build(&["i-1", "i-2"])));
        assert_eq!(events.try_recv().expect("应收到广播"), NS);
        assert_eq!(hub.resources(NS).unwrap().assignments.len(), 1);
    }

    #[test]
    fn remove_broadcasts_and_clears_view() {
        let hub = Hub::new();
        hub.store(NS, build(&["i-1"]));
        let mut events = hub.subscribe();

        assert!(hub.remove(NS));
        assert_eq!(events.try_recv().expect("应收到广播"), NS);
        assert!(hub.resources(NS).is_none(), "撤销后不应再提供资源集");
        assert!(!hub.remove(NS), "重复撤销不应广播");
    }

    /// 订阅者落后超过通道容量：收到 `Lagged` 而不是静默丢消息，
    /// 上层（ADS 流）据此做全量重推。
    #[test]
    fn lagged_subscriber_receives_lagged_error() {
        let hub = Hub::new();
        let mut events = hub.subscribe();

        // 70 个不同空间的变更，超过通道容量 64
        for i in 0..70 {
            let namespace = format!("ns-{i}");
            hub.store(&namespace, build(&["i-1"]));
        }

        match events.try_recv() {
            Err(tokio::sync::broadcast::error::TryRecvError::Lagged(missed)) => {
                assert!(missed > 0, "应报告丢失的条数");
            }
            other => panic!("应当收到 Lagged，实际: {other:?}"),
        }
    }
}
