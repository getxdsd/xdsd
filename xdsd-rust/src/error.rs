//! SDK 的错误类型。
//!
//! 分两层：[`Error`] 是 SDK 对外暴露的全部失败；[`TokenError`] 只描述令牌
//! 来源的问题（缺环境变量、文件读不到、内容为空），它总是被 [`Error::Token`]
//! 包一层，调用方需要单独处理时再 `match` 出内层。

use std::path::PathBuf;
use std::time::Duration;

use tonic::Status;

/// SDK 操作的失败原因。
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// 建立连接失败（DNS、拒绝连接、握手、TLS 等）。
    #[error("连接控制面失败: {0}")]
    Transport(#[from] tonic::transport::Error),

    /// 控制面地址无法解析成 URI。
    #[error("控制面地址 `{endpoint}` 不合法（需要形如 http://host:port）: {reason}")]
    Endpoint { endpoint: String, reason: String },

    /// 一次 RPC 返回了非 OK 状态。`source` 保留完整 `Status`，调用方可以按
    /// `code()` 区分「不存在」「无权限」「暂时不可用」。
    #[error("{rpc} 调用失败: {source}")]
    Rpc {
        rpc: &'static str,
        #[source]
        source: Status,
    },

    /// RPC 在客户端侧超时。
    #[error("{rpc} 请求超时（{timeout:?}）")]
    Timeout {
        rpc: &'static str,
        timeout: Duration,
    },

    /// 令牌来源有问题。
    #[error(transparent)]
    Token(#[from] TokenError),

    /// 该 key 当前没有生效中的配置。删除也归到这里。
    #[error("配置 `{key}` 不存在")]
    Absent { key: String },

    /// 控制面判定内容不可用（密文解不开、组合成员全缺失等），`reason` 是它给的原因。
    #[error("配置 `{key}` 内容不可用: {reason}")]
    Unusable { key: String, reason: String },

    /// 内容不是合法 YAML，或与调用方给的类型对不上。
    #[error("配置 `{key}` 无法解析为指定类型: {source}")]
    Yaml {
        key: String,
        #[source]
        source: YamlError,
    },

    /// 下发内容不是 UTF-8（协议上是 bytes，按约定必须是 YAML 文本）。
    #[error("配置 `{key}` 的内容不是 UTF-8")]
    NotUtf8 { key: String },
}

impl Error {
    /// 这个错误是否值得重试。
    ///
    /// 认证失败、权限不足、空间不存在、参数不合规都是「再试也一样」，
    /// 网络与存储层的暂时故障才可能自愈。
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::Rpc { source, .. } => !is_fatal(source),
            Self::Transport(_) | Self::Timeout { .. } => true,
            _ => false,
        }
    }
}

/// 该 `Status` 是否表示「换个时间再试也没用」。
///
/// `Unavailable` / `DeadlineExceeded` / `Internal` 这类可能是控制面重启或
/// 存储抖动，属于可自愈；其余状态重试只会得到同一个答案。
pub fn is_fatal(status: &Status) -> bool {
    use tonic::Code;
    matches!(
        status.code(),
        Code::Unauthenticated
            | Code::PermissionDenied
            | Code::NotFound
            | Code::InvalidArgument
            | Code::FailedPrecondition
            | Code::Unimplemented
    )
}

/// 令牌来源的问题。
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum TokenError {
    /// 环境变量与令牌文件都没给。
    #[error("缺少数据面令牌：请设置环境变量 {env}，或用 {env_file} 指向令牌文件")]
    Missing {
        env: &'static str,
        env_file: &'static str,
    },

    /// 读到了但内容为空（空白也算空）。
    #[error("数据面令牌为空")]
    Empty,

    /// 令牌含非 ASCII 或 HTTP 头部非法字符，无法放进 metadata。
    #[error("数据面令牌含非法字符（必须是可打印 ASCII），无法作为 gRPC metadata 发送")]
    Invalid,

    /// 令牌文件读不出来。
    #[error("读取令牌文件 {path} 失败: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// 配置内容解析失败。
///
/// 刻意不把 `serde_yaml_ng` 的错误类型暴露出去：换解析库不该改动公开 API，
/// 这里只保留它给出的可读描述（含行列位置）。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YamlError(pub(crate) String);

impl std::fmt::Display for YamlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for YamlError {}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::Code;

    fn rpc_status(code: Code) -> Error {
        Error::Rpc {
            rpc: "Config.Get",
            source: Status::new(code, "boom"),
        }
    }

    #[test]
    fn auth_and_not_found_are_not_retryable() {
        for code in [
            Code::Unauthenticated,
            Code::PermissionDenied,
            Code::NotFound,
            Code::InvalidArgument,
            Code::FailedPrecondition,
            Code::Unimplemented,
        ] {
            assert!(!rpc_status(code).is_retryable(), "{code:?} 不该重试");
        }
    }

    #[test]
    fn transient_codes_are_retryable() {
        for code in [
            Code::Unavailable,
            Code::DeadlineExceeded,
            Code::Internal,
            Code::Unknown,
            Code::Cancelled,
            Code::ResourceExhausted,
        ] {
            assert!(rpc_status(code).is_retryable(), "{code:?} 应该重试");
        }
    }

    #[test]
    fn local_errors_are_not_retryable() {
        assert!(!Error::Absent { key: "a".into() }.is_retryable());
        assert!(
            !Error::Endpoint {
                endpoint: "x".into(),
                reason: "y".into()
            }
            .is_retryable()
        );
    }

    #[test]
    fn rpc_message_carries_rpc_name_and_status() {
        let text = rpc_status(Code::Unauthenticated).to_string();
        assert!(text.contains("Config.Get"), "{text}");
        assert!(text.contains("boom"), "{text}");
    }

    #[test]
    fn timeout_message_renders_duration() {
        let error = Error::Timeout {
            rpc: "Config.Watch",
            timeout: Duration::from_secs(5),
        };
        assert_eq!(error.to_string(), "Config.Watch 请求超时（5s）");
    }
}
