//! 活性快照：某个空间当前可用的实例集合。

use std::collections::BTreeMap;

/// 一个实例对下发侧可见的全部信息。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstanceView {
    /// 稳定身份（Pod 名 / hostname）的 hash，也就是 Redis 键的末段。
    ///
    /// 数据面用它做实例标识：同一个 Pod 重启前后是同一个实例，不会在端点列表里
    /// 短暂出现两条。
    pub instance_key: String,
    /// 这一轮运行的标识（UUIDv7），每次注册重新生成；只用于事件追溯与日志
    pub runtime_id: String,
    /// `host:port`
    pub endpoint: String,
    pub host: String,
    pub port: u16,
    /// HTTP 健康检查 URL，未配置为空。
    pub health_check_url: Option<String>,
    pub weight: u32,
    pub tags: Vec<String>,
}

/// 单个空间的快照。`BTreeMap` 保证遍历顺序稳定，便于版本与差异比较。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Snapshot {
    /// 服务名 → 服务 id。空 = 快照来自还没有 id 数据的旧 Redis，
    /// 消费方应跳过任何按 id 的写入（可用性归档）。
    pub service_ids: BTreeMap<String, String>,
    pub namespace_id: String,
    /// 服务名 → 实例列表，实例按 id 升序。
    pub services: BTreeMap<String, Vec<InstanceView>>,
}

impl Snapshot {
    pub fn new(namespace_id: impl Into<String>) -> Self {
        Self {
            service_ids: BTreeMap::new(),
            namespace_id: namespace_id.into(),
            services: BTreeMap::new(),
        }
    }

    pub fn instance_count(&self) -> usize {
        self.services.values().map(Vec::len).sum()
    }

    pub fn is_empty(&self) -> bool {
        self.services.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn view(id: &str) -> InstanceView {
        InstanceView {
            runtime_id: String::new(),
            instance_key: id.to_string(),
            endpoint: "10.0.0.1:8080".to_string(),
            host: "10.0.0.1".to_string(),
            port: 8080,
            health_check_url: None,
            weight: 1,
            tags: vec![],
        }
    }

    /// 快照判等直接用结构比较：同样的内容相等，任何字段变化都不等。
    /// 实例顺序由 `redis::snapshot::build` 保证（按 id 升序），不需要额外归一化。
    #[test]
    fn snapshots_compare_by_content() {
        let mut a = Snapshot::new("ns");
        a.services
            .insert("orders".into(), vec![view("i-1"), view("i-2")]);
        let mut b = Snapshot::new("ns");
        b.services
            .insert("orders".into(), vec![view("i-1"), view("i-2")]);
        assert_eq!(a, b, "同内容应相等");

        let mut heavier = view("i-1");
        heavier.weight = 2;
        let mut c = Snapshot::new("ns");
        c.services
            .insert("orders".into(), vec![heavier, view("i-2")]);
        assert_ne!(a, c, "权重变化必须不等");

        let mut d = Snapshot::new("ns");
        d.services
            .insert("orders".into(), vec![view("i-1"), view("i-2"), view("i-3")]);
        assert_ne!(a, d, "多一个实例必须不等");

        assert_eq!(Snapshot::new("ns"), Snapshot::new("ns"), "空快照相等");
    }

    #[test]
    fn counts_instances_across_services() {
        let mut snapshot = Snapshot::new("ns");
        assert!(snapshot.is_empty());
        assert_eq!(snapshot.instance_count(), 0);

        snapshot.services.insert("b".into(), vec![view("i-2")]);
        snapshot
            .services
            .insert("a".into(), vec![view("i-1"), view("i-3")]);
        assert_eq!(snapshot.instance_count(), 3);
        assert!(!snapshot.is_empty());

        // 服务名按字典序，便于稳定比较
        let names: Vec<_> = snapshot.services.keys().cloned().collect();
        assert_eq!(names, vec!["a".to_string(), "b".to_string()]);
    }
}
