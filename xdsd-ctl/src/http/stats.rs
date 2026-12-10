//! 运行状况：把内存里的指标按「全局 / 某个空间」两个视图给控制台。
//!
//! 与 `/metrics` 是**同一份数据**的两个出口：那边只出全局聚合（不带空间标签，
//! 免得时序数按空间数翻倍），这边可以按空间切片——控制台不需要一套 Prometheus 才能工作。
//!
//! 没有落库，所以别指望看到重启前的数：`uptimeSecs` 就是这个视图的年龄。

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};

use super::Ctx;
use crate::metrics::Metrics;
use xdsd_core::dto::{
    ClientErrorRequest, ErrorStatView, HttpStatView, PushStatView, QualityStatView, StatsView,
};

/// 前端错误的限速：每分钟最多记这么多条。
///
/// 一个坏掉的渲染循环每帧都能抛错，不限速就会把「错误统计」变成「前端有多吵」。
/// 超出的直接丢掉并回 204——对客户端来说上报是尽力而为，不该让它重试。
const CLIENT_EVENTS_PER_MINUTE: u32 = 60;

/// 每分钟的计数窗口：`(第几分钟, 已记条数)`。
static CLIENT_EVENT_WINDOW: std::sync::Mutex<Option<(u64, u32)>> = std::sync::Mutex::new(None);

/// `POST /api/v1/client-events`：收一条前端错误，只留「类别 + 页面」。
pub async fn client_event(Json(body): Json<ClientErrorRequest>) -> Response {
    if !allow_client_event() {
        return StatusCode::NO_CONTENT.into_response();
    }
    // 两个字段都来自浏览器，必须收窄成有限字符集：它们会进指标标签，放任输入
    // 就等于让前端决定指标的基数
    let kind = sanitize(&body.kind, 16, "error");
    let name = sanitize(&body.name, 32, "unknown");
    let route = sanitize(&body.route, 80, "root");
    crate::metrics::record_error("client", format!("{kind}:{name}"), route, None);
    StatusCode::NO_CONTENT.into_response()
}

/// 只保留字母数字与 `._-/{}`，其余替换掉；空结果用兜底值。
fn sanitize(raw: &str, max: usize, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-' | '/' | '{' | '}'))
        .take(max)
        .collect();
    if cleaned.is_empty() {
        fallback.to_string()
    } else {
        cleaned
    }
}

/// 限速窗口：按「自启动以来的分钟数」计数，跨分钟自动重置。
fn allow_client_event() -> bool {
    let minute = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs() / 60)
        .unwrap_or_default();
    let Ok(mut guard) = CLIENT_EVENT_WINDOW.lock() else {
        return false;
    };
    match *guard {
        Some((current, count)) if current == minute => {
            if count >= CLIENT_EVENTS_PER_MINUTE {
                return false;
            }
            *guard = Some((minute, count + 1));
            true
        }
        _ => {
            *guard = Some((minute, 1));
            true
        }
    }
}

/// `GET /api/v1/stats`：全局视图（所有空间 + 无空间归属的错误）。
pub async fn global(State(ctx): State<Ctx>) -> Response {
    build(ctx.metrics().as_ref(), None, ctx.db())
}

/// `GET /api/v1/namespaces/{ns}/stats`：某个空间的私有切片。
///
/// HTTP 计数**不在**这里出现：路由模板里的空间已经被归一成 `{ns}`，硬拆意义不大；
/// 空间页要的是「我这个空间的推送好不好、错没错」。
pub async fn namespace(State(ctx): State<Ctx>, Path(ns): Path<String>) -> Response {
    build(ctx.metrics().as_ref(), Some(&ns), ctx.db())
}

