//! 登录 / 登出 / 会话查询
//!
//! **一套凭据、两种载体**，都落在同一张 `sessions` 表上：
//! - 浏览器：`POST /auth/login` 用 `Set-Cookie` 下发 httpOnly Cookie
//! - CLI / CI：`POST /auth/token` 返回 JSON 令牌，客户端自己保存并带 `Authorization`。
//!
//! 两个登录端点都从**邮箱 + 口令**换凭据，不接受 Cookie 换令牌——否则 XSS 拿着
//! 会话 Cookie 就能铸造一个长期令牌，等于绕开 httpOnly。
//!
//! CSRF：靠 `SameSite=Strict`，跨站表单不会附带 Cookie。

use axum::Json;
use axum::body::Bytes;
use axum::extract::{ConnectInfo, Extension, FromRequestParts, Path, Request, State};
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, COOKIE, SET_COOKIE};
use axum::http::request::Parts;
use axum::response::{IntoResponse, Response};
use std::net::SocketAddr;

use super::{Ctx, error_response};
use xdsd_core::dto::{
    AvatarView, ChangePasswordRequest, ConfirmTotpRequest, DisableTotpRequest, LoginDone,
    LoginRequest, LoginResponse, LoginTicket, Permissions, RegenerateRecoveryRequest,
    SessionItemView, SessionListView, SessionResponse, SetSettingRequest, SettingView,
    StartTotpRequest, TokenResponse, TotpEnrollmentView, TotpLoginRequest, TotpRecoveryCodesView,
    TotpStatusView, UpdateProfileRequest, UserSettings, UserView, WsTicketView,
};
use xdsd_store::auth;
use xdsd_store::avatar;
use xdsd_store::rbac;
use xdsd_store::redis::rate_limit;
use xdsd_store::totp;

/// 会话 Cookie 名
pub const SESSION_COOKIE: &str = "xdsd_session";

/// 当前请求的调用者。由 `require_auth` 放进请求扩展。
///
/// `user_id` 为 `None` 只有一种情况：**CLI 通道授权**（`kind = "cli"`）。它不是某个人，
/// 所以 `email` 固定是 `cli`，审计里也这么记。
#[derive(Debug, Clone)]
pub struct Actor {
    pub user_id: Option<String>,
    pub email: String,
    /// 可选展示名；未设为 `null`
    pub nickname: Option<String>,
    /// `session` / `ci` / `cli`
    pub kind: String,
    /// UTC，RFC3339。cli 通道签发时给 100 年，所以这一列永远是具体时间
    pub expires_at: String,
    /// 直连对端地址；没有 `ConnectInfo` 时为 `None`（测试里就是这样）
    pub client_ip: Option<std::net::IpAddr>,
    /// 这条凭据在 `sessions` 里的行 id；登出只撤这一条
    pub session_id: String,
}

impl Actor {
    /// 从认证结果构造。中间件与 WebSocket 握手共用一份，避免两边字段对不上。
    pub fn from_authenticated(
        auth: xdsd_store::auth::Authenticated,
        client_ip: Option<std::net::IpAddr>,
    ) -> Self {
        Self {
            user_id: auth.user.as_ref().map(|user| user.id.clone()),
            email: auth
                .user
                .as_ref()
                .map_or_else(|| "cli".to_string(), |user| user.email.clone()),
            nickname: auth.user.as_ref().and_then(|user| user.nickname.clone()),
            kind: auth.kind,
            expires_at: auth.expires_at,
            client_ip,
            session_id: auth.session_id,
        }
    }

    /// 有账号时给出对外视图；CLI 通道没有账号，返回 `None`。
    pub fn user_view(&self) -> Option<UserView> {
        self.user_id.as_ref().map(|id| UserView {
            id: id.clone(),
            email: self.email.clone(),
            nickname: self.nickname.clone(),
            last_logged_at: None,
            last_logged_ip: None,
            user_agent: None,
        })
    }

    /// 审计来源元数据：谁（邮箱）、从哪台机器来（TCP 对端）。
    pub fn audit_meta(&self) -> xdsd_store::audit::Meta {
        xdsd_store::audit::Meta {
            actor: self.email.clone(),
            client_ip: self.client_ip,
        }
    }
}

/// `POST /api/v1/auth/login`：浏览器用，令牌只经 `Set-Cookie` 下发。
///
/// 口令通过只是**第一步**：绑了两步验证的账号在这里拿不到会话，只拿到一张短票据
/// （`stage = totp_required`）；系统强制而本人还没绑定，拿到的是绑定票据
/// （`stage = totp_setup_required`）。**除 `done` 之外的任何结局都不下发 Cookie。**
pub async fn login(
    State(ctx): State<Ctx>,
    client: ClientInfo,
    Json(body): Json<LoginRequest>,
) -> Response {
    let user = match credentials(&ctx, &body, &client).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    match gate(&ctx, &user.id).await {
        Ok(Gate::Totp) => Json(LoginResponse::TotpRequired(LoginTicket {
            ticket: auth::issue_login_ticket(&user.id, auth::TicketPurpose::Verify),
            expires_in: auth::LOGIN_TICKET_TTL_SECS,
        }))
        .into_response(),
        Ok(Gate::Setup) => Json(LoginResponse::TotpSetupRequired(LoginTicket {
            ticket: auth::issue_login_ticket(&user.id, auth::TicketPurpose::Bind),
            expires_in: auth::LOGIN_TICKET_TTL_SECS,
        }))
        .into_response(),
        Ok(Gate::Done) => {
            match issue_session(
                &ctx,
                &user,
                0,
                &client,
                body.user_agent.as_deref(),
                auth::ClientSource::Browser,
            )
            .await
            {
                Ok(issued) => done_response(issued),
                Err(response) => *response,
            }
        }
        Err(response) => *response,
    }
}

