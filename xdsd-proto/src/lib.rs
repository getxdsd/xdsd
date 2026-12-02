//! xdsd 的协议定义与生成代码。
//!
//! `.proto` 在 `proto/`，生成代码在 `src/generated/` 并直接 include 进来——
//! 构建不依赖它是否重新生成。`build.rs` 在装了 `protoc` 时会把生成结果更新到那里，
//! 没装就跳过，用仓库里已有的副本。

/// 入网注册服务与消息。
pub mod registry {
    pub mod v1 {
        include!("generated/xdsd.registry.v1.rs");
    }
}

/// 业务配置的读取与订阅。
pub mod config {
    pub mod v1 {
        include!("generated/xdsd.config.v1.rs");
    }
}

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
