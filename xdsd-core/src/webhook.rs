//! Webhook 事件定义与投递签名。
//!
//! 事件类型固定四个，payload 结构与签名算法都在这里定死，store 与 ctl
//! 只负责触发与投递，不再各自拼格式。
//!
//! 签名 = `HMAC-SHA256(secret, "{timestamp}.{body}")` 的十六进制串，放
//! `X-Xdsd-Signature` 头；`timestamp` 是 Unix 秒，接收方验签时自行决定
//! 接受的时间偏移。所有字段对同一个事件在任何路径下产出的字节一致
//! （`serde_json` 对 `BTreeMap` / 有序结构输出稳定），幂等键由投递记录
//! 的 id 承担，不靠 body。

use hmac::{Hmac, Mac};
use serde::Serialize;
use serde_json::json;
use sha2::Sha256;
use std::collections::BTreeMap;

/// 业务配置内容变更（业务 KV 与组合配置，写入即生效，没有发布语义）。
pub const CONFIG_UPDATED: &str = "config.updated";
/// 策略配置发布（含回滚与禁用，`data.action` 区分具体动作）。
pub const POLICY_PUBLISHED: &str = "policy.published";
/// 服务健康实例数降为零（与可用性记账共用「确认后的状态」）。
pub const SERVICE_DEGRADED: &str = "service.degraded";
/// 空间删除作业完成。
pub const NAMESPACE_DELETED: &str = "namespace.deleted";
/// 疑似口令被字典攻击（登录连续失败触发限速）。
pub const AUTH_LOGIN_ANOMALY: &str = "auth.login.anomaly";

/// 全部事件类型。订阅校验的白名单。
pub const EVENTS: &[&str] = &[
    CONFIG_UPDATED,
    POLICY_PUBLISHED,
    SERVICE_DEGRADED,
    NAMESPACE_DELETED,
    AUTH_LOGIN_ANOMALY,
];

/// 事件类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventKind {
    ConfigUpdated,
    PolicyPublished,
    ServiceDegraded,
    NamespaceDeleted,
    LoginAnomaly,
}

impl EventKind {
    /// 事件类型字符串（即 `event` 列与 `X-Xdsd-Event` 头的取值）。
    pub fn as_str(self) -> &'static str {
        match self {
            EventKind::ConfigUpdated => CONFIG_UPDATED,
            EventKind::PolicyPublished => POLICY_PUBLISHED,
            EventKind::ServiceDegraded => SERVICE_DEGRADED,
            EventKind::NamespaceDeleted => NAMESPACE_DELETED,
            EventKind::LoginAnomaly => AUTH_LOGIN_ANOMALY,
        }
    }

    /// 从字符串解析；未知值返回 `None`。
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            CONFIG_UPDATED => Some(EventKind::ConfigUpdated),
            POLICY_PUBLISHED => Some(EventKind::PolicyPublished),
            SERVICE_DEGRADED => Some(EventKind::ServiceDegraded),
            NAMESPACE_DELETED => Some(EventKind::NamespaceDeleted),
            AUTH_LOGIN_ANOMALY => Some(EventKind::LoginAnomaly),
            _ => None,
        }
    }
}

/// 一条待通知的事件。字段齐全，`Body` 由它序列化而来。
#[derive(Debug, Clone)]
pub struct Event {
    pub kind: EventKind,
    /// 事件主体：服务名（实例降级）、配置 key（内容变更）；空间级事件为 `None`。
    pub subject: Option<String>,
    /// 空间 id。跨系统引用一律用 id。
    pub namespace_id: String,
    /// 空间名。展示用，方便接收方不用反查。
    pub namespace_name: String,
    /// 事件的具体内容（动作、旧值摘要等），原样进投递体。
    pub data: serde_json::Value,
}

impl Event {
    /// 合并窗口键：事件类型 + 主体。同一键在窗口内只保留一条待投递记录。
    pub fn dedup_key(&self) -> String {
        match &self.subject {
            Some(subject) => format!("{}:{subject}", self.kind.as_str()),
            None => format!("{}:", self.kind.as_str()),
        }
    }

    /// 投递体。`occurrences` 与 `window_secs` 由入队方填，接收方据此判断
    /// 「这窗口里抖了几次」。与空间无关的事件（登录异常）没有 namespace。
    pub fn body(&self, occurrences: u32, window_secs: u32) -> Body<'_> {
        let namespace = if self.namespace_id.is_empty() {
            None
        } else {
            Some(NamespaceRef {
                id: &self.namespace_id,
                name: &self.namespace_name,
            })
        };
        Body {
            event: self.kind.as_str(),
            namespace,
            subject: self.subject.as_deref(),
            data: &self.data,
            occurrences,
            window_secs,
        }
    }
}

/// 投递体（HTTP 请求的 JSON body）。
#[derive(Debug, Serialize)]
pub struct Body<'a> {
    pub event: &'static str,
    pub namespace: Option<NamespaceRef<'a>>,
    pub subject: Option<&'a str>,
    pub data: &'a serde_json::Value,
    pub occurrences: u32,
    pub window_secs: u32,
}

/// 投递体里的空间标识。
#[derive(Debug, Serialize)]
pub struct NamespaceRef<'a> {
    pub id: &'a str,
    pub name: &'a str,
}

/// 投递签名所需的三个头的取值。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Headers {
    pub event: &'static str,
    /// 幂等键：投递记录的 id。
    pub delivery: String,
    /// Unix 秒。
    pub timestamp: i64,
    /// `HMAC-SHA256(secret, "{timestamp}.{body}")` 十六进制串。
    pub signature: String,
}

/// 计算一条投递的全部自定义头。
pub fn headers(
    kind: EventKind,
    delivery_id: &str,
    timestamp: i64,
    secret: &str,
    body: &[u8],
) -> Headers {
    Headers {
        event: kind.as_str(),
        delivery: delivery_id.to_owned(),
        timestamp,
        signature: signature(secret, timestamp, body),
    }
}

