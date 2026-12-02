//! 空间 selector：注册准入约束（纯函数，不碰存储）。
//!
//! 语法（逗号分隔、全部子句必须满足）：
//!
//! | 写法 | 含义 |
//! |---|---|
//! | `k` / `k exists` | 标签存在即可 |
//! | `k=v` | 值精确相等；`v*` 是前缀匹配 |
//! | `k in (a, b)` | 值属于集合 |
//! | `k=a\|b` | 同上（沿用旧写法的兼容形式） |
//!
//! 它只回答「这个客户端能不能进来」，**不参与空间归属计算**。空间归属来自令牌
//! 绑定或显式请求；selector 为空 = 不限制。tags 由客户端自报，所以这是防误配置
//! 的护栏，不是鉴权边界。

use std::fmt;

/// 解析失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError {
    pub clause: String,
    pub reason: &'static str,
}

impl fmt::Display for ParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "selector 子句 `{}` 不合法：{}", self.clause, self.reason)
    }
}

impl std::error::Error for ParseError {}

/// 单个子句。
#[derive(Debug, Clone, PartialEq, Eq)]
enum Clause {
    /// 标签存在即可
    Exists(String),
    /// 标签值命中其一（`v` 精确、`v*` 前缀）
    Values { key: String, values: Vec<String> },
}

/// 解析好的 selector。
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Selector {
    raw: String,
    clauses: Vec<Clause>,
}

impl Selector {
    /// 解析表达式；空串 = 不限制（匹配任何标签）。
    pub fn parse(raw: &str) -> Result<Self, ParseError> {
        let mut clauses = Vec::new();
        for clause in split_clauses(raw) {
            clauses.push(parse_clause(&clause)?);
        }
        Ok(Self {
            raw: raw.to_string(),
            clauses,
        })
    }

    /// 原文（审计与回显用）。
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// 标签集是否满足全部子句。`tags` 形如 `["area=hz", "tier=web"]`。
    pub fn matches(&self, tags: &[String]) -> bool {
        self.clauses.iter().all(|clause| match clause {
            Clause::Exists(key) => tag_value(tags, key).is_some(),
            Clause::Values { key, values } => match tag_value(tags, key) {
                Some(actual) => values.iter().any(|pattern| value_matches(pattern, actual)),
                None => false,
            },
        })
    }
}

/// 按逗号切子句，但括号里的逗号不算分隔符（`k in (a,b)`）。
fn split_clauses(raw: &str) -> Vec<String> {
    let mut clauses = Vec::new();
    let mut current = String::new();
    let mut depth = 0usize;
    for ch in raw.chars() {
        match ch {
            '(' => {
                depth += 1;
                current.push(ch);
            }
            ')' => {
                depth = depth.saturating_sub(1);
                current.push(ch);
            }
            ',' if depth == 0 => {
                if !current.trim().is_empty() {
                    clauses.push(current.trim().to_string());
                }
                current.clear();
            }
            _ => current.push(ch),
        }
    }
    if !current.trim().is_empty() {
        clauses.push(current.trim().to_string());
    }
    clauses
}

fn parse_clause(raw: &str) -> Result<Clause, ParseError> {
    let clause = raw.trim();
    let fail = |reason: &'static str| ParseError {
        clause: clause.to_string(),
        reason,
    };

    if clause.is_empty() {
        return Err(fail("空子句"));
    }

    // `k exists`
    if let Some(key) = clause.strip_suffix(" exists") {
        let key = key.trim();
        if !valid_key(key) {
            return Err(fail("`exists` 前缺少合法标签名"));
        }
        return Ok(Clause::Exists(key.to_string()));
    }

    // `k in (a, b)`
    if let Some((key, rest)) = clause.split_once(" in ") {
        let key = key.trim();
        if !valid_key(key) {
            return Err(fail("`in` 前缺少合法标签名"));
        }
        let rest = rest.trim();
        let Some(inner) = rest
            .strip_prefix('(')
            .and_then(|rest| rest.strip_suffix(')'))
        else {
            return Err(fail("`in` 后面必须是用括号括起来的值列表"));
        };
        let values: Vec<String> = inner
            .split(',')
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_string)
            .collect();
        if values.is_empty() {
            return Err(fail("`in` 的列表不能为空"));
        }
        return Ok(Clause::Values {
            key: key.to_string(),
            values,
        });
    }

    // `k`（存在即可）/ `k=v1|v2` / `k=*`
    let Some((key, value)) = clause.split_once('=') else {
        if !valid_key(clause) {
            return Err(fail("标签名不能含空白、`=`、`,` 或括号"));
        }
        return Ok(Clause::Exists(clause.to_string()));
    };
    let key = key.trim();
    let value = value.trim();
    if !valid_key(key) {
        return Err(fail("标签名不能含空白、`=`、`,` 或括号"));
    }
    if value.is_empty() {
        return Err(fail("缺少值（要「存在即可」就直接写标签名）"));
    }
    if value == "*" {
        return Ok(Clause::Exists(key.to_string()));
    }
    let values: Vec<String> = value
        .split('|')
        .map(str::trim)
        .filter(|item| !item.is_empty())
        .map(str::to_string)
        .collect();
    if values.is_empty() {
        return Err(fail("值列表不能为空"));
    }
    Ok(Clause::Values {
        key: key.to_string(),
        values,
    })
}

