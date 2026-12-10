//! 全局 hook 的管理接口（`/api/v1/webhook-hooks`）。
//!
//! hook 由管理员自由创建：从事件目录（`xdsd_core::webhook::EVENT_DEFS`，
//! 代码清单）里选事件订阅，投递配置以结构化字段进来，后端校验并序列化
//! 成规范 YAML 落库（前端不引 YAML 依赖）。动作：
//! - `GET /webhook-hooks`：hook 列表 + 事件目录（新建 / 编辑表单用）
//! - `POST /webhook-hooks`：创建，secret 只在响应里出现一次
//! - `PUT /webhook-hooks/{id}`：编辑（名称、定义、订阅，可改名）
//! - `DELETE /webhook-hooks/{id}`
//! - `POST /webhook-hooks/{id}/test`：模拟发送——库里已保存的定义 +
//!   事件样例上下文，走真实 curl 路径，不落 outbox、不动
//!   `last_triggered_at`，结果与复制用的完整命令一起返回
//! - `POST /webhook-hooks/{id}/secret`：轮换签名密钥
//!
//! 系统级对象，仅 admin（矩阵对象 `webhook_hook`）。

use axum::Json;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use std::collections::BTreeMap;

use super::auth::Actor;
use super::{Ctx, audit_meta, error_response};
use xdsd_core::dto::{
    CreateWebhookHookRequest, CreateWebhookHookResponse, UpdateWebhookHookRequest,
    WebhookDeliveryListResponse, WebhookDeliveryView, WebhookEventDef, WebhookHookConfigView,
    WebhookHookHeader, WebhookHookListResponse, WebhookHookStateRequest, WebhookHookTestRequest,
    WebhookHookTestResponse, WebhookHookVariable, WebhookHookView,
};
use xdsd_core::webhook::{self, EventKind, HookConfig, Method};
use xdsd_store::webhook as store;

/// 库里的 YAML 原文 → 表单回填用的结构。解析失败不阻塞整个列表——
/// `parse_error` 带回原因，页面提示用户重新保存一次。
fn config_view(definition: &str) -> WebhookHookConfigView {
    match HookConfig::parse(definition, store::DEFAULT_WINDOW_SECS) {
        Ok(config) => WebhookHookConfigView {
            url: config.url,
            method: config.method.as_str().to_owned(),
            headers: config
                .headers
                .into_iter()
                .map(|(name, value)| WebhookHookHeader { name, value })
                .collect(),
            follow_redirects: config.follow_redirects,
            max_redirects: config.max_redirects,
            cooldown_secs: config.cooldown_secs,
            body: config.body,
            parse_error: None,
        },
        Err(err) => WebhookHookConfigView {
            url: String::new(),
            method: "POST".to_owned(),
            headers: Vec::new(),
            follow_redirects: true,
            max_redirects: 3,
            cooldown_secs: None,
            body: None,
            parse_error: Some(err.to_string()),
        },
    }
}

fn view(record: store::Record) -> WebhookHookView {
    WebhookHookView {
        id: record.id.clone(),
        name: record.name,
        events: record.events,
        created_by: record.created_by,
        created_at: record.created_at,
        updated_at: record.updated_at,
        disabled_at: record.disabled_at,
        last_triggered_at: record.last_triggered_at,
        last_delivery: None,
        config: config_view(&record.definition),
        definition: record.definition,
    }
}

/// 投递记录 → 视图。
fn delivery_view(record: &store::DeliveryRecord) -> WebhookDeliveryView {
    WebhookDeliveryView {
        id: record.id.clone(),
        event: record.event.clone(),
        status: record.status.clone(),
        attempts: record.attempts,
        occurrences: record.occurrences,
        http_code: record.http_code,
        last_error: record.last_error.clone(),
        created_at: record.created_at.clone(),
        next_attempt_at: record.next_attempt_at.clone(),
        delivered_at: record.delivered_at.clone(),
    }
}

/// 事件目录 → 页面表单数据。变量说明、默认冷却时间都在这份静态清单里。
fn event_catalog() -> Vec<WebhookEventDef> {
    webhook::EVENT_DEFS
        .iter()
        .map(|def| WebhookEventDef {
            key: def.key.to_owned(),
            name: def.name.to_owned(),
            description: def.description.to_owned(),
            default_cooldown_secs: def.default_cooldown_secs,
            variables: def
                .variables
                .iter()
                .map(|(name, description)| WebhookHookVariable {
                    name: (*name).to_owned(),
                    description: (*description).to_owned(),
                })
                .collect(),
        })
        .collect()
}

