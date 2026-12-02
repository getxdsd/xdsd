//! 系统设置管理接口。

use axum::Json;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::http::header::CACHE_CONTROL;
use axum::response::{IntoResponse, Response};

use super::auth::Actor;
use super::{Ctx, error_response};
use xdsd_core::dto::{PublicSettings, UpdateSettingRequest};
use xdsd_core::settings::SettingsView;
use xdsd_store::settings::{self, PutError};

/// `GET /api/v1/settings`：全部可见的普通设置（定义 + 当前值）+ 分组定义。
///
/// 不做缓存：这是管理面视图，值随时可能被别处改掉，读旧值只会误导。
pub async fn list(State(ctx): State<Ctx>) -> Response {
    match settings::list_common(ctx.db()).await {
        Ok(entries) => (
            [(CACHE_CONTROL, "no-cache")],
            Json(SettingsView {
                settings: entries,
                groups: settings::GROUPS.to_vec(),
            }),
        )
            .into_response(),
        Err(err) => {
            tracing::error!(error = %err, "读设置失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                format!("读设置失败：{err}"),
            )
        }
    }
}

/// `GET /api/v1/settings/public`：`public = true` 的键值。**公开路由，不鉴权**。
///
/// `no-cache` 而不是长缓存：值随管理面改动而变，存副本可以，用之前必须回来问一次。
pub async fn public_values(State(ctx): State<Ctx>) -> Response {
    match settings::public_values(ctx.db()).await {
        Ok(settings) => (
            [(CACHE_CONTROL, "no-cache")],
            Json(PublicSettings { settings }),
        )
            .into_response(),
        Err(err) => {
            tracing::error!(error = %err, "读公开设置失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                format!("读公开设置失败：{err}"),
            )
        }
    }
}

/// `PUT /api/v1/settings/{key}`：按定义校验后写库，回写后的完整项。
pub async fn update(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(key): Path<String>,
    Json(body): Json<UpdateSettingRequest>,
) -> Response {
    match settings::put_common(ctx.db(), &actor.audit_meta(), &key, &body.value).await {
        Ok(Some(entry)) => {
            // 别的浏览器可能正开着同一页：去抖 10s 后统一喊一声，让它们自己重读
            ctx.notify_settings_changed();
            Json(entry).into_response()
        }
        // 不在清单里：绝密项、内部状态键、拼错的名字，对外都是「没有这一项」
        Ok(None) => error_response(StatusCode::NOT_FOUND, "setting_not_found", "没有这个设置项"),
        Err(PutError::NotEditable) => error_response(
            StatusCode::BAD_REQUEST,
            "setting_not_editable",
            "这一项是只读的",
        ),
        Err(PutError::Invalid(invalid)) => error_response(
            StatusCode::BAD_REQUEST,
            "invalid_value",
            invalid.to_string(),
        ),
        // 值形状对但改不了（主密钥解析失败、与当前密钥相同）：同样是「你给的值不行」
        Err(PutError::MasterKey(message)) => {
            error_response(StatusCode::BAD_REQUEST, "invalid_value", message)
        }
        Err(PutError::Db(err)) => {
            tracing::error!(error = %err, "写设置失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "store_error",
                format!("写设置失败：{err}"),
            )
        }
    }
}
