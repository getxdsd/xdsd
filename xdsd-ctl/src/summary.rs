//! 启动摘要：在任何连接与绑定之前打到 stdout，配置出错时也能看到生效值。

use crate::http;
use crate::utils;
use crate::{DATABASE_URL_KEY, REDIS_URL_KEY};

/// 渲染启动摘要。`log_filter` 传入实际生效的过滤串。
pub fn render(
    ui_enabled: bool,
    hosts: &http::HostPolicy,
    database_url: Option<&str>,
    redis_url: Option<&str>,
    log_filter: &str,
) -> String {
    let mut out = format!(
        "==> {} {} starting...\n",
        env!("CARGO_PKG_NAME"),
        env!("CARGO_PKG_VERSION")
    );
    let mut field = |label: &str, value: String| {
        out.push_str(&format!("{label:>22}: {value}\n"));
    };

    field("Version", env!("CARGO_PKG_VERSION").to_string());
    field(
        "Stage",
        if env!("CARGO_PKG_VERSION").starts_with('0') {
            "beta (0.x; breaking changes possible)".to_string()
        } else {
            "stable".to_string()
        },
    );
    field("Database", render_url(database_url, DATABASE_URL_KEY));
    field("Redis", render_url(redis_url, REDIS_URL_KEY));
    field(
        "Allowed hosts",
        if hosts.allowed().is_empty() {
            "none (all requests rejected)".to_string()
        } else {
            hosts.allowed().join(", ")
        },
    );
    field(
        "Web UI",
        if ui_enabled {
            "--ui enabled".to_string()
        } else {
            "disabled".to_string()
        },
    );
    field("Log filter", log_filter.to_string());
    out
}

/// 连接串一律脱敏：密码变 `***`，解析不出来只给占位。
fn render_url(value: Option<&str>, key: &str) -> String {
    match value {
        Some(url) => utils::redact_url(url),
        None => format!("<{key} 未设置>"),
    }
}
