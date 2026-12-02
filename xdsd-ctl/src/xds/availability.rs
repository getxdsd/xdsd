//! 可用性记账：把「每个实例的运行时长」翻译成天表里的秒数。
//!
//! ## 记账单位是「一次运行」，不是「一个服务」
//!
//! 每个实例用自己的 `instance_id`（每次注册重新分配）跟踪。重启就换 id，于是
//! 一段运行被天然切成两段，中间的空档是真实的不可用。用 `instance_key`（跨重启
//! 不变）跟踪会把多次运行粘成一段，连「重启过」都看不出来。
//!
//! 服务级的秒数不是单独观测的，而是实例级的**同日求和**——多实例同时在线时每一秒
//! 被计多次，所以服务级的 `checked_sec` 可以超过 86400。这个百分比回答的是
//! 「实例平均有多健康」，不是「一天里有多少时间可用」。
//!
//! ## 只记确认过的变化
//!
//! 实例集每次刷新都可能抖动（滚动替换时「旧的全下、新的还没上」），直接记会写出
//! 一串假 `down`。所以状态翻转要**稳定持续 [`SETTLE`]** 才确认；翻转后 30 秒内又翻
//! 回来，当作没发生。确认的那一刻才结账，把「上一状态持续了多久」写进天表。
//!
//! 这条规则也顺带满足了「扩缩容不影响统计」：1 → 20 → 1 个实例，服务状态始终是
//! up，一次都不写。
//!
//! ## 三个状态，不是两个
//!
//! `Down`（没有存活实例）/ `Unhealthy`（有实例但一个都不健康）/ `Healthy`。中间那档
//! 既不是「可用」也不是「挂了」：服务还在响应，但没有余量。把它压成布尔，
//! 天表里的 `healthy_sec` 就只能等于 0 或 `checked - down`，那一列白加。
//!
//! **探不到按健康算**：健康结果有 30 秒 TTL，控制面刚启动或探测器刚重启时会有一小段
//! 空白。把空白记成「不健康」，等于每次重启都往账本里塞一段假故障。
//!
//! ## 记账是进程内状态
//!
//! `since` 只活在内存里，重启即清零，从重启后的第一次观测重新开始——这正好对上
//! `checked_sec` 的定义（只统计控制面确实在观测的秒数）：停机期间的缺口不补 up
//! 也不补 down。
//!
//! 副作用是「运行中长时间停滞会把停滞期算进上一状态」。刷新是秒级事件驱动的，
//! 正常不会发生；真发生了（Redis 卡住十分钟）误差也在十分钟量级，比丢一段记录好。
//!
//! ## 跨天
//!
//! 一段运行常常横跨午夜（22:00 上线，次日 02:00 下线），拆分交给 `add_instance_span` 在 SQL 里
//! 按 UTC 天切段。日切任务再补一刀：把还在进行中的状态段结到昨天末，并从今天零点
//! 重新起算，保证「昨天」那一行当天就能定稿。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use xdsd_store::Db;
use xdsd_store::availability;

/// 状态翻转要稳定持续多久才确认。
pub const SETTLE: Duration = Duration::from_secs(30);

/// 进行中的状态段多久落一次库。
///
/// 只靠「状态变化」和「日切」会有一个空窗：一个从启动起就没变过状态的服务，当天
/// 一条记录都不会有——日切在 UTC 00:05，控制面在 08:05（北京）之后启动就当天全空，
/// 界面上一直显示「暂无观测」，看着像功能没生效。
pub const FLUSH_INTERVAL: Duration = Duration::from_secs(300);

/// 启动后的首次结账间隔。
///
/// 比 [`FLUSH_INTERVAL`] 短得多：控制面重启后 `since` 从零开始，等满一个周期才落库
/// 的话，界面上会整整五分钟显示「暂无观测」，看着像功能没起来。
pub const FIRST_FLUSH: Duration = Duration::from_secs(30);

/// 一天的秒数。
const DAY_SECS: u64 = 86_400;