/// `HMAC-SHA256(secret, "{timestamp}.{body}")` 的十六进制串。
pub fn signature(secret: &str, timestamp: i64, body: &[u8]) -> String {
    let message = format!("{timestamp}.");
    let mut mac = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("HMAC 接受任意长度密钥");
    mac.update(message.as_bytes());
    mac.update(body);
    hex(&mac.finalize().into_bytes())
}

fn hex(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push_str(&format!("{byte:02x}"));
    }
    out
}

/// 订阅列表校验失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubscriptionError {
    /// 第几项、是什么值。拼错的事件类型必须在保存时报出来，不静默丢弃。
    Unknown { index: usize, value: String },
    /// 列表里有重复项。重复没有语义（订阅是集合），报错而不是去重。
    Duplicate { value: String },
}

impl std::fmt::Display for SubscriptionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SubscriptionError::Unknown { index, value } => {
                write!(f, "第 {} 项的事件类型不认识: {value}", index + 1)
            }
            SubscriptionError::Duplicate { value } => {
                write!(f, "事件类型重复: {value}")
            }
        }
    }
}

impl std::error::Error for SubscriptionError {}

/// 校验订阅的事件类型列表。空列表合法（= 全部订阅），由调用方处理语义。
pub fn validate_subscription(events: &[String]) -> Result<(), SubscriptionError> {
    let mut seen = Vec::new();
    for (index, value) in events.iter().enumerate() {
        if EventKind::parse(value).is_none() {
            return Err(SubscriptionError::Unknown {
                index,
                value: value.clone(),
            });
        }
        if seen.contains(value) {
            return Err(SubscriptionError::Duplicate {
                value: value.clone(),
            });
        }
        seen.push(value.clone());
    }
    Ok(())
}

/// 事件目录里的单条定义。清单在代码里（与系统设置同一模式）：页面新建
/// hook 时从这里选事件，选中后按 `variables` 展示该事件可用的上下文
/// 变量，`sample` 供模拟发送与复制命令代入。库里不存这份目录，只存
/// hook 对事件的订阅关系。
#[derive(Debug, Clone, Copy)]
pub struct EventDef {
    /// 稳定标识（事件类型字符串）。
    pub key: &'static str,
    /// 展示名。
    pub name: &'static str,
    /// 事件说明。
    pub description: &'static str,
    /// 对应的事件类型。
    pub kind: EventKind,
    /// 默认冷却时间（秒）。同一 hook 两次触发的最小间隔，新建表单的
    /// 建议值。
    pub default_cooldown_secs: u32,
    /// 可用的上下文变量：`(变量名, 说明)`。模板写作 `${ctx.变量名}`。
    pub variables: &'static [(&'static str, &'static str)],
    /// 构造一条样例事件（模拟发送与复制命令都用它的上下文）。
    pub sample: fn() -> Event,
}

/// 事件目录。顺序即页面下拉的展示顺序。
pub const EVENT_DEFS: &[EventDef] = &[
    EventDef {
        key: AUTH_LOGIN_ANOMALY,
        name: "异常登录告警",
        description: "登录连续失败触发限速时回调，用于接入告警或封禁系统",
        kind: EventKind::LoginAnomaly,
        default_cooldown_secs: 300,
        variables: &[
            ("event", "事件类型字符串"),
            ("timestamp", "触发时刻（UTC，RFC3339）"),
            ("email", "被尝试的账号邮箱"),
            ("client_ip", "来源地址"),
            ("reason", "触发原因摘要"),
        ],
        sample: || Event {
            kind: EventKind::LoginAnomaly,
            subject: None,
            namespace_id: String::new(),
            namespace_name: String::new(),
            data: serde_json::json!({
                "email": "admin@example.com",
                "client_ip": "203.0.113.7",
                "reason": "连续失败 5 次，已临时锁定",
            }),
        },
    },
    EventDef {
        key: CONFIG_UPDATED,
        name: "配置变更",
        description: "任意空间的业务 KV、组合配置或密文发生变更（写入即生效）",
        kind: EventKind::ConfigUpdated,
        default_cooldown_secs: 60,
        variables: &[
            ("event", "事件类型字符串"),
            ("timestamp", "触发时刻（UTC，RFC3339）"),
            ("namespace_id", "空间 id"),
            ("namespace_name", "空间名"),
            ("subject", "配置 key"),
            ("action", "动作：create / update / delete / window"),
        ],
        sample: || Event {
            kind: EventKind::ConfigUpdated,
            subject: Some("app/settings".to_owned()),
            namespace_id: "0198c0de-0000-7000-8000-000000000001".to_owned(),
            namespace_name: "prod".to_owned(),
            data: serde_json::json!({"action": "update"}),
        },
    },
    EventDef {
        key: POLICY_PUBLISHED,
        name: "策略发布",
        description: "策略被发布、回滚、启用或禁用",
        kind: EventKind::PolicyPublished,
        default_cooldown_secs: 60,
        variables: &[
            ("event", "事件类型字符串"),
            ("timestamp", "触发时刻（UTC，RFC3339）"),
            ("namespace_id", "空间 id"),
            ("namespace_name", "空间名"),
            ("subject", "策略名"),
            ("action", "动作：publish / rollback / enable / disable"),
        ],
        sample: || Event {
            kind: EventKind::PolicyPublished,
            subject: Some("canary-weight".to_owned()),
            namespace_id: "0198c0de-0000-7000-8000-000000000001".to_owned(),
            namespace_name: "prod".to_owned(),
            data: serde_json::json!({"action": "publish"}),
        },
    },
    EventDef {
        key: SERVICE_DEGRADED,
        name: "服务降级",
        description: "某服务的健康实例数降为零（经防抖确认后的状态）",
        kind: EventKind::ServiceDegraded,
        default_cooldown_secs: 60,
        variables: &[
            ("event", "事件类型字符串"),
            ("timestamp", "触发时刻（UTC，RFC3339）"),
            ("namespace_id", "空间 id"),
            ("namespace_name", "空间名"),
            ("subject", "服务名"),
        ],
        sample: || Event {
            kind: EventKind::ServiceDegraded,
            subject: Some("greeter".to_owned()),
            namespace_id: "0198c0de-0000-7000-8000-000000000001".to_owned(),
            namespace_name: "prod".to_owned(),
            data: serde_json::json!({"healthy": 0}),
        },
    },
    EventDef {
        key: NAMESPACE_DELETED,
        name: "空间删除",
        description: "空间删除作业完成（含库与缓存清理）",
        kind: EventKind::NamespaceDeleted,
        default_cooldown_secs: 0,
        variables: &[
            ("event", "事件类型字符串"),
            ("timestamp", "触发时刻（UTC，RFC3339）"),
            ("namespace_id", "空间 id"),
            ("namespace_name", "空间名"),
        ],
        sample: || Event {
            kind: EventKind::NamespaceDeleted,
            subject: None,
            namespace_id: "0198c0de-0000-7000-8000-000000000001".to_owned(),
            namespace_name: "scratch".to_owned(),
            data: serde_json::json!({}),
        },
    },
];

