//! xdsd 的纯逻辑层：空间与配置模型、资源生成、ADS 状态机。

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
        assert_eq!(super::name(), "xdsd-core");
        assert_eq!(super::version(), env!("CARGO_PKG_VERSION"));
    }
}