/// 一次刷新里存活的一个实例。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveInstance {
    pub service_id: String,
    /// 这次运行的身份（每次注册重新分配），与下发侧的 `InstanceView.runtime_id` 同源
    pub runtime_id: String,
    /// 稳定身份的 hash（天表的关联键）
    pub instance_key: String,
    /// 健康检查通过；没配检查的实例按健康算
    pub healthy: bool,
}

/// 一个实例（一次运行）的记账状态。
struct Tracked {
    /// 稳定身份的 hash（天表的关联键）
    instance_key: String,
    /// 已确认的健康状态。
    healthy: bool,
    /// 当前状态段的起点。
    since: SystemTime,
    /// 待确认的新状态 + 首次观察到的时刻。
    pending: Option<(bool, SystemTime)>,
}

/// 可用性记账器。每个 `Refresher` 一个。
pub struct Recorder {
    db: Db,
    /// `(空间 id, 服务 id, 实例运行 id)` → 状态。
    states: HashMap<(String, String, String), Tracked>,
    /// 每空间各服务的确认后健康实例数，用来识别「从有健康实例掉到零」。
    service_healthy: HashMap<(String, String), usize>,
    /// Webhook 通知器；`None` = 测试直连、不发事件。
    notifier: Option<Arc<crate::xds::webhook::Notifier>>,
}

impl Recorder {
    pub fn new(db: Db) -> Self {
        Self {
            db,
            states: HashMap::new(),
            service_healthy: HashMap::new(),
            notifier: None,
        }
    }

    /// 接上 webhook 通知器。通知器由 HTTP 层持有，这里只拿引用。
    pub fn set_notifier(&mut self, notifier: Arc<crate::xds::webhook::Notifier>) {
        self.notifier = Some(notifier);
    }

    /// 用一次刷新得到的「服务 → 存活实例数」更新记账。
    ///
    /// 只有状态**确认**变化时才写库，稳态零写入。
    pub async fn observe(&mut self, namespace_id: &str, live: &[LiveInstance]) {
        let now = SystemTime::now();

        // 本次看到的实例；同时记下哪些键还活着，剩下的就是「这次没出现」
        let mut seen: HashSet<(String, String, String)> = HashSet::with_capacity(live.len());
        let mut confirmed: Vec<((String, String, String), String, SystemTime, bool)> = Vec::new();

        for item in live {
            let key = (
                namespace_id.to_string(),
                item.service_id.clone(),
                item.runtime_id.clone(),
            );
            seen.insert(key.clone());

            let Some(tracked) = self.states.get_mut(&key) else {
                // 第一次见到这次运行：直接按当前状态起算，不防抖——新实例的前 30 秒
                // 不是抖动，是它刚起来
                self.states.insert(
                    key,
                    Tracked {
                        instance_key: item.instance_key.clone(),
                        healthy: item.healthy,
                        since: now,
                        pending: None,
                    },
                );
                continue;
            };

            if item.healthy == tracked.healthy {
                tracked.pending = None;
                continue;
            }

            match tracked.pending {
                Some((pending, at)) if pending == item.healthy => {
                    if now.duration_since(at).unwrap_or_default() >= SETTLE {
                        let from = tracked.since;
                        let was = tracked.healthy;
                        tracked.healthy = item.healthy;
                        tracked.since = now;
                        tracked.pending = None;
                        confirmed.push((key, tracked.instance_key.clone(), from, was));
                    }
                }
                // 又翻回来了：抖动
                Some(_) => tracked.pending = None,
                None => tracked.pending = Some((item.healthy, now)),
            }
        }

        // 这次没出现的实例 = 已经下线（心跳超时或主动注销）。
        // 结账到「现在」并删掉跟踪项：下次注册拿到新 id，从零开始。
        let disappeared: Vec<(String, String, String)> = self
            .states
            .keys()
            .filter(|(ns, _, _)| ns == namespace_id)
            .filter(|key| !seen.contains(*key))
            .cloned()
            .collect();

        for key in disappeared {
            if let Some(tracked) = self.states.remove(&key) {
                confirmed.push((
                    key,
                    tracked.instance_key.clone(),
                    tracked.since,
                    tracked.healthy,
                ));
            }
        }

        for (key, instance_key, from, healthy) in confirmed {
            settle(&self.db, &key, &instance_key, from, now, healthy).await;
        }

        // 服务级降级检测：把确认后的实例状态聚合成「每服务健康实例数」，
        // 从 >0 掉到 0（或首见即为 0）发一条服务降级事件。实例级防抖
        // （`SETTLE`）已经滤掉了滚动替换期的抖动，这里不再另设窗口——
        // webhook 与天表共用同一个「确认后的状态」，不会出现「账本说没断过、
        // webhook 报了三次」的自相矛盾。
        self.detect_service_degraded(namespace_id).await;
    }

