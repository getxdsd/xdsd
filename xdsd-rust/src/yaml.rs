//! YAML 反序列化的唯一入口。
//!
//! 解析库只在 `parse` 里出现一次：换库不动上层，也不把第三方错误类型带进
//! 公开 API（对外的只有 [`crate::error::YamlError`]）。

use serde::de::DeserializeOwned;

use crate::error::YamlError;

/// 把配置内容按 YAML 反序列化为 `T`。
///
/// 空内容不会被特判：空文档在 YAML 里是 `null`，与目标类型对不上时由解析器
/// 报错，错误信息带行列位置。
pub(crate) fn parse<T: DeserializeOwned>(input: &str) -> Result<T, YamlError> {
    serde_yaml_ng::from_str(input).map_err(|err| YamlError(err.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct App {
        host: String,
        port: u16,
    }

    #[test]
    fn parses_matching_shape() {
        let app: App = parse("host: 127.0.0.1\nport: 8080\n").expect("应解析");
        assert_eq!(
            app,
            App {
                host: "127.0.0.1".into(),
                port: 8080
            }
        );
    }

    #[test]
    fn reports_position_on_syntax_error() {
        let error = parse::<App>("host: [\n").expect_err("语法错");
        assert!(error.to_string().contains("line"), "{error}");
    }

    #[test]
    fn reports_type_mismatch() {
        let error = parse::<App>("host: 1\nport: not-a-number\n").expect_err("类型不符");
        assert!(!error.to_string().is_empty());
    }

    #[test]
    fn empty_document_does_not_match_a_struct() {
        assert!(parse::<App>("").is_err(), "空文档是 null，对不上结构体");
    }
}
