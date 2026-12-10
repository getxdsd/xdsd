//! 管理 HTTP 面：路由、状态、探针、中间件与错误体。

pub(super) mod audits;
pub(super) mod auth;
pub(super) mod authorize;
pub(super) mod availability;
pub(super) mod avatar;
pub(super) mod badge;
pub(super) mod cli;
pub(super) mod combined;
pub(super) mod configs;
pub(super) mod dashboard;
pub(super) mod etag;
pub(super) mod gray;
pub(super) mod instance_events;
pub(super) mod instances;
pub(super) mod metrics;
pub(super) mod namespaces;
pub(super) mod policy;
pub(super) mod push_results;
pub(super) mod roles;
pub(super) mod secrets;
pub(super) mod server;
pub(super) mod settings;
pub(super) mod stats;
pub(super) mod timeline;
pub(super) mod tokens;
pub(super) mod ui;
pub(super) mod users;
pub(super) mod webhook_hooks;
pub(super) mod ws;

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use prometheus_client::metrics::gauge::Gauge;
use prometheus_client::registry::Registry;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::Duration;

/// 设置变更的推送去抖窗口。
///
/// 10s 够合并「改完标题接着关推送」这类连续操作，又不至于让另一端的界面等得离谱。
const SETTINGS_PUSH_DEBOUNCE: Duration = Duration::from_secs(10);

use crate::metrics::Metrics;
use xdsd_store::rbac::Authorizer;

/// 从请求上下文构造审计来源。中间件保证 `Actor` 总在扩展里，
/// `None` 只出现在测试直连的调用里，落 `unknown`。
pub(crate) fn audit_meta(actor: Option<&auth::Actor>) -> xdsd_store::audit::Meta {
    actor
        .map(|a| a.audit_meta())
        .unwrap_or_else(|| xdsd_store::audit::Meta {
            actor: "unknown".to_string(),
            client_ip: None,
        })
}

/// 监听地址（各面都绑 `0.0.0.0`）。
pub use crate::utils::bind_addr;

/// 两个面共享的状态。
#[derive(Clone)]
pub struct Ctx {
    ready: Arc<AtomicBool>,
    registry: Arc<Registry>,
    metrics: Arc<Metrics>,
    hosts: HostPolicy,
    db: xdsd_store::Db,
    authorizer: Arc<Authorizer>,
    /// 配置变更事件发布器。`None` = 不发布（只出现在不关心订阅的测试里）。
    config_events: Option<Arc<xdsd_store::redis::config_events::Publisher>>,
    /// 删除空间时的注册数据清场通道。`None` = 进程内没有 Redis 连接（测试）。
    /// ctl 只拿这个 store 类型，不直接碰 redis 客户端与连接串。
    purge: Option<Arc<xdsd_store::redis::purge::Channel>>,
    /// 进程内资源集索引。删除空间时要观测「数据面是否已经把它推空」。
    /// `None` = 进程内没有刷新器（测试直连路由时），跳过等待。
    hub: Option<Arc<crate::xds::Hub>>,
    /// 刷新循环的信号源：管理面改了库就喊一声，别让它定时去问数据库。
    signals: Arc<crate::xds::Signals>,
    /// 实例注册表连接（Redis）：只给「实例列表」这类只读查询用。
    /// `None` = 进程内没有 Redis（测试直连路由时），相应接口回 503。
    ///
    /// 与上面那个 prometheus `registry` 不是一回事：那个是指标注册表。
    instance_registry: Option<Arc<tokio::sync::Mutex<xdsd_store::redis::registry::Registry>>>,
    /// 是否挂载内嵌的 Web UI（`--ui`）。关掉时二进制不暴露任何静态路由。
    ui: bool,
    /// 推送总线（进程内）：所有主动发给浏览器的帧都从这里走。
    /// 进程级单例，不进构造参数——它没有外部依赖。
    events: Arc<ws::Events>,
    /// 在线连接登记表：人员列表的在线标记靠它，上下线变化经由上面的总线广播。
    online: Arc<ws::Online>,
    /// 登录限速器。`None` = 进程内没有 Redis（测试直连路由），限速按不可用处理。
    rate_limit: Option<Arc<xdsd_store::redis::rate_limit::Limiter>>,
    /// Webhook 通知器：触发点入队、后台任务投递共用。
    webhooks: Arc<crate::xds::Notifier>,
}

