//! 指标出口：Prometheus 文本格式
//!
//! 免鉴权、只出全局聚合；它随管理端口的网络边界一起暴露，不再另开端口。

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use prometheus_client::encoding::text::encode;

use super::Ctx;

pub async fn metrics(State(ctx): State<Ctx>) -> Response {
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
