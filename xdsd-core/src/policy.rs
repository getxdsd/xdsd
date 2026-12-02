//! 策略配置（policy）的字段白名单、取值范围与 YAML 解析。
//!
//! **这是喂给数据面代理的东西**，与 `xdsd_core::yaml`（宽松解析，业务 KV 用）是两回事：
//! 业务配置的内容由使用者决定，系统只保证能解析；策略配置必须严格符合下面的
//! 白名单，因为它会被翻译成 xDS 资源下发，配错了会推坏数据面。
//!
//! 白名单字段（YAML 与归一化 JSON 均为 snake_case）：
//!
//! | 字段 | 类型 | 取值范围 | 默认值（翻译层应用） | 落点资源 |
//! |---|---|---|---|---|
//! | `timeout_ms` | u32 | 0（禁用）~600000 | 0 | RDS `route.timeout` |
//! | `retry.attempts` | u32 | 0（禁用）~10 | 0 | RDS `retry_policy.num_retries` |
//! | `retry.per_try_timeout_ms` | u32 | 1~600000 | 不设 | RDS `retry_policy.per_try_timeout` |
//! | `lb` | 枚举 | `round_robin` / `least_request` / `ring_hash` / `maglev` | `round_robin` | CDS `lb_policy` |
//! | `connect_pool.max_connections` | u32 | 1~100000 | 1024 | CDS `circuit_breakers.thresholds.max_connections` |
//! | `routes[].match` | 结构 | `prefix` 与 `path` 二选一（`/` 开头）+ `headers[]` | 空（默认 `/` 路由） | RDS `vhost.routes` |
//! | `health_check.path` | string | 1~512 字符，`/` 开头 | 不配 = 不注入主动健康检查 | CDS `health_checks[0]` |
//! | `health_check.interval_ms` | u32 | 100~3600000 | 5000 | CDS `health_checks[0]` |
//! | `health_check.timeout_ms` | u32 | 1~600000 | 2000 | CDS `health_checks[0]` |
//! | `health_check.unhealthy_threshold` | u32 | 1~10 | 3 | CDS `health_checks[0]` |
//! | `health_check.healthy_threshold` | u32 | 1~10 | 2 | CDS `health_checks[0]` |
//! | `gray.tag` | string | 同服务名字符集 `[A-Za-z0-9._-]{1,64}` | 无 | 灰度子集实例标签 |
//! | `gray.weight` | u32 | 0~100 | 无 | RDS `weighted_clusters`（主集群 = 100 - weight） |
//! | `raw.cluster` / `raw.route` / `raw.listener` | object | 合法 JSON object | 空 | 翻译后整字段替换对应资源的一级字段，优先级最高 |
//!
//! 归一化规则：未配置的字段在 JSON 中省略（不回填默认值，默认值由翻译层写入）；
//! `raw` 三个键都只能存 object；重试触发条件固定为安全集合
//! （`connect-failure,refused-stream,unavailable,cancelled`），不对外暴露。

use serde::{Deserialize, Serialize};

use crate::ident::{IDENT_MAX_LEN, valid as valid_ident};

/// 优先级默认值：没写就排在中游，显式写的人总能排到它前面。
pub fn default_priority() -> i32 {
    100
}

/// 优先级取值范围。上限给得足够宽，避免「想插到中间却没号可用」。
pub const PRIORITY_MAX: i32 = 10_000;

