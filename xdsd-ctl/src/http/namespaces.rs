//! 空间删除：建作业 → 后台执行 → 进度可查。
//!
//! 顺序（不能变）：
//!
//! ```text
//! 标 deleting（入口随即拒绝新注册/建流）→ [计划模式：等数据面丢资源集] → 清 Redis → 删库
//! ```
//!
//! **每步都有超时，超时就降级继续**。删除一旦被触发就必须走到「删库」——
//! 卡在中途留下的半删空间比删偏更糟：它会持续被注册、被订阅、被推送。
//! 所以 `planned` 与 `forced` 的差别只有一点：**等不等数据面收敛**。
//! 两者都不会因为某一步失败而停手；走得干净与否记在作业的 `steps` 里（`degraded`）。
//!
//! 只有一步可能真失败：**删库**。那是 PG 不可用，此时作业记 `failed`、空间停在
//! `deleting`，再次调删除会新建一个作业从断点续做。
//!
//! `deleting` 即代表下线： `namespace::resolve` 对 `deleting` 一律返回不存在。

use axum::Json;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::auth::Actor;
use super::{Ctx, audit_meta, error_response};
use xdsd_core::ads::SnapshotProvider;
use xdsd_core::dto::{
    AddMemberRequest, CreateNamespaceRequest, DeletionStep, MemberListResponse, MemberView,
    NamespaceDeleteAccepted, NamespaceDeletionView, NamespaceListResponse, NamespaceView,
    SetRolesRequest, UpdateNamespaceRequest,
};
use xdsd_core::namespace::{Namespace, Status};
use xdsd_store::auth;
use xdsd_store::deletion::{self, Job, Mode, Phase, StepState};
use xdsd_store::namespace;
use xdsd_store::rbac;
use xdsd_store::redis::purge::Channel;

/// 单步超时默认值。超时即降级继续，不阻断删除。
const DEFAULT_STEP_TIMEOUT_MS: u64 = 5_000;
/// 等数据面收敛时的轮询间隔。
const POLL: Duration = Duration::from_millis(100);

fn step_timeout() -> Duration {
    let ms = std::env::var("XDSD_NS_DELETE_TIMEOUT_MS")
        .ok()
        .and_then(|raw| raw.parse::<u64>().ok())
        .unwrap_or(DEFAULT_STEP_TIMEOUT_MS);
    Duration::from_millis(ms)
}

/// `DELETE /api/v1/namespaces/{id}`：按计划删，先等数据面把该空间推空（有超时）。
pub async fn delete(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> Response {
    start(ctx, actor, id, Mode::Planned).await
}

/// `DELETE /api/v1/namespaces/{id}/force`：不等数据面，直接清。
pub async fn force_delete(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
) -> Response {
    start(ctx, actor, id, Mode::Forced).await
}

/// `GET /api/v1/namespaces/{id}/deletion`：最近一次删除作业的进度。
pub async fn progress(State(ctx): State<Ctx>, Path(id): Path<String>) -> Response {
    match deletion::latest(ctx.db(), &id).await {
        Ok(Some(job)) => Json(view(&job)).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found", "该空间没有删除记录"),
        Err(err) => internal(err, "读取删除进度"),
    }
}

async fn start(ctx: Ctx, actor: Actor, id: String, mode: Mode) -> Response {
    let namespace = match namespace::get(ctx.db(), &id).await {
        Ok(Some(namespace)) => namespace,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "空间不存在"),
        Err(err) => return internal(err, "读取空间"),
    };
    if namespace.is_default {
        return error_response(
            StatusCode::BAD_REQUEST,
            "default_immutable",
            "默认空间不可删除：它是归属兜底，删掉后匹配不到 selector 的注册就无处可去",
        );
    }

    let job = match deletion::start(ctx.db(), &namespace, mode, deletion::plan_steps(mode)).await {
        Ok(job) => job,
        Err(deletion::Error::InProgress(id)) => {
            return error_response(
                StatusCode::CONFLICT,
                "deletion_in_progress",
                format!("该空间已有删除在进行中（作业 {id}），用 GET .../deletion 查进度"),
            );
        }
        Err(err) => return internal(err, "创建删除作业"),
    };

    let accepted = view(&job);
    let job_id = job.id.clone();
    let runner = Runner {
        ctx,
        actor,
        namespace,
        mode,
        job,
    };
    tokio::spawn(async move {
        if let Err(err) = runner.run().await {
            tracing::error!(job = %job_id, error = %err, "删除作业异常结束");
        }
    });

    (
        StatusCode::ACCEPTED,
        Json(NamespaceDeleteAccepted { job: accepted }),
    )
        .into_response()
}

