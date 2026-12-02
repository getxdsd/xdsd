//! 数据面令牌的读取与保管。
//!
//! 令牌只从环境变量或文件读，**不从命令行参数读**——argv 对同机任何进程都可见。
//! [`Token`] 的 `Debug` 输出打码，令牌明文不会随日志或 `{:?}` 泄漏。

use std::fmt;
use std::path::Path;

use tonic::metadata::Ascii;
use tonic::metadata::MetadataValue;

use crate::error::TokenError;

/// 直接给出令牌明文的环境变量。
pub const ENV_TOKEN: &str = "XDSD_TOKEN";
/// 指向令牌文件路径的环境变量。
pub const ENV_TOKEN_FILE: &str = "XDSD_TOKEN_FILE";

/// 一枚数据面令牌。
///
/// 构造时去掉首尾空白（文件末尾的换行很常见），其余字节原样保留。
#[derive(Clone, PartialEq, Eq)]
pub struct Token(String);

impl Token {
    /// 用明文构造。空白内容视为「没给」。
    pub fn new(raw: impl Into<String>) -> Result<Self, TokenError> {
        let raw = raw.into();
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(TokenError::Empty);
        }
        Ok(Self(trimmed.to_string()))
    }

    /// 按约定来源读取：`XDSD_TOKEN` 优先，其次 `XDSD_TOKEN_FILE` 指向的文件。
    ///
    /// 变量存在但值为空白时按「没配」处理，继续看文件——编排工具里写
    /// `XDSD_TOKEN=` 占位、实际用文件挂载是常见写法。
    pub fn from_env() -> Result<Self, TokenError> {
        Self::from_parts(
            std::env::var(ENV_TOKEN).ok(),
            std::env::var(ENV_TOKEN_FILE).ok(),
        )
    }

    /// 从文件读取，去掉首尾空白。
    pub fn from_file(path: impl AsRef<Path>) -> Result<Self, TokenError> {
        let path = path.as_ref();
        let raw = std::fs::read_to_string(path).map_err(|source| TokenError::Read {
            path: path.to_path_buf(),
            source,
        })?;
        Self::new(raw)
    }

    /// 供 crate 内部注入 metadata 用。
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }

    /// 转成 gRPC metadata 值。
    ///
    /// gRPC 的 metadata value 只接受可打印 ASCII。这里自己先判一次：底层的
    /// `MetadataValue` 会放行 `0x80`–`0xFF`（HTTP header 允许 obs-text），
    /// 但 gRPC 传输层不接受，发出去只会在对端被拒或静默损坏。
    pub(crate) fn metadata(&self) -> Result<MetadataValue<Ascii>, TokenError> {
        if !self.0.is_ascii() {
            return Err(TokenError::Invalid);
        }
        MetadataValue::try_from(self.0.as_str()).map_err(|_| TokenError::Invalid)
    }

    /// 来源判定的实现，把「读环境变量」这一步单独摘出来便于测试。
    fn from_parts(direct: Option<String>, file: Option<String>) -> Result<Self, TokenError> {
        if let Some(raw) = direct
            && !raw.trim().is_empty()
        {
            return Self::new(raw);
        }
        match file {
            Some(path) if !path.trim().is_empty() => Self::from_file(path.trim()),
            _ => Err(TokenError::Missing {
                env: ENV_TOKEN,
                env_file: ENV_TOKEN_FILE,
            }),
        }
    }
}

impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // 只报长度：足够判断「是不是读错了文件」，又拿不到任何可用字符
        write!(f, "Token(<redacted, {} bytes>)", self.0.len())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::io::Write as _;
    use std::path::PathBuf;

    /// 临时文件名带 pid 与纳秒，避免并行用例互撞。
    fn temp_path(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or_default();
        std::env::temp_dir().join(format!("xdsd-token-{tag}-{}-{nanos}", std::process::id()))
    }

    fn write_temp(tag: &str, content: &str) -> PathBuf {
        let path = temp_path(tag);
        let mut file = std::fs::File::create(&path).expect("建临时文件");
        file.write_all(content.as_bytes()).expect("写临时文件");
        path
    }

    #[test]
    fn new_trims_surrounding_whitespace() {
        let token = Token::new("  abc123\n").expect("非空");
        assert_eq!(token.expose(), "abc123");
    }

    #[test]
    fn empty_content_is_rejected() {
        for raw in ["", "   ", "\n\t"] {
            let error = Token::new(raw).expect_err("空白应被拒");
            assert!(matches!(error, TokenError::Empty), "{error}");
        }
    }

    #[test]
    fn file_is_read_and_trimmed() {
        let path = write_temp("ok", "deadbeef\n");
        let token = Token::from_file(&path).expect("应读到");
        assert_eq!(token.expose(), "deadbeef");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn missing_file_reports_path() {
        let path = temp_path("absent");
        let error = Token::from_file(&path).expect_err("文件不存在");
        match error {
            TokenError::Read { path: got, .. } => assert_eq!(got, path),
            other => panic!("期望 Read 错误，得到 {other}"),
        }
    }

    #[test]
    fn direct_env_wins_over_file() {
        let path = write_temp("priority", "from-file\n");
        let token = Token::from_parts(Some("from-env".into()), Some(path.display().to_string()))
            .expect("应读到");
        assert_eq!(token.expose(), "from-env");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn blank_direct_env_falls_back_to_file() {
        let path = write_temp("fallback", "from-file\n");
        let token = Token::from_parts(Some("   ".into()), Some(path.display().to_string()))
            .expect("应回落到文件");
        assert_eq!(token.expose(), "from-file");
        std::fs::remove_file(path).ok();
    }

    #[test]
    fn nothing_configured_reports_missing() {
        let error = Token::from_parts(None, None).expect_err("都没有");
        assert!(matches!(error, TokenError::Missing { .. }), "{error}");
        let error =
            Token::from_parts(Some(String::new()), Some("  ".into())).expect_err("空白也算没配");
        assert!(matches!(error, TokenError::Missing { .. }), "{error}");
    }

    #[test]
    fn debug_output_is_redacted() {
        let token = Token::new("s3cr3t-value").expect("非空");
        let text = format!("{token:?}");
        assert!(!text.contains("s3cr3t"), "明文泄漏: {text}");
        assert!(text.contains("redacted"), "{text}");
    }

    #[test]
    fn metadata_accepts_ascii_and_rejects_others() {
        let ok = Token::new("abc-DEF_123.~+/=").expect("非空");
        assert!(ok.metadata().is_ok());

        // 非 ASCII：底层 MetadataValue 会放行，必须自己拦住
        let bad = Token::new("令牌").expect("非空");
        let error = bad.metadata().expect_err("非 ASCII 应被拒");
        assert!(matches!(error, TokenError::Invalid), "{error}");

        // 控制字符：两处都会拒
        let control = Token::new("abc\ndef").expect("非空");
        let error = control.metadata().expect_err("换行应被拒");
        assert!(matches!(error, TokenError::Invalid), "{error}");
    }
}
