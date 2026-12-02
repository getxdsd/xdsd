//! 服务级可用性状态的判定。
//!
//! **只有这一份判定**：徽章、可用性历史、前端色带都调它。两处各写一遍的话，
//! 「服务列表显示 99%、徽章显示 down」这种事迟早发生，而且没人能说清哪个对。

/// 服务级状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// 实例齐、窗口内没掉过。
    Up,
    /// 还活着但不齐，或窗口内掉过一小段。
    ///
    /// 「不齐」要有分母才能判：100 个实例活 70 个是降级，1 个实例活 1 个是满的。
    /// 只有存活数时判不出这一档（见 [`judge`] 的说明），所以它由 [`instances`]
    /// 和 [`grade`] 产出，不由 `judge` 产出。
    Degraded,
    /// 服务存在，但没有存活实例。
    Down,
    /// 服务不存在，或读不到注册数据。
    Unknown,
}

impl State {
    /// 对外文案（徽章、JSON 字段、CSS class 都用它）。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Up => "up",
            Self::Degraded => "degraded",
            Self::Down => "down",
            Self::Unknown => "unknown",
        }
    }
}

/// 判定：`known` = 库里有这个服务，`live` = 当前存活实例数。
///
/// 口径（`DEC-20`）：**只看实例数**。`> 0` 是 `up`；`= 0` 且服务存在是 `down`；
/// 服务不存在是 `unknown`——贴了个不存在的服务名不该显示成红色故障。
///
/// **只有两档，是因为这个输入里没有分母，不是因为降级只能靠历史。** 控制面此刻
/// 只知道有多少实例在心跳，不知道本来该有多少：注册协议没有健康状态，快照只收
/// 未过期的实例，过期的直接从索引里删掉。所以「100 个实例挂掉 30 个」在库里看到
/// 的只是 `live = 70`，判 `up`——那 30 个已经无从得知。
///
/// 拿得到总数时应当用 [`instances`]：它能把这个例子判成 `degraded`。留着这个函数
/// 是因为「只有存活数」的场景仍然存在，而那时它是诚实的回答——不能证明实例缺了，
/// 就不说它降级。
///
/// 「服务存在但没有实例」和「服务不存在」必须分开：前者是「服务挂了」，那正是
/// 徽章要传达的最重要信息；混成 `unknown` 就白做了。
pub fn judge(known: bool, live: usize) -> State {
    if live > 0 {
        return State::Up;
    }
    if known { State::Down } else { State::Unknown }
}

/// 按「健康实例 / 全部实例」判定，供实例数徽章用。
///
/// `total` 是分母：登记过的实例数（含心跳已停、还没注销的）；`live` 是其中此刻
/// 还在心跳的。`live == 0` 是全挂，`live < total` 是掉了一部分。
///
/// `total == 0` 归 `unknown` 而不是 `down`：一个实例都没登记过，说明这个服务还没有
/// 部署，报红色故障会冤枉它。
pub fn instances(live: usize, total: usize) -> State {
    if total == 0 {
        return State::Unknown;
    }
    if live == 0 {
        return State::Down;
    }
    if live < total {
        State::Degraded
    } else {
        State::Up
    }
}

/// 窗口内「不健康」占比达到多少算「不可用」。
///
/// 1% 对应 30 天里约 7 小时。低于它只能是「降级」——否则一次十秒的重启就能把一个
/// 月的数字刷成红色，那种数字没人信，也就没人看。
pub const DOWN_RATIO_LIMIT: f64 = 0.01;