/// 请求超时上限（毫秒）。
pub const TIMEOUT_MS_MAX: u32 = 600_000;
/// 重试次数上限。
pub const RETRY_ATTEMPTS_MAX: u32 = 10;
/// 单次尝试超时上限（毫秒）。
pub const PER_TRY_TIMEOUT_MS_MAX: u32 = 600_000;
/// 最大连接数上限。
pub const MAX_CONNECTIONS_MAX: u32 = 100_000;
/// 路由规则条数上限。
pub const ROUTES_MAX: usize = 64;
/// 单条路由的 Header 匹配条数上限。
pub const HEADERS_MAX: usize = 16;
/// 路径长度上限（字符）。
pub const PATH_MAX: usize = 512;
/// Header 名长度上限（字符）。
pub const HEADER_NAME_MAX: usize = 256;
/// Header 匹配值长度上限（字符）。
pub const HEADER_EXACT_MAX: usize = 4096;
/// 健康检查间隔下限（毫秒）。
pub const HC_INTERVAL_MS_MIN: u32 = 100;
/// 健康检查间隔上限（毫秒）。
pub const HC_INTERVAL_MS_MAX: u32 = 3_600_000;
/// 健康检查超时上限（毫秒）。
pub const HC_TIMEOUT_MS_MAX: u32 = 600_000;
/// 健康检查阈值上限。
pub const HC_THRESHOLD_MAX: u32 = 10;
/// 灰度权重上限（百分比）。
pub const GRAY_WEIGHT_MAX: u32 = 100;
/// 负载均衡策略。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LbPolicy {
    RoundRobin,
    LeastRequest,
    RingHash,
    Maglev,
}

/// 重试策略。触发条件固定为安全集合，不对外暴露。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Retry {
    pub attempts: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub per_try_timeout_ms: Option<u32>,
}

/// 连接池与熔断上限。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ConnectPool {
    pub max_connections: u32,
}

/// 单条 Header 精确匹配。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HeaderMatch {
    pub name: String,
    pub exact: String,
}

/// 路由匹配条件：`prefix` 与 `path` 必须且只能给一个。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Match {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub headers: Vec<HeaderMatch>,
}

/// 一条路由规则。`match` 是 YAML 键名。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RouteRule {
    #[serde(rename = "match")]
    pub match_: Match,
}

/// 主动健康检查。块内 `path` 必填。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HealthCheck {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unhealthy_threshold: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub healthy_threshold: Option<u32>,
}

/// 被动健康检查（异常检测）：按**真实请求**的失败率摘实例。
///
/// 与 [`HealthCheck`] 不是一回事，两者互补：
/// - `HealthCheck` 是主动探针（控制面或 Envoy 定期 GET 一个固定路径）；
/// - 这里是数据面自己看真实请求，连续失败就临时把实例摘出负载均衡。
///
/// 它比主动探针更接近真相——真流量里的 5xx 才是用户遇到的事——但它只在
/// **有流量**时有效，冷服务永远触发不了。所以两者都配才是完整防护。
///
/// 摘除是**临时**的：过了 `base_ejection_time_ms` 会自动放回去重试。这段由 Envoy
/// 自己管，控制面不介入——控制面如果也判一遍，两套结论必然打架。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OutlierDetection {
    /// 连续多少次 5xx 认定实例异常，必须 ≥ 1。
    pub consecutive_5xx: u32,
    /// 统计间隔；不写按 Envoy 默认 10 秒。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interval_ms: Option<u32>,
    /// 单次驱逐的基础时长；不写按 Envoy 默认 30 秒。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ejection_time_ms: Option<u32>,
    /// 最多驱逐多少百分比；不写按 Envoy 默认 10%。
    ///
    /// **不要调高**：这个上限是防止「一次普遍的抖动把所有实例全摘光」的保险。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_ejection_percent: Option<u32>,
}

/// 灰度发布：按实例标签划分子集，`weight` 是流入 tag 集群的百分比。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Gray {
    pub tag: String,
    pub weight: u32,
}

/// 原始片段兜底。只允许三个键，每个键只能存 JSON object。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Raw {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<serde_json::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub listener: Option<serde_json::Value>,
}

/// 匹配方式。同一份策略只允许一种，混写会让预期结果无法解释。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MatchType {
    /// 显式服务列表（最常用、最可解释）
    Explicit,
    /// 按服务标签匹配
    Label,
    /// 按服务名前缀匹配
    Prefix,
    /// 整个空间
    All,
}

/// 策略匹配规则。`type` 决定用哪个字段，其余必须留空。
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MatchSpec {
    pub r#type: MatchType,
    /// `type = explicit` 时必填
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub services: Vec<String>,
    /// `type = label` 时必填
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub selector: std::collections::BTreeMap<String, String>,
    /// `type = prefix` 时必填
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub prefix: Option<String>,
}