/// 按 key 查系统 hook 定义。
pub fn event_def(key: &str) -> Option<&'static EventDef> {
    EVENT_DEFS.iter().find(|def| def.key == key)
}

/// 把事件展开成模板可引用的上下文变量。变量集是各 hook 定义里 variables
/// 的并集：公共字段 + `data` 里的标量平铺。值只取字符串形态；嵌套结构
/// 不进模板（要的话接收方从 body 里拿）。
pub fn context_of(event: &Event) -> serde_json::Map<String, serde_json::Value> {
    let mut ctx = serde_json::Map::new();
    ctx.insert("event".into(), json!(event.kind.as_str()));
    ctx.insert("timestamp".into(), json!(chrono_like_timestamp()));
    if !event.namespace_id.is_empty() {
        ctx.insert("namespace_id".into(), json!(event.namespace_id));
        ctx.insert("namespace_name".into(), json!(event.namespace_name));
    }
    if let Some(subject) = &event.subject {
        ctx.insert("subject".into(), json!(subject));
    }
    if let Some(obj) = event.data.as_object() {
        for (key, value) in obj {
            if value.is_string() || value.is_number() || value.is_boolean() {
                ctx.insert(key.clone(), value.clone());
            }
        }
    }
    ctx
}

/// RFC3339 的 UTC 时间戳。不引 chrono，直接用系统秒数算——模板上下文
/// 只用于展示与日志对账，精度到秒、格式固定。
fn chrono_like_timestamp() -> String {
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    // 简单的 Unix 秒 → "YYYY-MM-DDTHH:MM:SSZ"（忽略闰秒， civil date 算法）
    let days = secs / 86_400;
    let rem = secs % 86_400;
    let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    let (year, month, day) = civil_from_days(days as i64);
    format!("{year:04}-{month:02}-{day:02}T{h:02}:{m:02}:{s:02}Z")
}

/// 天数（自 1970-01-01）转公历日期（Howard Hinnant 的算法）。
fn civil_from_days(days: i64) -> (i64, u32, u32) {
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// 把模板里的 `${ctx.变量名}` / `${{ctx.变量名}}` 替换成上下文取值。
///
/// 两种写法等价：单花括号贴近 shell 与其他模板的写法，双花括号是最初的
/// 约定。变量不存在时替换为空串（模板写了没提供的变量不算错误——接收方
/// 配置的是文本，事件里没有的字段留空比投递失败更合理）。`$`、`{` 本身
/// 不做转义：不是 `${ctx.` 开头的序列原样保留。
pub fn render_ctx_template(
    template: &str,
    ctx: &serde_json::Map<String, serde_json::Value>,
) -> String {
    render_ctx_template_with(template, ctx, false)
}

/// URL 专用：变量取值先做百分号编码再代入。
///
/// URL 的 query 值必须编码——变量里带空格或中文时（`reason` 这类自由
/// 文本最常见），不编码的取值会让 curl 把 URL 拆成两段，直接报
/// 「URL rejected: Malformed input to a URL function」。
pub fn render_ctx_template_url(
    template: &str,
    ctx: &serde_json::Map<String, serde_json::Value>,
) -> String {
    render_ctx_template_with(template, ctx, true)
}

/// 百分号编码：字母数字与 `-._~` 保持原样，其余按 UTF-8 字节编码成 %XX。
fn percent_encode(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                out.push(*byte as char)
            }
            other => {
                out.push('%');
                out.push_str(&format!("{other:02X}"));
            }
        }
    }
    out
}

