//! 推送回执的采集与落库。
//!
//! 两条路径分开：**指标**每条回执立刻 +1（Prometheus 抓取即可见），
//! **明细**在进程内按 (空间, 版本) 攒批，定时写 `push_results`。
//! 回执是观测数据，落库失败只记日志、不反向影响推送。

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Mutex;
use tracing::warn;

use xdsd_core::ads::{ALL_TYPES, Feedback};
use xdsd_store::Db;
use xdsd_store::push_result::{self, PushResult, ServicePushResult};

use crate::metrics::Metrics;

/// 攒批间隔。回执不需要逐条可见，攒一批再写，别把 PG 拖进 ADS 热路径。
pub const FLUSH_INTERVAL: Duration = Duration::from_secs(5);
/// 单个版本最多保留几种不同的错误消息，防止异常客户端把内存撑爆。
const MAX_ERROR_KINDS: usize = 8;
/// 正常 ACK 的采样间隔：每这么多条留一条日志。
///
/// ACK 是心跳级的量（实例数 × 每轮推送），逐条记会把日志淹掉；但完全不记又看不出
/// 「通道还活着、版本推到哪了」。采样是唯一能同时满足两头的做法。拒收（NACK）不采样，全记。
const ACK_SAMPLE: u64 = 1_000;
/// 灰度冻结的判定窗口。到点清零重来（固定窗口，不是滑动窗口）。
const FREEZE_WINDOW: Duration = Duration::from_secs(300);
/// 判定所需的最小样本量：只有一两条回执就冻结，等于把偶发抖动当成故障。
const FREEZE_MIN_SAMPLES: u64 = 20;
/// NACK 占比阈值（百分比）。灰度把流量引到新 tag 集群，拒收率高到这个程度说明新集群
/// 本身有问题，继续放量只会扩大故障面。
const FREEZE_NACK_PERCENT: u64 = 20;

/// 一个空间在判定窗口内的回执计数。
#[derive(Debug, Default)]
struct Window {
    started: Option<std::time::Instant>,
    acks: u64,
    nacks: u64,
}

/// 一个 (空间, 版本) 待落库的累计值。
#[derive(Debug, Default, PartialEq, Eq)]
struct Pending {
    acks: i64,
    nacks: i64,
    /// 错误消息 → 窗口内出现次数（去重，避免同一错误刷满内存）
    errors: BTreeMap<String, i64>,
}

impl Pending {
    fn absorb(&mut self, other: Pending) {
        self.acks += other.acks;
        self.nacks += other.nacks;
        for (message, count) in other.errors {
            *self.errors.entry(message).or_insert(0) += count;
        }
        self.trim();
    }

    /// 摘要有上限：`BTreeMap` 有序，丢键最大的那些，保留确定的一部分而不是随机丢。
    fn trim(&mut self) {
        while self.errors.len() > MAX_ERROR_KINDS {
            let Some(last) = self.errors.keys().next_back().cloned() else {
                break;
            };
            self.errors.remove(&last);
        }
    }

    fn summary(&self) -> Option<String> {
        if self.errors.is_empty() {
            return None;
        }
        let errors: Vec<serde_json::Value> = self
            .errors
            .iter()
            .map(|(message, count)| serde_json::json!({ "message": message, "count": count }))
            .collect();
        Some(serde_json::Value::Array(errors).to_string())
    }
}

/// 推送回执记录器。可克隆，内部共享同一份待落库数据。
#[derive(Clone)]
pub struct PushRecorder {
    db: Db,
    metrics: Arc<Metrics>,
    pending: Arc<Mutex<HashMap<(String, i64), Pending>>>,
    service_pending: Arc<Mutex<HashMap<(String, i64, String, String), Pending>>>,
    /// 累计 ACK 条数，只用来决定「这一条要不要打日志」。
    acks: Arc<std::sync::atomic::AtomicU64>,
    /// 灰度冻结的判定窗口，按空间。
    windows: Arc<std::sync::Mutex<HashMap<String, Window>>>,
    /// 本进程已判定冻结过的空间：避免每来一条 NACK 就写一次库与审计。
    frozen: Arc<std::sync::Mutex<std::collections::HashSet<String>>>,
}

impl PushRecorder {
    pub fn new(db: Db, metrics: Arc<Metrics>) -> Self {
        Self {
            db,
            metrics,
            pending: Arc::new(Mutex::new(HashMap::new())),
            service_pending: Arc::new(Mutex::new(HashMap::new())),
            acks: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            windows: Arc::new(std::sync::Mutex::new(HashMap::new())),
            frozen: Arc::new(std::sync::Mutex::new(std::collections::HashSet::new())),
        }
    }