/// 一份策略：匹配规则 + 要施加的字段。
///
/// 「字段」部分全部可省略，省略 = 该字段不由这份策略设置（翻译层按优先级从
/// 其它策略取，或落回默认值）。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    /// 优先级，数值小优先。同优先级的重叠在写入时就被拒，不靠运行时猜。
    #[serde(default = "default_priority")]
    pub priority: i32,
    /// 匹配规则，必填。
    pub r#match: MatchSpec,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeout_ms: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry: Option<Retry>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lb: Option<LbPolicy>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub connect_pool: Option<ConnectPool>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub routes: Vec<RouteRule>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_check: Option<HealthCheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outlier_detection: Option<OutlierDetection>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub gray: Option<Gray>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub raw: Option<Raw>,
}

/// 解析失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ParseError {
    /// 顶层不是映射（null、序列、标量一律拒绝，空文档写 `{}`）。
    NotAMapping,
    /// YAML / JSON 语法或类型错误，携带底层消息。
    Syntax(String),
    /// 白名单之外的字段。
    Unknown(String),
    /// 字段存在但取值不合规。
    Invalid { field: String, reason: String },
}

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotAMapping => write!(
                f,
                "config must be a YAML mapping (empty config is written as {{}})"
            ),
            Self::Syntax(msg) => write!(f, "invalid config: {msg}"),
            Self::Unknown(field) => write!(f, "unknown field `{field}`"),
            Self::Invalid { field, reason } => write!(f, "invalid `{field}`: {reason}"),
        }
    }
}

impl std::error::Error for ParseError {}

/// 从 YAML 文本解析。顶层必须是映射；未知字段与超范围取值一律拒绝。
pub fn parse(input: &str) -> Result<Policy, ParseError> {
    let doc: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(input).map_err(|e| ParseError::Syntax(e.to_string()))?;
    if !matches!(doc, serde_yaml_ng::Value::Mapping(_)) {
        return Err(ParseError::NotAMapping);
    }
    serde_yaml_ng::from_str(input).map_err(|e| classify(&e.to_string()))
}

/// 从归一化 JSON（数据库 `value_parsed` 列）读回。
pub fn from_json_value(value: serde_json::Value) -> Result<Policy, ParseError> {
    serde_json::from_value::<Policy>(value).map_err(|e| classify(&e.to_string()))
}

/// 归一化 JSON。键序确定（serde_json 默认按字典序），同输入同输出。
pub fn to_json_value(config: &Policy) -> serde_json::Value {
    serde_json::to_value(config).expect("Policy serialization is infallible")
}

/// 匹配规则自检：`type` 指定的字段必须有值，其余必须为空。
///
/// 三种方式混写会让「这份策略到底匹配了谁」无法解释，所以强制互斥。
fn validate_match(config: &Policy) -> Result<(), ParseError> {
    if !(0..=PRIORITY_MAX).contains(&config.priority) {
        return Err(ParseError::Invalid {
            field: "priority".into(),
            reason: format!("got {}, must be 0..={PRIORITY_MAX}", config.priority),
        });
    }
    let m = &config.r#match;
    let empty_services = m.services.is_empty();
    let empty_selector = m.selector.is_empty();
    let no_prefix = m.prefix.is_none();
    let ok = match m.r#type {
        MatchType::Explicit => {
            !empty_services
                && m.services.iter().all(|name| crate::ident::valid(name))
                && empty_selector
                && no_prefix
        }
        MatchType::Label => {
            empty_services
                && !empty_selector
                && no_prefix
                && m.selector.keys().all(|key| crate::ident::valid(key))
        }
        MatchType::Prefix => {
            empty_services && empty_selector && m.prefix.as_deref().is_some_and(crate::ident::valid)
        }
        MatchType::All => empty_services && empty_selector && no_prefix,
    };
    if ok {
        Ok(())
    } else {
        Err(ParseError::Invalid {
            field: "match".into(),
            reason: format!(
                "type = {:?} 时只允许写对应的那个字段（services / selector / prefix），且不能为空",
                m.r#type
            ),
        })
    }
}

