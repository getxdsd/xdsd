//! 配置管理的服务端路由（`/api/v1/namespaces/{ns}/configs`）。

use axum::Json;
use axum::extract::{Extension, Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde_json::json;

use super::auth::Actor;
use super::{Ctx, error_response};
use xdsd_core::dto::{
    ConfigDiffResponse, ConfigListResponse, ConfigVersionListResponse, ConfigVersionSummary,
    ConfigVersionView, ConfigView, CreateConfigRequest, RollbackRequest, RollbackResponse,
    SetWindowRequest, UpdateConfigRequest,
};
use xdsd_store::config;

/// 内容上限（64 KiB）：防大文本塞库，超限在写入前拒绝。
const MAX_SOURCE_BYTES: usize = 64 * 1024;

/// 内容超限的统一响应。
fn too_large() -> Response {
    error_response(
        StatusCode::BAD_REQUEST,
        "source_too_large",
        "内容超过 64KB 上限",
    )
}

/// 把存储记录转成对外视图。
///
/// 业务配置 不用解读内容：存进来时已经校验过语法，读出去没有「无效」这个状态。
fn view(record: config::ConfigRecord) -> ConfigView {
    ConfigView {
        id: record.id,
        namespace_id: record.namespace_id,
        key: record.key,
        source: record.source,
        rev: record.rev,
        published_at: record.published_at,
        pending: record.pending,
        expires_at: record.expires_at,
        expired: record.expired,
        created_at: record.created_at,
        updated_at: record.updated_at,
    }
}

fn store_error(err: config::Error, action: &str) -> Response {
    let detail = format!("{action}失败：{err}");
    let (status, code, message): (StatusCode, &str, String) = match err {
        config::Error::NotFound => (StatusCode::NOT_FOUND, "not_found", "配置不存在".into()),
        config::Error::DuplicateKey => (
            StatusCode::CONFLICT,
            "duplicate_key",
            "该空间下已存在同名配置".into(),
        ),
        config::Error::InvalidKey => (
            StatusCode::BAD_REQUEST,
            "invalid_key",
            "配置 key 不合法".into(),
        ),
        // 内容形态问题都是调用方能改的，不能报成服务端错误
        config::Error::InvalidContent(reason) => {
            (StatusCode::BAD_REQUEST, "invalid_content", reason)
        }
        config::Error::RevConflict => (
            StatusCode::CONFLICT,
            "rev_conflict",
            "草稿已被其他人修改，请刷新后重试".into(),
        ),
        config::Error::InvalidExpiry => (
            StatusCode::BAD_REQUEST,
            "invalid_expiry",
            "过期时间格式不合法，需要 RFC3339".into(),
        ),
        config::Error::NamespaceNotFound => (
            StatusCode::NOT_FOUND,
            "namespace_not_found",
            "空间不存在".into(),
        ),
        other => {
            tracing::error!(error = %other, "{action} 失败");
            (StatusCode::INTERNAL_SERVER_ERROR, "store_error", detail)
        }
    };
    error_response(status, code, &message)
}

/// `GET /api/v1/namespaces/{ns}/configs`：按 key 升序列出。
pub async fn list(State(ctx): State<Ctx>, Path(ns): Path<String>) -> Response {
    let _ = ns;
    match config::list(ctx.db(), &ns).await {
        Ok(records) => Json(ConfigListResponse {
            configs: records.into_iter().map(view).collect(),
        })
        .into_response(),
        Err(err) => store_error(err, "列出配置"),
    }
}

/// `GET /api/v1/namespaces/{ns}/configs/{id}`
pub async fn get(State(ctx): State<Ctx>, Path((_ns, id)): Path<(String, String)>) -> Response {
    match config::get(ctx.db(), &id).await {
        Ok(Some(record)) => Json(view(record)).into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found", "配置不存在"),
        Err(err) => store_error(err, "读取配置"),
    }
}

/// `POST /api/v1/namespaces/{ns}/configs`：建配置，草稿即内容。
pub async fn create(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path(ns): Path<String>,
    Json(body): Json<CreateConfigRequest>,
) -> Response {
    if body.source.len() > MAX_SOURCE_BYTES {
        return too_large();
    }
    // 形态检查（能否解析、是否单根键、根键命名）在 store 里统一做：
    // 那边决定 key，也只该由它给出「哪里不对」
    match config::create(
        ctx.db(),
        &actor.audit_meta(),
        &ns,
        &body.source,
        body.published_at.as_deref(),
        body.expires_at.as_deref(),
    )
    .await
    {
        Ok(record) => {
            ctx.notify_config_changed(&ns, Some(&record.key), "create")
                .await;
            (StatusCode::CREATED, Json(view(record))).into_response()
        }
        Err(err) => store_error(err, "创建配置"),
    }
}

/// `PUT /api/v1/namespaces/{ns}/configs/{id}`：整体替换内容，直接生效（乐观锁）。
pub async fn update(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((ns, id)): Path<(String, String)>,
    Json(body): Json<UpdateConfigRequest>,
) -> Response {
    if body.source.len() > MAX_SOURCE_BYTES {
        return too_large();
    }
    // 形态检查（单根键、文档分隔符、key 命名）在 store 里统一做，
    // 这里只拦「明显超长」，避免把大文本读进解析器
    match config::update(ctx.db(), &actor.audit_meta(), &id, body.rev, &body.source).await {
        Ok(record) => {
            ctx.notify_config_changed(&ns, Some(&record.key), "update")
                .await;
            Json(view(record)).into_response()
        }
        Err(err) => store_error(err, "更新配置"),
    }
}

/// `DELETE /api/v1/namespaces/{ns}/configs/{id}`
pub async fn delete(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((ns, id)): Path<(String, String)>,
) -> Response {
    // 删除前取一次 key：事件体与合并窗口都要用（拿不到不拦删除）
    let subject = match config::get(ctx.db(), &id).await {
        Ok(Some(record)) => Some(record.key),
        _ => None,
    };
    match config::delete(ctx.db(), &actor.audit_meta(), &id).await {
        Ok(()) => {
            ctx.notify_config_changed(&ns, subject.as_deref(), "delete")
                .await;
            StatusCode::NO_CONTENT.into_response()
        }
        Err(err) => store_error(err, "删除配置"),
    }
}

/// `POST /api/v1/namespaces/{ns}/configs/{id}/window`：设置生效窗口。
///
/// `publishedAt` 缺省 = 立即生效；`expiresAt` 缺省/null = 永不过期。
/// 改窗口不动 `rev`——它不是内容修改，不该撞掉别人正在编辑的乐观锁。
pub async fn set_window(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((ns, id)): Path<(String, String)>,
    Json(body): Json<SetWindowRequest>,
) -> Response {
    match config::set_window(
        ctx.db(),
        &actor.audit_meta(),
        &id,
        body.published_at.as_deref(),
        body.expires_at.as_deref(),
    )
    .await
    {
        Ok(record) => {
            ctx.notify_config_changed(&ns, Some(&record.key), "window")
                .await;
            Json(view(record)).into_response()
        }
        Err(err) => store_error(err, "设置生效窗口"),
    }
}

/// `GET /api/v1/namespaces/{ns}/configs/{id}/versions`：版本历史，新版本在前。
pub async fn list_versions(
    State(ctx): State<Ctx>,
    Path((_ns, id)): Path<(String, String)>,
) -> Response {
    match config::list_versions(ctx.db(), &id).await {
        Ok(versions) => Json(ConfigVersionListResponse {
            versions: versions
                .into_iter()
                .map(|record| ConfigVersionSummary {
                    version: record.version,
                    rolled_back_from: record.rolled_back_from,
                    created_at: record.created_at,
                })
                .collect(),
        })
        .into_response(),
        Err(err) => store_error(err, "列出配置版本"),
    }
}

/// `GET /api/v1/namespaces/{ns}/configs/{id}/versions/{version}`：单条版本（含原文）。
pub async fn get_version(
    State(ctx): State<Ctx>,
    Path((_ns, id, version)): Path<(String, String, i64)>,
) -> Response {
    match config::get_version(ctx.db(), &id, version).await {
        Ok(Some(record)) => Json(ConfigVersionView {
            version: record.version,
            rolled_back_from: record.rolled_back_from,
            created_at: record.created_at,
            source: record.source,
        })
        .into_response(),
        Ok(None) => error_response(StatusCode::NOT_FOUND, "not_found", "该版本不存在"),
        Err(err) => store_error(err, "读取配置版本"),
    }
}

/// `GET /api/v1/namespaces/{ns}/configs/{id}/diff`：两份内容的结构化差异。
///
/// 两端都可以是历史版本号；不传（或写 `current`）表示**当前值**——所以两端
/// 都不传时差异恒为空，要对比就从历史版本比到当前。
pub async fn diff(
    State(ctx): State<Ctx>,
    Path((_ns, id)): Path<(String, String)>,
    axum::extract::Query(query): axum::extract::Query<std::collections::HashMap<String, String>>,
) -> Response {
    // 返回 `Option<Option<i64>>`：外层 None = 参数非法（错误响应形状见下），
    // 内层 None = 省略（草稿 / 发布态）。这样闭包不把大块的 `Response` 当 Err 返回。
    let parse_side = |raw: Option<&String>| -> Option<Option<i64>> {
        match raw.map(String::as_str) {
            // 省略或写 `current` = 当前值（业务配置没有草稿/发布两态）
            None | Some("current") => Some(None),
            Some(text) => text.parse::<i64>().ok().map(Some),
        }
    };
    let Some(from_version) = parse_side(query.get("from")) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_version",
            "版本号必须是整数，或省略表示当前值",
        );
    };
    let Some(to_version) = parse_side(query.get("to")) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_version",
            "版本号必须是整数，或省略表示当前值",
        );
    };

    let record = match config::get(ctx.db(), &id).await {
        Ok(Some(record)) => record,
        Ok(None) => return error_response(StatusCode::NOT_FOUND, "not_found", "配置不存在"),
        Err(err) => return store_error(err, "读取配置"),
    };
    let (from_label, from_json) = match from_version {
        Some(version) => match config::get_version(ctx.db(), &id, version).await {
            Ok(Some(record)) => (version.to_string(), record.source),
            Ok(None) => {
                return error_response(StatusCode::NOT_FOUND, "not_found", "该 from 版本不存在");
            }
            Err(err) => return store_error(err, "读取 from 版本"),
        },
        None => ("current".to_string(), record.source.clone()),
    };
    let (to_label, to_json) = match to_version {
        Some(version) => match config::get_version(ctx.db(), &id, version).await {
            Ok(Some(record)) => (version.to_string(), record.source),
            Ok(None) => {
                return error_response(StatusCode::NOT_FOUND, "not_found", "该 to 版本不存在");
            }
            Err(err) => return store_error(err, "读取 to 版本"),
        },
        None => ("current".to_string(), record.source.clone()),
    };

    // 存的是 YAML 原文，比较前先解析成 JSON
    let parse = |text: &str| -> serde_json::Value {
        xdsd_core::yaml::parse_loose(text).unwrap_or(serde_json::Value::Null)
    };
    Json(ConfigDiffResponse {
        from: from_label,
        to: to_label,
        changes: xdsd_core::diff::diff(&parse(&from_json), &parse(&to_json)),
    })
    .into_response()
}