/// `POST /api/v1/auth/login/totp`：登录第二步，验过码才发会话。
///
/// 「保持登录」只在这里生效——长时效令牌的前提是第二因子已经验过。
pub async fn totp_login(
    State(ctx): State<Ctx>,
    client: ClientInfo,
    Json(body): Json<TotpLoginRequest>,
) -> Response {
    let Some(user_id) = auth::verify_login_ticket(&body.ticket, auth::TicketPurpose::Verify) else {
        return error_response(
            StatusCode::UNAUTHORIZED,
            "ticket_invalid",
            "登录票据无效或已过期，请重新输入邮箱与口令",
        );
    };
    // 票据十分钟有效期内账号可能已被禁用或删除，这里补一次
    match auth::is_active(ctx.db(), &user_id).await {
        Ok(true) => {}
        Ok(false) => {
            return error_response(StatusCode::UNAUTHORIZED, "unauthorized", "账号不可用");
        }
        Err(err) => {
            tracing::error!(error = %err, "校验账号状态失败");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "auth_error", "登录失败");
        }
    }
    if let Err(response) = verify_code(&ctx, &user_id, &body.code).await {
        return response;
    }

    let user = match auth::find(ctx.db(), &user_id).await {
        Ok(Some(user)) => user,
        Ok(None) => {
            return error_response(StatusCode::UNAUTHORIZED, "unauthorized", "账号不可用");
        }
        Err(err) => {
            tracing::error!(error = %err, "读账号失败");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "auth_error", "登录失败");
        }
    };

    let keep_hours = clamp_keep_hours(body.keep_signed_hours);
    match issue_session(
        &ctx,
        &user,
        keep_hours,
        &client,
        body.user_agent.as_deref().or(client.user_agent.as_deref()),
        auth::ClientSource::Browser,
    )
    .await
    {
        Ok(issued) => done_response(issued),
        Err(response) => *response,
    }
}

/// `POST /api/v1/auth/token`：CLI / CI 用，直接返回令牌明文。
///
/// 明文只在这里出现一次，客户端负责保存；服务端只留 sha256。
///
/// 两步验证对这种非交互通道只能要求「同一次请求里带上码」——绑了就必须带，
/// 没绑且系统强制则直接拒（先去网页完成绑定）。
pub async fn token(
    State(ctx): State<Ctx>,
    client: ClientInfo,
    Json(body): Json<LoginRequest>,
) -> Response {
    let user = match credentials(&ctx, &body, &client).await {
        Ok(user) => user,
        Err(response) => return *response,
    };
    match gate(&ctx, &user.id).await {
        Ok(Gate::Setup) => error_response(
            StatusCode::FORBIDDEN,
            "totp_setup_required",
            "该账号尚未绑定两步验证，系统要求先完成绑定，请登录网页完成",
        ),
        Ok(gate) => {
            if matches!(gate, Gate::Totp) {
                let code = body
                    .totp_code
                    .as_deref()
                    .map(str::trim)
                    .filter(|code| !code.is_empty());
                let Some(code) = code else {
                    return error_response(
                        StatusCode::UNAUTHORIZED,
                        "totp_required",
                        "该账号已启用两步验证，请在请求里带上 totpCode",
                    );
                };
                if let Err(response) = verify_code(&ctx, &user.id, code).await {
                    return response;
                }
            }
            match issue_session(
                &ctx,
                &user,
                0,
                &client,
                body.user_agent.as_deref(),
                // 非交互通道换来的令牌，来源记 `ci`（CLI 通道的凭据是另一条路，
                // 由 `create_cli_grant` 直接写 `client = 'cli'`）
                auth::ClientSource::Ci,
            )
            .await
            {
                Ok(issued) => Json(TokenResponse {
                    token: issued.token.expose().to_string(),
                    expires_at: issued.expires_at,
                    kind: "session".to_string(),
                    user: issued.user,
                })
                .into_response(),
                Err(response) => *response,
            }
        }
        Err(response) => *response,
    }
}

// ---------------------------------------------------------------------------
// 两步验证（TOTP）
// ---------------------------------------------------------------------------

/// `GET /api/v1/auth/totp`：本人的两步验证状态。
pub async fn totp_status(State(ctx): State<Ctx>, Extension(actor): Extension<Actor>) -> Response {
    let Some(user_id) = actor.user_id.as_deref() else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid",
            "当前凭据不属于任何账号（CLI 通道），没有两步验证可看",
        );
    };
    let required = match totp::required(ctx.db()).await {
        Ok(required) => required,
        Err(err) => {
            tracing::error!(error = %err, "读强制两步验证策略失败");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "auth_error",
                "读取两步验证策略失败",
            );
        }
    };
    // 锁定状态与失败计数挂在账号上（`users`），不在两步验证那条记录里
    let locked_until = match xdsd_store::login_lock::state(ctx.db(), user_id).await {
        Ok((_, locked_until)) => locked_until,
        Err(err) => {
            tracing::warn!(error = %err, "读登录锁定状态失败，按未锁定处理");
            None
        }
    };
    match totp::status(ctx.db(), user_id).await {
        Ok(status) => Json(TotpStatusView {
            enrolled: status.confirmed,
            confirmed_at: status.confirmed_at,
            remaining_recovery_codes: status.remaining_recovery_codes,
            locked_until,
            required,
        })
        .into_response(),
        Err(err) => {
            tracing::error!(error = %err, "读两步验证状态失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                format!("读两步验证状态失败：{err}"),
            )
        }
    }
}

/// `POST /api/v1/auth/totp/start`：绑定第一步，给出种子与 `otpauth://` 地址。
///
/// 身份来自**登录票据**（登录流程中被强制绑定时）或**会话**（在设置页主动绑定）。
pub async fn totp_start(
    State(ctx): State<Ctx>,
    headers: axum::http::HeaderMap,
    Json(body): Json<StartTotpRequest>,
) -> Response {
    let user_id = match resolve_subject(&ctx, &headers, body.ticket.as_deref()).await {
        Ok(Subject::Ticket { user_id } | Subject::Session { user_id, .. }) => user_id,
        Err(response) => return response,
    };
    let account = match auth::find(ctx.db(), &user_id).await {
        Ok(Some(user)) => user.email,
        _ => {
            return error_response(StatusCode::UNAUTHORIZED, "unauthorized", "账号不可用");
        }
    };
    let issuer = totp::issuer(ctx.db()).await;
    match totp::start(ctx.db(), &user_id, &issuer, &account).await {
        Ok(enrollment) => Json(TotpEnrollmentView {
            secret: enrollment.secret_base32,
            otpauth_url: enrollment.otpauth_url,
        })
        .into_response(),
        Err(totp::Error::AlreadyConfirmed) => error_response(
            StatusCode::CONFLICT,
            "totp_already_confirmed",
            "已经绑定过两步验证，要换绑请先解绑",
        ),
        Err(err) => {
            tracing::error!(error = %err, "生成两步验证种子失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                format!("生成两步验证种子失败：{err}"),
            )
        }
    }
}