/// 表单字段 → 校验过的配置。所有字段级校验（URL 协议、头字符、重定向
/// 上限、冷却上限）都走 `HookConfig::validate`，与投递路径同一套规则。
#[allow(clippy::too_many_arguments)]
fn config_from_fields(
    url: &str,
    method: &str,
    headers: &[WebhookHookHeader],
    follow_redirects: bool,
    max_redirects: u32,
    cooldown_secs: Option<u32>,
    body: Option<&str>,
) -> Result<HookConfig, Response> {
    let method = match method.to_ascii_uppercase().as_str() {
        "GET" => Method::Get,
        "POST" => Method::Post,
        "PUT" => Method::Put,
        other => {
            return Err(error_response(
                StatusCode::BAD_REQUEST,
                "invalid_method",
                format!("不支持的请求方式：{other}（可选 GET / POST / PUT）"),
            ));
        }
    };
    let mut header_map = BTreeMap::new();
    for header in headers {
        let name = header.name.trim();
        if header_map.contains_key(name) {
            return Err(error_response(
                StatusCode::BAD_REQUEST,
                "duplicate_header",
                format!("请求头 {name} 重复"),
            ));
        }
        header_map.insert(name.to_owned(), header.value.clone());
    }
    let body = body.map(str::to_owned).filter(|b| !b.trim().is_empty());
    let config = HookConfig {
        url: url.trim().to_owned(),
        method,
        headers: header_map,
        follow_redirects,
        max_redirects,
        cooldown_secs,
        body,
    };
    config.validate(store::DEFAULT_WINDOW_SECS).map_err(|err| {
        error_response(
            StatusCode::BAD_REQUEST,
            "invalid_definition",
            err.to_string(),
        )
    })?;
    Ok(config)
}

fn store_error(err: store::Error, action: &str) -> Response {
    let (status, code, message): (_, _, String) = match &err {
        store::Error::NotFound => (
            StatusCode::NOT_FOUND,
            "not_found",
            "webhook hook 不存在".into(),
        ),
        store::Error::DuplicateName => (
            StatusCode::CONFLICT,
            "duplicate_name",
            "已有同名 webhook hook".into(),
        ),
        store::Error::InvalidName => (
            StatusCode::BAD_REQUEST,
            "invalid_name",
            "名称不能为空，且不能超过 128 个字符".into(),
        ),
        store::Error::InvalidDefinition(err) => (
            StatusCode::BAD_REQUEST,
            "invalid_definition",
            format!("hook 定义不合法：{err}"),
        ),
        store::Error::InvalidSecret => (
            StatusCode::BAD_REQUEST,
            "invalid_secret",
            "签名密钥至少 16 字节".into(),
        ),
        store::Error::InvalidEvents(err) => (
            StatusCode::BAD_REQUEST,
            "invalid_events",
            format!("订阅的事件类型不合法：{err}"),
        ),
        store::Error::Db(_) => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "store_error",
            format!("{action}失败：{err}"),
        ),
    };
    error_response(status, code, &message)
}

async fn read_body<T: serde::de::DeserializeOwned>(request: Request) -> Result<T, Response> {
    let bytes = match axum::body::to_bytes(request.into_body(), 64 * 1024).await {
        Ok(bytes) => bytes,
        Err(err) => {
            return Err(error_response(
                StatusCode::BAD_REQUEST,
                "invalid_body",
                format!("读取请求体失败：{err}"),
            ));
        }
    };
    serde_json::from_slice(&bytes).map_err(|err| {
        error_response(
            StatusCode::BAD_REQUEST,
            "invalid_body",
            format!("请求体不是合法的 JSON：{err}"),
        )
    })
}

/// 校验事件订阅：必须全部落在事件目录里（store 侧再兜一层），至少一个。
fn checked_events(events: &[String]) -> Result<Vec<String>, Response> {
    if events.is_empty() {
        return Err(error_response(
            StatusCode::BAD_REQUEST,
            "invalid_events",
            "至少订阅一个事件",
        ));
    }
    for (index, event) in events.iter().enumerate() {
        if webhook::event_def(event).is_none() {
            return Err(error_response(
                StatusCode::BAD_REQUEST,
                "invalid_events",
                format!("第 {} 项的事件类型不认识：{event}", index + 1),
            ));
        }
    }
    Ok(events.to_vec())
}

