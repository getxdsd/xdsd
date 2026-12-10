//! 控制面指标。名字一律 `xdsd_` 前缀 + `snake_case`，标签值用小写。
//!
//! 数据全在**进程内存**里，两个出口：
//! - `/metrics`（管理 HTTP 面）：只出**全局**聚合（不带空间标签，免得时序数按空间数翻倍）；
//! - `/api/v1/stats`、`/api/v1/namespaces/{ns}/stats`：控制台用，可以按空间切片。
//!
//! 两条由此而来的固有性质（不是缺陷，是选择的代价）：
//! - **重启归零**：这里没有落库，控制台看到的是「自本次启动以来」；
//! - **多副本各算各的**：每个进程一份。真要多副本汇总，得靠 Prometheus，或者以后再说。

use std::collections::HashMap;
use std::sync::{Mutex, OnceLock};
use std::time::Instant;

use prometheus_client::encoding::EncodeLabelSet;
use prometheus_client::metrics::counter::Counter;
use prometheus_client::metrics::family::Family;
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::metrics::histogram::{Histogram, exponential_buckets};
use prometheus_client::registry::Registry;
use std::sync::atomic::AtomicI64;

/// 推送回执给 Prometheus 的标签：**只有资源类型**。
///
/// 空间维度留在内存里给控制台用（见 [`Metrics::push_by_ns`]）——把空间放进指标标签，
/// 空间一多就是 N 倍时序，而 Prometheus 上「查某个空间」本来也没人做。
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct KindLabels {
    pub kind: &'static str,
}

/// HTTP 计数标签：路由模板 + 状态码。
///
/// 用**模板**（`/api/v1/namespaces/{ns}/configs`）而不是真实路径：真实路径带 id，
/// 每个 id 都是一条新时序。
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct HttpLabels {
    pub route: String,
    pub status: String,
}

/// 只有路由模板的标签（延迟直方图用）：状态码不进标签，否则基数再乘一倍。
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct RouteLabel {
    pub route: String,
}

/// 错误计数给 Prometheus 的标签：类别 + 代码。空间不进标签，理由同上。
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct ErrorLabels {
    pub kind: &'static str,
    pub code: String,
}

/// Redis 往返耗时的标签：**固定的短操作名**（`register` / `renew` / `snapshot` …）。
///
/// 不用命令原文或脚本名：那两样会随实现演进变化，标签基数跟着漂，看板迟早对不上。
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct OpLabels {
    pub op: &'static str,
}

/// 一次错误的身份。**全部是有限枚举，不含自由文本**。
///
/// `code` 只放「能分类的东西」：SQLSTATE、HTTP 状态码、静态的原因是。放原始 message
/// 就没有分类价值了，而且很容易把 SQL、参数、用户输入一起带进监控系统。
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub struct ErrorKey {
    /// `http` / `push` / `snapshot` / `db` / `invariant`
    pub kind: &'static str,
    pub code: String,
    /// 发生位置：路由模板或操作名（`config.publish`）
    pub op: String,
    /// 归属空间；全局事件为 `None`
    pub namespace: Option<String>,
}

#[derive(Clone, Debug)]
pub struct ErrorStat {
    pub count: u64,
    /// 最近一次出现**之后过了多久**由读取方现算；存时刻而不是秒数，
    /// 否则「多久以前」会永远停在写入那一刻的值上。
    pub last_seen: std::time::Instant,
}

/// 某个实例最近一次推送回执。
///
/// 协议里的 feedback 带 `node.id`，但 `push_results` 是按 (空间, 版本) 聚合的，
/// 拆不到实例；所以实例维度留在内存里，跟着 `push_results` 的写入点一起记。
#[derive(Clone, Copy, Debug)]
pub struct ClientPush {
    pub version: i64,
    pub acked: bool,
    /// 回执到达时刻；对外报「多久以前」时现算，不存秒数
    pub at: std::time::Instant,
}

/// 某空间某类资源的推送回执。
#[derive(Clone, Copy, Debug, Default)]
pub struct PushStat {
    pub acked: u64,
    pub nacked: u64,
}

