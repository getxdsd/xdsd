//! 授权：按路由判定「角色 × 对象 × 动作」。
//!
//! 判定分两层：**谁能碰哪个空间**由绑定决定（`role_bindings`），
//! **这个角色能做什么**由矩阵决定（`casbin_rule`）。这里只做前者到后者的串联。
//!
//! 三条约定：
//! - **越权一律 404**，不用 403——403 等于告诉对方「这个空间/这个对象存在」，
//!   对没有权限的人不该有这个信息。
//! - **没在表里的路由不判权限**：探针、登出、会话查询只要有有效凭据就够。
//!   新加业务路由必须同时在 [`RULES`] 里登记，否则等于没有权限校验。
//!   唯一的业务例外是 `/api/v1/dashboard`：它在 handler 内按每个空间的
//!   `instance:read` 权限过滤聚合结果，不能用单一的系统级规则表达。
//! - **公开路由根本不过这一层**（登录/换令牌、头像读取、`/settings/public`）：它们挂在
//!   不经过鉴权中间件的路由组里，所以不需要（也不该）在 [`RULES`] 里登记。
//! - **CLI 通道凭据按系统级管理员处理**：它不是某个人，是控制面自己签发给本机的
//!   凭据（绑回环、可即时吊销）。不这么映射，「空库时建第一个账号」就没有任何
//!   有权限的调用者；而给它单独开白名单等于在判定里加特例，更容易写漏。

use axum::http::{Method, StatusCode};
use axum::response::Response;

use super::Ctx;
use super::auth::Actor;
use super::error_response;

/// 一条路由的权限要求。
pub struct Rule {
    pub method: Method,
    /// `MatchedPath` 的形式（含 `/api/v1` 前缀，参数写成 `{name}`）
    pub path: &'static str,
    /// 资源类型，对应矩阵里的 `obj`
    pub obj: &'static str,
    /// `None` = 系统级（用系统级绑定判定）；`Some(参数名)` = 该路径参数是空间 id
    pub scope: Option<&'static str>,
    /// `None` = 按 HTTP 方法推导（GET→read / POST/PUT/PATCH→write / DELETE→delete）；
    /// `Some(act)` = 显式指定。用于「同一方法对应不同动作」——例如发布用 POST，
    /// 但矩阵里 `config` 的发布是独立的 `publish` 动作。
    pub act: Option<&'static str>,
}