    /// 记一条回执。`client` 是 `node.id`，用于日志定位。
    pub async fn record(&self, namespace_id: &str, client: &str, feedback: &Feedback) {
        match feedback {
            // 新订阅、过期 nonce、无效请求：不是回执，不统计
            Feedback::None => {}
            Feedback::Ack {
                type_url,
                version,
                service_ids,
            } => {
                let Some(version) = parse_version(version) else {
                    return; // 空版本或非法版本：统计不到具体版本上
                };
                self.metrics
                    .record_push_result(namespace_id, kind_of(type_url), true);
                if let Some(seconds) = ack_latency_seconds(version) {
                    self.metrics.observe_push_ack_latency(seconds);
                }
                // 实例页要显示「他最近一次收下的是哪个版本」，这份只有内存里有
                self.metrics
                    .record_client_push(namespace_id, client, version, true);
                let mut pending = self.pending.lock().await;
                pending
                    .entry((namespace_id.to_string(), version))
                    .or_default()
                    .acks += 1;
                drop(pending);
                self.record_service_feedback(
                    namespace_id,
                    version,
                    type_url,
                    service_ids.clone(),
                    None,
                )
                .await;
                // 正常确认按采样记：既能看到「通道活着、推到哪一版」，又不淹日志
                let seen = self.acks.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                if seen.is_multiple_of(ACK_SAMPLE) {
                    tracing::debug!(
                        namespace = %namespace_id,
                        version,
                        client = %client,
                        sampled = seen,
                        "客户端确认（采样）"
                    );
                }
                self.watch_gray(namespace_id, true).await;
            }
            Feedback::Nack {
                type_url,
                version,
                message,
                service_ids,
            } => {
                let Some(version) = parse_version(version) else {
                    return;
                };
                let kind = kind_of(type_url);
                self.metrics.record_push_result(namespace_id, kind, false);
                if let Some(seconds) = ack_latency_seconds(version) {
                    self.metrics.observe_push_ack_latency(seconds);
                }
                self.metrics
                    .record_client_push(namespace_id, client, version, false);
                // 拒收是**真实的执行错误**：进错误统计（只记类别与空间，不记错误原文）
                crate::metrics::record_error("push", "nack", kind, Some(namespace_id));
                // 协议不告诉我们是哪个资源出错，只能记类型 + 版本 + 客户端 + 错误原文
                warn!(
                    namespace = %namespace_id,
                    kind,
                    type_url = %type_url,
                    version,
                    client = %client,
                    message = %message,
                    "客户端拒收下发的资源"
                );
                let mut pending = self.pending.lock().await;
                let entry = pending
                    .entry((namespace_id.to_string(), version))
                    .or_default();
                entry.nacks += 1;
                *entry.errors.entry(message.clone()).or_insert(0) += 1;
                entry.trim();
                // 放锁再判定：冻结要写库，别让攒批队列等着
                drop(pending);
                self.record_service_feedback(
                    namespace_id,
                    version,
                    type_url,
                    service_ids.clone(),
                    Some(message),
                )
                .await;
                self.watch_gray(namespace_id, false).await;
            }
        }
    }

    async fn record_service_feedback(
        &self,
        namespace_id: &str,
        version: i64,
        type_url: &str,
        service_ids: Vec<String>,
        message: Option<&str>,
    ) {
        let mut pending = self.service_pending.lock().await;
        for service_id in service_ids {
            let entry = pending
                .entry((
                    namespace_id.to_string(),
                    version,
                    type_url.to_string(),
                    service_id,
                ))
                .or_default();
            if let Some(message) = message {
                entry.nacks += 1;
                *entry.errors.entry(message.to_string()).or_insert(0) += 1;
                entry.trim();
            } else {
                entry.acks += 1;
            }
        }
    }