/// 一个删除作业的执行体。
struct Runner {
    ctx: Ctx,
    actor: Actor,
    namespace: Namespace,
    mode: Mode,
    job: Job,
}

impl Runner {
    async fn run(mut self) -> Result<(), deletion::Error> {
        let timeout = step_timeout();
        let name = self.namespace.name.clone();

        // 1. 标 deleting：从这一刻起 RPC 入口就拒绝新注册/建流/订阅
        if let Err(err) = self.mark(&name).await {
            // 标记失败（PG 不可用）：作业记 failed，空间状态没变，重试即可
            self.job.phase = Phase::Failed;
            self.job.error = Some(err);
            deletion::save(self.ctx.db(), &self.job).await?;
            return Ok(());
        }

        // 2. 计划模式：等数据面把该空间推空（超时降级）
        if self.mode == Mode::Planned && !self.wait_data_plane(timeout).await {
            tracing::warn!(namespace = %self.namespace.id, "等待数据面收敛超时，降级继续删除");
        }

        // 3. 清 Redis（超时或失败 → 降级，继续删库）
        self.purge_redis(timeout).await;

        // 4. 删库：这一步没有超时，必须完成。删完把「空间已删除」事件
        //    发给订阅者（订阅者是全局 hook，不随空间级联删除，正常入队
        //    走 outbox 投递）
        self.purge_db().await;

        Ok(())
    }

    /// 标 `deleting` 并记第一步。返回 `Err(原因)` 表示这一步失败。
    async fn mark(&mut self, name: &str) -> Result<(), String> {
        let started = Instant::now();
        let result = if self.namespace.status == Status::Deleting {
            Ok(())
        } else {
            namespace::set_status(self.ctx.db(), &self.namespace.id, Status::Deleting)
                .await
                .map(|_| ())
                .map_err(|err| err.to_string())
        };
        match result {
            Ok(()) => {
                self.ctx.admin_changed();
                self.job.phase = Phase::Marking;
                self.finish_step(
                    "mark_deleting",
                    StepState::Done,
                    Some(format!("空间 {name} 进入 deleting")),
                    started,
                );
                if let Err(err) = deletion::save(self.ctx.db(), &self.job).await {
                    // 进度写不进去不该阻断删除本身：日志留痕，继续往下走
                    tracing::warn!(error = %err, "写删除进度失败");
                }
                tracing::info!(namespace = %self.namespace.id, name, "空间进入 deleting");
                Ok(())
            }
            Err(err) => {
                self.finish_step(
                    "mark_deleting",
                    StepState::Failed,
                    Some(err.clone()),
                    started,
                );
                Err(err)
            }
        }
    }

    /// 等 `Hub` 里该空间的资源集消失。没有刷新器（测试直连路由）时按已收敛处理。
    async fn wait_data_plane(&mut self, limit: Duration) -> bool {
        let started = Instant::now();
        self.job.phase = Phase::WaitingDataPlane;
        self.start_step("wait_data_plane", "等数据面把该空间推空");
        let _ = deletion::save(self.ctx.db(), &self.job).await;

        let drained = match self.ctx.hub() {
            None => true,
            Some(hub) => {
                let mut drained = hub.resources(&self.namespace.id).is_none();
                while !drained && started.elapsed() < limit {
                    tokio::time::sleep(POLL).await;
                    drained = hub.resources(&self.namespace.id).is_none();
                }
                drained
            }
        };

        let detail = if drained {
            "数据面已丢弃该空间的资源集".to_string()
        } else {
            format!("超时 {}ms 未收敛，降级继续", limit.as_millis())
        };
        self.finish_step(
            "wait_data_plane",
            if drained {
                StepState::Done
            } else {
                StepState::Degraded
            },
            Some(detail),
            started,
        );
        let _ = deletion::save(self.ctx.db(), &self.job).await;
        drained
    }

