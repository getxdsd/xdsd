//! 策略字段 → xDS 资源的翻译。
//!
//! 这一层是**唯一**把「人写的策略」变成 Envoy proto 字段的地方。存储、版本、
//! 展开都不碰 proto；proto 升级只改这里（`policy-uat.md` 7.4）。
//!
//! 映射表（与 `xdsd_core::policy` 的模块注释一一对应）：
//!
//! | 策略字段 | 落点 |
//! |---|---|
//! | `timeout_ms` | RDS 路由的 `timeout`（`0` = 禁用，保持原样） |
//! | `retry` | RDS 的 `retry_policy`（触发条件固定为安全集合，不对外暴露） |
//! | `lb` | CDS 的 `lb_policy` |
//! | `connect_pool.max_connections` | CDS 的 `circuit_breakers.thresholds[0].max_connections` |
//! | `health_check` | CDS 的 `health_checks[0]`（HTTP 主动检查） |
//! | `routes` | RDS vhost 的额外路由，插在默认 `/` 路由**之前** |
//! | `gray` | RDS 主 vhost 默认路由的 `weighted_clusters`（主集群 + `service@tag`） |
//!
//! **没配策略时，翻译结果必须与全默认逐字节一致**——这是兼容底线，
//! `resources` 的测试拿 `build` 与 `build_with_policies(空)` 对比钉住。
//!
//! `raw` 暂未翻译：它是「原样并入 proto」，需要 proto ↔ JSON 的双向映射（`pbjson`），
//! 只为兜底一个不建议使用的字段引入依赖不划算。它会在 `BuildReport` 里记一条，
//! 避免「配了却没生效」变成静默。

use envoy_types::pb;
use envoy_types::pb::envoy::config::cluster::v3 as cluster_pb;
use envoy_types::pb::envoy::config::core::v3 as core_pb;
use envoy_types::pb::envoy::config::route::v3 as route_pb;

use envoy_types::pb::envoy::r#type::matcher::v3 as matcher_pb;

/// 与 `resources` 一致的时间类型别名。
mod wkt {
    pub use super::pb::google::protobuf::{Duration, UInt32Value};
}

use crate::policy::{
    Gray, HealthCheck, LbPolicy, Match, OutlierDetection, Policy, Retry, RouteRule,
};

/// 重试触发条件：固定为这几个安全项，不对外暴露。
///
/// 改这个集合等于改语义，必须走代码评审而不是策略配置。
const RETRY_ON: &str = "connect-failure,refused-stream,unavailable,cancelled";

/// 作用到 Cluster 上的字段。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ClusterOverlay {
    pub lb: Option<cluster_pb::cluster::LbPolicy>,
    pub max_connections: Option<u32>,
    pub health_check: Option<core_pb::HealthCheck>,
    pub outlier_detection: Option<cluster_pb::OutlierDetection>,
}

/// 灰度目标：默认路由按权重在主集群与 `service@tag` 之间分流。
///
/// `weight` 只保留**真正需要加权**的区间（1~99）：
/// - `0` 是「关掉灰度」，翻译结果与没配 `gray` 完全一致；
/// - `100` 是「全量切到灰度集群」，此时不需要加权，直接路由到 tag 集群。
///
/// 这两种折叠都在 [`overlay`] 里做完，资源层不必再判。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GrayTarget {
    pub tag: String,
    /// 打到 tag 集群的百分比（1~99）。
    pub weight: u32,
}

/// 作用到 RouteConfiguration / vhost 上的字段。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct RouteOverlay {
    /// 默认路由的超时；`None` = 保持原行为（gRPC 的 0）。
    pub timeout: Option<wkt::Duration>,
    pub retry: Option<route_pb::RetryPolicy>,
    /// 额外路由，按策略里的顺序，插在默认路由之前。
    pub extra: Vec<route_pb::Route>,
    /// 灰度分流；`None` = 不分流。
    pub gray: Option<GrayTarget>,
}

/// 一份策略对应的两层覆盖。
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Overlay {
    pub cluster: ClusterOverlay,
    pub route: RouteOverlay,
    /// 配了但没翻译的字段（`gray` / `raw`），用于 `BuildReport`。
    pub ignored: Vec<&'static str>,
}