/// `POST /api/v1/auth/totp/confirm`：绑定第二步，验过码才算绑定成功。
///
/// 走票据来的时候，**这一刻才算登录完成**——响应里带 `Set-Cookie`。
pub async fn totp_confirm(
    State(ctx): State<Ctx>,
    client: ClientInfo,
    headers: axum::http::HeaderMap,
    Json(body): Json<ConfirmTotpRequest>,
) -> Response {
    let subject = match resolve_subject(&ctx, &headers, body.ticket.as_deref()).await {
        Ok(subject) => subject,
        Err(response) => return response,
    };
    let user_id = match &subject {
        Subject::Ticket { user_id } | Subject::Session { user_id, .. } => user_id.clone(),
    };

    let codes = match totp::confirm(ctx.db(), &user_id, &body.code, totp::now_secs()).await {
        Ok(codes) => codes,
        Err(err) => return totp_error(err),
    };

    // 会话来的（设置页主动绑定）：绑定完成，原会话照用
    if matches!(subject, Subject::Session { .. }) {
        return Json(TotpRecoveryCodesView { codes }).into_response();
    }

    // 票据来的：绑定完成即登录完成，这里才发令牌
    let user = match auth::find(ctx.db(), &user_id).await {
        Ok(Some(user)) => user,
        _ => return error_response(StatusCode::UNAUTHORIZED, "unauthorized", "账号不可用"),
    };
    match issue_session(
        &ctx,
        &user,
        0,
        &client,
        client.user_agent.as_deref(),
        auth::ClientSource::Browser,
    )
    .await
    {
        Ok(issued) => {
            let mut response = Json(TotpRecoveryCodesView { codes }).into_response();
            attach_cookie(&mut response, &issued);
            response
        }
        Err(response) => *response,
    }
}

/// `DELETE /api/v1/auth/totp`：解绑。要口令 + 当前码。
///
/// 光有会话不足以下掉第二因子：会话本身可能就是从一台被人摸到的机器上来的。
/// 系统强制绑定时不允许解绑（否则开关等于没有）。
pub async fn totp_disable(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Json(body): Json<DisableTotpRequest>,
) -> Response {
    let Some(user_id) = actor.user_id.as_deref() else {
        return error_response(StatusCode::BAD_REQUEST, "invalid", "当前凭据不属于任何账号");
    };
    let required = match totp::required(ctx.db()).await {
        Ok(required) => required,
        Err(err) => {
            tracing::error!(error = %err, "读强制两步验证策略失败");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "auth_error",
                "无法确认两步验证策略，暂不能解绑",
            );
        }
    };
    if required {
        return error_response(
            StatusCode::CONFLICT,
            "totp_required_by_policy",
            "系统已强制两步验证，不能解绑",
        );
    }
    if let Err(response) = check_own_password(&ctx, user_id, &body.password).await {
        return response;
    }
    if let Err(err) = totp::verify(ctx.db(), user_id, &body.code, totp::now_secs()).await {
        return totp_error(err);
    }
    match totp::disable(ctx.db(), user_id).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => {
            tracing::error!(error = %err, "解绑两步验证失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                format!("解绑两步验证失败：{err}"),
            )
        }
    }
}

/// `POST /api/v1/auth/totp/recovery`：重新生成一批恢复码（旧的立刻作废）。
pub async fn totp_regenerate_recovery(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Json(body): Json<RegenerateRecoveryRequest>,
) -> Response {
    let Some(user_id) = actor.user_id.as_deref() else {
        return error_response(StatusCode::BAD_REQUEST, "invalid", "当前凭据不属于任何账号");
    };
    if let Err(response) = check_own_password(&ctx, user_id, &body.password).await {
        return response;
    }
    match totp::regenerate_recovery(ctx.db(), user_id, &body.code, totp::now_secs()).await {
        Ok(codes) => Json(TotpRecoveryCodesView { codes }).into_response(),
        Err(err) => totp_error(err),
    }
}

/// 口令通过之后怎么走。
enum Gate {
    /// 不需要第二因子，直接发会话
    Done,
    /// 绑了：去验证码页
    Totp,
    /// 没绑 + 系统强制：去绑定页
    Setup,
}

async fn gate(ctx: &Ctx, user_id: &str) -> Result<Gate, Box<Response>> {
    let enrolled = totp::is_enrolled(ctx.db(), user_id).await.map_err(|err| {
        tracing::error!(error = %err, "读两步验证状态失败");
        Box::new(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "auth_error",
            "登录失败",
        ))
    })?;
    if enrolled {
        return Ok(Gate::Totp);
    }
    let required = totp::required(ctx.db()).await.map_err(|err| {
        tracing::error!(error = %err, "读强制两步验证策略失败");
        Box::new(error_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "auth_error",
            "登录失败",
        ))
    })?;
    Ok(if required { Gate::Setup } else { Gate::Done })
}

/// 邮箱 + 口令 → 账号。失败时给出可直接返回的响应（与账号不存在同一句话）。
/// 邮箱 + 口令换用户的唯一入口：先过限速，再验口令，失败记一次。
///
/// 两层防护各管一头：这里按「邮箱 + 来源 IP」限速（Redis，挡来自同一处的撞库），
/// [`auth::login`] 内部按账号锁（DB，挡针对单个账号的爆破）。撞库试的往往是不存在的
/// 邮箱，账号锁没有落点，所以这一层不能省。
async fn credentials(
    ctx: &Ctx,
    body: &LoginRequest,
    client: &ClientInfo,
) -> Result<auth::User, Box<Response>> {
    // 被挡住时连口令都不验：省一次 argon2，也不给攻击者拿它测 CPU 的机会
    if let Some(blocked) = check_rate_limit(ctx, &body.email, client.ip).await {
        return Err(Box::new(too_many_attempts(blocked.retry_secs)));
    }

    match auth::login(ctx.db(), &body.email, &body.password).await {
        Ok(auth::LoginOutcome::Ok(user)) => {
            clear_rate_limit(ctx, &body.email, client.ip).await;
            Ok(user)
        }
        // 账号不存在与口令错误返回同一个响应，不给枚举留信号
        Ok(auth::LoginOutcome::Invalid) => {
            tracing::warn!(
                email = %mask_email(&body.email),
                source = %source_label(client.ip),
                "登录失败"
            );
            match record_rate_limit(ctx, &body.email, client.ip).await {
                // 这一次刚好触发限速：直接回 429，别让对方以为还能接着试
                Some(blocked) => {
                    // 来源级撞库触发异常登录告警（尽力而为，不影响响应）
                    ctx.webhooks()
                        .notify_login_anomaly(
                            &body.email,
                            client.ip.map(|ip| ip.to_string()).as_deref(),
                            &format!(
                                "同一来源登录连续失败达到上限，已限制 {} 秒",
                                blocked.retry_secs
                            ),
                        )
                        .await;
                    Err(Box::new(too_many_attempts(blocked.retry_secs)))
                }
                None => Err(Box::new(error_response(
                    StatusCode::UNAUTHORIZED,
                    "invalid_credentials",
                    "邮箱或口令错误",
                ))),
            }
        }
        // 锁定是「认出来了但不许」：423，与 401 分开，前端才有机会说清楚
        Ok(auth::LoginOutcome::Locked { retry_secs }) => {
            ctx.webhooks()
                .notify_login_anomaly(
                    &body.email,
                    client.ip.map(|ip| ip.to_string()).as_deref(),
                    &format!("账号连续登录失败达到上限，已锁定 {} 秒", retry_secs),
                )
                .await;
            Err(Box::new(error_response(
                StatusCode::LOCKED,
                "account_locked",
                format!("登录失败次数过多，请 {retry_secs} 秒后再试"),
            )))
        }
        Err(err) => {
            tracing::error!(error = %err, "登录查询失败");
            Err(Box::new(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "auth_error",
                "登录失败",
            )))
        }
    }
}

