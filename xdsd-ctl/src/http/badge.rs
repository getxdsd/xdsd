//! 服务徽章：`GET /api/badge/{namespace}/{service}/{kind}`。
//!
//! 两个形态，同一个服务：
//! - `available.svg`：这段时间算不算可用（`up` / `degraded` / `down` / `unknown`），
//!   按 `service_daily` 的秒数占比判，默认看 30 天；
//! - `instances.svg`：健康实例占全部实例的比例。
//!
//! 免鉴权、只读、**只暴露聚合状态**——绝不包含端点地址。挂在管理面而不是指标面：
//! 指标通常不对外，把徽章放上去会逼运维在「给别人看状态」和「不暴露指标」之间二选一。
//!
//! 路径用**名字**而不是 id：徽章要被贴进 README，放 UUID 没人愿意用。空间名不能省
//! ——服务名只在空间内唯一，省掉它不同空间的同名服务会撞在一起。
//!
//! 末段是固定的 `available.svg` / `instances.svg`，不是把格式塞进服务名：服务名允许
//! 含点（`[A-Za-z0-9._-]`），`/api/badge/ns/foo.svg` 会有两种读法；固定末段之后
//! `/api/badge/ns/foo.svg/available.svg` 的含义是唯一的。
//!
//! 判定与列表、可用性历史共用 [`xdsd_core::availability`]，这里不另写一份。
//!
//! 拿不到数据时回灰色 `unknown` 而**不是 503**：贴在 README 里的图裂掉比显示
//! 「暂时不知道」更糟。

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;

use super::Ctx;
use xdsd_core::availability::{self, State as Availability};
use xdsd_core::badge::Lang;

/// 默认窗口：最近 30 天。
const DEFAULT_DAYS: i64 = 30;
/// 窗口上限。天表保留 400 天，但一次看太久，档位会被很久以前的事故压住。
const MAX_DAYS: i64 = 30;

/// 缓存时长。与列表 30s 轮询的口径一致。
const CACHE_CONTROL: &str = "max-age=30";

#[derive(Debug, Deserialize)]
pub struct BadgeQuery {
    /// 文案语言：`zh-cn` / `en`，认不出按英文。
    lang: Option<String>,
    /// 窗口天数，1..=30，默认 30。
    days: Option<i64>,
}

/// `GET /api/badge/{namespace}/{service}/{kind}`
pub async fn svg(
    State(ctx): State<Ctx>,
    Path((namespace, service, kind)): Path<(String, String, String)>,
    Query(query): Query<BadgeQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(kind) = Kind::parse(&kind) else {
        return super::error_response(
            StatusCode::NOT_FOUND,
            "not_found",
            "末段应为 available.svg 或 instances.svg",
        );
    };
    let lang = Lang::parse(query.lang.as_deref());

    let (state, value) = match kind {
        Kind::Available => available(&ctx, &namespace, &service, query.days, lang).await,
        Kind::Instances => instances(&ctx, &namespace, &service).await,
    };

    // ETag 只由「画出来的内容」决定，用 now() 拼会永远失效，等于没有缓存
    let etag = format!("\"{}-{value}\"", state.as_str());

    if let Some(given) = headers
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        && given.split(',').any(|part| part.trim() == etag)
    {
        let mut response = StatusCode::NOT_MODIFIED.into_response();
        let head = response.headers_mut();
        head.insert(header::ETAG, etag_value(&etag));
        head.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(CACHE_CONTROL),
        );
        return response;
    }

    let body = xdsd_core::badge::render(&service, &value, state);
    let mut response = body.into_response();
    let head = response.headers_mut();
    head.insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("image/svg+xml"),
    );
    head.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static(CACHE_CONTROL),
    );
    head.insert(header::ETAG, etag_value(&etag));
    response
}

/// 徽章形态。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Available,
    Instances,
}

impl Kind {
    fn parse(raw: &str) -> Option<Self> {
        match raw {
            "available.svg" => Some(Self::Available),
            "instances.svg" => Some(Self::Instances),
            _ => None,
        }
    }
}

/// 窗口可用性：把窗口内每天的两个计数加起来再判档。
///
/// 判的是「秒数占比」，不是「有几天是绿的」——一天里挂两小时和挂两秒不该同权。
async fn available(
    ctx: &Ctx,
    namespace: &str,
    service: &str,
    days: Option<i64>,
    lang: Lang,
) -> (Availability, String) {
    let days = days.unwrap_or(DEFAULT_DAYS).clamp(1, MAX_DAYS);

    let Some(ns) = resolve(ctx, namespace).await else {
        let state = Availability::Unknown;
        return (state, xdsd_core::badge::text(state, lang).to_string());
    };

    // 读不到就当不知道：转成红色会把「查不动库」报成故障
    let totals = window_totals(ctx, &ns.id, service, days).await;
    let state = match totals {
        Some((checked, healthy)) => availability::grade(checked, healthy),
        None => Availability::Unknown,
    };
    (state, xdsd_core::badge::text(state, lang).to_string())
}

