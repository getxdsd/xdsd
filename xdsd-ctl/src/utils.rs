//! 通用工具

/// 监听地址（各面都绑 `0.0.0.0`）。
pub fn bind_addr(port: u16) -> std::net::SocketAddr {
    std::net::SocketAddr::from(([0, 0, 0, 0], port))
}

/// 隐去连接串里的密码，保留 user / host / port / path，便于排查。
///
/// 解析不出 `scheme://` 结构时返回 `<unparsable>`，**不返回原文**，避免把
/// 形如裸密码的字符串直接打到日志里。
pub fn redact_url(raw: &str) -> String {
    let Some((scheme, rest)) = raw.split_once("://") else {
        return "<unparsable>".to_string();
    };
    let (authority, tail) = match rest.split_once('/') {
        Some((authority, tail)) => (authority, Some(tail)),
        None => (rest, None),
    };
    let authority = match authority.rsplit_once('@') {
        Some((credentials, host)) => {
            let user = credentials.split(':').next().unwrap_or(credentials);
            format!("{user}:***@{host}")
        }
        None => authority.to_string(),
    };
    match tail {
        Some(tail) => format!("{scheme}://{authority}/{tail}"),
        None => format!("{scheme}://{authority}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hides_password() {
        assert_eq!(
            redact_url("postgres://xdsd:s3cret@127.0.0.1:5432/xdsd"),
            "postgres://xdsd:***@127.0.0.1:5432/xdsd"
        );
    }

    #[test]
    fn keeps_url_without_credentials() {
        assert_eq!(
            redact_url("postgres://127.0.0.1:5432/xdsd"),
            "postgres://127.0.0.1:5432/xdsd"
        );
    }

    #[test]
    fn masks_user_when_password_absent() {
        assert_eq!(
            redact_url("postgres://xdsd@127.0.0.1/xdsd"),
            "postgres://xdsd:***@127.0.0.1/xdsd"
        );
    }

    #[test]
    fn query_string_survives() {
        assert_eq!(
            redact_url("postgres://u:p@h:5432/db?sslmode=require"),
            "postgres://u:***@h:5432/db?sslmode=require"
        );
    }

    #[test]
    fn rejects_garbage_without_leaking_it() {
        assert_eq!(redact_url("not-a-url-with-secret"), "<unparsable>");
    }
}
