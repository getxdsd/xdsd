//! 头像读取：`GET /api/v1/avatar/{name}`。
//!
//! **无需鉴权**：头像是公开资源，人人可见。

use axum::extract::{Path, State};
use axum::http::HeaderMap;
use axum::http::StatusCode;
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, ETAG, IF_NONE_MATCH};
use axum::response::{IntoResponse, Response};

use super::{Ctx, error_response};
use xdsd_store::avatar;

/// 头像的完整路径前缀。**带 `/api/v1`**：客户端拿到的是能直接请求的地址，
/// 「相对路径」只是指不带 scheme+host（放反代后面不用改）。
pub fn path_prefix() -> String {
    format!("{}/avatar", super::server::API_PREFIX)
}

/// 缓存策略：地址里的 id 永不复用（换头像就是新 id），可以按「永不过期」处理。
/// 资源是公开的，所以用 `public`——反代/CDN 与共享缓存都能存，审计页一次列十几张
/// 头像也不必每张都回源。
const CACHE_POLICY: &str = "public, max-age=31536000, immutable";

/// 由元数据拼出可访问路径（相对路径：不绑定 host，放在反代后面也不用改）。
pub fn url_of(meta: &avatar::Meta) -> String {
    format!(
        "{}/{}.{}",
        path_prefix(),
        meta.id,
        extension(&meta.mime_type)
    )
}

/// MIME → 扩展名。只为「另存为」与开发者工具里看得懂；下发时用的仍是库里的
/// `mime_type`，路径里的扩展名不参与判断。
fn extension(mime_type: &str) -> &'static str {
    match mime_type {
        "image/webp" => "webp",
        "image/jpeg" => "jpg",
        _ => "png",
    }
}

/// 从路径段里取出 id：`<uuid>.<ext>`。扩展名不校验内容，但必须存在——两种形态都
/// 放行只会让路径语义变模糊。
///
/// uuid 只做形状校验（36 位、四段短横、全十六进制）：不合规的直接当「没这张图」，
/// 不要把参数原样喂给 `::uuid`，那会变成一条数据库错误（500）。
fn parse_name(name: &str) -> Option<&str> {
    let (id, suffix) = name.split_once('.')?;
    if suffix.is_empty() || !is_uuid(id) {
        return None;
    }
    Some(id)
}

fn is_uuid(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 36
        && bytes.iter().enumerate().all(|(index, byte)| match index {
            8 | 13 | 18 | 23 => *byte == b'-',
            _ => byte.is_ascii_hexdigit(),
        })
}

/// `If-None-Match` 里有没有这个 `ETag`（允许 `W/` 前缀与逗号列表）。
fn matches_etag(header: Option<&str>, etag: &str) -> bool {
    header.is_some_and(|value| {
        value
            .split(',')
            .any(|tag| tag.trim().trim_start_matches("W/") == etag)
    })
}

/// `GET /api/v1/avatar/{name}`：按地址取头像二进制。**公开路由，不鉴权**。
/// `name` 格式为 `<uuid>.<ext>`
pub async fn serve(
    State(ctx): State<Ctx>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Response {
    let Some(id) = parse_name(&name) else {
        return no_avatar();
    };

    // 先只读元数据：强制刷新（带 `If-None-Match`）时能回 304 而不必把 200KB 搬上来
    let meta = match avatar::meta_by_id(ctx.db(), id).await {
        Ok(meta) => meta,
        Err(err) => return store_error(err),
    };
    let Some(meta) = meta else {
        return no_avatar();
    };
    let etag = format!("\"{}\"", meta.id);
    if matches_etag(
        headers.get(IF_NONE_MATCH).and_then(|v| v.to_str().ok()),
        &etag,
    ) {
        return Response::builder()
            .status(StatusCode::NOT_MODIFIED)
            .header(ETAG, etag)
            .header(CACHE_CONTROL, CACHE_POLICY)
            .body(axum::body::Body::empty())
            .unwrap_or_else(|err| {
                tracing::error!(error = %err, "组装 304 响应失败");
                StatusCode::NOT_MODIFIED.into_response()
            });
    }

    let stored = match avatar::get_by_id(ctx.db(), id).await {
        Ok(Some(stored)) => stored,
        Ok(None) => return no_avatar(),
        Err(err) => return store_error(err),
    };
    Response::builder()
        .status(StatusCode::OK)
        .header(CONTENT_TYPE, stored.meta.mime_type)
        .header(ETAG, etag)
        .header(CACHE_CONTROL, CACHE_POLICY)
        .body(stored.data.into())
        .unwrap_or_else(|err| {
            tracing::error!(error = %err, "组装头像响应失败");
            error_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal",
                "组装头像响应失败",
            )
        })
}

/// 没有头像、或者路径指向的是已经被换掉的旧图。两者对外一样：这个地址上没有东西。
fn no_avatar() -> Response {
    error_response(StatusCode::NOT_FOUND, "no_avatar", "没有这张头像")
}

fn store_error(err: avatar::Error) -> Response {
    tracing::error!(error = %err, "读头像失败");
    error_response(
        StatusCode::INTERNAL_SERVER_ERROR,
        "store_error",
        format!("读头像失败：{err}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn meta(id: &str, mime: &str) -> avatar::Meta {
        avatar::Meta {
            id: id.into(),
            mime_type: mime.into(),
            updated_at: "2026-11-25T00:00:00.000000Z".into(),
        }
    }

    #[test]
    fn path_is_id_plus_extension() {
        let id = "01a20e64-f248-7667-a623-80accb39e329";
        let url = url_of(&meta(id, "image/webp"));
        let prefix = path_prefix();
        assert_eq!(url, format!("{prefix}/{id}.webp"));
        assert!(url.starts_with("/api/v1/"), "客户端要能直接请求：{url}");
        assert_eq!(&url[prefix.len() + 1..], format!("{id}.webp"));
        // 三种类型各走一种扩展名，别落到兜底分支
        assert_eq!(
            url_of(&meta(id, "image/jpeg")),
            format!("{prefix}/{id}.jpg")
        );
        assert_eq!(url_of(&meta(id, "image/png")), format!("{prefix}/{id}.png"));
    }

    #[test]
    fn parse_name_rejects_junk() {
        let id = "01a20e64-f248-7667-a623-80accb39e329";
        assert_eq!(parse_name(&format!("{id}.png")), Some(id));
        assert!(parse_name("nope.png").is_none(), "不是 uuid");
        assert!(parse_name(id).is_none(), "缺扩展名");
        assert!(parse_name(&format!("{id}.")).is_none(), "空扩展名");
        assert!(
            parse_name("01a20e64f2487667a62380accb39e3290.png").is_none(),
            "去掉了短横线的不认"
        );
    }

    #[test]
    fn etag_matching_handles_lists_and_weak_tags() {
        let etag = "\"abc\"";
        assert!(matches_etag(Some("\"abc\""), etag));
        assert!(matches_etag(Some("W/\"abc\""), etag));
        assert!(matches_etag(Some("\"x\", \"abc\""), etag));
        assert!(!matches_etag(Some("\"abd\""), etag));
        assert!(!matches_etag(None, etag));
    }
}