/// 标签名只允许常规可见字符：空白、`=`、逗号、括号在表达式里有语法含义。
fn valid_key(key: &str) -> bool {
    !key.is_empty()
        && !key
            .chars()
            .any(|ch| ch.is_whitespace() || matches!(ch, '=' | ',' | '(' | ')'))
}

/// 取标签值（`key=value`，同名标签取第一个）。
fn tag_value<'a>(tags: &'a [String], key: &str) -> Option<&'a str> {
    tags.iter().find_map(|tag| {
        let (tag_key, value) = tag.split_once('=')?;
        (tag_key == key).then_some(value)
    })
}

/// `hz` 精确匹配；`hz*` 前缀匹配。
fn value_matches(pattern: &str, actual: &str) -> bool {
    match pattern.strip_suffix('*') {
        Some(prefix) => actual.starts_with(prefix),
        None => pattern == actual,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| item.to_string()).collect()
    }

    #[test]
    fn empty_selector_matches_everything() {
        let selector = Selector::parse("").expect("空 selector 合法");
        assert!(selector.matches(&[]));
        assert!(selector.matches(&tags(&["area=hangzhou"])));
    }

    #[test]
    fn supports_exists_equals_in_and_legacy_pipe() {
        let selector =
            Selector::parse("area exists,tier=web,zone in (a, b),env=prod|staging").unwrap();
        assert!(selector.matches(&tags(&["area=hangzhou", "tier=web", "zone=a", "env=prod"])));
        assert!(selector.matches(&tags(&[
            "area=hangzhou",
            "tier=web",
            "zone=b",
            "env=staging"
        ])));
        assert!(
            !selector.matches(&tags(&["tier=web", "zone=a", "env=prod"])),
            "缺 area"
        );
        assert!(
            !selector.matches(&tags(&["area=hangzhou", "tier=api", "zone=a", "env=prod"])),
            "tier 不符"
        );
        assert!(
            !selector.matches(&tags(&["area=hangzhou", "tier=web", "zone=c", "env=prod"])),
            "zone 不在集合"
        );
        assert!(
            !selector.matches(&tags(&["area=hangzhou", "tier=web", "zone=a", "env=dev"])),
            "env 不在集合"
        );
    }

    #[test]
    fn prefix_wildcard_still_works() {
        let selector = Selector::parse("area=hang*").unwrap();
        assert!(selector.matches(&tags(&["area=hangzhou-1"])));
        assert!(selector.matches(&tags(&["area=hangzhou"])));
        assert!(!selector.matches(&tags(&["area=suzhou"])));
    }

    #[test]
    fn bare_key_and_star_mean_exists() {
        for raw in ["area", "area=*", "area exists"] {
            let selector = Selector::parse(raw).unwrap();
            assert!(selector.matches(&tags(&["area=hangzhou"])), "{raw} 应匹配");
            assert!(
                !selector.matches(&tags(&["tier=web"])),
                "{raw} 缺标签不应匹配"
            );
        }
    }

    #[test]
    fn parentheses_protect_commas() {
        let selector = Selector::parse("zone in (a, b), tier=web").unwrap();
        assert_eq!(selector.as_str(), "zone in (a, b), tier=web");
        assert!(selector.matches(&tags(&["zone=b", "tier=web"])));
    }

    #[test]
    fn rejects_malformed_clauses() {
        for raw in [
            "=hz",
            "area=",
            "area in ()",
            "area in a,b",
            "area in",
            " in (a)",
        ] {
            assert!(Selector::parse(raw).is_err(), "{raw} 应被拒绝");
        }
    }
}
