//! 策略配置的服务端路由（`/api/v1/namespaces/{ns}/policies`）。
//!
//! 草稿/发布两态、版本历史、回滚、禁用——骨架与业务配置一致；策略特有的只有
//! 发布时展开（`policy_target`）与匹配规则校验。内容按 `xdsd_core::policy` 的
//! 白名单严格校验，草稿也要合法。

use axum::Json;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::auth::Actor;
use super::{Ctx, error_response};
use xdsd_core::dto::{
    CreatePolicyRequest, EffectiveFieldView, EffectivePolicyRef, EffectivePolicyResponse,
    PolicyListResponse, PolicyTargetView, PolicyVersionListResponse, PolicyVersionSummary,
    PolicyView, PublishPolicyRequest, RollbackPolicyRequest, SavePolicyDraftRequest,
    ServiceListResponse, ServiceView, SetPolicyDisabledRequest, UpdateServiceRequest,
};
use xdsd_store::{policy, service};

fn to_target_views(targets: Vec<policy::Target>) -> Vec<PolicyTargetView> {
    targets
        .into_iter()
        .map(|target| PolicyTargetView {
            service_id: target.service_id,
            service_name: target.service_name,
            matched_by: target.matched_by,
        })
        .collect()
}

/// 单条视图：只有一条策略时直接查一次。
async fn view(ctx: &Ctx, record: policy::PolicyRecord) -> PolicyView {
    let targets = policy::targets_of(ctx.db(), &record.id)
        .await
        .unwrap_or_default();
    view_with(record, targets)
}

/// 用已知的展开结果拼视图。
fn view_with(record: policy::PolicyRecord, targets: Vec<policy::Target>) -> PolicyView {
    PolicyView {
        id: record.id,
        namespace_id: record.namespace_id,
        name: record.name,
        draft_source: record.draft_source,
        draft_rev: record.draft_rev,
        value_source: record.value_source,
        priority: record.priority,
        version: record.version,
        published_version: record.published_version,
        published_at: record.published_at,
        disabled_at: record.disabled_at,
        deleted_at: record.deleted_at,
        expires_at: record.expires_at,
        expired: record.expired,
        targets: to_target_views(targets),
        created_at: record.created_at,
        updated_at: record.updated_at,
    }
}

fn store_error(err: policy::Error, action: &str) -> Response {
    let (status, code) = match &err {
        policy::Error::NotFound => (StatusCode::NOT_FOUND, "not_found"),
        policy::Error::NamespaceNotFound => (StatusCode::NOT_FOUND, "namespace_not_found"),
        policy::Error::DuplicateName => (StatusCode::CONFLICT, "duplicate_name"),
        policy::Error::InvalidName => (StatusCode::BAD_REQUEST, "invalid_name"),
        policy::Error::RevConflict => (StatusCode::CONFLICT, "rev_conflict"),
        policy::Error::Invalid(_) => (StatusCode::BAD_REQUEST, "invalid_policy"),
        policy::Error::NotPublished => (StatusCode::BAD_REQUEST, "not_published"),
        policy::Error::NoTarget => (StatusCode::BAD_REQUEST, "no_target"),
        policy::Error::TargetConflict(_) => (StatusCode::CONFLICT, "target_conflict"),
        policy::Error::InvalidExpiry => (StatusCode::BAD_REQUEST, "invalid_expiry"),
        policy::Error::Db(_) => {
            tracing::error!(error = %err, "{action} 失败");
            (StatusCode::INTERNAL_SERVER_ERROR, "store_error")
        }
    };
    error_response(status, code, &err.to_string())
}

/// `GET /api/v1/namespaces/{ns}/policies`：默认不含已软删的。
pub async fn list(State(ctx): State<Ctx>, Path(ns): Path<String>) -> Response {
    match policy::list(ctx.db(), &ns, false).await {
        Ok(records) => {
            let ids: Vec<String> = records.iter().map(|record| record.id.clone()).collect();
            let mut by_policy = policy::targets_of_many(ctx.db(), &ids)
                .await
                .unwrap_or_default();
            let out = records
                .into_iter()
                .map(|record| {
                    let targets = by_policy.remove(&record.id).unwrap_or_default();
                    view_with(record, targets)
                })
                .collect();
            Json(PolicyListResponse { policies: out }).into_response()
        }
        Err(err) => store_error(err, "列出策略"),
    }
}

