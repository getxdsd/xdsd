//! xdsd 的存储层：PostgreSQL（配置与审计）+ Redis（注册活性层）。

/// Crate 名称。
pub fn name() -> &'static str {
    env!("CARGO_PKG_NAME")
}

/// Crate 版本。
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    #[test]
    fn reports_own_identity() {
        assert_eq!(super::name(), "xdsd-store");
        assert_eq!(super::version(), env!("CARGO_PKG_VERSION"));
    }
}