impl Ctx {
    pub fn new(
        hosts: HostPolicy,
        db: xdsd_store::Db,
        authorizer: Arc<Authorizer>,
        config_events: Option<Arc<xdsd_store::redis::config_events::Publisher>>,
        purge: Option<Arc<xdsd_store::redis::purge::Channel>>,
        hub: Option<Arc<crate::xds::Hub>>,
        signals: Arc<crate::xds::Signals>,
        instance_registry: Option<Arc<tokio::sync::Mutex<xdsd_store::redis::registry::Registry>>>,
        webhook_queue: Option<Arc<xdsd_store::redis::webhook_queue::WebhookQueue>>,
    ) -> Self {
        let mut registry = Registry::default();
        let build_info = Gauge::<i64, AtomicI64>::default();
        build_info.set(1);
        registry.register("xdsd_build_info", "构建信息，值恒为 1", build_info);

        let metrics = Arc::new(Metrics::default());
        metrics.register(&mut registry);
        // 同一份指标给「不持有 Ctx」的地方用（中间件、刷新循环、panic hook），
        // 顺带记下启动时刻，「自启动以来」才有意义
        crate::metrics::install(&metrics);
        // 数据库错误：store 只负责通知，代码归类与记账都在这里（分层方向不能反）
        xdsd_store::set_db_error_hook(|err| {
            crate::metrics::record_error("db", xdsd_store::db_error_code(err), "store", None);
        });
        // Redis 往返耗时：store 只负责计时与回调，指标名与分桶在本层决定
        xdsd_store::redis::set_observer(crate::metrics::observe_redis);

        // 总线先建：在线表上下线时要往它发 presence
        let events = Arc::new(ws::Events::default());
        let online = Arc::new(ws::Online::new(events.clone()));

        // Webhook 通知器：触发点拿它入队，后台投递任务从 ctx 拿引用跑循环
        let webhooks = Arc::new(crate::xds::Notifier::new(
            db.clone(),
            metrics.clone(),
            webhook_queue,
        ));

        Self {
            ready: Arc::new(AtomicBool::new(false)),
            registry: Arc::new(registry),
            metrics,
            hosts,
            db,
            authorizer,
            config_events,
            purge,
            hub,
            signals,
            instance_registry,
            ui: false,
            events,
            online,
            rate_limit: None,
            webhooks,
        }
    }

    /// 打开内嵌 UI。
    ///
    /// 默认关闭：`--ui` 是唯一开关，不带它启动的二进制里不该有任何静态路由。
    #[must_use]
    pub fn with_ui(mut self, ui: bool) -> Self {
        self.ui = ui;
        self
    }

    /// UI 是否挂载。
    pub(crate) fn ui(&self) -> bool {
        self.ui
    }

    /// 装上登录限速器。
    ///
    /// 单独一个方法而不是塞进 `new`：没有 Redis 的测试不调它，限速就按「不可用」
    /// 处理（放行），不必为了构造 `Ctx` 去起一个 Redis。
    pub fn with_rate_limit(mut self, limiter: Arc<xdsd_store::redis::rate_limit::Limiter>) -> Self {
        self.rate_limit = Some(limiter);
        self
    }

    /// 登录限速器；没有 Redis 时是 `None`。
    pub(crate) fn rate_limit(&self) -> Option<&Arc<xdsd_store::redis::rate_limit::Limiter>> {
        self.rate_limit.as_ref()
    }

    /// 装上实例注册表连接（测试用）。
    ///
    /// 徽章的「实例占比」要从快照数实例、从 Redis 读探测结果；不装时那一路回 `n/a`。
    #[cfg(test)]
    pub fn with_instance_registry(
        mut self,
        registry: Arc<tokio::sync::Mutex<xdsd_store::redis::registry::Registry>>,
    ) -> Self {
        self.instance_registry = Some(registry);
        self
    }

    /// 实例注册表连接；没有 Redis 时是 `None`。
    pub(crate) fn instance_registry(
        &self,
    ) -> Option<&Arc<tokio::sync::Mutex<xdsd_store::redis::registry::Registry>>> {
        self.instance_registry.as_ref()
    }

    /// 推送总线：任何「要告诉浏览器」的事都往这里发。
    pub(crate) fn events(&self) -> &Arc<ws::Events> {
        &self.events
    }

    /// 在线登记表。
    pub(crate) fn online(&self) -> &Arc<ws::Online> {
        &self.online
    }

    /// 告诉所有连着的浏览器「设置变了」：不带内容，它们自己重读。
    ///
    /// 去抖 [`SETTINGS_PUSH_DEBOUNCE`]：连着改几项只推一次。
    pub(crate) fn notify_settings_changed(&self) {
        self.events
            .publish_debounced("settings.changed", SETTINGS_PUSH_DEBOUNCE);
    }