/// 这个来源现在被挡着吗？
///
/// Redis 不可用时**放行**并记告警：限速是减速带，不是唯一防线；为了它把所有人
/// 挡在门外，比被撞库更糟。
async fn check_rate_limit(
    ctx: &Ctx,
    email: &str,
    source: Option<std::net::IpAddr>,
) -> Option<rate_limit::Blocked> {
    let limiter = ctx.rate_limit()?;
    match limiter.check(email, source).await {
        Ok(blocked) => blocked,
        Err(err) => {
            tracing::warn!(error = %err, "登录限速查询失败，本次放行");
            None
        }
    }
}

/// 记一次失败，返回「这一次是否触发限速」。
async fn record_rate_limit(
    ctx: &Ctx,
    email: &str,
    source: Option<std::net::IpAddr>,
) -> Option<rate_limit::Blocked> {
    let limiter = ctx.rate_limit()?;
    match limiter.record(email, source).await {
        Ok(blocked) => blocked,
        Err(err) => {
            tracing::warn!(error = %err, "登录失败计数写入失败");
            None
        }
    }
}

/// 登录成功清零。写失败只告警：它只影响「下一次失败从几次开始数」。
async fn clear_rate_limit(ctx: &Ctx, email: &str, source: Option<std::net::IpAddr>) {
    let Some(limiter) = ctx.rate_limit() else {
        return;
    };
    if let Err(err) = limiter.clear(email, source).await {
        tracing::warn!(error = %err, "登录成功但限速计数清零失败");
    }
}

/// 429 + `Retry-After`。
fn too_many_attempts(retry_secs: i64) -> Response {
    let retry = retry_secs.max(1);
    let mut response = error_response(
        StatusCode::TOO_MANY_REQUESTS,
        "too_many_attempts",
        format!("尝试过于频繁，请 {retry} 秒后再试"),
    );
    if let Ok(value) = retry.to_string().parse::<axum::http::HeaderValue>() {
        response
            .headers_mut()
            .insert(axum::http::header::RETRY_AFTER, value);
    }
    response
}

/// 日志里的邮箱：保留前两位与域名，不留完整地址。
fn mask_email(email: &str) -> String {
    let email = email.trim();
    match email.split_once('@') {
        Some((local, domain)) if !local.is_empty() => {
            let head: String = local.chars().take(2).collect();
            format!("{head}***@{domain}")
        }
        _ => "***".to_string(),
    }
}

/// 日志里的来源：IP 原样，认不出来写 `unknown`。
fn source_label(source: Option<std::net::IpAddr>) -> String {
    source.map_or_else(|| "unknown".to_string(), |ip| ip.to_string())
}

fn clamp_keep_hours(keep_hours: Option<u64>) -> u64 {
    keep_hours.unwrap_or(0).min(auth::KEEP_SIGNED_HOURS)
}

/// 一次登录的「现场」：直连对端地址 + 浏览器 UA，原样记到会话行上。
///
/// IP **只认 TCP 对端**（`ConnectInfo`），不读 `X-Forwarded-For`——与鉴权中间件同一
/// 口径，否则「上次登录的 IP」会跟着代理头随便变。
///
/// 做成自定义提取器而不是直接要 `ConnectInfo`：测试里的请求（`oneshot`）没有
/// `ConnectInfo`，直接提取会整条请求被判 500；这里缺失就按「未知来源」处理。
pub struct ClientInfo {
    pub ip: Option<std::net::IpAddr>,
    /// 原样保留（截到 512 字符）；只是展示用，不做任何解析
    pub user_agent: Option<String>,
}

/// UA 头长度上限：正常浏览器远小于它，超长的多半是别人在灌数据。
const MAX_USER_AGENT: usize = 512;

impl<S: Send + Sync> FromRequestParts<S> for ClientInfo {
    type Rejection = std::convert::Infallible;

    async fn from_request_parts(parts: &mut Parts, _state: &S) -> Result<Self, Self::Rejection> {
        let user_agent = parts
            .headers
            .get(axum::http::header::USER_AGENT)
            .and_then(|value| value.to_str().ok())
            .map(|raw| raw.chars().take(MAX_USER_AGENT).collect::<String>())
            .filter(|raw| !raw.is_empty());
        Ok(Self {
            ip: parts
                .extensions
                .get::<ConnectInfo<SocketAddr>>()
                .map(|info| info.0.ip()),
            user_agent,
        })
    }
}

/// 一次「邮箱 + 口令 → 会话令牌」的兑换，两个登录端点共用。
struct Issued {
    token: auth::Token,
    expires_at: String,
    /// 实际签发的有效期（秒）。cookie 的 `Max-Age` 必须用它——
    /// 写死默认时长会让「保持登录」的会话在浏览器里提前消失，DB 里却还活着
    ttl_secs: i64,
    user: UserView,
}

/// 签发会话并补齐「上一次登录」。两个登录出口（第一步直接通过、第二步验码通过）
/// 共用这一段，避免两份实现各说各话。
async fn issue_session(
    ctx: &Ctx,
    user: &auth::User,
    keep_hours: u64,
    client: &ClientInfo,
    user_agent: Option<&str>,
    source: auth::ClientSource,
) -> Result<Issued, Box<Response>> {
    // 这次登录的「现场」（时间、IP、UA）就记在下面这条会话行上：一次登录一行，
    // 「上一次登录」= 这个账号除当前这一行之外最近的一行，不需要在 users 上再存副本。
    let ttl = auth::session_ttl(keep_hours);
    let (token, expires_at) = match auth::issue_token_as(
        ctx.db(),
        &user.id,
        "session",
        source,
        ttl,
        client.ip,
        user_agent.or(client.user_agent.as_deref()),
    )
    .await
    {
        Ok(issued) => issued,
        Err(err) => {
            tracing::error!(error = %err, "签发令牌失败");
            return Err(Box::new(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "auth_error",
                "签发令牌失败",
            )));
        }
    };

    // 刚建的行要排除掉，否则「上次登录」会显示成本次
    let current = match auth::authenticate(ctx.db(), &token).await {
        Ok(Some(live)) => live.session_id,
        _ => String::new(),
    };
    let last = auth::last_login(ctx.db(), &user.id, &current)
        .await
        .unwrap_or_else(|err| {
            tracing::warn!(error = %err, "读登录历史失败，按首次登录处理");
            auth::LastLogin::default()
        });

    Ok(Issued {
        token,
        expires_at,
        ttl_secs: ttl.as_secs() as i64,
        user: UserView {
            id: user.id.clone(),
            email: user.email.clone(),
            nickname: user.nickname.clone(),
            // 登录响应与随后的 `/auth/session` 同一口径：上一次登录（首次为空）
            last_logged_at: last.at,
            last_logged_ip: last.ip,
            user_agent: last.user_agent,
        },
    })
}