/// 窗口内 `(checked_sec, healthy_sec)` 的合计。读不到返回 `None`。
async fn window_totals(
    ctx: &Ctx,
    namespace_id: &str,
    service: &str,
    days: i64,
) -> Option<(i64, i64)> {
    let (from, to) = match xdsd_store::availability::recent_range(ctx.db(), days).await {
        Ok(range) => range,
        Err(err) => {
            tracing::warn!(error = %err, "徽章计算日期区间失败");
            return None;
        }
    };
    // 天表按 service_id 关联：先用名字换 id，服务不存在就是「没有观测」
    let Some(record) = xdsd_store::service::find(ctx.db(), namespace_id, service)
        .await
        .ok()
        .flatten()
    else {
        return None;
    };

    let mut rows = match xdsd_store::availability::window(
        ctx.db(),
        namespace_id,
        std::slice::from_ref(&record.id),
        &from,
        &to,
    )
    .await
    {
        Ok(rows) => rows,
        Err(err) => {
            tracing::warn!(error = %err, "徽章读可用性失败");
            return None;
        }
    };
    let days = rows.remove(&record.id).unwrap_or_default();
    Some((
        days.iter().map(|row| row.checked_sec).sum(),
        days.iter().map(|row| row.healthy_sec).sum(),
    ))
}

/// 实例占比：健康实例 / 全部实例。
///
/// 分母是**注册快照里的实例数**，不是 k8s 期望副本数——控制面不参与调度，
/// 猜一个「应该有几个」只会算出假的百分比。
///
/// 三分类，不是两分类：
/// - 探到健康 → 计入分子；
/// - 探到不健康 → 不计入；
/// - **没填 `health_check_url` → 按健康算**：没有可探的端点不等于它是坏的；
/// - 填了 URL 但还没探出结果 → 不知道，一个都探不出来时整枚徽章退回灰色。
///
/// 这个数只用于展示，不参与 EDS 过滤：数据面的 Envoy 按策略自己探、自己摘，
/// 控制面再判一遍还去改下发，就是两套判定打架。
async fn instances(ctx: &Ctx, namespace: &str, service: &str) -> (Availability, String) {
    let Some(ns) = resolve(ctx, namespace).await else {
        return (Availability::Unknown, "n/a".to_string());
    };
    let Some(registry) = ctx.instance_registry() else {
        return (Availability::Unknown, "n/a".to_string());
    };

    let mut registry = registry.lock().await;
    let snapshot = match registry.snapshot(&ns.id).await {
        Ok(snapshot) => snapshot,
        Err(err) => {
            tracing::warn!(error = %err, "徽章读注册快照失败");
            return (Availability::Unknown, "n/a".to_string());
        }
    };
    let empty = Vec::new();
    let list = snapshot.services.get(service).unwrap_or(&empty);
    let total = list.len();
    if total == 0 {
        // 服务在但一个实例都没有：这是「挂了」，不是「不知道」
        return (Availability::Unknown, "0/0".to_string());
    }

    let probed: Vec<String> = list
        .iter()
        .filter(|item| has_probe(&item.health_check_url))
        .map(|item| item.instance_key.clone())
        .collect();
    let health =
        match xdsd_store::redis::health::read_many(registry.connection(), &ns.id, service, &probed)
            .await
        {
            Ok(health) => health,
            Err(err) => {
                tracing::warn!(error = %err, "徽章读探测结果失败");
                return (Availability::Unknown, "n/a".to_string());
            }
        };

    let mut healthy = 0usize;
    let mut unknown = 0usize;
    for item in list {
        match health.get(&item.instance_key) {
            Some(true) => healthy += 1,
            Some(false) => {}
            None if has_probe(&item.health_check_url) => unknown += 1,
            // 没有可探的端点：不能因为「我没法检查」就说它坏
            None => healthy += 1,
        }
    }

    // 一个结果都没有：不知道，别显示 0/N 那种看着像全挂的数字
    if healthy == 0 && unknown == total {
        return (Availability::Unknown, format!("n/a / {total}"));
    }

    let state = availability::instances(healthy, total);
    (state, format!("{healthy}/{total}"))
}

/// 实例有没有可探的端点。
fn has_probe(url: &Option<String>) -> bool {
    url.as_deref().is_some_and(|url| !url.trim().is_empty())
}

/// 空间名 → 空间。删除中的空间按不存在处理。
async fn resolve(ctx: &Ctx, namespace: &str) -> Option<xdsd_store::namespace::Namespace> {
    match xdsd_store::namespace::resolve(ctx.db(), namespace).await {
        Ok(Some(ns)) if ns.status != xdsd_core::namespace::Status::Deleting => Some(ns),
        Ok(_) => None,
        Err(err) => {
            tracing::warn!(error = %err, "徽章查询空间失败");
            None
        }
    }
}

/// ETag 是引号包起来的 ASCII，构造不会失败；真失败就给一个不会命中的值。
fn etag_value(etag: &str) -> HeaderValue {
    HeaderValue::from_str(etag).unwrap_or_else(|_| HeaderValue::from_static("\"\""))
}