/// 取值范围与跨字段校验。类型与必填项由反序列化保证；错误一律携带字段路径。
/// 发布前必须经此校验（`CFG-05` 的发布钩子），校验失败不得触碰当前生效版本。
pub fn validate(config: &Policy) -> Result<(), ParseError> {
    validate_match(config)?;
    if let Some(t) = config.timeout_ms
        && t > TIMEOUT_MS_MAX
    {
        return Err(range("timeout_ms", t, TIMEOUT_MS_MAX));
    }
    if let Some(retry) = &config.retry {
        if retry.attempts > RETRY_ATTEMPTS_MAX {
            return Err(range("retry.attempts", retry.attempts, RETRY_ATTEMPTS_MAX));
        }
        if let Some(t) = retry.per_try_timeout_ms
            && (t == 0 || t > PER_TRY_TIMEOUT_MS_MAX)
        {
            return Err(range("retry.per_try_timeout_ms", t, PER_TRY_TIMEOUT_MS_MAX));
        }
    }
    // 跨字段：per_try_timeout 必须严格小于外层 timeout——外层超时先到的话
    // 重试预算根本用不上；两者相等也是非法。
    if let (Some(retry), Some(timeout)) = (&config.retry, config.timeout_ms)
        && let Some(per_try) = retry.per_try_timeout_ms
        && per_try >= timeout
    {
        return Err(ParseError::Invalid {
            field: "retry.per_try_timeout_ms".into(),
            reason: format!("must be < `timeout_ms` ({timeout})"),
        });
    }
    if let Some(pool) = &config.connect_pool
        && (pool.max_connections == 0 || pool.max_connections > MAX_CONNECTIONS_MAX)
    {
        return Err(range(
            "connect_pool.max_connections",
            pool.max_connections,
            MAX_CONNECTIONS_MAX,
        ));
    }
    if config.routes.len() > ROUTES_MAX {
        return Err(overflow("routes", config.routes.len(), ROUTES_MAX));
    }
    for (i, rule) in config.routes.iter().enumerate() {
        let field = format!("routes[{i}].match");
        let count = rule.match_.prefix.is_some() as usize + rule.match_.path.is_some() as usize;
        if count != 1 {
            return Err(ParseError::Invalid {
                field,
                reason: "exactly one of `prefix` or `path` is required".into(),
            });
        }
        for key in [&rule.match_.prefix, &rule.match_.path] {
            if let Some(p) = key
                && (p.is_empty() || p.len() > PATH_MAX || !p.starts_with('/'))
            {
                return Err(ParseError::Invalid {
                    field: field.clone(),
                    reason: format!("path must be 1..={PATH_MAX} chars and start with `/`"),
                });
            }
        }
        if rule.match_.headers.len() > HEADERS_MAX {
            return Err(overflow(&field, rule.match_.headers.len(), HEADERS_MAX));
        }
        for h in &rule.match_.headers {
            validate_header(&format!("routes[{i}].match.headers"), h)?;
        }
    }
    if let Some(hc) = &config.health_check {
        validate_path("health_check.path", &hc.path)?;
        if let Some(v) = hc.interval_ms
            && !(HC_INTERVAL_MS_MIN..=HC_INTERVAL_MS_MAX).contains(&v)
        {
            return Err(ParseError::Invalid {
                field: "health_check.interval_ms".into(),
                reason: format!("must be {HC_INTERVAL_MS_MIN}..={HC_INTERVAL_MS_MAX}"),
            });
        }
        if let Some(v) = hc.timeout_ms
            && (v == 0 || v > HC_TIMEOUT_MS_MAX)
        {
            return Err(range("health_check.timeout_ms", v, HC_TIMEOUT_MS_MAX));
        }
        for name in ["unhealthy_threshold", "healthy_threshold"] {
            let v = match name {
                "unhealthy_threshold" => hc.unhealthy_threshold,
                _ => hc.healthy_threshold,
            };
            if let Some(v) = v
                && (v == 0 || v > HC_THRESHOLD_MAX)
            {
                return Err(ParseError::Invalid {
                    field: format!("health_check.{name}"),
                    reason: format!("must be 1..={HC_THRESHOLD_MAX}"),
                });
            }
        }
        // 跨字段：单次探测超时必须严格小于探测间隔，否则探测永远重叠、结果失真。
        if let (Some(interval), Some(timeout)) = (hc.interval_ms, hc.timeout_ms)
            && timeout >= interval
        {
            return Err(ParseError::Invalid {
                field: "health_check.timeout_ms".into(),
                reason: format!("must be < `health_check.interval_ms` ({interval})"),
            });
        }
    }
    if let Some(gray) = &config.gray {
        if !valid_ident(&gray.tag) {
            return Err(ParseError::Invalid {
                field: "gray.tag".into(),
                reason: format!("must match [A-Za-z0-9._-]{{1,{IDENT_MAX_LEN}}}"),
            });
        }
        if gray.weight > GRAY_WEIGHT_MAX {
            return Err(range("gray.weight", gray.weight, GRAY_WEIGHT_MAX));
        }
    }
    if let Some(raw) = &config.raw {
        for (name, value) in [
            ("cluster", &raw.cluster),
            ("route", &raw.route),
            ("listener", &raw.listener),
        ] {
            if let Some(v) = value
                && !v.is_object()
            {
                return Err(ParseError::Invalid {
                    field: format!("raw.{name}"),
                    reason: "must be a JSON object".into(),
                });
            }
        }
    }
    Ok(())
}