/// 把策略翻译成覆盖。`None` 走全默认。
pub fn overlay(policy: Option<&Policy>) -> Overlay {
    let Some(policy) = policy else {
        return Overlay::default();
    };
    let mut ignored = Vec::new();
    if policy.raw.is_some() {
        ignored.push("raw");
    }
    Overlay {
        cluster: ClusterOverlay {
            lb: policy.lb.map(lb_policy),
            max_connections: policy
                .connect_pool
                .as_ref()
                .map(|pool| pool.max_connections),
            health_check: policy.health_check.as_ref().map(health_check),
            outlier_detection: policy.outlier_detection.as_ref().map(outlier_detection),
        },
        route: RouteOverlay {
            timeout: policy.timeout_ms.map(duration_ms),
            retry: policy.retry.as_ref().map(retry_policy),
            extra: policy.routes.iter().map(extra_route).collect(),
            gray: policy.gray.as_ref().and_then(gray_target),
        },
        ignored,
    }
}

/// 灰度分流的折叠：`0` 关掉、`100` 全量（都由资源层按「不加权」处理）。
fn gray_target(gray: &Gray) -> Option<GrayTarget> {
    if gray.weight == 0 {
        return None;
    }
    Some(GrayTarget {
        tag: gray.tag.clone(),
        weight: gray.weight.min(100),
    })
}

fn lb_policy(value: LbPolicy) -> cluster_pb::cluster::LbPolicy {
    match value {
        LbPolicy::RoundRobin => cluster_pb::cluster::LbPolicy::RoundRobin,
        LbPolicy::LeastRequest => cluster_pb::cluster::LbPolicy::LeastRequest,
        LbPolicy::RingHash => cluster_pb::cluster::LbPolicy::RingHash,
        LbPolicy::Maglev => cluster_pb::cluster::LbPolicy::Maglev,
    }
}

fn duration_ms(ms: u32) -> wkt::Duration {
    wkt::Duration {
        seconds: (ms / 1000) as i64,
        nanos: ((ms % 1000) * 1_000_000) as i32,
    }
}

fn retry_policy(retry: &Retry) -> route_pb::RetryPolicy {
    route_pb::RetryPolicy {
        // 策略里 `attempts` 是「重试次数」，Envoy 的 `num_retries` 也是重试次数
        num_retries: Some(wkt::UInt32Value {
            value: retry.attempts,
        }),
        per_try_timeout: retry.per_try_timeout_ms.map(|ms| wkt::Duration {
            seconds: (ms / 1000) as i64,
            nanos: ((ms % 1000) * 1_000_000) as i32,
        }),
        retry_on: RETRY_ON.to_string(),
        ..Default::default()
    }
}

/// 异常检测的默认值。三项都跟 Envoy 自己的默认走，不在这里发明新数。
const OUTLIER_INTERVAL_MS: u32 = 10_000;
const OUTLIER_BASE_EJECTION_MS: u32 = 30_000;
const OUTLIER_MAX_EJECTION_PERCENT: u32 = 10;

fn outlier_detection(config: &OutlierDetection) -> cluster_pb::OutlierDetection {
    cluster_pb::OutlierDetection {
        consecutive_5xx: Some(wkt::UInt32Value {
            value: config.consecutive_5xx.max(1),
        }),
        interval: Some(duration_ms(
            config.interval_ms.unwrap_or(OUTLIER_INTERVAL_MS),
        )),
        base_ejection_time: Some(duration_ms(
            config
                .base_ejection_time_ms
                .unwrap_or(OUTLIER_BASE_EJECTION_MS),
        )),
        max_ejection_percent: Some(wkt::UInt32Value {
            value: config
                .max_ejection_percent
                .unwrap_or(OUTLIER_MAX_EJECTION_PERCENT)
                .min(100),
        }),
        ..Default::default()
    }
}