/// `GET /api/v1/webhook-hooks`：hook 列表 + 事件目录 + 每个 hook 最近
/// 一条投递记录（列表页直接显示最近投递状态，不用再逐个查）。
pub async fn list(State(ctx): State<Ctx>) -> Response {
    let records = match store::list(ctx.db()).await {
        Ok(records) => records,
        Err(err) => return store_error(err, "读取 webhook hook 清单"),
    };
    let ids: Vec<String> = records.iter().map(|record| record.id.clone()).collect();
    let last = match store::last_deliveries(ctx.db(), &ids).await {
        Ok(last) => last,
        Err(err) => return store_error(err, "读取最近投递记录"),
    };
    let hooks = records
        .into_iter()
        .map(|record| {
            let mut view = view(record);
            view.last_delivery = last.get(&view.id).map(delivery_view);
            view
        })
        .collect();
    Json(WebhookHookListResponse {
        hooks,
        events: event_catalog(),
    })
    .into_response()
}

/// `POST /api/v1/webhook-hooks`：创建。secret 只在这里返回；创建成功后
/// 才能模拟发送（测试用的是库里保存的定义）。
pub async fn create(State(ctx): State<Ctx>, request: Request) -> Response {
    let actor = request.extensions().get::<Actor>().cloned();
    let body: CreateWebhookHookRequest = match read_body(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let events = match checked_events(&body.events) {
        Ok(events) => events,
        Err(response) => return response,
    };
    let config = match config_from_fields(
        &body.url,
        &body.method,
        &body.headers,
        body.follow_redirects,
        body.max_redirects,
        body.cooldown_secs,
        body.body.as_deref(),
    ) {
        Ok(config) => config,
        Err(response) => return response,
    };
    let definition = serde_yaml_ng::to_string(&config).expect("校验过的配置序列化不会失败");
    let meta = audit_meta(actor.as_ref());
    match store::create(ctx.db(), &meta, &body.name, &definition, None, &events).await {
        Ok(created) => {
            tracing::info!(name = %created.record.name, "已新建全局 webhook hook");
            (
                StatusCode::CREATED,
                Json(CreateWebhookHookResponse {
                    hook: view(created.record),
                    secret: created.secret,
                }),
            )
                .into_response()
        }
        Err(err) => store_error(err, "新建 webhook hook"),
    }
}

/// `PUT /api/v1/webhook-hooks/{id}`：编辑定义与订阅 + 启用开关。
/// 字段级校验失败原样透出（URL、头、重定向次数、冷却越界）。
pub async fn update(State(ctx): State<Ctx>, Path(id): Path<String>, request: Request) -> Response {
    let actor = request.extensions().get::<Actor>().cloned();
    let body: UpdateWebhookHookRequest = match read_body(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let events = match checked_events(&body.events) {
        Ok(events) => events,
        Err(response) => return response,
    };
    let config = match config_from_fields(
        &body.url,
        &body.method,
        &body.headers,
        body.follow_redirects,
        body.max_redirects,
        body.cooldown_secs,
        body.body.as_deref(),
    ) {
        Ok(config) => config,
        Err(response) => return response,
    };
    let definition = serde_yaml_ng::to_string(&config).expect("校验过的配置序列化不会失败");
    let meta = audit_meta(actor.as_ref());
    let db = ctx.db();
    match store::update(db, &meta, &id, Some(body.name.trim()), &definition, &events).await {
        Ok(record) => {
            let record = if body.disabled != (record.disabled_at.is_some()) {
                match store::set_disabled(db, &meta, &id, body.disabled).await {
                    Ok(record) => record,
                    Err(err) => return store_error(err, "切换 webhook hook 状态"),
                }
            } else {
                record
            };
            tracing::info!(hook = %id, disabled = body.disabled, "全局 webhook hook 已更新");
            Json(view(record)).into_response()
        }
        Err(err) => store_error(err, "更新 webhook hook"),
    }
}

/// `POST /api/v1/webhook-hooks/{id}/state`：只切启用开关，**不碰配置**。
/// 列表行的开关走这里——把整个配置回传一遍，配置解析失败时会把已存的
/// 定义抹成空值。
pub async fn set_state(
    State(ctx): State<Ctx>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let actor = request.extensions().get::<Actor>().cloned();
    let body: WebhookHookStateRequest = match read_body(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let meta = audit_meta(actor.as_ref());
    match store::set_disabled(ctx.db(), &meta, &id, body.disabled).await {
        Ok(record) => Json(view(record)).into_response(),
        Err(err) => store_error(err, "切换 webhook hook 状态"),
    }
}

/// `GET /api/v1/webhook-hooks/{id}/deliveries`：某个 hook 的最近投递
/// 记录（页面展开看历史）。
pub async fn deliveries(
    State(ctx): State<Ctx>,
    Path(id): Path<String>,
    axum::extract::Query(query): axum::extract::Query<DeliveryQuery>,
) -> Response {
    let limit = query.limit.unwrap_or(20).clamp(1, 100);
    match store::list_deliveries(ctx.db(), &id, limit).await {
        Ok(records) => Json(WebhookDeliveryListResponse {
            deliveries: records.iter().map(delivery_view).collect(),
        })
        .into_response(),
        Err(err) => store_error(err, "读取投递记录"),
    }
}

/// `POST /api/v1/webhook-hooks/{id}/deliveries/{delivery_id}/retry`：
/// 手动重投一条终态失败的记录（回到队列，尝试次数归零）。
pub async fn retry_delivery(
    State(ctx): State<Ctx>,
    Path((_id, delivery_id)): Path<(String, String)>,
    request: Request,
) -> Response {
    let _ = request;
    match store::retry_delivery(ctx.db(), &delivery_id).await {
        Ok(true) => {
            ctx.webhooks().wake_all().await;
            StatusCode::NO_CONTENT.into_response()
        }
        Ok(false) => error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            "投递记录不存在或不处于失败状态",
        ),
        Err(err) => store_error(err, "重投 webhook 投递"),
    }
}

/// 投递记录查询参数。
#[derive(Debug, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeliveryQuery {
    /// 返回条数上限（1-100）
    limit: Option<u32>,
}

/// `DELETE /api/v1/webhook-hooks/{id}`
pub async fn delete(State(ctx): State<Ctx>, Path(id): Path<String>, request: Request) -> Response {
    let actor = request.extensions().get::<Actor>().cloned();
    let meta = audit_meta(actor.as_ref());
    match store::delete(ctx.db(), &meta, &id).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(err) => store_error(err, "删除 webhook hook"),
    }
}