fn validate_header(prefix: &str, h: &HeaderMatch) -> Result<(), ParseError> {
    if h.name.is_empty() || h.name.len() > HEADER_NAME_MAX {
        return Err(ParseError::Invalid {
            field: format!("{prefix}[{}].name", h.name),
            reason: format!("must be 1..={HEADER_NAME_MAX} chars"),
        });
    }
    if h.exact.is_empty() || h.exact.len() > HEADER_EXACT_MAX {
        return Err(ParseError::Invalid {
            field: format!("{prefix}[{}].exact", h.name),
            reason: format!("must be 1..={HEADER_EXACT_MAX} chars"),
        });
    }
    Ok(())
}

fn validate_path(field: &str, path: &str) -> Result<(), ParseError> {
    if path.is_empty() || path.len() > PATH_MAX || !path.starts_with('/') {
        return Err(ParseError::Invalid {
            field: field.into(),
            reason: format!("must be 1..={PATH_MAX} chars and start with `/`"),
        });
    }
    Ok(())
}

fn range(field: &str, got: u32, max: u32) -> ParseError {
    ParseError::Invalid {
        field: field.into(),
        reason: format!("got {got}, must be 0..={max}"),
    }
}

fn overflow(field: &str, got: usize, max: usize) -> ParseError {
    ParseError::Invalid {
        field: field.into(),
        reason: format!("got {got} entries, max {max}"),
    }
}

/// 把反序列化错误分类：未知字段单独归 `Unknown`，其余归 `Syntax`。
fn classify(msg: &str) -> ParseError {
    if let Some(idx) = msg.find("unknown field") {
        let rest = &msg[idx..];
        if let Some(start) = rest.find('`')
            && let Some(end) = rest[start + 1..].find('`')
        {
            return ParseError::Unknown(rest[start + 1..start + 1 + end].to_owned());
        }
        return ParseError::Unknown(String::new());
    }
    ParseError::Syntax(msg.to_owned())
}