/// 实例回执表的容量上限。实例总数受注册表约束，这里只是兜底防漏删。
const MAX_CLIENT_PUSH: usize = 4096;

/// 内存里最多保留多少个不同的错误身份。
///
/// 不设上限的话，一个把 id 拼进 `op` 的 bug 就能把内存吃光——这类表最怕的就是
/// 「键的基数不受控」，所以宁可淘汰旧的，也不无限长。
const MAX_ERROR_KEYS: usize = 512;

/// 资源构建质量计数：非零就说明注册端/编码端有数据问题。
#[derive(Clone, Copy, Debug, Default)]
struct BuildQuality {
    invalid_endpoints: u64,
    duplicate_endpoints: u64,
    tag_variants_truncated: u64,
    name_collisions: u64,
}

/// 进程内共享的指标句柄。内部全是原子量或短锁，克隆只是拿同一份计数。
pub struct Metrics {
    /// 当前打开的 ADS 流数量。
    pub ads_streams: Gauge<i64, AtomicI64>,
    /// 当前打开的管理面 WebSocket 连接数。
    pub ws_connections: Gauge<i64, AtomicI64>,
    /// 已下发的 DiscoveryResponse 条数。
    pub ads_responses: Counter,
    /// 客户端确认收下（ACK）的次数，按资源类型。
    pub ads_acks: Family<KindLabels, Counter>,
    /// 客户端拒收（NACK）的次数，按资源类型。NACK 率在 PromQL 里算。
    pub ads_nacks: Family<KindLabels, Counter>,
    /// 已下发的资源字节数，按资源类型。只保留全局聚合，不按空间拆标签。
    pub ads_response_bytes: Family<KindLabels, Counter>,
    /// 下发字节总数，给控制台概览用（Prometheus 已按类型分别输出）。
    pub response_bytes_total: Counter,
    /// 资源构建质量：端点无法解析。
    pub build_invalid_endpoints: Counter,
    /// 资源构建质量：重复端点被合并。
    pub build_duplicate_endpoints: Counter,
    /// 资源构建质量：tag 变体超过上限被截断。
    pub build_tag_variants_truncated: Counter,
    /// 资源构建质量：生成资源名冲突。
    pub build_name_collisions: Counter,
    /// 暂停期间被压下的变更推送次数。
    pub push_suppressed: Counter,
    /// 当前是否处于暂停（1 = 有全局或空间级暂停）。
    pub push_paused: Gauge<i64, AtomicI64>,
    /// 快照刷新：成功（含内容未变的空刷新）。
    pub snapshot_refreshed: Counter,
    /// 快照刷新：因骤降被拒。
    pub snapshot_rejected: Counter,
    /// 快照刷新：连续被拒后强制应用。
    pub snapshot_forced: Counter,
    /// 快照刷新：Redis 读失败。
    pub snapshot_read_failed: Counter,
    /// 全部空间的当前实例总数。
    pub instances: Gauge<i64, AtomicI64>,
    /// HTTP 请求数，按路由模板与状态码。
    pub requests: Family<HttpLabels, Counter>,
    /// HTTP 请求耗时（秒），按路由模板。桶从 5ms 到 ~10s，够覆盖「快」和「慢得离谱」。
    pub request_duration: Family<RouteLabel, Histogram>,
    /// 快照刷新的整轮耗时（秒）：DB 与 Redis 的主要热路径都在这条里，
    /// 没有逐条 SQL 的埋点时，它是「数据面延迟」最接近的代理指标。
    pub snapshot_duration: Histogram,
    /// 推送确认延迟（秒）：资源集版本（微秒时间戳）到收到 ACK / NACK 的间隔。
    pub push_ack_latency: Histogram,
    /// 数据库连接池：抓取 `/metrics` 那一刻的采样值。
    pub db_pool_size: Gauge<i64, AtomicI64>,
    pub db_pool_idle: Gauge<i64, AtomicI64>,
    pub db_pool_max: Gauge<i64, AtomicI64>,
    /// Redis 往返耗时（秒），按操作名。store 只报「一次往返」，不报单条命令。
    pub redis_command: Family<OpLabels, Histogram>,
    /// 进程常驻内存（字节），抓取时采样。
    pub process_rss: Gauge<i64, AtomicI64>,
    /// 错误计数，按类别与代码（全局）。
    pub errors_total: Family<ErrorLabels, Counter>,
    /// Webhook 投递结果，按 delivered / failed。
    pub webhook_deliveries: Family<crate::xds::webhook::WebhookResultLabels, Counter>,
    /// Webhook 被压下的事件（硬限流），按原因。
    pub webhook_suppressed: Family<crate::xds::webhook::WebhookSuppressLabels, Counter>,

