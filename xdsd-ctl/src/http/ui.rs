//! 内嵌的前端静态资源。
//!
//! `xdsd-web/dist` 在**编译期**嵌进二进制：交付是单个可执行文件，运行时不需要额外
//! 的目录或反向代理。代价是改前端必须重编 ctl——`--ui` 本来就是可选项，这个代价
//! 换来的是「拷一个文件就能跑」。
//!
//! 只在 `--ui` 打开时挂载（见 `server::router`）：关掉时二进制里连静态路由都不存在，
//! 访问 `/` 是 404 而不是一个空壳页面。

use axum::body::Body;
use axum::extract::State;
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use rust_embed::RustEmbed;

use super::Ctx;
use super::error_response;

#[derive(RustEmbed)]
#[folder = "../xdsd-web/dist/"]
struct Assets;

/// 兜底：先按路径找文件，找不到就当 SPA 路由交给 `index.html`。
pub async fn serve(State(_ctx): State<Ctx>, uri: Uri) -> Response {
    let path = uri.path().trim_start_matches('/');

    let reserved = path == "api" || path.starts_with("api/") || path.starts_with("badge/");
    if reserved {
        return error_response(StatusCode::NOT_FOUND, "not_found", "路径不存在");
    }

    if !path.is_empty()
        && let Some(file) = Assets::get(path)
    {
        return respond(path, file);
    }

    match Assets::get("index.html") {
        Some(file) => respond("index.html", file),
        // 没构建前端就编了二进制：API 照常可用，只是没有界面
        None => (
            StatusCode::SERVICE_UNAVAILABLE,
            "前端未构建：在 xdsd-web 目录执行 npm run build 后重新编译",
        )
            .into_response(),
    }
}

fn respond(path: &str, file: rust_embed::EmbeddedFile) -> Response {
    // `assets/` 下的文件名带内容哈希，可以长期缓存；`index.html` 必须每次校验，
    // 否则发版后用户拿到旧壳子去请求已经不存在的旧 chunk
    let cache = if path.starts_with("assets/") {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };

    (
        [
            (header::CONTENT_TYPE, mime_of(path)),
            (header::CACHE_CONTROL, cache),
        ],
        Body::from(file.data.into_owned()),
    )
        .into_response()
}

/// 只认前端会产出的那几种，其余按二进制流。
///
/// 不引 `mime_guess`：那张表有几百个条目，这里需要的不到十种，多一个依赖不值。
fn mime_of(path: &str) -> &'static str {
    match path.rsplit_once('.').map(|(_, ext)| ext) {
        Some("html") => "text/html; charset=utf-8",
        Some("js") => "text/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        _ => "application/octet-stream",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mime_by_extension() {
        assert!(mime_of("index.html").starts_with("text/html"));
        assert!(mime_of("assets/app-abc123.js").starts_with("text/javascript"));
        assert_eq!(mime_of("favicon.svg"), "image/svg+xml");
        assert_eq!(mime_of("noext"), "application/octet-stream");
    }
}