/// 窗口档位：看一段时间内的秒数占比。
///
/// 与 [`judge`] 是**两层东西**，不是同一件事的两种写法：
/// - [`judge`] / [`instances`] 回答「此刻这服务活着吗」，输入是当前实例数；
/// - `grade` 回答「这段时间它算不算可用」，输入是秒数。
///
/// 两层不可互换，因为「此刻满员」和「这段时间一直满员」是不同的事实：一个服务
/// 每分钟都在全挂和全活之间来回，此刻看是 `up`，这一小时却绝对算不上可用。
/// 反过来说，一个刚重启完的服务此刻 `up`，窗口里那一分钟仍要算进 `down`。
///
/// 两层的档位语义对齐（`live/total` 与 `healthy/checked` 都按比例分档），所以前端拿
/// 到的是同一套 `up` / `degraded` / `down` / `unknown`，不需要记两套词。
///
/// 输入是**在线秒数**与其中**健康秒数**。没有「down 秒」这个概念了：没有实例的时段
/// 不计入分母，所以「全挂」表现成「在线但不健康」，而不是单独一段。
pub fn grade(checked_sec: i64, healthy_sec: i64) -> State {
    if checked_sec <= 0 {
        return State::Unknown;
    }
    if healthy_sec >= checked_sec {
        return State::Up;
    }
    let unhealthy = (checked_sec - healthy_sec) as f64 / checked_sec as f64;
    if unhealthy >= DOWN_RATIO_LIMIT {
        State::Down
    } else {
        State::Degraded
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400;

    #[test]
    fn no_observation_is_unknown() {
        assert_eq!(grade(0, 0), State::Unknown);
        assert_eq!(grade(-1, 0), State::Unknown);
    }

    #[test]
    fn clean_window_is_up() {
        assert_eq!(grade(DAY, DAY), State::Up);
        assert_eq!(grade(30 * DAY, 30 * DAY), State::Up);
    }

    #[test]
    fn a_blip_is_degraded_not_down() {
        // 30 天里有 10 秒不健康：说它「不可用」没人会信
        assert_eq!(grade(30 * DAY, 30 * DAY - 10), State::Degraded);
        // 边界：不健康刚好 1% 以下算降级
        assert_eq!(grade(10_000, 9_901), State::Degraded);
    }

    #[test]
    fn sustained_outage_is_down() {
        // 不健康刚好 1% —— 门槛含等号
        assert_eq!(grade(10_000, 9_900), State::Down);
        // 全天不健康
        assert_eq!(grade(DAY, 0), State::Down);
    }

    #[test]
    fn window_grading_differs_from_instant_judging() {
        // 同样「有实例活着」，此刻是 up；但这段时间一半时间不健康，档位是 down
        assert_eq!(judge(true, 1), State::Up);
        assert_eq!(grade(1_000, 500), State::Down);
    }

    #[test]
    fn live_instances_mean_up() {
        assert_eq!(judge(true, 1), State::Up);
        assert_eq!(judge(true, 20), State::Up);
        // 服务表里没这一行但快照里有实例（注册会自动建行，理论上不出现）：
        // 有实例就是活的，照实说 up
        assert_eq!(judge(false, 3), State::Up);
    }

    #[test]
    fn zero_instances_splits_on_existence() {
        assert_eq!(judge(true, 0), State::Down, "服务在但没实例 = 挂了");
        assert_eq!(judge(false, 0), State::Unknown, "服务不存在 ≠ 挂了");
    }

    /// `judge` 只有一个数，判不出缺员：这正是它拿不到 `degraded` 的原因，
    /// 而不是「降级只能靠历史」。缺员归 [`instances`] 判。
    #[test]
    fn judge_cannot_see_a_partial_outage() {
        for known in [true, false] {
            for live in 0..3 {
                assert_ne!(judge(known, live), State::Degraded);
            }
        }
    }

    #[test]
    fn instance_ratio_split_on_total() {
        // 100 个实例挂 30 个：judge 只看到 70，说 up；有分母才说得出降级
        assert_eq!(judge(true, 70), State::Up);
        assert_eq!(instances(70, 100), State::Degraded);

        assert_eq!(instances(100, 100), State::Up);
        assert_eq!(instances(1, 1), State::Up, "单实例活着就是满的");
        assert_eq!(instances(0, 100), State::Down);
        assert_eq!(instances(0, 1), State::Down);
        // 没登记过任何实例：还没部署，不是故障
        assert_eq!(instances(0, 0), State::Unknown);
        // 并发下可能读到比 total 新的一拍，不能因此判降级
        assert_eq!(instances(101, 100), State::Up);
    }

    #[test]
    fn wire_names_are_stable() {
        assert_eq!(State::Up.as_str(), "up");
        assert_eq!(State::Degraded.as_str(), "degraded");
        assert_eq!(State::Down.as_str(), "down");
        assert_eq!(State::Unknown.as_str(), "unknown");
    }
}
