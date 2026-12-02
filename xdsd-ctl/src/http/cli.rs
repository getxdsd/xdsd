//! CLI 通道授权的管理接口
//!
//! CLI 不是「某个人」，所以它的凭据没有账号、有效期默认 100 年，失效只能靠**吊销**。
//! 这里只暴露列表与两种动作（创建 / 吊销），**不暴露已有授权的明文**——库里只有
//! sha256，明文只在签发那一刻返回一次。
//!
//! 两种来源：
//! - `autoCreated = true`：ctl 托管
//! - `autoCreated = false`：人工创建给某台远程机器用，ctl 不碰，各自独立吊销。
//!

use axum::Json;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::auth::Actor;
use super::{Ctx, audit_meta, error_response};
use xdsd_core::dto::{CliGrantList, CliGrantView, CreateCliGrantRequest, CreateCliGrantResponse};
use xdsd_store::auth;

/// `GET /api/v1/auth/cli`：列出全部有效授权（不含明文）。
pub async fn list(State(ctx): State<Ctx>) -> Response {
    // 「提示是否已确认」是全局一条（`settings` 里的 `cli.acknowledged_at`）
    let acknowledged = xdsd_store::settings::cli_ack_at(ctx.db())
        .await
        .ok()
        .flatten()
        .is_some();

    match auth::list_cli_grants(ctx.db()).await {
        Ok(grants) => Json(CliGrantList {
            grants: grants
                .into_iter()
                .map(|grant| CliGrantView {
                    id: grant.id,
                    auto_created: grant.auto_created,
                    allowed_cidrs: grant.allowed_cidrs,
                    created_at: grant.created_at,
                    last_used_at: grant.last_used_at,
                })
                .collect(),
            acknowledged,
        })
        .into_response(),
        Err(err) => {
            tracing::error!(error = %err, "读 CLI 授权失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "auth_error",
                "读 CLI 授权失败",
            )
        }
    }
}

/// `POST /api/v1/auth/cli`：人工创建一条授权（给某台远程机器用），返回明文。
pub async fn create(State(ctx): State<Ctx>, request: Request) -> Response {
    let actor = request.extensions().get::<Actor>().cloned();
    // 请求体可以为空（不限网段），所以不用 `Json` 提取器折磨调用方
    let body: CreateCliGrantRequest =
        match axum::body::to_bytes(request.into_body(), 64 * 1024).await {
            Ok(bytes) if bytes.is_empty() => CreateCliGrantRequest::default(),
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

    let cidrs = body.allowed_cidrs.unwrap_or_default();
    let meta = audit_meta(actor.as_ref());
    match auth::create_cli_grant(ctx.db(), &meta, &cidrs).await {
        Ok((id, token)) => {
            tracing::info!(
                by = actor.as_ref().map_or("unknown", |actor| actor.email.as_str()),
                client_ip = ?actor.as_ref().and_then(|actor| actor.client_ip),
                %id,
                "已创建人工 CLI 通道授权"
            );
            Json(CreateCliGrantResponse {
                id,
                token: token.expose().to_string(),
                allowed_cidrs: auth::normalize_cidrs(&cidrs).unwrap_or_default(),
            })
            .into_response()
        }
        Err(xdsd_store::auth::Error::Invalid(invalid)) => error_response(
            StatusCode::BAD_REQUEST,
            "invalid_cidr",
            &invalid.to_string(),
        ),
        Err(err) => {
            tracing::error!(error = %err, "创建 CLI 授权失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "auth_error",
                "创建 CLI 授权失败",
            )
        }
    }
}

/// `DELETE /api/v1/auth/cli/{id}`：吊销指定授权（幂等，本来就没有也返回 204）。
pub async fn revoke(State(ctx): State<Ctx>, Path(id): Path<String>, request: Request) -> Response {
    let actor = request.extensions().get::<Actor>().cloned();
    let meta = audit_meta(actor.as_ref());
    match auth::revoke_cli_grant(ctx.db(), &meta, &id).await {
        Ok(revoked) => {
            if revoked {
                tracing::info!(
                    by = actor.as_ref().map_or("unknown", |actor| actor.email.as_str()),
                    client_ip = ?actor.as_ref().and_then(|actor| actor.client_ip),
                    %id,
                    "CLI 通道授权已吊销"
                );
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Err(err) => {
            tracing::error!(error = %err, "吊销 CLI 授权失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "auth_error",
                "吊销 CLI 授权失败",
            )
        }
    }
}

/// `POST /api/v1/auth/cli/ack`：记下「提示已确认」。
///
/// 签发新凭据时这个标记会被清掉，提示随之重新出现。
pub async fn ack(State(ctx): State<Ctx>) -> Response {
    match xdsd_store::settings::set_cli_ack(ctx.db()).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => {
            tracing::error!(error = %err, "记录 CLI 提示确认失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "auth_error",
                "记录确认失败",
            )
        }
    }
}