/// `POST /api/v1/webhook-hooks/{id}/test`：模拟发送。**用库里已保存的
/// 定义**——创建了才能测试；`event` 在 hook 的订阅集合里选一个，用它的
/// 样例上下文走真实 curl 路径。
pub async fn test(State(ctx): State<Ctx>, Path(id): Path<String>, request: Request) -> Response {
    let body: WebhookHookTestRequest = match read_body(request).await {
        Ok(body) => body,
        Err(response) => return response,
    };
    let record = match store::get(ctx.db(), &id).await {
        Ok(record) => record,
        Err(err) => return store_error(err, "读取 webhook hook"),
    };
    if !record.events.is_empty() && !record.events.contains(&body.event) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "event_not_subscribed",
            format!("该 hook 未订阅事件 {}", body.event),
        );
    }
    let Some(kind) = EventKind::parse(&body.event) else {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_events",
            format!("事件类型不认识：{}", body.event),
        );
    };
    match crate::xds::webhook::send_test(ctx.db(), &id, kind).await {
        Ok(result) => Json(WebhookHookTestResponse {
            ok: result.ok,
            error: result.error,
            http_code: result.http_code,
            missing_vars: result.missing_vars,
            command: result.command,
        })
        .into_response(),
        Err(err) => store_error(err, "模拟发送"),
    }
}

/// `POST /api/v1/webhook-hooks/{id}/secret`：轮换签名密钥，新 secret
/// 只在这里返回。
pub async fn rotate_secret(
    State(ctx): State<Ctx>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let actor = request.extensions().get::<Actor>().cloned();
    let meta = audit_meta(actor.as_ref());
    match store::rotate_secret(ctx.db(), &meta, &id).await {
        Ok((_record, secret)) => {
            Json(xdsd_core::dto::RotateWebhookSecretResponse { secret }).into_response()
        }
        Err(err) => store_error(err, "轮换 webhook hook 密钥"),
    }
}
