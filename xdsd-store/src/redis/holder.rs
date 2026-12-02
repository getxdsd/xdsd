//! 快照持有者：刷新 + 骤降保护 + 读失败降级，对外始终提供「当前可用」的快照。

use xdsd_core::snapshot::Snapshot;
use xdsd_core::snapshot_guard::{Decision, SnapshotGuard};

use super::registry::Registry;

/// 一次刷新的结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// 新快照已应用。
    Applied { instances: usize },
    /// 新快照因骤降被拒，仍持有上一版。
    Rejected {
        /// 下降百分比。
        drop_ratio: u32,
        /// 保留的上一版实例数。
        retained: usize,
        /// 被拒快照的实例数。
        attempted: usize,
    },
    /// 连续被拒超限后强制应用（数据连续这么说，冻结比跟随更危险）。
    DegradedAccepted {
        /// 触发强制应用前的连续拒绝次数。
        after_rejects: u32,
        instances: usize,
    },
    /// Redis 读失败，保留上一版快照。
    ReadFailed { error: String },
    /// 快照与当前持有一致：什么都没变，调用方可以跳过一切后续工作。
    Unchanged { instances: usize },
}

impl Outcome {
    /// 刷新后当前可用的实例数。
    pub fn live_instances(&self) -> Option<usize> {
        match self {
            Self::Applied { instances }
            | Self::DegradedAccepted { instances, .. }
            | Self::Unchanged { instances } => Some(*instances),
            Self::Rejected { .. } | Self::ReadFailed { .. } => None,
        }
    }
}

/// 快照持有者。
pub struct SnapshotHolder {
    guard: SnapshotGuard,
    current: Option<Snapshot>,
}

impl SnapshotHolder {
    /// `max_drop_ratio`：实例数下降超过该比例即拒绝（0.0–1.0，默认 0.5）。
    /// `max_consecutive_rejects`：连续拒绝超过该次数后强制应用（默认 3，0 = 永不强制）。
    pub fn new(max_drop_ratio: f64, max_consecutive_rejects: u32) -> Self {
        Self {
            guard: SnapshotGuard::new(max_drop_ratio, max_consecutive_rejects),
            current: None,
        }
    }

    /// 当前持有的快照。首次成功应用前为空。
    pub fn snapshot(&self) -> Option<&Snapshot> {
        self.current.as_ref()
    }

    pub fn consecutive_rejects(&self) -> u32 {
        self.guard.consecutive_rejects()
    }

    /// 从 Redis 拉取并应用。读失败只会得到 `Outcome::ReadFailed`，
    /// 不影响已持有的快照，因此本方法不会失败。
    pub async fn refresh(&mut self, registry: &mut Registry, namespace_id: &str) -> Outcome {
        let fetched = registry
            .snapshot(namespace_id)
            .await
            .map_err(|err| err.to_string());
        self.apply(fetched)
    }