    /// 空间维度的推送回执：**只给控制台**，不注册进 Prometheus。
    push_by_ns: Mutex<HashMap<(String, &'static str), PushStat>>,
    /// 空间维度的资源构建质量：只给控制台，不注册进 Prometheus。
    build_by_ns: Mutex<HashMap<String, BuildQuality>>,
    /// HTTP 计数在内存里的同一份副本（`Family` 没有遍历接口，控制台要读就这样存一份）。
    http_by_route: Mutex<HashMap<(String, String), u64>>,
    /// 每个实例最近一次推送回执：`(空间, 实例 id)`。
    push_by_client: Mutex<HashMap<(String, String), ClientPush>>,
    /// 错误明细（计数 + 最近一次出现时间）：同样只给控制台。
    errors: Mutex<HashMap<ErrorKey, ErrorStat>>,
    /// 进程启动时刻，用来算「自启动以来」。
    started: OnceLock<Instant>,
}

impl Default for Metrics {
    fn default() -> Self {
        Self {
            ads_streams: Gauge::default(),
            ws_connections: Gauge::default(),
            ads_responses: Counter::default(),
            ads_acks: Family::default(),
            ads_nacks: Family::default(),
            ads_response_bytes: Family::default(),
            response_bytes_total: Counter::default(),
            build_invalid_endpoints: Counter::default(),
            build_duplicate_endpoints: Counter::default(),
            build_tag_variants_truncated: Counter::default(),
            build_name_collisions: Counter::default(),
            push_suppressed: Counter::default(),
            push_paused: Gauge::default(),
            snapshot_refreshed: Counter::default(),
            snapshot_rejected: Counter::default(),
            snapshot_forced: Counter::default(),
            snapshot_read_failed: Counter::default(),
            instances: Gauge::default(),
            requests: Family::default(),
            // 5ms 起、每桶翻倍、共 12 个桶 → 覆盖 5ms ~ 10s。
            // 更细的桶在控制面这个量级下只会让时序变胖，不会让结论更准
            // 直方图不是 Default，Family 得给它一个构造器：每个新路由注册时各建一个同桶的
            request_duration: Family::new_with_constructor(|| {
                Histogram::new(exponential_buckets(0.005, 2.0, 12))
            }),
            snapshot_duration: Histogram::new(exponential_buckets(0.005, 2.0, 12)),
            // 确认延迟从 50ms 起、每桶翻倍、共 10 个桶 → 覆盖 50ms ~ 25s。
            // 比这更慢的回执基本是「客户端才起来，补收了一版旧配置」，不该混进 P99
            push_ack_latency: Histogram::new(exponential_buckets(0.05, 2.0, 10)),
            db_pool_size: Gauge::default(),
            db_pool_idle: Gauge::default(),
            db_pool_max: Gauge::default(),
            // Redis 往返：0.2ms 起、每桶 ×3、共 8 个桶 → 0.2ms ~ 437ms。
            // 再慢就不是 Redis 的事了（网络、阻塞脚本），分桶到毫秒以下没有意义
            redis_command: Family::new_with_constructor(|| {
                Histogram::new(exponential_buckets(0.0002, 3.0, 8))
            }),
            process_rss: Gauge::default(),
            errors_total: Family::default(),
            webhook_deliveries: Family::default(),
            webhook_suppressed: Family::default(),
            push_by_ns: Mutex::new(HashMap::new()),
            build_by_ns: Mutex::new(HashMap::new()),
            http_by_route: Mutex::new(HashMap::new()),
            push_by_client: Mutex::new(HashMap::new()),
            errors: Mutex::new(HashMap::new()),
            started: OnceLock::new(),
        }
    }
}

impl Metrics {
    /// 记一次下发响应的资源字节数；只按资源类型聚合，避免空间数放大时序。
    pub fn record_response_bytes(&self, kind: &'static str, bytes: u64) {
        self.ads_response_bytes
            .get_or_create(&KindLabels { kind })
            .inc_by(bytes);
        self.response_bytes_total.inc_by(bytes);
    }

