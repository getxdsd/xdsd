//! 密文管理的服务端路由（`/api/v1/namespaces/{ns}/secrets`）。
//!
//! **写入即封存**：值的明文只在两个请求体里短暂出现（创建、更新），落库前
//! 加密，之后任何接口都不返回。列表与单条查询只给元数据（key、rev、密钥版本）。
//! 消费侧（SDK 的配置读取）通过 `${{ secrets.<key> }}` 引用拿到解析后的值。
//!
//! 加密密钥在迁移时随机生成、存 `settings` 表（`secrets.master_key`），
//! 每次加解密由 store 层现取，本层不接触密钥材料。

use axum::Json;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::auth::Actor;
use super::{Ctx, error_response};
use xdsd_core::dto::{CreateSecretRequest, SecretListResponse, SecretView, UpdateSecretRequest};
use xdsd_store::secret;

fn view(record: secret::SecretRecord) -> SecretView {
    SecretView {
        id: record.id,
        namespace_id: record.namespace_id,
        key: record.key,
        rev: record.rev,
        key_id: record.key_id,
        created_at: record.created_at,
        updated_at: record.updated_at,
    }
}

fn store_error(err: secret::Error, action: &str) -> Response {
    let detail = format!("{action}失败：{err}");
    let (status, code, message) = match err {
        secret::Error::NotFound => (StatusCode::NOT_FOUND, "not_found", "密文不存在"),
        secret::Error::DuplicateKey => (
            StatusCode::CONFLICT,
            "duplicate_key",
            "该空间下已存在同名密文",
        ),
        secret::Error::InvalidKey => (StatusCode::BAD_REQUEST, "invalid_key", "密文 key 不合法"),
        secret::Error::ValueTooLarge => (
            StatusCode::BAD_REQUEST,
            "value_too_large",
            "密文超过 64KB 上限",
        ),
        secret::Error::RevConflict => (
            StatusCode::CONFLICT,
            "rev_conflict",
            "内容已被其他人修改，请刷新后重试",
        ),
        secret::Error::NamespaceNotFound => {
            (StatusCode::NOT_FOUND, "namespace_not_found", "空间不存在")
        }
        secret::Error::MasterKeyState(msg) => (StatusCode::CONFLICT, "master_key_state", msg),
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

/// `GET /api/v1/namespaces/{ns}/secrets`：按 key 升序列出元数据。
pub async fn list(State(ctx): State<Ctx>, Path(ns): Path<String>) -> Response {
    match secret::list(ctx.db(), &ns).await {
        Ok(records) => Json(SecretListResponse {
            secrets: records.into_iter().map(view).collect(),
        })
        .into_response(),
        Err(err) => store_error(err, "列出密文"),
    }
}

/// `GET /api/v1/namespaces/{ns}/secrets/{id}`：单条元数据。
pub async fn get(State(ctx): State<Ctx>, Path((_ns, id)): Path<(String, String)>) -> Response {
    match secret::get(ctx.db(), &id).await {
        Ok(Some(record)) => Json(view(record)).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found", "密文不存在"),
        Err(err) => store_error(err, "读取密文"),
    }
}

/// `POST /api/v1/namespaces/{ns}/secrets`：建密文，落库前加密。
pub async fn create(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(ns): Path<String>,
    Json(body): Json<CreateSecretRequest>,
) -> Response {
    match secret::create(ctx.db(), &actor.audit_meta(), &ns, &body.key, &body.value).await {
        Ok(record) => {
            // 密文变了，引用它的配置解析结果就变了，订阅者要重读
            ctx.notify_config_changed(&ns, Some(&record.key), "create")
                .await;
            (StatusCode::CREATED, Json(view(record))).into_response()
        }
        Err(err) => store_error(err, "创建密文"),
    }
}

/// `PUT /api/v1/namespaces/{ns}/secrets/{id}`：整体替换值（乐观锁），并用当前
/// 主密钥重新加密。
pub async fn update(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((_ns, id)): Path<(String, String)>,
    Json(body): Json<UpdateSecretRequest>,
) -> Response {
    match secret::update(
        ctx.db(),
        &actor.audit_meta(),
        &id,
        body.rev,
        &body.key,
        body.value.as_deref(),
    )
    .await
    {
        Ok(record) => {
            ctx.notify_config_changed(&record.namespace_id, Some(&record.key), "update")
                .await;
            Json(view(record)).into_response()
        }
        Err(err) => store_error(err, "更新密文"),
    }
}

/// `DELETE /api/v1/namespaces/{ns}/secrets/{id}`。删除后引用它的配置在解析时
/// 按缺失处理（走默认值/空串）。
pub async fn delete(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((ns, id)): Path<(String, String)>,
) -> Response {
    match secret::delete(ctx.db(), &actor.audit_meta(), &id).await {
        Ok(()) => {
            ctx.notify_config_changed(&ns, Some(&id), "delete").await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(err) => store_error(err, "删除密文"),
    }
}