fn build(metrics: &Metrics, namespace: Option<&str>, db: &xdsd_store::Db) -> Response {
    let push = metrics.push_stats(namespace);
    let ads_acks = push.iter().map(|(_, _, stat)| stat.acked).sum();
    let ads_nacks = push.iter().map(|(_, _, stat)| stat.nacked).sum();
    let errors = metrics.error_stats(namespace);
    // 空间视图不给 HTTP 计数：它是全局的，切不出来也没必要假装切了
    let http = if namespace.is_some() {
        Vec::new()
    } else {
        metrics.http_stats()
    };
    let http_requests = http.iter().map(|(_, _, count)| *count).sum();
    let snapshot_count = metrics.snapshot_duration.count();
    let snapshot_avg_ms = if snapshot_count == 0 {
        0.0
    } else {
        metrics.snapshot_duration.sum() / snapshot_count as f64 * 1000.0
    };
    let ack_count = metrics.push_ack_latency.count();
    let push_ack_avg_ms = if ack_count == 0 {
        0.0
    } else {
        metrics.push_ack_latency.sum() / ack_count as f64 * 1000.0
    };
    // 连接池是采样值：概览页请求时直接读，不依赖刚才有没有抓过 /metrics。
    let (db_pool_size, db_pool_idle, db_pool_max) =
        xdsd_store::pool_stats(db).unwrap_or_else(|| {
            (
                metrics.db_pool_size.get().max(0) as u32,
                metrics.db_pool_idle.get().max(0) as u32,
                metrics.db_pool_max.get().max(0) as u32,
            )
        });

    // ADS 流与实例数是进程级的 gauge，没法按空间拆；空间页拿到的是全局值，
    // 前端在空间页不展示这两项即可（这里如实给，不造假数据）
    let metrics_ref = metrics;
    Json(StatsView {
        uptime_secs: metrics_ref.uptime_secs(),
        ads_streams: metrics_ref.ads_streams.get(),
        ws_connections: metrics_ref.ws_connections.get(),
        ads_responses: metrics_ref.ads_responses.get(),
        ads_acks,
        ads_nacks,
        ads_response_bytes: metrics_ref.response_bytes_total.get(),
        instances: metrics_ref.instances.get(),
        http_requests,
        snapshot_refreshed: metrics_ref.snapshot_refreshed.get(),
        snapshot_rejected: metrics_ref.snapshot_rejected.get(),
        snapshot_forced: metrics_ref.snapshot_forced.get(),
        snapshot_read_failed: metrics_ref.snapshot_read_failed.get(),
        snapshot_avg_ms,
        push_suppressed: metrics_ref.push_suppressed.get(),
        push_ack_avg_ms,
        push_paused: metrics_ref.push_paused.get() != 0,
        db_pool_size: i64::from(db_pool_size),
        db_pool_idle: i64::from(db_pool_idle),
        db_pool_max: i64::from(db_pool_max),
        process_rss_bytes: crate::metrics::sample_rss_bytes().unwrap_or(0),
        push: push
            .into_iter()
            .map(|(namespace_id, kind, stat)| PushStatView {
                namespace_id,
                kind: kind.to_string(),
                acked: stat.acked,
                nacked: stat.nacked,
            })
            .collect(),
        http: http
            .into_iter()
            .map(|(route, status, count)| HttpStatView {
                route,
                status,
                count,
            })
            .collect(),
        errors: errors
            .into_iter()
            .map(|(key, stat)| ErrorStatView {
                kind: key.kind.to_string(),
                code: key.code,
                op: key.op,
                namespace_id: key.namespace,
                count: stat.count,
                last_seen_secs: stat.last_seen.elapsed().as_secs(),
            })
            .collect(),
        quality: metrics
            .quality_stats(namespace)
            .into_iter()
            .map(|(namespace_id, kind, count)| QualityStatView {
                namespace_id,
                kind: kind.to_string(),
                count,
            })
            .collect(),
    })
    .into_response()
}

/// 计数的中间件：每个请求 +1，5xx 额外记一条错误。
///
/// 放在 `require_auth` 同一层：路由模板（`MatchedPath`）在那里已经能拿到，
/// 401/403 也算进计数——排查「为什么他一登录就 403」时这些数字才是证据。
pub async fn count_requests(
    State(ctx): State<Ctx>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let route = req
        .extensions()
        .get::<axum::extract::MatchedPath>()
        .map(|path| path.as_str().to_string())
        .unwrap_or_else(|| "unmatched".to_string());
    let started = std::time::Instant::now();
    let mut response = next.run(req).await;
    let status = response.status();
    let metrics = ctx.metrics();
    metrics.observe_request(&route, status.as_u16());
    metrics.observe_request_duration(&route, started.elapsed().as_secs_f64());
    if status.is_server_error() {
        // 5xx 一律记一次：具体原因（DB / Redis / 逻辑）在各自分支里由 `record_error` 补充，
        // 这里兜住「至少知道哪个路由在 500」
        crate::metrics::record_error("http", status.as_u16().to_string(), route, None);
    }
    response
        .headers_mut()
        .insert("x-xdsd-stage", axum::http::HeaderValue::from_static("beta"));
    response
}