    /// 记一次资源构建报告。全局计数器给 Prometheus，按空间表给控制台。
    pub fn record_build_report(&self, namespace: &str, report: &xdsd_core::resources::BuildReport) {
        let values = [
            (
                report.invalid_endpoints,
                &self.build_invalid_endpoints,
                "invalidEndpoints",
            ),
            (
                report.duplicate_endpoints,
                &self.build_duplicate_endpoints,
                "duplicateEndpoints",
            ),
            (
                report.tag_variants_truncated,
                &self.build_tag_variants_truncated,
                "tagVariantsTruncated",
            ),
            (
                report.name_collisions,
                &self.build_name_collisions,
                "nameCollisions",
            ),
        ];
        let Ok(mut map) = self.build_by_ns.lock() else {
            return;
        };
        let entry = map.entry(namespace.to_string()).or_default();
        for (value, counter, kind) in values {
            if value == 0 {
                continue;
            }
            counter.inc_by(value as u64);
            match kind {
                "invalidEndpoints" => entry.invalid_endpoints += value as u64,
                "duplicateEndpoints" => entry.duplicate_endpoints += value as u64,
                "tagVariantsTruncated" => entry.tag_variants_truncated += value as u64,
                "nameCollisions" => entry.name_collisions += value as u64,
                _ => {}
            }
        }
    }

    /// 资源构建质量；`namespace = None` 返回全部空间。
    pub fn quality_stats(&self, namespace: Option<&str>) -> Vec<(String, &'static str, u64)> {
        let Ok(map) = self.build_by_ns.lock() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for (namespace_id, quality) in map.iter() {
            if namespace.is_some_and(|wanted| wanted != namespace_id) {
                continue;
            }
            for (kind, count) in [
                ("invalidEndpoints", quality.invalid_endpoints),
                ("duplicateEndpoints", quality.duplicate_endpoints),
                ("tagVariantsTruncated", quality.tag_variants_truncated),
                ("nameCollisions", quality.name_collisions),
            ] {
                if count > 0 {
                    out.push((namespace_id.clone(), kind, count));
                }
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(b.1)));
        out
    }

    /// 记一次推送回执：Prometheus 拿到按类型聚合的计数，控制台拿到按空间的。
    pub fn record_push_result(&self, namespace: &str, kind: &'static str, acked: bool) {
        let labels = KindLabels { kind };
        if acked {
            self.ads_acks.get_or_create(&labels).inc();
        } else {
            self.ads_nacks.get_or_create(&labels).inc();
        }
        if let Ok(mut map) = self.push_by_ns.lock() {
            let entry = map.entry((namespace.to_string(), kind)).or_default();
            if acked {
                entry.acked += 1;
            } else {
                entry.nacked += 1;
            }
        }
    }

    /// 记一个实例的推送回执（覆盖上一条：实例页只关心「最近一次」）。
    pub fn record_client_push(&self, namespace: &str, client: &str, version: i64, acked: bool) {
        let Ok(mut map) = self.push_by_client.lock() else {
            return;
        };
        if map.len() >= MAX_CLIENT_PUSH
            && !map.contains_key(&(namespace.to_string(), client.to_string()))
            && let Some(oldest) = map
                .iter()
                .min_by_key(|(_, stat)| stat.at)
                .map(|(key, _)| key.clone())
        {
            map.remove(&oldest);
        }
        map.insert(
            (namespace.to_string(), client.to_string()),
            ClientPush {
                version,
                acked,
                at: std::time::Instant::now(),
            },
        );
    }

