//! 组合配置的服务端路由（`/api/v1/namespaces/{ns}/combined`）。
//!
//! 组合是纯关系单元：只按 key 引用 base 配置、按 `position` 顺序拼接成一份
//! 产出（`xdsd_core::combine::resolve`），不持有内容，直接生效无草稿。
//! 存储与审计都在 `xdsd_store::combined`，这里只做编排与契约转换。

use axum::Json;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::auth::Actor;
use super::{Ctx, error_response};
use xdsd_core::dto::{
    CombinedListResponse, CombinedMemberView, CombinedView, CreateCombinedRequest,
    ResolvedCombinedResponse, SetCombinedDisabledRequest, UpdateCombinedRequest,
};
use xdsd_store::combined::{self, MemberState};

/// 把存储记录转成对外视图。
fn view(record: combined::CombinedRecord) -> CombinedView {
    CombinedView {
        id: record.id,
        namespace_id: record.namespace_id,
        key: record.key,
        version: record.version,
        rev: record.rev,
        disabled_at: record.disabled_at,
        members: record
            .members
            .into_iter()
            .map(|member| CombinedMemberView {
                key: member.key,
                state: state_name(member.state).to_string(),
            })
            .collect(),
        created_at: record.created_at,
        updated_at: record.updated_at,
    }
}

fn state_name(state: MemberState) -> &'static str {
    match state {
        MemberState::Active => "active",
        MemberState::Expired => "expired",
        MemberState::Missing => "missing",
    }
}

/// 组合与 base 配置共用一套错误语义，映射同 [`super::configs::store_error`]。
fn store_error(err: combined::Error, action: &str) -> Response {
    let detail = format!("{action}失败：{err}");
    let (status, code, message) = match err {
        combined::Error::NotFound => (StatusCode::NOT_FOUND, "not_found", "组合不存在"),
        combined::Error::DuplicateKey => (
            StatusCode::CONFLICT,
            "duplicate_key",
            "该空间下已存在同名组合",
        ),
        combined::Error::InvalidKey => (StatusCode::BAD_REQUEST, "invalid_key", "组合 key 不合法"),
        combined::Error::InvalidMembers => (
            StatusCode::BAD_REQUEST,
            "invalid_members",
            "成员列表不合法：key 必须合规且不重复",
        ),
        combined::Error::RevConflict => (
            StatusCode::CONFLICT,
            "rev_conflict",
            "组合已被其他人修改，请刷新后重试",
        ),
        combined::Error::NamespaceNotFound => {
            (StatusCode::NOT_FOUND, "namespace_not_found", "空间不存在")
        }
        other => {
            tracing::error!(error = %other, "{action} 失败");
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                detail.as_str(),
            )
        }
    };
    error_response(status, code, message)
}

/// 分配空间级版本（微秒时间戳），组合的关系变更都要推进它。
async fn allocate_version(ctx: &Ctx, namespace_id: &str) -> Result<i64, Response> {
    let now_us = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_micros() as i64)
        .unwrap_or_default();
    xdsd_store::next_version(ctx.db(), namespace_id, now_us)
        .await
        .map_err(|err| {
            tracing::error!(error = %err, "分配空间版本失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                format!("分配空间版本失败：{err}"),
            )
        })
}

/// `GET /api/v1/namespaces/{ns}/combined`：按 key 升序列出（含禁用的）。
pub async fn list(State(ctx): State<Ctx>, Path(ns): Path<String>) -> Response {
    match combined::list(ctx.db(), &ns).await {
        Ok(records) => Json(CombinedListResponse {
            combineds: records.into_iter().map(view).collect(),
        })
        .into_response(),
        Err(err) => store_error(err, "列出组合"),
    }
}

/// `GET /api/v1/namespaces/{ns}/combined/{id}`
pub async fn get(State(ctx): State<Ctx>, Path((_ns, id)): Path<(String, String)>) -> Response {
    match combined::get(ctx.db(), &id).await {
        Ok(Some(record)) => Json(view(record)).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found", "组合不存在"),
        Err(err) => store_error(err, "读取组合"),
    }
}

/// `POST /api/v1/namespaces/{ns}/combined`
pub async fn create(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(ns): Path<String>,
    Json(body): Json<CreateCombinedRequest>,
) -> Response {
    let member_refs: Vec<&str> = body.members.iter().map(String::as_str).collect();
    let version = match allocate_version(&ctx, &ns).await {
        Ok(version) => version,
        Err(response) => return response,
    };
    match combined::create(
        ctx.db(),
        &actor.audit_meta(),
        &ns,
        &body.key,
        &member_refs,
        version,
    )
    .await
    {
        Ok(record) => {
            ctx.notify_config_changed(&ns, Some(&record.key), "create")
                .await;
            (StatusCode::CREATED, Json(view(record))).into_response()
        }
        Err(err) => store_error(err, "创建组合"),
    }
}