    /// 清 Redis。失败或超时都只是降级——库必须删掉。
    async fn purge_redis(&mut self, limit: Duration) {
        let started = Instant::now();
        self.job.phase = Phase::PurgingRedis;
        self.start_step("purge_redis", "清该空间的注册数据");
        let _ = deletion::save(self.ctx.db(), &self.job).await;

        let Some(channel) = self.ctx.purge_channel() else {
            self.finish_step(
                "purge_redis",
                StepState::Degraded,
                Some("未配置清场通道（进程内没有 Redis 连接）".to_string()),
                started,
            );
            let _ = deletion::save(self.ctx.db(), &self.job).await;
            return;
        };

        // 先量规模，进度里能给出「一共多少键」
        let expected = channel.inspect(&self.namespace.id).await.ok();
        let namespace_id = self.namespace.id.clone();
        let (state, detail) =
            match tokio::time::timeout(limit, purge_with(channel, namespace_id)).await {
                Ok(Ok(keys)) => {
                    let total = expected.map(|count| count.keys).unwrap_or(keys);
                    (StepState::Done, format!("删除 {keys} 个键（预估 {total}）"))
                }
                Ok(Err(err)) => (StepState::Degraded, format!("清注册数据失败：{err}")),
                Err(_) => (
                    StepState::Degraded,
                    format!("超时 {}ms，未清完的键靠 7 天 TTL 收敛", limit.as_millis()),
                ),
            };
        self.finish_step("purge_redis", state, Some(detail), started);
        let _ = deletion::save(self.ctx.db(), &self.job).await;
    }

    /// 删库。这一步失败就是真失败，空间停在 `deleting`（重试会新建作业续做）。
    async fn purge_db(&mut self) {
        let started = Instant::now();
        self.job.phase = Phase::PurgingDb;
        self.start_step("purge_db", "删除空间与其从属数据");
        let _ = deletion::save(self.ctx.db(), &self.job).await;

        match namespace::delete(
            self.ctx.db(),
            &audit_meta(Some(&self.actor)),
            &self.namespace.id,
        )
        .await
        {
            Ok(purged) => {
                let detail = format!(
                    "配置 {} / 组合 {} / 密钥 {} / 策略 {} / 服务 {} / 令牌 {} / 发布结果 {}",
                    purged.configs,
                    purged.combineds,
                    purged.secrets,
                    purged.policies,
                    purged.services,
                    purged.tokens,
                    purged.push_results
                );
                self.finish_step("purge_db", StepState::Done, Some(detail), started);
                self.job.phase = if self.degraded() {
                    Phase::Degraded
                } else {
                    Phase::Done
                };
                tracing::info!(
                    namespace = %self.namespace.id,
                    name = %purged.name,
                    mode = self.mode.as_str(),
                    phase = self.job.phase.as_str(),
                    "空间已删除"
                );
                // 收尾通知：空间行已删，事件体里的 id/name 是遗值；订阅者
                // 是全局 hook，正常入队走 outbox
                self.ctx
                    .webhooks()
                    .notify_namespace_deleted(
                        &self.namespace.id,
                        &self.namespace.name,
                        self.mode.as_str(),
                    )
                    .await;
            }
            Err(err) => {
                self.finish_step(
                    "purge_db",
                    StepState::Failed,
                    Some(err.to_string()),
                    started,
                );
                self.job.phase = Phase::Failed;
                self.job.error = Some(err.to_string());
                tracing::error!(namespace = %self.namespace.id, error = %err, "删库失败，空间停在 deleting");
            }
        }
        let _ = deletion::save(self.ctx.db(), &self.job).await;
    }