/// 需要授权的路由。动作由 HTTP 方法推导，见 [`act_of`]。
///
/// 目前只有账号与 CLI 授权两类系统级接口；空间内接口随管理 API 一起加，
/// 加的时候 `scope` 填路径里的参数名（例如 `Some("id")`）。
pub const RULES: &[Rule] = &[
    Rule {
        method: Method::GET,
        path: "/api/v1/users",
        obj: "user",
        scope: None,
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/users",
        obj: "user",
        scope: None,
        act: None,
    },
    Rule {
        method: Method::DELETE,
        path: "/api/v1/users/{key}",
        obj: "user",
        scope: None,
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/users/{key}/password",
        obj: "user",
        scope: None,
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/users/{key}/state",
        obj: "user",
        scope: None,
        act: None,
    },
    // 重置别人的两步验证 = 能接管别人的账号，按 user 对象的删除级动作收口（只有 admin 有）
    Rule {
        method: Method::DELETE,
        path: "/api/v1/users/{key}/totp",
        obj: "user",
        scope: None,
        act: None,
    },
    // 解除登录锁定：同样是「管理员对账号的动作」
    Rule {
        method: Method::POST,
        path: "/api/v1/users/{key}/unlock",
        obj: "user",
        scope: None,
        act: None,
    },
    Rule {
        method: Method::GET,
        path: "/api/v1/auth/cli",
        obj: "cli_grant",
        scope: None,
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/auth/cli",
        obj: "cli_grant",
        scope: None,
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/auth/cli/ack",
        obj: "cli_grant",
        scope: None,
        act: None,
    },
    Rule {
        method: Method::DELETE,
        path: "/api/v1/auth/cli/{id}",
        obj: "cli_grant",
        scope: None,
        act: None,
    },
    // 系统角色：管账号的人自然该管「这个账号是什么角色」，不新增权限对象
    Rule {
        method: Method::PUT,
        path: "/api/v1/users/{key}/roles",
        obj: "user",
        scope: None,
        act: Some("write"),
    },
    // 运行状况：与实例同权限面（三种内置角色都有 instance:read）
    Rule {
        method: Method::GET,
        path: "/api/v1/stats",
        obj: "instance",
        scope: None,
        act: Some("read"),
    },
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/stats",
        obj: "instance",
        scope: Some("ns"),
        act: Some("read"),
    },
    // 审计：系统级只读（矩阵里 admin/operator/viewer 都有 audit:read）
    Rule {
        method: Method::GET,
        path: "/api/v1/audits",
        obj: "audit",
        scope: None,
        act: Some("read"),
    },
    // 导出与查询同一权限面：能不能看审计，就决定能不能把它带走
    Rule {
        method: Method::GET,
        path: "/api/v1/audits/export",
        obj: "audit",
        scope: None,
        act: Some("read"),
    },
    // 空间删除：不可逆，矩阵里 namespace 的 delete 只有 admin 有
    // 建空间是系统管理动作：矩阵里只有 admin 有 `namespace:write`
    Rule {
        method: Method::POST,
        path: "/api/v1/namespaces",
        obj: "namespace",
        scope: None,
        act: None,
    },
    // 改名：空间级写权限（矩阵里 namespace:write 只给 admin）
    Rule {
        method: Method::PATCH,
        path: "/api/v1/namespaces/{id}",
        obj: "namespace",
        scope: Some("id"),
        act: Some("write"),
    },
    Rule {
        method: Method::DELETE,
        path: "/api/v1/namespaces/{id}",
        obj: "namespace",
        scope: Some("id"),
        act: None,
    },
    Rule {
        method: Method::DELETE,
        path: "/api/v1/namespaces/{id}/force",
        obj: "namespace",
        scope: Some("id"),
        act: None,
    },
    // 删除进度是**系统级只读**：空间删掉后它名下的角色绑定也跟着级联消失，
    // 按空间授权会让「删完就查不到进度」——偏偏那时最需要看结果
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{id}/deletion",
        obj: "namespace",
        scope: None,
        act: Some("read"),
    },
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/configs",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/namespaces/{ns}/configs",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/namespaces/{ns}/configs/preview",
        obj: "config",
        scope: Some("ns"),
        act: Some("read"),
    },
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/configs/{id}",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::DELETE,
        path: "/api/v1/namespaces/{ns}/configs/{id}",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::PUT,
        path: "/api/v1/namespaces/{ns}/configs/{id}",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/namespaces/{ns}/configs/{id}/window",
        obj: "config",
        scope: Some("ns"),
        // 续期属于写操作
        act: None,
    },
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/configs/{id}/versions",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/configs/{id}/versions/{version}",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/configs/{id}/diff",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/namespaces/{ns}/configs/{id}/rollback",
        obj: "config",
        scope: Some("ns"),
        // 回滚 = 用历史内容覆盖当前值，属于写操作
        act: None,
    },
    // 组合配置：关系单元的读写与拼接预览，权限面与配置一致
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/combined",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/namespaces/{ns}/combined",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/combined/{id}",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::PUT,
        path: "/api/v1/namespaces/{ns}/combined/{id}",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::DELETE,
        path: "/api/v1/namespaces/{ns}/combined/{id}",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/namespaces/{ns}/combined/{id}/disable",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/combined/{id}/resolved",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    // 自定义角色：谁能管成员谁管角色（obj 复用 `member`，不新增矩阵对象）。
    // 建 / 改策略还要过 `can_grant`（不能授出自己没有的权限），那在 handler 里
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/roles",
        obj: "member",
        scope: Some("ns"),
        act: Some("read"),
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/namespaces/{ns}/roles",
        obj: "member",
        scope: Some("ns"),
        act: Some("write"),
    },
    Rule {
        method: Method::PUT,
        path: "/api/v1/namespaces/{ns}/roles/{id}/policies",
        obj: "member",
        scope: Some("ns"),
        act: Some("write"),
    },
    Rule {
        method: Method::DELETE,
        path: "/api/v1/namespaces/{ns}/roles/{id}",
        obj: "member",
        scope: Some("ns"),
        act: Some("write"),
    },
    // 实例列表：只读，看得到实例就能看（矩阵里三个角色都有 instance:read）
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/instances",
        obj: "instance",
        scope: Some("ns"),
        act: Some("read"),
    },
    // 实例历史事件：与实例列表同一条口径
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/instances/{key}/events",
        obj: "instance",
        scope: Some("ns"),
        act: Some("read"),
    },
    // 实例可用性：与实例列表同一条口径
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/instances/{key}/availability",
        obj: "instance",
        scope: Some("ns"),
        act: Some("read"),
    },
    // 推送回执：与实例同一条口径——看得到实例就看得到回执
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/push-results",
        obj: "instance",
        scope: Some("ns"),
        act: Some("read"),
    },
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/services/{id}/push-results",
        obj: "instance",
        scope: Some("ns"),
        act: Some("read"),
    },
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/timeline",
        obj: "instance",
        scope: Some("ns"),
        act: Some("read"),
    },
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/members",
        obj: "member",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/namespaces/{ns}/members",
        obj: "member",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::PUT,
        path: "/api/v1/namespaces/{ns}/members/{user}/roles",
        obj: "member",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::DELETE,
        path: "/api/v1/namespaces/{ns}/members/{user}",
        obj: "member",
        scope: Some("ns"),
        act: None,
    },
    // 密文：管理动作与配置同权限面；值的明文不在任何响应里，读接口只给元数据
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/secrets",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/namespaces/{ns}/secrets",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/secrets/{id}",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::PUT,
        path: "/api/v1/namespaces/{ns}/secrets/{id}",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::DELETE,
        path: "/api/v1/namespaces/{ns}/secrets/{id}",
        obj: "config",
        scope: Some("ns"),
        act: None,
    },
    // 数据面凭证：签发等于把该空间的拓扑读权限交给任意进程，只给管理员
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/tokens",
        obj: "token",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/namespaces/{ns}/tokens",
        obj: "token",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::DELETE,
        path: "/api/v1/namespaces/{ns}/tokens/{id}",
        obj: "token",
        scope: Some("ns"),
        act: None,
    },
    // 系统设置（普通项）：读给设置页拿「定义 + 当前值」，写按定义校验后落库。
    // obj=settings 在矩阵里只授予 admin
    Rule {
        method: Method::GET,
        path: "/api/v1/settings",
        obj: "settings",
        scope: None,
        act: None,
    },
    Rule {
        method: Method::PUT,
        path: "/api/v1/settings/{key}",
        obj: "settings",
        scope: None,
        act: None,
    },
    // 全局 webhook hook：设置页自由创建（选事件订阅），全局对象，仅 admin
    Rule {
        method: Method::GET,
        path: "/api/v1/webhook-hooks",
        obj: "webhook_hook",
        scope: None,
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/webhook-hooks",
        obj: "webhook_hook",
        scope: None,
        act: None,
    },
    Rule {
        method: Method::PUT,
        path: "/api/v1/webhook-hooks/{id}",
        obj: "webhook_hook",
        scope: None,
        act: None,
    },
    Rule {
        method: Method::DELETE,
        path: "/api/v1/webhook-hooks/{id}",
        obj: "webhook_hook",
        scope: None,
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/webhook-hooks/{id}/test",
        obj: "webhook_hook",
        scope: None,
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/webhook-hooks/{id}/secret",
        obj: "webhook_hook",
        scope: None,
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/webhook-hooks/{id}/state",
        obj: "webhook_hook",
        scope: None,
        act: None,
    },
    Rule {
        method: Method::GET,
        path: "/api/v1/webhook-hooks/{id}/deliveries",
        obj: "webhook_hook",
        scope: None,
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/webhook-hooks/{id}/deliveries/{delivery_id}/retry",
        obj: "webhook_hook",
        scope: None,
        act: None,
    },
    // 策略配置：草稿/发布两态 + 版本历史 + 发布时展开，与业务配置分表
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/policies",
        obj: "policy",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/namespaces/{ns}/policies",
        obj: "policy",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/policies/{id}",
        obj: "policy",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::DELETE,
        path: "/api/v1/namespaces/{ns}/policies/{id}",
        obj: "policy",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::PUT,
        path: "/api/v1/namespaces/{ns}/policies/{id}/draft",
        obj: "policy",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::DELETE,
        path: "/api/v1/namespaces/{ns}/policies/{id}/draft",
        obj: "policy",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/namespaces/{ns}/policies/{id}/preview",
        obj: "policy",
        scope: Some("ns"),
        // 预演只读：不落库、不推送，与 configs/preview 同一口径
        act: Some("read"),
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/namespaces/{ns}/policies/{id}/publish",
        obj: "policy",
        scope: Some("ns"),
        // 发布是独立动作
        act: Some("publish"),
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/namespaces/{ns}/policies/{id}/rollback",
        obj: "policy",
        scope: Some("ns"),
        // 回滚 = 用历史内容重新发布
        act: Some("publish"),
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/namespaces/{ns}/policies/{id}/disable",
        obj: "policy",
        scope: Some("ns"),
        act: None,
    },
    // 灰度冻结是止损动作，跟「改策略」同一档权限：能改灰度的人就该能停它
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/gray-freeze",
        obj: "policy",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::POST,
        path: "/api/v1/namespaces/{ns}/gray-freeze",
        obj: "policy",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::DELETE,
        path: "/api/v1/namespaces/{ns}/gray-freeze",
        obj: "policy",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/policies/{id}/versions",
        obj: "policy",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/services",
        obj: "policy",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::GET,
        path: "/api/v1/namespaces/{ns}/services/{id}/effective",
        obj: "policy",
        scope: Some("ns"),
        act: None,
    },
    // 服务管理：谁配策略谁管目标，权限面与 policy 一致
    Rule {
        method: Method::PUT,
        path: "/api/v1/namespaces/{ns}/services/{id}",
        obj: "policy",
        scope: Some("ns"),
        act: None,
    },
    Rule {
        method: Method::DELETE,
        path: "/api/v1/namespaces/{ns}/services/{id}",
        obj: "policy",
        scope: Some("ns"),
        act: None,
    },
];