    /// 取某个实例最近一次回执。
    pub fn client_push(&self, namespace: &str, client: &str) -> Option<ClientPush> {
        self.push_by_client.lock().ok().and_then(|map| {
            map.get(&(namespace.to_string(), client.to_string()))
                .copied()
        })
    }

    /// 记一次 HTTP 请求耗时（秒）。
    pub fn observe_request_duration(&self, route: &str, seconds: f64) {
        self.request_duration
            .get_or_create(&RouteLabel {
                route: route.to_string(),
            })
            .observe(seconds);
    }

    /// 记一次快照刷新耗时（秒）。
    pub fn observe_snapshot_duration(&self, seconds: f64) {
        self.snapshot_duration.observe(seconds);
    }

    /// 记一次推送确认延迟（秒）。
    pub fn observe_push_ack_latency(&self, seconds: f64) {
        self.push_ack_latency.observe(seconds);
    }

    /// 记下连接池此刻的水位。只在抓取指标时采样，不进请求热路径。
    pub fn set_db_pool(&self, size: u32, idle: u32, max: u32) {
        self.db_pool_size.set(i64::from(size));
        self.db_pool_idle.set(i64::from(idle));
        self.db_pool_max.set(i64::from(max));
    }

    /// 记一次 Redis 往返耗时（秒）。
    pub fn observe_redis_command(&self, op: &'static str, seconds: f64) {
        self.redis_command
            .get_or_create(&OpLabels { op })
            .observe(seconds);
    }

    /// 记下进程常驻内存（字节）。
    pub fn set_process_rss(&self, bytes: i64) {
        self.process_rss.set(bytes);
    }

    /// 记一次 HTTP 请求：Prometheus 与内存副本各记一份。
    pub fn observe_request(&self, route: &str, status: u16) {
        let labels = HttpLabels {
            route: route.to_string(),
            status: status.to_string(),
        };
        self.requests.get_or_create(&labels).inc();
        if let Ok(mut map) = self.http_by_route.lock() {
            *map.entry((labels.route, labels.status)).or_insert(0) += 1;
        }
    }

    /// 记一次错误。
    ///
    /// 键的基数有上限（[`MAX_ERROR_KEYS`]）：满了就淘汰「最久没再出现」的那条，
    /// 而不是让内存跟着基数一起涨。
    pub fn record_error(&self, key: ErrorKey) {
        self.errors_total
            .get_or_create(&ErrorLabels {
                kind: key.kind,
                code: key.code.clone(),
            })
            .inc();

        let now = std::time::Instant::now();
        let Ok(mut errors) = self.errors.lock() else {
            return;
        };
        if let Some(stat) = errors.get_mut(&key) {
            stat.count += 1;
            stat.last_seen = now;
            return;
        }
        if errors.len() >= MAX_ERROR_KEYS
            && let Some(oldest) = errors
                .iter()
                .min_by_key(|(_, stat)| stat.last_seen)
                .map(|(key, _)| key.clone())
        {
            errors.remove(&oldest);
        }
        errors.insert(
            key,
            ErrorStat {
                count: 1,
                last_seen: now,
            },
        );
    }

    /// 「自本次启动以来」的秒数；还没标记启动时返回 0。
    pub fn uptime_secs(&self) -> u64 {
        self.started
            .get()
            .map(|at| at.elapsed().as_secs())
            .unwrap_or(0)
    }

    /// 标记启动时刻（进程启动调用一次）。
    pub fn mark_started(&self) {
        let _ = self.started.set(Instant::now());
    }