    fn degraded(&self) -> bool {
        self.job
            .steps
            .iter()
            .any(|step| step.state == StepState::Degraded)
    }

    fn start_step(&mut self, name: &str, detail: &str) {
        if let Some(step) = self.job.steps.iter_mut().find(|step| step.name == name) {
            step.state = StepState::Running;
            step.detail = Some(detail.to_string());
        }
    }

    fn finish_step(
        &mut self,
        name: &str,
        state: StepState,
        detail: Option<String>,
        started: Instant,
    ) {
        let ms = started.elapsed().as_millis().min(u64::MAX as u128) as u64;
        if let Some(step) = self.job.steps.iter_mut().find(|step| step.name == name) {
            step.state = state;
            step.detail = detail;
            step.ms = Some(ms);
        }
    }
}

/// 清场调用包一层，让错误在 `timeout` 里也有类型。
async fn purge_with(channel: Arc<Channel>, namespace_id: String) -> Result<u64, String> {
    channel
        .purge(&namespace_id)
        .await
        .map_err(|err| err.to_string())
}

fn view(job: &Job) -> NamespaceDeletionView {
    let steps: Vec<DeletionStep> = job
        .steps
        .iter()
        .map(|step| DeletionStep {
            name: step.name.clone(),
            state: step_state(step.state).to_string(),
            detail: step.detail.clone(),
            ms: step.ms,
        })
        .collect();
    let steps_done = steps
        .iter()
        .filter(|step| step.state == "done" || step.state == "degraded")
        .count();
    NamespaceDeletionView {
        id: job.id.clone(),
        namespace_id: job.namespace_id.clone(),
        namespace_name: job.namespace_name.clone(),
        mode: job.mode.as_str().to_string(),
        phase: job.phase.as_str().to_string(),
        finished: job.phase.finished(),
        steps_total: steps.len() as u32,
        steps_done: steps_done as u32,
        steps,
        error: job.error.clone(),
        started_at: job.started_at.clone(),
        updated_at: job.updated_at.clone(),
        finished_at: job.finished_at.clone(),
    }
}

fn step_state(state: StepState) -> &'static str {
    match state {
        StepState::Pending => "pending",
        StepState::Running => "running",
        StepState::Done => "done",
        StepState::Degraded => "degraded",
        StepState::Failed => "failed",
    }
}

fn internal(err: impl std::fmt::Display, action: &str) -> Response {
    tracing::error!(error = %err, "{action} 失败");

    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "store_error",
        format!("{action}失败：{err}"),
    )
}

// === 列表与创建 ===
//
// **列出**只要登录：可见范围由绑定决定（系统级管理员看全部），所以不进 `RULES`
// 的对象判定——那里只能表达「系统级 / 某个空间」二选一，而这里要的是「我绑过的
// 所有空间」。
//
// **创建**要系统级权限（`namespace:write`），且**自动把创建者绑成该空间管理员**：
// 空间级判定只认空间绑定，不这么做的话建完自己都进不去。

/// `GET /api/v1/namespaces`：列出调用者可见的空间。
pub async fn list(State(ctx): State<Ctx>, Extension(actor): Extension<Actor>) -> Response {
    let (viewer, system_admin) = match actor.user_id.as_deref() {
        Some(user_id) => match rbac::system_role_keys(ctx.db(), user_id).await {
            Ok(roles) => (
                user_id.to_string(),
                roles.iter().any(|role| role == "admin"),
            ),
            Err(err) => return internal(err, "查系统级角色"),
        },
        // CLI 通道没有账号，按内置管理员处理（与判定逻辑一致）
        None => (String::new(), true),
    };

    match namespace::list_visible(ctx.db(), &viewer, system_admin).await {
        Ok(records) => Json(NamespaceListResponse {
            namespaces: records.iter().map(view_of).collect(),
        })
        .into_response(),
        Err(err) => internal(err, "列出空间"),
    }
}