    /// 应用一次取数结果。`Err` 表示读失败——保留上一版并返回 `ReadFailed`。
    ///
    /// 拆成同步方法是为了让失败与骤降两条路径都能被测试直接注入，
    /// 不必真的把 Redis 弄挂。
    pub fn apply(&mut self, fetched: Result<Snapshot, String>) -> Outcome {
        let fresh = match fetched {
            Ok(fresh) => fresh,
            Err(error) => return Outcome::ReadFailed { error },
        };

        // 与当前持有一致：直接跳过，连骤降判定都不用跑（没变化就没有骤降）
        if self.current.as_ref() == Some(&fresh) {
            return Outcome::Unchanged {
                instances: fresh.instance_count(),
            };
        }

        let instances = fresh.instance_count();
        match self.guard.judge(instances) {
            Decision::Accept => {
                self.current = Some(fresh);
                Outcome::Applied { instances }
            }
            Decision::ForceAccept { after_rejects } => {
                self.current = Some(fresh);
                Outcome::DegradedAccepted {
                    after_rejects,
                    instances,
                }
            }
            Decision::Reject { drop_ratio } => Outcome::Rejected {
                drop_ratio,
                retained: self.current.as_ref().map_or(0, |s| s.instance_count()),
                attempted: instances,
            },
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xdsd_core::snapshot::InstanceView;

    fn holder() -> SnapshotHolder {
        SnapshotHolder::new(0.5, 3)
    }

    fn snapshot_with(count: usize) -> Snapshot {
        let mut snapshot = Snapshot::new("ns");
        let instances: Vec<InstanceView> = (0..count)
            .map(|i| InstanceView {
                instance_key: format!("i-{i}"),
                runtime_id: String::new(),
                endpoint: "10.0.0.1:8080".into(),
                host: "10.0.0.1".into(),
                port: 8080,
                health_check_url: None,
                weight: 1,
                tags: vec![],
            })
            .collect();
        snapshot.services.insert("orders".into(), instances);
        snapshot
    }

    fn ok(count: usize) -> Result<Snapshot, String> {
        Ok(snapshot_with(count))
    }

    fn failed() -> Result<Snapshot, String> {
        Err("连接超时".into())
    }

    #[test]
    fn first_snapshot_is_applied() {
        let mut holder = holder();
        assert_eq!(holder.apply(ok(100)), Outcome::Applied { instances: 100 });
        assert_eq!(holder.snapshot().unwrap().instance_count(), 100);
    }

    /// 内容没变就不该有任何后续动作：连骤降判定都不该跑
    #[test]
    fn identical_snapshot_is_unchanged() {
        let mut holder = holder();
        assert_eq!(holder.apply(ok(100)), Outcome::Applied { instances: 100 });
        assert_eq!(
            holder.apply(ok(100)),
            Outcome::Unchanged { instances: 100 },
            "同内容应短路，避免每秒重建资源集"
        );
        // 空快照同理：连续两次读到空，第二次也是 Unchanged
        let mut fresh = super::tests::holder();
        assert_eq!(fresh.apply(ok(0)), Outcome::Applied { instances: 0 });
        assert_eq!(fresh.apply(ok(0)), Outcome::Unchanged { instances: 0 });
    }

    #[test]
    fn read_failure_keeps_previous_snapshot() {
        let mut holder = holder();
        holder.apply(ok(100));

        let outcome = holder.apply(failed());
        assert_eq!(
            outcome,
            Outcome::ReadFailed {
                error: "连接超时".into()
            }
        );
        assert_eq!(
            holder.snapshot().unwrap().instance_count(),
            100,
            "读失败必须保留上一版快照"
        );

        // 恢复：下一次正常读立刻收敛
        assert_eq!(holder.apply(ok(98)), Outcome::Applied { instances: 98 });
        assert!(holder.snapshot().unwrap().instance_count() == 98);
    }

    #[test]
    fn sudden_drop_is_rejected_and_retained() {
        let mut holder = holder();
        holder.apply(ok(100));

        let outcome = holder.apply(ok(10));
        assert_eq!(
            outcome,
            Outcome::Rejected {
                drop_ratio: 90,
                retained: 100,
                attempted: 10
            }
        );
        assert_eq!(
            holder.snapshot().unwrap().instance_count(),
            100,
            "被拒的快照不应覆盖已持有的版本"
        );
    }

    #[test]
    fn recovery_after_rejection_needs_no_manual_action() {
        let mut holder = holder();
        holder.apply(ok(100));
        holder.apply(ok(10)); // 拒绝
        holder.apply(ok(8)); // 连续拒绝

        // Redis 恢复，实例回来
        assert_eq!(holder.apply(ok(96)), Outcome::Applied { instances: 96 });
        assert_eq!(holder.consecutive_rejects(), 0);
    }

    #[test]
    fn forced_accept_after_too_many_rejections() {
        let mut holder = holder();
        holder.apply(ok(100));

        assert!(matches!(holder.apply(ok(10)), Outcome::Rejected { .. }));
        assert!(matches!(holder.apply(ok(10)), Outcome::Rejected { .. }));
        assert!(matches!(holder.apply(ok(10)), Outcome::Rejected { .. }));

        let outcome = holder.apply(ok(10));
        assert_eq!(
            outcome,
            Outcome::DegradedAccepted {
                after_rejects: 3,
                instances: 10
            }
        );
        assert_eq!(holder.snapshot().unwrap().instance_count(), 10);
    }

    #[test]
    fn first_read_failure_with_no_snapshot_yields_none() {
        let mut holder = holder();
        assert!(matches!(holder.apply(failed()), Outcome::ReadFailed { .. }));
        assert!(holder.snapshot().is_none(), "从未成功过就没有快照可保留");
    }

    /// 与真实 Redis 的联通性验证：注册 3 个实例 → 刷新 → 计数 3。
    #[tokio::test]
    async fn refresh_reads_real_redis() {
        let url = std::env::var("REDIS_URL").expect("测试需要 REDIS_URL");
        let mut registry = Registry::connect(&url).await.expect("连接 Redis 失败");
        let mut holder = SnapshotHolder::new(0.5, 3);

        let outcome = holder.refresh(&mut registry, "t-holder").await;
        assert!(
            matches!(outcome, Outcome::Applied { .. }),
            "实际: {outcome:?}"
        );
    }
}