    /// 通知刷新循环对账管理面变更（空间、策略、服务目录或推送闸门）。
    ///
    /// 当前每个进程只有一条刷新循环；`notify_one` 会保留唤醒许可，避免刷新循环忙碌时丢信号。
    pub(crate) fn admin_changed(&self) {
        self.signals.admin.notify_one();
    }

    /// 数据库句柄（鉴权、后续业务接口用）。
    pub(crate) fn db(&self) -> &xdsd_store::Db {
        &self.db
    }

    /// Webhook 通知器：管理写接口在成功后调它发事件；投递任务持有同一实例。
    pub(crate) fn webhooks(&self) -> Arc<crate::xds::Notifier> {
        Arc::clone(&self.webhooks)
    }

    /// 已装载的角色矩阵。
    pub(crate) fn authorizer(&self) -> &Authorizer {
        &self.authorizer
    }

    /// 就绪后才允许 `/readyz` 返回 200。
    pub fn mark_ready(&self) {
        self.ready.store(true, Ordering::SeqCst);
    }

    pub fn mark_not_ready(&self) {
        self.ready.store(false, Ordering::SeqCst);
    }

    fn is_ready(&self) -> bool {
        self.ready.load(Ordering::SeqCst)
    }

    /// 指标注册表（`metrics` 面编码用）。
    pub(crate) fn registry(&self) -> &Registry {
        &self.registry
    }

    /// 与 gRPC 面、刷新循环共享的指标句柄。
    pub fn metrics(&self) -> Arc<Metrics> {
        self.metrics.clone()
    }

    /// 清场通道；没有 Redis 连接时是 `None`。
    pub(crate) fn purge_channel(&self) -> Option<Arc<xdsd_store::redis::purge::Channel>> {
        self.purge.clone()
    }

    /// 进程内资源集索引；没有刷新器时是 `None`。
    pub(crate) fn hub(&self) -> Option<&Arc<crate::xds::Hub>> {
        self.hub.as_ref()
    }

    /// 通知「这个空间的配置变了」：`Config.Watch` 的订阅者去重读 + webhook
    /// 发一条 `config.updated`。subject 是配置/组合/secret 的 key（删除前拿不到
    /// key 时用 id 顶上，事件体里带 action 说明动作）。
    ///
    /// 发不出去只告警：事件丢了订阅方会晚一点收敛（30 秒兜底重读）， webhook
    /// 丢了本就是尽力而为——写操作本身是成功的，不能因为通知失败把它判成失败。
    pub(crate) async fn notify_config_changed(
        &self,
        namespace_id: &str,
        subject: Option<&str>,
        action: &'static str,
    ) {
        if let Some(publisher) = self.config_events.as_ref()
            && let Err(err) = publisher.publish(namespace_id).await
        {
            tracing::warn!(error = %err, namespace = %namespace_id, "配置变更事件发布失败，订阅方将靠定时兜底收敛");
        }
        self.webhooks
            .notify(
                namespace_id,
                xdsd_core::webhook::EventKind::ConfigUpdated,
                subject,
                serde_json::json!({ "action": action }),
            )
            .await;
    }
}

/// Host 白名单，防 DNS rebinding。未配置时只放行本机名。
#[derive(Clone)]
pub struct HostPolicy {
    allowed: Vec<String>,
}

impl HostPolicy {
    pub fn from_env() -> Self {
        match std::env::var("XDSD_ALLOWED_HOSTS") {
            // 显式配置：按逗号切分，空白名单 → 一律拒绝
            Ok(value) => Self {
                allowed: value
                    .split(',')
                    .map(|item| item.trim().to_ascii_lowercase())
                    .filter(|item| !item.is_empty())
                    .collect(),
            },
            // 未配置：只放行本机（开发与容器内探针的常态）
            Err(_) => Self {
                allowed: ["localhost", "127.0.0.1", "::1"]
                    .into_iter()
                    .map(str::to_owned)
                    .collect(),
            },
        }
    }

    fn allows(&self, hostname: &str) -> bool {
        let hostname = hostname.to_ascii_lowercase();
        self.allowed.iter().any(|item| item == &hostname)
    }

    /// 生效的白名单（用于启动摘要）。
    pub fn allowed(&self) -> &[String] {
        &self.allowed
    }
}

/// `/healthz`：进程活着就返回 200。
pub(crate) async fn healthz() -> StatusCode {
    StatusCode::OK
}

/// `/readyz`：依赖就绪才返回 200，否则 503。
pub(crate) async fn readyz(State(ctx): State<Ctx>) -> StatusCode {
    if ctx.is_ready() {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    }
}

/// 未注册路径统一 404。
pub(crate) async fn not_found() -> Response {
    error_response(StatusCode::NOT_FOUND, "not_found", "路径不存在")
}