/// `GET /api/v1/namespaces/{ns}/policies/{id}`
pub async fn get(State(ctx): State<Ctx>, Path((_ns, id)): Path<(String, String)>) -> Response {
    match policy::get(ctx.db(), &id).await {
        Ok(Some(record)) => Json(view(&ctx, record).await).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found", "策略不存在"),
        Err(err) => store_error(err, "读取策略"),
    }
}

/// `POST /api/v1/namespaces/{ns}/policies`：建策略，只落草稿。
pub async fn create(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(ns): Path<String>,
    Json(body): Json<CreatePolicyRequest>,
) -> Response {
    match policy::create(ctx.db(), &actor.audit_meta(), &ns, &body.name, &body.source).await {
        Ok(record) => (StatusCode::CREATED, Json(view(&ctx, record).await)).into_response(),
        Err(err) => store_error(err, "建策略"),
    }
}

/// `PUT /api/v1/namespaces/{ns}/policies/{id}/draft`：保存草稿（不展开、不推送）。
pub async fn save_draft(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((_ns, id)): Path<(String, String)>,
    Json(body): Json<SavePolicyDraftRequest>,
) -> Response {
    match policy::save_draft(ctx.db(), &actor.audit_meta(), &id, body.rev, &body.source).await {
        Ok(record) => Json(view(&ctx, record).await).into_response(),
        Err(err) => store_error(err, "保存策略草稿"),
    }
}

/// `POST /api/v1/namespaces/{ns}/policies/{id}/publish`：发布并展开。
///
/// body 可带 `rev` 声明「我基于哪一版草稿发布」，不匹配返回 409——并发发布时
/// 后到的必须失败，否则审计只留最后一次。
pub async fn publish(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((_ns, id)): Path<(String, String)>,
    body: Option<Json<PublishPolicyRequest>>,
) -> Response {
    let expected = body.as_ref().and_then(|Json(req)| req.rev);
    // 先做一次「显式引用的服务是否都在本空间」的明确校验：
    // 只报「命中 0 个」会让人误以为是匹配写错，实际可能是服务在别的空间
    if let Ok(Some(record)) = policy::get(ctx.db(), &id).await
        && let Ok(parsed) = xdsd_core::policy::parse(&record.draft_source)
        && parsed.r#match.r#type == xdsd_core::policy::MatchType::Explicit
    {
        let mut missing = Vec::new();
        for name in &parsed.r#match.services {
            match service::find(ctx.db(), &record.namespace_id, name).await {
                Ok(None) => missing.push(name.clone()),
                Ok(Some(_)) => {}
                Err(err) => {
                    tracing::error!(error = %err, "校验服务存在性失败");
                    return error_response(
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "store_error",
                        format!("校验服务失败：{err}"),
                    );
                }
            }
        }
        if !missing.is_empty() {
            return error_response(
                StatusCode::BAD_REQUEST,
                "unknown_service",
                &format!(
                    "这些服务不在本空间（策略只能匹配同空间服务）：{}",
                    missing.join(", ")
                ),
            );
        }
    }
    match policy::publish(ctx.db(), &actor.audit_meta(), &id, expected).await {
        Ok(record) => {
            ctx.admin_changed();
            ctx.webhooks()
                .notify(
                    &record.namespace_id,
                    xdsd_core::webhook::EventKind::PolicyPublished,
                    Some(&record.name),
                    serde_json::json!({"action": "publish"}),
                )
                .await;
            Json(view(&ctx, record).await).into_response()
        }
        Err(err) => store_error(err, "发布策略"),
    }
}

/// `POST /api/v1/namespaces/{ns}/policies/{id}/rollback`：重新展开并生成新版本号。
pub async fn rollback(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((_ns, id)): Path<(String, String)>,
    Json(body): Json<RollbackPolicyRequest>,
) -> Response {
    match policy::rollback(ctx.db(), &actor.audit_meta(), &id, body.version).await {
        Ok(record) => {
            ctx.admin_changed();
            ctx.webhooks()
                .notify(
                    &record.namespace_id,
                    xdsd_core::webhook::EventKind::PolicyPublished,
                    Some(&record.name),
                    serde_json::json!({"action": "rollback"}),
                )
                .await;
            Json(view(&ctx, record).await).into_response()
        }
        Err(err) => store_error(err, "回滚策略"),
    }
}