/// YAML → 归一化 JSON 的一条便捷链：解析 + 校验 + 归一化。
pub fn parse_and_normalize(input: &str) -> Result<serde_json::Value, ParseError> {
    let config = parse(input)?;
    validate(&config)?;
    Ok(to_json_value(&config))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    /// 测试里绝大多数用例只关心字段校验，匹配规则统一补 `type: all`。
    fn parse(spec: &str) -> Result<Policy, ParseError> {
        super::parse(&format!("match:\n  type: all\n{spec}"))
    }

    /// 原样解析：测顶层形态与未知字段时不能补前缀。
    fn parse_raw(input: &str) -> Result<Policy, ParseError> {
        super::parse(input)
    }

    const FULL: &str = r"
priority: 10
match:
  type: explicit
  services: [orders, payments]
timeout_ms: 15000
retry:
  attempts: 3
  per_try_timeout_ms: 2000
lb: least_request
connect_pool:
  max_connections: 256
routes:
  - match:
      prefix: /api/
      headers:
        - name: x-version
          exact: v2
  - match:
      path: /healthz
health_check:
  path: /healthz
  interval_ms: 5000
  timeout_ms: 2000
  unhealthy_threshold: 3
  healthy_threshold: 2
gray:
  tag: canary
  weight: 10
raw:
  cluster:
    connect_timeout: 5s
";

    #[test]
    fn parses_full_document() {
        let config = parse_raw(FULL).unwrap();
        validate(&config).unwrap();
        assert_eq!(config.timeout_ms, Some(15000));
        assert_eq!(
            config.retry,
            Some(Retry {
                attempts: 3,
                per_try_timeout_ms: Some(2000)
            })
        );
        assert_eq!(config.lb, Some(LbPolicy::LeastRequest));
        assert_eq!(
            config.routes[0].match_,
            Match {
                prefix: Some("/api/".into()),
                path: None,
                headers: vec![HeaderMatch {
                    name: "x-version".into(),
                    exact: "v2".into()
                }],
            }
        );
        assert_eq!(config.routes[1].match_.path.as_deref(), Some("/healthz"));
        assert_eq!(
            config.gray,
            Some(Gray {
                tag: "canary".into(),
                weight: 10
            })
        );
    }

    #[test]
    fn normalizes_to_stable_json() {
        let value = parse_and_normalize(FULL).unwrap();
        assert_eq!(value["timeout_ms"], json!(15000));
        assert_eq!(value["retry"]["attempts"], json!(3));
        assert_eq!(value["lb"], json!("least_request"));
        assert_eq!(value["raw"]["cluster"], json!({"connect_timeout": "5s"}));
        // 同一输入重复解析结果一致。
        assert_eq!(value, parse_and_normalize(FULL).unwrap());
    }

    #[test]
    fn empty_mapping_means_no_fields_set() {
        // `match` 必填，所以「空配置」= 只有匹配规则、不施加任何字段
        let policy = parse("").unwrap();
        validate(&policy).unwrap();
        assert_eq!(policy.timeout_ms, None);
        assert_eq!(policy.r#match.r#type, MatchType::All);
        // 归一化后只剩匹配规则与默认优先级
        assert_eq!(to_json_value(&policy)["priority"], json!(100));
    }

    /// 匹配规则必填，且三种方式互斥。
    #[test]
    fn match_rule_is_required_and_exclusive() {
        assert!(parse_raw("timeout_ms: 1").is_err(), "缺 match 应被拒");

        // 互斥：声明 explicit 却写了 selector
        let mixed = "match:\n  type: explicit\n  services: [a]\n  selector: {k: v}\n";
        assert!(validate(&parse_raw(mixed).unwrap()).is_err(), "混写应被拒");

        // explicit 必须有 services
        assert!(validate(&parse_raw("match:\n  type: explicit\n").unwrap()).is_err());

        // all 不许带任何匹配字段
        assert!(validate(&parse_raw("match:\n  type: all\n  services: [a]\n").unwrap()).is_err());

        // label 与 prefix 的合法形态
        validate(&parse_raw("match:\n  type: label\n  selector: {team: pay}\n").unwrap())
            .expect("label 应合法");
        validate(&parse_raw("match:\n  type: prefix\n  prefix: order-\n").unwrap())
            .expect("prefix 应合法");

        // 优先级范围
        assert!(validate(&parse_raw("priority: -1\nmatch:\n  type: all\n").unwrap()).is_err());
        assert!(validate(&parse_raw("priority: 10001\nmatch:\n  type: all\n").unwrap()).is_err());
    }

    #[test]
    fn rejects_non_mapping_documents() {
        assert_eq!(parse_raw(""), Err(ParseError::NotAMapping));
        assert_eq!(parse_raw("null"), Err(ParseError::NotAMapping));
        assert!(parse_raw("- 1").is_err());
        assert!(parse_raw("42").is_err());
    }

    #[test]
    fn rejects_unknown_fields() {
        assert_eq!(
            parse_raw("timeout: 100").unwrap_err(),
            ParseError::Unknown("timeout".into())
        );
        assert_eq!(
            parse_raw("foo: 1").unwrap_err(),
            ParseError::Unknown("foo".into())
        );
        let nested = "routes:\n  - match:\n      prefix: /\n      bogus: 1\n";
        assert_eq!(
            parse_raw(nested).unwrap_err(),
            ParseError::Unknown("bogus".into())
        );
        assert_eq!(
            parse("raw:\n  cluster: {}\n  other: 1").unwrap_err(),
            ParseError::Unknown("other".into())
        );
    }

    #[test]
    fn rejects_type_errors() {
        assert!(parse("timeout_ms: abc").is_err());
        assert!(parse("timeout_ms: -1").is_err());
        assert!(parse("lb: random").is_err());
        assert!(parse("gray:\n  tag: 1").is_err());
    }

    #[test]
    fn rejects_out_of_range_values() {
        assert!(validate(&parse("timeout_ms: 600001").unwrap()).is_err());
        assert!(validate(&parse("retry:\n  attempts: 11").unwrap()).is_err());
        assert!(
            validate(&parse("retry:\n  attempts: 1\n  per_try_timeout_ms: 0").unwrap()).is_err()
        );
        assert!(validate(&parse("connect_pool:\n  max_connections: 0").unwrap()).is_err());
        assert!(validate(&parse("gray:\n  tag: canary\n  weight: 101").unwrap()).is_err());
        assert!(validate(&parse("health_check:\n  path: /h\n  interval_ms: 99").unwrap()).is_err());
        assert!(
            validate(&parse("health_check:\n  path: /h\n  unhealthy_threshold: 0").unwrap())
                .is_err()
        );
    }

    #[test]
    fn rejects_bad_route_matches() {
        let both = "routes:\n  - match:\n      prefix: /a\n      path: /b\n";
        assert!(validate(&parse(both).unwrap()).is_err());
        let neither = "routes:\n  - match:\n      headers: []\n";
        assert!(validate(&parse(neither).unwrap()).is_err());
        let no_slash = "routes:\n  - match:\n      prefix: api\n";
        assert!(validate(&parse(no_slash).unwrap()).is_err());
        // RouteRule 的 `match` 键必填（缺了反序列化即报错）；
        // `match: {}` 能解析但过不了 validate（prefix/path 二选一）。
        assert!(parse("routes:\n  - foo: 1").is_err());
        assert!(validate(&parse("routes:\n  - match: {}").unwrap()).is_err());
    }

    #[test]
    fn rejects_bad_health_check_and_gray_tag() {
        let no_path = "health_check:\n  interval_ms: 1000\n";
        assert!(parse(no_path).is_err(), "health_check 块内 path 必填");
        assert!(validate(&parse("health_check:\n  path: healthz").unwrap()).is_err());
        assert!(validate(&parse("gray:\n  tag: a/b\n  weight: 1").unwrap()).is_err());
        assert!(validate(&parse("gray:\n  tag: ''\n  weight: 1").unwrap()).is_err());
    }

    #[test]
    fn raw_requires_objects() {
        assert!(validate(&parse("raw:\n  cluster: 1").unwrap()).is_err());
        assert!(validate(&parse("raw:\n  route: [1]").unwrap()).is_err());
        let ok =
            parse_and_normalize("match:\n  type: all\nraw:\n  listener:\n    name: x").unwrap();
        assert_eq!(ok["raw"]["listener"], json!({"name": "x"}));
    }

    #[test]
    fn explicit_zero_differs_from_unset() {
        let unset = to_json_value(&parse("").unwrap());
        let zero = to_json_value(&parse("timeout_ms: 0").unwrap());
        // 归一化后只剩匹配规则与默认优先级，「没写」和「写 0」不再混淆
        assert!(unset.get("timeout_ms").is_none());
        assert_eq!(zero["timeout_ms"], json!(0));
    }

    #[test]
    fn route_order_is_preserved() {
        let config = parse_raw(FULL).unwrap();
        assert_eq!(config.routes[0].match_.prefix.as_deref(), Some("/api/"));
        assert_eq!(config.routes[1].match_.path.as_deref(), Some("/healthz"));
    }

    #[test]
    fn round_trips_through_json() {
        let config = parse_raw(FULL).unwrap();
        validate(&config).unwrap();
        let json_str = serde_json::to_string(&to_json_value(&config)).unwrap();
        let back = from_json_value(serde_json::from_str(&json_str).unwrap()).unwrap();
        assert_eq!(back, config);
        assert_eq!(to_json_value(&back), to_json_value(&config));
    }

    #[test]
    fn json_unknown_field_is_rejected() {
        let err = from_json_value(json!({"bogus": 1})).unwrap_err();
        assert_eq!(err, ParseError::Unknown("bogus".into()));
    }

    #[test]
    fn valid_ident_matches_service_charset() {
        assert!(valid_ident("canary"));
        assert!(valid_ident("v1.2-beta_x"));
        assert!(!valid_ident(""));
        assert!(!valid_ident("a/b"));
        assert!(!valid_ident("a@b"));
        assert!(!valid_ident(&"x".repeat(65)));
    }

    #[test]
    fn cross_field_per_try_must_be_less_than_timeout() {
        // 相等也非法：外层超时先到，重试预算用不上
        let err = validate(
            &parse("timeout_ms: 5000\nretry:\n  attempts: 1\n  per_try_timeout_ms: 5000").unwrap(),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid `retry.per_try_timeout_ms`: must be < `timeout_ms` (5000)"
        );
        let err = validate(
            &parse("timeout_ms: 5000\nretry:\n  attempts: 1\n  per_try_timeout_ms: 6000").unwrap(),
        )
        .unwrap_err();
        assert!(err.to_string().contains("must be < `timeout_ms`"));
        // 严格小于通过
        validate(
            &parse("timeout_ms: 5000\nretry:\n  attempts: 1\n  per_try_timeout_ms: 4999").unwrap(),
        )
        .unwrap();
        // 只设一边不触发跨字段校验
        validate(&parse("retry:\n  attempts: 1\n  per_try_timeout_ms: 5000").unwrap()).unwrap();
        validate(&parse("timeout_ms: 5000\nretry:\n  attempts: 1").unwrap()).unwrap();
    }

    #[test]
    fn cross_field_hc_timeout_must_be_less_than_interval() {
        let err = validate(
            &parse("health_check:\n  path: /healthz\n  interval_ms: 2000\n  timeout_ms: 2000")
                .unwrap(),
        )
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            "invalid `health_check.timeout_ms`: must be < `health_check.interval_ms` (2000)"
        );
        validate(
            &parse("health_check:\n  path: /healthz\n  interval_ms: 2000\n  timeout_ms: 1999")
                .unwrap(),
        )
        .unwrap();
        // 只设一边不触发：翻译层对未设字段走默认值，默认值本身自洽
        validate(&parse("health_check:\n  path: /healthz\n  timeout_ms: 2000").unwrap()).unwrap();
        validate(&parse("health_check:\n  path: /healthz\n  interval_ms: 2000").unwrap()).unwrap();
    }

    #[test]
    fn parse_and_normalize_carries_cross_field_errors() {
        let err = parse_and_normalize(
            "match:\n  type: all\ntimeout_ms: 5000\nretry:\n  attempts: 1\n  per_try_timeout_ms: 5000",
        )
        .unwrap_err();
        assert!(
            matches!(err, ParseError::Invalid { ref field, .. } if field == "retry.per_try_timeout_ms")
        );
        let err = parse_and_normalize(
            "match:\n  type: all\nhealth_check:\n  path: /healthz\n  interval_ms: 1000\n  timeout_ms: 1000",
        )
        .unwrap_err();
        assert!(
            matches!(err, ParseError::Invalid { ref field, .. } if field == "health_check.timeout_ms")
        );
    }
}