/// 鉴权中间件：`Authorization: Bearer <token>`，校验通过后把 [`auth::Actor`] 放进请求扩展。
///
/// 401 = 没认出来（无令牌 / 令牌无效 / 过期 / 吊销）；403 留给「认出来了但不许」：
/// 目前只有一种——来源地址不在该凭据允许的网段内。
///
/// **来源地址取的是 TCP 对端**（`ConnectInfo`），不读 `X-Forwarded-For`：
/// 那个头可以随便写。ctl 前面挂反代时对端恒为反代自己，网段白名单会失效，
/// 所以部署上要求管理面直连。
pub(crate) async fn require_auth(State(ctx): State<Ctx>, mut req: Request, next: Next) -> Response {
    // 两种载体读同一张会话表：浏览器给 Cookie，CLI/CI 给 Bearer。
    // Cookie 优先——浏览器不会同时带两个，CLI 也不会带 Cookie。
    let raw = auth::session_token_from(req.headers())
        .or_else(|| {
            req.headers()
                .get(header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "))
                .map(|value| value.trim().to_string())
        })
        .unwrap_or_default();

    let Some(token) = xdsd_store::auth::Token::parse(&raw) else {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "缺少或格式错误的凭据",
        );
    };
    let client_ip = req
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip());

    match xdsd_store::auth::authenticate(ctx.db(), &token).await {
        Ok(Some(authenticated)) => {
            // 只有限定网段的凭据才判断；**取不到来源地址一律拒绝**（fail closed）
            if !authenticated.allowed_cidrs.is_empty() {
                let allowed = client_ip.is_some_and(|ip| {
                    xdsd_store::auth::ip_allowed(ip, &authenticated.allowed_cidrs)
                });
                if !allowed {
                    tracing::warn!(
                        client_ip = ?client_ip,
                        kind = %authenticated.kind,
                        "来源地址不在该凭据允许的网段内"
                    );
                    return error_response(
                        StatusCode::FORBIDDEN,
                        "ip_not_allowed",
                        "来源地址不在该凭据允许的网段内",
                    );
                }
            }

            let actor = auth::Actor::from_authenticated(authenticated, client_ip);
            req.extensions_mut().insert(actor.clone());

            // 认证之后立刻判权限：业务路由不在权限表里就只要求「已登录」，
            // 在表里则按「角色 × 对象 × 动作」判定，越权回 404
            if let Some(target) = authorize::Target::from_request(&req)
                && let Err(denied) = authorize::check(&ctx, &actor, &target).await
            {
                return denied.into_response();
            }
            next.run(req).await
        }
        Ok(None) => error_response(StatusCode::UNAUTHORIZED, "unauthorized", "令牌无效或已过期"),
        Err(err) => {
            tracing::error!(error = %err, "鉴权查询失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "auth_error",
                "鉴权查询失败",
            )
        }
    }
}

/// 校验 `Host` 头是否在白名单内。
pub(crate) async fn require_host(State(ctx): State<Ctx>, req: Request, next: Next) -> Response {
    let host = req
        .headers()
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default();
    let hostname = match host.rsplit_once(':') {
        Some((name, _port)) => name,
        None => host,
    };

    if ctx.hosts.allows(hostname) {
        next.run(req).await
    } else {
        error_response(StatusCode::BAD_REQUEST, "bad_host", "Host 不在白名单内")
    }
}

/// 统一的 JSON 错误体。
pub(crate) fn error_response(status: StatusCode, code: &str, message: impl AsRef<str>) -> Response {
    // 走 serde 而不是手拼：message 里可能带引号/反斜杠（数据库错误文本就常有），
    // 手拼会拼出非法 JSON
    let body = serde_json::json!({
        "error": { "code": code, "message": message.as_ref() }
    });
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::error_response;
    use axum::http::StatusCode;
    use http_body_util::BodyExt;

    /// 错误体必须是合法 JSON。数据库错误文本里常带引号（约束名、标识符），
    /// 手拼字符串会拼坏——这条钉死「走序列化」这件事。
    #[tokio::test]
    async fn error_body_survives_quotes_in_message() {
        let response = error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "store_error",
            r#"duplicate key value violates unique constraint "xdsd_configs_key""#,
        );
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读响应失败")
            .to_bytes();
        let json: serde_json::Value =
            serde_json::from_slice(&bytes).expect("错误体必须是合法 JSON");
        assert_eq!(json["error"]["code"], "store_error");
        assert!(
            json["error"]["message"]
                .as_str()
                .unwrap_or_default()
                .contains("xdsd_configs_key"),
            "message 应完整带回原因：{json}"
        );
    }
}