/// `POST /api/v1/namespaces/{ns}/policies/{id}/disable`：禁用 / 启用。
pub async fn set_disabled(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((_ns, id)): Path<(String, String)>,
    Json(body): Json<SetPolicyDisabledRequest>,
) -> Response {
    match policy::set_disabled(ctx.db(), &actor.audit_meta(), &id, body.disabled).await {
        Ok(record) => {
            ctx.admin_changed();
            ctx.webhooks()
                .notify(
                    &record.namespace_id,
                    xdsd_core::webhook::EventKind::PolicyPublished,
                    Some(&record.name),
                    serde_json::json!({"action": if body.disabled { "disable" } else { "enable" }}),
                )
                .await;
            Json(view(&ctx, record).await).into_response()
        }
        Err(err) => store_error(err, "设置策略禁用状态"),
    }
}

/// `DELETE /api/v1/namespaces/{ns}/policies/{id}`：软删，版本历史保留。
pub async fn delete(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((_ns, id)): Path<(String, String)>,
) -> Response {
    match policy::delete(ctx.db(), &actor.audit_meta(), &id).await {
        Ok(record) => {
            ctx.admin_changed();
            ctx.webhooks()
                .notify(
                    &record.namespace_id,
                    xdsd_core::webhook::EventKind::PolicyPublished,
                    Some(&record.name),
                    serde_json::json!({ "action": "delete" }),
                )
                .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(err) => store_error(err, "删除策略"),
    }
}

/// `GET /api/v1/namespaces/{ns}/policies/{id}/versions`：变更历史，新版本在前。
pub async fn list_versions(
    State(ctx): State<Ctx>,
    Path((_ns, id)): Path<(String, String)>,
) -> Response {
    match policy::list_versions(ctx.db(), &id).await {
        Ok(versions) => Json(PolicyVersionListResponse {
            versions: versions
                .into_iter()
                .map(|record| PolicyVersionSummary {
                    version: record.version,
                    change_kind: record.change_kind,
                    priority: record.priority,
                    targets: serde_json::from_str(&record.targets)
                        .unwrap_or_else(|_| serde_json::json!([])),
                    rolled_back_from: record.rolled_back_from,
                    created_at: record.created_at,
                    source: record.source,
                })
                .collect(),
        })
        .into_response(),
        Err(err) => store_error(err, "列出策略版本"),
    }
}

/// `GET /api/v1/namespaces/{ns}/services`：空间内的服务清单（策略目标的来源）。
pub async fn list_services(State(ctx): State<Ctx>, Path(ns): Path<String>) -> Response {
    match service::list(ctx.db(), &ns).await {
        Ok(records) => Json(ServiceListResponse {
            services: records.iter().map(service_view).collect(),
        })
        .into_response(),
        Err(err) => {
            tracing::error!(error = %err, "列出服务失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                "列出服务失败",
            )
        }
    }
}

/// `GET /api/v1/namespaces/{ns}/services/{service_id}/effective`：生效回显。
///
/// 逐字段回答「现在这个值是多少、来自哪条策略的哪一版、被谁覆盖了」——这是排障
/// 时第一个要问的问题。没有它，线上行为不对只能翻库猜。
pub async fn effective(
    State(ctx): State<Ctx>,
    Path((ns, service_id)): Path<(String, String)>,
) -> Response {
    let service = match service::get(ctx.db(), &service_id).await {
        Ok(Some(record)) if record.namespace_id == ns => record,
        Ok(_) => {
            return error_response(StatusCode::NOT_FOUND, "not_found", "服务不存在");
        }
        Err(err) => {
            tracing::error!(error = %err, "读取服务失败");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                "读取服务失败",
            );
        }
    };
    match policy::effective(ctx.db(), &ns, &service_id).await {
        Ok(result) => {
            Json(EffectivePolicyResponse {
                service_id: service.id,
                service_name: service.name,
                // 命中的全部策略，按生效顺序排列——回显里能看到「谁在这条链上」
                policies: result
                    .policies
                    .into_iter()
                    .map(|record| EffectivePolicyRef {
                        policy_id: record.id,
                        name: record.name,
                        version: record.published_version,
                        priority: record.priority.unwrap_or_default(),
                    })
                    .collect(),
                fields: result
                    .fields
                    .into_iter()
                    .map(|field| EffectiveFieldView {
                        field: field.field,
                        value: field.value,
                        policy_id: field.policy_id,
                        policy_name: field.policy_name,
                        version: field.version,
                        priority: field.priority,
                        shadowed_by: field.shadowed_by,
                    })
                    .collect(),
            })
            .into_response()
        }
        Err(err) => store_error(err, "计算生效策略"),
    }
}