/// 把签发结果装成「登录完成」的响应（带 Cookie）。
fn done_response(issued: Issued) -> Response {
    let mut response = Json(LoginResponse::Done(LoginDone {
        expires_at: issued.expires_at.clone(),
        kind: "session".to_string(),
        user: issued.user.clone(),
    }))
    .into_response();
    attach_cookie(&mut response, &issued);
    response
}

/// 给响应加会话 Cookie。构造失败属于内部错误——但此时令牌已经签发，
/// 客户端拿不到就等于登录失败，所以必须换成 500 而不是静默返回一个没 Cookie 的 200。
fn attach_cookie(response: &mut Response, issued: &Issued) {
    match session_cookie(issued.token.expose(), issued.ttl_secs).parse() {
        Ok(value) => {
            response.headers_mut().insert(SET_COOKIE, value);
        }
        Err(_) => {
            *response = error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "auth_error",
                "Cookie 头构造失败",
            );
        }
    }
}

/// 验一次码（TOTP 或恢复码），失败时给出可直接返回的响应。
async fn verify_code(ctx: &Ctx, user_id: &str, code: &str) -> Result<(), Response> {
    totp::verify(ctx.db(), user_id, code, totp::now_secs())
        .await
        .map_err(totp_error)
}

/// 两步验证的存储错误 → 对外响应。
///
/// 「还没绑定」在登录流程里是 401（凭据这一关没过），在其他接口是 400。
///
/// **响应里只有两种说法**：码不对、或者锁到什么时候。绝不带「已失败 N 次 / 还剩 M 次」——
/// 那等于把锁定门槛交给对方，爆破的人可以在最后一次之前收手，换个时间接着来。
fn totp_error(err: totp::Error) -> Response {
    match err {
        totp::Error::InvalidCode => error_response(
            StatusCode::UNAUTHORIZED,
            "totp_invalid",
            "验证码不正确，请重新输入",
        ),
        // 只给等待时长：那是使用者自己需要的；失败计数与剩余次数一律不外传
        totp::Error::Locked { retry_secs } => error_response(
            StatusCode::LOCKED,
            "account_locked",
            format!("登录失败次数过多，请 {retry_secs} 秒后再试"),
        ),
        totp::Error::NotConfirmed | totp::Error::NotFound => error_response(
            StatusCode::BAD_REQUEST,
            "totp_not_configured",
            "还没有绑定两步验证",
        ),
        totp::Error::AlreadyConfirmed => error_response(
            StatusCode::CONFLICT,
            "totp_already_confirmed",
            "已经绑定过两步验证，要换绑请先解绑",
        ),
        err @ totp::Error::Crypto(_) => {
            tracing::error!(error = %err, "两步验证种子不可用");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "totp_unavailable",
                "两步验证暂时不可用，请联系运维",
            )
        }
        err @ totp::Error::Db(_) => {
            tracing::error!(error = %err, "两步验证存储失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                "两步验证操作失败",
            )
        }
    }
}

/// 校验本人当前口令（解绑/重生成恢复码这类敏感自助操作的前置）。
async fn check_own_password(ctx: &Ctx, user_id: &str, password: &str) -> Result<(), Response> {
    match auth::check_password(ctx.db(), user_id, password).await {
        Ok(true) => Ok(()),
        Ok(false) => Err(error_response(
            StatusCode::BAD_REQUEST,
            "wrong_current_password",
            "当前口令不正确",
        )),
        Err(err) => {
            tracing::error!(error = %err, "校验口令失败");
            Err(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                "校验口令失败",
            ))
        }
    }
}

/// 绑定接口的身份来源：登录票据，或一条真实会话。
enum Subject {
    Ticket {
        user_id: String,
    },
    Session {
        user_id: String,
        #[allow(dead_code)]
        actor: Actor,
    },
}

/// 解析调用者是谁。
///
/// 这两条路必须都留着：登录流程里被强制绑定的人**还没有会话**（这正是设计要求），
/// 而设置页主动绑定的人手上只有会话。票据的用途在这里被钉死为 `bind`——
/// 验证票据换不到种子，否则「已绑定」可以被降级成「正在绑定」。
async fn resolve_subject(
    ctx: &Ctx,
    headers: &axum::http::HeaderMap,
    ticket: Option<&str>,
) -> Result<Subject, Response> {
    if let Some(ticket) = ticket.map(str::trim).filter(|ticket| !ticket.is_empty()) {
        let Some(user_id) = auth::verify_login_ticket(ticket, auth::TicketPurpose::Bind) else {
            return Err(error_response(
                StatusCode::UNAUTHORIZED,
                "ticket_invalid",
                "登录票据无效或已过期，请重新输入邮箱与口令",
            ));
        };
        match auth::is_active(ctx.db(), &user_id).await {
            Ok(true) => return Ok(Subject::Ticket { user_id }),
            Ok(false) => {
                return Err(error_response(
                    StatusCode::UNAUTHORIZED,
                    "unauthorized",
                    "账号不可用",
                ));
            }
            Err(err) => {
                tracing::error!(error = %err, "校验账号状态失败");
                return Err(error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "auth_error",
                    "校验账号失败",
                ));
            }
        }
    }

    let raw = session_token_from(headers)
        .or_else(|| {
            headers
                .get(axum::http::header::AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "))
                .map(|value| value.trim().to_string())
        })
        .unwrap_or_default();
    let Some(token) = auth::Token::parse(&raw) else {
        return Err(error_response(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "缺少凭据",
        ));
    };
    match auth::authenticate(ctx.db(), &token).await {
        Ok(Some(authenticated)) if authenticated.user.is_some() => {
            let user_id = authenticated
                .user
                .as_ref()
                .map(|user| user.id.clone())
                .unwrap_or_default();
            let actor = Actor::from_authenticated(authenticated, None);
            Ok(Subject::Session { user_id, actor })
        }
        Ok(_) => Err(error_response(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "令牌无效或已过期",
        )),
        Err(err) => {
            tracing::error!(error = %err, "鉴权查询失败");
            Err(error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "auth_error",
                "鉴权查询失败",
            ))
        }
    }
}

