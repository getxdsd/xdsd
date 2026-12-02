//! 宽松的 YAML → JSON 转换：只判断「能不能解析」，不解读字段。
//!
//! 与 [`crate::policy`] 的严格解析成对：那边按白名单解读字段、报出字段路径与
//! 取值范围；这边只回答「这段 YAML 本身坏没坏」。业务配置（使用者自己决定内容）
//! 用的就是这一层。
//!
//! 唯一会失败的情况是 YAML 语法错——那是「连解析都做不到」，不是内容问题。
//! `!!binary` 这类标记会被 `serde_yaml_ng` 当作普通字符串原样保留，同样不算失败。

/// YAML 解析失败。只有「YAML 本身坏了」这一种原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YamlError(pub String);

impl std::fmt::Display for YamlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for YamlError {}

/// YAML 文本 → JSON 值。**不看字段名、类型、取值**，只看语法。
pub fn parse_loose(input: &str) -> Result<serde_json::Value, YamlError> {
    let doc: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(input).map_err(|e| YamlError(e.to_string()))?;
    serde_json::to_value(&doc).map_err(|e| YamlError(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_arbitrary_mappings() {
        let value = parse_loose("foo: bar\nany: [1, 2]\nnested:\n  a: true").expect("应能解析");
        assert_eq!(value["foo"], serde_json::json!("bar"));
        assert_eq!(value["any"], serde_json::json!([1, 2]));
    }

    #[test]
    fn empty_document_is_null() {
        // 空文档解析成 null——这是 YAML 的语义，不是错误
        assert_eq!(
            parse_loose("").expect("空文档合法"),
            serde_json::Value::Null
        );
    }

    #[test]
    fn syntax_error_is_reported() {
        let err = parse_loose("a: [1,").unwrap_err();
        assert!(!err.0.is_empty(), "应带出 YAML 的错误描述");
    }

    #[test]
    fn binary_tag_is_kept_as_string() {
        // `serde_yaml_ng` 不解析 base64，`!!binary` 原样当字符串——不失败
        let value = parse_loose("a: !!binary |\n  AAEC").expect("应能解析");
        assert_eq!(value["a"], serde_json::json!("AAEC"));
    }
}

/// 一份业务配置的内容检查结果。
///
/// 业务配置要求「内容自带根键」：`source` 必须是一个恰好含一个键的 mapping，
/// 那个键就是这份配置的名字。这样 key 与内容是同一份数据，不会对不上。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContentShape {
    /// 合规：`(根键, 该键对应的值)`
    Ok { key: String },
    /// 空文档（可能只有注释）
    Empty,
    /// 顶层不是 mapping，例如写成了一串列表或一个标量
    NotMapping { found: &'static str },
    /// 根键不是字符串（`1: x`、`true: x` 这类）
    KeyNotString,
    /// 根键不止一个
    MultipleKeys { keys: Vec<String> },
    /// 根键名不合规
    InvalidKey { key: String },
}

/// 根键命名约束，与 `configs.key` 的落库约束一致。
pub fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && key.len() <= 64
        && key
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

/// 检查内容形态：能否解析、是否单根键、根键名是否合规。
///
/// 与 [`parse_loose`] 的分工：那边只回答「YAML 坏没坏」，这边回答「能不能当一份配置用」。
/// 每个失败分支都带具体原因——「格式错误」这种话对写配置的人没有任何帮助。
pub fn check_content(input: &str) -> Result<ContentShape, YamlError> {
    // 多文档要先拦住：`---` 之后的内容会被解析器静默丢弃，用户以为存进去了其实没有
    if has_document_separator(input) {
        return Ok(ContentShape::MultipleKeys {
            keys: vec!["---".to_string()],
        });
    }
    let doc: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(input).map_err(|e| YamlError(e.to_string()))?;
    Ok(match &doc {
        serde_yaml_ng::Value::Null => ContentShape::Empty,
        serde_yaml_ng::Value::Mapping(map) => {
            if map.is_empty() {
                return Ok(ContentShape::Empty);
            }
            let mut keys = Vec::new();
            for (key, _) in map {
                match key {
                    serde_yaml_ng::Value::String(text) => keys.push(text.clone()),
                    _ => return Ok(ContentShape::KeyNotString),
                }
            }
            if keys.len() > 1 {
                return Ok(ContentShape::MultipleKeys { keys });
            }
            let key = keys.remove(0);
            if !valid_key(&key) {
                return Ok(ContentShape::InvalidKey { key });
            }
            ContentShape::Ok { key }
        }
        serde_yaml_ng::Value::Sequence(_) => ContentShape::NotMapping { found: "列表" },
        serde_yaml_ng::Value::Bool(_) => ContentShape::NotMapping { found: "布尔值" },
        serde_yaml_ng::Value::Number(_) => ContentShape::NotMapping { found: "数字" },
        serde_yaml_ng::Value::String(_) => ContentShape::NotMapping { found: "字符串" },
        serde_yaml_ng::Value::Tagged(_) => ContentShape::NotMapping {
            found: "带标签的值",
        },
    })
}

/// 文本里是否出现文档分隔符。
///
/// 只看行首的 `---` / `...`：出现在行中间或引号里的是普通内容（比如
/// `cmd: echo ---`），不该误判。
fn has_document_separator(input: &str) -> bool {
    input.lines().any(|line| {
        let trimmed = line.trim_end();
        trimmed == "---" || trimmed == "..."
    })
}