    /// 聚合本空间各服务的健康实例数，识别 >0 → 0 的翻转并发事件。
    async fn detect_service_degraded(&mut self, namespace_id: &str) {
        let mut counts: HashMap<&str, usize> = HashMap::new();
        for ((ns, service_id, _), tracked) in &self.states {
            if ns == namespace_id {
                *counts.entry(service_id.as_str()).or_insert(0) += usize::from(tracked.healthy);
            }
        }

        // 本空间旧计数里出现、这次没有的服务 = 实例全部消失（心跳超时/注销）
        let previous: Vec<String> = self
            .service_healthy
            .keys()
            .filter(|(ns, _)| ns == namespace_id)
            .map(|(_, service_id)| service_id.clone())
            .collect();

        let mut seen: HashSet<&str> = HashSet::new();
        for (service_id, healthy) in &counts {
            seen.insert(service_id);
            let was = self
                .service_healthy
                .get(&(namespace_id.to_string(), (*service_id).to_string()))
                .copied();
            // 从有健康实例掉到零，或首见即全不健康（服务带着降级状态进入视野）
            let degraded = match was {
                Some(count) if count > 0 && *healthy == 0 => true,
                None => *healthy == 0,
                _ => false,
            };
            if degraded && let Some(notifier) = &self.notifier {
                notifier
                    .notify_service_degraded(namespace_id, service_id)
                    .await;
            }
        }
        for service_id in &previous {
            let was = self
                .service_healthy
                .get(&(namespace_id.to_string(), service_id.clone()))
                .copied();
            if !seen.contains(service_id.as_str())
                && was.is_some_and(|count| count > 0)
                && let Some(notifier) = &self.notifier
            {
                notifier
                    .notify_service_degraded(namespace_id, service_id)
                    .await;
            }
        }

        // 计数刷新：这次还在的服务更新，消失的清掉
        self.service_healthy.retain(|(ns, service_id), _| {
            ns != namespace_id || counts.contains_key(service_id.as_str())
        });
        for (service_id, count) in counts {
            self.service_healthy
                .insert((namespace_id.to_string(), service_id.to_owned()), count);
        }
    }

    /// 日切：把进行中的状态段结到昨天末，并从今天零点重新起算。
    ///
    /// 每天 UTC 00:05 跑。不跑的话，一个连续 up 三天的服务要等到下次状态变化才
    /// 会落库，前两天的行就一直是空的。
    pub async fn roll_day(&mut self) {
        let now = SystemTime::now();
        let boundary_epoch = utc_day_start(epoch(now));
        let boundary = UNIX_EPOCH + Duration::from_secs(boundary_epoch as u64);

        let mut due = Vec::new();
        for (key, tracked) in self.states.iter_mut() {
            if epoch(tracked.since) < boundary_epoch {
                due.push((
                    key.clone(),
                    tracked.instance_key.clone(),
                    tracked.since,
                    tracked.healthy,
                ));
                tracked.since = boundary;
            }
        }

        for (key, instance_key, from, healthy) in due {
            settle(&self.db, &key, &instance_key, from, boundary, healthy).await;
        }
    }

