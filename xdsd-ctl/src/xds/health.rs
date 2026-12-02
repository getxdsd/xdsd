//! 健康探测：控制面按实例上报的 `health_check_url` 主动 GET。
//!
//! **只用于展示，不参与下发。** 数据面已经有 Envoy 按策略做主动健康检查并决定
//! 流量去向；控制面再判一遍还去改 EDS，就是两套判定打架，谁也解释不清
//! 「控制面说健康、Envoy 却摘了」这种事。这里探的是「控制面到这个实例」的可用性，
//! 那本来就是徽章要回答的问题。
//!
//! 三态是刻意留的：探测通过、探测失败、**探不到**。第三态不算坏——控制面到不了
//! 实例很可能是网络分区，把它判成不健康会让徽章整片变红，那正是「网络隔离导致
//! 大面积误报」的老问题。探不到时既不写「健康」也不写「不健康」，让键自己过期。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;

use xdsd_store::redis::health::{self, Sample};
use xdsd_store::redis::registry::Registry;

/// 探测周期。
const INTERVAL: Duration = Duration::from_secs(10);
/// 单次探测超时。不要调短：高峰时实例响应变慢是正常的，2 秒还没回才算可疑。
const TIMEOUT: Duration = Duration::from_secs(2);
/// 连续几次同向结果才确认。一次抖动不该让徽章变色。
const CONFIRM: u32 = 2;
/// 单轮并发上限。3000 实例一轮也不会把控制面的文件描述符打穿。
const CONCURRENCY: usize = 64;

/// 一次探测的对象。
#[derive(Clone, PartialEq, Eq, Hash)]
struct Target {
    namespace_id: String,
    service: String,
    runtime_id: String,
    url: String,
}

/// 一次探测的结论。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Verdict {
    /// 2xx / 3xx
    Healthy,
    /// 4xx / 5xx
    Unhealthy,
    /// 连接层失败：DNS、TCP、TLS、超时。**不是**「不健康」。
    Unreachable,
}

/// 一个目标的连续计数。
#[derive(Default)]
struct Track {
    /// 已确认的结论。`None` = 还没攒够次数。
    healthy: Option<bool>,
    streak: u32,
    last: Option<Verdict>,
}

impl Track {
    fn apply(&mut self, verdict: Verdict) {
        if verdict == Verdict::Unreachable {
            // 不覆盖已有结论，但把连续计数清掉：要求「连续两次都真的探通」才确认，
            // 中间断了一次就不算连续
            self.streak = 0;
            self.last = None;
            return;
        }
        if self.last == Some(verdict) {
            self.streak += 1;
        } else {
            self.last = Some(verdict);
            self.streak = 1;
        }
        if self.streak >= CONFIRM {
            self.healthy = Some(verdict == Verdict::Healthy);
        }
    }
}

/// 主动探测器。
pub struct Prober {
    db: xdsd_store::Db,
    registry: Arc<Mutex<Registry>>,
    client: reqwest::Client,
}

impl Prober {
    pub fn new(db: xdsd_store::Db, registry: Arc<Mutex<Registry>>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(TIMEOUT)
            .user_agent("xdsd-probe")
            .build()
            .expect("HTTP 客户端初始化失败");
        Self {
            db,
            registry,
            client,
        }
    }

    /// 常驻循环。探测失败不终止，下一轮继续。
    pub async fn run(self: Arc<Self>) {
        let mut tracks: HashMap<Target, Track> = HashMap::new();
        let mut ticker = tokio::time::interval(INTERVAL);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        // 首个 tick 立即返回，正好用来做一次初探
        loop {
            ticker.tick().await;
            self.round(&mut tracks).await;
        }
    }

    async fn round(&self, tracks: &mut HashMap<Target, Track>) {
        let enabled = match xdsd_store::service::probe_enabled(&self.db).await {
            Ok(list) => list,
            Err(err) => {
                tracing::warn!(error = %err, "读取探测开关失败，本轮跳过");
                return;
            }
        };

        let mut wanted: HashMap<&str, HashSet<&str>> = HashMap::new();
        for (namespace_id, service) in &enabled {
            wanted
                .entry(namespace_id.as_str())
                .or_default()
                .insert(service.as_str());
        }

        let targets = self.collect(&wanted).await;
        if targets.is_empty() {
            tracks.clear();
            return;
        }

        let verdicts = self.probe_all(&targets).await;

        let mut seen: HashSet<&Target> = HashSet::new();
        for target in &targets {
            seen.insert(target);
        }
        for (target, verdict) in verdicts {
            tracks.entry(target).or_default().apply(verdict);
        }
        // 消失的目标要清掉，否则这个表只增不减
        tracks.retain(|target, _| seen.contains(target));

        let samples: Vec<Sample<'_>> = tracks
            .iter()
            .filter_map(|(target, track)| {
                track.healthy.map(|healthy| Sample {
                    namespace_id: &target.namespace_id,
                    service: &target.service,
                    runtime_id: &target.runtime_id,
                    healthy,
                })
            })
            .collect();
        self.write(&samples).await;
    }

