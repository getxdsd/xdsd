//! 空间自定义角色（`/api/v1/namespaces/{ns}/roles`）。
//!
//! 内置三角色是迁移里写死的；这里管的是「空间自己定义的角色」，让管理员能把
//! 一批细粒度权限打包再分发，而不必每次从 admin/operator/viewer 里挑一个近似的。
//!
//! **两道安全边界，缺一不可**：
//!
//! 1. **dom 隔离**：自定义角色的策略行 `v1` 是空间 id，不是 `*`。判定时请求的域
//!    就是空间 id，所以它只在这个空间生效——即使把 `user` 写进策略也不会在系统级
//!    请求上匹配到（那里的域是 `*`）。这一条是存储层的，绕不过去。
//! 2. **提权校验**：`Authorizer::can_grant` 要求「每条策略都在创建者自己的权限内」。
//!    没有它，只要拿到 `member:write` 就能造一个 `config:*` 角色发给自己，等于自封
//!    管理员。`act = "*"` 会被展开成逐个动作校验，通配符越不过这条线。
//!
//! 另外显式拒绝系统级对象（`user` / `settings` / `cli_grant`）：配了也不生效，
//! 与其让人困惑，不如当场告诉他不支持。

use axum::Json;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::auth::Actor;
use super::{Ctx, error_response};
use xdsd_core::dto::{
    CreateRoleRequest, PolicyRule, RoleListResponse, RoleView, SetRolePoliciesRequest,
};
use xdsd_store::rbac;

/// 不能配给空间自定义角色的对象：它们只在系统级（`dom = *`）有意义。
const SYSTEM_ONLY_OBJECTS: [&str; 3] = ["user", "settings", "cli_grant"];

/// 把刚写的策略同步进进程内的矩阵快照。
///
/// `Authorizer` 启动时装载一次；管理面改完策略不重载的话，新权限要等重启才生效——
/// 那会让「建好角色、绑给人、他还是 404」变成最难查的一类问题。
///
/// 重载失败时存储层会清空旧矩阵，避免撤销后的权限继续生效；调用方返回明确错误。
async fn reload_matrix(ctx: &Ctx, what: &str) -> Result<(), Response> {
    let adapter = rbac::PolicyAdapter::new(ctx.db().clone());
    match ctx.authorizer().reload(&adapter).await {
        Ok(()) => Ok(()),
        Err(err) => {
            tracing::error!(error = %err, "{what}后重载权限矩阵失败，旧矩阵已清空");
            ctx.mark_not_ready();
            Err(error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "permission_matrix_unavailable",
                "角色变更已写入数据库，但当前进程无法同步权限；为避免使用旧权限，受控操作已拒绝，请重启服务",
            ))
        }
    }
}

fn internal(err: impl std::fmt::Display, what: &str) -> Response {
    tracing::error!(error = %err, "{what}失败");
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "internal",
        &format!("{what}失败"),
    )
}

/// 把请求里的策略转成存储层要的 `(obj, act)`，并做静态校验。
///
/// 动态校验（提权）在 [`check_grant`] 里——那需要作者自己的有效权限。
fn normalize(policies: &[PolicyRule]) -> Result<Vec<(String, String)>, Response> {
    let mut out: Vec<(String, String)> = Vec::new();
    for rule in policies {
        let obj = rule.obj.trim();
        let act = rule.act.trim();
        if obj.is_empty() || act.is_empty() {
            return Err(error_response(
                StatusCode::BAD_REQUEST,
                "invalid_policy",
                "策略的对象和动作都不能为空",
            ));
        }
        if SYSTEM_ONLY_OBJECTS.contains(&obj) {
            return Err(error_response(
                StatusCode::BAD_REQUEST,
                "system_only_object",
                &format!("{obj} 是系统级权限，不能配给空间角色"),
            ));
        }
        if act != "*" && !rbac::ACTIONS.contains(&act) {
            return Err(error_response(
                StatusCode::BAD_REQUEST,
                "invalid_action",
                &format!(
                    "不认识的动作 {act}（可用：{} 或 *）",
                    rbac::ACTIONS.join(" / ")
                ),
            ));
        }
        // 同一个 (obj, act) 写两遍没有额外含义，去掉简化审计与展示
        if !out.iter().any(|(o, a)| o == obj && a == act) {
            out.push((obj.to_string(), act.to_string()));
        }
    }
    Ok(out)
}