/// `DELETE /api/v1/namespaces/{ns}/policies/{id}/draft`：丢弃草稿，恢复成发布态。
///
/// 不写审计——草稿删除不是治理动作。
pub async fn discard_draft(
    State(ctx): State<Ctx>,
    Path((_ns, id)): Path<(String, String)>,
) -> Response {
    match policy::discard_draft(ctx.db(), &id).await {
        Ok(record) => Json(view(&ctx, record).await).into_response(),
        Err(err) => store_error(err, "丢弃策略草稿"),
    }
}

/// `PUT /api/v1/namespaces/{ns}/services/{id}`：改标签或描述。
pub async fn update_service(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((ns, id)): Path<(String, String)>,
    Json(body): Json<UpdateServiceRequest>,
) -> Response {
    let tags = body.tags.as_ref().map(|value| value.to_string());
    // `None` = 不改；`Some(text)` = 改成 text
    let description = body.description.as_ref().map(|text| Some(text.as_str()));
    match service::update(
        ctx.db(),
        &actor.audit_meta(),
        &id,
        tags.as_deref(),
        description,
    )
    .await
    {
        Ok(record) => {
            reparse(&ctx, &ns).await;
            ctx.admin_changed();
            Json(service_view(&record)).into_response()
        }
        Err(err) => service_error(err, "更新服务"),
    }
}

/// `DELETE /api/v1/namespaces/{ns}/services/{id}`
pub async fn delete_service(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((ns, id)): Path<(String, String)>,
) -> Response {
    match service::delete(ctx.db(), &actor.audit_meta(), &id).await {
        Ok(_) => {
            reparse(&ctx, &ns).await;
            ctx.admin_changed();
            StatusCode::NO_CONTENT.into_response()
        }
        Err(err) => service_error(err, "删除服务"),
    }
}

/// 服务目录变了就重算该空间的策略展开。失败只告警——服务本身已经改成功了，
/// 不该因为它连累主操作。
async fn reparse(ctx: &Ctx, namespace_id: &str) {
    match policy::reparse_namespace(ctx.db(), namespace_id).await {
        Ok(count) if count > 0 => {
            tracing::info!(namespace = %namespace_id, policies = count, "服务目录变化，已重算策略展开");
        }
        Ok(_) => {}
        Err(err) => {
            tracing::warn!(error = %err, namespace = %namespace_id, "重算策略展开失败");
        }
    }
}

fn service_view(record: &xdsd_store::service::ServiceRecord) -> ServiceView {
    ServiceView {
        id: record.id.clone(),
        namespace_id: record.namespace_id.clone(),
        name: record.name.clone(),
        // 库里是 JSON 文本；解析失败按空标签处理，不让一条脏数据把整页打空
        tags: serde_json::from_str::<serde_json::Value>(&record.tags)
            .unwrap_or_else(|_| serde_json::json!({})),
        description: record.description.clone(),
        created_at: record.created_at.clone(),
        updated_at: record.updated_at.clone(),
    }
}

fn service_error(err: service::Error, action: &str) -> Response {
    let (status, code) = match &err {
        service::Error::NotFound => (StatusCode::NOT_FOUND, "not_found"),
        service::Error::NamespaceNotFound => (StatusCode::NOT_FOUND, "namespace_not_found"),
        service::Error::InvalidName => (StatusCode::BAD_REQUEST, "invalid_name"),
        service::Error::Duplicate => (StatusCode::CONFLICT, "duplicate"),
        service::Error::InvalidTags(_) => (StatusCode::BAD_REQUEST, "invalid_tags"),
        service::Error::Db(_) => {
            tracing::error!(error = %err, "{action} 失败");
            (StatusCode::INTERNAL_SERVER_ERROR, "store_error")
        }
    };
    error_response(status, code, &err.to_string())
}