    /// 推送回执快照；`namespace` 为 `None` 时给全部空间。
    pub fn push_stats(&self, namespace: Option<&str>) -> Vec<(String, &'static str, PushStat)> {
        let Ok(map) = self.push_by_ns.lock() else {
            return Vec::new();
        };
        let mut out: Vec<(String, &'static str, PushStat)> = map
            .iter()
            .filter(|((ns, _), _)| namespace.is_none_or(|want| want == ns))
            .map(|((ns, kind), stat)| (ns.clone(), *kind, *stat))
            .collect();
        out.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(b.1)));
        out
    }

    /// 错误快照：按次数降序（最吵的排前面）；`namespace` 为 `None` 时给全部。
    pub fn error_stats(&self, namespace: Option<&str>) -> Vec<(ErrorKey, ErrorStat)> {
        let Ok(errors) = self.errors.lock() else {
            return Vec::new();
        };
        let mut out: Vec<(ErrorKey, ErrorStat)> = errors
            .iter()
            .filter(|(key, _)| match namespace {
                // 进空间时只看该空间自己的：全局错误（DB、panic）在那个页面上没有归属，
                // 混进去只会让人以为「这个空间出问题了」
                Some(ns) => key.namespace.as_deref() == Some(ns),
                None => true,
            })
            .map(|(key, stat)| (key.clone(), stat.clone()))
            .collect();
        out.sort_by(|a, b| b.1.count.cmp(&a.1.count).then(a.0.op.cmp(&b.0.op)));
        out
    }

    /// HTTP 计数快照。
    pub fn http_stats(&self) -> Vec<(String, String, u64)> {
        let Ok(map) = self.http_by_route.lock() else {
            return Vec::new();
        };
        let mut out: Vec<(String, String, u64)> = map
            .iter()
            .map(|((route, status), count)| (route.clone(), status.clone(), *count))
            .collect();
        out.sort_by(|a, b| b.2.cmp(&a.2).then(a.0.cmp(&b.0)));
        out
    }

    /// 注册进指标注册表。注册后仍持有同一份指标，可直接继续读写。
    pub fn register(&self, registry: &mut Registry) {
        registry.register(
            "xdsd_ads_streams",
            "当前打开的 ADS 流数量",
            self.ads_streams.clone(),
        );
        registry.register(
            "xdsd_ws_connections",
            "当前打开的管理面 WebSocket 连接数",
            self.ws_connections.clone(),
        );
        registry.register(
            "xdsd_ads_responses",
            "已下发的 DiscoveryResponse 总数",
            self.ads_responses.clone(),
        );
        registry.register(
            "xdsd_ads_acks",
            "客户端确认收到的次数",
            self.ads_acks.clone(),
        );
        registry.register("xdsd_ads_nacks", "客户端拒收的次数", self.ads_nacks.clone());
        registry.register(
            "xdsd_ads_response_bytes",
            "已下发的资源字节数（按 type_url 聚合）",
            self.ads_response_bytes.clone(),
        );
        registry.register(
            "xdsd_build_invalid_endpoints",
            "资源构建：无法解析的端点",
            self.build_invalid_endpoints.clone(),
        );
        registry.register(
            "xdsd_build_duplicate_endpoints",
            "资源构建：重复端点",
            self.build_duplicate_endpoints.clone(),
        );
        registry.register(
            "xdsd_build_tag_variants_truncated",
            "资源构建：tag 变体被截断",
            self.build_tag_variants_truncated.clone(),
        );
        registry.register(
            "xdsd_build_name_collisions",
            "资源构建：资源名冲突",
            self.build_name_collisions.clone(),
        );
        registry.register(
            "xdsd_push_suppressed",
            "暂停期间被压下的推送次数",
            self.push_suppressed.clone(),
        );
        registry.register(
            "xdsd_push_paused",
            "是否处于暂停（1 = 是）",
            self.push_paused.clone(),
        );
        registry.register(
            "xdsd_snapshot_refreshed",
            "快照刷新成功次数",
            self.snapshot_refreshed.clone(),
        );
        registry.register(
            "xdsd_snapshot_rejected",
            "快照刷新因骤降被拒次数",
            self.snapshot_rejected.clone(),
        );
        registry.register(
            "xdsd_snapshot_forced",
            "快照刷新被强制应用次数",
            self.snapshot_forced.clone(),
        );
        registry.register(
            "xdsd_snapshot_read_failed",
            "快照读取 Redis 失败次数",
            self.snapshot_read_failed.clone(),
        );
        registry.register(
            "xdsd_instances",
            "全部空间的当前实例总数",
            self.instances.clone(),
        );
        registry.register("xdsd_http_requests", "HTTP 请求数", self.requests.clone());
        registry.register(
            "xdsd_http_request_duration_seconds",
            "HTTP 请求耗时（秒）",
            self.request_duration.clone(),
        );
        registry.register(
            "xdsd_snapshot_refresh_duration_seconds",
            "快照刷新一轮的耗时（秒）",
            self.snapshot_duration.clone(),
        );
        registry.register(
            "xdsd_push_ack_latency_seconds",
            "资源集版本到收到回执的间隔（秒）",
            self.push_ack_latency.clone(),
        );
        registry.register(
            "xdsd_db_pool_size",
            "数据库连接池当前连接数",
            self.db_pool_size.clone(),
        );
        registry.register(
            "xdsd_db_pool_idle",
            "数据库连接池空闲连接数",
            self.db_pool_idle.clone(),
        );
        registry.register(
            "xdsd_db_pool_max",
            "数据库连接池上限",
            self.db_pool_max.clone(),
        );
        registry.register(
            "xdsd_redis_command_duration_seconds",
            "Redis 往返耗时（秒），按操作名",
            self.redis_command.clone(),
        );
        registry.register(
            "xdsd_process_resident_memory_bytes",
            "进程常驻内存（字节）",
            self.process_rss.clone(),
        );
        registry.register(
            "xdsd_errors",
            "错误数（按类别与代码）",
            self.errors_total.clone(),
        );
        registry.register(
            "xdsd_webhook_deliveries",
            "Webhook 投递结果计数（按 delivered / failed）",
            self.webhook_deliveries.clone(),
        );
        registry.register(
            "xdsd_webhook_suppressed",
            "Webhook 被压下的事件计数（按原因）",
            self.webhook_suppressed.clone(),
        );
    }
}