/// `POST /api/v1/namespaces`：建空间。
pub async fn create(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Json(body): Json<CreateNamespaceRequest>,
) -> Response {
    match namespace::create(
        ctx.db(),
        &audit_meta(Some(&actor)),
        body.name.trim(),
        body.selector.as_deref(),
        None,
        None,
    )
    .await
    {
        Ok(created) => {
            tracing::info!(
                namespace = %created.id,
                name = %created.name,
                creator = %actor.email,
                "空间已创建（成员需单独分配）"
            );
            // 喊刷新循环来对账：不靠定时扫描数据库发现「多了个空间」
            ctx.admin_changed();
            (StatusCode::CREATED, Json(view_of(&created))).into_response()
        }
        Err(namespace::Error::InvalidName(reason)) => error_response(
            StatusCode::BAD_REQUEST,
            "invalid_name",
            format!("空间名不合规：{reason:?}"),
        ),
        Err(namespace::Error::DuplicateName) => {
            error_response(StatusCode::CONFLICT, "duplicate_name", "空间名已存在")
        }
        Err(err) => internal(err, "建空间"),
    }
}

fn view_of(record: &namespace::Namespace) -> NamespaceView {
    NamespaceView {
        id: record.id.clone(),
        name: record.name.clone(),
        status: record.status.as_str().to_string(),
        is_default: record.is_default,
        selector: record.selector.clone(),
        version: record.version,
        push_paused: record.push_paused,
    }
}

/// `GET /api/v1/namespaces/{ns}/members`：列出这个空间的成员。
pub async fn list_members(State(ctx): State<Ctx>, Path(id): Path<String>) -> Response {
    match rbac::members(ctx.db(), &id).await {
        Ok(members) => Json(MemberListResponse {
            members: members
                .into_iter()
                .map(|member| MemberView {
                    user_id: member.user_id,
                    email: member.email,
                    nickname: member.nickname,
                    roles: member.roles,
                })
                .collect(),
        })
        .into_response(),
        Err(err) => internal(err, "列出空间成员"),
    }
}

/// `POST /api/v1/namespaces/{ns}/members`：把一个账号加进空间。
pub async fn add_member(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<AddMemberRequest>,
) -> Response {
    let Some(user) = (match auth::find(ctx.db(), body.user.trim()).await {
        Ok(user) => user,
        Err(err) => return internal(err, "查账号"),
    }) else {
        return error_response(StatusCode::NOT_FOUND, "user_not_found", "账号不存在");
    };
    // 只认内置角色（空间级自定义角色还没有管理入口，别在这里悄悄放行）
    let Some(role) = (match rbac::resolve_role(ctx.db(), Some(&id), body.role.trim()).await {
        Ok(role) => role,
        Err(err) => return internal(err, "解析角色"),
    }) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "unknown_role",
            "没有这个角色（可用：admin / operator / viewer）",
        );
    };

    let meta = audit_meta(Some(&actor));
    match rbac::grant(ctx.db(), &meta, &user.id, Some(&id), &role.id).await {
        Ok(()) => {
            tracing::info!(
                namespace = %id,
                user = %user.email,
                role = %role.key,
                by = %actor.email,
                "空间成员已授权"
            );
            // 权限变了，前端要重新问一次会话；这里只把最新成员表回给调用方
            list_members(State(ctx), Path(id)).await
        }
        Err(err) => internal(err, "授权空间成员"),
    }
}

/// `DELETE /api/v1/namespaces/{ns}/members/{user}`：把这个账号从空间里摘掉（收回他的全部角色）。
pub async fn remove_member(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((id, user_key)): Path<(String, String)>,
) -> Response {
    let Some(user) = (match auth::find(ctx.db(), user_key.trim()).await {
        Ok(user) => user,
        Err(err) => return internal(err, "查账号"),
    }) else {
        return error_response(StatusCode::NOT_FOUND, "user_not_found", "账号不存在");
    };
    let meta = audit_meta(Some(&actor));
    match rbac::revoke_all(ctx.db(), &meta, &user.id, Some(&id)).await {
        Ok(0) => error_response(
            StatusCode::NOT_FOUND,
            "member_not_found",
            "这个账号不在该空间里",
        ),
        Ok(_) => {
            tracing::info!(
                namespace = %id,
                user = %user.email,
                by = %actor.email,
                "空间成员已移除"
            );
            list_members(State(ctx), Path(id)).await
        }
        Err(err) => internal(err, "移除空间成员"),
    }
}