/// 健康检查的默认值：策略里未写的项按这里的值，与 `policy` 模块注释的表一致。
fn health_check(config: &HealthCheck) -> core_pb::HealthCheck {
    const INTERVAL_MS: u32 = 5_000;
    const TIMEOUT_MS: u32 = 2_000;
    const UNHEALTHY: u32 = 3;
    const HEALTHY: u32 = 2;
    core_pb::HealthCheck {
        timeout: Some(duration_ms(config.timeout_ms.unwrap_or(TIMEOUT_MS))),
        interval: Some(duration_ms(config.interval_ms.unwrap_or(INTERVAL_MS))),
        unhealthy_threshold: Some(wkt::UInt32Value {
            value: config.unhealthy_threshold.unwrap_or(UNHEALTHY),
        }),
        healthy_threshold: Some(wkt::UInt32Value {
            value: config.healthy_threshold.unwrap_or(HEALTHY),
        }),
        health_checker: Some(core_pb::health_check::HealthChecker::HttpHealthCheck(
            core_pb::health_check::HttpHealthCheck {
                path: config.path.clone(),
                ..Default::default()
            },
        )),
        ..Default::default()
    }
}

/// 策略里的一条额外路由：匹配规则 + 转到本服务的 cluster。
fn extra_route(rule: &RouteRule) -> route_pb::Route {
    route_pb::Route {
        r#match: Some(route_match(&rule.match_)),
        // cluster 由调用方在拼装时替换（它需要知道资源名）
        action: None,
        ..Default::default()
    }
}