    /// 把进行中的状态段结到当前时刻，并把 `since` 前移。
    ///
    /// 与 [`Self::roll_day`] 的区别只在边界：日切结到昨天末，这个结到「现在」。
    /// 效果是频繁落库——代价是每个服务每 [`FLUSH_INTERVAL`] 一次 UPSERT，
    /// 换来的是一天之内就能看到数据，而不是等下一次状态变化或明天。
    ///
    /// 崩溃时最多丢 [`FLUSH_INTERVAL`] 的观测，`checked_sec` 本来就只统计控制面
    /// 确实在观测的秒数，丢这一段不破坏语义。
    pub async fn flush(&mut self) {
        let now = SystemTime::now();
        let mut due = Vec::new();
        for (key, tracked) in self.states.iter_mut() {
            if epoch(tracked.since) >= epoch(now) {
                continue;
            }
            due.push((
                key.clone(),
                tracked.instance_key.clone(),
                tracked.since,
                tracked.healthy,
            ));
            tracked.since = now;
        }

        for (key, instance_key, from, healthy) in due {
            settle(&self.db, &key, &instance_key, from, now, healthy).await;
        }

        // 顺带采一次「当前实例数」：峰值不能从实例表倒推，只能在这里记
        let mut counts: HashMap<(String, String), i64> = HashMap::new();
        for (namespace_id, service_id, _) in self.states.keys() {
            *counts
                .entry((namespace_id.clone(), service_id.clone()))
                .or_default() += 1;
        }
        for ((namespace_id, service_id), count) in counts {
            record_peak(&self.db, &namespace_id, &service_id, count).await;
        }
    }

    /// 忘掉某个空间的记账状态（空间删除时调用，避免留下永不结账的条目）。
    pub fn forget(&mut self, namespace_id: &str) {
        self.states.retain(|(ns, _, _), _| ns != namespace_id);
    }
}

/// 结一段实例的账（同时累加到服务级）。写失败只告警：可用性统计是旁路，
/// 不能因为它把刷新链路带崩。
async fn settle(
    db: &Db,
    key: &(String, String, String),
    instance_key: &str,
    from: SystemTime,
    to: SystemTime,
    healthy: bool,
) {
    let (namespace_id, service_id, instance_id) = key;
    let (from_epoch, to_epoch) = (epoch(from), epoch(to));
    if to_epoch <= from_epoch {
        return;
    }
    if let Err(err) = availability::add_instance_span(
        db,
        namespace_id,
        service_id,
        instance_id,
        instance_key,
        from_epoch,
        to_epoch,
        healthy,
    )
    .await
    {
        tracing::warn!(
            namespace = %namespace_id,
            service_id = %service_id,
            instance = %instance_id,
            error = %err,
            "可用性结账失败"
        );
    }
}

/// 记一次实例数采样。写失败只告警，同 [`settle`]。
async fn record_peak(db: &Db, namespace_id: &str, service_id: &str, count: i64) {
    if let Err(err) = availability::record_peak_instances(db, namespace_id, service_id, count).await
    {
        tracing::warn!(
            namespace = %namespace_id,
            service_id = %service_id,
            error = %err,
            "实例数采样失败"
        );
    }
}

/// 距离下一次日切（UTC 00:05）还有多久。
///
/// 日切放在 00:05 而不是 00:00：让「昨天」那一行在 00:00 之后再定稿，
/// 免得跨零点的结账与日切抢同一行。
pub fn until_next_roll() -> Duration {
    /// 日切时刻：UTC 00:05。
    const AT: i64 = 300;

    let into_day = epoch(SystemTime::now()).rem_euclid(DAY_SECS as i64);
    let target = if into_day < AT {
        AT
    } else {
        DAY_SECS as i64 + AT
    };
    Duration::from_secs((target - into_day) as u64)
}

