//! xdsd 的协议定义与生成代码。

/// 本 crate 的名称，用于冒烟验证与日志。
pub fn name() -> &'static str {
    env!("CARGO_PKG_NAME")
}

/// 本 crate 的版本号。
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    #[test]
    fn reports_own_identity() {
        assert_eq!(super::name(), "xdsd-proto");
        assert_eq!(super::version(), env!("CARGO_PKG_VERSION"));
    }
}