/// `GET /api/v1/auth/ws-ticket`：换一张 WebSocket 连接票据。
///
/// 单独一条是为了重连：断线重连只需要一张新票，不该为此把权限、偏好、头像全拉一遍。
pub async fn ws_ticket(State(_ctx): State<Ctx>, Extension(actor): Extension<Actor>) -> Response {
    if actor.kind == "cli" {
        return error_response(
            StatusCode::BAD_REQUEST,
            "cli_token",
            "CLI 通道凭据没有 WebSocket 连接可开",
        );
    }
    Json(WsTicketView {
        ticket: xdsd_store::auth::issue_ws_ticket(&actor.session_id),
        expires_in: xdsd_store::auth::WS_TICKET_TTL_SECS,
    })
    .into_response()
}

/// `POST /api/v1/auth/logout`：吊销该用户全部会话并清 Cookie。
pub async fn logout(State(ctx): State<Ctx>, request: Request) -> Response {
    let Some(actor) = request.extensions().get::<Actor>().cloned() else {
        return error_response(StatusCode::UNAUTHORIZED, "unauthorized", "未认证");
    };
    // CLI 通道不是某个人的会话，没有「登出」这个动作；要停它只能吊销授权
    let Some(user_id) = actor.user_id.as_deref() else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "cli_token",
            "CLI 通道令牌没有会话可登出，请在 Web 或 /auth/cli 吊销该授权",
        );
    };
    match auth::logout_session(ctx.db(), &actor.audit_meta(), &actor.session_id, user_id).await {
        Ok(_) => {
            let mut response = StatusCode::NO_CONTENT.into_response();
            // 即使没带 Cookie 也照样下发清除头：幂等，客户端不必判断自己有没有 Cookie
            if let Ok(value) = session_cookie("", 0).parse() {
                response.headers_mut().insert(SET_COOKIE, value);
            }
            response
        }
        Err(err) => {
            tracing::error!(error = %err, "登出失败");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "auth_error", "登出失败")
        }
    }
}

/// `GET /api/v1/auth/session`：当前凭据对应的账号与过期时间。
pub async fn session(State(ctx): State<Ctx>, request: Request) -> Response {
    let Some(actor) = request.extensions().get::<Actor>().cloned() else {
        return error_response(StatusCode::UNAUTHORIZED, "unauthorized", "未认证");
    };
    // 账号偏好跟着会话一起下发：前端首次进来（本地没有选择）就靠它初始化
    let settings = match actor.user_id.as_deref() {
        Some(user_id) => match auth::prefs(ctx.db(), user_id).await {
            Ok(prefs) => Some(UserSettings {
                language: prefs.language,
                notify_email: prefs.notify_email,
            }),
            Err(err) => {
                tracing::warn!(error = %err, "读账号偏好失败，按未设置处理");
                None
            }
        },
        None => None,
    };
    // 头像只给访问地址
    let avatar = match actor.user_id.as_deref() {
        Some(user_id) => match avatar::meta(ctx.db(), user_id).await {
            Ok(meta) => meta.map(avatar_view),
            Err(err) => {
                tracing::warn!(error = %err, "读头像元数据失败，按没有头像处理");
                None
            }
        },
        None => None,
    };
    // 权限跟着会话一起下发：前端一次拿全，不用为「按钮该不该亮」再问一轮
    let permissions = match actor.user_id.as_deref() {
        Some(user_id) => match rbac::effective(ctx.db(), user_id).await {
            Ok(effective) => Permissions {
                system: effective.system,
                namespaces: effective.namespaces,
            },
            Err(err) => {
                tracing::warn!(error = %err, "计算有效权限失败，按无权限处理");
                Permissions::default()
            }
        },
        // CLI 通道按内置管理员处理（与判定逻辑一致）
        None => Permissions {
            system: vec!["*:*".to_string()],
            namespaces: Default::default(),
        },
    };
    // 「上次登录」= 这个账号除当前这条之外最近的一条会话记录（首次登录为空）
    let user = match actor.user_id.as_deref() {
        Some(user_id) => match auth::last_login(ctx.db(), user_id, &actor.session_id).await {
            Ok(last) => actor.user_view().map(|mut view| {
                view.last_logged_at = last.at;
                view.last_logged_ip = last.ip;
                view.user_agent = last.user_agent;
                view
            }),
            Err(err) => {
                tracing::warn!(error = %err, "读登录历史失败，按首次登录处理");
                actor.user_view()
            }
        },
        None => None,
    };

    // 票据只发给真人会话：CLI 通道不是「谁登录了」，也就不该能开网页连接
    let ws = (actor.kind != "cli").then(|| WsTicketView {
        ticket: xdsd_store::auth::issue_ws_ticket(&actor.session_id),
        expires_in: xdsd_store::auth::WS_TICKET_TTL_SECS,
    });

    Json(SessionResponse {
        user,
        kind: actor.kind,
        expires_at: actor.expires_at,
        settings,
        avatar,
        permissions,
        ws,
    })
    .into_response()
}

/// 存储层元数据 → 对外视图：拼好访问路径
fn avatar_view(meta: avatar::Meta) -> AvatarView {
    AvatarView {
        url: super::avatar::url_of(&meta),
    }
}

/// `POST /api/v1/auth/logout-all`：退出所有设备（吊销自己名下全部会话）。
///
/// 与「逐条下线」是同一个动作的批量形态，区别只是顺手把当前 Cookie 也清掉，
/// 免得浏览器还揣着一张已经死掉的票。
pub async fn logout_all(State(ctx): State<Ctx>, request: axum::extract::Request) -> Response {
    let Some(actor) = request.extensions().get::<Actor>().cloned() else {
        return error_response(StatusCode::UNAUTHORIZED, "unauthorized", "未认证");
    };
    let Some(user_id) = actor.user_id.as_deref() else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "cli_token",
            "CLI 通道凭据不属于任何账号，没有会话可退出",
        );
    };
    match auth::logout_all(ctx.db(), &actor.audit_meta(), user_id).await {
        Ok(revoked) => {
            tracing::info!(user_id, revoked, "已退出全部设备");
            let mut response = StatusCode::NO_CONTENT.into_response();
            if let Ok(value) = session_cookie("", 0).parse() {
                response.headers_mut().insert(SET_COOKIE, value);
            }
            response
        }
        Err(err) => {
            tracing::error!(error = %err, "退出全部设备失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "auth_error",
                "退出全部设备失败",
            )
        }
    }
}