fn route_match(m: &Match) -> route_pb::RouteMatch {
    let path_specifier = match (&m.prefix, &m.path) {
        (Some(prefix), _) => Some(route_pb::route_match::PathSpecifier::Prefix(prefix.clone())),
        (None, Some(path)) => Some(route_pb::route_match::PathSpecifier::Path(path.clone())),
        // 校验层已经保证二选一必有一个，这里只做兜底
        (None, None) => Some(route_pb::route_match::PathSpecifier::Prefix(
            "/".to_string(),
        )),
    };
    route_pb::RouteMatch {
        path_specifier,
        headers: m
            .headers
            .iter()
            .map(|header| route_pb::HeaderMatcher {
                name: header.name.clone(),
                // `ExactMatch` 已被 Envoy 标记弃用，统一走 `string_match`
                header_match_specifier: Some(
                    route_pb::header_matcher::HeaderMatchSpecifier::StringMatch(
                        matcher_pb::StringMatcher {
                            match_pattern: Some(matcher_pb::string_matcher::MatchPattern::Exact(
                                header.exact.clone(),
                            )),
                            ..Default::default()
                        },
                    ),
                ),
                ..Default::default()
            })
            .collect(),
        ..Default::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy_with(source: &str) -> Policy {
        let policy = crate::policy::parse(&format!("match:\n  type: all\n{source}")).unwrap();
        crate::policy::validate(&policy).unwrap();
        policy
    }

    #[test]
    fn no_policy_is_all_default() {
        assert_eq!(overlay(None), Overlay::default());
    }

    #[test]
    fn timeout_and_retry_land_on_route() {
        let overlay = overlay(Some(&policy_with(
            "timeout_ms: 15000\nretry:\n  attempts: 3\n  per_try_timeout_ms: 2000",
        )));
        let timeout = overlay.route.timeout.expect("应有超时");
        assert_eq!(timeout.seconds, 15);
        let retry = overlay.route.retry.expect("应有重试");
        assert_eq!(retry.num_retries.map(|v| v.value), Some(3));
        assert_eq!(retry.retry_on, RETRY_ON);
        assert_eq!(
            retry.per_try_timeout.map(|d| d.seconds),
            Some(2),
            "per_try_timeout 落成 Duration"
        );
    }

    #[test]
    fn zero_timeout_stays_zero() {
        // `timeout_ms: 0` 是「禁用超时」，必须原样送出 0，不能变成「不设」
        let overlay = overlay(Some(&policy_with("timeout_ms: 0")));
        let timeout = overlay.route.timeout.expect("0 也要显式给出");
        assert_eq!(timeout.seconds, 0);
        assert_eq!(timeout.nanos, 0);
    }

    #[test]
    fn lb_and_pool_land_on_cluster() {
        let overlay = overlay(Some(&policy_with(
            "lb: least_request\nconnect_pool:\n  max_connections: 256",
        )));
        assert_eq!(
            overlay.cluster.lb,
            Some(cluster_pb::cluster::LbPolicy::LeastRequest)
        );
        assert_eq!(overlay.cluster.max_connections, Some(256));
    }

    /// 异常检测落到集群上；没写的项跟 Envoy 默认走，不在这里发明数值。
    #[test]
    fn outlier_detection_lands_on_cluster() {
        let overlay = overlay(Some(&policy_with(
            "outlier_detection:\n  consecutive_5xx: 3",
        )));
        let outlier = overlay.cluster.outlier_detection.expect("应有异常检测");

        assert_eq!(outlier.consecutive_5xx.map(|v| v.value), Some(3));
        assert_eq!(outlier.interval.map(|d| d.seconds), Some(10), "默认 10 秒");
        assert_eq!(
            outlier.base_ejection_time.map(|d| d.seconds),
            Some(30),
            "默认 30 秒"
        );
        assert_eq!(
            outlier.max_ejection_percent.map(|v| v.value),
            Some(10),
            "默认只摘 10%，这是防止一次抖动摘光实例的保险"
        );
    }

    /// 写全了就全按写的来，且 `max_ejection_percent` 不能超过 100。
    #[test]
    fn outlier_detection_honours_explicit_values() {
        let overlay = overlay(Some(&policy_with(
            r#"outlier_detection:
  consecutive_5xx: 5
  interval_ms: 2000
  base_ejection_time_ms: 60000
  max_ejection_percent: 150"#,
        )));
        let outlier = overlay.cluster.outlier_detection.expect("应有异常检测");
        assert_eq!(outlier.interval.map(|d| d.seconds), Some(2));
        assert_eq!(outlier.base_ejection_time.map(|d| d.seconds), Some(60));
        assert_eq!(
            outlier.max_ejection_percent.map(|v| v.value),
            Some(100),
            "超过 100 要截断，否则等于取消了保险"
        );
    }

    #[test]
    fn health_check_lands_on_cluster() {
        let overlay = overlay(Some(&policy_with(
            "health_check:\n  path: /healthz\n  interval_ms: 5000\n  timeout_ms: 2000",
        )));
        let check = overlay.cluster.health_check.expect("应有健康检查");
        assert_eq!(check.interval.map(|d| d.seconds), Some(5));
        match check.health_checker {
            Some(core_pb::health_check::HealthChecker::HttpHealthCheck(http)) => {
                assert_eq!(http.path, "/healthz");
            }
            other => panic!("应是 HTTP 检查，实际: {other:?}"),
        }
    }

    #[test]
    fn routes_become_extra_routes() {
        let overlay = overlay(Some(&policy_with(
            "routes:\n  - match:\n      prefix: /api/\n      headers:\n        - name: x-version\n          exact: v2",
        )));
        assert_eq!(overlay.route.extra.len(), 1);
        let matched = overlay.route.extra[0].r#match.as_ref().expect("应有 match");
        match matched.path_specifier.as_ref() {
            Some(route_pb::route_match::PathSpecifier::Prefix(prefix)) => {
                assert_eq!(prefix, "/api/");
            }
            other => panic!("应是前缀匹配，实际: {other:?}"),
        }
        assert_eq!(matched.headers.len(), 1);
        assert_eq!(matched.headers[0].name, "x-version");
    }

    #[test]
    fn gray_becomes_weighted_target_and_only_raw_is_ignored() {
        let overlay = overlay(Some(&policy_with(
            "gray:\n  tag: canary\n  weight: 10\nraw:\n  cluster:\n    connect_timeout: 5s",
        )));
        let gray = overlay.route.gray.expect("gray 应被翻译");
        assert_eq!(gray.tag, "canary");
        assert_eq!(gray.weight, 10);
        assert_eq!(overlay.ignored, vec!["raw"], "gray 不再计入 ignored");
    }

    /// `weight: 0` = 关掉灰度，结果必须与没配 `gray` 完全一致（否则「转全量」会留下痕迹）。
    #[test]
    fn gray_weight_zero_is_identical_to_absent() {
        let overlay = overlay(Some(&policy_with("gray:\n  tag: canary\n  weight: 0")));
        assert_eq!(overlay, Overlay::default());
    }

    /// `weight: 100` 保留原值，由资源层折叠成「直接路由到 tag 集群」（不加权）。
    #[test]
    fn gray_weight_hundred_is_kept() {
        let overlay = overlay(Some(&policy_with("gray:\n  tag: canary\n  weight: 100")));
        assert_eq!(overlay.route.gray.map(|gray| gray.weight), Some(100));
    }
}