/// HTTP 方法 → 动作。认不出的方法不参与授权（路由本身也不会受理）。
fn act_of(method: &Method) -> Option<&'static str> {
    match *method {
        Method::GET | Method::HEAD => Some("read"),
        Method::POST | Method::PUT | Method::PATCH => Some("write"),
        Method::DELETE => Some("delete"),
        _ => None,
    }
}

fn rule_for(method: &Method, path: &str) -> Option<&'static Rule> {
    RULES
        .iter()
        .find(|rule| rule.method == *method && rule.path == path)
}

/// 一次判定需要的信息，**在进入 async 之前全部取成 owned 值**。
///
/// 不在 async 块里持有对请求的借用：那会让整个中间件 future 不是 `Send`，
/// 而 axum 的 `layer` 要求 `Service: Send + Sync`。
pub(super) struct Target {
    act: &'static str,
    rule: &'static Rule,
    params: Vec<(String, String)>,
}

/// 从路由模板与真实路径里解出参数。
///
/// `matched` 形如 `/api/v1/namespaces/{ns}/configs`，`uri` 形如
/// `/api/v1/namespaces/01a2.../configs`；逐段对齐后取出花括号里的值。
/// 取值不做百分号解码——当前用到的路径参数都是 id / key，不含需要转义的字符。
fn parse_params(matched: &str, uri: &str) -> Vec<(String, String)> {
    let path = uri.split('?').next().unwrap_or(uri);
    let template: Vec<&str> = matched.split('/').collect();
    let actual: Vec<&str> = path.split('/').collect();

    // 从**尾部**对齐：`nest` 之后内层拿到的 URI 已经去掉了挂载前缀
    // （`/api/v1/namespaces/x/configs` → `/namespaces/x/configs`），头部段数不等，
    // 按尾部匹配到第一处字面段不一致为止
    let mut ti = template.len();
    let mut ai = actual.len();
    let mut out: Vec<(String, String)> = Vec::new();
    while ti > 0 && ai > 0 {
        ti -= 1;
        ai -= 1;
        let (t, a) = (template[ti], actual[ai]);
        if let Some(name) = t
            .strip_prefix('{')
            .and_then(|inner| inner.strip_suffix('}'))
        {
            out.push((name.to_string(), a.to_string()));
        } else if t != a {
            break;
        }
    }
    out.reverse();
    out
}