/// `GET /api/v1/auth/sessions`：本人名下还有哪些「开着的门」。
///
/// 只看自己的：路径里没有账号参数，过滤条件就是当前凭据的 `user_id`。
/// 浏览器会话与 CI 令牌一起列——从使用者的角度，它们都是「某个地方还用着我的身份」。
pub async fn list_sessions(State(ctx): State<Ctx>, Extension(actor): Extension<Actor>) -> Response {
    let Some(user_id) = actor.user_id.as_deref() else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "cli_token",
            "CLI 通道凭据不属于任何账号，没有会话可列",
        );
    };
    match auth::list_sessions(ctx.db(), user_id, &actor.session_id).await {
        Ok(rows) => Json(SessionListView {
            sessions: rows
                .into_iter()
                .map(|row| SessionItemView {
                    id: row.id,
                    kind: row.kind,
                    client: row.client,
                    created_at: row.created_at,
                    last_used_at: row.last_used_at,
                    expires_at: row.expires_at,
                    client_ip: row.client_ip,
                    user_agent: row.user_agent,
                    current: row.current,
                })
                .collect(),
        })
        .into_response(),
        Err(err) => {
            tracing::error!(error = %err, "读会话列表失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                format!("读会话列表失败：{err}"),
            )
        }
    }
}

/// `DELETE /api/v1/auth/sessions/{id}`：下线一条会话（只能是自己名下的）。
///
/// 包含当前这条：浏览器把自己的 Cookie 也作废，等于「退出登录」，前端照常跳登录页。
/// 吊销别人名下的 id 一律 404——不区分「不存在」与「不是你的」。
pub async fn revoke_session(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> Response {
    let Some(user_id) = actor.user_id.as_deref() else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "cli_token",
            "CLI 通道凭据不属于任何账号，没有会话可下线",
        );
    };
    // 先挡掉形状不对的 id：直接交给 `$1::uuid` 会变成 500
    if !auth::is_uuid(&id) {
        return error_response(StatusCode::NOT_FOUND, "not_found", "会话不存在");
    }
    match auth::logout_session(ctx.db(), &actor.audit_meta(), &id, user_id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => error_response(StatusCode::NOT_FOUND, "not_found", "会话不存在或已失效"),
        Err(err) => {
            tracing::error!(error = %err, "下线会话失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                format!("下线会话失败：{err}"),
            )
        }
    }
}

/// `PUT /api/v1/auth/settings/{key}`：改**自己**的单个偏好项。
///
/// 不走 `users` 对象权限（那是管理员管别人）；这是「登录即可」的自助操作，
/// 所以挂在 `auth` 下、只要求已认证。
pub async fn set_setting(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(key): Path<String>,
    Json(body): Json<SetSettingRequest>,
) -> Response {
    let Some(user_id) = actor.user_id.as_deref() else {
        // CLI 通道凭据不属于任何账号
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid",
            "当前凭据不属于任何账号（CLI 通道），没有界面偏好可存",
        );
    };
    match auth::set_setting(ctx.db(), user_id, &key, &body.value).await {
        Ok(value) => Json(SettingView {
            key,
            value: Some(value),
        })
        .into_response(),
        Err(auth::Error::Invalid(invalid)) => {
            error_response(StatusCode::BAD_REQUEST, "invalid", invalid.to_string())
        }
        Err(auth::Error::NotFound) => {
            error_response(StatusCode::NOT_FOUND, "not_found", "账号不存在")
        }
        Err(err) => {
            tracing::error!(error = %err, "保存界面偏好失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                format!("保存界面偏好失败：{err}"),
            )
        }
    }
}

/// `DELETE /api/v1/auth/settings/{key}`：清掉某个偏好项，回到默认。
pub async fn clear_setting(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(key): Path<String>,
) -> Response {
    let Some(user_id) = actor.user_id.as_deref() else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid",
            "当前凭据不属于任何账号（CLI 通道），没有界面偏好可删",
        );
    };
    match auth::clear_setting(ctx.db(), user_id, &key).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(auth::Error::Invalid(invalid)) => {
            error_response(StatusCode::BAD_REQUEST, "invalid", invalid.to_string())
        }
        Err(auth::Error::NotFound) => {
            error_response(StatusCode::NOT_FOUND, "not_found", "账号不存在")
        }
        Err(err) => {
            tracing::error!(error = %err, "清除界面偏好失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                format!("清除界面偏好失败：{err}"),
            )
        }
    }
}

/// `PUT /api/v1/auth/profile`：改自己的展示名（昵称）。
///
/// 昵称是展示名不是身份：改了不踢会话，撞车按 409 报（唯一键确实会撞）。
pub async fn update_profile(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Json(body): Json<UpdateProfileRequest>,
) -> Response {
    let Some(user_id) = actor.user_id.as_deref() else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid",
            "当前凭据不属于任何账号（CLI 通道），没有昵称可改",
        );
    };
    match auth::update_profile(ctx.db(), user_id, body.nickname.as_deref()).await {
        // 昵称改完回的就是「当前账号」本身；「上次登录」属于会话历史，这里不掺
        Ok(user) => Json(UserView {
            id: user.id,
            email: user.email,
            nickname: user.nickname,
            last_logged_at: None,
            last_logged_ip: None,
            user_agent: None,
        })
        .into_response(),
        Err(auth::Error::DuplicateNickname) => error_response(
            StatusCode::CONFLICT,
            "duplicate_nickname",
            "这个昵称已经有人用了，换一个",
        ),
        Err(auth::Error::Invalid(invalid)) => {
            error_response(StatusCode::BAD_REQUEST, "invalid", invalid.to_string())
        }
        Err(auth::Error::NotFound) => {
            error_response(StatusCode::NOT_FOUND, "not_found", "账号不存在")
        }
        Err(err) => {
            tracing::error!(error = %err, "改昵称失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                format!("改昵称失败：{err}"),
            )
        }
    }
}

/// `POST /api/v1/auth/password`：自助改口令。
///
/// 保留当前会话、吊销其余会话——刚改完口令就被踢回登录页是最没必要的一种体验。
pub async fn change_password(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Json(body): Json<ChangePasswordRequest>,
) -> Response {
    let Some(user_id) = actor.user_id.as_deref() else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid",
            "当前凭据不属于任何账号（CLI 通道），无法改口令",
        );
    };
    match auth::change_own_password(
        ctx.db(),
        user_id,
        &actor.session_id,
        &body.current_password,
        &body.new_password,
    )
    .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(auth::Error::WrongPassword) => error_response(
            StatusCode::BAD_REQUEST,
            "wrong_current_password",
            "当前口令不正确",
        ),
        Err(auth::Error::Invalid(invalid)) => {
            error_response(StatusCode::BAD_REQUEST, "invalid", invalid.to_string())
        }
        Err(auth::Error::NotFound) => {
            error_response(StatusCode::NOT_FOUND, "not_found", "账号不存在")
        }
        Err(err) => {
            tracing::error!(error = %err, "改口令失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                format!("改口令失败：{err}"),
            )
        }
    }
}

