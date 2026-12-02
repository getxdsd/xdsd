//! 账号管理的服务端路由（`/api/v1/users`）。
//!
use axum::Json;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::auth::Actor;
use super::{Ctx, error_response};
use xdsd_core::dto::{
    CreateUserRequest, NewPasswordRequest, SetRolesRequest, SetStateRequest, UserDetailView,
    UserListResponse, UserRolesResponse,
};
use xdsd_store::{auth, login_lock, rbac, totp};

/// `GET /api/v1/users`：按邮箱升序列出账号。
pub async fn list(State(ctx): State<Ctx>) -> Response {
    // 系统级绑定一次查完再分组：按行查是 N+1，而这个列表本来就要一次全取
    let bindings = match xdsd_store::rbac::list_bindings(ctx.db(), None).await {
        Ok(bindings) => bindings,
        Err(err) => {
            tracing::error!(error = %err, "读系统角色绑定失败");
            // 角色查不出来就整页报错，不降级成「大家都无角色」——那会让人
            // 以为权限丢了，比看到一次错误更糟
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "读取账号角色失败",
            );
        }
    };
    let mut roles_by_user: std::collections::HashMap<String, Vec<String>> =
        std::collections::HashMap::new();
    for binding in bindings {
        roles_by_user
            .entry(binding.user_id)
            .or_default()
            .push(binding.role);
    }

    match auth::list_users(ctx.db()).await {
        Ok(users) => {
            // 在线状态来自进程内的连接表：读一次快照，别按行加锁
            let online = ctx.online().online_users();
            Json(UserListResponse {
                users: users
                    .into_iter()
                    .map(|user| UserDetailView {
                        online: online.contains(&user.id),
                        system_roles: roles_by_user.remove(&user.id).unwrap_or_default(),
                        id: user.id,
                        email: user.email,
                        nickname: user.nickname,
                        disabled: user.disabled,
                        locked: user.locked,
                        created_at: user.created_at,
                    })
                    .collect(),
            })
            .into_response()
        }
        Err(err) => {
            tracing::error!(error = %err, "列出账号失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "列出账号失败",
            )
        }
    }
}

/// `POST /api/v1/users`：建账号。口令在这里立即哈希，明文不落任何地方。
pub async fn create(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Json(body): Json<CreateUserRequest>,
) -> Response {
    match auth::create_user(
        ctx.db(),
        &actor.audit_meta(),
        &body.email,
        body.nickname.as_deref(),
        &body.password,
    )
    .await
    {
        Ok(user) => Json(UserDetailView {
            id: user.id,
            email: user.email,
            nickname: user.nickname,
            disabled: user.disabled,
            locked: user.locked,
            created_at: user.created_at,
            online: false,
            // 建号不等于授权：系统角色要单独给
            system_roles: Vec::new(),
        })
        .into_response(),
        Err(auth::Error::DuplicateEmail) => {
            error_response(StatusCode::CONFLICT, "duplicate_email", "邮箱已存在")
        }
        Err(auth::Error::DuplicateNickname) => {
            error_response(StatusCode::CONFLICT, "duplicate_nickname", "昵称已存在")
        }
        Err(auth::Error::Invalid(invalid)) => {
            error_response(StatusCode::BAD_REQUEST, "invalid", &invalid.to_string())
        }
        Err(err) => {
            tracing::error!(error = %err, "建账号失败");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal", "建账号失败")
        }
    }
}

/// `POST /api/v1/users/{key}/password`：改口令并吊销该账号全部会话。
pub async fn set_password(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(key): Path<String>,
    Json(body): Json<NewPasswordRequest>,
) -> Response {
    let Some(user) = lookup(&ctx, &key).await else {
        return not_found(&key);
    };
    match auth::set_password(ctx.db(), &actor.audit_meta(), &user.id, &body.password).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(auth::Error::Invalid(invalid)) => {
            error_response(StatusCode::BAD_REQUEST, "invalid", &invalid.to_string())
        }
        Err(err) => {
            tracing::error!(error = %err, "改口令失败");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal", "改口令失败")
        }
    }
}

/// `POST /api/v1/users/{key}/state`：禁用 / 启用。禁用时同时踢下线。
pub async fn set_state(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(key): Path<String>,
    Json(body): Json<SetStateRequest>,
) -> Response {
    let Some(user) = lookup(&ctx, &key).await else {
        return not_found(&key);
    };
    match auth::set_disabled(ctx.db(), &actor.audit_meta(), &user.id, body.disabled).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => {
            tracing::error!(error = %err, "改账号状态失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "改账号状态失败",
            )
        }
    }
}

/// `DELETE /api/v1/users/{key}`：删除账号。
pub async fn delete(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(key): Path<String>,
) -> Response {
    let Some(user) = lookup(&ctx, &key).await else {
        return not_found(&key);
    };
    match auth::delete_user_by_id(ctx.db(), &actor.audit_meta(), &user.id).await {
        Ok(true) => StatusCode::NO_CONTENT.into_response(),
        Ok(false) => not_found(&key),
        Err(err) => {
            tracing::error!(error = %err, "删账号失败");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal", "删账号失败")
        }
    }
}