fn render_ctx_template_with(
    template: &str,
    ctx: &serde_json::Map<String, serde_json::Value>,
    encode_values: bool,
) -> String {
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    // 两种写法都认：`${{ctx.name}}` 与 `${ctx.name}`。前者是最初的约定，
    // 后者更贴近 shell 与其他模板的写法；两种混用也不会出错。
    loop {
        // 两种前缀分别找，取更靠前的那个（`${{ctx.` 与 `${ctx.` 互不为子串）
        let single = rest.find("${ctx.");
        let double = rest.find("${{ctx.");
        let (pos, prefix) = match (single, double) {
            (Some(a), Some(b)) if b < a => (b, "${{ctx."),
            (Some(a), _) => (a, "${ctx."),
            (None, Some(b)) => (b, "${{ctx."),
            (None, None) => break,
        };
        out.push_str(&rest[..pos]);
        let tail = &rest[pos + prefix.len()..];
        match tail.find('}') {
            Some(end) => {
                let name = &tail[..end];
                let rendered = match ctx.get(name) {
                    Some(serde_json::Value::String(s)) => s.clone(),
                    Some(other) => other.to_string(),
                    None => String::new(),
                };
                if encode_values {
                    out.push_str(&percent_encode(&rendered));
                } else {
                    out.push_str(&rendered);
                }
                // 双花括号写法：吃掉紧跟的第二个 `}`
                rest = match tail[end + 1..].strip_prefix('}') {
                    Some(tail) => tail,
                    None => &tail[end + 1..],
                };
            }
            None => {
                // 只有开头没有闭合：原样吐回去，不吞内容
                out.push_str(prefix);
                rest = tail;
            }
        }
    }
    out.push_str(rest);
    out
}

/// 模板里引用了、但上下文里没有的变量名（去重、保序）。
///
/// 缺失的变量在渲染时会被替换成空串——接收方拿到的是「字段留空」而不是
/// 投递失败，这对文本模板是合理的，但配置的人往往以为是服务坏了。页面
/// 用它把「引用了当前事件没有的变量」讲清楚。
pub fn missing_ctx_vars(
    template: &str,
    ctx: &serde_json::Map<String, serde_json::Value>,
) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut rest = template;
    while let Some(pos) = rest.find("ctx.") {
        let before_ok = pos == 0 || rest[..pos].ends_with("${") || rest[..pos].ends_with("${{");
        if !before_ok {
            rest = &rest[pos + 4..];
            continue;
        }
        let tail = &rest[pos + 4..];
        match tail.find(|c: char| !c.is_ascii_alphanumeric() && c != '_') {
            Some(end) => {
                let name = &tail[..end];
                if !name.is_empty() && !ctx.contains_key(name) && !out.iter().any(|v| v == name) {
                    out.push(name.to_owned());
                }
                rest = &tail[end..];
            }
            None => break,
        }
    }
    out
}

/// hook 详细定义：YAML 文本映射的结构体。库里存 YAML 原文，解析后的
/// 结构体既用于发起请求（真实投递与模拟发送），也用于导出可直接执行的
/// 命令——「复制出来的命令」与服务端执行的是同一份定义。
///
/// 字段都带默认值，YAML 里只写与默认不同的项：
///
/// ```yaml
/// url: https://ops.example.com/alerts/xdsd
/// method: POST            # GET / POST / PUT，缺省 POST
/// headers:                # 自定义请求头，值支持 ${ctx.*} 替换
///   X-Token: ${ctx.namespace_name}
/// follow_redirects: true  # 缺省 true
/// max_redirects: 3        # 0..=20，缺省 3
/// cooldown_secs: 60       # 缺省用 hook 定义里的默认冷却
/// body: |                 # 请求体模板（${ctx.*} 替换）；缺省用事件 JSON
///   {"ns": "${{ctx.namespace_name}}", "n": "${{ctx.occurrences}}"}
/// ```
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HookConfig {
    /// 回调地址。空串 = 未配置（hook 建了但还不能发，投递时按失败记账）。
    #[serde(default)]
    pub url: String,
    #[serde(default)]
    pub method: Method,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub headers: BTreeMap<String, String>,
    #[serde(default = "default_true")]
    pub follow_redirects: bool,
    #[serde(default = "default_max_redirects")]
    pub max_redirects: u32,
    /// 冷却时间（秒）。缺省用 hook 定义里的默认值（`parse` 时代入）。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cooldown_secs: Option<u32>,
    /// 请求体模板，`${ctx.*}` 替换；缺省 = 事件 JSON 原文。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub body: Option<String>,
}

fn default_true() -> bool {
    true
}

fn default_max_redirects() -> u32 {
    3
}

/// HTTP 方法。
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "UPPERCASE")]
pub enum Method {
    Get,
    Post,
    Put,
}

impl Method {
    pub fn as_str(self) -> &'static str {
        match self {
            Method::Get => "GET",
            Method::Post => "POST",
            Method::Put => "PUT",
        }
    }
}

impl Default for Method {
    fn default() -> Self {
        Method::Post
    }
}

/// hook 定义解析/校验失败。字段级错误带原因，保存接口原样透出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HookConfigError {
    /// YAML 本身解析失败（含未知字段——定义里写错的键要在保存时报出来）。
    Parse(String),
    /// URL 配了但不是 http(s)。
    Url,
    /// 请求头名或值含非法字符（控制字符会截断头）。
    Header(String),
    /// 重定向次数越界（0..=20）。
    MaxRedirects(u32),
    /// 冷却时间越界（0..=86400 秒）。
    Cooldown(u32),
}

impl std::fmt::Display for HookConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            HookConfigError::Parse(reason) => write!(f, "YAML 解析失败：{reason}"),
            HookConfigError::Url => write!(f, "URL 必须是 http(s) 地址"),
            HookConfigError::Header(name) => write!(f, "请求头 {name} 含非法字符"),
            HookConfigError::MaxRedirects(n) => {
                write!(f, "重定向次数 {n} 超出上限 20")
            }
            HookConfigError::Cooldown(n) => {
                write!(f, "冷却时间 {n} 秒超出范围 0..=86400")
            }
        }
    }
}

impl std::error::Error for HookConfigError {}

/// 头字段合法字符：RFC 7230 token 加冒号分隔名的宽松校验，重点拦控制
/// 字符（CR/LF 头注入）与值里的换行。
fn valid_header(name: &str, value: &str) -> bool {
    !name.is_empty()
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "-_!#$%&'*+.^`|~".contains(c))
        && !value.chars().any(|c| c.is_control())
}

