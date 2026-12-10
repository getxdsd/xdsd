//! 推送回执（`GET /api/v1/namespaces/{ns}/push-results`）。
//!
//! 数据面收到下发后回 ACK / NACK，控制面按 `(空间, 版本)` 汇总。排障时第一个问题
//! 就是「上一个版本到底谁没收下、为什么」，这个接口回答它。
//!
//! 两个容易读错的字段，接口层面必须说清：
//! - `nackCount` 是**累计**次数，跨多轮刷新一直在涨；
//! - `nackSummary` 只是**最近一次**刷新的窗口摘要（去重后带次数），不代表历史全貌。
//!
//! 时间过滤用 `since`（RFC3339，含边界），按 `updatedAt` 倒序。分页暂不提供：
//! `push_results` 一个空间最多几百行，全量给比游标更省事——真长大了再加，那是一次
//! 向后兼容的改动（加 `cursor` 参数，旧客户端不传即拿第一页）。

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use super::Ctx;
use super::error_response;
use xdsd_core::dto::{
    NackSummaryView, PushResultListResponse, PushResultView, ServicePushResultListResponse,
    ServicePushResultView,
};

/// 一次最多返回多少行。上限存在的意义是防止「一条 `?limit=999999` 把库拖住」。
const LIMIT_DEFAULT: u64 = 100;
const LIMIT_MAX: u64 = 500;

#[derive(Debug, Deserialize)]
pub struct PushResultQuery {
    /// 时间下界（RFC3339，含边界）。不传 = 不限时间。
    since: Option<String>,
    limit: Option<u64>,
}

/// `GET /api/v1/namespaces/{ns}/push-results`
pub async fn list(
    State(ctx): State<Ctx>,
    Path(ns): Path<String>,
    Query(query): Query<PushResultQuery>,
) -> Response {
    let limit = query.limit.unwrap_or(LIMIT_DEFAULT);
    if limit == 0 || limit > LIMIT_MAX {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_limit",
            format!("limit 取值范围 1..={LIMIT_MAX}"),
        );
    }

    let stored =
        match xdsd_store::push_result::list(ctx.db(), &ns, query.since.as_deref(), limit).await {
            Ok(rows) => rows,
            Err(err) => {
                tracing::error!(error = %err, namespace = %ns, "读推送回执失败");
                return error_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "internal",
                    "读推送回执失败",
                );
            }
        };

    let results = stored
        .into_iter()
        .map(|row| PushResultView {
            version: row.version,
            ack_count: row.ack_count,
            nack_count: row.nack_count,
            nack_summary: summary_of(row.nack_summary),
            updated_at: row.updated_at,
        })
        .collect();

    axum::Json(PushResultListResponse { results }).into_response()
}

/// `GET /api/v1/namespaces/{ns}/services/{id}/push-results`
pub async fn list_service(
    State(ctx): State<Ctx>,
    Path((ns, service_id)): Path<(String, String)>,
    Query(query): Query<PushResultQuery>,
) -> Response {
    let limit = query.limit.unwrap_or(LIMIT_DEFAULT);
    if limit == 0 || limit > LIMIT_MAX {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_limit",
            format!("limit 取值范围 1..={LIMIT_MAX}"),
        );
    }

    let stored = match xdsd_store::push_result::list_service(
        ctx.db(),
        &ns,
        &service_id,
        query.since.as_deref(),
        limit,
    )
    .await
    {
        Ok(rows) => rows,
        Err(err) => {
            tracing::error!(
                error = %err,
                namespace = %ns,
                service = %service_id,
                "读服务推送回执失败"
            );
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "读服务推送回执失败",
            );
        }
    };

    let results = stored
        .into_iter()
        .map(|row| ServicePushResultView {
            service_id: row.service_id,
            version: row.version,
            type_url: row.type_url,
            ack_count: row.ack_count,
            nack_count: row.nack_count,
            nack_summary: summary_of(row.nack_summary),
            updated_at: row.updated_at,
        })
        .collect();

    axum::Json(ServicePushResultListResponse { results }).into_response()
}

/// 把库里存的 JSON 文本解析成结构化摘要。
///
/// 解析失败返回空数组而不是报错：摘要只是「顺手看一眼」的附加信息，它坏了不该让
/// 整个回执列表打不开——计数还在，那是更有用的部分。失败会留一条 warn 日志。
fn summary_of(raw: Option<String>) -> Vec<NackSummaryView> {
    let Some(text) = raw else {
        return Vec::new();
    };
    match serde_json::from_str::<Vec<NackSummaryView>>(&text) {
        Ok(items) => items,
        Err(err) => {
            tracing::warn!(error = %err, "推送回执的摘要不是合法 JSON，按空处理");
            Vec::new()
        }
    }
}