impl Target {
    /// 路由没在权限表里（探针、登出、会话查询）返回 `None`：只要有有效凭据就够。
    pub(super) fn from_request(req: &axum::extract::Request) -> Option<Self> {
        let matched = req
            .extensions()
            .get::<axum::extract::MatchedPath>()?
            .as_str()
            .to_string();
        let rule = rule_for(req.method(), &matched)?;
        // 显式指定的动作优先：同一 HTTP 方法可能对应不同动作（POST 发布 vs POST 新建）
        let act = rule.act.or_else(|| act_of(req.method()))?;
        // 从 `MatchedPath` 的模板里解出路径参数，而不是读 `RawPathParams`：
        // 中间件跑在路由匹配之后、参数写进请求 extensions 之前，那里取不到
        let params = parse_params(&matched, req.uri().path());
        Some(Self { act, rule, params })
    }

    fn param(&self, name: &str) -> Option<&str> {
        self.params
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    }
}

/// 判定失败的原因。只区分「看不到」与「内部错误」两种，
/// 越权和不存在用同一个响应——不泄漏资源存在性。
pub(super) enum Denied {
    /// 没有绑定、角色不够、或路径参数缺失：一律当作「不存在」
    NotFound,
    /// 授权查询本身失败
    Internal,
}

impl Denied {
    pub(super) fn into_response(self) -> Response {
        match self {
            Self::NotFound => error_response(StatusCode::NOT_FOUND, "not_found", "路径不存在"),
            Self::Internal => error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "auth_error",
                "授权查询失败",
            ),
        }
    }
}