/// Unix 秒。时钟早于 epoch（不该发生）时按 0。
fn epoch(at: SystemTime) -> i64 {
    at.duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() as i64)
        .unwrap_or(0)
}

/// UTC 当天零点（Unix 秒）。Unix 纪元本身就是 UTC 零点，整除一天即可，不用日历。
fn utc_day_start(at: i64) -> i64 {
    at.div_euclid(DAY_SECS as i64) * DAY_SECS as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn day_start_is_aligned_to_utc_midnight() {
        // 2026-11-26T13:45:12Z 这种时刻要落到当天 00:00:00
        let noon = 1_764_164_712_i64; // 具体日期不重要，只要落在一天中间
        let start = utc_day_start(noon);
        assert_eq!(start % DAY_SECS as i64, 0);
        assert!(start <= noon && noon - start < DAY_SECS as i64);
    }

    #[test]
    fn day_start_handles_before_epoch() {
        assert_eq!(utc_day_start(-1), -(DAY_SECS as i64));
        assert_eq!(utc_day_start(0), 0);
    }

    #[test]
    fn settle_window_is_short_enough_to_be_useful() {
        // 太长会把真实故障也吞掉，太短挡不住滚动替换的抖动
        assert!(SETTLE >= Duration::from_secs(10));
        assert!(SETTLE <= Duration::from_secs(120));
    }

    #[test]
    fn next_roll_is_within_a_day() {
        let wait = until_next_roll();
        assert!(wait > Duration::ZERO, "不该是零：那样会连轴转");
        assert!(wait <= Duration::from_secs(DAY_SECS), "{wait:?}");
    }

    #[test]
    fn epoch_of_a_known_instant() {
        assert_eq!(epoch(UNIX_EPOCH), 0);
        assert_eq!(
            epoch(UNIX_EPOCH + Duration::from_secs(1_700_000_000)),
            1_700_000_000
        );
    }

    /// 定期结账：状态没变过的服务也能落库。
    ///
    /// 不做这一步，一个从启动起状态就稳定的服务当天一条记录都没有——日切在 UTC 00:05，
    /// 控制面在 08:05（北京）之后启动就当天全空。
    #[tokio::test]
    async fn flush_settles_a_span_that_never_changed() {
        let db = crate::testdb::db().await;
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.subsec_nanos())
            .unwrap_or_default();
        let ns = xdsd_store::namespace::create(
            &db,
            &meta,
            &format!("t-flush-{}-{nanos}", std::process::id()),
            None,
            None,
            None,
        )
        .await
        .expect("建空间失败");

        // 建一个服务：天表按 service_id 关联，服务行必须先存在
        let service = xdsd_store::service::ensure(&db, &ns.id, "orders")
            .await
            .expect("建服务失败");

        let mut recorder = Recorder::new(db.clone());
        let live = vec![super::LiveInstance {
            service_id: service.id.clone(),
            runtime_id: "rt-1".to_string(),
            instance_key: "hash-a".to_string(),
            healthy: true,
        }];
        recorder.observe(&ns.id, &live).await;

        let (from, to) = xdsd_store::availability::recent_range(&db, 1)
            .await
            .expect("日期");
        // 第一次 observe 只记起点，不结账
        let rows = xdsd_store::availability::window(&db, &ns.id, &[service.id.clone()], &from, &to)
            .await
            .expect("查询");
        assert!(rows.is_empty(), "第一次观测不该立刻写库");

        // 至少跨过一秒才有可结的时长
        tokio::time::sleep(Duration::from_millis(1_100)).await;
        recorder.flush().await;

        let rows = xdsd_store::availability::window(&db, &ns.id, &[service.id.clone()], &from, &to)
            .await
            .expect("查询");
        let row = &rows[&service.id][0];
        assert!(row.checked_sec >= 1, "{}", row.checked_sec);
        assert!(row.healthy_sec >= 1, "状态一直是健康，healthy 该有值");

        let _ = xdsd_store::namespace::delete(&db, &meta, &ns.id).await;
    }
}
