//! 快照骤降保护：实例数骤降超阈值时拒绝应用，防止 Redis 抖动被当成「全部下线」。

/// 一次骤降判定的结论。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Decision {
    /// 应用新快照。
    Accept,
    /// 拒绝应用，保留上一版快照。
    Reject {
        /// 相对上一版的下降百分比（0–100，四舍五入），便于直接进告警文案。
        drop_ratio: u32,
    },
    /// 连续被拒超过上限后强制应用：数据源连续这么说，冻结比跟随更危险。
    /// 仍会触发告警。
    ForceAccept {
        /// 触发强制应用前的连续拒绝次数。
        after_rejects: u32,
    },
}

/// 骤降保护器。默认拒绝「实例数较上一版下降超过 50%」的新快照。
#[derive(Debug)]
pub struct SnapshotGuard {
    /// 最大允许下降比例（0.0–1.0），默认 0.5。
    max_drop_ratio: f64,
    /// 连续拒绝多少次后强制应用，默认 3。
    max_consecutive_rejects: u32,
    last_count: Option<usize>,
    consecutive_rejects: u32,
}

impl SnapshotGuard {
    /// `max_drop_ratio` 取 0.0–1.0；`max_consecutive_rejects` 为 0 表示绝不强制应用。
    pub fn new(max_drop_ratio: f64, max_consecutive_rejects: u32) -> Self {
        Self {
            max_drop_ratio: max_drop_ratio.clamp(0.0, 1.0),
            max_consecutive_rejects,
            last_count: None,
            consecutive_rejects: 0,
        }
    }

    /// 当前是否处于正常状态（从未拒绝过，或刚接受了正常快照）。
    pub fn is_healthy(&self) -> bool {
        self.consecutive_rejects == 0
    }

    pub fn consecutive_rejects(&self) -> u32 {
        self.consecutive_rejects
    }

    /// 判定新快照是否可用，并更新内部状态。
    pub fn judge(&mut self, new_count: usize) -> Decision {
        let Some(last) = self.last_count else {
            self.accept(new_count);
            return Decision::Accept;
        };

        let decision = if new_count >= last {
            Decision::Accept
        } else {
            let drop = (last - new_count) as f64 / last as f64;
            if drop > self.max_drop_ratio {
                self.consecutive_rejects += 1;
                if self.max_consecutive_rejects > 0
                    && self.consecutive_rejects > self.max_consecutive_rejects
                {
                    Decision::ForceAccept {
                        after_rejects: self.consecutive_rejects - 1,
                    }
                } else {
                    Decision::Reject {
                        drop_ratio: (drop * 100.0).round() as u32,
                    }
                }
            } else {
                Decision::Accept
            }
        };

        match decision {
            Decision::Accept => self.accept(new_count),
            Decision::Reject { .. } => {}
            Decision::ForceAccept { .. } => {
                self.consecutive_rejects = 0;
                self.last_count = Some(new_count);
            }
        }
        decision
    }

    fn accept(&mut self, new_count: usize) {
        self.consecutive_rejects = 0;
        self.last_count = Some(new_count);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn guard() -> SnapshotGuard {
        SnapshotGuard::new(0.5, 3)
    }

    #[test]
    fn first_snapshot_is_always_accepted() {
        let mut guard = guard();
        assert_eq!(guard.judge(0), Decision::Accept);
        assert!(guard.is_healthy());
    }

    #[test]
    fn normal_fluctuation_is_accepted() {
        let mut guard = guard();
        guard.judge(100);
        assert_eq!(guard.judge(90), Decision::Accept, "降 10% 属正常波动");
        assert_eq!(guard.judge(100), Decision::Accept);
        assert_eq!(guard.judge(50), Decision::Accept, "恰好降一半不算低于阈值");
        assert_eq!(guard.judge(100), Decision::Accept);
    }

    #[test]
    fn sudden_drop_is_rejected() {
        let mut guard = guard();
        guard.judge(100);
        match guard.judge(40) {
            Decision::Reject { drop_ratio } => assert_eq!(drop_ratio, 60),
            other => panic!("应当被拒: {other:?}"),
        }
        assert!(!guard.is_healthy());
    }

    #[test]
    fn zero_instances_is_the_worst_drop() {
        let mut guard = guard();
        guard.judge(100);
        match guard.judge(0) {
            Decision::Reject { drop_ratio } => assert_eq!(drop_ratio, 100),
            other => panic!("清零是最严重的骤降: {other:?}"),
        }
    }

    #[test]
    fn recovery_resets_rejection_state() {
        let mut guard = guard();
        guard.judge(100);
        assert!(matches!(guard.judge(40), Decision::Reject { .. }));
        assert_eq!(guard.consecutive_rejects(), 1);

        // Redis 恢复：实例回来 → 正常接受，拒绝计数清零
        assert_eq!(guard.judge(100), Decision::Accept);
        assert!(guard.is_healthy());
        assert_eq!(guard.consecutive_rejects(), 0);
    }

    #[test]
    fn growing_or_equal_never_rejects() {
        let mut guard = guard();
        guard.judge(10);
        assert_eq!(guard.judge(10), Decision::Accept);
        assert_eq!(guard.judge(11), Decision::Accept);
        assert_eq!(guard.judge(10_000), Decision::Accept);
    }

    #[test]
    fn forces_accept_after_too_many_rejections() {
        let mut guard = guard(); // max = 3
        guard.judge(100);

        assert!(matches!(guard.judge(10), Decision::Reject { .. }));
        assert!(matches!(guard.judge(10), Decision::Reject { .. }));
        assert!(matches!(guard.judge(10), Decision::Reject { .. }));
        assert_eq!(guard.consecutive_rejects(), 3);

        // 第 4 次骤降：强制应用，避免永久冻结在旧快照上
        match guard.judge(10) {
            Decision::ForceAccept { after_rejects } => assert_eq!(after_rejects, 3),
            other => panic!("应当强制应用: {other:?}"),
        }
        assert!(guard.is_healthy());
        assert_eq!(guard.consecutive_rejects(), 0);
    }

    #[test]
    fn zero_limit_disables_force_accept() {
        let mut g = SnapshotGuard::new(0.5, 0);
        g.judge(100);
        for _ in 0..10 {
            assert!(matches!(g.judge(5), Decision::Reject { .. }));
        }
        assert_eq!(g.consecutive_rejects(), 10);
    }

    #[test]
    fn last_zero_is_always_accepted() {
        let mut guard = guard();
        guard.judge(0);
        assert_eq!(guard.judge(0), Decision::Accept);
        assert_eq!(guard.judge(5), Decision::Accept);
    }
}