/// 判定通过返回 `Ok(())`。
pub(super) async fn check(ctx: &Ctx, actor: &Actor, target: &Target) -> Result<(), Denied> {
    // 作用域决定 dom：系统级用 `*`，空间级用空间 id
    let (roles, dom) = match target.rule.scope {
        None => (
            system_roles(ctx, actor).await?,
            xdsd_store::rbac::SYSTEM_DOMAIN.to_string(),
        ),
        Some(param) => {
            let Some(namespace_id) = target.param(param) else {
                // 路径里没有这个参数：路由表写错了，按无权处理而不是放行
                return Err(Denied::NotFound);
            };
            let roles = match actor.user_id.as_deref() {
                Some(user_id) => {
                    match xdsd_store::rbac::namespace_role_keys(ctx.db(), user_id, namespace_id)
                        .await
                    {
                        Ok(roles) => roles,
                        Err(err) => {
                            tracing::error!(error = %err, "查空间角色失败");
                            return Err(Denied::Internal);
                        }
                    }
                }
                // CLI 通道没有账号，按内置管理员处理——与系统级分支保持一致，
                // 否则本机 CLI 连自己建的配置都改不了
                None if actor.kind == xdsd_store::auth::CLI_TOKEN_KIND => {
                    vec!["admin".to_string()]
                }
                None => Vec::new(),
            };
            // 系统角色也参与判定：矩阵里内置角色的 dom 是 `*`，本意就是「在任何域
            // 都生效」。只查空间绑定会让系统管理员在自己没被加进去的空间里失去全部
            // 权限——而空间列表又对管理员返回全部，两边矛盾（能看到、点进去 404）。
            //
            // 这也顺带解决了「新建空间没有任何成员，永远没人能加第一个成员」的互锁：
            // 系统管理员天然能进去做第一次授权。
            let mut roles = roles;
            roles.extend(system_roles(ctx, actor).await?);
            (roles, namespace_id.to_string())
        }
    };

    // 没有绑定 = 与这个作用域无关：对外就是「不存在」
    if roles.is_empty() {
        return Err(Denied::NotFound);
    }
    // 多个角色取并集：任意一个允许就通过
    if ctx
        .authorizer()
        .allows_any(&roles, &dom, target.rule.obj, target.act)
    {
        Ok(())
    } else {
        Err(Denied::NotFound)
    }
}