/// `POST /api/v1/namespaces/{ns}/configs/{id}/rollback`：用历史版本内容重新发布。
///
/// 新版本号由这次回滚分配；旧版本行原样保留，不做任何篡改。
pub async fn rollback(
    State(ctx): State<Ctx>,
    Extension(actor): Extension<Actor>,
    Path((ns, id)): Path<(String, String)>,
    Json(body): Json<RollbackRequest>,
) -> Response {
    match config::rollback(ctx.db(), &actor.audit_meta(), &id, body.version).await {
        Ok(record) => {
            ctx.notify_config_changed(&ns, Some(&record.key), "rollback")
                .await;
            let version = match config::list_versions(ctx.db(), &id).await {
                Ok(versions) => versions.first().map(|v| v.version).unwrap_or_default(),
                Err(err) => {
                    tracing::warn!(error = %err, "读版本历史失败，响应里的版本号为 0");
                    i64::default()
                }
            };
            Json(RollbackResponse {
                config: view(record),
                version,
                rolled_back_from: body.version,
            })
            .into_response()
        }
        Err(err) => store_error(err, "回滚配置"),
    }
}

/// 预览：不落库、不改状态，只回答「这段 YAML 能不能解析」。
///
/// 业务 KV 不解读内容，所以只有 `parsable` 一个结论——语法通就能存，
/// 存进去是什么含义由使用者自己决定。
///
/// `POST /api/v1/namespaces/{ns}/configs/preview`
pub async fn preview(Path(_ns): Path<String>, Json(body): Json<CreateConfigRequest>) -> Response {
    let source = if body.source.trim().is_empty() {
        "{}"
    } else {
        &body.source
    };
    match xdsd_core::yaml::parse_loose(source) {
        Ok(_) => Json(json!({ "parsable": true, "errors": [] })).into_response(),
        Err(err) => Json(json!({ "parsable": false, "errors": [err.to_string()] })).into_response(),
    }
}