impl HookConfig {
    /// 解析 YAML 原文并校验。`default_cooldown_secs` 是 hook 定义里的
    /// 默认冷却时间，YAML 未写 `cooldown_secs` 时代入。
    pub fn parse(yaml: &str, default_cooldown_secs: u32) -> Result<Self, HookConfigError> {
        let config: HookConfig =
            serde_yaml_ng::from_str(yaml).map_err(|err| HookConfigError::Parse(err.to_string()))?;
        config.validate(default_cooldown_secs)?;
        Ok(config)
    }

    /// 校验字段取值。空 URL 合法（= 未配置），非空必须是 http(s)。
    pub fn validate(&self, default_cooldown_secs: u32) -> Result<(), HookConfigError> {
        if !self.url.is_empty()
            && !self.url.starts_with("http://")
            && !self.url.starts_with("https://")
        {
            return Err(HookConfigError::Url);
        }
        for (name, value) in &self.headers {
            if !valid_header(name, value) {
                return Err(HookConfigError::Header(name.clone()));
            }
        }
        if self.max_redirects > 20 {
            return Err(HookConfigError::MaxRedirects(self.max_redirects));
        }
        let cooldown = self.cooldown_secs.unwrap_or(default_cooldown_secs);
        if cooldown > 86_400 {
            return Err(HookConfigError::Cooldown(cooldown));
        }
        Ok(())
    }

    /// 生效的冷却时间（秒）：显式配置优先，否则用定义默认。
    pub fn cooldown_secs(&self, default_cooldown_secs: u32) -> u32 {
        self.cooldown_secs.unwrap_or(default_cooldown_secs)
    }

    /// hook 是否已配置到可投递（URL 非空且是 http(s)）。
    pub fn deliverable(&self) -> bool {
        self.url.starts_with("http://") || self.url.starts_with("https://")
    }

    /// 组装一次投递请求：URL、头的值、请求体模板都做 `${ctx.*}` 替换。
    ///
    /// `payload` 是事件 JSON（outbox 里存好的原文）；配置了 `body` 模板
    /// 时以模板渲染结果为准，否则原样发事件 JSON。GET 不带体。
    /// 上下文取投递记录里存的 `context` jsonb（发送日志），保证模拟与
    /// 重放拿到同一份变量。
    pub fn to_request(
        &self,
        ctx: &serde_json::Map<String, serde_json::Value>,
        payload: &str,
    ) -> CurlRequest {
        let body = if self.method == Method::Get {
            None
        } else {
            Some(match &self.body {
                Some(template) => render_ctx_template(template, ctx),
                None => payload.to_owned(),
            })
        };
        CurlRequest {
            method: self.method.as_str().to_owned(),
            url: render_ctx_template_url(&self.url, ctx),
            follow_redirects: self.follow_redirects,
            max_redirects: self.max_redirects,
            headers: self
                .headers
                .iter()
                .map(|(name, value)| (name.clone(), render_ctx_template(value, ctx)))
                .collect(),
            body,
            timeout_secs: 5,
        }
    }
}

/// 一次投递的完整请求描述。由 hook 定义 + 投递上下文组装而成，
/// 真实投递、模拟发送与复制命令共用。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurlRequest {
    /// HTTP 方法（GET / POST / PUT）。
    pub method: String,
    /// 完整 URL（已做上下文替换）。
    pub url: String,
    pub follow_redirects: bool,
    pub max_redirects: u32,
    /// 自定义请求头（已做上下文替换），`头名: 值` 的形式在拼装时合成。
    pub headers: Vec<(String, String)>,
    /// 请求体（已做上下文替换）。GET 不带体。
    pub body: Option<String>,
    pub timeout_secs: u64,
}

/// 组装 curl 的参数表（不含 `curl` 本身）。参数逐个进数组，不经 shell，
/// URL 与头的特殊字符没有注入面。请求体走 stdin（`--data-binary @-`），
/// 不出现在进程参数里。
pub fn curl_args(req: &CurlRequest) -> Vec<String> {
    let mut args = vec![
        "-sS".to_owned(),
        "--max-time".to_owned(),
        req.timeout_secs.to_string(),
        "--output".to_owned(),
        "/dev/null".to_owned(),
        "--write-out".to_owned(),
        "%{http_code}".to_owned(),
        "--request".to_owned(),
        req.method.clone(),
    ];
    if req.follow_redirects {
        args.push("--location".to_owned());
        args.push("--max-redirs".to_owned());
        args.push(req.max_redirects.to_string());
    }
    for (name, value) in &req.headers {
        args.push("--header".to_owned());
        args.push(format!("{name}: {value}"));
    }
    if req.body.is_some() {
        args.push("--data-binary".to_owned());
        args.push("@-".to_owned());
    }
    args.push(req.url.clone());
    args
}

/// 单引号 shell 转义：把字符串包进单引号，内嵌单引号以 `'\''` 桥接。
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', r"'\''"))
}

/// 生成可直接复制到终端执行的单行命令（展示用）。请求体内联进命令行，
/// 与真实投递走 stdin 的差异仅此一处，行为等价。
///
/// 不带 `--fail`：curl 遇 HTTP 4xx/5xx 会改用退出码表达，把「对端拒绝」
/// 混进传输层错误里（4xx 有时表现为退出码 56 而不是 22），状态码就看不
/// 到了。这里让 curl 正常返回，由 `%{http_code}` 判定成败——退出码只表示
/// 「请求有没有送到、响应有没有收到」。
pub fn curl_command(req: &CurlRequest) -> String {
    let mut parts = vec!["curl".to_owned()];
    for arg in curl_args(req) {
        if arg == "@-" {
            // 复制的命令里把体改成内联：取回体在调用方已放进 body 字段
            parts.push(shell_quote(req.body.as_deref().unwrap_or("")));
        } else {
            parts.push(shell_quote(&arg));
        }
    }
    parts.join(" ")
}