/// 进程内唯一的指标实例。
///
/// 用全局单例是为了让「不持有 `Ctx` 的地方」（中间件、panic hook、刷新循环）
/// 也能记账；`Ctx` 里仍然保存同一份 `Arc`，两条路指向同一份数据。
static GLOBAL: OnceLock<std::sync::Arc<Metrics>> = OnceLock::new();

/// 安装全局指标句柄（进程启动时调用一次，重复调用无副作用）。
pub fn install(metrics: &std::sync::Arc<Metrics>) {
    let _ = GLOBAL.set(metrics.clone());
    metrics.mark_started();
}

/// 取全局指标；未安装时返回 `None`（测试里常见），调用方按「不记账」处理。
pub fn global() -> Option<&'static std::sync::Arc<Metrics>> {
    GLOBAL.get()
}

/// 记一次 Redis 往返耗时：给 store 的 observer 用的入口（store 不依赖本模块）。
pub fn observe_redis(op: &'static str, seconds: f64) {
    if let Some(metrics) = global() {
        metrics.observe_redis_command(op, seconds);
    }
}

/// 进程常驻内存（字节）。
///
/// **故意不引 `sysinfo`**：起一次 `ps -o rss=` 读 RSS，抓取频率（通常 15s 一次）下这点
/// 开销可以忽略，也不必为一条指标背一个新依赖。
///
/// 只暴露 RSS、不暴露 CPU：`ps` 的 `%cpu` 在 Linux 是进程生命周期均值、在 macOS 是近期值，
/// 同一个指标名装两种含义比没有更糟——容量判断会被带偏。要 CPU 用宿主机侧的
/// process-exporter，那才是口径统一的做法。
pub fn sample_rss_bytes() -> Option<i64> {
    let pid = std::process::id().to_string();
    let output = std::process::Command::new("ps")
        .args(["-o", "rss=", "-p", &pid])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    // 两个平台的 `rss=` 单位都是 KiB
    let kib: i64 = String::from_utf8_lossy(&output.stdout)
        .trim()
        .parse()
        .ok()?;
    (kib > 0).then_some(kib * 1024)
}