/// 系统级角色。
///
/// CLI 通道没有账号，按系统级管理员处理（理由见模块文档）。
async fn system_roles(ctx: &Ctx, actor: &Actor) -> Result<Vec<String>, Denied> {
    let Some(user_id) = actor.user_id.as_deref() else {
        // CLI 通道没有账号，按内置管理员处理（理由见模块文档）
        return if actor.kind == xdsd_store::auth::CLI_TOKEN_KIND {
            Ok(vec!["admin".to_string()])
        } else {
            Ok(Vec::new())
        };
    };
    match xdsd_store::rbac::system_role_keys(ctx.db(), user_id).await {
        Ok(roles) => Ok(roles),
        Err(err) => {
            tracing::error!(error = %err, "查系统级角色失败");
            Err(Denied::Internal)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 每条业务路由都必须登记，否则等于没有权限校验。
    ///
    /// 按 **(方法, 路径)** 粒度断言：同一个路径可能「读开放、写要权限」
    /// （`/namespaces` 就是：列出按绑定过滤，创建要系统级 `namespace:write`）。
    #[test]
    fn every_business_route_is_registered() {
        // 注意 `/healthz`、`/readyz` 不在这两个清单里：它们挂在根路径、连
        // `require_auth` 都不经过（只过 `require_host`），属于探针而非业务路由。

        // 只要登录就够的路由（探针、登出、会话查询、自助偏好、按绑定过滤的列表）
        let open = [
            (Method::GET, "/api/v1/ping"),
            (Method::POST, "/api/v1/auth/logout"),
            (Method::GET, "/api/v1/auth/session"),
            (Method::PUT, "/api/v1/auth/settings/{key}"),
            (Method::DELETE, "/api/v1/auth/settings/{key}"),
            (Method::GET, "/api/v1/namespaces"),
            // 首页汇总在 handler 内按每个空间的权限过滤，见模块文档
            (Method::GET, "/api/v1/dashboard"),
        ];
        let business = [
            (Method::GET, "/api/v1/auth/cli"),
            (Method::POST, "/api/v1/auth/cli"),
            (Method::DELETE, "/api/v1/auth/cli/{id}"),
            (Method::POST, "/api/v1/auth/cli/ack"),
            (Method::GET, "/api/v1/users"),
            (Method::POST, "/api/v1/users"),
            (Method::DELETE, "/api/v1/users/{key}"),
            (Method::POST, "/api/v1/users/{key}/password"),
            (Method::POST, "/api/v1/users/{key}/state"),
            (Method::POST, "/api/v1/namespaces"),
            (Method::PATCH, "/api/v1/namespaces/{id}"),
            (Method::DELETE, "/api/v1/namespaces/{id}"),
            (Method::DELETE, "/api/v1/namespaces/{id}/force"),
            (Method::GET, "/api/v1/namespaces/{id}/deletion"),
            (Method::GET, "/api/v1/namespaces/{ns}/configs"),
            (Method::POST, "/api/v1/namespaces/{ns}/configs"),
            (Method::POST, "/api/v1/namespaces/{ns}/configs/preview"),
            (Method::GET, "/api/v1/namespaces/{ns}/configs/{id}"),
            (Method::DELETE, "/api/v1/namespaces/{ns}/configs/{id}"),
            (Method::PUT, "/api/v1/namespaces/{ns}/configs/{id}"),
            (Method::POST, "/api/v1/namespaces/{ns}/configs/{id}/window"),
            (Method::GET, "/api/v1/namespaces/{ns}/configs/{id}/versions"),
            (
                Method::GET,
                "/api/v1/namespaces/{ns}/configs/{id}/versions/{version}",
            ),
            (Method::GET, "/api/v1/namespaces/{ns}/configs/{id}/diff"),
            (
                Method::POST,
                "/api/v1/namespaces/{ns}/configs/{id}/rollback",
            ),
            (Method::GET, "/api/v1/namespaces/{ns}/combined"),
            (Method::POST, "/api/v1/namespaces/{ns}/combined"),
            (Method::GET, "/api/v1/namespaces/{ns}/combined/{id}"),
            (Method::DELETE, "/api/v1/namespaces/{ns}/combined/{id}"),
            (Method::PUT, "/api/v1/namespaces/{ns}/combined/{id}"),
            (
                Method::POST,
                "/api/v1/namespaces/{ns}/combined/{id}/disable",
            ),
            (
                Method::GET,
                "/api/v1/namespaces/{ns}/combined/{id}/resolved",
            ),
            (Method::GET, "/api/v1/namespaces/{ns}/members"),
            (Method::POST, "/api/v1/namespaces/{ns}/members"),
            (Method::DELETE, "/api/v1/namespaces/{ns}/members/{user}"),
            (Method::PUT, "/api/v1/namespaces/{ns}/members/{user}/roles"),
            (Method::GET, "/api/v1/namespaces/{ns}/roles"),
            (Method::POST, "/api/v1/namespaces/{ns}/roles"),
            (Method::PUT, "/api/v1/namespaces/{ns}/roles/{id}/policies"),
            (Method::DELETE, "/api/v1/namespaces/{ns}/roles/{id}"),
            (Method::PUT, "/api/v1/users/{key}/roles"),
            (Method::GET, "/api/v1/namespaces/{ns}/secrets"),
            (Method::POST, "/api/v1/namespaces/{ns}/secrets"),
            (Method::GET, "/api/v1/namespaces/{ns}/secrets/{id}"),
            (Method::DELETE, "/api/v1/namespaces/{ns}/secrets/{id}"),
            (Method::PUT, "/api/v1/namespaces/{ns}/secrets/{id}"),
            (Method::GET, "/api/v1/namespaces/{ns}/tokens"),
            (Method::POST, "/api/v1/namespaces/{ns}/tokens"),
            (Method::DELETE, "/api/v1/namespaces/{ns}/tokens/{id}"),
            (Method::GET, "/api/v1/webhook-hooks"),
            (Method::POST, "/api/v1/webhook-hooks"),
            (Method::PUT, "/api/v1/webhook-hooks/{id}"),
            (Method::DELETE, "/api/v1/webhook-hooks/{id}"),
            (Method::POST, "/api/v1/webhook-hooks/{id}/test"),
            (Method::POST, "/api/v1/webhook-hooks/{id}/secret"),
            (Method::POST, "/api/v1/webhook-hooks/{id}/state"),
            (Method::GET, "/api/v1/webhook-hooks/{id}/deliveries"),
            (
                Method::POST,
                "/api/v1/webhook-hooks/{id}/deliveries/{delivery_id}/retry",
            ),
            (Method::GET, "/api/v1/namespaces/{ns}/policies"),
            (Method::POST, "/api/v1/namespaces/{ns}/policies"),
            (Method::GET, "/api/v1/namespaces/{ns}/policies/{id}"),
            (Method::DELETE, "/api/v1/namespaces/{ns}/policies/{id}"),
            (Method::PUT, "/api/v1/namespaces/{ns}/policies/{id}/draft"),
            (
                Method::DELETE,
                "/api/v1/namespaces/{ns}/policies/{id}/draft",
            ),
            (
                Method::POST,
                "/api/v1/namespaces/{ns}/policies/{id}/preview",
            ),
            (
                Method::POST,
                "/api/v1/namespaces/{ns}/policies/{id}/publish",
            ),
            (
                Method::POST,
                "/api/v1/namespaces/{ns}/policies/{id}/rollback",
            ),
            (
                Method::POST,
                "/api/v1/namespaces/{ns}/policies/{id}/disable",
            ),
            (
                Method::GET,
                "/api/v1/namespaces/{ns}/policies/{id}/versions",
            ),
            (Method::GET, "/api/v1/namespaces/{ns}/services"),
            (Method::PUT, "/api/v1/namespaces/{ns}/services/{id}"),
            (Method::DELETE, "/api/v1/namespaces/{ns}/services/{id}"),
            (
                Method::GET,
                "/api/v1/namespaces/{ns}/services/{id}/effective",
            ),
            (
                Method::GET,
                "/api/v1/namespaces/{ns}/services/{id}/push-results",
            ),
            (Method::GET, "/api/v1/namespaces/{ns}/timeline"),
        ];
        for (method, path) in open {
            assert!(
                rule_for(&method, path).is_none(),
                "{method} {path} 不该出现在权限表里（它只要登录）"
            );
        }
        for (method, path) in business {
            assert!(
                rule_for(&method, path).is_some(),
                "{method} {path} 没有登记权限要求"
            );
        }
    }

    #[test]
    fn acts_follow_http_method() {
        assert_eq!(act_of(&Method::GET), Some("read"));
        assert_eq!(act_of(&Method::POST), Some("write"));
        assert_eq!(act_of(&Method::DELETE), Some("delete"));
        // 认不出的方法不参与授权
        assert_eq!(act_of(&Method::OPTIONS), None);
    }
}
