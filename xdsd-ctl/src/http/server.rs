//! 管理面：`/api/v1/*` 业务接口与探针。
//!
//! `/api/badge/*` 之后挂在这里，免鉴权。

use super::error_response;
use axum::Router;
use axum::http::StatusCode;
use axum::middleware;
use axum::routing::{delete, get, post, put};
use tokio::task::JoinHandle;
use tower_http::catch_panic::CatchPanicLayer;
use tracing::{error, info};

use super::auth::{
    change_password, clear_setting, delete_avatar, list_sessions, login, logout, logout_all,
    put_avatar, revoke_session, session, set_setting, token, totp_confirm, totp_disable,
    totp_login, totp_regenerate_recovery, totp_start, totp_status, update_profile, ws_ticket,
};
use super::{
    Ctx, audits, availability, avatar, badge, cli, combined, configs, dashboard, etag, gray,
    healthz, instance_events, instances, metrics, namespaces, not_found, policy, push_results,
    readyz, require_auth, require_host, roles, secrets, settings, stats, timeline, tokens, ui,
    users, webhook_hooks, ws,
};

/// 管理 HTTP API 与 Web UI 的端口。
pub const BIND_PORT: u16 = 15001;

/// 基础路径前缀。
pub const API_PREFIX: &str = "/api/v1";

fn router(ctx: Ctx) -> Router {
    // 免鉴权列表
    let public = Router::new()
        .route("/auth/login", post(login))
        // 登录第二阶段与两步验证绑定：这段时间调用方手里只有票据或还没有会话，
        // 身份在 handler 里自己解析（票据 / 会话都收）
        .route("/auth/login/totp", post(totp_login))
        .route("/auth/totp/start", post(totp_start))
        .route("/auth/totp/confirm", post(totp_confirm))
        .route("/auth/token", post(token))
        .route("/avatar/{name}", get(avatar::serve))
        .route("/settings/public", get(settings::public_values));

    // 受保护列表
    let guarded = Router::new()
        .route("/ping", get(ping))
        .route("/auth/logout", post(logout))
        // 退出所有设备：批量吊销自己名下全部会话（会话列表旁边那个按钮）
        .route("/auth/logout-all", post(logout_all))
        .route("/auth/session", get(session))
        // 本人的会话：列出来、下线某一条（只看自己的，路径里没有账号参数）
        .route("/auth/sessions", get(list_sessions))
        .route("/auth/sessions/{id}", delete(revoke_session))
        .route("/auth/ws-ticket", get(ws_ticket))
        .route(
            "/auth/settings/{key}",
            put(set_setting).delete(clear_setting),
        )
        .route("/auth/profile", put(update_profile))
        .route("/auth/avatar", put(put_avatar).delete(delete_avatar))
        .route("/auth/password", post(change_password))
        // 两步验证：查看状态、解绑、重生成恢复码（绑定入口在免鉴权列表里）
        .route("/auth/totp", get(totp_status).delete(totp_disable))
        .route("/auth/totp/recovery", post(totp_regenerate_recovery))
        .route("/auth/cli", get(cli::list).post(cli::create))
        .route("/auth/cli/{id}", delete(cli::revoke))
        .route("/auth/cli/ack", post(cli::ack))
        .route("/users", get(users::list).post(users::create))
        .route("/users/{key}", delete(users::delete))
        .route("/users/{key}/password", post(users::set_password))
        .route("/users/{key}/state", post(users::set_state))
        // 重置某人的两步验证：设备与恢复码都丢了时的唯一出路（管理员专属，写审计）
        .route("/users/{key}/totp", delete(users::reset_totp))
        // 解除登录锁定：失败次数清零，运维当场能做的唯一动作
        .route("/users/{key}/unlock", post(users::unlock))
        // 系统角色：整体替换（界面上是勾选框，提交即最终态）
        .route("/users/{key}/roles", axum::routing::put(users::set_roles))
        .route("/dashboard", get(dashboard::summary))
        // 运行状况：内存指标的全局视图（与 `/metrics` 同源，控制台不用装 Prometheus）
        .route("/stats", get(stats::global))
        .route("/namespaces/{ns}/stats", get(stats::namespace))
        // 前端错误上报：只要已登录就能报自己的，不额外要权限
        .route("/client-events", post(stats::client_event))
        // 审计：系统级只读流水（按 audit:read 判权限，空间只是筛选条件）
        .route("/audits", get(audits::list))
        // 导出：同一套筛选条件，服务端翻页拼 CSV（前端只负责把 blob 存下来）
        .route("/audits/export", get(audits::export))
        // 空间：列出（按绑定过滤）与创建（系统级权限 + 自动绑定创建者为空间管理员）
        .route(
            "/namespaces",
            get(namespaces::list).post(namespaces::create),
        )
        .route(
            "/namespaces/{ns}/members",
            get(namespaces::list_members).post(namespaces::add_member),
        )
        .route(
            "/namespaces/{ns}/members/{user}",
            delete(namespaces::remove_member),
        )
        // 整体替换他在这个空间的角色：成员有多个角色时，这是唯一能精确去掉一个的入口
        .route(
            "/namespaces/{ns}/members/{user}/roles",
            axum::routing::put(namespaces::set_member_roles),
        )
        // 空间删除：计划删除（等数据面收敛）与强制删除（不等）。不可逆，审计在存储层写
        .route(
            "/namespaces/{id}",
            axum::routing::patch(namespaces::update).delete(namespaces::delete),
        )
        .route("/namespaces/{id}/force", delete(namespaces::force_delete))
        .route("/namespaces/{id}/deletion", get(namespaces::progress))
        // 空间级配置：路径里的 {ns} 是空间 id，权限判定用该空间的绑定
        .route(
            "/namespaces/{ns}/configs",
            get(configs::list).post(configs::create),
        )
        .route("/namespaces/{ns}/configs/preview", post(configs::preview))
        .route(
            "/namespaces/{ns}/configs/{id}",
            get(configs::get)
                .delete(configs::delete)
                .put(configs::update),
        )
        .route(
            "/namespaces/{ns}/configs/{id}/window",
            post(configs::set_window),
        )
        .route(
            "/namespaces/{ns}/configs/{id}/versions",
            get(configs::list_versions),
        )
        .route(
            "/namespaces/{ns}/configs/{id}/versions/{version}",
            get(configs::get_version),
        )
        .route("/namespaces/{ns}/configs/{id}/diff", get(configs::diff))
        .route(
            "/namespaces/{ns}/configs/{id}/rollback",
            post(configs::rollback),
        )
        // 组合配置：按 key 引用 base、按顺序拼接产出，直接生效无草稿
        .route(
            "/namespaces/{ns}/combined",
            get(combined::list).post(combined::create),
        )
        .route(
            "/namespaces/{ns}/combined/{id}",
            get(combined::get)
                .delete(combined::delete)
                .put(combined::update),
        )
        .route(
            "/namespaces/{ns}/combined/{id}/disable",
            post(combined::set_disabled),
        )
        .route(
            "/namespaces/{ns}/combined/{id}/resolved",
            get(combined::resolved),
        )
        // 密文：写入即封存，接口只回元数据；配置里用 `${{ secrets.<key> }}` 引用
        .route(
            "/namespaces/{ns}/secrets",
            get(secrets::list).post(secrets::create),
        )
        .route(
            "/namespaces/{ns}/secrets/{id}",
            get(secrets::get)
                .delete(secrets::delete)
                .put(secrets::update),
        )
        // 数据面凭证：签发 / 列表 / 吊销。明文只在签发响应里出现一次
        .route(
            "/namespaces/{ns}/tokens",
            get(tokens::list).post(tokens::issue),
        )
        .route("/namespaces/{ns}/tokens/{id}", delete(tokens::revoke))
        // Webhook 订阅者：事件通知。secret 只在创建与轮换的响应里出现一次
        // 策略配置：草稿/发布两态 + 版本历史 + 发布时展开，与业务配置分表
        .route(
            "/namespaces/{ns}/policies",
            get(policy::list).post(policy::create),
        )
        .route(
            "/namespaces/{ns}/policies/{id}",
            get(policy::get).delete(policy::delete),
        )
        .route(
            "/namespaces/{ns}/policies/{id}/draft",
            axum::routing::put(policy::save_draft).delete(policy::discard_draft),
        )
        .route(
            "/namespaces/{ns}/policies/{id}/preview",
            post(policy::preview),
        )
        .route(
            "/namespaces/{ns}/policies/{id}/publish",
            post(policy::publish),
        )
        .route(
            "/namespaces/{ns}/policies/{id}/rollback",
            post(policy::rollback),
        )
        .route(
            "/namespaces/{ns}/policies/{id}/disable",
            post(policy::set_disabled),
        )
        .route(
            "/namespaces/{ns}/policies/{id}/versions",
            get(policy::list_versions),
        )
        // 灰度冻结：自动冻结由回执触发，解除只能人工
        .route(
            "/namespaces/{ns}/gray-freeze",
            get(gray::get).post(gray::freeze).delete(gray::resume),
        )
        .route("/namespaces/{ns}/services", get(policy::list_services))
        // 实例：来自 Redis 注册快照，只读
        .route("/namespaces/{ns}/instances", get(instances::list))
        // 实例的历史事件：回答「为什么重启了三次」
        .route(
            "/namespaces/{ns}/instances/{key}/events",
            get(instance_events::list),
        )
        // 实例的在线与健康时长：按运行分段
        .route(
            "/namespaces/{ns}/instances/{key}/availability",
            get(instance_events::availability),
        )
        // 推送回执：排障第一问「上一个版本谁没收下、为什么」
        .route("/namespaces/{ns}/push-results", get(push_results::list))
        .route(
            "/namespaces/{ns}/services/{id}/push-results",
            get(push_results::list_service),
        )
        // 故障与变更时间线：聚合空间内可见的审计、推送、实例、可用性与 Webhook 记录
        .route("/namespaces/{ns}/timeline", get(timeline::list))
        // 可用性：列表页的 uptime 色带，一次取当前页所有服务
        .route("/namespaces/{ns}/availability", get(availability::list))
        // 空间自定义角色：策略由矩阵之外的 casbin 行承载，按空间域生效
        .route(
            "/namespaces/{ns}/roles",
            get(roles::list).post(roles::create),
        )
        .route(
            "/namespaces/{ns}/roles/{id}/policies",
            axum::routing::put(roles::set_policies),
        )
        .route(
            "/namespaces/{ns}/roles/{id}",
            axum::routing::delete(roles::delete),
        )
        .route(
            "/namespaces/{ns}/services/{id}",
            axum::routing::put(policy::update_service).delete(policy::delete_service),
        )
        .route(
            "/namespaces/{ns}/services/{id}/effective",
            get(policy::effective),
        )
        // 系统设置：读「定义 + 当前值」给设置页，写入按定义校验
        .route("/settings", get(settings::list))
        .route("/settings/{key}", put(settings::update))
        // 全局 webhook hook：设置页列表 + 新建/编辑/删除 + 模拟发送
        .route(
            "/webhook-hooks",
            get(webhook_hooks::list).post(webhook_hooks::create),
        )
        .route(
            "/webhook-hooks/{id}",
            put(webhook_hooks::update).delete(webhook_hooks::delete),
        )
        .route("/webhook-hooks/{id}/test", post(webhook_hooks::test))
        .route(
            "/webhook-hooks/{id}/secret",
            post(webhook_hooks::rotate_secret),
        )
        // 开关单独一个端点：列表行的开关只切状态，不回传整份配置
        .route("/webhook-hooks/{id}/state", post(webhook_hooks::set_state))
        // 投递记录：看最近投了什么、成没成、失败原因
        .route(
            "/webhook-hooks/{id}/deliveries",
            get(webhook_hooks::deliveries),
        )
        .route(
            "/webhook-hooks/{id}/deliveries/{delivery_id}/retry",
            post(webhook_hooks::retry_delivery),
        )
        // 计数放在鉴权外层：401/403 同样是证据（「一登录就 403」时这些数字才有用）
        .layer(middleware::from_fn_with_state(
            ctx.clone(),
            stats::count_requests,
        ))
        .layer(middleware::from_fn_with_state(ctx.clone(), require_auth));

    let ui = ctx.ui();
    let app = Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics::metrics))
        // 徽章：免鉴权、只读、只暴露聚合状态。
        //
        // 放在 `/api/badge` 而不是根路径：前端只代理 `/api`，根路径的徽章会落到 SPA 的
        // index.html（200 但 text/html，贴进 README 就是裂图）。放 `/api` 下面，开发由
        // vite 代理转发，dist 并进 ctl 之后同源直连，地址不用改。
        .route("/api/badge/{namespace}/{service}/{kind}", get(badge::svg))
        .nest(API_PREFIX, public.merge(guarded));

    // `--ui` 关闭时二进制里不挂任何 UI 路由：`/` 是 404，`/api/ws` 也不受理。
    // 这不是「隐藏入口」——静态资源在编译期就嵌进来了，不挂载等于运行时取不到。
    let app = if ui {
        app.route(
            // 协议自己演进；鉴权与业务接口同一套（握手前跑 `require_auth`）
            "/api/ws",
            get(ws::upgrade)
                // 内层：来源校验；外层：票据认证（没有票据一律 401，握手阶段就挡住）
                .layer(middleware::from_fn(ws::require_same_origin))
                .layer(middleware::from_fn_with_state(
                    ctx.clone(),
                    ws::require_ticket,
                )),
        )
        // SPA：先找文件，找不到交给 index.html
        .fallback(ui::serve)
    } else {
        // `--ui` 未开启，给出提示。
        app.route(
            "/api/ws",
            get(|| async {
                error_response(
                    StatusCode::NOT_IMPLEMENTED,
                    "ui_disabled",
                    "WebSocket 通道未启用",
                )
            }),
        )
        .fallback(not_found)
    };

    app
        // 兜住 handler 里的 panic：转成 500 并记一条错误，别让一个 unwrap 把连接炸掉
        .layer(CatchPanicLayer::custom(|_| {
            crate::metrics::record_error("panic", "handler", "http", None);
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal", "内部错误")
        }))
        .layer(middleware::from_fn_with_state(ctx.clone(), require_host))
        // 最外层：JSON 响应统一带弱 ETag（`If-None-Match` 命中回 304）。
        // 放最外层是为了让它看到**最终**的响应体——内层任何一层改了内容，ETag 都跟着变
        .layer(middleware::from_fn(etag::etag))
        .with_state(ctx)
}

/// 连通性占位；真实路由接入前用来验证装配。
async fn ping() -> &'static str {
    "pong"
}

/// 绑定端口并启动服务，返回后台任务句柄。绑定失败直接退出进程。
pub async fn run(ctx: Ctx) -> JoinHandle<std::io::Result<()>> {
    let addr = super::bind_addr(BIND_PORT);
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(err) => {
            error!("管理 HTTP 面绑定 {addr} 失败：{err}");
            std::process::exit(1);
        }
    };

    let router = router(ctx);
    info!(%addr, "管理 HTTP 面已启动");

    // 带 `ConnectInfo`：鉴权中间件要拿 TCP 对端地址做网段白名单（不读 X-Forwarded-For）
    tokio::spawn(async move {
        axum::serve(
            listener,
            router.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .await
    })
}