/// 记一次错误：给不持有 `Ctx` 的代码用的便捷入口。
pub fn record_error(
    kind: &'static str,
    code: impl Into<String>,
    op: impl Into<String>,
    namespace: Option<&str>,
) {
    if let Some(metrics) = global() {
        metrics.record_error(ErrorKey {
            kind,
            code: code.into(),
            op: op.into(),
            namespace: namespace.map(str::to_string),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 带标签的指标只有在 `/metrics` 编码时才暴露格式问题（注册期不校验标签），
    /// 这里直接编码一遍钉死标签名与 `_total` 后缀。
    #[test]
    fn push_labels_encode() {
        let mut registry = Registry::default();
        let metrics = Metrics::default();
        metrics.register(&mut registry);

        metrics.record_push_result("ns-1", "endpoint", true);
        metrics.record_push_result("ns-1", "endpoint", false);
        metrics.record_response_bytes("cluster", 42);
        metrics.record_build_report(
            "ns-1",
            &xdsd_core::resources::BuildReport {
                invalid_endpoints: 1,
                duplicate_endpoints: 2,
                tag_variants_truncated: 0,
                name_collisions: 3,
                ..Default::default()
            },
        );

        let mut body = String::new();
        prometheus_client::encoding::text::encode(&mut body, &registry).expect("编码失败");
        assert!(body.contains("xdsd_ads_nacks_total"), "实际: {body}");
        assert!(body.contains("xdsd_ads_acks_total"), "实际: {body}");
        assert!(body.contains("xdsd_ws_connections"), "实际: {body}");
        assert!(
            body.contains("xdsd_ads_response_bytes_total"),
            "实际: {body}"
        );
        assert!(
            body.contains("xdsd_build_invalid_endpoints_total"),
            "实际: {body}"
        );
        assert!(body.contains(r#"kind="endpoint""#), "实际: {body}");
        // 空间不进 Prometheus 标签：这是「空间一多时序就翻倍」的那条约定
        assert!(
            !body.contains("namespace="),
            "空间不该出现在指标标签里: {body}"
        );
        let quality = metrics.quality_stats(Some("ns-1"));
        assert_eq!(quality.len(), 3, "零值不进质量列表");
        assert!(
            quality
                .iter()
                .any(|(_, kind, count)| *kind == "nameCollisions" && *count == 3)
        );
    }

    /// 错误按「类别 + 代码 + 位置 + 空间」合并计数，并且能被空间过滤。
    #[test]
    fn errors_merge_and_filter_by_namespace() {
        let metrics = Metrics::default();
        for _ in 0..3 {
            metrics.record_error(ErrorKey {
                kind: "http",
                code: "500".into(),
                op: "/api/v1/namespaces/{ns}/configs".into(),
                namespace: Some("ns-1".into()),
            });
        }
        metrics.record_error(ErrorKey {
            kind: "http",
            code: "500".into(),
            op: "/api/v1/users".into(),
            namespace: None,
        });

        assert_eq!(metrics.error_stats(None).len(), 2, "两个不同的键");
        let mine = metrics.error_stats(Some("ns-1"));
        assert_eq!(mine.len(), 1, "进空间只看自己的");
        assert_eq!(mine[0].1.count, 3, "同一个键的三次要合并成一条");
    }

    /// 键的基数有上限：满了淘汰最久未出现的，内存不跟着基数涨。
    #[test]
    fn error_keys_are_capped() {
        let metrics = Metrics::default();
        for i in 0..(MAX_ERROR_KEYS + 10) {
            metrics.record_error(ErrorKey {
                kind: "http",
                code: "500".into(),
                op: format!("/route/{i}"),
                namespace: None,
            });
        }
        assert!(metrics.error_stats(None).len() <= MAX_ERROR_KEYS);
    }
}
