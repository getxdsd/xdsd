//! 服务可用性查询：列表页那条 uptime 色带的数据源。
//!
//! 一次查完当前页所有服务（`serviceIds` 逗号分隔），**不做 N+1**：列表一翻页就
//! 逐行发请求的话，一个 20 行的页面就是 20 次数据库往返。
//!
//! 窗口上限 365 天，超了直接报错而不是静默截断——前端要是传了 400 天却拿到 365 天的
//! 数字，那个百分比就是错的，比报错难查得多。

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use super::{Ctx, error_response};
use xdsd_core::availability;
use xdsd_core::dto::{AvailabilityDayView, AvailabilityListResponse, AvailabilityView};
use xdsd_store::service;

/// 默认窗口（天）：列表页与既有调用方不传 `days` 时按 30 天返回。
const DEFAULT_DAYS: i64 = 30;
/// 窗口上限（天）：服务详情日历显式请求一年。
const MAX_DAYS: i64 = 365;

#[derive(Debug, Deserialize)]
pub struct AvailabilityQuery {
    /// 逗号分隔的服务 id。缺省 = 该空间全部服务
    #[serde(rename = "serviceIds")]
    service_ids: Option<String>,
    /// 窗口天数：1..=365
    days: Option<i64>,
}

/// `GET /api/v1/namespaces/{ns}/availability?serviceIds=..&days=30`
pub async fn list(
    State(ctx): State<Ctx>,
    Path(ns): Path<String>,
    Query(query): Query<AvailabilityQuery>,
) -> Response {
    let days = query.days.unwrap_or(DEFAULT_DAYS);
    if !(1..=MAX_DAYS).contains(&days) {
        return error_response(
            StatusCode::BAD_REQUEST,
            "invalid_range",
            format!("窗口最多 {MAX_DAYS} 天，且至少 1 天"),
        );
    }

    let wanted: Option<Vec<String>> = query.service_ids.as_deref().map(|raw| {
        raw.split(',')
            .map(str::trim)
            .filter(|id| !id.is_empty())
            .map(str::to_string)
            .collect()
    });

    // 服务清单：一次取全空间，再按 id 过滤。服务数量级是几十到几百，
    // 比逐个 `service::get` 的 N 次往返划算
    let records = match service::list(ctx.db(), &ns).await {
        Ok(records) => records,
        Err(err) => {
            tracing::error!(error = %err, namespace = %ns, "读服务清单失败");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "读服务清单失败",
            );
        }
    };

    let selected: Vec<(String, String)> = records
        .into_iter()
        .filter(|record| {
            wanted
                .as_ref()
                .is_none_or(|ids| ids.iter().any(|id| id == &record.id))
        })
        .map(|record| (record.id, record.name))
        .collect();

    if selected.is_empty() {
        return Json(AvailabilityListResponse {
            services: Vec::new(),
        })
        .into_response();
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

    // 按服务 id 查：天表已经用 id 关联，改名不会断链
    let ids: Vec<String> = selected.iter().map(|(id, _)| id.clone()).collect();
    let rows = match xdsd_store::availability::window(ctx.db(), &ns, &ids, &from, &to).await {
        Ok(rows) => rows,
        Err(err) => {
            tracing::error!(error = %err, namespace = %ns, "查询可用性失败");
            return error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "查询可用性失败",
            );
        }
    };

    let services = selected
        .into_iter()
        .map(|(id, _name)| {
            let days_rows = rows.get(&id).cloned().unwrap_or_default();
            let checked: i64 = days_rows.iter().map(|row| row.checked_sec).sum();
            let healthy: i64 = days_rows.iter().map(|row| row.healthy_sec).sum();
            // 峰值不能求和，只能取窗口内最大
            let peak: i64 = days_rows
                .iter()
                .map(|row| row.peak_instances)
                .max()
                .unwrap_or(0);
            AvailabilityView {
                service_id: id,
                // 分子是**健康**秒数，不是「非 down」秒数：有实例但全不健康的时段
                // 不该算进可用率。没有观测时给 null 而不是 0——`0%` 会被当成「全挂了」
                uptime: (checked > 0).then(|| healthy as f64 / checked as f64),
                grade: availability::grade(checked, healthy).as_str().to_string(),
                checked_sec: checked,
                healthy_sec: healthy,
                peak_instances: peak,
                days: days_rows
                    .into_iter()
                    .map(|row| AvailabilityDayView {
                        state: availability::grade(row.checked_sec, row.healthy_sec)
                            .as_str()
                            .to_string(),
                        day: row.day,
                        checked_sec: row.checked_sec,
                        healthy_sec: row.healthy_sec,
                        peak_instances: row.peak_instances,
                    })
                    .collect(),
            }
        })
        .collect();

    // 历史行定稿后不再变，但「今天」这一行在动，所以只给 15 秒
    let mut response = Json(AvailabilityListResponse { services }).into_response();
    response.headers_mut().insert(
        header::CACHE_CONTROL,
        axum::http::HeaderValue::from_static("max-age=15, stale-while-revalidate=60"),
    );
    response
}
