//! 实例的历史事件（`GET /api/v1/namespaces/{ns}/instances/{key}/events`）。
//!
//! 回答的问题是「这个实例为什么不见了」，而不是「现在谁活着」——后者由 Redis 快照
//! 回答（见 `instances::list`）。所以这里只读归档表，不碰注册表。
//!
//! 默认 50 条、上限 200。一个实例的事件是「重启一次两条」的量级，不给分页：
//! 真需要翻更早的，说明该看的是巡检/审计而不是单实例时间线。

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use super::Ctx;
use super::error_response;
use xdsd_core::availability;
use xdsd_core::dto::{
    AvailabilityDayView, InstanceAvailabilityResponse, InstanceEventListResponse,
    InstanceEventView, InstanceRunView,
};

const LIMIT_DEFAULT: u64 = 50;
const LIMIT_MAX: u64 = 200;

#[derive(Debug, Deserialize)]
pub struct EventQuery {
    limit: Option<u64>,
}

/// `GET /api/v1/namespaces/{ns}/instances/{key}/events`
pub async fn list(
    State(ctx): State<Ctx>,
    Path((ns, key)): Path<(String, String)>,
    Query(query): Query<EventQuery>,
) -> Response {
    let limit = query.limit.unwrap_or(LIMIT_DEFAULT);
    if limit == 0 || limit > LIMIT_MAX {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_limit",
            format!("limit 取值范围 1..={LIMIT_MAX}"),
        );
    }

    let events = match xdsd_store::instance::events(ctx.db(), &ns, &key, limit).await {
        Ok(events) => events,
        Err(err) => {
            tracing::error!(error = %err, namespace = %ns, instance = %key, "读实例事件失败");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "读实例事件失败",
            );
        }
    };

    let events = events
        .into_iter()
        .map(|row| InstanceEventView {
            id: row.id,
            service_id: row.service_id,
            runtime_id: row.runtime_id,
            event_type: row.event_type,
            // 库里的 detail 是我们自己写的 jsonb，理论上一定合法；
            // 坏掉也不能让整条时间线打不开，退化成空对象
            detail: serde_json::from_str(&row.detail).unwrap_or_else(|err| {
                tracing::warn!(error = %err, instance = %key, "事件 detail 不是合法 JSON");
                serde_json::Value::Object(Default::default())
            }),
            created_at: row.created_at,
        })
        .collect();

    axum::Json(InstanceEventListResponse {
        instance_key: key,
        events,
    })
    .into_response()
}

/// `GET /api/v1/namespaces/{ns}/instances/{key}/availability?days=30`
///
/// 按 `instance_key` 聚合、按运行分段：同一个 Pod 重启多次时每次运行是独立一组。
pub async fn availability(
    State(ctx): State<Ctx>,
    Path((ns, key)): Path<(String, String)>,
    Query(query): Query<AvailableQuery>,
) -> Response {
    let days = query.days.unwrap_or(DAYS_DEFAULT);
    if days == 0 || days > DAYS_MAX {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_days",
            format!("days 取值范围 1..={DAYS_MAX}"),
        );
    }

    let (from, to) = match xdsd_store::availability::recent_range(ctx.db(), days).await {
        Ok(range) => range,
        Err(err) => {
            tracing::error!(error = %err, "计算可用性窗口失败");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "计算可用性窗口失败",
            );
        }
    };

    let runs = match xdsd_store::availability::instance_window(ctx.db(), &ns, &key, &from, &to)
        .await
    {
        Ok(runs) => runs,
        Err(err) => {
            tracing::error!(error = %err, namespace = %ns, instance = %key, "查询实例可用性失败");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "查询实例可用性失败",
            );
        }
    };

    let runs = runs
        .into_iter()
        .map(|(instance_id, days_rows)| {
            let checked: i64 = days_rows.iter().map(|row| row.checked_sec).sum();
            let healthy: i64 = days_rows.iter().map(|row| row.healthy_sec).sum();
            let last_day = days_rows
                .last()
                .map(|row| row.day.clone())
                .unwrap_or_default();
            InstanceRunView {
                instance_id,
                last_day,
                checked_sec: checked,
                healthy_sec: healthy,
                uptime: (checked > 0).then(|| healthy as f64 / checked as f64),
                days: days_rows
                    .into_iter()
                    .map(|row| AvailabilityDayView {
                        state: availability::grade(row.checked_sec, row.healthy_sec)
                            .as_str()
                            .to_string(),
                        day: row.day,
                        checked_sec: row.checked_sec,
                        healthy_sec: row.healthy_sec,
                        // 实例级没有峰值维度
                        peak_instances: 0,
                    })
                    .collect(),
            }
        })
        // 新的运行在前：最近一次重启在最上面
        .rev()
        .collect();

    axum::Json(InstanceAvailabilityResponse {
        instance_key: key,
        runs,
    })
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct AvailableQuery {
    days: Option<i64>,
}

const DAYS_DEFAULT: i64 = 30;
const DAYS_MAX: i64 = 365;