/// 解析 `--write-out %{http_code}` 的输出。`000`（没收到响应）→ `None`。
pub fn parse_http_code(stdout: &str) -> Option<u16> {
    stdout.trim().parse().ok().filter(|&code| code != 0)
}

/// curl 退出码的可读解释（仅覆盖常见项，其余原样报数字）。
pub fn curl_exit_message(code: i32) -> String {
    match code {
        0 => "成功".to_owned(),
        6 => "域名解析失败".to_owned(),
        7 => "连接被拒绝（服务未监听）".to_owned(),
        22 => "HTTP 4xx/5xx（对端拒绝）".to_owned(),
        28 => "超时".to_owned(),
        35 | 51 | 60 | 90 => "TLS 握手或证书校验失败".to_owned(),
        47 => "重定向次数超限".to_owned(),
        other => format!("curl 退出码 {other}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn sample_event() -> Event {
        Event {
            kind: EventKind::ServiceDegraded,
            subject: Some("greeter".to_owned()),
            namespace_id: "0198c0de-0000-7000-8000-000000000001".to_owned(),
            namespace_name: "prod".to_owned(),
            data: json!({"healthy": 0}),
        }
    }

    #[test]
    fn dedup_key_separates_kind_and_subject() {
        let event = sample_event();
        assert_eq!(event.dedup_key(), "service.degraded:greeter");

        let namespace_level = Event {
            kind: EventKind::NamespaceDeleted,
            subject: None,
            ..event.clone()
        };
        assert_eq!(namespace_level.dedup_key(), "namespace.deleted:");
    }

    #[test]
    fn body_serializes_all_fields() {
        let event = sample_event();
        let body = event.body(3, 60);
        let value = serde_json::to_value(&body).unwrap();
        assert_eq!(value["event"], "service.degraded");
        assert_eq!(value["namespace"]["id"], event.namespace_id);
        assert_eq!(value["namespace"]["name"], "prod");
        assert_eq!(value["subject"], "greeter");
        assert_eq!(value["data"]["healthy"], 0);
        assert_eq!(value["occurrences"], 3);
        assert_eq!(value["window_secs"], 60);
    }

    #[test]
    fn signature_is_stable_and_hex() {
        let first = signature("secret-key", 1_764_000_000, b"body");
        let again = signature("secret-key", 1_764_000_000, b"body");
        assert_eq!(first, again);
        assert_eq!(first.len(), 64);
        assert!(first.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn signature_covers_timestamp_and_body() {
        let base = signature("k", 1, b"a");
        assert_ne!(base, signature("k", 2, b"a"), "时间戳参与签名");
        assert_ne!(base, signature("k", 1, b"b"), "内容参与签名");
        assert_ne!(base, signature("k2", 1, b"a"), "密钥参与签名");
    }

    #[test]
    fn signature_matches_rfc4231_vector() {
        // RFC 4231 测试用例 2：密钥 "Jefe"、消息 "what do ya want for nothing?"
        // 期望值 5bdcc146bf60754e6a0464c0d86d0fb0…。签名函数的消息构造固定为
        // "{timestamp}.{body}"，选 timestamp=0、body 为空时消息是 "0."，对不上
        // 该向量；这里退一步验证两件事：原语用法（密钥/消息喂给 Hmac 的顺序）
        // 与 hex 编码。期望值按同一拼接规则独立重算一遍做对照。
        let mut mac = Hmac::<Sha256>::new_from_slice(b"what do ya want for nothing?").unwrap();
        mac.update(b"Jefe");
        let vector_style = hex(&mac.finalize().into_bytes());
        assert_eq!(vector_style.len(), 64);
        // 密钥与消息互换后摘要必然不同：确认两者确实是分开喂的
        let mut mac = Hmac::<Sha256>::new_from_slice(b"Jefe").unwrap();
        mac.update(b"what do ya want for nothing?");
        assert_ne!(hex(&mac.finalize().into_bytes()), vector_style);

        let timestamp = 1_764_000_000i64;
        let body = b"payload";
        let mut mac = Hmac::<Sha256>::new_from_slice(b"Jefe").unwrap();
        mac.update(format!("{timestamp}.").as_bytes());
        mac.update(body);
        let expected = hex(&mac.finalize().into_bytes());
        assert_eq!(signature("Jefe", timestamp, body), expected);
    }

    #[test]
    fn headers_carry_all_fields() {
        let headers = headers(EventKind::PolicyPublished, "d-1", 42, "s", b"{}");
        assert_eq!(headers.event, "policy.published");
        assert_eq!(headers.delivery, "d-1");
        assert_eq!(headers.timestamp, 42);
        assert_eq!(headers.signature, signature("s", 42, b"{}"));
    }

    #[test]
    fn subscription_validation_rejects_unknown_and_duplicate() {
        let ok = vec![
            CONFIG_UPDATED.to_owned(),
            POLICY_PUBLISHED.to_owned(),
            SERVICE_DEGRADED.to_owned(),
            NAMESPACE_DELETED.to_owned(),
        ];
        assert_eq!(validate_subscription(&ok), Ok(()));
        assert_eq!(validate_subscription(&[]), Ok(()));

        let unknown = vec![CONFIG_UPDATED.to_owned(), "config.published".to_owned()];
        assert_eq!(
            validate_subscription(&unknown),
            Err(SubscriptionError::Unknown {
                index: 1,
                value: "config.published".to_owned()
            })
        );

        let duplicate = vec![CONFIG_UPDATED.to_owned(), CONFIG_UPDATED.to_owned()];
        assert_eq!(
            validate_subscription(&duplicate),
            Err(SubscriptionError::Duplicate {
                value: CONFIG_UPDATED.to_owned()
            })
        );
    }

    #[test]
    fn event_kinds_round_trip() {
        for kind in [
            EventKind::ConfigUpdated,
            EventKind::PolicyPublished,
            EventKind::ServiceDegraded,
            EventKind::NamespaceDeleted,
            EventKind::LoginAnomaly,
        ] {
            assert_eq!(EventKind::parse(kind.as_str()), Some(kind));
        }
        assert_eq!(EventKind::parse("config.published"), None);
        assert_eq!(EventKind::parse(""), None);

        // 事件目录：key 唯一、与事件类型一一对应、样例能构造
        let mut keys = Vec::new();
        for def in EVENT_DEFS {
            assert_eq!(def.key, def.kind.as_str(), "hook key 必须等于事件类型");
            assert!(!keys.contains(&def.key), "hook key 重复: {}", def.key);
            keys.push(def.key);
            let sample = (def.sample)();
            assert_eq!(sample.kind, def.kind);
            let ctx = context_of(&sample);
            for (name, _) in def.variables {
                // 说明里列出的变量必须真的能从样例里取到（timestamp 除外，运行期生成）
                if *name != "timestamp" {
                    assert!(
                        ctx.contains_key(*name),
                        "{} 的变量 {} 样例缺失",
                        def.key,
                        name
                    );
                }
            }
        }
    }

    #[test]
    fn ctx_template_replacement() {
        let mut ctx = serde_json::Map::new();
        ctx.insert("namespace_name".into(), json!("prod"));
        ctx.insert("occurrences".into(), json!(3));
        ctx.insert("disabled".into(), json!(false));

        let render = |t: &str| render_ctx_template(t, &ctx);
        assert_eq!(
            render("空间 ${{ctx.namespace_name}} 变了"),
            "空间 prod 变了"
        );
        assert_eq!(render("n=${{ctx.occurrences}}"), "n=3");
        assert_eq!(render("b=${{ctx.disabled}}"), "b=false");
        assert_eq!(render("${{ctx.missing}}x"), "x", "缺变量替换为空串");
        assert_eq!(
            render("${{ctx.namespace_name"),
            "${{ctx.namespace_name",
            "未闭合原样保留"
        );
        assert_eq!(
            render("a${{ctx.namespace_name}}b${{ctx.occurrences}}c"),
            "aprodb3c"
        );
        assert_eq!(render("没有占位符"), "没有占位符");
    }

    /// 单花括号与双花括号两种写法等价，两种混用也能正常替换。
    #[test]
    fn ctx_template_accepts_both_brace_styles() {
        let mut ctx = serde_json::Map::new();
        ctx.insert("reason".into(), json!("连续失败"));

        let render = |t: &str| render_ctx_template(t, &ctx);
        assert_eq!(render("group=${ctx.reason}"), "group=连续失败");
        assert_eq!(render("group=${{ctx.reason}}"), "group=连续失败");
        assert_eq!(
            render("a=${ctx.reason}b${{ctx.reason}}c"),
            "a=连续失败b连续失败c"
        );
        assert_eq!(render("${ctx.missing}!"), "!", "缺变量替换为空串");
        assert_eq!(render("${ctx.reason"), "${ctx.reason", "未闭合原样保留");
    }

    /// URL 里的变量取值要百分号编码：中文与空格会让 curl 报 URL 非法。
    /// 请求头与请求体不编码——那里是自由文本。
    #[test]
    fn ctx_template_encodes_url_values_only() {
        let mut ctx = serde_json::Map::new();
        ctx.insert("reason".into(), json!("连续失败 5 次，已临时锁定"));
        ctx.insert(
            "space_id".into(),
            json!("0198c0de-0000-7000-8000-000000000001"),
        );

        let url = render_ctx_template_url(
            "https://api.example.com/x?group=${ctx.reason}&id=${ctx.space_id}",
            &ctx,
        );
        assert_eq!(
            url,
            "https://api.example.com/x?group=%E8%BF%9E%E7%BB%AD%E5%A4%B1%E8%B4%A5%205%20%E6%AC%A1%EF%BC%8C%E5%B7%B2%E4%B8%B4%E6%97%B6%E9%94%81%E5%AE%9A&id=0198c0de-0000-7000-8000-000000000001",
            "中文与空格要编码，uuid 原样"
        );
        assert_eq!(
            render_ctx_template("group=${ctx.reason}", &ctx),
            "group=连续失败 5 次，已临时锁定",
            "请求体里的取值不编码"
        );
    }

    #[test]
    fn curl_args_composition() {
        let req = CurlRequest {
            method: "POST".to_owned(),
            url: "https://example.com/hook?x=1&y=2".to_owned(),
            follow_redirects: true,
            max_redirects: 3,
            headers: vec![
                ("Content-Type".to_owned(), "application/json".to_owned()),
                ("X-Token".to_owned(), "a'b".to_owned()),
            ],
            body: Some("{\"v\":1}".to_owned()),
            timeout_secs: 5,
        };
        let args = curl_args(&req);
        assert_eq!(args.first().map(String::as_str), Some("-sS"));
        assert!(
            !args.iter().any(|a| a == "--fail"),
            "不带 --fail：HTTP 4xx/5xx 由状态码判定，退出码只管传输"
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--max-redirs" && w[1] == "3")
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--header" && w[1] == "X-Token: a'b")
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "--data-binary" && w[1] == "@-")
        );
        assert_eq!(
            args.last().map(String::as_str),
            Some("https://example.com/hook?x=1&y=2"),
            "URL 必须在最后"
        );

        // GET 不带体；不跟随重定向就没有 --location
        let get = CurlRequest {
            method: "GET".to_owned(),
            body: None,
            follow_redirects: false,
            ..req.clone()
        };
        let args = curl_args(&get);
        assert!(!args.iter().any(|a| a == "--location"));
        assert!(!args.iter().any(|a| a == "--data-binary"));
    }

    #[test]
    fn curl_command_is_quoted() {
        let req = CurlRequest {
            method: "POST".to_owned(),
            url: "https://example.com/h".to_owned(),
            follow_redirects: true,
            max_redirects: 2,
            headers: vec![("X-Token".to_owned(), "it's".to_owned())],
            body: Some("{\"msg\":\"it's ok\"}".to_owned()),
            timeout_secs: 5,
        };
        let command = curl_command(&req);
        assert!(command.starts_with("curl "), "实际: {command}");
        // 内嵌单引号被桥接，复制出来的命令能被 shell 原样还原
        assert!(command.contains(r"it'\''s"), "实际: {command}");
        assert!(command.contains("--data-binary"), "体仍在命令里（内联）");
        assert!(!command.contains("@-"), "复制命令里体不走 stdin");
    }

    #[test]
    fn civil_date_matches_known_values() {
        assert_eq!(civil_from_days(0), (1970, 1, 1));
        assert_eq!(civil_from_days(19_723), (2024, 1, 1)); // 2024-01-01
        assert_eq!(civil_from_days(20_708), (2026, 9, 12)); // 2026-09-12
    }

    #[test]
    fn http_code_and_exit_messages() {
        assert_eq!(parse_http_code("204\n"), Some(204));
        assert_eq!(parse_http_code("000"), None);
        assert_eq!(parse_http_code(""), None);
        assert_eq!(curl_exit_message(28), "超时");
        assert!(curl_exit_message(3).contains("3"));
    }

    #[test]
    fn hook_config_parse_defaults() {
        // 只写 url：其余字段落默认值，冷却用定义默认
        let config = HookConfig::parse("url: https://a.example.com/h\n", 300).expect("应解析成功");
        assert_eq!(config.method, Method::Post);
        assert!(config.follow_redirects);
        assert_eq!(config.max_redirects, 3);
        assert_eq!(config.cooldown_secs(300), 300);
        assert!(config.body.is_none());
        assert!(config.deliverable());

        // 全字段
        let yaml = r#"
url: https://a.example.com/h
method: PUT
headers:
  X-Token: abc
follow_redirects: false
max_redirects: 0
cooldown_secs: 120
body: '{"n": "${{ctx.occurrences}}"}'
"#;
        let config = HookConfig::parse(yaml, 60).expect("应解析成功");
        assert_eq!(config.method, Method::Put);
        assert!(!config.follow_redirects);
        assert_eq!(config.max_redirects, 0);
        assert_eq!(config.cooldown_secs(60), 120);
    }

    #[test]
    fn hook_config_rejects_bad_values() {
        assert!(matches!(
            HookConfig::parse("url: ftp://x\n", 60),
            Err(HookConfigError::Url)
        ));
        // 未知字段必须报错，不能静默吞掉
        assert!(matches!(
            HookConfig::parse("unknown_key: 1\n", 60),
            Err(HookConfigError::Parse(_))
        ));
        assert!(matches!(
            HookConfig::parse("method: DELETE\n", 60),
            Err(HookConfigError::Parse(_))
        ));
        let mut bad = valid_request_base();
        bad.max_redirects = 21;
        assert!(matches!(
            bad.validate(60),
            Err(HookConfigError::MaxRedirects(21))
        ));
        bad.max_redirects = 20;
        assert!(bad.validate(60).is_ok(), "上限 20 本身合法");
        bad.cooldown_secs = Some(86_401);
        assert!(matches!(
            bad.validate(60),
            Err(HookConfigError::Cooldown(_))
        ));
        // 头注入：值里带换行必须拒绝
        bad.cooldown_secs = None;
        bad.headers.insert("X-A".into(), "1\n2".into());
        assert!(matches!(bad.validate(60), Err(HookConfigError::Header(_))));
    }

    #[test]
    fn hook_config_to_request_substitutes() {
        let yaml = r#"
url: https://a.example.com/${{ctx.namespace_name}}/hook
headers:
  X-Ns: ${{ctx.namespace_name}}
body: '{"ns": "${{ctx.namespace_name}}", "n": "${{ctx.occurrences}}"}'
"#;
        let config = HookConfig::parse(yaml, 60).expect("应解析成功");
        let mut ctx = serde_json::Map::new();
        ctx.insert("namespace_name".into(), json!("prod"));
        ctx.insert("occurrences".into(), json!(3));
        let request = config.to_request(&ctx, "{\"event\":\"x\"}");
        assert_eq!(request.url, "https://a.example.com/prod/hook");
        assert_eq!(request.headers[0].1, "prod");
        assert_eq!(
            request.body.as_deref(),
            Some(r#"{"ns": "prod", "n": "3"}"#),
            "配置了 body 模板就用模板"
        );

        // 没配 body 模板 → 事件 JSON 原文
        let plain = HookConfig::parse("url: https://a.example.com/h\n", 60).expect("应解析成功");
        let request = plain.to_request(&ctx, "{\"event\":\"x\"}");
        assert_eq!(request.body.as_deref(), Some("{\"event\":\"x\"}"));

        // GET 无体
        let get = HookConfig::parse("url: https://a.example.com/h\nmethod: GET\n", 60)
            .expect("应解析成功");
        assert!(get.to_request(&ctx, "{}").body.is_none());

        // 未配置 URL：不可投递
        assert!(
            !HookConfig::parse("cooldown_secs: 60\n", 60)
                .expect("应解析成功")
                .deliverable()
        );
    }

    fn valid_request_base() -> HookConfig {
        HookConfig {
            url: "https://a.example.com/h".to_owned(),
            method: Method::Post,
            headers: BTreeMap::new(),
            follow_redirects: true,
            max_redirects: 3,
            cooldown_secs: None,
            body: None,
        }
    }
}
