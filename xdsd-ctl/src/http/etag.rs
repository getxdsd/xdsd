//! 列表接口的弱 ETag：内容没变就别再整份传一遍。
//!
//! 为什么做成中间件而不是写进每个 handler：ETag 该由**响应体本身**决定。逐个 handler 算
//! 等于把同一段逻辑抄几十遍，还必然漏掉后来新加的路由。
//!
//! 生效范围刻意很窄：`GET` + `200` + `application/json`。静态资源与 WebSocket 升级
//! （101）不走这条路，它们有自己的缓存与协议语义；HTML 加 ETag 也没有收益。
//!
//! 用 FNV-1a 而不是 `DefaultHasher`：后者的输出不保证跨进程/跨版本稳定，
//! 而 ETag 要的就是「同一份内容永远同一个值」。

use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::{HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

/// 参与计算的响应体上限。列表响应都很小；超过这个量的是导出类接口，
/// 它们本来就不该被整体缓冲。
const MAX_BODY: usize = 8 * 1024 * 1024;

pub async fn etag(req: Request, next: Next) -> Response {
    let method = req.method().clone();
    let if_none_match = req
        .headers()
        .get(header::IF_NONE_MATCH)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);

    let response = next.run(req).await;
    if method != Method::GET || response.status() != StatusCode::OK {
        return response;
    }
    let is_json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .is_some_and(|value| value.starts_with("application/json"));
    if !is_json {
        return response;
    }

    let (parts, body) = response.into_parts();
    // 读失败（超限）时只能放弃：body 已经被消费掉了，恢复不了
    let Ok(bytes) = to_bytes(body, MAX_BODY).await else {
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "响应体过大，无法计算 ETag",
        )
            .into_response();
    };

    let tag = format!("W/\"{:016x}\"", fnv1a(&bytes));
    let mut out = Response::from_parts(parts, Body::from(bytes));
    let value = HeaderValue::from_str(&tag).expect("十六进制串一定能进 header");
    out.headers_mut().insert(header::ETAG, value);

    if let Some(given) = if_none_match
        && matches_tag(&given, &tag)
    {
        let mut not_modified = Response::new(Body::empty());
        *not_modified.status_mut() = StatusCode::NOT_MODIFIED;
        not_modified
            .headers_mut()
            .insert(header::ETAG, HeaderValue::from_str(&tag).expect("同上"));
        return not_modified;
    }
    out
}

/// `If-None-Match` 可以是逗号分隔的列表，也可能带 `W/` 前缀或 `*`。
fn matches_tag(given: &str, tag: &str) -> bool {
    let normalized = tag.trim_start_matches("W/");
    given
        .split(',')
        .map(str::trim)
        .any(|part| part == "*" || part.trim_start_matches("W/") == normalized)
}

/// FNV-1a 64 位。选它只因为「确定性 + 零依赖」，不是为了抗碰撞——
/// ETag 撞上最多让客户端少收一次更新，不是安全边界。
fn fnv1a(bytes: &[u8]) -> u64 {
    let mut hash = 0xcbf2_9ce4_8422_2325u64;
    for byte in bytes {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::routing::get;
    use tower::ServiceExt;

    fn app() -> Router {
        Router::new()
            .route(
                "/json",
                get(|| async { axum::Json(serde_json::json!({ "a": 1 })) }),
            )
            .route("/text", get(|| async { "hello" }))
            .layer(axum::middleware::from_fn(etag))
    }

    #[tokio::test]
    async fn json_response_carries_weak_etag_and_304() {
        let request = axum::http::Request::builder()
            .uri("/json")
            .body(Body::empty())
            .expect("请求");
        let first = app().oneshot(request).await.expect("第一次");
        assert_eq!(first.status(), StatusCode::OK);
        let tag = first.headers()[header::ETAG]
            .to_str()
            .expect("是 ASCII")
            .to_string();
        assert!(tag.starts_with("W/\""), "应是弱 ETag，实际 {tag}");

        let second = app()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/json")
                    .header(header::IF_NONE_MATCH, &tag)
                    .body(Body::empty())
                    .expect("请求"),
            )
            .await
            .expect("第二次");
        assert_eq!(second.status(), StatusCode::NOT_MODIFIED);
        assert_eq!(
            second.headers()[header::ETAG].to_str().expect("ASCII"),
            tag,
            "304 也要带同一个 ETag"
        );
    }

    /// 同样的内容必须得到同样的 ETag（跨进程稳定，才不会被当成「变了」）。
    #[test]
    fn hash_is_stable_and_content_sensitive() {
        assert_eq!(fnv1a(b"abc"), fnv1a(b"abc"));
        assert_ne!(fnv1a(b"abc"), fnv1a(b"abd"));
        assert_eq!(fnv1a(b""), 0xcbf2_9ce4_8422_2325);
    }

    #[test]
    fn if_none_match_handles_lists_and_weak_prefix() {
        let tag = "W/\"00ff\"";
        assert!(matches_tag("\"00ff\"", tag), "强 ETag 也认可");
        assert!(matches_tag("W/\"00ff\"", tag));
        assert!(matches_tag("\"aaaa\", W/\"00ff\"", tag), "逗号分隔列表");
        assert!(matches_tag("*", tag));
        assert!(!matches_tag("\"ffff\"", tag));
    }

    /// 非 JSON 响应不掺和：文本/静态资源交给各自的缓存策略。
    #[tokio::test]
    async fn plain_text_response_is_untouched() {
        let response = app()
            .oneshot(
                axum::http::Request::builder()
                    .uri("/text")
                    .body(Body::empty())
                    .expect("请求"),
            )
            .await
            .expect("响应");
        assert!(response.headers().get(header::ETAG).is_none());
    }
}