/// `PUT /api/v1/namespaces/{ns}/members/{user}/roles`：整体替换某人在这一个空间里的角色。
///
/// 与 `POST /members` 的区别：那个是「**加**一个角色」（`rbac::grant`，幂等），这个
/// 是「就是这几个」。成员有多个角色时想去掉其中一个，只能走这里——用「全收回再加」
/// 拼两步，中间失败会让他短暂失去全部权限。
///
/// 空数组等于把人移出空间（与 `DELETE /members/{user}` 同效，调用方按语义选）。
pub async fn set_member_roles(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((ns, user_key)): Path<(String, String)>,
    Json(body): Json<SetRolesRequest>,
) -> Response {
    let Some(user) = (match auth::find(ctx.db(), user_key.trim()).await {
        Ok(user) => user,
        Err(err) => return internal(err, "查账号"),
    }) else {
        return error_response(StatusCode::NOT_FOUND, "user_not_found", "账号不存在");
    };

    // 空间作用域解析：同名时空间自定义角色优先于全局，与判定保持一致
    let mut resolved: Vec<(String, String)> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for raw in &body.roles {
        let role_key = raw.trim();
        if role_key.is_empty() || !seen.insert(role_key.to_string()) {
            continue;
        }
        match rbac::resolve_role(ctx.db(), Some(&ns), role_key).await {
            Ok(Some(role)) => resolved.push((role.id, role.key)),
            Ok(None) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "unknown_role",
                    format!("这个空间里没有角色 {role_key}"),
                );
            }
            Err(err) => {
                tracing::error!(error = %err, "解析角色失败");
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "解析角色失败",
                );
            }
        }
    }

    let meta = audit_meta(Some(&actor));
    match rbac::set_roles(ctx.db(), &meta, &user.id, Some(&ns), &resolved).await {
        Ok(roles) => {
            tracing::info!(
                namespace = %ns,
                user = %user.email,
                roles = ?roles,
                by = %actor.email,
                "空间成员角色已替换"
            );
            list_members(State(ctx), Path(ns)).await
        }
        Err(err) => internal(err, "替换空间角色"),
    }
}

/// `PATCH /api/v1/namespaces/{id}`：编辑空间元数据（名称 / 标签选择器）。
///
/// 两个字段都可选；省略 = 不变。selector 传空串 = 清空。选择器改动只影响之后的
/// 注册归属，已有实例不迁移；前端必须在提交前说清楚。
pub async fn update(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(id): Path<String>,
    Json(body): Json<UpdateNamespaceRequest>,
) -> Response {
    if body.name.is_none() && body.selector.is_none() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "no_fields",
            "至少提供 name 或 selector",
        );
    }
    let meta = audit_meta(Some(&actor));
    match namespace::update(
        ctx.db(),
        &meta,
        &id,
        body.name.as_deref(),
        body.selector.as_deref(),
    )
    .await
    {
        Ok(record) => {
            tracing::info!(
                namespace = %record.id,
                name = %record.name,
                by = %actor.email,
                "空间元数据已更新"
            );
            Json(view_of(&record)).into_response()
        }
        Err(namespace::Error::NotFound) => {
            error_response(StatusCode::NOT_FOUND, "not_found", "空间不存在")
        }
        Err(namespace::Error::DuplicateName) => {
            error_response(StatusCode::CONFLICT, "duplicate_name", "这个空间名已被占用")
        }
        Err(namespace::Error::InvalidName(reason)) => error_response(
            StatusCode::BAD_REQUEST,
            "invalid_name",
            format!("空间名不合规：{reason:?}"),
        ),
        Err(namespace::Error::InvalidSelector(reason)) => error_response(
            StatusCode::BAD_REQUEST,
            "invalid_selector",
            format!("标签选择器不合规：{reason}"),
        ),
        Err(err) => internal(err, "编辑空间"),
    }
}