/// `PUT /api/v1/namespaces/{ns}/combined/{id}`：整体替换成员与顺序（乐观锁）。
pub async fn update(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((_ns, id)): Path<(String, String)>,
    Json(body): Json<UpdateCombinedRequest>,
) -> Response {
    // 先取记录拿 namespace_id 用于分配版本；不存在在这里就短路
    let record = match combined::get(ctx.db(), &id).await {
        Ok(Some(record)) => record,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "组合不存在"),
        Err(err) => return store_error(err, "读取组合"),
    };
    let version = match allocate_version(&ctx, &record.namespace_id).await {
        Ok(version) => version,
        Err(response) => return response,
    };
    let member_refs: Vec<&str> = body.members.iter().map(String::as_str).collect();
    match combined::update(
        ctx.db(),
        &actor.audit_meta(),
        &id,
        body.rev,
        &body.key,
        &member_refs,
        version,
    )
    .await
    {
        Ok(record) => {
            ctx.notify_config_changed(&record.namespace_id, Some(&record.key), "update")
                .await;
            Json(view(record)).into_response()
        }
        Err(err) => store_error(err, "更新组合"),
    }
}

/// `POST /api/v1/namespaces/{ns}/combined/{id}/disable`：禁用或启用。
///
/// 禁用后的组合在读取路径上等价于不存在；两者都推进 `rev` 与版本。
pub async fn set_disabled(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((_ns, id)): Path<(String, String)>,
    Json(body): Json<SetCombinedDisabledRequest>,
) -> Response {
    let record = match combined::get(ctx.db(), &id).await {
        Ok(Some(record)) => record,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "组合不存在"),
        Err(err) => return store_error(err, "读取组合"),
    };
    let version = match allocate_version(&ctx, &record.namespace_id).await {
        Ok(version) => version,
        Err(response) => return response,
    };
    match combined::set_disabled(ctx.db(), &actor.audit_meta(), &id, body.disabled, version).await {
        Ok(record) => {
            ctx.notify_config_changed(&record.namespace_id, Some(&record.key), "window")
                .await;
            Json(view(record)).into_response()
        }
        Err(err) => store_error(err, "设置组合禁用状态"),
    }
}

/// `DELETE /api/v1/namespaces/{ns}/combined/{id}`
pub async fn delete(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((ns, id)): Path<(String, String)>,
) -> Response {
    // 删除前取一次 key：事件体与合并窗口都要用（拿不到不拦删除）
    let subject = match combined::get(ctx.db(), &id).await {
        Ok(Some(record)) => Some(record.key),
        _ => None,
    };
    match combined::delete(ctx.db(), &actor.audit_meta(), &id).await {
        Ok(()) => {
            ctx.notify_config_changed(&ns, subject.as_deref(), "delete")
                .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(err) => store_error(err, "删除组合"),
    }
}

/// `GET /api/v1/namespaces/{ns}/combined/{id}/resolved`：拼接产出预览。
///
/// 产出 = 每个成员的内容挂到成员自己的 key 名下（无深合并）。缺失/过期的
/// 成员跳过且在 `skipped` 里可见，不整份失败。
pub async fn resolved(State(ctx): State<Ctx>, Path((_ns, id)): Path<(String, String)>) -> Response {
    let record = match combined::get(ctx.db(), &id).await {
        Ok(Some(record)) => record,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "组合不存在"),
        Err(err) => return store_error(err, "读取组合"),
    };
    let keys: Vec<&str> = record.members.iter().map(|m| m.key.as_str()).collect();
    let sources = match combined::member_sources(ctx.db(), &record.namespace_id, &keys).await {
        Ok(sources) => sources,
        Err(err) => return store_error(err, "读取成员内容"),
    };
    let inputs: Vec<xdsd_core::combine::Member<'_>> = record
        .members
        .iter()
        .map(|member| xdsd_core::combine::Member {
            key: &member.key,
            // member_sources 回的是 base 配置的原始大小写，成员引用的写法可以
            // 不一致（两边都是 citext）；按 ASCII 大小写不敏感对上
            source: sources
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(&member.key))
                .map(|(_, source)| source.as_str()),
        })
        .collect();
    let out = xdsd_core::combine::resolve(&inputs);
    // 对外预览一律遮蔽密文：这份产出是用来「了解数据结构」的，不该带出任何
    // 真实值，也不该带出「引用了哪个 key」
    let yaml = xdsd_core::resolve::mask(&out.yaml);
    let mut value = match xdsd_core::yaml::parse_loose(&out.yaml) {
        Ok(value) => value,
        // 结构解析失败不该让预览整体失败：给个空结构，前端只展示 YAML
        Err(err) => {
            tracing::warn!(error = %err, "组合产出无法结构化，类型定义将为空");
            serde_json::Value::Null
        }
    };
    xdsd_core::resolve::mask_value(&mut value);
    Json(ResolvedCombinedResponse {
        key: record.key,
        yaml,
        value,
        skipped: out.skipped,
    })
    .into_response()
}