/// 提权校验：这些策略必须都在作者自己的权限内。
async fn check_grant(
    ctx: &Ctx,
    actor: &Actor,
    namespace_id: &str,
    policies: &[(String, String)],
) -> Result<(), Response> {
    let Some(user_id) = actor.user_id.as_deref() else {
        // CLI 通道按内置管理员处理，与判定逻辑一致
        if actor.kind == xdsd_store::auth::CLI_TOKEN_KIND {
            return Ok(());
        }
        return Err(error_response(
            StatusCode::UNAUTHORIZED,
            "unauthorized",
            "未认证",
        ));
    };

    // 作者在这个空间的**有效**角色：空间绑定 ∪ 系统角色（与 `authorize::check` 一致）
    let mut roles = match rbac::namespace_role_keys(ctx.db(), user_id, namespace_id).await {
        Ok(roles) => roles,
        Err(err) => return Err(internal(err, "查空间角色")),
    };
    match rbac::system_role_keys(ctx.db(), user_id).await {
        Ok(system) => roles.extend(system),
        Err(err) => return Err(internal(err, "查系统角色")),
    }

    if ctx.authorizer().can_grant(&roles, namespace_id, policies) {
        return Ok(());
    }
    Err(error_response(
        StatusCode::FORBIDDEN,
        "exceeds_own_permissions",
        "这些权限超出了你自己的范围：不能授出你没有的权限",
    ))
}

/// `GET /api/v1/namespaces/{ns}/roles`：空间能用的角色（自己的 + 全局的）。
pub async fn list(State(ctx): State<Ctx>, Path(ns): Path<String>) -> Response {
    let roles = match rbac::list_roles(ctx.db(), Some(&ns)).await {
        Ok(roles) => roles,
        Err(err) => return internal(err, "列角色"),
    };

    let mut views = Vec::with_capacity(roles.len());
    for role in roles {
        // 内置角色的策略写在 `*` 域；自定义角色写在自己的空间域
        let dom = role
            .namespace_id
            .clone()
            .unwrap_or_else(|| rbac::SYSTEM_DOMAIN.to_string());
        let policies = match rbac::role_policies(ctx.db(), &role.key, &dom).await {
            Ok(policies) => policies,
            Err(err) => return internal(err, "读角色策略"),
        };
        views.push(RoleView {
            id: role.id,
            key: role.key,
            name: role.name,
            description: role.description,
            builtin: role.builtin,
            namespace_id: role.namespace_id,
            policies: policies
                .into_iter()
                .map(|(obj, act)| PolicyRule { obj, act })
                .collect(),
        });
    }
    Json(RoleListResponse { roles: views }).into_response()
}

/// `POST /api/v1/namespaces/{ns}/roles`：建自定义角色并设策略。
pub async fn create(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(ns): Path<String>,
    Json(body): Json<CreateRoleRequest>,
) -> Response {
    let policies = match normalize(&body.policies) {
        Ok(policies) => policies,
        Err(response) => return response,
    };
    if let Err(response) = check_grant(&ctx, &actor, &ns, &policies).await {
        return response;
    }

    let meta = actor.audit_meta();
    // 先建角色（拿到 key 与 id），再写策略：`set_role_policies` 按角色 key 定位，
    // 所以顺序不能反
    let role = match rbac::create_role(
        ctx.db(),
        &meta,
        Some(&ns),
        &body.key,
        body.name.trim(),
        body.description
            .as_deref()
            .map(str::trim)
            .filter(|v| !v.is_empty()),
    )
    .await
    {
        Ok(role) => role,
        Err(rbac::Error::InvalidRole(reason)) => {
            return error_response(StatusCode::BAD_REQUEST, "invalid_role", &reason);
        }
        Err(err) => return internal(err, "建角色"),
    };

    if let Err(err) = rbac::set_role_policies(ctx.db(), &meta, &role.key, &ns, &policies).await {
        // 策略写失败就把角色删掉，别留下一个「什么都不让做」的空壳
        let _ = rbac::delete_role(ctx.db(), &meta, &role.id).await;
        return internal(err, "写角色策略");
    }

    if let Err(response) = reload_matrix(&ctx, "建角色").await {
        return response;
    }
    tracing::info!(
        namespace = %ns,
        role = %role.key,
        policies = policies.len(),
        by = %actor.email,
        "自定义角色已创建"
    );
    list(State(ctx), Path(ns)).await
}