    /// 灰度冻结的判定：窗口内样本够、NACK 占比超阈值 → 冻结该空间全部灰度的。
    ///
    /// 冻结是**止损**：配置不改，只是让后续资源集里的 `gray` 不再参与生成
    /// （`xds::refresh` 构建前剔除，产物与 `weight = 0` 逐字节一致）。
    ///
    /// 窗口是固定 5 分钟、到点清零，不是真滑动：回执是观测数据，差几十秒不影响这个决定，
    /// 环缓冲带来的复杂度不值。窗口翻篇时把「本进程已冻结」的标记一并清掉——人解除之后
    /// 如果还在 NACK，应该能再冻一次。
    async fn watch_gray(&self, namespace_id: &str, acked: bool) {
        let (total, nacks) = {
            let Ok(mut windows) = self.windows.lock() else {
                return;
            };
            let window = windows.entry(namespace_id.to_string()).or_default();
            if window
                .started
                .is_none_or(|started| started.elapsed() >= FREEZE_WINDOW)
            {
                *window = Window {
                    started: Some(std::time::Instant::now()),
                    acks: 0,
                    nacks: 0,
                };
                if let Ok(mut frozen) = self.frozen.lock() {
                    frozen.remove(namespace_id);
                }
            }
            if acked {
                window.acks += 1;
            } else {
                window.nacks += 1;
            }
            (window.acks + window.nacks, window.nacks)
        };

        if total < FREEZE_MIN_SAMPLES || nacks * 100 < FREEZE_NACK_PERCENT * total {
            return;
        }
        {
            let Ok(frozen) = self.frozen.lock() else {
                return;
            };
            if frozen.contains(namespace_id) {
                return;
            }
        }

        let ratio = nacks * 100 / total;
        let reason =
            format!("NACK 占比 {ratio}%（最近 {total} 条回执，阈值 {FREEZE_NACK_PERCENT}%）");
        // 自动动作没有自然人：actor 记成系统身份，审计里一眼能看出是机器干的
        let meta = xdsd_store::audit::Meta {
            actor: "system:nack-watch".to_string(),
            client_ip: None,
        };
        match xdsd_store::namespace::set_gray_freeze(&self.db, &meta, namespace_id, Some(&reason))
            .await
        {
            Ok(_) => {
                if let Ok(mut frozen) = self.frozen.lock() {
                    frozen.insert(namespace_id.to_string());
                }
                crate::metrics::record_error(
                    "push",
                    "gray_frozen",
                    "nack_watch",
                    Some(namespace_id),
                );
                warn!(
                    namespace = %namespace_id,
                    ratio,
                    total,
                    "NACK 超阈值，已冻结该空间的灰度；解除需人工操作"
                );
            }
            // 写库失败就让下一条回执再试：这个判定本来就在热路径上，不该拖垮回执采集
            Err(err) => warn!(
                namespace = %namespace_id,
                error = %err,
                "冻结灰度失败，稍后重试"
            ),
        }
    }

    /// 把攒下的回执写进 `push_results`。失败时把这一批并回待写队列，等下一轮重试。
    pub async fn flush(&self) {
        let drained: Vec<((String, i64), Pending)> = {
            let mut pending = self.pending.lock().await;
            std::mem::take(&mut *pending).into_iter().collect()
        };

        for ((namespace_id, version), batch) in drained {
            let result = PushResult {
                namespace_id: namespace_id.clone(),
                version,
                ack_count: batch.acks,
                nack_count: batch.nacks,
                nack_summary: batch.summary(),
            };
            if let Err(err) = push_result::record(&self.db, &result).await {
                warn!(
                    namespace = %namespace_id,
                    %version,
                    error = %err,
                    "推送结果落库失败，留到下一轮重试"
                );
                let mut pending = self.pending.lock().await;
                pending
                    .entry((namespace_id, version))
                    .or_default()
                    .absorb(batch);
            }
        }

        let service_drained: Vec<((String, i64, String, String), Pending)> = {
            let mut pending = self.service_pending.lock().await;
            std::mem::take(&mut *pending).into_iter().collect()
        };
        let mut service_rows = Vec::with_capacity(service_drained.len());
        let mut service_batches = Vec::with_capacity(service_drained.len());
        for (key, batch) in service_drained {
            let (namespace_id, version, type_url, service_id) = key.clone();
            service_rows.push(ServicePushResult {
                namespace_id,
                version,
                type_url,
                service_id,
                ack_count: batch.acks,
                nack_count: batch.nacks,
                nack_summary: batch.summary(),
            });
            service_batches.push((key, batch));
        }
        if let Err(err) = push_result::record_service_many(&self.db, &service_rows).await {
            warn!(
                rows = service_rows.len(),
                error = %err,
                "服务级推送结果落库失败，留到下一轮重试"
            );
            let mut pending = self.service_pending.lock().await;
            for (key, batch) in service_batches {
                pending.entry(key).or_default().absorb(batch);
            }
        }
    }

    /// 定时落库，直到进程停掉。
    pub async fn run(self) {
        loop {
            tokio::time::sleep(FLUSH_INTERVAL).await;
            self.flush().await;
        }
    }
}

/// 协议里的版本是十进制微秒串，落库用 `bigint`。
fn parse_version(raw: &str) -> Option<i64> {
    raw.parse::<i64>().ok().filter(|version| *version > 0)
}