/// `PUT /api/v1/auth/avatar`：请求体就是图片二进制，类型由 `Content-Type` 给出。
///
/// 不做 multipart：只有一个文件、没有别的字段，multipart 的边界解析纯属多余。
/// 响应回**新的访问地址**，客户端换 `<img src>` 即可。
pub async fn put_avatar(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    headers: axum::http::HeaderMap,
    body: Bytes,
) -> Response {
    let Some(user_id) = actor.user_id.as_deref() else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid",
            "当前凭据不属于任何账号（CLI 通道），没有头像可传",
        );
    };
    let mime = headers
        .get(CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_string();
    match avatar::put(ctx.db(), user_id, &mime, &body).await {
        Ok(meta) => Json(avatar_view(meta)).into_response(),
        // 415 / 413 是客户端的错，但对用户只是「这张图不行」——文案里说清怎么才行
        Err(avatar::Error::UnsupportedType) => error_response(
            StatusCode::UNSUPPORTED_MEDIA_TYPE,
            "unsupported_media_type",
            "头像只支持 PNG / JPEG / WebP",
        ),
        Err(avatar::Error::TooLarge) => error_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            format!("头像不能超过 {} KB", avatar::MAX_BYTES / 1024),
        ),
        Err(avatar::Error::Empty) => {
            error_response(StatusCode::BAD_REQUEST, "empty_avatar", "请求体是空的")
        }
        Err(err) => {
            tracing::error!(error = %err, "保存头像失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                format!("保存头像失败：{err}"),
            )
        }
    }
}

/// `DELETE /api/v1/auth/avatar`：删掉头像，回到「没设过」（幂等）。
pub async fn delete_avatar(State(ctx): State<Ctx>, Extension(actor): Extension<Actor>) -> Response {
    let Some(user_id) = actor.user_id.as_deref() else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid",
            "当前凭据不属于任何账号（CLI 通道），没有头像可删",
        );
    };
    match avatar::delete(ctx.db(), user_id).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => {
            tracing::error!(error = %err, "删头像失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                format!("删头像失败：{err}"),
            )
        }
    }
}

#[cfg(test)]
mod extractor_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;

    /// 登录现场：UA 原样取到、超长截断、没有就算 `None`
    #[tokio::test]
    async fn client_info_captures_user_agent() {
        let (mut parts, _) = HttpRequest::builder()
            .header(axum::http::header::USER_AGENT, "Mozilla/5.0 (test)")
            .body(Body::empty())
            .expect("构造请求失败")
            .into_parts();
        let client = ClientInfo::from_request_parts(&mut parts, &())
            .await
            .expect("提取不该失败");
        assert_eq!(client.user_agent.as_deref(), Some("Mozilla/5.0 (test)"));
        assert!(client.ip.is_none(), "测试请求没有 ConnectInfo");

        let long = "u".repeat(MAX_USER_AGENT + 50);
        let (mut parts, _) = HttpRequest::builder()
            .header(axum::http::header::USER_AGENT, long.as_str())
            .body(Body::empty())
            .expect("构造请求失败")
            .into_parts();
        let client = ClientInfo::from_request_parts(&mut parts, &())
            .await
            .expect("提取不该失败");
        assert_eq!(
            client.user_agent.map(|ua| ua.chars().count()),
            Some(MAX_USER_AGENT),
            "超长 UA 要截断，别让 UA 变成一条任意长度的输入"
        );

        let (mut parts, _) = HttpRequest::builder()
            .body(Body::empty())
            .expect("构造请求失败")
            .into_parts();
        let client = ClientInfo::from_request_parts(&mut parts, &())
            .await
            .expect("提取不该失败");
        assert_eq!(client.user_agent, None, "没有 UA 就不记");
    }
}

/// 从 `Cookie` 头里取会话令牌明文。
///
/// 只认一个名字，不解析完整 Cookie 语法（不需要 `Expires`、引号等）：
/// 头里的其它键直接跳过。
pub fn session_token_from(headers: &axum::http::HeaderMap) -> Option<String> {
    let raw = headers.get(COOKIE)?.to_str().ok()?;
    raw.split(';')
        .filter_map(|pair| pair.split_once('='))
        .find(|(name, _)| name.trim() == SESSION_COOKIE)
        .map(|(_, value)| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

/// 拼 `Set-Cookie`。
///
/// `Secure`：debug 构建（本机开发、内网 HTTP 直连）关掉，release 强制打开——
/// 上线后仍走明文 HTTP 的话登录会直接失败，这是刻意的：宁可登不上，不可明文传令牌。
fn session_cookie(token: &str, max_age_secs: i64) -> String {
    let mut cookie = format!(
        "{SESSION_COOKIE}={token}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age_secs}"
    );
    if !cfg!(debug_assertions) {
        cookie.push_str("; Secure");
    }
    cookie
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(cookie: &str) -> axum::http::HeaderMap {
        let mut headers = axum::http::HeaderMap::new();
        headers.insert(COOKIE, HeaderValue::from_str(cookie).expect("构造头失败"));
        headers
    }

    #[test]
    fn reads_session_cookie_by_name() {
        assert_eq!(
            session_token_from(&headers("other=1; xdsd_session=abc123; theme=dark")).as_deref(),
            Some("abc123")
        );
        // 值两侧的空白要吃掉
        assert_eq!(
            session_token_from(&headers("xdsd_session = abc ")).as_deref(),
            Some("abc")
        );
        // 只认这个名字：别家的 session 不能拿来当自己的
        assert!(session_token_from(&headers("session=abc; PHPSESSID=x")).is_none());
        assert!(session_token_from(&headers("xdsd_session=")).is_none());
        assert!(session_token_from(&axum::http::HeaderMap::new()).is_none());
    }

    #[test]
    fn cookie_attributes() {
        let fresh = session_cookie("tok", 3600);
        assert!(fresh.starts_with("xdsd_session=tok;"));
        assert!(fresh.contains("HttpOnly"));
        assert!(fresh.contains("SameSite=Strict"));
        assert!(fresh.contains("Path=/"));
        assert!(fresh.contains("Max-Age=3600"));
        // debug 构建不加 Secure，release 必须加
        assert_eq!(fresh.contains("Secure"), !cfg!(debug_assertions));

        let cleared = session_cookie("", 0);
        assert!(cleared.contains("Max-Age=0"));
    }
}