/// `PUT /api/v1/namespaces/{ns}/roles/{id}/policies`：覆写自定义角色的策略。
pub async fn set_policies(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((ns, id)): Path<(String, String)>,
    Json(body): Json<SetRolePoliciesRequest>,
) -> Response {
    // 只认这个空间自己的角色：拿别的空间的 id 来改，等于跨空间改权限
    let roles = match rbac::list_roles(ctx.db(), Some(&ns)).await {
        Ok(roles) => roles,
        Err(err) => return internal(err, "列角色"),
    };
    let Some(role) = roles.into_iter().find(|role| role.id == id) else {
        return error_response(StatusCode::NOT_FOUND, "not_found", "这个空间里没有该角色");
    };
    if role.builtin || role.namespace_id.is_none() {
        return error_response(
            StatusCode::BAD_REQUEST,
            "builtin_role",
            "内置角色的权限由矩阵决定，不能改",
        );
    }

    let policies = match normalize(&body.policies) {
        Ok(policies) => policies,
        Err(response) => return response,
    };
    if let Err(response) = check_grant(&ctx, &actor, &ns, &policies).await {
        return response;
    }

    let meta = actor.audit_meta();
    match rbac::set_role_policies(ctx.db(), &meta, &role.key, &ns, &policies).await {
        Ok(()) => {
            if let Err(response) = reload_matrix(&ctx, "改策略").await {
                return response;
            }
            tracing::info!(
                namespace = %ns,
                role = %role.key,
                policies = policies.len(),
                by = %actor.email,
                "角色策略已更新"
            );
            list(State(ctx), Path(ns)).await
        }
        Err(err) => internal(err, "写角色策略"),
    }
}

/// `DELETE /api/v1/namespaces/{ns}/roles/{id}`：删自定义角色，绑定随之级联删除。
pub async fn delete(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((ns, id)): Path<(String, String)>,
) -> Response {
    let roles = match rbac::list_roles(ctx.db(), Some(&ns)).await {
        Ok(roles) => roles,
        Err(err) => return internal(err, "列角色"),
    };
    let Some(role) = roles.into_iter().find(|role| role.id == id) else {
        return error_response(StatusCode::NOT_FOUND, "not_found", "这个空间里没有该角色");
    };
    // 全局角色属于系统级，删它得走系统级权限；这里一律拒绝，避免「在 A 空间里
    // 把全局 viewer 删了，影响所有空间」
    if role.namespace_id.as_deref() != Some(ns.as_str()) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "not_custom_role",
            "只能删这个空间自己的自定义角色",
        );
    }

    let meta = actor.audit_meta();
    match rbac::delete_role(ctx.db(), &meta, &id).await {
        Ok(true) => {
            if let Err(response) = reload_matrix(&ctx, "删角色").await {
                return response;
            }
            tracing::info!(
                namespace = %ns,
                role = %role.key,
                by = %actor.email,
                "自定义角色已删除"
            );
            list(State(ctx), Path(ns)).await
        }
        Ok(false) => error_response(StatusCode::NOT_FOUND, "not_found", "角色不存在"),
        Err(rbac::Error::BuiltinRole(_)) => {
            error_response(StatusCode::BAD_REQUEST, "builtin_role", "内置角色不能删除")
        }
        Err(err) => internal(err, "删角色"),
    }
}
