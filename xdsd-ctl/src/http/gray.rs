//! 灰度冻结：`/api/v1/namespaces/{ns}/gray-freeze`。
//!
//! 冻结是**止损**动作，不是回滚：配置一个字都不改，只是让该空间的 `gray` 暂时不参与
//! 资源生成（等价 `weight = 0`，产物与「没配 gray」逐字节一致）。
//!
//! **自动冻结**由推送回执触发（`xds::push` 的滑动窗口，NACK 占比超阈值）；
//! **解除只能人工**——自动恢复等于让刚被止损的灰度自己复活，而人还没看过一眼。

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};

use super::auth::Actor;
use super::{Ctx, error_response};

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GrayFreezeView {
    pub frozen: bool,
    /// 冻结时刻（RFC3339 UTC，带 `Z`）；未冻结为 `null`
    pub frozen_at: Option<String>,
    pub reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FreezeBody {
    /// 冻结说明；不写就记成「人工冻结」
    #[serde(default)]
    pub reason: Option<String>,
}

/// `GET /api/v1/namespaces/{ns}/gray-freeze`
pub async fn get(State(ctx): State<Ctx>, Path(ns): Path<String>) -> Response {
    match xdsd_store::namespace::gray_freeze(ctx.db(), &ns).await {
        Ok(Some((at, reason))) => Json(GrayFreezeView {
            frozen: true,
            frozen_at: Some(at),
            reason: (!reason.is_empty()).then_some(reason),
        })
        .into_response(),
        Ok(None) => Json(GrayFreezeView {
            frozen: false,
            frozen_at: None,
            reason: None,
        })
        .into_response(),
        Err(err) => store_error(err, "读取灰度冻结状态"),
    }
}

/// `POST /api/v1/namespaces/{ns}/gray-freeze`：人工冻结。体可以不带（等价于不给原因）。
pub async fn freeze(
    State(ctx): State<Ctx>,
    Path(ns): Path<String>,
    axum::Extension(actor): axum::Extension<Actor>,
    body: Option<Json<FreezeBody>>,
) -> Response {
    let reason = body
        .and_then(|Json(body)| body.reason)
        .filter(|reason| !reason.trim().is_empty())
        .unwrap_or_else(|| "人工冻结".to_string());
    match xdsd_store::namespace::set_gray_freeze(
        ctx.db(),
        &actor.audit_meta(),
        &ns,
        Some(reason.as_str()),
    )
    .await
    {
        Ok(changed) => {
            Json(serde_json::json!({ "frozen": true, "changed": changed })).into_response()
        }
        Err(err) => store_error(err, "冻结灰度"),
    }
}

/// `DELETE /api/v1/namespaces/{ns}/gray-freeze`：人工解除。
pub async fn resume(
    State(ctx): State<Ctx>,
    Path(ns): Path<String>,
    axum::Extension(actor): axum::Extension<Actor>,
) -> Response {
    match xdsd_store::namespace::set_gray_freeze(ctx.db(), &actor.audit_meta(), &ns, None).await {
        Ok(changed) => {
            Json(serde_json::json!({ "frozen": false, "changed": changed })).into_response()
        }
        Err(err) => store_error(err, "解除灰度冻结"),
    }
}

fn store_error(error: xdsd_store::namespace::Error, what: &str) -> Response {
    match error {
        xdsd_store::namespace::Error::NotFound => {
            error_response(StatusCode::NOT_FOUND, "not_found", "空间不存在")
        }
        other => {
            tracing::warn!(error = %other, "{what}失败");
            error_response(StatusCode::INTERNAL_SERVER_ERROR, "store_error", what)
        }
    }
}
