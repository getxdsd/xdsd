//! 标识字符集：服务名、配置 key、实例标签共用同一套规则。
//!
//! 天然不含 `/`、`:`、`@`，所以可以直接当资源名片段、URL 路径段与 Redis key 段。

/// 标识长度上限。
pub const IDENT_MAX_LEN: usize = 64;

/// 是否合法：非空、不超长、只含 `[A-Za-z0-9._-]`。
pub fn valid(s: &str) -> bool {
    !s.is_empty()
        && s.len() <= IDENT_MAX_LEN
        && s.chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn enforces_charset_and_length() {
        for ok in ["A", "app.yaml", "svc-a_1"] {
            assert!(valid(ok), "{ok} 应合法");
        }
        for bad in ["", "a/b", "a:b", "a b", "a@b"] {
            assert!(!valid(bad), "{bad} 应被拒");
        }
        assert!(valid(&"a".repeat(IDENT_MAX_LEN)));
        assert!(!valid(&"a".repeat(IDENT_MAX_LEN + 1)));
    }
}
