//! 数据面凭证的管理接口（`/api/v1/namespaces/{ns}/tokens`）。
//!
//! 凭证是代理与 SDK 连 gRPC 端口的凭据，绑定空间。三种动作：签发、列、吊销。
//! **任何响应都不回显已有凭证的明文**——库里只有 sha256，明文只在签发那一刻
//! 返回一次，丢了就重新签发。
//!
//! 权限面用矩阵里的 `token` 对象，只授予管理员：签发一枚令牌等于把该空间的
//! 拓扑读权限交给任意进程。

use axum::Json;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::auth::Actor;
use super::{Ctx, audit_meta, error_response};
use xdsd_core::dto::{
    IssueProxyTokenRequest, IssueProxyTokenResponse, ProxyTokenListResponse, ProxyTokenView,
};
use xdsd_store::proxy_token;

fn view(record: proxy_token::Record) -> ProxyTokenView {
    ProxyTokenView {
        id: record.id,
        name: record.name,
        hint: record.hint,
        created_by: record.created_by,
        created_at: record.created_at,
        last_used_at: record.last_used_at,
        expires_at: record.expires_at,
        revoked_at: record.revoked_at,
    }
}

fn store_error(err: proxy_token::Error, action: &str) -> Response {
    let detail = format!("{action}失败：{err}");
    let (status, code, message) = match err {
        proxy_token::Error::NotFound => (StatusCode::NOT_FOUND, "not_found", "凭证不存在"),
        proxy_token::Error::DuplicateName => (
            StatusCode::CONFLICT,
            "duplicate_name",
            "该空间下已有同名凭证",
        ),
        proxy_token::Error::InvalidName => (
            StatusCode::BAD_REQUEST,
            "invalid_name",
            "凭证名不合法（[A-Za-z0-9._-]{1,64}）",
        ),
        proxy_token::Error::InvalidExpiry => (
            StatusCode::BAD_REQUEST,
            "invalid_expiry",
            "过期时间必须是晚于当前时刻的 RFC3339",
        ),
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

/// `GET /api/v1/namespaces/{ns}/tokens`：列出该空间签发的全部凭证。
pub async fn list(State(ctx): State<Ctx>, Path(ns): Path<String>) -> Response {
    match proxy_token::list(ctx.db(), &ns).await {
        Ok(records) => Json(ProxyTokenListResponse {
            tokens: records.into_iter().map(view).collect(),
        })
        .into_response(),
        Err(err) => store_error(err, "读取凭证列表"),
    }
}

/// `POST /api/v1/namespaces/{ns}/tokens`：签发一枚凭证，明文只在这里返回。
pub async fn issue(State(ctx): State<Ctx>, Path(ns): Path<String>, request: Request) -> Response {
    let actor = request.extensions().get::<Actor>().cloned();
    let body: IssueProxyTokenRequest =
        match axum::body::to_bytes(request.into_body(), 16 * 1024).await {
            Ok(bytes) => match serde_json::from_slice(&bytes) {
                Ok(body) => body,
                Err(err) => {
                    return error_response(
                        StatusCode::BAD_REQUEST,
                        "invalid_body",
                        &format!("请求体不是合法的 JSON：{err}"),
                    );
                }
            },
            Err(err) => {
                return error_response(
                    StatusCode::BAD_REQUEST,
                    "invalid_body",
                    &format!("读取请求体失败：{err}"),
                );
            }
        };

    let meta = audit_meta(actor.as_ref());
    match proxy_token::issue(ctx.db(), &meta, &ns, &body.name, body.expires_at.as_deref()).await {
        Ok(issued) => {
            tracing::info!(
                by = actor.as_ref().map_or("unknown", |actor| actor.email.as_str()),
                namespace = %ns,
                name = %issued.record.name,
                hint = %issued.record.hint,
                "已签发数据面凭证"
            );
            (
                StatusCode::CREATED,
                Json(IssueProxyTokenResponse {
                    id: issued.record.id.clone(),
                    name: issued.record.name.clone(),
                    token: issued.token.expose().to_string(),
                    hint: issued.record.hint.clone(),
                    expires_at: issued.record.expires_at.clone(),
                }),
            )
                .into_response()
        }
        Err(err) => store_error(err, "签发凭证"),
    }
}

/// `DELETE /api/v1/namespaces/{ns}/tokens/{id}`：吊销（幂等，本来就是吊销态也 204）。
pub async fn revoke(
    State(ctx): State<Ctx>,
    Path((ns, id)): Path<(String, String)>,
    request: Request,
) -> Response {
    let actor = request.extensions().get::<Actor>().cloned();
    let meta = audit_meta(actor.as_ref());
    match proxy_token::revoke(ctx.db(), &meta, &ns, &id).await {
        Ok(revoked) => {
            if revoked {
                tracing::info!(
                    by = actor.as_ref().map_or("unknown", |actor| actor.email.as_str()),
                    namespace = %ns,
                    %id,
                    "数据面凭证已吊销"
                );
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Err(err) => store_error(err, "吊销凭证"),
    }
}