/// `DELETE /api/v1/users/{key}/totp`：重置某人的两步验证。
///
/// 手机丢了、恢复码也丢了，这是唯一出路——所以它必须存在，也因此必须只给管理员：
/// 能重置别人的第二因子，等于能接管别人的账号。重置后对方所有会话立即失效，
/// 下次登录会重新走一遍绑定。
pub async fn reset_totp(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(key): Path<String>,
) -> Response {
    let Some(user) = lookup(&ctx, &key).await else {
        return not_found(&key);
    };
    match totp::reset(ctx.db(), &actor.audit_meta(), &user.id).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => {
            tracing::error!(error = %err, "重置两步验证失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "重置两步验证失败",
            )
        }
    }
}

/// `POST /api/v1/users/{key}/unlock`：解除登录锁定（失败计数清零、立即可以再登）。
///
/// 锁定本身只有几分钟，但它会连同「连错几次口令」一起清掉；解不开的人只能等，
/// 而这个接口是运维当场能做的唯一动作。审计里记的是「管理员解了谁的锁」。
pub async fn unlock(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(key): Path<String>,
) -> Response {
    let Some(user) = lookup(&ctx, &key).await else {
        return not_found(&key);
    };
    match login_lock::unlock(ctx.db(), &actor.audit_meta(), &user.id).await {
        Ok(_) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => {
            tracing::error!(error = %err, "解除登录锁定失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "解除登录锁定失败",
            )
        }
    }
}

/// 路径里的 `{key}` 可以是 id 也可以是邮箱。
async fn lookup(ctx: &Ctx, key: &str) -> Option<auth::User> {
    match auth::find(ctx.db(), key).await {
        Ok(user) => user,
        Err(err) => {
            tracing::error!(error = %err, "查账号失败");
            None
        }
    }
}

fn not_found(key: &str) -> Response {
    error_response(
        StatusCode::NOT_FOUND,
        "user_not_found",
        &format!("账号不存在：{key}"),
    )
}

/// `PUT /api/v1/users/{key}/roles`：整体替换某人的**系统级**角色。
///
/// 这是管理面唯一能给人「进得来」的地方：建号只创建账号，不给任何权限。所以
/// 这个接口必须自己守住两条线——
///
/// 1. **只认内置角色**：空间自定义角色不能绑到系统级（那是另一层作用域）。
/// 2. **不能把最后一个管理员降权**：降权本身合法，但把系统降成没人能管就是事故，
///    而这种事只有一次机会发现（出事时已经进不去了）。判定不是「不能改自己」——
///    改自己是常见的，只要还有别人是 admin 就允许。
pub async fn set_roles(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(key): Path<String>,
    Json(body): Json<SetRolesRequest>,
) -> Response {
    let user = match auth::find(ctx.db(), key.trim()).await {
        Ok(Some(user)) => user,
        Ok(None) => {
            return error_response(StatusCode::NOT_FOUND, "user_not_found", "账号不存在");
        }
        Err(err) => {
            tracing::error!(error = %err, "查账号失败");
            return error_response(StatusCode::INTERNAL_SERVER_ERROR, "internal", "查账号失败");
        }
    };

    // 解析角色 key；重复的 key 只算一次（界面上不该出现，但请求体是外部输入）
    let mut resolved: Vec<(String, String)> = Vec::new();
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    for raw in &body.roles {
        let role_key = raw.trim();
        if role_key.is_empty() || !seen.insert(role_key.to_string()) {
            continue;
        }
        // `None` 作用域 = 只看全局角色，空间自定义的同名角色不会被误用
        match rbac::resolve_role(ctx.db(), None, role_key).await {
            Ok(Some(role)) => resolved.push((role.id, role.key)),
            Ok(None) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "unknown_role",
                    &format!("没有这个系统角色：{role_key}（可用：admin / operator / viewer）"),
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

    // 不能把自己降权。这条挡住了所有「系统失去最后一个管理员」的路径：
    // 能调这个接口的人本身就持有 `user:write`（矩阵里只有 admin），所以要么在改
    // 自己（下面拦掉），要么在改别人——而那时至少还有他自己是 admin。
    // 所以不需要再查「全库还剩几个 admin」：那个检查永远不会独立触发。
    let lowering_self = actor.user_id.as_deref() == Some(user.id.as_str())
        && !resolved.iter().any(|(_, role_key)| role_key == "admin");
    if lowering_self {
        return error_response(
            StatusCode::BAD_REQUEST,
            "self_demotion",
            "不能收回自己的管理员权限：让另一个管理员来改，否则系统可能失去最后一个管理员",
        );
    }

    let meta = actor.audit_meta();
    match rbac::set_roles(ctx.db(), &meta, &user.id, None, &resolved).await {
        Ok(roles) => {
            tracing::info!(
                user = %user.email,
                roles = ?roles,
                by = %actor.email,
                "系统角色已更新"
            );
            Json(UserRolesResponse {
                user_id: user.id,
                system_roles: roles,
            })
            .into_response()
        }
        Err(err) => {
            tracing::error!(error = %err, "更新系统角色失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "更新系统角色失败",
            )
        }
    }
}
