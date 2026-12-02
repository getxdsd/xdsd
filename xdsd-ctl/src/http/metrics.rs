//! 指标面：Prometheus 文本格式暴露，另带探针。

use axum::Router;
use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use prometheus_client::encoding::text::encode;
use tokio::task::JoinHandle;
use tracing::{error, info};

use super::Ctx;
use super::{healthz, not_found, readyz, require_host};

/// 指标的端口。
pub const BIND_PORT: u16 = 9100;

fn router(ctx: Ctx) -> Router {
    Router::new()
        .route("/healthz", get(healthz))
        .route("/readyz", get(readyz))
        .route("/metrics", get(metrics))
        .fallback(not_found)
        .layer(middleware::from_fn_with_state(ctx.clone(), require_host))
        .with_state(ctx)
}

async fn metrics(State(ctx): State<Ctx>) -> Response {
    // 连接池与进程内存是「此刻」的水位：抓取时采样一次就够，放进请求热路径只是多一次系统调用
    if let Some((size, idle, max)) = xdsd_store::pool_stats(ctx.db()) {
        ctx.metrics().set_db_pool(size, idle, max);
    }
    if let Some(bytes) = crate::metrics::sample_rss_bytes() {
        ctx.metrics().set_process_rss(bytes);
    }
    let mut body = String::new();
    if let Err(err) = encode(&mut body, ctx.registry()) {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            format!("指标编码失败: {err}"),
        )
            .into_response();
    }
    ([(header::CONTENT_TYPE, "text/plain; version=0.0.4")], body).into_response()
}

/// 绑定端口并启动服务，返回后台任务句柄。绑定失败直接退出进程。
pub async fn run(ctx: Ctx) -> JoinHandle<std::io::Result<()>> {
    let addr = super::bind_addr(BIND_PORT);
    let listener = match tokio::net::TcpListener::bind(addr).await {
        Ok(listener) => listener,
        Err(err) => {
            error!("指标面绑定 {addr} 失败：{err}");
            std::process::exit(1);
        }
    };

    let router = router(ctx);
    info!(%addr, "指标面已启动");

    tokio::spawn(async move { axum::serve(listener, router).await })
}