#[cfg(test)]
mod tests {

    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode, header};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    async fn ctx() -> (Ctx, xdsd_store::Db) {
        ctx_inner(false).await
    }

    /// `with_events = true` 时接上真实的配置变更发布器（Redis）。
    async fn ctx_inner(with_events: bool) -> (Ctx, xdsd_store::Db) {
        let db = crate::testdb::db().await;
        // 种子预检：迁移状态过期的库会让新种子静默跳过，相关用例会报莫名的
        // 404/500——在这里直接给出可操作的指引
        if xdsd_store::secret::master_key_info(&db).await.is_err() {
            panic!(
                "测试库缺少主密钥种子（迁移状态过期）：请重建测试库——\
                 DROP TABLE public.xdsd_migrations; DROP SCHEMA \"xdsd\" CASCADE; CREATE SCHEMA \"xdsd\";"
            );
        }
        let policies = xdsd_store::rbac::PolicyAdapter::new(db.clone());
        let authorizer = std::sync::Arc::new(
            xdsd_store::rbac::Authorizer::load(&policies)
                .await
                .expect("装载角色矩阵失败"),
        );
        // 加密主密钥由迁移写入 settings，测试库跑过迁移即就绪
        let events = if with_events {
            let url = std::env::var(crate::REDIS_URL_KEY).expect("测试需要 REDIS_URL");
            Some(std::sync::Arc::new(
                xdsd_store::redis::config_events::Publisher::connect(&url)
                    .await
                    .expect("连接 Redis 失败"),
            ))
        } else {
            None
        };
        let redis_url = std::env::var(crate::REDIS_URL_KEY).expect("测试需要 REDIS_URL");
        // 清场通道：删除用例要用，其它用例开着也无害（只是多一条连接）
        let purge = Some(std::sync::Arc::new(
            xdsd_store::redis::purge::Channel::connect(&redis_url)
                .await
                .expect("连接 Redis 失败"),
        ));
        let ctx = Ctx::new(
            crate::http::HostPolicy::from_env(),
            db.clone(),
            authorizer,
            events,
            purge,
            // 测试里没有刷新器：删除流程的「等数据面收敛」会被跳过
            None,
            std::sync::Arc::new(crate::xds::Signals::default()),
            // 实例列表要真注册表才答得出来；多数用例不碰它，接了 Redis 的传 None 即可
            None,
            None,
        );
        (ctx, db)
    }

    async fn body_json(response: axum::response::Response) -> serde_json::Value {
        let status = response.status();
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读响应失败")
            .to_bytes();
        serde_json::from_slice(&bytes)
            .unwrap_or_else(|err| panic!("响应不是 JSON（{status}）：{err} / 内容：{bytes:?}"))
    }

    /// `auth` 是原样的凭据头：`("cookie", "xdsd_session=…")` 或 `("authorization", "Bearer …")`
    fn request(
        method: &str,
        uri: &str,
        auth: Option<(&str, String)>,
        body: Option<serde_json::Value>,
    ) -> Request<Body> {
        let mut builder = Request::builder()
            .method(method)
            .uri(uri)
            .header(header::HOST, "localhost");
        if let Some((name, value)) = auth {
            builder = builder.header(name, value);
        }
        match body {
            Some(body) => builder
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string()))
                .expect("构造请求失败"),
            None => builder.body(Body::empty()).expect("构造请求失败"),
        }
    }

    fn login_body(email: &str, password: &str) -> serde_json::Value {
        serde_json::json!({ "email": email, "password": password })
    }

    async fn body_text(response: axum::response::Response) -> String {
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读响应体失败")
            .to_bytes();
        String::from_utf8_lossy(&bytes).to_string()
    }

    /// 从 `set-cookie` 里取 `Max-Age`（秒）
    fn cookie_max_age(response: &axum::response::Response) -> u64 {
        let raw = response
            .headers()
            .get(header::SET_COOKIE)
            .expect("登录响应应下发 Cookie")
            .to_str()
            .expect("Cookie 头应为 ASCII");
        raw.split(';')
            .find_map(|part| part.trim().strip_prefix("Max-Age="))
            .and_then(|value| value.parse().ok())
            .expect("Cookie 应带 Max-Age")
    }

    /// 从 `set-cookie` 里取 `name=value` 部分，供后续请求当 `Cookie` 头用
    fn session_cookie_of(response: &axum::response::Response) -> String {
        let raw = response
            .headers()
            .get(header::SET_COOKIE)
            .expect("登录响应应下发 Cookie")
            .to_str()
            .expect("Cookie 头应为 ASCII");
        raw.split(';')
            .next()
            .expect("至少有一段")
            .trim()
            .to_string()
    }

    /// 空间列表与创建：可见性按绑定过滤、创建者自动成为该空间管理员、
    /// 会话里带上有效权限。
    #[tokio::test]
    async fn namespace_list_and_create_wire_permissions() {
        let (ctx, db) = ctx().await;
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let pid = std::process::id();
        // 固定邮箱 + 先删：避免用例之间的残留账号干扰（bootstrap 只给空库第一个账号授权）
        let email = "t-ns-perm@example.test".to_string();
        let _ = xdsd_store::auth::delete_user(&db, &meta, &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta, &email, None, "correct horse")
            .await
            .expect("建用户失败");
        // 显式授系统级 admin：不依赖「首个账号自动成为管理员」那种和用例顺序有关的路径
        let system_admin_role = xdsd_store::rbac::resolve_role(&db, None, "admin")
            .await
            .expect("解析角色失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta, &user.id, None, &system_admin_role.id)
            .await
            .expect("授系统管理员失败");

        let router = router(ctx.clone());
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/login",
                None,
                Some(login_body(&email, "correct horse")),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = session_cookie_of(&response);

        // 会话里带权限：系统 admin 应该有 namespace:*
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/auth/session",
                Some(("cookie", cookie.clone())),
                None,
            ))
            .await
            .expect("请求失败");
        let session = body_json(response).await;
        let system_perms = session["permissions"]["system"]
            .as_array()
            .expect("应有系统级权限");
        assert!(
            system_perms.iter().any(|perm| perm == "namespace:*"),
            "系统 admin 应拿到 namespace:*：{session}"
        );

        // 建空间：创建者自动绑成该空间 admin
        let name = format!("t-ns-{pid}");
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/namespaces",
                Some(("cookie", cookie.clone())),
                Some(serde_json::json!({ "name": name })),
            ))
            .await
            .expect("请求失败");
        let status = response.status();
        let created = body_json(response).await;
        assert_eq!(status, StatusCode::CREATED, "响应体: {created}");
        let ns_id = created["id"].as_str().expect("应有 id").to_string();

        // 建空间**不自动授权**：谁建的记在审计里，空间归谁用要显式分配
        let space_roles = xdsd_store::rbac::namespace_role_keys(&db, &user.id, &ns_id)
            .await
            .expect("查空间角色失败");
        assert!(
            space_roles.is_empty(),
            "建空间不该顺手给创建者授权，实际 {space_roles:?}"
        );

        // 手动分配：把创建者加进这个空间当 admin
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("/api/v1/namespaces/{ns_id}/members"),
                Some(("cookie", cookie.clone())),
                Some(serde_json::json!({ "user": email, "role": "admin" })),
            ))
            .await
            .expect("请求失败");
        let status = response.status();
        let members = body_json(response).await;
        assert_eq!(status, StatusCode::OK, "响应体: {members}");
        assert!(
            members["members"]
                .as_array()
                .expect("应有成员列表")
                .iter()
                .any(|member| member["email"] == email.as_str()
                    && member["roles"]
                        .as_array()
                        .is_some_and(|roles| roles.iter().any(|role| role == "admin"))),
            "成员表里应有刚加的人：{members}"
        );

        // 角色名写错要拒
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("/api/v1/namespaces/{ns_id}/members"),
                Some(("cookie", cookie.clone())),
                Some(serde_json::json!({ "user": email, "role": "god" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // 会话里多出这个空间的权限
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/auth/session",
                Some(("cookie", cookie.clone())),
                None,
            ))
            .await
            .expect("请求失败");
        let session = body_json(response).await;
        let ns_perms = session["permissions"]["namespaces"][&ns_id]
            .as_array()
            .unwrap_or_else(|| panic!("应带上新空间的权限：{session}"));
        // 内置 admin 的策略是 `('p','admin','*','config','*')`，所以给的是通配动作
        assert!(
            ns_perms
                .iter()
                .any(|perm| perm.as_str().unwrap_or_default().starts_with("config:")),
            "新空间里应能写配置：{session}"
        );

        // 列表：系统 admin 看全部（至少包含刚建的这个）
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/namespaces",
                Some(("cookie", cookie.clone())),
                None,
            ))
            .await
            .expect("请求失败");
        let listed = body_json(response).await;
        assert!(
            listed["namespaces"]
                .as_array()
                .expect("应有列表")
                .iter()
                .any(|ns| ns["id"] == ns_id.as_str()),
            "系统 admin 的列表应包含新空间：{listed}"
        );

        // 移除成员：把这个账号从空间里摘掉，再摘一次就是「不在这里」
        let response = router
            .clone()
            .oneshot(request(
                "DELETE",
                &format!("/api/v1/namespaces/{ns_id}/members/{email}"),
                Some(("cookie", cookie.clone())),
                None,
            ))
            .await
            .expect("请求失败");
        let status = response.status();
        let members = body_json(response).await;
        assert_eq!(status, StatusCode::OK, "响应体: {members}");
        assert!(
            members["members"]
                .as_array()
                .expect("应有成员列表")
                .is_empty(),
            "移除后不该还有成员：{members}"
        );
        let response = router
            .clone()
            .oneshot(request(
                "DELETE",
                &format!("/api/v1/namespaces/{ns_id}/members/{email}"),
                Some(("cookie", cookie.clone())),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "重复移除应 404");

        // 清理：删空间会连带删掉绑定
        xdsd_store::namespace::delete(&db, &meta, &ns_id)
            .await
            .expect("删空间失败");
        xdsd_store::auth::delete_user(&db, &meta, &email).await.ok();
    }

    /// 两步验证的登录链路：没验码不发 Cookie；「保持登录」只在第二步生效；
    /// 同一个码不许用第二次（重放按失败处理）。
    ///
    /// 这条钉的是「令牌什么时候发」——它是最容易写反的一处：验码只拿到票据，
    /// 拿到票据不等于拿到会话。
    #[tokio::test]
    async fn totp_login_requires_code_and_grants_keep_signed() {
        let (ctx, db) = ctx().await;
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let email = "t-totp-login@example.test".to_string();
        let _ = xdsd_store::auth::delete_user(&db, &meta, &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta, &email, None, "correct horse")
            .await
            .expect("建用户失败");

        // 绑定走存储层：这条用例只关心登录，不依赖系统级开关
        let enrollment = xdsd_store::totp::start(&db, &user.id, "xdsd", &email)
            .await
            .expect("生成种子失败");
        let secret = xdsd_core::totp::decode_secret(&enrollment.secret_base32).expect("种子可解");
        let now = xdsd_store::totp::now_secs();
        let step = xdsd_core::totp::step_at(now);
        xdsd_store::totp::confirm(
            &db,
            &user.id,
            &xdsd_core::totp::code_for_step(&secret, step),
            now,
        )
        .await
        .expect("绑定失败");

        let router = router(ctx.clone());
        // 第一步：只给票据，不给 Cookie
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/login",
                None,
                Some(login_body(&email, "correct horse")),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response.headers().get(header::SET_COOKIE).is_none(),
            "没验码之前绝不能下发会话 Cookie"
        );
        let body = body_json(response).await;
        assert_eq!(body["stage"], "totp_required", "{body}");
        let ticket = body["ticket"].as_str().expect("应带票据").to_string();

        let totp_login = |ticket: String, code: String, keep: Option<u64>| {
            let router = router.clone();
            async move {
                router
                    .oneshot(request(
                        "POST",
                        "/api/v1/auth/login/totp",
                        None,
                        Some(serde_json::json!({
                            "ticket": ticket,
                            "code": code,
                            "keepSignedDays": keep,
                        })),
                    ))
                    .await
                    .expect("请求失败")
            }
        };

        // 错码：401，且仍然没有 Cookie
        let response = totp_login(ticket.clone(), "000000".to_string(), None).await;
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert!(response.headers().get(header::SET_COOKIE).is_none());
        assert_eq!(
            body_json(response).await["error"]["code"],
            "totp_invalid",
            "错码要给出可识别的错误码"
        );

        // 对码：用**下一个**时间步，避开绑定那一次用掉的 step（防重放）
        let next = xdsd_core::totp::code_for_step(&secret, step + 1);
        let response = totp_login(
            ticket.clone(),
            next.clone(),
            Some(xdsd_store::auth::KEEP_SIGNED_DAYS),
        )
        .await;
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            cookie_max_age(&response),
            xdsd_store::auth::KEEP_SIGNED_DAYS * 86_400,
            "「保持登录」在验码通过后必须生效"
        );
        assert_eq!(body_json(response).await["stage"], "done");

        // 同一个码再来一次：重放，按失败处理
        let response = totp_login(ticket, next, None).await;
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "同一个码不许用第二次"
        );

        xdsd_store::auth::delete_user(&db, &meta, &email).await.ok();
    }

    /// 从会话里绑定 / 解绑：绑定给恢复码，解绑要口令 + 当前码。
    #[tokio::test]
    async fn totp_binds_from_session_and_disables_with_password() {
        let (ctx, db) = ctx().await;
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let email = "t-totp-bind@example.test".to_string();
        let _ = xdsd_store::auth::delete_user(&db, &meta, &email).await;
        xdsd_store::auth::create_user(&db, &meta, &email, None, "correct horse")
            .await
            .expect("建用户失败");

        let router = router(ctx.clone());
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/login",
                None,
                Some(login_body(&email, "correct horse")),
            ))
            .await
            .expect("请求失败");
        let cookie = session_cookie_of(&response);
        let auth = Some(("cookie", cookie));

        // 还没绑
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/auth/totp", auth.clone(), None))
            .await
            .expect("请求失败");
        assert_eq!(body_json(response).await["enrolled"], false);

        // 绑定第一步：拿种子
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/totp/start",
                auth.clone(),
                Some(serde_json::json!({})),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let secret = xdsd_core::totp::decode_secret(body["secret"].as_str().expect("应带种子"))
            .expect("种子可解");
        assert!(
            body["otpauthUrl"]
                .as_str()
                .unwrap_or_default()
                .starts_with("otpauth://totp/"),
            "应给出可直接画二维码的地址：{body}"
        );

        // 绑定第二步：验码 → 一批恢复码
        let now = xdsd_store::totp::now_secs();
        let step = xdsd_core::totp::step_at(now);
        let code = xdsd_core::totp::code_for_step(&secret, step);
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/totp/confirm",
                auth.clone(),
                Some(serde_json::json!({ "code": code })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let codes = body["codes"].as_array().expect("应下发恢复码");
        assert_eq!(
            codes.len(),
            xdsd_core::totp::RECOVERY_CODE_COUNT,
            "恢复码数量应与约定一致"
        );
        assert!(
            codes
                .iter()
                .all(|code| code.as_str().is_some_and(|c| c.contains('-'))),
            "恢复码应带连字符，便于手抄"
        );

        // 绑定后会话仍然可用；状态里能看到已绑定与剩余个数
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/auth/totp", auth.clone(), None))
            .await
            .expect("请求失败");
        let body = body_json(response).await;
        assert_eq!(body["enrolled"], true, "{body}");
        assert_eq!(body["remainingRecoveryCodes"], 10);

        // 解绑：口令错 → 400，且仍然是已绑定
        let response = router
            .clone()
            .oneshot(request(
                "DELETE",
                "/api/v1/auth/totp",
                auth.clone(),
                Some(serde_json::json!({ "password": "wrong horse", "code": code })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // 口令对 + 下一个时间步的码 → 解绑成功
        let next = xdsd_core::totp::code_for_step(&secret, step + 1);
        let response = router
            .clone()
            .oneshot(request(
                "DELETE",
                "/api/v1/auth/totp",
                auth.clone(),
                Some(serde_json::json!({ "password": "correct horse", "code": next })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        let response = router
            .oneshot(request("GET", "/api/v1/auth/totp", auth, None))
            .await
            .expect("请求失败");
        assert_eq!(body_json(response).await["enrolled"], false);

        xdsd_store::auth::delete_user(&db, &meta, &email).await.ok();
    }

    /// 用户偏好：`PUT /auth/settings/{key}` 写进 `users.settings`，`GET /auth/session` 带回来。
    #[tokio::test]
    async fn language_preference_round_trips_through_session() {
        let (ctx, db) = ctx().await;
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let email = format!("t-i18n{}@example.test", std::process::id());
        let _ = xdsd_store::auth::delete_user(&db, &meta, &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta, &email, None, "correct horse")
            .await
            .expect("建用户失败");

        let router = router(ctx.clone());
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/login",
                None,
                Some(login_body(&email, "correct horse")),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = session_cookie_of(&response);

        // 刚建号：没有偏好
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/auth/session",
                Some(("cookie", cookie.clone())),
                None,
            ))
            .await
            .expect("请求失败");
        let session = body_json(response).await;
        assert!(
            session["settings"]["language"].is_null(),
            "新账号不该有语言偏好: {session}"
        );

        // 选英文：一次只动一个键
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                "/api/v1/auth/settings/language",
                Some(("cookie", cookie.clone())),
                Some(serde_json::json!({ "value": "en-US" })),
            ))
            .await
            .expect("请求失败");
        let status = response.status();
        let body = body_json(response).await;
        assert_eq!(status, StatusCode::OK, "响应体: {body}");
        assert_eq!(body["key"], "language");
        assert_eq!(body["value"], "en-US");

        // 会话里带回来了
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/auth/session",
                Some(("cookie", cookie.clone())),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(body_json(response).await["settings"]["language"], "en-US");

        // 库里确实落在 users.settings（并保留其它键）
        let prefs = xdsd_store::auth::prefs(&db, &user.id)
            .await
            .expect("读偏好失败");
        assert_eq!(prefs.language.as_deref(), Some("en-US"));

        // 不支持的语言 → 400，且不改库
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                "/api/v1/auth/settings/language",
                Some(("cookie", cookie.clone())),
                Some(serde_json::json!({ "value": "fr-FR" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // 不认识的键 → 400（主题是设备级偏好，不进账号设置）
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                "/api/v1/auth/settings/theme",
                Some(("cookie", cookie.clone())),
                Some(serde_json::json!({ "value": "dark" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let prefs = xdsd_store::auth::prefs(&db, &user.id)
            .await
            .expect("读偏好失败");
        assert_eq!(prefs.language.as_deref(), Some("en-US"), "非法值不该落库");

        // 偏好是本人对自己的设置：**不进审计**
        let records = xdsd_store::audit::list(
            &db,
            &xdsd_store::audit::Filter {
                limit: 20,
                ..Default::default()
            },
        )
        .await
        .expect("查审计失败")
        .0;
        assert!(
            !records
                .iter()
                .any(|record| record.action == "user.settings"),
            "自助偏好不该写审计"
        );

        // 清掉 → 回到「没设过」，会话里为 null
        let response = router
            .clone()
            .oneshot(request(
                "DELETE",
                "/api/v1/auth/settings/language",
                Some(("cookie", cookie.clone())),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert!(
            xdsd_store::auth::prefs(&db, &user.id)
                .await
                .expect("读偏好失败")
                .language
                .is_none(),
            "清除后不该还留着语言"
        );
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/auth/session",
                Some(("cookie", cookie.clone())),
                None,
            ))
            .await
            .expect("请求失败");
        assert!(body_json(response).await["settings"]["language"].is_null());

        xdsd_store::auth::delete_user(&db, &meta, &email).await.ok();
    }

    /// 撞库防护：不存在的邮箱也会按「来源」限速。
    ///
    /// 用不存在的邮箱是刻意的——账号锁（`users.locked_until`）对它没有落点，
    /// 库里没有行可锁，这正是这一层要挡的场景。
    #[tokio::test]
    async fn login_rate_limits_unknown_email_by_source() {
        use xdsd_store::redis::rate_limit;

        let (ctx, _db) = ctx().await;
        let url = std::env::var(crate::REDIS_URL_KEY).expect("测试需要 REDIS_URL");
        let limiter = std::sync::Arc::new(
            rate_limit::Limiter::connect(&url)
                .await
                .expect("连接 Redis 失败"),
        );
        let router = router(ctx.with_rate_limit(limiter.clone()));

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        let email = format!("nobody-{}-{nanos}@example.test", std::process::id());
        limiter.clear(&email, None).await.expect("清理失败");

        // 前 MAX_FAILURES-1 次：401（账号不存在与口令错误同一响应）
        for attempt in 1..rate_limit::MAX_FAILURES {
            let response = router
                .clone()
                .oneshot(request(
                    "POST",
                    "/api/v1/auth/login",
                    None,
                    Some(login_body(&email, "wrong pass")),
                ))
                .await
                .expect("请求失败");
            assert_eq!(
                response.status(),
                StatusCode::UNAUTHORIZED,
                "第 {attempt} 次不该触发限速"
            );
        }

        // 第 MAX_FAILURES 次：这一次把它挡住，直接 429
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/login",
                None,
                Some(login_body(&email, "wrong pass")),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(
            response.headers().get(header::RETRY_AFTER).is_some(),
            "429 必须带 Retry-After"
        );
        assert_eq!(
            body_json(response).await["error"]["code"],
            "too_many_attempts"
        );

        // 锁定期内继续 429：连口令都不再验，不给「试试看解没解锁」的余地
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/login",
                None,
                Some(login_body(&email, "wrong pass")),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);

        limiter.clear(&email, None).await.expect("清理失败");
    }

    /// 会话行记下来源：网页登录 `browser`，`/auth/token` 换的令牌 `ci`。
    #[tokio::test]
    async fn sessions_record_client_source() {
        /// `list_sessions` 的第二个参数是 uuid，空串会让 PG 直接报类型错。
        const NIL_SESSION_ID: &str = "00000000-0000-0000-0000-000000000000";

        let (ctx, db) = ctx().await;
        let router = router(ctx);
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let email = format!("t-client-{}@example.test", std::process::id());
        let _ = xdsd_store::auth::delete_user(&db, &meta, &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta, &email, None, "correct horse")
            .await
            .expect("建用户失败");

        // 网页登录
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/login",
                None,
                Some(login_body(&email, "correct horse")),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);

        // 传 nil uuid 而不是空串：`current` 标记会因此全为 false，这里不看它
        let rows = xdsd_store::auth::list_sessions(&db, &user.id, NIL_SESSION_ID)
            .await
            .expect("读会话失败");
        assert_eq!(
            rows.iter().filter(|row| row.client == "browser").count(),
            1,
            "网页登录应记 browser，实际：{:?}",
            rows.iter()
                .map(|row| row.client.as_str())
                .collect::<Vec<_>>()
        );

        // 非交互通道
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/token",
                None,
                Some(login_body(&email, "correct horse")),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);

        // 传 nil uuid 而不是空串：`current` 标记会因此全为 false，这里不看它
        let rows = xdsd_store::auth::list_sessions(&db, &user.id, NIL_SESSION_ID)
            .await
            .expect("读会话失败");
        assert!(
            rows.iter().any(|row| row.client == "ci"),
            "`/auth/token` 应记 ci，实际：{:?}",
            rows.iter()
                .map(|row| row.client.as_str())
                .collect::<Vec<_>>()
        );
        assert_eq!(
            rows.iter().filter(|row| row.client == "browser").count(),
            1,
            "不该把 ci 令牌也记成 browser"
        );

        let _ = xdsd_store::auth::delete_user(&db, &meta, &email).await;
    }

    /// `--ui` 关闭时，二进制里没有 UI 路由：`/` 是 404，`/api/ws` 回 501 并说清原因。
    ///
    /// 这条守的是交付边界——静态资源在编译期就嵌进二进制了，如果只是「不挂页面」而
    /// 路由还在，那和「隐藏入口」没区别。
    #[tokio::test]
    async fn ui_off_hides_static_and_ws_routes() {
        let (ctx, _db) = ctx().await;
        // `ctx()` 构造的 Ctx 默认 `ui = false`
        let router = router(ctx);

        for path in ["/", "/index.html", "/namespace/x/services"] {
            let response = router
                .clone()
                .oneshot(request("GET", path, None, None))
                .await
                .expect("请求失败");
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{path}");
        }

        let response = router
            .oneshot(request("GET", "/api/ws", None, None))
            .await
            .expect("请求失败");
        assert_eq!(
            response.status(),
            StatusCode::NOT_IMPLEMENTED,
            "/ws 在 --ui 关闭时不提供服务"
        );
    }

    /// 推送回执：按更新时间倒序、摘要解析成结构化、limit 越界拒绝。
    #[tokio::test]
    async fn push_results_lists_newest_first_and_parses_summary() {
        let (ctx, db) = ctx().await;
        let redis_url = std::env::var(crate::REDIS_URL_KEY).expect("测试需要 REDIS_URL");
        let registry = xdsd_store::redis::registry::Registry::connect(&redis_url)
            .await
            .expect("连接实例注册表失败");
        let ctx =
            ctx.with_instance_registry(std::sync::Arc::new(tokio::sync::Mutex::new(registry)));
        let pid = std::process::id();
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        // 系统 admin：能看所有空间，省掉逐个空间绑定的噪音
        let email = format!("t-push-{pid}@example.test");
        let _ = xdsd_store::auth::delete_user(&db, &meta, &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta, &email, None, "correct horse")
            .await
            .expect("建用户失败");
        let admin = xdsd_store::rbac::resolve_role(&db, None, "admin")
            .await
            .expect("解析角色失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta, &user.id, None, &admin.id)
            .await
            .expect("绑定失败");
        let (token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let auth = Some(("authorization", format!("Bearer {}", token.expose())));

        let ns =
            xdsd_store::namespace::create(&db, &meta, &format!("t-push-{pid}"), None, None, None)
                .await
                .expect("建空间失败");
        let down_service = xdsd_store::service::ensure(&db, &ns.id, "dashboard-down")
            .await
            .expect("创建无实例服务失败");
        let token_expiry = (chrono::Utc::now() + chrono::Duration::days(7)).to_rfc3339();
        let expiring_token = xdsd_store::proxy_token::issue(
            &db,
            &meta,
            &ns.id,
            "dashboard-expiring",
            Some(&token_expiry),
        )
        .await
        .expect("签发即将过期的测试令牌失败");
        let deletion_ns = xdsd_store::namespace::create(
            &db,
            &meta,
            &format!("t-dashboard-delete-{pid}"),
            None,
            None,
            None,
        )
        .await
        .expect("创建删除作业测试空间失败");
        let active_deletion = xdsd_store::deletion::start(
            &db,
            &deletion_ns,
            xdsd_store::deletion::Mode::Planned,
            xdsd_store::deletion::plan_steps(xdsd_store::deletion::Mode::Planned),
        )
        .await
        .expect("创建删除作业失败");
        let hook = xdsd_store::webhook::create(
            &db,
            &meta,
            &format!("t-dashboard-{pid}"),
            "url: https://collector.example.test/hook\n",
            Some("dashboard-test-secret"),
            &[xdsd_core::webhook::CONFIG_UPDATED.into()],
        )
        .await
        .expect("创建首页 Webhook 测试 hook 失败");
        let delivery_id = match xdsd_store::webhook::enqueue_one(
            &db,
            &hook.record.id,
            &xdsd_core::webhook::Event {
                kind: xdsd_core::webhook::EventKind::ConfigUpdated,
                subject: Some("test-key".into()),
                namespace_id: ns.id.clone(),
                namespace_name: ns.name.clone(),
                data: serde_json::json!({}),
            },
            xdsd_store::webhook::DEFAULT_WINDOW_SECS,
        )
        .await
        .expect("入队测试 Webhook 失败")
        {
            xdsd_store::webhook::Outcome::Inserted { delivery_id } => delivery_id,
            xdsd_store::webhook::Outcome::Merged { .. } => panic!("应创建新的投递记录"),
        };
        xdsd_store::webhook::record_result(
            &db,
            &delivery_id,
            false,
            Some("internal transport failure"),
            Some(500),
            None,
        )
        .await
        .expect("记录 Webhook 失败结果失败");

        for (version, ack, nack, summary) in [
            (
                100_i64,
                2_i64,
                1_i64,
                Some(r#"[{"message":"bad route","count":1}]"#),
            ),
            (200, 3, 0, None),
        ] {
            xdsd_store::push_result::record(
                &db,
                &xdsd_store::push_result::PushResult {
                    namespace_id: ns.id.clone(),
                    version,
                    ack_count: ack,
                    nack_count: nack,
                    nack_summary: summary.map(str::to_string),
                },
            )
            .await
            .expect("写回执失败");
        }
        xdsd_store::push_result::record_service(
            &db,
            &xdsd_store::push_result::ServicePushResult {
                namespace_id: ns.id.clone(),
                version: 100,
                type_url: xdsd_core::ads::ALL_TYPES[0].to_string(),
                service_id: down_service.id.clone(),
                ack_count: 2,
                nack_count: 1,
                nack_summary: Some(r#"[{"message":"listener rejected","count":1}]"#.into()),
            },
        )
        .await
        .expect("写服务级回执失败");

        let router = router(ctx.clone());
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                &format!("/api/v1/namespaces/{}/push-results", ns.id),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;

        let results = body["results"].as_array().expect("应为数组");
        assert_eq!(results.len(), 2);
        // 倒序：后写的版本在前
        assert_eq!(results[0]["version"], 200);
        assert_eq!(results[0]["ackCount"], 3);
        assert_eq!(
            results[0]["nackSummary"]
                .as_array()
                .expect("摘要应为数组")
                .len(),
            0,
            "没有 NACK 时摘要为空数组，不是 null"
        );
        assert_eq!(results[1]["version"], 100);
        assert_eq!(results[1]["nackSummary"][0]["message"], "bad route");
        assert_eq!(results[1]["nackSummary"][0]["count"], 1);
        assert!(
            results[1]["updatedAt"]
                .as_str()
                .is_some_and(|v| v.ends_with('Z')),
            "时间是 UTC RFC3339"
        );

        let response = router
            .clone()
            .oneshot(request(
                "GET",
                &format!(
                    "/api/v1/namespaces/{}/services/{}/push-results",
                    ns.id, down_service.id
                ),
                auth.clone(),
                None,
            ))
            .await
            .expect("读取服务级回执失败");
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(body["results"][0]["serviceId"], down_service.id);
        assert_eq!(body["results"][0]["typeUrl"], xdsd_core::ads::ALL_TYPES[0]);
        assert_eq!(body["results"][0]["ackCount"], 2);
        assert_eq!(body["results"][0]["nackCount"], 1);
        assert_eq!(
            body["results"][0]["nackSummary"][0]["message"],
            "listener rejected"
        );

        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/dashboard", auth.clone(), None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let failures = body["pushFailures"].as_array().expect("应为数组");
        let failure = failures
            .iter()
            .find(|item| item["namespaceId"] == ns.id)
            .unwrap_or_else(|| panic!("应包含当前空间的近期 NACK：{body}"));
        assert_eq!(failure["namespaceName"], ns.name);
        assert_eq!(failure["version"], 100);
        assert_eq!(failure["nackCount"], 1);
        assert!(
            body["onlineInstances"].as_u64().is_some(),
            "连接真实注册表后应返回在线实例数量"
        );
        assert!(
            body["serviceHealth"]["down"]
                .as_u64()
                .is_some_and(|count| count >= 1)
        );
        assert!(
            body["serviceHealth"]["anomalies"]
                .as_array()
                .expect("服务异常应为数组")
                .iter()
                .any(|item| item["serviceId"] == down_service.id),
            "应能从首页直达没有在线实例的服务"
        );
        assert!(
            body["expiringTokens"]
                .as_array()
                .expect("即将过期令牌应为数组")
                .iter()
                .any(|token| token["tokenId"] == expiring_token.record.id),
            "系统管理员应看到即将过期的令牌"
        );
        assert!(
            body["deletionJobs"]
                .as_array()
                .expect("删除作业应为数组")
                .iter()
                .any(|job| job["jobId"] == active_deletion.id),
            "首页应包含可见空间正在进行的删除作业"
        );
        assert!(
            body["webhookFailures"].as_array().is_some(),
            "Webhook 失败应始终返回数组"
        );
        assert!(
            body["webhookFailures"]
                .as_array()
                .expect("Webhook 失败应为数组")
                .iter()
                .any(|item| item["deliveryId"] == delivery_id),
            "系统管理员应看到失败投递"
        );
        assert!(
            body["webhookFailures"]
                .as_array()
                .expect("Webhook 失败应为数组")
                .iter()
                .all(|item| item.get("lastError").is_none()),
            "首页摘要不得泄漏原始失败文本"
        );

        let hidden_ns = xdsd_store::namespace::create(
            &db,
            &meta,
            &format!("t-push-hidden-{pid}"),
            None,
            None,
            None,
        )
        .await
        .expect("建隔离空间失败");
        let hidden_service = xdsd_store::service::ensure(&db, &hidden_ns.id, "dashboard-hidden")
            .await
            .expect("创建隔离服务失败");
        let mut hidden_deletion = xdsd_store::deletion::start(
            &db,
            &hidden_ns,
            xdsd_store::deletion::Mode::Forced,
            xdsd_store::deletion::plan_steps(xdsd_store::deletion::Mode::Forced),
        )
        .await
        .expect("创建隔离删除作业失败");
        hidden_deletion.phase = xdsd_store::deletion::Phase::Degraded;
        xdsd_store::deletion::save(&db, &hidden_deletion)
            .await
            .expect("写隔离删除作业失败");
        xdsd_store::push_result::record(
            &db,
            &xdsd_store::push_result::PushResult {
                namespace_id: hidden_ns.id.clone(),
                version: 300,
                ack_count: 0,
                nack_count: 1,
                nack_summary: Some(r#"[{"message":"hidden failure","count":1}]"#.into()),
            },
        )
        .await
        .expect("写隔离空间回执失败");
        let viewer_email = format!("t-push-viewer-{pid}@example.test");
        let _ = xdsd_store::auth::delete_user(&db, &meta, &viewer_email).await;
        let viewer =
            xdsd_store::auth::create_user(&db, &meta, &viewer_email, None, "correct horse")
                .await
                .expect("建只读用户失败");
        let viewer_role = xdsd_store::rbac::resolve_role(&db, Some(&ns.id), "viewer")
            .await
            .expect("解析只读角色失败")
            .expect("应有内置 viewer");
        xdsd_store::rbac::grant(&db, &meta, &viewer.id, Some(&ns.id), &viewer_role.id)
            .await
            .expect("绑定只读角色失败");
        xdsd_store::rbac::grant(
            &db,
            &meta,
            &viewer.id,
            Some(&deletion_ns.id),
            &viewer_role.id,
        )
        .await
        .expect("绑定删除作业空间只读角色失败");
        let (viewer_token, _) = xdsd_store::auth::issue_token(
            &db,
            &viewer.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发只读会话失败");
        let viewer_auth = Some(("authorization", format!("Bearer {}", viewer_token.expose())));
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/dashboard", viewer_auth, None))
            .await
            .expect("请求失败");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "只读用户工作台请求失败：{}",
            body_text(response).await
        );
        let body = body_json(response).await;
        let failures = body["pushFailures"].as_array().expect("应为数组");
        assert!(
            failures.iter().any(|item| item["namespaceId"] == ns.id),
            "应返回用户可访问空间中的 NACK"
        );
        assert!(
            failures
                .iter()
                .all(|item| item["namespaceId"] != hidden_ns.id),
            "不得泄漏其他空间的 NACK"
        );
        let visible_jobs = body["deletionJobs"].as_array().expect("删除作业应为数组");
        assert!(
            visible_jobs
                .iter()
                .any(|job| job["jobId"] == active_deletion.id),
            "应返回可见空间中的进行中删除作业"
        );
        assert!(
            visible_jobs
                .iter()
                .all(|job| job["jobId"] != hidden_deletion.id),
            "不得泄漏其他空间的降级删除作业"
        );
        assert_eq!(body["serviceHealth"]["total"], 1);
        assert_eq!(body["serviceHealth"]["down"], 1);
        assert!(
            body["serviceHealth"]["anomalies"]
                .as_array()
                .expect("服务异常应为数组")
                .iter()
                .all(|item| item["serviceId"] != hidden_service.id),
            "不得泄漏其他空间的服务健康状态"
        );
        assert!(
            body["webhookFailures"]
                .as_array()
                .expect("Webhook 失败应为数组")
                .is_empty(),
            "无 webhook_hook:read 权限的用户不应看到全局投递失败"
        );
        assert!(
            body["expiringTokens"]
                .as_array()
                .expect("即将过期令牌应为数组")
                .is_empty(),
            "没有 token:read 权限的用户不应看到令牌到期信息"
        );

        // limit 越界：0 与超过上限都该被拒，而不是静默改成默认值
        for bad in ["0", "501"] {
            let response = router
                .clone()
                .oneshot(request(
                    "GET",
                    &format!("/api/v1/namespaces/{}/push-results?limit={bad}", ns.id),
                    auth.clone(),
                    None,
                ))
                .await
                .expect("请求失败");
            assert_eq!(
                response.status(),
                StatusCode::BAD_REQUEST,
                "limit={bad} 应被拒绝"
            );
        }

        xdsd_store::namespace::delete(&db, &meta, &ns.id).await.ok();
        xdsd_store::namespace::delete(&db, &meta, &deletion_ns.id)
            .await
            .ok();
        let _ = xdsd_store::auth::delete_user(&db, &meta, &email).await;
    }

    #[tokio::test]
    async fn timeline_filters_global_sources_and_paginates_with_cursor() {
        let (ctx, db) = ctx().await;
        let router = router(ctx);
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("系统时间异常")
            .as_nanos()
            .to_string();
        let suffix = &nanos[nanos.len() - 10..];
        let admin_email = format!("t-timeline-admin-{suffix}@example.test");
        let viewer_email = format!("t-timeline-viewer-{suffix}@example.test");
        let outsider_email = format!("t-timeline-outsider-{suffix}@example.test");

        let admin = xdsd_store::auth::create_user(&db, &meta, &admin_email, None, "correct horse")
            .await
            .expect("建管理员失败");
        let admin_role = xdsd_store::rbac::resolve_role(&db, None, "admin")
            .await
            .expect("解析 admin 角色失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta, &admin.id, None, &admin_role.id)
            .await
            .expect("授管理员角色失败");
        let (admin_token, _) = xdsd_store::auth::issue_token(
            &db,
            &admin.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发管理员会话失败");
        let admin_auth = Some(("authorization", format!("Bearer {}", admin_token.expose())));

        let viewer =
            xdsd_store::auth::create_user(&db, &meta, &viewer_email, None, "correct horse")
                .await
                .expect("建空间只读用户失败");
        let outsider =
            xdsd_store::auth::create_user(&db, &meta, &outsider_email, None, "correct horse")
                .await
                .expect("建未授权用户失败");
        let ns = xdsd_store::namespace::create(
            &db,
            &meta,
            &format!("t-timeline-{suffix}"),
            None,
            None,
            None,
        )
        .await
        .expect("建空间失败");
        let viewer_role = xdsd_store::rbac::resolve_role(&db, Some(&ns.id), "viewer")
            .await
            .expect("解析 viewer 角色失败")
            .expect("应有内置 viewer");
        xdsd_store::rbac::grant(&db, &meta, &viewer.id, Some(&ns.id), &viewer_role.id)
            .await
            .expect("授空间只读角色失败");

        let (viewer_token, _) = xdsd_store::auth::issue_token(
            &db,
            &viewer.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发只读用户会话失败");
        let viewer_auth = Some(("authorization", format!("Bearer {}", viewer_token.expose())));
        let (outsider_token, _) = xdsd_store::auth::issue_token(
            &db,
            &outsider.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发未授权用户会话失败");
        let outsider_auth = Some((
            "authorization",
            format!("Bearer {}", outsider_token.expose()),
        ));

        let base_version = chrono::Utc::now().timestamp_micros();
        for version in [base_version, base_version + 1] {
            xdsd_store::push_result::record(
                &db,
                &xdsd_store::push_result::PushResult {
                    namespace_id: ns.id.clone(),
                    version,
                    ack_count: 1,
                    nack_count: 0,
                    nack_summary: None,
                },
            )
            .await
            .expect("写入推送回执失败");
        }

        xdsd_store::namespace::update(
            &db,
            &meta,
            &ns.id,
            Some(&format!("t-timeline-change-{suffix}")),
            None,
        )
        .await
        .expect("记录空间审计事件失败");

        let hook = xdsd_store::webhook::create(
            &db,
            &meta,
            &format!("t-timeline-{suffix}"),
            "url: https://collector.example.test/hook\n",
            None,
            &[],
        )
        .await
        .expect("创建 Webhook 失败");
        let delivery_id = match xdsd_store::webhook::enqueue_one(
            &db,
            &hook.record.id,
            &xdsd_core::webhook::Event {
                kind: xdsd_core::webhook::EventKind::ConfigUpdated,
                subject: Some("timeline-test".into()),
                namespace_id: ns.id.clone(),
                namespace_name: ns.name.clone(),
                data: serde_json::json!({}),
            },
            xdsd_store::webhook::DEFAULT_WINDOW_SECS,
        )
        .await
        .expect("入队 Webhook 失败")
        {
            xdsd_store::webhook::Outcome::Inserted { delivery_id } => delivery_id,
            xdsd_store::webhook::Outcome::Merged { .. } => panic!("应创建新的投递记录"),
        };
        xdsd_store::webhook::record_result(
            &db,
            &delivery_id,
            false,
            Some("failed"),
            Some(500),
            None,
        )
        .await
        .expect("写入 Webhook 结果失败");

        let now = chrono::Utc::now();
        let from = (now - chrono::Duration::minutes(1))
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        let to = (now + chrono::Duration::minutes(1))
            .to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        let timeline_uri = format!("/api/v1/namespaces/{}/timeline?from={from}&to={to}", ns.id);

        let admin_body = body_json(
            router
                .clone()
                .oneshot(request("GET", &timeline_uri, admin_auth, None))
                .await
                .expect("管理员时间线请求失败"),
        )
        .await;
        let admin_events = admin_body["events"]
            .as_array()
            .expect("管理员时间线应返回事件数组");
        for source in ["audit", "push", "webhook"] {
            assert!(
                admin_events.iter().any(|event| event["source"] == source),
                "管理员应看到 {source} 来源事件: {admin_body}"
            );
        }

        let first = body_json(
            router
                .clone()
                .oneshot(request(
                    "GET",
                    &format!("{timeline_uri}&limit=1"),
                    viewer_auth.clone(),
                    None,
                ))
                .await
                .expect("只读用户时间线请求失败"),
        )
        .await;
        assert_eq!(first["events"].as_array().expect("事件应为数组").len(), 1);
        assert_eq!(first["events"][0]["source"], "push");
        assert_eq!(first["hasMore"], true);
        let cursor = first["nextCursor"].as_str().expect("有下一页时应返回游标");

        let second = body_json(
            router
                .clone()
                .oneshot(request(
                    "GET",
                    &format!("{timeline_uri}&limit=1&cursor={cursor}"),
                    viewer_auth,
                    None,
                ))
                .await
                .expect("时间线下一页请求失败"),
        )
        .await;
        assert_eq!(second["events"].as_array().expect("事件应为数组").len(), 1);
        assert_eq!(second["events"][0]["source"], "push");
        assert_ne!(first["events"][0]["id"], second["events"][0]["id"]);
        assert_eq!(second["hasMore"], false);
        assert_eq!(second["nextCursor"], serde_json::Value::Null);

        let hidden = router
            .oneshot(request("GET", &timeline_uri, outsider_auth, None))
            .await
            .expect("未授权时间线请求失败");
        assert_eq!(hidden.status(), StatusCode::NOT_FOUND);
    }

    /// 徽章：窗口档位、双语文案、缓存头、路径形状，全程免鉴权。
    ///
    /// 判定看的是 `service_daily` 的秒数占比，不是此刻的实例数——两者回答的
    /// 不是同一个问题（「这段时间算不算可用」vs「此刻活着吗」）。
    #[tokio::test]
    async fn badge_renders_windowed_availability() {
        let (ctx, db) = ctx().await;
        let pid = std::process::id();
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };

        let ns =
            xdsd_store::namespace::create(&db, &meta, &format!("t-badge-{pid}"), None, None, None)
                .await
                .expect("建空间失败");
        let service = "orders";
        // 天表按 service_id 关联
        let svc_id = xdsd_store::service::ensure(&db, &ns.id, service)
            .await
            .expect("建服务失败")
            .id;
        xdsd_store::service::ensure(&db, &ns.id, service)
            .await
            .expect("建服务失败");

        // 实例占比要读真注册表：装上 Redis，徽章才是完整形态
        let redis_url = std::env::var(crate::REDIS_URL_KEY).expect("测试需要 REDIS_URL");
        let registry = xdsd_store::redis::registry::Registry::connect(&redis_url)
            .await
            .expect("连接 Redis 失败");
        let ctx =
            ctx.with_instance_registry(std::sync::Arc::new(tokio::sync::Mutex::new(registry)));
        let router = router(ctx.clone());
        let base = format!("/api/badge/{}/{service}", ns.name);

        // 没有任何观测 → unknown（灰）。免鉴权：没带任何凭据也拿得到
        let response = router
            .clone()
            .oneshot(request("GET", &format!("{base}/available.svg"), None, None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.headers()[header::CONTENT_TYPE], "image/svg+xml");
        assert_eq!(response.headers()[header::CACHE_CONTROL], "max-age=30");
        let body = body_text(response).await;
        assert!(body.contains("#9f9f9f"), "没有观测应画成灰色：{body}");
        assert!(body.contains("unknown"), "{body}");

        // 昨天、今天两天：一笔账必须带观测时长，所以按天分次累加
        let (yesterday, today) = xdsd_store::availability::recent_range(&db, 2)
            .await
            .expect("读日期失败");

        // 今天 23 小时可用 → up（绿）
        xdsd_store::availability::add_secs_with_health(
            &db, &ns.id, &svc_id, &today, 82_800, 82_800,
        )
        .await
        .expect("写天记录失败");
        let response = router
            .clone()
            .oneshot(request("GET", &format!("{base}/available.svg"), None, None))
            .await
            .expect("请求失败");
        let body = body_text(response).await;
        assert!(body.contains("#4c1"), "没有 down 应画成绿色：{body}");
        assert!(body.contains("up"), "{body}");

        // 今天再补一小时、其中挂 10 秒（全窗口约 0.01%，远低于 1% 门槛）
        // → degraded（黄）：十秒重启不该把一个月的数字刷成红色
        xdsd_store::availability::add_secs_with_health(&db, &ns.id, &svc_id, &today, 3_600, 3_590)
            .await
            .expect("写天记录失败");
        let body = body_text(
            router
                .clone()
                .oneshot(request("GET", &format!("{base}/available.svg"), None, None))
                .await
                .expect("请求失败"),
        )
        .await;
        assert!(body.contains("#dfb317"), "十秒重启不该画成红色：{body}");
        assert!(body.contains("degraded"), "{body}");

        // 中文文案走查询参数
        let body = body_text(
            router
                .clone()
                .oneshot(request(
                    "GET",
                    &format!("{base}/available.svg?lang=zh-cn"),
                    None,
                    None,
                ))
                .await
                .expect("请求失败"),
        )
        .await;
        assert!(body.contains("降级"), "{body}");

        // 昨天挂了 1 小时 → 两天合计约 2.1% ≥ 1% → down（红）
        xdsd_store::availability::add_secs_with_health(
            &db, &ns.id, &svc_id, &yesterday, 86_400, 82_800,
        )
        .await
        .expect("写天记录失败");
        let response = router
            .clone()
            .oneshot(request("GET", &format!("{base}/available.svg"), None, None))
            .await
            .expect("请求失败");
        let etag = response.headers()[header::ETAG]
            .to_str()
            .expect("ETag 应为 ASCII")
            .to_string();
        let body = body_text(response).await;
        assert!(body.contains("#e05d44"), "累计一小时应画成红色：{body}");
        assert!(body.contains("down"), "{body}");

        // ETag 命中 → 304 且无正文
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                &format!("{base}/available.svg"),
                Some(("if-none-match", etag)),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(body_text(response).await, "", "304 不该带正文");

        // 末段不是两种形态之一 → 404
        let response = router
            .clone()
            .oneshot(request("GET", &format!("{base}/uptime.svg"), None, None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // 实例占比：一个实例都没有 → 0/0（不是「不知道」，是真空）
        let body = body_text(
            router
                .clone()
                .oneshot(request("GET", &format!("{base}/instances.svg"), None, None))
                .await
                .expect("请求失败"),
        )
        .await;
        assert!(body.contains("0/0"), "{body}");

        // 注册两个实例：一个没填探测地址（按健康算），一个填了但探到失败 → 1/2
        {
            let registry = ctx.instance_registry().expect("应已装配");
            let mut registry = registry.lock().await;
            for (id, url) in [
                ("i-plain", ""),
                ("i-probed", "http://10.0.0.2:8080/healthz"),
            ] {
                registry
                    .register(&xdsd_store::redis::registry::RegisterInput {
                        namespace_id: &ns.id,
                        service,
                        service_id: "",
                        instance_key: id,
                        client_addr: "",
                        endpoint: "10.0.0.2:8080",
                        health_check_url: url,
                        weight: 1,
                        tags: &[],
                        heartbeat_ms: 10_000,
                    })
                    .await
                    .expect("注册失败");
            }
            xdsd_store::redis::health::record(
                registry.connection(),
                &ns.id,
                service,
                "i-probed",
                false,
            )
            .await
            .expect("写探测结果失败");
        }

        let body = body_text(
            router
                .clone()
                .oneshot(request("GET", &format!("{base}/instances.svg"), None, None))
                .await
                .expect("请求失败"),
        )
        .await;
        assert!(body.contains("1/2"), "没 URL 的按健康算：{body}");
        assert!(body.contains("#dfb317"), "掉了一个实例应画成黄色：{body}");

        // 服务名本身可以带点（`[A-Za-z0-9._-]`）：末段是固定的形态名，
        // 所以 `foo.svg` 就该按名字 `foo.svg` 查，而不是被当成「foo 的 svg」
        let dotted = format!("/api/badge/{}/foo.svg/available.svg", ns.name);
        let response = router
            .clone()
            .oneshot(request("GET", &dotted, None, None))
            .await
            .expect("请求失败");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "带点的名字不该被当成格式后缀"
        );

        // 空间不存在 → 灰色而不是 404：贴错名字不该显示成故障
        let unknown_ns = format!("/api/badge/{}x/{service}/available.svg", ns.name);
        let body = body_text(
            router
                .clone()
                .oneshot(request("GET", &unknown_ns, None, None))
                .await
                .expect("请求失败"),
        )
        .await;
        assert!(body.contains("#9f9f9f"), "{body}");

        {
            let registry = ctx.instance_registry().expect("应已装配");
            let mut registry = registry.lock().await;
            for id in ["i-plain", "i-probed"] {
                let _ = registry.deregister(&ns.id, service, id).await;
            }
        }
        xdsd_store::namespace::delete(&db, &meta, &ns.id).await.ok();
    }

    /// 可用性：窗口内的天记录聚合成 uptime 与档位；没数据时是 `null` 而不是 0%。
    #[tokio::test]
    async fn availability_aggregates_window_and_grades() {
        let (ctx, db) = ctx().await;
        let router = router(ctx.clone());
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let email = format!("t-avail-{}@example.test", std::process::id());
        let _ = xdsd_store::auth::delete_user(&db, &meta, &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta, &email, None, "correct horse")
            .await
            .expect("建用户失败");
        let admin = xdsd_store::rbac::resolve_role(&db, None, "admin")
            .await
            .expect("解析失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta, &user.id, None, &admin.id)
            .await
            .expect("绑定失败");
        let (token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let auth = Some(("authorization", format!("Bearer {}", token.expose())));

        let ns = xdsd_store::namespace::create(
            &db,
            &meta,
            &format!("t-avail-{}", std::process::id()),
            None,
            None,
            None,
        )
        .await
        .expect("建空间失败");
        let busy = xdsd_store::service::ensure(&db, &ns.id, "orders")
            .await
            .expect("建服务失败");
        let quiet = xdsd_store::service::ensure(&db, &ns.id, "payments")
            .await
            .expect("建服务失败");

        // 今天：一半时间没有存活实例 → 50% 不可用。
        // 日期借 store 的窗口计算拿（ctl 不直接依赖 sea-orm）
        let (_, day) = xdsd_store::availability::recent_range(&db, 1)
            .await
            .expect("读日期失败");
        // 可用率现在按「健康秒数 / 在线秒数」算：上半段必须把 healthy 写进去，
        // 只写 checked 会让它算成「在线但不健康」
        xdsd_store::availability::add_secs_with_health(&db, &ns.id, &busy.id, &day, 1_800, 1_800)
            .await
            .expect("写上午失败");
        xdsd_store::availability::add_secs_with_health(&db, &ns.id, &busy.id, &day, 1_800, 0)
            .await
            .expect("写下午失败");

        let response = router
            .clone()
            .oneshot(request(
                "GET",
                &format!("/api/v1/namespaces/{}/availability?days=1", ns.id),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let services = body["services"].as_array().expect("应是数组");

        let orders = services
            .iter()
            .find(|item| item["serviceId"] == busy.id.as_str())
            .expect("应含 orders");
        assert_eq!(orders["grade"], "down", "50% 不可用远超 1% 门槛：{orders}");
        let uptime = orders["uptime"].as_f64().expect("应有 uptime");
        assert!(
            (uptime - 0.5).abs() < 1e-6,
            "uptime 应为 50%，实际 {uptime}"
        );
        assert_eq!(orders["checkedSec"], 3_600);
        assert_eq!(orders["healthySec"], 1_800, "半段健康");
        assert_eq!(orders["days"].as_array().expect("应含天").len(), 1);

        // 没有任何记录的服务：uptime 为 null、档位 unknown——不是 0%
        let quiet_row = services
            .iter()
            .find(|item| item["serviceId"] == quiet.id.as_str())
            .expect("应含 payments");
        assert!(quiet_row["uptime"].is_null(), "{quiet_row}");
        assert_eq!(quiet_row["grade"], "unknown");

        // 一年窗口可查询；只返回有观测的天，由调用方补齐未知日期
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                &format!("/api/v1/namespaces/{}/availability?days=365", ns.id),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);

        // 超过一年直接报错，不静默截断
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                &format!("/api/v1/namespaces/{}/availability?days=366", ns.id),
                auth,
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        xdsd_store::namespace::delete(&db, &meta, &ns.id).await.ok();
        let _ = xdsd_store::auth::delete_user(&db, &meta, &email).await;
    }

    /// 真 PG：浏览器走 Cookie、CLI 走 Bearer，两者查同一张会话表。
    #[tokio::test]
    async fn cookie_and_bearer_share_one_session_table() {
        let (ctx, db) = ctx().await;
        let email = format!("t-http{}@example.test", std::process::id());
        let nickname = format!("t-http-{}", std::process::id());
        let _ = xdsd_store::auth::delete_user(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &email,
        )
        .await;
        xdsd_store::auth::create_user(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &email,
            Some(&nickname),
            "correct horse",
        )
        .await
        .expect("建用户失败");

        let router = router(ctx.clone());

        // 未认证：401（不是 403——没认出来）
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/ping", None, None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // 口令错：401
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/login",
                None,
                Some(login_body(&email, "wrong pass")),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        assert_eq!(
            body_json(response).await["error"]["code"],
            "invalid_credentials"
        );

        // 浏览器登录：邮箱大小写不敏感，令牌只进 Cookie，**响应体不含 token**
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/login",
                None,
                Some(login_body(&email.to_uppercase(), "correct horse")),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let set_cookie = response
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|value| value.to_str().ok())
            .expect("应下发 Cookie")
            .to_string();
        assert!(set_cookie.contains("HttpOnly"), "实际: {set_cookie}");
        assert!(set_cookie.contains("SameSite=Strict"), "实际: {set_cookie}");
        assert!(set_cookie.contains("Path=/"), "实际: {set_cookie}");
        let cookie = session_cookie_of(&response);
        let body = body_json(response).await;
        assert!(
            body.get("token").is_none(),
            "响应体不得包含令牌，否则 httpOnly 形同虚设：{body}"
        );
        assert_eq!(
            body["user"]["email"],
            email.as_str(),
            "回显归一化后的小写邮箱"
        );
        assert_eq!(body["user"]["nickname"], nickname.as_str());

        // 带 Cookie 通行
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/ping",
                Some(("cookie", cookie.clone())),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);

        let response = router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/auth/session",
                Some(("cookie", cookie.clone())),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["user"]["email"], email.as_str());

        // CLI 登录：同一个账号换 JSON 令牌，且**不设 Cookie**
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/token",
                None,
                Some(login_body(&email, "correct horse")),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response.headers().get(header::SET_COOKIE).is_none(),
            "令牌端点不该下发 Cookie"
        );
        let body = body_json(response).await;
        let token = body["token"].as_str().expect("应返回令牌").to_string();
        assert_eq!(token.len(), 64);

        // 同一个令牌当 Bearer 用：与 Cookie 查的是同一张表
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/ping",
                Some(("authorization", format!("Bearer {token}"))),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);

        // 伪造令牌：401
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/ping",
                Some(("authorization", format!("Bearer {}", "a".repeat(64)))),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // 登出：204 + 清 Cookie；服务端已吊销，旧 Cookie 立刻失效
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/logout",
                Some(("cookie", cookie.clone())),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let cleared = response
            .headers()
            .get(header::SET_COOKIE)
            .and_then(|value| value.to_str().ok())
            .expect("登出应清 Cookie");
        assert!(cleared.contains("Max-Age=0"), "实际: {cleared}");

        let response = router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/ping",
                Some(("cookie", cookie)),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "登出后旧 Cookie 必须失效"
        );

        xdsd_store::auth::delete_user(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &email,
        )
        .await
        .expect("清理失败");
    }

    /// CLI 通道：空库时能建第一个账号、能被吊销、限了网段就拒绝。
    ///
    /// 它是全库单例，所以这一个用例独占它。
    #[tokio::test]
    async fn cli_channel_builds_first_user_and_can_be_revoked() {
        let (ctx, db) = ctx().await;
        let router = router(ctx.clone());

        // 清场，签一枚不限网段的通道令牌（测试请求没有 ConnectInfo）
        for grant in xdsd_store::auth::list_cli_grants(&db)
            .await
            .expect("读失败")
        {
            xdsd_store::auth::revoke_cli_grant(
                &db,
                &xdsd_store::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None,
                },
                &grant.id,
            )
            .await
            .expect("清场失败");
        }
        let token = xdsd_store::auth::rotate_auto_cli_grant(&db, &[])
            .await
            .expect("签发失败");

        let email = format!("t-cli{}@example.test", std::process::id());
        let _ = xdsd_store::auth::delete_user(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &email,
        )
        .await;
        let bearer = Some(("authorization", format!("Bearer {}", token.expose())));

        // 通道凭据能建号——空库时这是唯一入口
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/users",
                bearer.clone(),
                Some(serde_json::json!({
                    "email": email,
                    "password": "correct horse",
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK, "通道凭据应能建号");
        assert_eq!(body_json(response).await["email"], email.as_str());

        // `/auth/session` 对通道凭据回 `user = null`
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/auth/session", bearer.clone(), None))
            .await
            .expect("请求失败");
        let body = body_json(response).await;
        assert!(body["user"].is_null(), "CLI 通道不属于任何账号：{body}");
        assert_eq!(body["kind"], "cli");
        assert!(
            body["expiresAt"].is_string(),
            "通道凭据也有过期时间（100 年），不靠空值表示长期：{body}"
        );

        // 吊销后立刻 401
        for grant in xdsd_store::auth::list_cli_grants(&db)
            .await
            .expect("读失败")
        {
            xdsd_store::auth::revoke_cli_grant(
                &db,
                &xdsd_store::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None,
                },
                &grant.id,
            )
            .await
            .expect("吊销失败");
        }
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/users", bearer.clone(), None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // 限了网段又拿不到来源地址：403（fail closed，不是放行）
        let cidr_token = xdsd_store::auth::rotate_auto_cli_grant(&db, &["10.0.0.0/8".to_string()])
            .await
            .expect("轮换失败");
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/users",
                Some(("authorization", format!("Bearer {}", cidr_token.expose()))),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);
        assert_eq!(body_json(response).await["error"]["code"], "ip_not_allowed");

        // 人工创建的授权：与自动的并存、列表可见、能按 id 单独吊销
        let caller = xdsd_store::auth::rotate_auto_cli_grant(&db, &[])
            .await
            .expect("轮换失败");
        let caller_bearer = Some(("authorization", format!("Bearer {}", caller.expose())));

        // 提示确认：全局一条，签发新凭据后会被清掉、提示重新出现
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/cli/ack",
                caller_bearer.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/auth/cli",
                caller_bearer.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(
            body_json(response).await["acknowledged"],
            true,
            "确认后应标记为已确认"
        );

        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/cli",
                caller_bearer.clone(),
                Some(serde_json::json!({ "allowedCidrs": ["192.168.1.0/24"] })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK, "应能人工创建一条授权");
        let created = body_json(response).await;
        let manual_id = created["id"].as_str().expect("应返回 id").to_string();
        let manual_token = created["token"].as_str().expect("应返回明文").to_string();
        assert_eq!(created["allowedCidrs"][0], "192.168.1.0/24");

        // 新建凭据 = 凭据变了，确认标记被清掉，提示要重新出现
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/auth/cli",
                caller_bearer.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(
            body_json(response).await["acknowledged"],
            false,
            "签发新凭据后确认标记必须清掉"
        );

        // 列表：自动的排前面、两条都在、都不带明文
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/auth/cli",
                caller_bearer.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let list = body_json(response).await;
        let grants = list["grants"].as_array().expect("应是数组");
        assert_eq!(grants.len(), 2, "自动 + 人工：{list}");
        assert_eq!(grants[0]["autoCreated"], true);
        assert_eq!(grants[1]["autoCreated"], false);
        assert!(
            grants.iter().all(|grant| grant.get("token").is_none()),
            "列表不得回显明文：{list}"
        );

        // 按 id 吊销人工那条：它立刻失效，自动那条不受影响
        let response = router
            .clone()
            .oneshot(request(
                "DELETE",
                &format!("/api/v1/auth/cli/{manual_id}"),
                caller_bearer.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let manual = xdsd_store::auth::Token::parse(&manual_token).expect("格式合法");
        assert!(
            xdsd_store::auth::authenticate(&db, &manual)
                .await
                .expect("校验失败")
                .is_none(),
            "吊销后人工令牌必须失效"
        );
        assert!(
            xdsd_store::auth::authenticate(&db, &caller)
                .await
                .expect("校验失败")
                .is_some(),
            "吊销人工授权不得影响 ctl 托管的那条"
        );

        // 清理：留下干净的单例状态给其他用例
        for grant in xdsd_store::auth::list_cli_grants(&db)
            .await
            .expect("读失败")
        {
            xdsd_store::auth::revoke_cli_grant(
                &db,
                &xdsd_store::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None,
                },
                &grant.id,
            )
            .await
            .expect("清理失败");
        }
        xdsd_store::auth::delete_user(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &email,
        )
        .await
        .expect("清理账号失败");
    }

    #[tokio::test]
    async fn logout_revokes_session() {
        let (ctx, db) = ctx().await;
        let router = router(ctx.clone());
        let email = format!("t-logout{}@example.test", std::process::id());
        let meta = || xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta(), &email, None, "correct horse")
            .await
            .expect("建用户失败");

        // 同一个人的两个会话，模拟两台设备
        let ttl = std::time::Duration::from_secs(3600);
        let (phone, _) = xdsd_store::auth::issue_token(&db, &user.id, "session", ttl, None, None)
            .await
            .expect("签发手机端失败");
        let (laptop, _) = xdsd_store::auth::issue_token(&db, &user.id, "session", ttl, None, None)
            .await
            .expect("签发笔记本端失败");
        let bearer = |token: &xdsd_store::auth::Token| {
            Some(("authorization", format!("Bearer {}", token.expose())))
        };

        // 手机端登出
        let response = router
            .clone()
            .oneshot(request("POST", "/api/v1/auth/logout", bearer(&phone), None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        // 手机端失效
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/ping", bearer(&phone), None))
            .await
            .expect("请求失败");
        assert_eq!(
            response.status(),
            StatusCode::UNAUTHORIZED,
            "登出的那端必须失效"
        );

        // 笔记本端仍然有效——这是「登出全踢」和「登出当前端」的分界
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/ping", bearer(&laptop), None))
            .await
            .expect("请求失败");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "登出当前设备不该影响其它设备"
        );

        let (records, _) = xdsd_store::audit::list(
            &db,
            &xdsd_store::audit::Filter {
                actor: Some(email.clone()),
                action: Some("user.logout".to_string()),
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .expect("查审计失败");
        assert_eq!(records.len(), 1, "登出应写一条 user.logout");

        xdsd_store::auth::delete_user(&db, &meta(), &email)
            .await
            .expect("清理失败");
    }

    /// 业务配置的 CRUD：写入即生效，内容随意（只查语法），版本历史与回滚可用。
    #[tokio::test]
    async fn configs_crud_versions_and_window() {
        let (ctx, db) = ctx().await;
        let router = router(ctx.clone());
        let namespace = xdsd_store::namespace::ensure_default(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
        )
        .await
        .expect("默认空间失败");
        let email = format!("t-cfg{}@example.test", std::process::id());
        let meta = || xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta(), &email, None, "correct horse")
            .await
            .expect("建用户失败");
        let admin = xdsd_store::rbac::resolve_role(&db, Some(&namespace.id), "admin")
            .await
            .expect("解析失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta(), &user.id, Some(&namespace.id), &admin.id)
            .await
            .expect("绑定失败");
        let (token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let auth = Some(("authorization", format!("Bearer {}", token.expose())));
        let base = format!("/api/v1/namespaces/{}/configs", namespace.id);
        let key = format!("cfg-{}", std::process::id());

        // 建配置：内容随便写，能解析就收
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &base,
                auth.clone(),
                Some(serde_json::json!({
                    "source": crate::testdb::doc(&key, "timeout_ms: 999999\nlb: magic"),
                })),
            ))
            .await
            .expect("请求失败");
        let status = response.status();
        let created = body_json(response).await;
        assert_eq!(status, StatusCode::CREATED, "响应体: {created}");
        let id = created["id"].as_str().expect("应有 id").to_string();
        assert_eq!(created["rev"], 1, "首个修订号为 1");
        assert_eq!(created["pending"], false, "默认立即生效");
        assert_eq!(
            created["source"],
            crate::testdb::doc(&key, "timeout_ms: 999999\nlb: magic"),
            "写入即生效：返回的就是原文（含根键）"
        );

        // 语法错的不能存
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &base,
                auth.clone(),
                Some(serde_json::json!({ "source": "broken: [1," })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // 更新：直接覆盖，rev 推进
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &format!("{base}/{id}"),
                auth.clone(),
                Some(serde_json::json!({
                    "source": crate::testdb::doc(&key, "timeout_ms: 12345"),
                    "rev": 1,
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let updated = body_json(response).await;
        assert_eq!(updated["rev"], 2);
        assert_eq!(
            updated["source"],
            crate::testdb::doc(&key, "timeout_ms: 12345")
        );

        // 旧 rev 再来一次：409
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &format!("{base}/{id}"),
                auth.clone(),
                Some(serde_json::json!({
                    "source": crate::testdb::doc(&key, "timeout_ms: 1"),
                    "rev": 1,
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::CONFLICT);

        // 版本历史：create + update 两条
        let history = body_json(
            router
                .clone()
                .oneshot(request(
                    "GET",
                    &format!("{base}/{id}/versions"),
                    auth.clone(),
                    None,
                ))
                .await
                .expect("请求失败"),
        )
        .await;
        let versions = history["versions"].as_array().expect("versions");
        assert_eq!(versions.len(), 2, "每次写入一行历史");
        let latest = versions[0]["version"].as_i64().expect("版本号");
        let first = versions[1]["version"].as_i64().expect("版本号");

        // diff：不传参数 = 当前 vs 当前，应无差异
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                &format!("{base}/{id}/diff"),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let same = body_json(response).await;
        assert_eq!(same["changes"].as_array().expect("changes").len(), 0);
        assert_eq!(same["from"], "current");
        assert_eq!(same["to"], "current");

        // diff：从首个版本到当前，应报出 timeout_ms 这一处
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                &format!("{base}/{id}/diff?from={first}"),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        let diff = body_json(response).await;
        let changes = diff["changes"].as_array().expect("changes");
        // 首个版本是 `timeout_ms: 999999` + `lb: magic`，更新后只剩 timeout_ms
        assert_eq!(changes.len(), 2, "一条改值 + 一条删字段，实际: {diff}");
        assert_eq!(changes[0]["path"], format!("{key}.lb"));
        assert_eq!(changes[0]["kind"], "removed");
        assert_eq!(changes[1]["path"], format!("{key}.timeout_ms"));
        assert_eq!(changes[1]["kind"], "changed");
        assert_eq!(changes[1]["from"], 999999);
        assert_eq!(changes[1]["to"], 12345);
        assert_eq!(diff["from"], first.to_string());
        assert_eq!(diff["to"], "current");

        // 回滚到首个版本
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("{base}/{id}/rollback"),
                auth.clone(),
                Some(serde_json::json!({ "version": first })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let rolled = body_json(response).await;
        assert_eq!(rolled["rolledBackFrom"], first);
        assert!(
            rolled["version"].as_i64().unwrap_or_default() > latest,
            "回滚必须产生更大的版本号"
        );
        assert_eq!(
            rolled["config"]["source"],
            crate::testdb::doc(&key, "timeout_ms: 999999\nlb: magic"),
            "回滚后内容应等于目标历史版本"
        );

        // 窗口：设成未来生效 → pending
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("{base}/{id}/window"),
                auth.clone(),
                Some(serde_json::json!({ "publishedAt": "2099-01-01T00:00:00.000000Z" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let scheduled = body_json(response).await;
        assert_eq!(scheduled["pending"], true, "未来时刻应标记定时生效");

        // 改回立即生效 + 设过期
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("{base}/{id}/window"),
                auth.clone(),
                Some(serde_json::json!({
                    "publishedAt": null,
                    "expiresAt": "2099-01-01T00:00:00.000000Z",
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let windowed = body_json(response).await;
        assert_eq!(windowed["pending"], false);
        assert_eq!(windowed["expired"], false);

        // 过去的过期时间**允许**：等于立刻下线但保留记录，管理面会给警告而不是拒绝
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("{base}/{id}/window"),
                auth.clone(),
                Some(serde_json::json!({ "expiresAt": "2000-01-01T00:00:00.000000Z" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK, "过去的过期时间应当允许");
        assert_eq!(body_json(response).await["expired"], true, "设完立刻过期");

        // 恢复成永不过期，后面的断言基于「生效中」
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("{base}/{id}/window"),
                auth.clone(),
                Some(serde_json::json!({ "expiresAt": null })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);

        // 无绑定的人：404
        let other_email = format!("t-cfg-out{}@example.test", std::process::id());
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &other_email).await;
        let outsider =
            xdsd_store::auth::create_user(&db, &meta(), &other_email, None, "correct horse")
                .await
                .expect("建用户失败");
        let (outsider_token, _) = xdsd_store::auth::issue_token(
            &db,
            &outsider.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                &base,
                Some((
                    "authorization",
                    format!("Bearer {}", outsider_token.expose()),
                )),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "无绑定应 404");

        // 策略配置：草稿/发布两态，发布时展开到 policy_target
        let policies_path = format!("/api/v1/namespaces/{}/policies", namespace.id);
        let services_path = format!("/api/v1/namespaces/{}/services", namespace.id);

        // 先注册一个服务（模拟注册路径），策略才有目标可挂
        let svc_name = format!("orders-{}", std::process::id());
        let svc = xdsd_store::service::ensure(&db, &namespace.id, &svc_name)
            .await
            .expect("建服务失败");
        let policy_name = format!("slow-api-{}", std::process::id());

        // 建策略：只落草稿
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &policies_path,
                auth.clone(),
                Some(serde_json::json!({
                    "name": policy_name,
                    "source": format!("priority: 10\nmatch:\n  type: explicit\n  services: [{svc_name}]\ntimeout_ms: 5000"),
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::CREATED);
        let created = body_json(response).await;
        let policy_id = created["id"].as_str().expect("应有 id").to_string();
        assert!(created["valueSource"].is_null(), "新建只落草稿");
        assert_eq!(
            created["targets"].as_array().expect("targets").len(),
            0,
            "草稿不展开"
        );

        // 内容不合规：400
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &policies_path,
                auth.clone(),
                Some(serde_json::json!({ "name": "bad", "source": "lb: magic" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // 发布：展开并推进配置层版本
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("{policies_path}/{policy_id}/publish"),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let published = body_json(response).await;
        assert!(
            published["version"].as_i64().unwrap_or_default() > 0,
            "发布推进配置层版本"
        );
        let targets = published["targets"].as_array().expect("targets");
        assert_eq!(targets.len(), 1, "发布后展开出一个服务");
        assert_eq!(targets[0]["serviceName"], svc_name);
        assert_eq!(targets[0]["matchedBy"], "explicit");
        let public_version = published["version"].as_i64().expect("版本号");

        // 服务清单能看到它（且是自动/人工建的都行）
        let listed = body_json(
            router
                .clone()
                .oneshot(request("GET", &services_path, auth.clone(), None))
                .await
                .expect("请求失败"),
        )
        .await;
        assert!(
            listed["services"]
                .as_array()
                .expect("services")
                .iter()
                .any(|one| one["name"] == svc_name.as_str()),
            "服务清单应包含刚注册的服务"
        );

        // 版本历史：一行 publish，带展开快照
        let history = body_json(
            router
                .clone()
                .oneshot(request(
                    "GET",
                    &format!("{policies_path}/{policy_id}/versions"),
                    auth.clone(),
                    None,
                ))
                .await
                .expect("请求失败"),
        )
        .await;
        let versions = history["versions"].as_array().expect("versions");
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0]["changeKind"], "publish");
        assert_eq!(versions[0]["targets"].as_array().expect("targets").len(), 1);

        // 禁用：清空目标并写版本
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("{policies_path}/{policy_id}/disable"),
                auth.clone(),
                Some(serde_json::json!({ "disabled": true })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let disabled = body_json(response).await;
        assert!(disabled["disabledAt"].is_string());
        assert_eq!(
            disabled["targets"].as_array().expect("targets").len(),
            0,
            "禁用后不再命中任何服务"
        );

        // 回滚到发布版本即恢复
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("{policies_path}/{policy_id}/rollback"),
                auth.clone(),
                Some(serde_json::json!({ "version": public_version })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let restored = body_json(response).await;
        assert!(restored["disabledAt"].is_null());
        assert_eq!(
            restored["targets"].as_array().expect("targets").len(),
            1,
            "回滚后重新展开"
        );

        // 清理
        xdsd_store::policy::delete(&db, &meta(), &policy_id)
            .await
            .ok();
        xdsd_store::service::delete(&db, &meta(), &svc.id)
            .await
            .ok();
        xdsd_store::config::delete(&db, &meta(), &id).await.ok();
        xdsd_store::rbac::revoke_all(&db, &meta(), &user.id, Some(&namespace.id))
            .await
            .ok();
        xdsd_store::auth::delete_user(&db, &meta(), &email)
            .await
            .ok();
        xdsd_store::auth::delete_user(&db, &meta(), &other_email)
            .await
            .ok();
        let _ = router;
    }

    /// 组合配置：CRUD、按成员 key 拼接的 resolved 产出、悬空成员跳过且可见。
    #[tokio::test]
    async fn combineds_crud_and_resolved() {
        let (ctx, db) = ctx().await;
        let router = router(ctx.clone());
        let namespace = xdsd_store::namespace::ensure_default(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
        )
        .await
        .expect("默认空间失败");
        let email = format!("t-cmb{}@example.test", std::process::id());
        let meta = || xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta(), &email, None, "correct horse")
            .await
            .expect("建用户失败");
        let admin = xdsd_store::rbac::resolve_role(&db, Some(&namespace.id), "admin")
            .await
            .expect("解析失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta(), &user.id, Some(&namespace.id), &admin.id)
            .await
            .expect("绑定失败");
        let (token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let auth = Some(("authorization", format!("Bearer {}", token.expose())));
        let base = format!("/api/v1/namespaces/{}/combined", namespace.id);
        let key = format!("cmb-{}", std::process::id());
        let pid = std::process::id();

        // 两个 base 配置 + 一个悬空引用
        let mk_cfg = |key: String, source: String| {
            let db = db.clone();
            let meta = meta();
            let ns = namespace.id.clone();
            async move {
                xdsd_store::config::create(
                    &db,
                    &meta,
                    &ns,
                    &crate::testdb::doc(&key, &source),
                    None,
                    None,
                )
                .await
                .expect("建配置失败")
            }
        };
        let cfg_a = mk_cfg(format!("a-{pid}"), "host: localhost\nport: 5432".into()).await;
        let cfg_b = mk_cfg(format!("b-{pid}"), "ttl: 30".into()).await;

        // 建组合：成员顺序 [a, ghost, b]
        let members = vec![
            serde_json::json!(cfg_a.key.as_str()),
            serde_json::json!("ghost"),
            serde_json::json!(cfg_b.key.as_str()),
        ];
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &base,
                auth.clone(),
                Some(serde_json::json!({ "key": key, "members": members })),
            ))
            .await
            .expect("请求失败");
        let status = response.status();
        let created = body_json(response).await;
        assert_eq!(status, StatusCode::CREATED, "响应体: {created}");
        let id = created["id"].as_str().expect("应有 id").to_string();
        assert_eq!(created["rev"], 1, "首个修订号为 1");
        let listed = created["members"].as_array().expect("members");
        assert_eq!(listed.len(), 3, "悬空引用也保留");
        assert_eq!(listed[0]["key"], cfg_a.key.as_str());
        assert_eq!(listed[0]["state"], "active");
        assert_eq!(listed[1]["key"], "ghost");
        assert_eq!(listed[1]["state"], "missing", "悬空引用应标 missing");
        assert_eq!(listed[2]["key"], cfg_b.key.as_str());

        // resolved：拼接产出（成员 key 一层 + 内容一层），ghost 进 skipped
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                &format!("{base}/{id}/resolved"),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let resolved = body_json(response).await;
        let yaml = resolved["yaml"].as_str().expect("yaml");
        let parsed = xdsd_core::yaml::parse_loose(yaml).expect("产出可解析");
        assert_eq!(parsed[cfg_a.key.as_str()]["host"], "localhost");
        assert_eq!(parsed[cfg_a.key.as_str()]["port"], 5432);
        assert_eq!(parsed[cfg_b.key.as_str()]["ttl"], 30);
        assert!(parsed.get("ghost").is_none(), "悬空成员不进产出");
        assert_eq!(
            resolved["skipped"].as_array().expect("skipped"),
            &vec![serde_json::json!("ghost")],
            "被跳过的成员要可见"
        );

        // 更新成员顺序：rev 推进，产出顺序随之变化
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &format!("{base}/{id}"),
                auth.clone(),
                Some(serde_json::json!({
                    "key": key,
                    "rev": 1,
                    "members": [cfg_b.key, cfg_a.key],
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let updated = body_json(response).await;
        assert_eq!(updated["rev"], 2);

        // 旧 rev 再来一次：409
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &format!("{base}/{id}"),
                auth.clone(),
                Some(serde_json::json!({ "key": key, "rev": 1, "members": [] })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::CONFLICT);

        // 禁用后 resolved 仍可预览（关系还在），但列表里带 disabledAt
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("{base}/{id}/disable"),
                auth.clone(),
                Some(serde_json::json!({ "disabled": true })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let disabled = body_json(response).await;
        assert!(!disabled["disabledAt"].is_null(), "禁用后应带 disabledAt");

        // 删除
        let response = router
            .clone()
            .oneshot(request(
                "DELETE",
                &format!("{base}/{id}"),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let response = router
            .clone()
            .oneshot(request("GET", &format!("{base}/{id}"), auth, None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // 清理
        xdsd_store::config::delete(&db, &meta(), &cfg_a.id)
            .await
            .ok();
        xdsd_store::config::delete(&db, &meta(), &cfg_b.id)
            .await
            .ok();
        xdsd_store::rbac::revoke_all(&db, &meta(), &user.id, Some(&namespace.id))
            .await
            .ok();
        xdsd_store::auth::delete_user(&db, &meta(), &email)
            .await
            .ok();
    }

    /// 密文：写入即封存——任何响应都不回明文；乐观锁、64KB 上限、删除可用。
    #[tokio::test]
    async fn secrets_crud_never_exposes_value() {
        let (ctx, db) = ctx().await;
        let router = router(ctx.clone());
        let namespace = xdsd_store::namespace::ensure_default(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
        )
        .await
        .expect("默认空间失败");
        let email = format!("t-sec{}@example.test", std::process::id());
        let meta = || xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta(), &email, None, "correct horse")
            .await
            .expect("建用户失败");
        let admin = xdsd_store::rbac::resolve_role(&db, Some(&namespace.id), "admin")
            .await
            .expect("解析失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta(), &user.id, Some(&namespace.id), &admin.id)
            .await
            .expect("绑定失败");
        let (token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let auth = Some(("authorization", format!("Bearer {}", token.expose())));
        let base = format!("/api/v1/namespaces/{}/secrets", namespace.id);
        // 进程 id + 纳秒时间戳：即使上一次运行异常退出留下了同 key 的行，
        // 也不会撞唯一约束（pid 单独用有复用风险）
        let run_id = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("系统时间异常")
                .as_nanos()
        );
        let key = format!("sec-{run_id}");
        let plaintext = "pg://app:hunter2@10.0.0.5/db";

        // 建：响应是元数据，绝无明文
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &base,
                auth.clone(),
                Some(serde_json::json!({ "key": key, "value": plaintext })),
            ))
            .await
            .expect("请求失败");
        let status = response.status();
        let created = body_json(response).await;
        assert_eq!(status, StatusCode::CREATED, "响应体: {created}");
        let id = created["id"].as_str().expect("应有 id").to_string();
        assert!(
            created.get("value").is_none(),
            "响应不得含值字段: {created}"
        );
        assert!(
            created.to_string().find("hunter2").is_none(),
            "明文不得出现"
        );
        assert_eq!(created["rev"], 1);
        assert_eq!(created["keyId"].is_string(), true, "应带密钥版本标识");

        // 列表与单条：同样只有元数据
        let listed = body_json(
            router
                .clone()
                .oneshot(request("GET", &base, auth.clone(), None))
                .await
                .expect("请求失败"),
        )
        .await;
        assert!(
            listed.to_string().find("hunter2").is_none(),
            "列表不得含明文: {listed}"
        );
        let one = body_json(
            router
                .clone()
                .oneshot(request("GET", &format!("{base}/{id}"), auth.clone(), None))
                .await
                .expect("请求失败"),
        )
        .await;
        assert!(one.to_string().find("hunter2").is_none());

        // 更新：rev 推进，依然不回明文
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &format!("{base}/{id}"),
                auth.clone(),
                Some(serde_json::json!({
                    "key": key,
                    "value": "rotated-plain",
                    "rev": 1,
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let updated = body_json(response).await;
        assert_eq!(updated["rev"], 2);
        assert!(updated.to_string().find("rotated-plain").is_none());

        // 旧 rev：409
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &format!("{base}/{id}"),
                auth.clone(),
                Some(serde_json::json!({ "key": key, "value": "x", "rev": 1 })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::CONFLICT);

        // 超过 64KB：400
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &base,
                auth.clone(),
                Some(serde_json::json!({
                    "key": "too-big",
                    "value": "x".repeat(64 * 1024 + 1),
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // 业务配置引用它：GET 回模板原文（只有引用，无值）
        let cfg_key = format!("use-sec-{run_id}");
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("/api/v1/namespaces/{}/configs", namespace.id),
                auth.clone(),
                Some(serde_json::json!({
                    "key": cfg_key,
                    "source": format!("database_url: ${{{{ secrets.{key} }}}}\n"),
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::CREATED);
        let cfg = body_json(response).await;
        let cfg_id = cfg["id"].as_str().expect("应有 id").to_string();
        assert!(
            cfg["source"]
                .as_str()
                .unwrap_or_default()
                .contains(&format!("${{{{ secrets.{key} }}}}")),
            "配置原文保留引用模板: {}",
            cfg["source"]
        );

        // 删除：204，随后 404
        let response = router
            .clone()
            .oneshot(request(
                "DELETE",
                &format!("{base}/{id}"),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let response = router
            .clone()
            .oneshot(request("GET", &format!("{base}/{id}"), auth, None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // 清理
        xdsd_store::config::delete(&db, &meta(), &cfg_id).await.ok();
        xdsd_store::rbac::revoke_all(&db, &meta(), &user.id, Some(&namespace.id))
            .await
            .ok();
        xdsd_store::auth::delete_user(&db, &meta(), &email)
            .await
            .ok();
    }

    /// 系统设置的三个口：公开值免登录、配置定义要登录、写入按定义校验。
    #[tokio::test]
    async fn settings_public_definitions_and_write() {
        let (ctx, db) = ctx().await;
        let meta = || xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let email = format!("t-settings{}@example.test", std::process::id());
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta(), &email, None, "correct horse")
            .await
            .expect("建用户失败");
        // `settings` 对象只授予系统级 admin
        let admin = xdsd_store::rbac::resolve_role(&db, None, "admin")
            .await
            .expect("解析失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta(), &user.id, None, &admin.id)
            .await
            .expect("绑定失败");
        let (token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let auth = Some(("authorization", format!("Bearer {}", token.expose())));
        let router = router(ctx.clone());

        // ① 公开值：免登录，只有 `public = true` 的那几个
        xdsd_store::settings::delete(&db, xdsd_store::settings::UI_TITLE_KEY)
            .await
            .ok();
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/settings/public", None, None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK, "公开路由不该要求登录");
        assert_eq!(
            response
                .headers()
                .get(header::CACHE_CONTROL)
                .and_then(|value| value.to_str().ok()),
            Some("no-cache")
        );
        let body = body_json(response).await;
        assert_eq!(body["settings"]["ui.title"], "xdsd", "缺省用定义里的默认值");
        assert!(
            body["settings"].get("data_plane.auth").is_none(),
            "public=false 的项不该下发: {body}"
        );
        assert!(
            body["settings"]
                .get(xdsd_store::settings::SECRETS_MASTER_KEY)
                .is_none(),
            "密钥材料不能免登录可读"
        );

        // ② 配置定义：必须登录
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/settings", None, None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/settings", auth.clone(), None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let listed = body["settings"].as_array().expect("应是数组");
        let keys: Vec<&str> = listed
            .iter()
            .filter_map(|item| item["def"]["key"].as_str())
            .collect();
        assert!(keys.contains(&"ui.title"), "可见项都该在列表里: {keys:?}");
        assert!(keys.contains(&"data_plane.auth"));
        assert!(
            keys.contains(&xdsd_store::settings::SECRETS_MASTER_KEY),
            "主密钥是普通可见项（值另行掩码）: {keys:?}"
        );
        assert!(
            !keys.contains(&xdsd_store::settings::CLI_ACK_KEY),
            "内部状态键不是设置项"
        );
        // 定义里带了渲染所需的一切
        let first = &listed[0];
        assert!(first["def"]["kind"].is_string() && first["def"]["control"].is_string());
        assert!(first["def"]["texts"]["zhCn"]["title"].is_string());

        // ③ 写入：合法值落库、公开值立刻变；非法值与绝密键都被拒
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                "/api/v1/settings/ui.title",
                auth.clone(),
                Some(serde_json::json!({ "value": "运维台" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["value"], "运维台");
        let public = body_json(
            router
                .clone()
                .oneshot(request("GET", "/api/v1/settings/public", None, None))
                .await
                .expect("请求失败"),
        )
        .await;
        assert_eq!(public["settings"]["ui.title"], "运维台");

        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                "/api/v1/settings/ui.title",
                auth.clone(),
                Some(serde_json::json!({ "value": "x".repeat(33) })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(response).await["error"]["code"], "invalid_value");

        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                "/api/v1/settings/push.paused",
                auth.clone(),
                Some(serde_json::json!({ "value": "true" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(
            response.status(),
            StatusCode::BAD_REQUEST,
            "布尔项不收字符串"
        );

        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &format!(
                    "/api/v1/settings/{}",
                    xdsd_store::settings::SECRETS_MASTER_KEY
                ),
                auth.clone(),
                Some(serde_json::json!({ "value": "x" })),
            ))
            .await
            .expect("请求失败");
        // 主密钥走通用写入："x" 不是合法密钥，理由要具体到值本身
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(response).await["error"]["code"], "invalid_value");

        // 内部状态键根本不在清单里 → 404
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &format!("/api/v1/settings/{}", xdsd_store::settings::CLI_ACK_KEY),
                auth.clone(),
                Some(serde_json::json!({ "value": "x" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "内部状态键不是设置项"
        );

        // 清场：设置值与账号都归位
        xdsd_store::settings::delete(&db, xdsd_store::settings::UI_TITLE_KEY)
            .await
            .ok();
        xdsd_store::settings::delete(&db, xdsd_store::settings::PUSH_PAUSED_KEY)
            .await
            .ok();
        xdsd_store::rbac::revoke_all(&db, &meta(), &user.id, None)
            .await
            .ok();
        xdsd_store::auth::delete_user(&db, &meta(), &email)
            .await
            .ok();
    }

    /// `/api/ws` 的握手保护：没票据连不上、票据不对连不上、跨站来源被拒。
    ///
    /// 真正建立连接的部分（101 + 帧收发）跑不了 `oneshot`（没有真实 TCP 连接），
    /// 那部分靠真机冒烟确认；这里守住「谁能握上手」这个边界。
    #[tokio::test]
    async fn ws_handshake_needs_ticket_and_same_origin() {
        let (ctx, db) = ctx().await;
        let meta = || xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let email = format!("t-ws{}@example.test", std::process::id());
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta(), &email, None, "correct horse")
            .await
            .expect("建用户失败");
        let (token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let session_id = xdsd_store::auth::authenticate(&db, &token)
            .await
            .expect("校验失败")
            .expect("会话应有效")
            .session_id;
        let ticket = xdsd_store::auth::issue_ws_ticket(&session_id);
        let router = router(ctx.with_ui(true));

        // ① 一张票都不带：握手阶段就 401
        let response = router
            .clone()
            .oneshot(upgrade_request("localhost", None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // ② 伪造的票（换掉会话 id）：签名对不上，同样 401
        let forged = ticket.replace(&session_id, "00000000-0000-0000-0000-000000000000");
        let response = router
            .clone()
            .oneshot(upgrade_request("localhost", Some(&forged)))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

        // ③ 票是对的，但来源跨站：403（WebSocket 不受 CORS 约束，必须自己拦）
        let response = router
            .clone()
            .oneshot(upgrade_request("evil.example", Some(&ticket)))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::FORBIDDEN);

        // ④ 票 + 同源：两道都过，止步于「没有可升级的连接」（`oneshot` 无真实 TCP）
        let response = router
            .clone()
            .oneshot(upgrade_request("localhost", Some(&ticket)))
            .await
            .expect("请求失败");
        assert_eq!(
            response.status(),
            StatusCode::UPGRADE_REQUIRED,
            "应当越过票据与来源校验，止步于提取器的连接检查"
        );

        xdsd_store::auth::delete_user(&db, &meta(), &email)
            .await
            .ok();
    }

    /// 会话响应里带 WS 票据，`/auth/ws-ticket` 也能单独换一张（重连只换票）。
    #[tokio::test]
    async fn session_and_ws_ticket_endpoint_issue_tickets() {
        let (ctx, db) = ctx().await;
        let meta = || xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let email = format!("t-wsticket{}@example.test", std::process::id());
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta(), &email, None, "correct horse")
            .await
            .expect("建用户失败");
        let (token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let auth = Some(("authorization", format!("Bearer {}", token.expose())));
        let router = router(ctx.clone());

        let session = body_json(
            router
                .clone()
                .oneshot(request("GET", "/api/v1/auth/session", auth.clone(), None))
                .await
                .expect("请求失败"),
        )
        .await;
        let ticket = session["ws"]["ticket"].as_str().expect("会话应带票据");
        assert_eq!(session["ws"]["expiresIn"], 60);
        let session_id = xdsd_store::auth::authenticate(&db, &token)
            .await
            .expect("校验失败")
            .expect("会话应有效")
            .session_id;
        assert_eq!(
            xdsd_store::auth::verify_ws_ticket(ticket).as_deref(),
            Some(session_id.as_str()),
            "票据应指向当前会话"
        );

        // 单独换票：不登录拿不到
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/auth/ws-ticket", None, None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
        let refreshed = body_json(
            router
                .clone()
                .oneshot(request("GET", "/api/v1/auth/ws-ticket", auth, None))
                .await
                .expect("请求失败"),
        )
        .await;
        assert!(
            xdsd_store::auth::verify_ws_ticket(refreshed["ticket"].as_str().expect("ticket"))
                .is_some()
        );

        xdsd_store::auth::delete_user(&db, &meta(), &email)
            .await
            .ok();
    }

    /// 一条形状合法的 WebSocket 升级请求（`Origin` 主机名与票据由调用方指定）。
    fn upgrade_request(origin_host: &str, ticket: Option<&str>) -> Request<Body> {
        let uri = match ticket {
            Some(ticket) => format!("/api/ws?ticket={ticket}"),
            None => "/api/ws".to_string(),
        };
        Request::builder()
            .method("GET")
            .uri(uri)
            .header(header::HOST, "localhost")
            .header(header::ORIGIN, format!("http://{origin_host}:15002"))
            .header(header::CONNECTION, "upgrade")
            .header(header::UPGRADE, "websocket")
            .header(header::SEC_WEBSOCKET_VERSION, "13")
            // 16 字节随机数的 base64，形状对就行
            .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==")
            .body(Body::empty())
            .expect("构造请求失败")
    }

    /// 主密钥是一条普通设置项，但**可写不可读**：列表里有它、值是空串，
    /// 写入通道走通用的 `PUT /settings/{key}`（store 层会先重加密存量再落库）。
    ///
    /// 这里**不真的换钥**：换钥会把全库密文重加密，而测试库与其它用例共享。
    /// 只验证「值被掩码、空值/错值被拒、写入通道没有 404」，真正的事务语义由
    /// store 的 `import_master_key_rotates_and_reencrypts` 覆盖。
    #[tokio::test]
    async fn master_key_is_readable_as_empty_and_writable() {
        let (ctx, db) = ctx().await;
        let router = router(ctx.clone());
        let meta = || xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let email = format!("t-mkey{}@example.test", std::process::id());
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta(), &email, None, "correct horse")
            .await
            .expect("建用户失败");
        let admin = xdsd_store::rbac::resolve_role(&db, None, "admin")
            .await
            .expect("解析失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta(), &user.id, None, &admin.id)
            .await
            .expect("绑定失败");
        let (token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let auth = Some(("authorization", format!("Bearer {}", token.expose())));

        // 列表里有它，但值是空串——密钥材料不出读接口
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/settings", auth.clone(), None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let list = body_json(response).await;
        let entry = list["settings"]
            .as_array()
            .and_then(|items| {
                items
                    .iter()
                    .find(|item| item["def"]["key"] == "secrets.master_key")
            })
            .expect("主密钥应出现在设置列表里");
        assert_eq!(entry["value"], "", "读到的必须是空串: {entry}");
        assert_eq!(entry["def"]["editable"], true, "它可编辑");
        assert_eq!(entry["def"]["public"], false, "它不公开");

        // 公开接口里没有它
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/settings/public", None, None))
            .await
            .expect("请求失败");
        let public = body_json(response).await;
        assert!(
            public["settings"].get("secrets.master_key").is_none(),
            "密钥不能进公开设置: {public}"
        );

        // 空值 = 不改：200 且回空串，库里密钥不动
        let before = xdsd_store::secret::test_master_key_value(&db)
            .await
            .expect("读密钥失败");
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                "/api/v1/settings/secrets.master_key",
                auth.clone(),
                Some(serde_json::json!({ "value": "" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK, "留空不是错误");
        assert_eq!(
            body_json(response).await["value"],
            "",
            "回给调用方的仍是空串"
        );
        assert_eq!(
            xdsd_store::secret::test_master_key_value(&db)
                .await
                .expect("读密钥失败"),
            before,
            "空值不该换钥"
        );

        // 不是合法密钥：同样 400，且是「值不行」而不是 404（隐藏项也不该 404）
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                "/api/v1/settings/secrets.master_key",
                auth.clone(),
                Some(serde_json::json!({ "value": "not-a-key!" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let body = body_json(response).await;
        assert_eq!(body["error"]["code"], "invalid_value");

        // 库里仍是对象形态、密钥没被动过（失败的写入不该留下任何痕迹）
        let status = xdsd_store::secret::master_key_info(&db)
            .await
            .expect("主密钥应就绪");
        assert!(
            status.origin == "system_generated" || status.origin == "user_provided",
            "origin 应为约定值: {}",
            status.origin
        );
        assert_eq!(status.key_id.len(), 8, "派生标识仍是 8 位 hex");

        xdsd_store::rbac::revoke_all(&db, &meta(), &user.id, None)
            .await
            .ok();
        xdsd_store::auth::delete_user(&db, &meta(), &email)
            .await
            .ok();
    }

    /// 审计窗口：列表要求显式给出，用例按当前时间取「前后各一天」，
    /// 既不硬编码日期（会过期），也不超过 30 天的跨度上限。
    fn audit_window() -> (String, String) {
        let now = chrono::Utc::now();
        let stamp = |at: chrono::DateTime<chrono::Utc>| {
            at.to_rfc3339_opts(chrono::SecondsFormat::Micros, true)
        };
        (
            stamp(now - chrono::Duration::hours(24)),
            stamp(now + chrono::Duration::hours(24)),
        )
    }

    /// 审计查询：能按条件过滤，游标必须成对（只给一半要 400，而不是静默从头查）。
    #[tokio::test]
    async fn audits_list_filters_and_requires_cursor_pair() {
        let (ctx, db) = ctx().await;
        let router = router(ctx.clone());
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let email = "t-audit@example.test".to_string();
        let _ = xdsd_store::auth::delete_user(&db, &meta, &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta, &email, None, "correct horse")
            .await
            .expect("建用户失败");
        let admin = xdsd_store::rbac::resolve_role(&db, None, "admin")
            .await
            .expect("解析失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta, &user.id, None, &admin.id)
            .await
            .expect("绑定失败");
        let (token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let auth = Some(("authorization", format!("Bearer {}", token.expose())));

        // 造一条审计：建空间会写 namespace.create
        let name = format!("t-audit-{}", std::process::id());
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/namespaces",
                auth.clone(),
                Some(serde_json::json!({ "name": name })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::CREATED);

        // 按动作过滤能查到；payload 里不含 old/new 值
        let (from, to) = audit_window();
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                &format!("/api/v1/audits?action=namespace.create&limit=5&from={from}&to={to}"),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        let rows = body["audits"].as_array().expect("应是数组");
        assert!(!rows.is_empty(), "应查到建空间的审计: {body}");
        assert!(
            rows[0].get("oldValue").is_none() && rows[0].get("newValue").is_none(),
            "列表不该带变更值: {body}"
        );
        assert_eq!(body["hasMore"].is_boolean(), true);

        // 游标只给一半：400，不静默退化成「从头查」
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/audits?before=2026-01-01T00:00:00Z",
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(response).await["error"]["code"], "invalid_cursor");

        let _ = xdsd_store::rbac::revoke_all(&db, &meta, &user.id, None).await;
        let _ = xdsd_store::auth::delete_user(&db, &meta, &email).await;
    }

    /// 实例列表：进程内没有注册表连接时回 503，而不是「空列表」——
    /// 前者是「查不了」，后者会被误读成「没有实例」。
    #[tokio::test]
    async fn instances_without_registry_is_unavailable() {
        let (ctx, db) = ctx().await;
        let router = router(ctx.clone());
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let email = "t-inst@example.test".to_string();
        let _ = xdsd_store::auth::delete_user(&db, &meta, &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta, &email, None, "correct horse")
            .await
            .expect("建用户失败");
        let admin = xdsd_store::rbac::resolve_role(&db, None, "admin")
            .await
            .expect("解析失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta, &user.id, None, &admin.id)
            .await
            .expect("绑定失败");
        let (token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let auth = Some(("authorization", format!("Bearer {}", token.expose())));

        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/namespaces",
                auth.clone(),
                Some(serde_json::json!({ "name": format!("t-inst-{}", std::process::id()) })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::CREATED);
        let ns_id = body_json(response).await["id"]
            .as_str()
            .expect("应有 id")
            .to_string();

        // 建空间不自动授权：先把自己加进去，否则空间级判定会先回 404，
        // 测不到「注册表未连接」这个分支
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("/api/v1/namespaces/{ns_id}/members"),
                auth.clone(),
                Some(serde_json::json!({ "user": email, "role": "admin" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);

        let response = router
            .clone()
            .oneshot(request(
                "GET",
                &format!("/api/v1/namespaces/{ns_id}/instances"),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(
            response.status(),
            StatusCode::SERVICE_UNAVAILABLE,
            "没有注册表连接时应明说不可用"
        );

        let _ = xdsd_store::rbac::revoke_all(&db, &meta, &user.id, None).await;
        let _ = xdsd_store::auth::delete_user(&db, &meta, &email).await;
    }

    /// 自定义角色：能建、策略随角色走、能删；**不能授出自己没有的权限**。
    ///
    /// 最后一条是这块的核心：拿到 `member:write` 就能造角色的话，等于人人可以
    /// 自封管理员。`can_grant` 要求每条策略都在创建者自己的权限内，这里用一个
    /// 只有 `member:write` + `config:read` 的账号去撞它。
    #[tokio::test]
    async fn custom_roles_cannot_grant_more_than_the_creator_has() {
        let (ctx, db) = ctx().await;
        let router = router(ctx.clone());
        let meta = || xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let tail = std::process::id();

        // 系统管理员：建空间、建角色
        let admin_email = format!("t-crole-admin{tail}@example.test");
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &admin_email).await;
        let admin =
            xdsd_store::auth::create_user(&db, &meta(), &admin_email, None, "correct horse")
                .await
                .expect("建管理员失败");
        let system_admin = xdsd_store::rbac::resolve_role(&db, None, "admin")
            .await
            .expect("解析失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta(), &admin.id, None, &system_admin.id)
            .await
            .expect("授管理员失败");
        let (admin_token, _) = xdsd_store::auth::issue_token(
            &db,
            &admin.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let admin_auth = Some(("authorization", format!("Bearer {}", admin_token.expose())));

        let ns_name = format!("t-crole-{tail}");
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/namespaces",
                admin_auth.clone(),
                Some(serde_json::json!({ "name": ns_name })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::CREATED);
        let ns_id = body_json(response).await["id"]
            .as_str()
            .expect("应有 id")
            .to_string();
        let roles_path = format!("/api/v1/namespaces/{ns_id}/roles");

        // 建一个只有 config:read 的角色
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &roles_path,
                admin_auth.clone(),
                Some(serde_json::json!({
                    "key": "cfg-reader",
                    "name": "配置只读",
                    "description": "只能看配置",
                    "policies": [{ "obj": "config", "act": "read" }]
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let list = body_json(response).await;
        let created = list["roles"]
            .as_array()
            .expect("应是数组")
            .iter()
            .find(|role| role["key"] == "cfg-reader")
            .expect("应能查到新角色");
        assert_eq!(created["builtin"], false);
        assert_eq!(
            created["policies"],
            serde_json::json!([{ "obj": "config", "act": "read" }])
        );

        // 系统级对象不给配：配了也不生效，当场拒绝比静默无效好
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &roles_path,
                admin_auth.clone(),
                Some(serde_json::json!({
                    "key": "sneaky",
                    "name": "偷渡",
                    "policies": [{ "obj": "user", "act": "read" }]
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body_json(response).await["error"]["code"],
            "system_only_object"
        );

        // 再建一个只有 member:write 的角色，绑给普通账号 B
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &roles_path,
                admin_auth.clone(),
                Some(serde_json::json!({
                    "key": "member-only",
                    "name": "只管成员",
                    "policies": [{ "obj": "member", "act": "write" }]
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);

        let user_email = format!("t-crole-user{tail}@example.test");
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &user_email).await;
        let user = xdsd_store::auth::create_user(&db, &meta(), &user_email, None, "correct horse")
            .await
            .expect("建账号失败");
        for role_key in ["member-only", "cfg-reader"] {
            let response = router
                .clone()
                .oneshot(request(
                    "POST",
                    &format!("/api/v1/namespaces/{ns_id}/members"),
                    admin_auth.clone(),
                    Some(serde_json::json!({ "user": user_email, "role": role_key })),
                ))
                .await
                .expect("请求失败");
            assert_eq!(response.status(), StatusCode::OK, "绑 {role_key} 应成功");
        }
        let (user_token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let user_auth = Some(("authorization", format!("Bearer {}", user_token.expose())));

        // B 有 member:write，能进这个接口；授 config:read（他有）→ 通过
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &roles_path,
                user_auth.clone(),
                Some(serde_json::json!({
                    "key": "b-allowed",
                    "name": "B 能授的",
                    "policies": [{ "obj": "config", "act": "read" }]
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "授出自己有的权限应当允许"
        );

        // 授 config:write（他没有）→ 403。这一条是整块的安全底线
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &roles_path,
                user_auth.clone(),
                Some(serde_json::json!({
                    "key": "b-escalate",
                    "name": "越权",
                    "policies": [{ "obj": "config", "act": "write" }]
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "不能授出自己没有的权限"
        );
        assert_eq!(
            body_json(response).await["error"]["code"],
            "exceeds_own_permissions"
        );
        // 失败不该留下半成品角色
        let roles = xdsd_store::rbac::list_roles(&db, Some(&ns_id))
            .await
            .expect("列角色失败");
        assert!(
            !roles.iter().any(|role| role.key == "b-escalate"),
            "越权的创建不该落库"
        );

        // 内置角色不能删、不能改策略
        let builtin = roles
            .iter()
            .find(|role| role.builtin)
            .expect("应有内置角色")
            .clone();
        let response = router
            .clone()
            .oneshot(request(
                "DELETE",
                &format!("/api/v1/namespaces/{ns_id}/roles/{}", builtin.id),
                admin_auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // 删自定义角色：绑定随之级联删除
        let custom = roles
            .iter()
            .find(|role| role.key == "cfg-reader")
            .expect("应有 cfg-reader")
            .clone();
        let response = router
            .clone()
            .oneshot(request(
                "DELETE",
                &format!("/api/v1/namespaces/{ns_id}/roles/{}", custom.id),
                admin_auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let remaining = xdsd_store::rbac::namespace_role_keys(&db, &user.id, &ns_id)
            .await
            .expect("查角色失败");
        assert!(
            !remaining.iter().any(|key| key == "cfg-reader"),
            "删角色应级联删绑定: {remaining:?}"
        );

        // 清理
        let _ = xdsd_store::namespace::delete(&db, &meta(), &ns_id).await;
        let _ = xdsd_store::rbac::revoke_all(&db, &meta(), &admin.id, None).await;
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &admin_email).await;
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &user_email).await;
    }

    /// 空间改名：改成功、撞名 409、非法名 400，且审计留了旧名字。
    #[tokio::test]
    async fn namespace_can_be_renamed_with_conflict_and_audit() {
        let (ctx, db) = ctx().await;
        let router = router(ctx.clone());
        let meta = || xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };

        let email = "t-rename@example.test".to_string();
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta(), &email, None, "correct horse")
            .await
            .expect("建账号失败");
        let admin = xdsd_store::rbac::resolve_role(&db, None, "admin")
            .await
            .expect("解析失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta(), &user.id, None, &admin.id)
            .await
            .expect("授管理员失败");
        let (token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let auth = Some(("authorization", format!("Bearer {}", token.expose())));

        // 建两个空间：改名要能撞上第二个
        let tail = std::process::id();
        let mut ids = Vec::new();
        for name in [format!("t-ren-a-{tail}"), format!("t-ren-b-{tail}")] {
            let response = router
                .clone()
                .oneshot(request(
                    "POST",
                    "/api/v1/namespaces",
                    auth.clone(),
                    Some(serde_json::json!({ "name": name })),
                ))
                .await
                .expect("请求失败");
            assert_eq!(response.status(), StatusCode::CREATED);
            ids.push(
                body_json(response).await["id"]
                    .as_str()
                    .expect("应有 id")
                    .to_string(),
            );
        }
        let (first, second) = (ids[0].clone(), ids[1].clone());

        // 正常改名
        let new_name = format!("t-ren-renamed-{tail}");
        let response = router
            .clone()
            .oneshot(request(
                "PATCH",
                &format!("/api/v1/namespaces/{first}"),
                auth.clone(),
                Some(serde_json::json!({ "name": new_name })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["name"], new_name);

        // 撞名 → 409
        let taken = format!("t-ren-b-{tail}");
        let response = router
            .clone()
            .oneshot(request(
                "PATCH",
                &format!("/api/v1/namespaces/{first}"),
                auth.clone(),
                Some(serde_json::json!({ "name": taken })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        assert_eq!(body_json(response).await["error"]["code"], "duplicate_name");

        // 非法名 → 400，且名字没被改动
        let response = router
            .clone()
            .oneshot(request(
                "PATCH",
                &format!("/api/v1/namespaces/{first}"),
                auth.clone(),
                Some(serde_json::json!({ "name": "Bad Name!" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        let record = xdsd_store::namespace::get(&db, &first)
            .await
            .expect("查空间失败")
            .expect("空间应还在");
        assert_eq!(record.name, new_name, "失败的改名不该落库");

        // selector 可以单独改；非法 selector 被拒且不落库
        let response = router
            .clone()
            .oneshot(request(
                "PATCH",
                &format!("/api/v1/namespaces/{first}"),
                auth.clone(),
                Some(serde_json::json!({ "selector": "env=prod,team=infra" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["selector"], "env=prod,team=infra");

        let response = router
            .clone()
            .oneshot(request(
                "PATCH",
                &format!("/api/v1/namespaces/{first}"),
                auth.clone(),
                Some(serde_json::json!({ "selector": "=bad" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            body_json(response).await["error"]["code"],
            "invalid_selector"
        );
        let record = xdsd_store::namespace::get(&db, &first)
            .await
            .expect("查空间失败")
            .expect("空间应还在");
        assert_eq!(
            record.selector.as_deref(),
            Some("env=prod,team=infra"),
            "失败的 selector 编辑不该落库"
        );

        // 审计里能查到旧名字
        let (records, _) = xdsd_store::audit::list(
            &db,
            &xdsd_store::audit::Filter {
                namespace_id: Some(first.clone()),
                limit: 50,
                ..Default::default()
            },
        )
        .await
        .expect("查审计失败");
        let renamed = records
            .iter()
            .find(|record| {
                record.action == "namespace.update"
                    && record
                        .old_value
                        .as_deref()
                        .unwrap_or_default()
                        .contains(&format!("t-ren-a-{tail}"))
            })
            .expect("应有改名前的 namespace.update 审计");
        let old_value = renamed.old_value.as_deref().unwrap_or_default();
        assert!(
            old_value.contains(&format!("t-ren-a-{tail}")),
            "审计应记旧名字: {old_value}"
        );

        let _ = xdsd_store::namespace::delete(&db, &meta(), &first).await;
        let _ = xdsd_store::namespace::delete(&db, &meta(), &second).await;
        let _ = xdsd_store::rbac::revoke_all(&db, &meta(), &user.id, None).await;
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &email).await;
    }

    /// 空间成员角色：整体替换能精确减掉一个角色，空集合等于移出空间。
    ///
    /// `POST /members` 是「加一个」（`rbac::grant`，幂等），连调两次会得到两个角色；
    /// 想只留一个必须走 `PUT .../roles`——用「先 DELETE 再 POST」拼两步，中间失败会
    /// 让人短暂失去全部权限。
    #[tokio::test]
    async fn member_roles_can_be_replaced_without_dropping_all() {
        let (ctx, db) = ctx().await;
        let router = router(ctx.clone());
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };

        // 系统管理员负责建空间与加人
        let admin_email = "t-mroles-admin@example.test".to_string();
        let _ = xdsd_store::auth::delete_user(&db, &meta, &admin_email).await;
        let admin = xdsd_store::auth::create_user(&db, &meta, &admin_email, None, "correct horse")
            .await
            .expect("建管理员失败");
        let admin_role = xdsd_store::rbac::resolve_role(&db, None, "admin")
            .await
            .expect("解析失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta, &admin.id, None, &admin_role.id)
            .await
            .expect("授管理员失败");
        let (token, _) = xdsd_store::auth::issue_token(
            &db,
            &admin.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let auth = Some(("authorization", format!("Bearer {}", token.expose())));

        let name = format!("t-mroles-{}", std::process::id());
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/namespaces",
                auth.clone(),
                Some(serde_json::json!({ "name": name })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::CREATED);
        let ns_id = body_json(response).await["id"]
            .as_str()
            .expect("应有 id")
            .to_string();

        let member_email = "t-mroles-user@example.test".to_string();
        let _ = xdsd_store::auth::delete_user(&db, &meta, &member_email).await;
        let member =
            xdsd_store::auth::create_user(&db, &meta, &member_email, None, "correct horse")
                .await
                .expect("建账号失败");

        let members = format!("/api/v1/namespaces/{ns_id}/members");
        let member_roles = format!("/api/v1/namespaces/{ns_id}/members/{member_email}/roles");

        // 加两次：viewer + admin（叠加，这是 POST 的语义）
        for role in ["viewer", "admin"] {
            let response = router
                .clone()
                .oneshot(request(
                    "POST",
                    &members,
                    auth.clone(),
                    Some(serde_json::json!({ "user": member_email, "role": role })),
                ))
                .await
                .expect("请求失败");
            assert_eq!(response.status(), StatusCode::OK);
        }
        let roles = xdsd_store::rbac::namespace_role_keys(&db, &member.id, &ns_id)
            .await
            .expect("查角色失败");
        assert_eq!(roles.len(), 2, "POST 是追加: {roles:?}");

        // 整体替换成只剩 admin：精确减掉 viewer，中间不留空窗
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &member_roles,
                auth.clone(),
                Some(serde_json::json!({ "roles": ["admin"] })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let roles = xdsd_store::rbac::namespace_role_keys(&db, &member.id, &ns_id)
            .await
            .expect("查角色失败");
        assert_eq!(roles, vec!["admin".to_string()], "应只剩 admin: {roles:?}");

        // 不认识的角色 → 400
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &member_roles,
                auth.clone(),
                Some(serde_json::json!({ "roles": ["superuser"] })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(response).await["error"]["code"], "unknown_role");

        // 空数组 = 移出空间
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &member_roles,
                auth.clone(),
                Some(serde_json::json!({ "roles": [] })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let roles = xdsd_store::rbac::namespace_role_keys(&db, &member.id, &ns_id)
            .await
            .expect("查角色失败");
        assert!(roles.is_empty(), "空集合应把人移出去: {roles:?}");

        let _ = xdsd_store::namespace::delete(&db, &meta, &ns_id).await;
        let _ = xdsd_store::rbac::revoke_all(&db, &meta, &admin.id, None).await;
        let _ = xdsd_store::auth::delete_user(&db, &meta, &admin_email).await;
        let _ = xdsd_store::auth::delete_user(&db, &meta, &member_email).await;
    }

    /// 系统角色：整体替换而非叠加；挡住「最后一个管理员被降权」；不认未知角色。
    ///
    /// 这个接口是管理面唯一能让人「进得来」的地方——建号只创建账号、不给任何权限，
    /// 所以它的两条防线必须有用例守着。
    #[tokio::test]
    async fn system_roles_replace_and_never_leave_zero_admins() {
        let (ctx, db) = ctx().await;
        let router = router(ctx.clone());
        let meta = || xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };

        // 系统管理员 A
        let admin_email = "t-roles-admin@example.test".to_string();
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &admin_email).await;
        let admin =
            xdsd_store::auth::create_user(&db, &meta(), &admin_email, None, "correct horse")
                .await
                .expect("建管理员失败");
        let admin_role = xdsd_store::rbac::resolve_role(&db, None, "admin")
            .await
            .expect("解析失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta(), &admin.id, None, &admin_role.id)
            .await
            .expect("授管理员失败");
        let (admin_token, _) = xdsd_store::auth::issue_token(
            &db,
            &admin.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let admin_auth = Some(("authorization", format!("Bearer {}", admin_token.expose())));

        // 普通账号 B：建了号，但没有任何角色
        let user_email = "t-roles-user@example.test".to_string();
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &user_email).await;
        let user = xdsd_store::auth::create_user(&db, &meta(), &user_email, None, "correct horse")
            .await
            .expect("建账号失败");

        // 列表里能看到 systemRoles 字段，且 B 是空的
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/users", admin_auth.clone(), None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let list = body_json(response).await;
        let row = list["users"]
            .as_array()
            .expect("应是数组")
            .iter()
            .find(|row| row["email"] == user_email.as_str())
            .expect("列表里应有这个账号");
        assert_eq!(row["systemRoles"].as_array().map(Vec::len), Some(0));

        // 授 viewer
        let path = format!("/api/v1/users/{}/roles", user_email);
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &path,
                admin_auth.clone(),
                Some(serde_json::json!({ "roles": ["viewer"] })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            body_json(response).await["systemRoles"],
            serde_json::json!(["viewer"])
        );

        // 改成 admin：**整体替换**，不该留下 viewer
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &path,
                admin_auth.clone(),
                Some(serde_json::json!({ "roles": ["admin"] })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let body = body_json(response).await;
        assert_eq!(
            body["systemRoles"],
            serde_json::json!(["admin"]),
            "整体替换不该叠加: {body}"
        );

        // 现在有两个 admin。把 B 降成 viewer 仍然允许（A 还是 admin）
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &path,
                admin_auth.clone(),
                Some(serde_json::json!({ "roles": ["viewer"] })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);

        // 把自己降权：拒绝。这条同时挡住了「系统失去最后一个管理员」的所有路径
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &format!("/api/v1/users/{}/roles", admin_email),
                admin_auth.clone(),
                Some(serde_json::json!({ "roles": ["viewer"] })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "不能自降权");
        assert_eq!(body_json(response).await["error"]["code"], "self_demotion");

        // 但给自己**加**角色是允许的（admin 不变，只多一个身份）
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &format!("/api/v1/users/{}/roles", admin_email),
                admin_auth.clone(),
                Some(serde_json::json!({ "roles": ["admin", "operator"] })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "保留 admin 时改自己应该允许"
        );

        // 未知角色 → 400，不是静默忽略
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &path,
                admin_auth.clone(),
                Some(serde_json::json!({ "roles": ["superuser"] })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);
        assert_eq!(body_json(response).await["error"]["code"], "unknown_role");

        // 空数组 = 收回全部（B 不是唯一 admin，允许）
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &path,
                admin_auth.clone(),
                Some(serde_json::json!({ "roles": [] })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            body_json(response).await["systemRoles"],
            serde_json::json!([])
        );

        // 没权限的人调这个接口：404（不告诉他需要什么权限）
        let (user_token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &path,
                Some(("authorization", format!("Bearer {}", user_token.expose()))),
                Some(serde_json::json!({ "roles": ["admin"] })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "普通账号不能自己提权"
        );

        // 清理
        let _ = xdsd_store::rbac::revoke_all(&db, &meta(), &user.id, None).await;
        let _ = xdsd_store::rbac::revoke_all(&db, &meta(), &admin.id, None).await;
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &user_email).await;
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &admin_email).await;
    }

    /// 成员接口必须按空间判定：**非成员既看不到成员表，也不能给自己加权限**。
    ///
    /// 这条曾经是敞开的——路由注册了但权限表里漏登记，于是「只要登录就能给任意
    /// 空间加人」，等于把提权入口开在最不起眼的地方。系统级管理员保留兜底，
    /// 否则新建的空间一个成员都没有，永远没人能加第一个成员。
    #[tokio::test]
    async fn members_require_namespace_or_system_role() {
        let (ctx, db) = ctx().await;
        let router = router(ctx.clone());
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };

        // 系统管理员：负责建空间并做第一次指派
        let admin_email = "t-mem-admin@example.test".to_string();
        let _ = xdsd_store::auth::delete_user(&db, &meta, &admin_email).await;
        let admin = xdsd_store::auth::create_user(&db, &meta, &admin_email, None, "correct horse")
            .await
            .expect("建管理员失败");
        let system_admin = xdsd_store::rbac::resolve_role(&db, None, "admin")
            .await
            .expect("解析角色失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta, &admin.id, None, &system_admin.id)
            .await
            .expect("授系统管理员失败");
        let (admin_token, _) = xdsd_store::auth::issue_token(
            &db,
            &admin.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let admin_auth = Some(("authorization", format!("Bearer {}", admin_token.expose())));

        // 普通账号：没有任何系统级绑定，也不是任何空间的成员
        let outsider_email = "t-mem-outsider@example.test".to_string();
        let _ = xdsd_store::auth::delete_user(&db, &meta, &outsider_email).await;
        let outsider =
            xdsd_store::auth::create_user(&db, &meta, &outsider_email, None, "correct horse")
                .await
                .expect("建普通账号失败");
        let (outsider_token, _) = xdsd_store::auth::issue_token(
            &db,
            &outsider.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let outsider_auth = Some((
            "authorization",
            format!("Bearer {}", outsider_token.expose()),
        ));

        // 系统管理员建空间（建空间不自动授权）
        let name = format!("t-mem-{}", std::process::id());
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/namespaces",
                admin_auth.clone(),
                Some(serde_json::json!({ "name": name })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::CREATED);
        let ns_id = body_json(response).await["id"]
            .as_str()
            .expect("应有 id")
            .to_string();
        let members_path = format!("/api/v1/namespaces/{ns_id}/members");

        // 陌生人读成员表：空间对他的存在都不该承认 → 404
        let response = router
            .clone()
            .oneshot(request("GET", &members_path, outsider_auth.clone(), None))
            .await
            .expect("请求失败");
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "非成员不该看到成员表"
        );

        // 陌生想把自己加成空间 admin：同样 404，不是 403——不泄漏空间存在性
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &members_path,
                outsider_auth.clone(),
                Some(serde_json::json!({ "user": outsider_email, "role": "admin" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "提权入口必须关死");
        // 断言真的没授权（而不是只有响应被拒）
        let roles = xdsd_store::rbac::namespace_role_keys(&db, &outsider.id, &ns_id)
            .await
            .expect("查空间角色失败");
        assert!(roles.is_empty(), "越权请求不该落下任何绑定：{roles:?}");

        // 系统管理员兜底：把陌生人加进空间
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &members_path,
                admin_auth.clone(),
                Some(serde_json::json!({ "user": outsider_email, "role": "viewer" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);

        // 成为空间成员后，同一个陌生人就能读成员表了
        let response = router
            .clone()
            .oneshot(request("GET", &members_path, outsider_auth.clone(), None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);

        // 但 viewer 不能加人
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &members_path,
                outsider_auth.clone(),
                Some(serde_json::json!({ "user": outsider_email, "role": "admin" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "viewer 不该能改成员"
        );

        // 清理：空间与账号
        let _ = xdsd_store::namespace::delete(&db, &meta, &ns_id).await;
        let _ = xdsd_store::auth::delete_user(&db, &meta, &admin_email).await;
        let _ = xdsd_store::auth::delete_user(&db, &meta, &outsider_email).await;
    }

    /// 角色到路由的映射：没有绑定什么都看不到，只有系统级管理员能管账号。
    ///
    /// 账号接口在系统级作用域下判定：viewer / operator 的矩阵里都没有 `user`，
    /// 所以它们和「没有绑定」得到同一个响应——404，不告诉对方「你需要什么权限」。
    #[tokio::test]
    async fn routes_require_binding_and_role() {
        let (ctx, db) = ctx().await;
        let router = router(ctx.clone());
        let email = format!("t-rbac-http{}@example.test", std::process::id());
        let target = format!("t-rbac-http-new{}@example.test", std::process::id());
        let _ = xdsd_store::auth::delete_user(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &email,
        )
        .await;
        let _ = xdsd_store::auth::delete_user(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &target,
        )
        .await;
        let user = xdsd_store::auth::create_user(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &email,
            None,
            "correct horse",
        )
        .await
        .expect("建用户失败");
        // 空库引导可能给了管理员，先清掉，从「没有任何绑定」开始
        let _ = xdsd_store::rbac::revoke_all(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &user.id,
            None,
        )
        .await;

        let (token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发令牌失败");
        let bearer = Some(("authorization", format!("Bearer {}", token.expose())));

        let create_body = || {
            Some(serde_json::json!({
                "email": target,
                "password": "correct horse",
            }))
        };

        // 没有绑定：读和写都是 404
        for (method, path) in [("GET", "/api/v1/users"), ("POST", "/api/v1/users")] {
            let response = router
                .clone()
                .oneshot(request(
                    method,
                    path,
                    bearer.clone(),
                    if method == "POST" {
                        create_body()
                    } else {
                        None
                    },
                ))
                .await
                .expect("请求失败");
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "没有绑定时 {method} {path} 应为 404"
            );
        }

        // viewer / operator：账号接口对它们不存在
        for key in ["viewer", "operator"] {
            let role = xdsd_store::rbac::resolve_role(&db, None, key)
                .await
                .expect("解析失败")
                .expect("应有内置角色");
            xdsd_store::rbac::grant(
                &db,
                &xdsd_store::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None,
                },
                &user.id,
                None,
                &role.id,
            )
            .await
            .expect("绑定失败");
            let response = router
                .clone()
                .oneshot(request("GET", "/api/v1/users", bearer.clone(), None))
                .await
                .expect("请求失败");
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "{key} 不该能看账号列表"
            );
            let response = router
                .clone()
                .oneshot(request(
                    "POST",
                    "/api/v1/users",
                    bearer.clone(),
                    create_body(),
                ))
                .await
                .expect("请求失败");
            assert_eq!(
                response.status(),
                StatusCode::NOT_FOUND,
                "{key} 不该能建账号"
            );
        }

        // admin：都能
        let admin = xdsd_store::rbac::resolve_role(&db, None, "admin")
            .await
            .expect("解析失败")
            .expect("应有内置角色");
        xdsd_store::rbac::grant(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &user.id,
            None,
            &admin.id,
        )
        .await
        .expect("绑定失败");
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/users", bearer.clone(), None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK, "admin 应能看账号列表");

        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/users",
                bearer.clone(),
                create_body(),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK, "admin 应能建账号");

        let _ = xdsd_store::rbac::revoke_all(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &user.id,
            None,
        )
        .await;
        xdsd_store::auth::delete_user(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &target,
        )
        .await
        .expect("清理失败");
        xdsd_store::auth::delete_user(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &email,
        )
        .await
        .expect("清理失败");
    }

    /// 删空间：建作业 → 后台跑完 → 从属数据、孤儿行、Redis 键全清，留一条审计。
    #[tokio::test]
    async fn delete_namespace_purges_everything_and_keeps_audit() {
        let (ctx, db) = ctx_inner(false).await;
        let router = router(ctx.clone());
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let run_id = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("系统时间异常")
                .as_nanos()
        );
        // 空间名上限 32 字符，用纳秒串尾部当唯一段
        let tail = &run_id[run_id.len() - 10..];
        let namespace =
            xdsd_store::namespace::create(&db, &meta, &format!("t-del-{tail}"), None, None, None)
                .await
                .expect("建空间失败");
        let ns = namespace.id.clone();

        // 管理员：只绑这个空间
        let email = format!("t-del{run_id}@example.test");
        let user = xdsd_store::auth::create_user(&db, &meta, &email, None, "correct horse")
            .await
            .expect("建用户失败");
        let admin = xdsd_store::rbac::resolve_role(&db, Some(&ns), "admin")
            .await
            .expect("解析失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta, &user.id, Some(&ns), &admin.id)
            .await
            .expect("绑定失败");
        // 进度查询是系统级只读，要有系统级绑定
        xdsd_store::rbac::grant(&db, &meta, &user.id, None, &admin.id)
            .await
            .expect("绑定失败");
        let (token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let auth = Some(("authorization", format!("Bearer {}", token.expose())));

        // 各种从属数据各造一份
        let config = xdsd_store::config::create(
            &db,
            &meta,
            &ns,
            &crate::testdb::doc(&"app.yaml", "a: 1\n"),
            None,
            None,
        )
        .await
        .expect("建配置失败");
        xdsd_store::combined::create(&db, &meta, &ns, "bundle.yaml", &["app.yaml"], 1)
            .await
            .expect("建组合失败");
        xdsd_store::secret::create(&db, &meta, &ns, "db-pass", "hunter2")
            .await
            .expect("建密文失败");
        xdsd_store::service::ensure(&db, &ns, "orders")
            .await
            .expect("建服务失败");
        xdsd_store::proxy_token::issue(&db, &meta, &ns, "edge", None)
            .await
            .expect("签发凭证失败");
        xdsd_store::push_result::record(
            &db,
            &xdsd_store::push_result::PushResult {
                namespace_id: ns.clone(),
                version: 1,
                ack_count: 1,
                nack_count: 0,
                nack_summary: None,
            },
        )
        .await
        .expect("写发布结果失败");

        // Redis：注册一个实例，制造该空间的键
        let redis_url = std::env::var(crate::REDIS_URL_KEY).expect("测试需要 REDIS_URL");
        let mut registry = xdsd_store::redis::registry::Registry::connect(&redis_url)
            .await
            .expect("连接 Redis 失败");
        registry
            .register(&xdsd_store::redis::registry::RegisterInput {
                namespace_id: &ns,
                service: "orders",
                service_id: "",
                instance_key: "i-1",
                client_addr: "",
                endpoint: "10.0.0.1:8080",
                health_check_url: "",
                weight: 1,
                tags: &[],
                heartbeat_ms: 10_000,
            })
            .await
            .expect("注册失败");

        // 计划删除：只受理作业，进度靠轮询
        let response = router
            .clone()
            .oneshot(request(
                "DELETE",
                &format!("/api/v1/namespaces/{ns}"),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        let status = response.status();
        let accepted = body_json(response).await;
        assert_eq!(status, StatusCode::ACCEPTED, "响应体: {accepted}");
        assert_eq!(accepted["job"]["mode"], "planned");
        assert_eq!(accepted["job"]["stepsTotal"], 4, "计划删除有四步");

        let job = wait_job(&router, &ns, auth.clone()).await;
        assert_eq!(job["phase"], "done", "作业应走到 done: {job}");
        assert_eq!(job["finished"], true);
        assert_eq!(job["stepsDone"], job["stepsTotal"]);
        let names: Vec<&str> = job["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .map(|step| step["name"].as_str().unwrap_or_default())
            .collect();
        assert_eq!(
            names,
            [
                "mark_deleting",
                "wait_data_plane",
                "purge_redis",
                "purge_db"
            ]
        );
        let purge_redis = job["steps"]
            .as_array()
            .expect("steps")
            .iter()
            .find(|step| step["name"] == "purge_redis")
            .expect("应有 purge_redis");
        assert_eq!(purge_redis["state"], "done", "{purge_redis}");
        assert!(
            purge_redis["detail"]
                .as_str()
                .unwrap_or_default()
                .contains("个键"),
            "进度里应给出删了多少键: {purge_redis}"
        );

        // PG：空间、从属数据、孤儿发布结果都没了
        assert!(
            xdsd_store::namespace::get(&db, &ns)
                .await
                .expect("查空间失败")
                .is_none(),
            "空间行应被删除"
        );
        assert!(
            xdsd_store::config::get(&db, &config.id)
                .await
                .expect("查配置失败")
                .is_none(),
            "配置应级联删除"
        );
        let orphans = xdsd_store::push_result::list(&db, &ns, None, 10)
            .await
            .expect("查发布结果失败");
        assert!(
            orphans.is_empty(),
            "push_results 应一并删除，实际 {orphans:?}"
        );

        // Redis：一个键都不剩。用 store 的清点接口断言，ctl 不碰 redis 客户端
        let channel = ctx.purge_channel().expect("测试 ctx 应配清场通道");
        let left = channel.inspect(&ns).await.expect("清点失败");
        assert_eq!(
            left,
            xdsd_store::redis::purge::KeyCount::default(),
            "Redis 里不该还有该空间的键"
        );

        // 审计：留着一条 namespace.delete，带名字与账单
        let records = xdsd_store::audit::list(
            &db,
            &xdsd_store::audit::Filter {
                namespace_id: Some(ns.clone()),
                limit: 50,
                ..Default::default()
            },
        )
        .await
        .expect("查审计失败")
        .0;
        let deleted = records
            .iter()
            .find(|record| record.action == "namespace.delete")
            .expect("应有 namespace.delete 审计");
        let old_value = deleted.old_value.as_deref().unwrap_or_default();
        assert!(
            old_value.contains(&namespace.name),
            "审计应记空间名: {old_value}"
        );

        // 再删一次：空间已不存在
        let response = router
            .clone()
            .oneshot(request(
                "DELETE",
                &format!("/api/v1/namespaces/{ns}"),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // 默认空间不给删：先取得它的管理员权限，否则会被权限面拦成 404
        let default_ns = xdsd_store::namespace::ensure_default(&db, &meta)
            .await
            .expect("默认空间失败");
        xdsd_store::rbac::grant(&db, &meta, &user.id, Some(&default_ns.id), &admin.id)
            .await
            .expect("绑定失败");
        let response = router
            .clone()
            .oneshot(request(
                "DELETE",
                &format!("/api/v1/namespaces/{}", default_ns.id),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // 强制删除：不等数据面，照样清干净
        let forced_ns =
            xdsd_store::namespace::create(&db, &meta, &format!("t-force-{tail}"), None, None, None)
                .await
                .expect("建空间失败");
        xdsd_store::rbac::grant(&db, &meta, &user.id, Some(&forced_ns.id), &admin.id)
            .await
            .expect("绑定失败");
        xdsd_store::config::create(
            &db,
            &meta,
            &forced_ns.id,
            &crate::testdb::doc(&"f.yaml", "b: 1\n"),
            None,
            None,
        )
        .await
        .expect("建配置失败");
        let response = router
            .clone()
            .oneshot(request(
                "DELETE",
                &format!("/api/v1/namespaces/{}/force", forced_ns.id),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        let status = response.status();
        let accepted = body_json(response).await;
        assert_eq!(status, StatusCode::ACCEPTED, "响应体: {accepted}");
        assert_eq!(accepted["job"]["mode"], "forced");
        assert_eq!(accepted["job"]["stepsTotal"], 3, "强制删除跳过等收敛");

        let job = wait_job(&router, &forced_ns.id, auth).await;
        assert!(
            job["phase"] == "done" || job["phase"] == "degraded",
            "强制删除应完成: {job}"
        );
        assert!(
            xdsd_store::namespace::get(&db, &forced_ns.id)
                .await
                .expect("查空间失败")
                .is_none()
        );

        xdsd_store::auth::delete_user(&db, &meta, &email).await.ok();
    }

    /// 轮询删除作业直到结束（或超时）。
    async fn wait_job(
        router: &axum::Router,
        namespace_id: &str,
        auth: Option<(&str, String)>,
    ) -> serde_json::Value {
        for _ in 0..100 {
            let response = router
                .clone()
                .oneshot(request(
                    "GET",
                    &format!("/api/v1/namespaces/{namespace_id}/deletion"),
                    auth.clone(),
                    None,
                ))
                .await
                .expect("请求失败");
            assert_eq!(response.status(), StatusCode::OK, "进度查询应成功");
            let job = body_json(response).await;
            if job["finished"] == true {
                return job;
            }
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        }
        panic!("删除作业 5 秒内没有结束");
    }

    /// 写配置要唤醒订阅方：handler 必须往该空间的事件流发一条。
    ///
    /// 用 CLI 通道凭据（按系统级管理员处理）省掉建账号 + 绑定的样板。
    #[tokio::test]
    async fn config_write_notifies_watchers() {
        let (ctx, db) = ctx_inner(true).await;
        let router = router(ctx.clone());
        let namespace = xdsd_store::namespace::ensure_default(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
        )
        .await
        .expect("默认空间失败");
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        // 建一个自己的管理员会话：不能用 CLI 通道凭据——它会轮换全局那一条，
        // 把并行跑着的 CLI 用例的凭据换掉
        let email = format!(
            "t-notify{}-{}@example.test",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("系统时间异常")
                .as_nanos()
        );
        let user = xdsd_store::auth::create_user(&db, &meta, &email, None, "correct horse")
            .await
            .expect("建用户失败");
        let admin = xdsd_store::rbac::resolve_role(&db, Some(&namespace.id), "admin")
            .await
            .expect("解析失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta, &user.id, Some(&namespace.id), &admin.id)
            .await
            .expect("绑定失败");
        let (token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let auth = Some(("authorization", format!("Bearer {}", token.expose())));

        // 先把流里已有的历史事件读干净，否则断言会被上一轮运行的残留骗过
        let redis_url = std::env::var(crate::REDIS_URL_KEY).expect("测试需要 REDIS_URL");
        let mut events =
            xdsd_store::redis::events::EventStream::open_config(&redis_url, &namespace.id)
                .await
                .expect("打开事件流失败");
        while events.wait().await.expect("读事件失败") {}

        // 建配置走存储层（写事件只挂在 handler 上）
        let key = format!(
            "notify-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("系统时间异常")
                .as_nanos()
        );
        let record = xdsd_store::config::create(
            &db,
            &meta,
            &namespace.id,
            &crate::testdb::doc(&key, "a: 1\n"),
            None,
            None,
        )
        .await
        .expect("建配置失败");

        // PUT 改内容 → 必须有事件
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &format!("/api/v1/namespaces/{}/configs/{}", namespace.id, record.id),
                auth.clone(),
                Some(serde_json::json!({ "rev": record.rev, "source": "a: 2\n" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let seen = tokio::time::timeout(std::time::Duration::from_secs(5), events.wait())
            .await
            .expect("等待事件超时")
            .expect("读事件失败");
        assert!(seen, "写配置必须发出变更事件");

        // 删除 → 也要有事件
        let response = router
            .clone()
            .oneshot(request(
                "DELETE",
                &format!("/api/v1/namespaces/{}/configs/{}", namespace.id, record.id),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let seen = tokio::time::timeout(std::time::Duration::from_secs(5), events.wait())
            .await
            .expect("等待事件超时")
            .expect("读事件失败");
        assert!(seen, "删除配置必须发出变更事件");

        xdsd_store::auth::delete_user(&db, &meta, &email).await.ok();
    }

    /// 数据面凭证：管理员签发 / 列表 / 吊销；明文只在签发响应里出现，列表里没有；
    /// 只读角色看不到这个入口（越权一律 404）。
    #[tokio::test]
    async fn proxy_tokens_issue_list_revoke() {
        let (ctx, db) = ctx().await;
        let router = router(ctx.clone());
        let namespace = xdsd_store::namespace::ensure_default(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
        )
        .await
        .expect("默认空间失败");
        let meta = || xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let bootstrap_email = format!("t-tok-bootstrap{}@example.test", std::process::id());
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &bootstrap_email).await;
        let bootstrap_user =
            xdsd_store::auth::create_user(&db, &meta(), &bootstrap_email, None, "correct horse")
                .await
                .expect("建引导用户失败");
        let system_admin = xdsd_store::rbac::resolve_role(&db, None, "admin")
            .await
            .expect("解析失败")
            .expect("应有系统级 admin");
        xdsd_store::rbac::grant(&db, &meta(), &bootstrap_user.id, None, &system_admin.id)
            .await
            .expect("绑定系统级管理员失败");

        // 先确保测试用户不是空库里的首个系统管理员；否则撤销空间角色后仍有系统级权限。
        let email = format!("t-tok{}@example.test", std::process::id());
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta(), &email, None, "correct horse")
            .await
            .expect("建用户失败");
        let admin = xdsd_store::rbac::resolve_role(&db, Some(&namespace.id), "admin")
            .await
            .expect("解析失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta(), &user.id, Some(&namespace.id), &admin.id)
            .await
            .expect("绑定失败");
        let (token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let auth = Some(("authorization", format!("Bearer {}", token.expose())));
        let base = format!("/api/v1/namespaces/{}/tokens", namespace.id);
        // 默认空间是共享的：名字带纳秒，避免上次异常退出的残留行撞唯一约束
        let run_id = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("系统时间异常")
                .as_nanos()
        );
        let name = format!("edge-{run_id}");

        // 签发：明文只在这里出现
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &base,
                auth.clone(),
                Some(serde_json::json!({ "name": name })),
            ))
            .await
            .expect("请求失败");
        let status = response.status();
        let created = body_json(response).await;
        assert_eq!(status, StatusCode::CREATED, "响应体: {created}");
        let id = created["id"].as_str().expect("应有 id").to_string();
        let plain = created["token"].as_str().expect("应返回明文").to_string();
        assert_eq!(plain.len(), 64);
        assert_eq!(created["hint"].as_str().map(str::len), Some(8));
        assert!(created["expiresAt"].is_null(), "缺省长期有效");

        // 列表：不含明文
        let listed = body_json(
            router
                .clone()
                .oneshot(request("GET", &base, auth.clone(), None))
                .await
                .expect("请求失败"),
        )
        .await;
        let tokens = listed["tokens"].as_array().expect("tokens");
        // 默认空间是共享的，别人也可能留下凭证：这里只确认自己那条在
        assert!(
            tokens
                .iter()
                .any(|token| token["name"] == name.as_str() && token["id"] == id.as_str()),
            "列表应包含刚签发的那条: {listed}"
        );
        assert!(
            !listed.to_string().contains(&plain),
            "列表不得回显明文: {listed}"
        );

        // 同一个名字再签一次：409
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &base,
                auth.clone(),
                Some(serde_json::json!({ "name": name })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::CONFLICT);

        // 吊销：204，重复吊销也是 204（幂等）
        for _ in 0..2 {
            let response = router
                .clone()
                .oneshot(request(
                    "DELETE",
                    &format!("{base}/{id}"),
                    auth.clone(),
                    None,
                ))
                .await
                .expect("请求失败");
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
        }

        // 只读角色：看不到这个入口
        let role = xdsd_store::rbac::resolve_role(&db, Some(&namespace.id), "viewer")
            .await
            .expect("解析失败")
            .expect("应有内置 viewer");
        xdsd_store::rbac::revoke_all(&db, &meta(), &user.id, Some(&namespace.id))
            .await
            .expect("清绑定失败");
        xdsd_store::rbac::grant(&db, &meta(), &user.id, Some(&namespace.id), &role.id)
            .await
            .expect("绑定失败");
        let response = router
            .clone()
            .oneshot(request("GET", &base, auth.clone(), None))
            .await
            .expect("请求失败");
        assert_eq!(
            response.status(),
            StatusCode::NOT_FOUND,
            "viewer 不该能看凭证"
        );

        // 清理
        xdsd_store::rbac::revoke_all(&db, &meta(), &user.id, Some(&namespace.id))
            .await
            .ok();
        xdsd_store::auth::delete_user(&db, &meta(), &email)
            .await
            .ok();
        xdsd_store::auth::delete_user(&db, &meta(), &bootstrap_email)
            .await
            .ok();
        if let Ok(records) = xdsd_store::proxy_token::list(&db, &namespace.id).await {
            for record in records {
                xdsd_store::proxy_token::revoke(&db, &meta(), &namespace.id, &record.id)
                    .await
                    .ok();
            }
        }
    }

    /// 首次登录引导：昵称 → 头像 → 通知偏好 → 口令，整条链路走 HTTP。
    #[tokio::test]
    async fn welcome_flow_sets_profile_avatar_and_password() {
        let (ctx, db) = ctx().await;
        let meta = || xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let email = format!("t-welcome{}@example.test", std::process::id());
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &email).await;
        let _ = xdsd_store::auth::create_user(&db, &meta(), &email, None, "initial pass")
            .await
            .expect("建用户失败");

        let router = router(ctx.clone());
        let login_request = Request::builder()
            .method("POST")
            .uri("/api/v1/auth/login")
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::USER_AGENT, "xdsd-test-agent")
            .body(Body::from(
                serde_json::to_vec(&login_body(&email, "initial pass")).expect("序列化失败"),
            ))
            .expect("构造请求失败");
        let response = router
            .clone()
            .oneshot(login_request)
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let cookie = session_cookie_of(&response);
        let auth = Some(("cookie", cookie.clone()));

        // 刚建号：没昵称、没头像、引导未完成
        let session = body_json(
            router
                .clone()
                .oneshot(request("GET", "/api/v1/auth/session", auth.clone(), None))
                .await
                .expect("请求失败"),
        )
        .await;
        assert!(session["settings"]["onboarded"].is_null(), "{session}");
        assert!(session["avatar"].is_null());

        let nickname = format!("欢迎页-{}", std::process::id());
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                "/api/v1/auth/profile",
                auth.clone(),
                Some(serde_json::json!({ "nickname": format!("  {nickname}  ") })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            body_json(response).await["nickname"],
            nickname,
            "昵称应去首尾空白"
        );

        // 超长昵称（33 个字符）→ 400
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                "/api/v1/auth/profile",
                auth.clone(),
                Some(serde_json::json!({ "nickname": "x".repeat(33) })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // 头像：请求体就是图片二进制，响应给的是**能直接用的地址**
        let png = vec![0x89_u8; 2048];
        let upload = Request::builder()
            .method("PUT")
            .uri("/api/v1/auth/avatar")
            .header(header::HOST, "localhost")
            .header("cookie", &cookie)
            .header(header::CONTENT_TYPE, "image/png")
            .body(Body::from(png.clone()))
            .expect("构造请求失败");
        let response = router.clone().oneshot(upload).await.expect("请求失败");
        let status = response.status();
        let uploaded = body_json(response).await;
        assert_eq!(status, StatusCode::OK, "响应体: {uploaded}");
        let url = uploaded["url"].as_str().expect("url").to_string();
        assert!(
            url.starts_with("/api/v1/avatar/"),
            "给的必须是能直接请求的地址: {url}"
        );
        assert!(url.ends_with(".png"), "扩展名跟着类型走: {url}");
        let avatar_id = url
            .trim_start_matches("/api/v1/avatar/")
            .trim_end_matches(".png")
            .to_string();
        assert_eq!(avatar_id.len(), 36, "路径里是 user_avatar.id");

        // 按地址读：**不带 Cookie 也能读**（审计页要展示所有人的头像）
        let response = router
            .clone()
            .oneshot(request("GET", &url, None, None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response
                .headers()
                .get(header::ETAG)
                .expect("应有 ETag")
                .to_str()
                .expect("ETag 应为 ASCII"),
            format!("\"{avatar_id}\"")
        );
        assert_eq!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .expect("应有 Content-Type")
                .to_str()
                .expect("类型应为 ASCII"),
            "image/png"
        );
        // 路径即版本：可以长缓存，换头像换的是地址
        let cache = response
            .headers()
            .get(header::CACHE_CONTROL)
            .expect("应有 Cache-Control")
            .to_str()
            .expect("缓存头应为 ASCII")
            .to_string();
        assert!(
            cache.contains("immutable"),
            "地址不复用，可以 immutable: {cache}"
        );
        assert!(
            cache.starts_with("public"),
            "公开资源应允许共享缓存: {cache}"
        );
        let bytes = response
            .into_body()
            .collect()
            .await
            .expect("读响应失败")
            .to_bytes();
        assert_eq!(bytes.to_vec(), png, "字节应原样返回");

        // 带 `If-None-Match` 命中 → 304，不搬二进制
        let cached = Request::builder()
            .method("GET")
            .uri(&url)
            .header(header::HOST, "localhost")
            .header("cookie", &cookie)
            .header(header::IF_NONE_MATCH, format!("\"{avatar_id}\""))
            .body(Body::empty())
            .expect("构造请求失败");
        let response = router.clone().oneshot(cached).await.expect("请求失败");
        assert_eq!(response.status(), StatusCode::NOT_MODIFIED);

        // 换一张：地址变，旧地址 404（不给「旧路径还能用」的错觉）
        let mut replaced = vec![0x42_u8; 512];
        replaced[0] = 0x89;
        let upload = Request::builder()
            .method("PUT")
            .uri("/api/v1/auth/avatar")
            .header(header::HOST, "localhost")
            .header("cookie", &cookie)
            .header(header::CONTENT_TYPE, "image/png")
            .body(Body::from(replaced))
            .expect("构造请求失败");
        let response = router.clone().oneshot(upload).await.expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let new_url = body_json(response).await["url"]
            .as_str()
            .expect("url")
            .to_string();
        assert_ne!(new_url, url, "内容变了地址就该变");
        let response = router
            .clone()
            .oneshot(request("GET", &url, auth.clone(), None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "旧地址应失效");

        // 路径不合规：不是 64 位十六进制一律 404，不给探测面
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                "/api/v1/avatar/nope.png",
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // 不支持的类型 → 415（白名单由服务端说了算）
        let bad = Request::builder()
            .method("PUT")
            .uri("/api/v1/auth/avatar")
            .header(header::HOST, "localhost")
            .header("cookie", &cookie)
            .header(header::CONTENT_TYPE, "image/svg+xml")
            .body(Body::from("<svg/>".as_bytes().to_vec()))
            .expect("构造请求失败");
        assert_eq!(
            router
                .clone()
                .oneshot(bad)
                .await
                .expect("请求失败")
                .status(),
            StatusCode::UNSUPPORTED_MEDIA_TYPE
        );

        // 通知偏好：布尔值原样落库、原样返回
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                "/api/v1/auth/settings/notifyEmail",
                auth.clone(),
                Some(serde_json::json!({ "value": true })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(body_json(response).await["value"], true);

        // 类型不对（布尔项写成字符串）→ 400
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                "/api/v1/auth/settings/notifyEmail",
                auth.clone(),
                Some(serde_json::json!({ "value": "true" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // 会话里带的是「上一次登录」：此刻还是首次登录，所以两项都是 null
        let session = body_json(
            router
                .clone()
                .oneshot(request("GET", "/api/v1/auth/session", auth.clone(), None))
                .await
                .expect("请求失败"),
        )
        .await;
        assert_eq!(session["settings"]["notifyEmail"], true);
        assert_eq!(session["avatar"]["url"], new_url);
        assert_eq!(session["user"]["nickname"], nickname);
        assert!(
            session["user"]["lastLoggedAt"].is_null(),
            "首次登录不该有「上一次」: {session}"
        );
        assert!(session["user"]["lastLoggedIp"].is_null());

        // 改口令：当前口令不对 → 400，且会话仍有效
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/password",
                auth.clone(),
                Some(serde_json::json!({
                    "currentPassword": "not the password",
                    "newPassword": "brand new pass",
                })),
            ))
            .await
            .expect("请求失败");
        let status = response.status();
        let body = body_json(response).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "响应体: {body}");
        assert_eq!(body["error"]["code"], "wrong_current_password");

        // 改成功 → 204，当前会话不被踢下线
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/auth/password",
                auth.clone(),
                Some(serde_json::json!({
                    "currentPassword": "initial pass",
                    "newPassword": "brand new pass",
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/auth/session", auth.clone(), None))
            .await
            .expect("请求失败");
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "改口令不该让当前会话失效"
        );

        // 旧口令登不进、新口令可以
        for (password, expected) in [
            ("initial pass", StatusCode::UNAUTHORIZED),
            ("brand new pass", StatusCode::OK),
        ] {
            let response = router
                .clone()
                .oneshot(request(
                    "POST",
                    "/api/v1/auth/login",
                    None,
                    Some(login_body(&email, password)),
                ))
                .await
                .expect("请求失败");
            assert_eq!(response.status(), expected, "口令 {password}");
        }

        // 再登录一次：这次随会话下发的就是「上一次」（第一次登录的时间）
        let relogin_request = Request::builder()
            .method("POST")
            .uri("/api/v1/auth/token")
            .header(header::HOST, "localhost")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::USER_AGENT, "xdsd-test-agent")
            .body(Body::from(
                serde_json::to_vec(&login_body(&email, "brand new pass")).expect("序列化失败"),
            ))
            .expect("构造请求失败");
        let response = router
            .clone()
            .oneshot(relogin_request)
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let relogin = body_json(response).await;
        assert!(
            relogin["user"]["lastLoggedAt"].is_string(),
            "第二次登录应带回「上一次登录」: {relogin}"
        );
        // 新会话自己的「上一次」要早于它（时间线不能倒着走）
        let token = xdsd_store::auth::Token::parse(relogin["token"].as_str().expect("token"))
            .expect("令牌格式应合法");
        let current = xdsd_store::auth::authenticate(&db, &token)
            .await
            .expect("校验失败")
            .expect("会话应有效")
            .session_id;
        let stored_user = xdsd_store::auth::find(&db, &email)
            .await
            .expect("查账号失败")
            .expect("账号应存在");
        let last = xdsd_store::auth::last_login(&db, &stored_user.id, &current)
            .await
            .expect("查上次登录失败");
        assert!(last.at.is_some(), "新会话应看到它之前的那次登录");

        // 删头像：幂等
        let response = router
            .clone()
            .oneshot(request("DELETE", "/api/v1/auth/avatar", auth.clone(), None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let response = router
            .clone()
            .oneshot(request("DELETE", "/api/v1/auth/avatar", auth.clone(), None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let response = router
            .clone()
            .oneshot(request("GET", &new_url, auth.clone(), None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "删掉后地址就空了");

        xdsd_store::auth::delete_user(&db, &meta(), &email)
            .await
            .ok();
    }

    /// 全局 hook：列表 + 事件目录、创建（secret 一次）、编辑、模拟发送
    /// 走真实 curl 路径（不可达地址要拿到明确的失败原因而不是挂死）、删除。
    #[tokio::test]
    async fn webhook_hooks_crud_and_test() {
        let (ctx, db) = ctx().await;
        let router = router(ctx.clone());
        let meta = || xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        // 系统 admin（webhook_hook 只授给系统级角色）
        let pid = std::process::id();
        let email = format!("t-whkhooks-{pid}@example.test");
        let _ = xdsd_store::auth::delete_user(&db, &meta(), &email).await;
        let user = xdsd_store::auth::create_user(&db, &meta(), &email, None, "correct horse")
            .await
            .expect("建用户失败");
        let admin = xdsd_store::rbac::resolve_role(&db, None, "admin")
            .await
            .expect("解析角色失败")
            .expect("应有内置 admin");
        xdsd_store::rbac::grant(&db, &meta(), &user.id, None, &admin.id)
            .await
            .expect("绑定失败");
        let (token, _) = xdsd_store::auth::issue_token(
            &db,
            &user.id,
            "session",
            std::time::Duration::from_secs(3600),
            None,
            None,
        )
        .await
        .expect("签发失败");
        let auth = Some(("authorization", format!("Bearer {}", token.expose())));

        // 清单 + 事件目录：目录条数与代码清单一致
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/webhook-hooks", auth.clone(), None))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let list = body_json(response).await;
        let events = list["events"].as_array().expect("应有事件目录");
        assert_eq!(events.len(), xdsd_core::webhook::EVENT_DEFS.len());
        assert!(
            events.iter().any(|e| e["key"] == "service.degraded"),
            "目录应有 service.degraded"
        );

        // 共享测试库可能留有上次运行的行：先清空，列表从空开始
        for hook in list["hooks"].as_array().expect("hooks 应为数组") {
            let id = hook["id"].as_str().expect("hook id");
            let response = router
                .clone()
                .oneshot(request(
                    "DELETE",
                    &format!("/api/v1/webhook-hooks/{id}"),
                    auth.clone(),
                    None,
                ))
                .await
                .expect("请求失败");
            assert_eq!(response.status(), StatusCode::NO_CONTENT);
        }

        // 创建：结构化字段进、YAML 落库、secret 只此一次
        let name = format!("wh-{pid}");
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/webhook-hooks",
                auth.clone(),
                Some(serde_json::json!({
                    "name": name,
                    "events": ["service.degraded"],
                    "url": "https://collector.example.test/degraded",
                    "method": "POST",
                    "headers": [{ "name": "X-Env", "value": "test" }],
                    "followRedirects": true,
                    "maxRedirects": 5,
                    "cooldownSecs": 90,
                    "body": null,
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::CREATED);
        let created = body_json(response).await;
        let id = created["id"].as_str().expect("应有 id").to_string();
        assert_eq!(created["secret"].as_str().expect("应有 secret").len(), 64);
        assert_eq!(created["events"][0], "service.degraded");
        assert!(
            created["definition"]
                .as_str()
                .unwrap()
                .contains("collector.example.test/degraded"),
            "落库应是 YAML 原文"
        );

        // 重名被拒
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/webhook-hooks",
                auth.clone(),
                Some(serde_json::json!({
                    "name": name,
                    "events": ["service.degraded"],
                    "url": "https://collector.example.test/other",
                    "method": "POST",
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::CONFLICT);

        // 非法字段要被拦下：重定向次数超上限
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/webhook-hooks",
                auth.clone(),
                Some(serde_json::json!({
                    "name": format!("{name}-bad"),
                    "events": ["service.degraded"],
                    "url": "https://collector.example.test/x",
                    "method": "POST",
                    "maxRedirects": 99,
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // 未订阅的事件不收：目录外类型也要报出来
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/webhook-hooks",
                auth.clone(),
                Some(serde_json::json!({
                    "name": format!("{name}-ev"),
                    "events": ["config.published"],
                    "url": "https://collector.example.test/x",
                    "method": "POST",
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // 编辑：改 URL 与订阅，开关保持启用
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &format!("/api/v1/webhook-hooks/{id}"),
                auth.clone(),
                Some(serde_json::json!({
                    "name": format!("{name}-renamed"),
                    "events": ["service.degraded"],
                    "url": "https://collector.example.test/degraded-v2",
                    "method": "POST",
                    "followRedirects": false,
                    "maxRedirects": 3,
                    "cooldownSecs": null,
                    "body": null,
                    "disabled": false,
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let updated = body_json(response).await;
        assert_eq!(updated["disabledAt"], serde_json::Value::Null);
        assert_eq!(updated["name"], format!("{name}-renamed"), "改名应落库");
        assert!(
            updated["definition"]
                .as_str()
                .unwrap()
                .contains("degraded-v2"),
            "编辑应落库"
        );

        // 改名撞已有名称 → 409（重名拦截对编辑同样生效）
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                "/api/v1/webhook-hooks",
                auth.clone(),
                Some(serde_json::json!({
                    "name": format!("{name}-holder"),
                    "events": ["service.degraded"],
                    "url": "https://collector.example.test/holder",
                    "method": "POST",
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::CREATED);
        let holder = body_json(response).await;
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &format!("/api/v1/webhook-hooks/{id}"),
                auth.clone(),
                Some(serde_json::json!({
                    "name": format!("{name}-holder"),
                    "events": ["service.degraded"],
                    "url": "https://collector.example.test/degraded-v2",
                    "method": "POST",
                    "disabled": false,
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::CONFLICT);
        // 清掉占名行，避免污染共享测试库
        let response = router
            .clone()
            .oneshot(request(
                "DELETE",
                &format!(
                    "/api/v1/webhook-hooks/{}",
                    holder["id"].as_str().expect("holder id")
                ),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);

        // 模拟发送：库里已保存的定义 + 样例上下文，走真实 curl。
        // 地址解析不到（.test 保留域），要拿到 ok=false 与明确原因 + 完整命令
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("/api/v1/webhook-hooks/{id}/test"),
                auth.clone(),
                Some(serde_json::json!({ "event": "service.degraded" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let result = body_json(response).await;
        assert_eq!(result["ok"], false);
        let error = result["error"].as_str().expect("应有失败原因");
        assert!(!error.is_empty());
        let command = result["command"].as_str().expect("应有命令");
        assert!(command.contains("curl"), "复制命令: {command}");
        assert!(command.contains("collector.example.test"));

        // 未订阅的事件不能测
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("/api/v1/webhook-hooks/{id}/test"),
                auth.clone(),
                Some(serde_json::json!({ "event": "auth.login.anomaly" })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::BAD_REQUEST);

        // 轮换密钥
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("/api/v1/webhook-hooks/{id}/secret"),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let rotated = body_json(response).await;
        assert_eq!(rotated["secret"].as_str().expect("应有新 secret").len(), 64);

        // 开关独立端点：只切状态，不动配置
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("/api/v1/webhook-hooks/{id}/state"),
                auth.clone(),
                Some(serde_json::json!({ "disabled": true })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let disabled = body_json(response).await;
        assert!(disabled["disabledAt"].is_string(), "禁用后应有 disabledAt");
        assert!(
            disabled["definition"]
                .as_str()
                .unwrap()
                .contains("degraded-v2"),
            "切开关不该动配置"
        );
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("/api/v1/webhook-hooks/{id}/state"),
                auth.clone(),
                Some(serde_json::json!({ "disabled": false })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let enabled = body_json(response).await;
        assert!(enabled["disabledAt"].is_null(), "恢复后 disabledAt 应为空");

        // 投递记录：模拟发送不落队列，这里是空列表
        let response = router
            .clone()
            .oneshot(request(
                "GET",
                &format!("/api/v1/webhook-hooks/{id}/deliveries"),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::OK);
        let deliveries = body_json(response).await;
        assert!(
            deliveries["deliveries"]
                .as_array()
                .expect("应有数组")
                .is_empty(),
            "没有真实投递过"
        );

        // 手动重投不存在的记录 → 404
        let response = router
            .clone()
            .oneshot(request(
                "POST",
                &format!("/api/v1/webhook-hooks/{id}/deliveries/00000000-0000-7000-8000-000000000000/retry"),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        // 列表里带最近投递字段（没有投递时为 null）
        let response = router
            .clone()
            .oneshot(request("GET", "/api/v1/webhook-hooks", auth.clone(), None))
            .await
            .expect("请求失败");
        let listed = body_json(response).await;
        let found = listed["hooks"]
            .as_array()
            .expect("hooks 应为数组")
            .iter()
            .find(|hook| hook["id"] == id)
            .expect("列表里应有刚建的 hook");
        assert!(found["lastDelivery"].is_null(), "没投过时为 null");

        // 删除后查不到
        let response = router
            .clone()
            .oneshot(request(
                "DELETE",
                &format!("/api/v1/webhook-hooks/{id}"),
                auth.clone(),
                None,
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        let response = router
            .clone()
            .oneshot(request(
                "PUT",
                &format!("/api/v1/webhook-hooks/{id}"),
                auth.clone(),
                Some(serde_json::json!({
                    "name": format!("{name}-renamed"),
                    "events": ["service.degraded"],
                    "url": "https://collector.example.test/x",
                    "method": "POST",
                    "disabled": false,
                })),
            ))
            .await
            .expect("请求失败");
        assert_eq!(response.status(), StatusCode::NOT_FOUND);

        xdsd_store::auth::delete_user(&db, &meta(), &email)
            .await
            .ok();
    }
}