/// 确认延迟（秒）。版本是空间级微秒时间戳，所以「现在 − 版本」就是「发布到确认」的间隔。
///
/// 只记 5 分钟以内的：客户端重启后补收旧配置、重连时确认很久以前的版本，这些历史欠账
/// 会把 P99 拉成一条没有意义的直线。负数（时钟回拨）直接丢，不记成 0。
fn ack_latency_seconds(version: i64) -> Option<f64> {
    const MAX_AGE_MICROS: i64 = 300_000_000;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_micros() as i64;
    let delta = now.checked_sub(version)?;
    if delta <= 0 || delta > MAX_AGE_MICROS {
        return None;
    }
    Some(delta as f64 / 1_000_000.0)
}

/// `type_url` → 指标标签用的短名。
pub(crate) fn kind_of(type_url: &str) -> &'static str {
    match type_url {
        t if t == ALL_TYPES[0] => "listener",
        t if t == ALL_TYPES[1] => "route",
        t if t == ALL_TYPES[2] => "cluster",
        t if t == ALL_TYPES[3] => "endpoint",
        _ => "other",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ack(version: &str) -> Feedback {
        Feedback::Ack {
            type_url: ALL_TYPES[3].to_string(),
            version: version.to_string(),
            service_ids: Vec::new(),
        }
    }

    fn ack_for_service(version: &str, service_id: &str) -> Feedback {
        Feedback::Ack {
            type_url: ALL_TYPES[3].to_string(),
            version: version.to_string(),
            service_ids: vec![service_id.to_string()],
        }
    }

    fn nack_for_service(version: &str, message: &str, service_id: &str) -> Feedback {
        Feedback::Nack {
            type_url: ALL_TYPES[3].to_string(),
            version: version.to_string(),
            message: message.to_string(),
            service_ids: vec![service_id.to_string()],
        }
    }

    #[test]
    fn parses_version_as_timestamp() {
        assert_eq!(
            parse_version("1700000000123456"),
            Some(1_700_000_000_123_456)
        );
        assert_eq!(parse_version(""), None);
        assert_eq!(parse_version("0"), None, "0 不是有效版本");
        assert_eq!(parse_version("abc"), None);
    }

    #[test]
    fn ack_latency_skips_history_and_future() {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("系统时钟在 1970 之后")
            .as_micros() as i64;
        assert!(
            ack_latency_seconds(now - 1_000_000).is_some(),
            "1 秒前的版本要记"
        );
        assert!(
            ack_latency_seconds(now - 3_600_000_000).is_none(),
            "1 小时前的历史欠账不记"
        );
        assert!(
            ack_latency_seconds(now + 1_000_000).is_none(),
            "未来时间不记"
        );
    }

    #[test]
    fn kinds_are_short_lowercase_names() {
        assert_eq!(kind_of(ALL_TYPES[0]), "listener");
        assert_eq!(kind_of(ALL_TYPES[1]), "route");
        assert_eq!(kind_of(ALL_TYPES[2]), "cluster");
        assert_eq!(kind_of(ALL_TYPES[3]), "endpoint");
        assert_eq!(kind_of("type.googleapis.com/unknown.Thing"), "other");
    }

    #[test]
    fn summary_dedups_messages_and_is_none_when_clean() {
        let mut pending = Pending::default();
        assert_eq!(pending.summary(), None, "没有错误就不该写摘要");

        pending.nacks = 3;
        *pending.errors.entry("vhost 为空".into()).or_insert(0) += 2;
        *pending.errors.entry("vhost 为空".into()).or_insert(0) += 1;
        let summary = pending.summary().expect("有错误应有摘要");
        let parsed: serde_json::Value =
            serde_json::from_str(&summary).expect("摘要必须是合法 JSON");
        assert_eq!(parsed[0]["message"], "vhost 为空");
        assert_eq!(parsed[0]["count"], 3, "同一消息应累加而不是重复列");
    }

    #[test]
    fn summary_keeps_a_bounded_number_of_kinds() {
        let mut pending = Pending::default();
        for i in 0..(MAX_ERROR_KINDS + 5) {
            pending.absorb(Pending {
                acks: 0,
                nacks: 1,
                errors: BTreeMap::from([(format!("err-{i}"), 1)]),
            });
        }
        assert_eq!(pending.errors.len(), MAX_ERROR_KINDS, "错误种类必须有上限");
        assert_eq!(
            pending.nacks,
            (MAX_ERROR_KINDS + 5) as i64,
            "截断只丢摘要，不丢计数"
        );
    }

    /// 真 PG：攒批 → 落库 → 再攒一批 → 累加，摘要与计数都要对得上
    #[tokio::test]
    async fn records_and_accumulates_in_postgres() {
        let db = crate::testdb::db().await;

        let name = format!("t-push-{}", std::process::id());
        let namespace = xdsd_store::namespace::create(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &name,
            None,
            None,
            None,
        )
        .await
        .expect("建空间失败");
        let service = xdsd_store::service::ensure(&db, &namespace.id, "push-target")
            .await
            .expect("创建服务失败");
        // 第二个服务用于验证一次 flush 内多行批量写入，以及「无摘要」那一行
        let other_service = xdsd_store::service::ensure(&db, &namespace.id, "push-other")
            .await
            .expect("创建第二个服务失败");

        let metrics = Arc::new(Metrics::default());
        let recorder = PushRecorder::new(db.clone(), metrics.clone());
        let version = "1700000000123456";

        recorder
            .record(
                &namespace.id,
                "proxy-1",
                &ack_for_service(version, &service.id),
            )
            .await;
        recorder
            .record(
                &namespace.id,
                "proxy-2",
                &ack_for_service(version, &service.id),
            )
            .await;
        recorder
            .record(
                &namespace.id,
                "proxy-2",
                &nack_for_service(version, "vhost 为空", &service.id),
            )
            .await;
        recorder
            .record(
                &namespace.id,
                "proxy-3",
                &nack_for_service(version, "vhost 为空", &service.id),
            )
            .await;
        recorder
            .record(
                &namespace.id,
                "proxy-1",
                &ack_for_service(version, &other_service.id),
            )
            .await;
        // 非回执与空版本不得进统计
        recorder
            .record(&namespace.id, "proxy-1", &Feedback::None)
            .await;
        recorder.record(&namespace.id, "proxy-1", &ack("")).await;
        recorder.flush().await;

        let stored = push_result::list(&db, &namespace.id, None, 10)
            .await
            .expect("查询失败");
        assert_eq!(stored.len(), 1);
        assert_eq!(stored[0].version, 1_700_000_000_123_456);
        assert_eq!(stored[0].ack_count, 2);
        assert_eq!(stored[0].nack_count, 2);
        let summary = stored[0].nack_summary.clone().expect("应有摘要");
        assert!(summary.contains("vhost 为空"), "实际: {summary}");

        let service_results = push_result::list_service(&db, &namespace.id, &service.id, None, 10)
            .await
            .expect("查询服务回执失败");
        assert_eq!(service_results.len(), 1);
        assert_eq!(service_results[0].ack_count, 2);
        assert_eq!(service_results[0].nack_count, 2);

        // 同一批里的另一行：没有 NACK 摘要，写回 NULL 而不是 JSON null
        let other_results =
            push_result::list_service(&db, &namespace.id, &other_service.id, None, 10)
                .await
                .expect("查询第二个服务回执失败");
        assert_eq!(other_results.len(), 1);
        assert_eq!(other_results[0].ack_count, 1);
        assert_eq!(other_results[0].nack_count, 0);
        assert_eq!(other_results[0].nack_summary, None);

        // 第二批：计数累加，摘要换成新窗口的
        recorder
            .record(&namespace.id, "proxy-1", &ack(version))
            .await;
        recorder.flush().await;
        let stored = push_result::list(&db, &namespace.id, None, 10)
            .await
            .expect("查询失败");
        assert_eq!(stored[0].ack_count, 3, "同版本必须累加而不是覆盖");
        assert_eq!(stored[0].nack_count, 2);

        // 指标按 (空间, 类型) 切分：Prometheus 侧只有类型，空间在内存副本里
        let labels = crate::metrics::KindLabels { kind: "endpoint" };
        assert_eq!(metrics.ads_acks.get_or_create(&labels).get(), 3);
        assert_eq!(metrics.ads_nacks.get_or_create(&labels).get(), 2);
        let per_ns = metrics.push_stats(Some(&namespace.id));
        assert_eq!(per_ns.len(), 1);
        assert_eq!(per_ns[0].2.acked, 3);
        assert_eq!(per_ns[0].2.nacked, 2);

        // 时间过滤：未来的起点查不到
        let future = "2999-01-01T00:00:00Z";
        let none = push_result::list(&db, &namespace.id, Some(future), 10)
            .await
            .expect("查询失败");
        assert!(none.is_empty(), "时间过滤应生效");

        xdsd_store::namespace::delete(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &namespace.id,
        )
        .await
        .expect("删空间失败");
    }
}