    /// 从各空间的注册快照里挑出「服务开着探测、且实例填了 URL」的那些。
    async fn collect(&self, wanted: &HashMap<&str, HashSet<&str>>) -> Vec<Target> {
        let mut out = Vec::new();
        for (namespace_id, services) in wanted {
            // 每个空间单独拿锁：一次持锁遍历所有空间会让心跳排长队
            let snapshot = {
                let mut registry = self.registry.lock().await;
                registry.snapshot(namespace_id).await
            };
            let snapshot = match snapshot {
                Ok(snapshot) => snapshot,
                Err(err) => {
                    tracing::warn!(error = %err, namespace = %namespace_id, "探测取快照失败");
                    continue;
                }
            };

            for (service, instances) in &snapshot.services {
                if !services.contains(service.as_str()) {
                    continue;
                }
                for instance in instances {
                    let Some(url) = instance
                        .health_check_url
                        .as_deref()
                        .filter(|url| !url.is_empty())
                    else {
                        continue;
                    };
                    out.push(Target {
                        namespace_id: (*namespace_id).to_string(),
                        service: service.clone(),
                        runtime_id: instance.instance_key.clone(),
                        url: url.to_string(),
                    });
                }
            }
        }
        out
    }

    async fn probe_all(&self, targets: &[Target]) -> Vec<(Target, Verdict)> {
        let permits = Arc::new(tokio::sync::Semaphore::new(CONCURRENCY));
        let mut tasks = tokio::task::JoinSet::new();

        for target in targets {
            let client = self.client.clone();
            let permits = Arc::clone(&permits);
            let target = target.clone();
            tasks.spawn(async move {
                let _permit = permits.acquire_owned().await;
                let verdict = probe(&client, &target.url).await;
                (target, verdict)
            });
        }

        let mut out = Vec::with_capacity(targets.len());
        while let Some(joined) = tasks.join_next().await {
            if let Ok(pair) = joined {
                out.push(pair);
            }
        }
        out
    }

    async fn write(&self, samples: &[Sample<'_>]) {
        if samples.is_empty() {
            return;
        }
        let mut registry = self.registry.lock().await;
        if let Err(err) = health::record_many(registry.connection(), samples).await {
            tracing::warn!(error = %err, "探测结果写入失败");
        }
    }
}

/// 发一次请求并归类。
async fn probe(client: &reqwest::Client, url: &str) -> Verdict {
    match client.get(url).send().await {
        Ok(response) => {
            let status = response.status();
            if status.is_success() || status.is_redirection() {
                Verdict::Healthy
            } else {
                Verdict::Unhealthy
            }
        }
        // 连接层失败一律算「探不到」。区分 DNS/TCP/TLS 对结论没帮助，
        // 但它们都不能当作「实例坏了」的证据
        Err(_) => Verdict::Unreachable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn track() -> Track {
        Track::default()
    }

    /// 一次结果不足以定性：抖动不该让徽章变色。
    #[test]
    fn needs_two_confirmations() {
        let mut t = track();
        t.apply(Verdict::Healthy);
        assert_eq!(t.healthy, None, "一次通过还不算确认");
        t.apply(Verdict::Healthy);
        assert_eq!(t.healthy, Some(true));
    }

    /// 中间「探不到」会打断连续计数，但不会推翻已有结论。
    #[test]
    fn unreachable_keeps_the_conclusion_but_breaks_the_streak() {
        let mut t = track();
        t.apply(Verdict::Unhealthy);
        t.apply(Verdict::Unhealthy);
        assert_eq!(t.healthy, Some(false));

        t.apply(Verdict::Unreachable);
        assert_eq!(t.healthy, Some(false), "探不到不该改写已经确认的结论");
        assert_eq!(t.streak, 0, "但连续计数要清掉");

        // 断了一次之后，单次通过不算重新确认
        t.apply(Verdict::Healthy);
        assert_eq!(t.healthy, Some(false), "还没连续两次");
        t.apply(Verdict::Healthy);
        assert_eq!(t.healthy, Some(true));
    }

    /// 反过来也一样：从坏到好要两次。
    #[test]
    fn recovers_after_two_successes() {
        let mut t = track();
        t.apply(Verdict::Unhealthy);
        t.apply(Verdict::Unhealthy);
        t.apply(Verdict::Healthy);
        assert_eq!(t.healthy, Some(false));
        t.apply(Verdict::Healthy);
        assert_eq!(t.healthy, Some(true));
    }
}
