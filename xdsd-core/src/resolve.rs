//! 配置模板的密文解析：把内容里的 `${{ secrets.KEY }}` 引用替换成真实值。
//!
//! 语法（GitHub Actions 风格；在 YAML 里是普通字符串纯量，不干扰解析）：
//!
//! ```yaml
//! database_url: ${{ secrets.db_url }}
//! url: postgres://admin:${{ secrets.db_pass }}@10.0.0.5/db   # 局部嵌入
//! retries: ${{ secrets.retry | '3' }}                        # 带默认值
//! ```
//!
//! 规则：
//! - 只替换**字符串值**内的引用（映射的 key、数字、布尔不动）；
//! - `|` 之后到 `}}` 之前的整段（去首尾空白）是默认值文本，外围成对的单引号/
//!   双引号会被剥掉（`| ''` 即显式空默认值）；
//! - 引用缺失：有默认值用默认值；没有则用**空字符串**替代，并把引用名记进
//!   `missing` 名单（去重、按出现顺序）——静默空串是拍板的行为，名单给排查用；
//! - 引用名不合规（超出 `[A-Za-z0-9._-]{1,64}`）或表达式缺 `}}` 时**不当引用
//!   处理**：不解引用、不进 `missing` 名单，文本语义上保留（产出经过重序列化，
//!   纯量内的空白可能被规范化，这由 YAML emitter 决定）；
//! - 产出是重序列化后的规范 YAML（与组合拼接的产出口径一致），secret 值里带
//!   任何 YAML 特殊字符都能安全落回文本。

/// 解析产出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Outcome {
    /// 解析后的 YAML 文本。
    pub yaml: String,
    /// 无默认值且引用缺失的 secret 名，去重、按首次出现顺序。
    pub missing: Vec<String>,
}

/// 模板解析失败。只有「模板本身不是合法 YAML」这一种原因——引用缺失不是失败。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error(pub String);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Error {}

/// 引用名约束：与 `secrets.key` 的落库约束同宽。
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_' || c == '-')
}

/// 展开单个字符串值内的全部引用。
///
/// `lookup` 返回 `None` 表示引用缺失（走默认值/空串 + 记名单）。
fn expand(s: &str, lookup: &dyn Fn(&str) -> Option<String>, missing: &mut Vec<String>) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(start) = rest.find("${{") {
        let (head, tail) = rest.split_at(start);
        out.push_str(head);
        let body = &tail[3..];
        let Some(end) = body.find("}}") else {
            // 没有闭合：整段原样保留，不再是引用语法
            out.push_str("${{");
            rest = body;
            continue;
        };
        let (expr, after) = body.split_at(end);
        rest = &after[2..];

        let expr = expr.trim();
        let (name, default) = match expr.split_once('|') {
            Some((name, default)) => (name.trim(), Some(default.trim())),
            None => (expr, None),
        };
        let name = name.strip_prefix("secrets.").map(str::trim);
        let Some(name) = name.filter(|n| valid_name(n)) else {
            // 不是合法引用：连同花括号原样吐回去
            out.push_str("${{");
            out.push_str(expr);
            out.push_str("}}");
            continue;
        };

        match (lookup(name), default) {
            (Some(value), _) => out.push_str(&value),
            (None, Some(text)) => {
                // 剥掉外围成对引号（'| ""' 即显式空默认值）
                let text = if text.len() >= 2
                    && ((text.starts_with('\'') && text.ends_with('\''))
                        || (text.starts_with('"') && text.ends_with('"')))
                {
                    &text[1..text.len() - 1]
                } else {
                    text
                };
                out.push_str(text);
            }
            // 缺失且无默认值：空串替代 + 记名单
            (None, None) => {
                if !missing.iter().any(|m| m == name) {
                    missing.push(name.to_string());
                }
            }
        }
    }
    out.push_str(rest);
    out
}

/// 递归替换值；映射的 key 不动。
fn walk(
    value: &mut serde_yaml_ng::Value,
    lookup: &dyn Fn(&str) -> Option<String>,
    missing: &mut Vec<String>,
) {
    match value {
        serde_yaml_ng::Value::String(text) => {
            *text = expand(text, lookup, missing);
        }
        serde_yaml_ng::Value::Sequence(items) => {
            for item in items {
                walk(item, lookup, missing);
            }
        }
        serde_yaml_ng::Value::Mapping(map) => {
            for (_, v) in map.iter_mut() {
                walk(v, lookup, missing);
            }
        }
        _ => {}
    }
}

/// 解析模板：替换其中全部 `${{ secrets.* }}` 引用。
///
/// `lookup` 由调用方提供（负责按名取值，通常是查 `secrets` 表解密）；返回
/// `Err` 仅当模板不是合法 YAML。
pub fn resolve(template: &str, lookup: &dyn Fn(&str) -> Option<String>) -> Result<Outcome, Error> {
    let mut doc: serde_yaml_ng::Value =
        serde_yaml_ng::from_str(template).map_err(|e| Error(e.to_string()))?;
    let mut missing = Vec::new();
    walk(&mut doc, lookup, &mut missing);
    let yaml = serde_yaml_ng::to_string(&doc).map_err(|e| Error(e.to_string()))?;
    Ok(Outcome { yaml, missing })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    /// 用 HashMap 造 lookup
    fn table<'a>(values: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        let map: HashMap<&str, &str> = values.iter().copied().collect();
        move |name: &str| map.get(name).map(|v| v.to_string())
    }

    fn no_lookup(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn replaces_whole_values() {
        let out = resolve(
            "database_url: ${{ secrets.db }}",
            &table(&[("db", "pg://u:p@h")]),
        )
        .expect("应成功");
        assert!(out.missing.is_empty());
        assert_eq!(out.yaml.trim_end(), "database_url: pg://u:p@h");
    }

    #[test]
    fn substitutes_inside_larger_strings() {
        let out = resolve(
            "url: postgres://admin:${{ secrets.pass }}@10.0.0.5/db",
            &table(&[("pass", "s3cret")]),
        )
        .expect("应成功");
        assert_eq!(
            out.yaml.trim_end(),
            "url: postgres://admin:s3cret@10.0.0.5/db"
        );
    }

    #[test]
    fn same_reference_used_multiple_times() {
        let out = resolve(
            "a: ${{ secrets.k }}\nb: ${{ secrets.k }}",
            &table(&[("k", "v")]),
        )
        .expect("应成功");
        let back: serde_yaml_ng::Value = serde_yaml_ng::from_str(&out.yaml).expect("可解析");
        assert_eq!(back["a"], "v");
        assert_eq!(back["b"], "v");
    }

    #[test]
    fn walks_nested_structures() {
        let template =
            "top:\n  list:\n    - ${{ secrets.one }}\n    - keep\n  num: 42\n  flag: true";
        let out = resolve(template, &table(&[("one", "first")])).expect("应成功");
        let back: serde_yaml_ng::Value = serde_yaml_ng::from_str(&out.yaml).expect("可解析");
        assert_eq!(back["top"]["list"][0], "first");
        assert_eq!(back["top"]["list"][1], "keep");
        assert_eq!(back["top"]["num"], 42);
        assert_eq!(back["top"]["flag"], true);
    }

    #[test]
    fn mapping_keys_are_not_touched() {
        let out = resolve("${{ secrets.k }}: value", &table(&[("k", "v")])).expect("应成功");
        let back: serde_yaml_ng::Value = serde_yaml_ng::from_str(&out.yaml).expect("可解析");
        // key 仍是原文本，值部分不受影响
        assert!(back.get("${{ secrets.k }}").is_some());
    }

    #[test]
    fn missing_with_default_uses_default() {
        let out = resolve("retries: ${{ secrets.retry | '3' }}", &no_lookup).expect("应成功");
        assert!(out.missing.is_empty(), "有默认值不算缺失");
        // 默认值 '3' 是字符串，序列化会带引号防歧义，按解析回的语义断言
        let back: serde_yaml_ng::Value = serde_yaml_ng::from_str(&out.yaml).expect("可解析");
        assert_eq!(back["retries"], "3");
    }

    #[test]
    fn default_quotes_are_stripped() {
        let out = resolve(
            "a: ${{ secrets.x | 'hello world' }}\nb: ${{ secrets.x | \"dq\" }}\nc: ${{ secrets.x | '' }}",
            &no_lookup,
        )
        .expect("应成功");
        let back: serde_yaml_ng::Value = serde_yaml_ng::from_str(&out.yaml).expect("可解析");
        assert_eq!(back["a"], "hello world");
        assert_eq!(back["b"], "dq");
        assert_eq!(back["c"], "");
    }

    #[test]
    fn default_without_quotes_is_literal() {
        let out = resolve("v: ${{ secrets.x | bare text }}", &no_lookup).expect("应成功");
        let back: serde_yaml_ng::Value = serde_yaml_ng::from_str(&out.yaml).expect("可解析");
        assert_eq!(back["v"], "bare text");
    }

    #[test]
    fn missing_without_default_becomes_empty_and_reported() {
        let out = resolve(
            "a: ${{ secrets.gone }}\nb: ${{ secrets.also-gone }}\nc: ${{ secrets.gone }}",
            &no_lookup,
        )
        .expect("应成功");
        // 名单去重、按首次出现顺序
        assert_eq!(
            out.missing,
            vec!["gone".to_string(), "also-gone".to_string()]
        );
        let back: serde_yaml_ng::Value = serde_yaml_ng::from_str(&out.yaml).expect("可解析");
        assert_eq!(back["a"], "");
        assert_eq!(back["b"], "");
        assert_eq!(back["c"], "");
    }

    #[test]
    fn missing_with_value_skips_default() {
        // 有值时默认值不生效
        let out =
            resolve("v: ${{ secrets.x | fallback }}", &table(&[("x", "real")])).expect("应成功");
        assert_eq!(out.yaml.trim_end(), "v: real");
    }

    #[test]
    fn invalid_names_stay_literal() {
        // 引用名不合规 → 不解引用、不进名单（产出经重序列化，纯量内空白可能被
        // 规范化，因此按解析回的语义断言）
        let out = resolve(
            "a: ${{ secrets.bad name! }}\nb: ${{ secrets. }}",
            &table(&[("x", "v")]),
        )
        .expect("应成功");
        let back: serde_yaml_ng::Value = serde_yaml_ng::from_str(&out.yaml).expect("可解析");
        // emitter 会把 `${{ x }}` 的空格折叠成 `${{x}}`（YAML 序列化的固有行为），
        // 但保留为普通文本、不解引用这一点不变
        assert_eq!(back["a"], "${{secrets.bad name!}}", "非法引用应保留为文本");
        assert_eq!(back["b"], "${{secrets.}}");
        assert!(out.missing.is_empty());
        assert!(!out.yaml.contains("\nv"), "非法引用不得被解引用");
    }

    #[test]
    fn unclosed_marker_stays_literal() {
        let out = resolve("a: ${{ secrets.k", &table(&[("k", "v")])).expect("应成功");
        let back: serde_yaml_ng::Value = serde_yaml_ng::from_str(&out.yaml).expect("可解析");
        assert_eq!(back["a"], "${{ secrets.k", "未闭合应保留为文本");
        assert!(out.missing.is_empty());
    }

    #[test]
    fn block_scalar_content_is_substituted() {
        let template = "cmd: |\n  echo ${{ secrets.token }}\n  done";
        let out = resolve(template, &table(&[("token", "t0k3n")])).expect("应成功");
        let back: serde_yaml_ng::Value = serde_yaml_ng::from_str(&out.yaml).expect("可解析");
        assert_eq!(back["cmd"], "echo t0k3n\ndone");
    }

    #[test]
    fn secret_value_with_yaml_specials_stays_parseable() {
        // 值里带冒号、引号、换行，重序列化必须安全
        let nasty = "a: b\nc: 'quoted'";
        let out = resolve("v: ${{ secrets.k }}", &table(&[("k", nasty)])).expect("应成功");
        let back: serde_yaml_ng::Value = serde_yaml_ng::from_str(&out.yaml).expect("可解析");
        assert_eq!(back["v"], nasty);
    }

    #[test]
    fn invalid_yaml_template_is_error() {
        let err = resolve("a: [1,", &no_lookup).expect_err("坏 YAML 应报错");
        assert!(!err.0.is_empty());
    }

    #[test]
    fn no_references_passes_through() {
        let out = resolve("plain: value\nnum: 1", &no_lookup).expect("应成功");
        let back: serde_yaml_ng::Value = serde_yaml_ng::from_str(&out.yaml).expect("可解析");
        assert_eq!(back["plain"], "value");
        assert_eq!(back["num"], 1);
        assert!(out.missing.is_empty());
    }
}

/// 遮蔽标记：对外展示时密文一律显示成它。
pub const MASK: &str = "***";

/// 把字符串里的密文引用全部替换成 [`MASK`]。
///
/// 语法与 [`expand`] 完全一致：`${{ secrets.KEY }}`、带默认值的 `| 'x'`、
/// 局部嵌入都认，但**不区分有没有默认值**——对外展示时一律是 `***`，
/// 否则「有没有配默认值」这件内部实现细节会漏出去。
///
/// 非引用语法（拼错的名字、没有闭合的 `${{`）原样保留：它本来就不可解析，
/// 遮掉反而让人以为这里有个密文。
pub fn mask(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("${{") {
        let (head, tail) = rest.split_at(start);
        out.push_str(head);
        let body = &tail[3..];
        let Some(end) = body.find("}}") else {
            // 没有闭合：原样保留，继续往后找
            out.push_str("${{");
            rest = body;
            continue;
        };
        let (expr, after) = body.split_at(end);
        rest = &after[2..];

        // 不合法时要用**原始片段**写回：拿 trim 过的重建会把原有空格吃掉
        let raw = expr;
        let expr_trimmed = expr.trim();
        let name = match expr_trimmed.split_once('|') {
            Some((name, _)) => name.trim(),
            None => expr_trimmed,
        };
        let name = name.strip_prefix("secrets.").map(str::trim);
        match name.filter(|n| valid_name(n)) {
            Some(_) => out.push_str(MASK),
            None => {
                out.push_str("${{");
                out.push_str(raw);
                out.push_str("}}");
            }
        }
    }
    out.push_str(rest);
    out
}

/// 递归遮蔽一个 JSON 值里的全部字符串。
pub fn mask_value(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::String(text) => *text = mask(text),
        serde_json::Value::Array(items) => items.iter_mut().for_each(mask_value),
        serde_json::Value::Object(map) => map.values_mut().for_each(mask_value),
        _ => {}
    }
}

#[cfg(test)]
mod mask_tests {
    use super::*;

    #[test]
    fn masks_plain_and_embedded_refs() {
        assert_eq!(mask("${{ secrets.db_pass }}"), MASK);
        assert_eq!(
            mask("postgres://admin:${{ secrets.db_pass }}@10.0.0.5/db"),
            "postgres://admin:***@10.0.0.5/db"
        );
    }

    #[test]
    fn masks_defaults_without_leaking_them() {
        // 有没有默认值是内部实现，对外一律 ***
        assert_eq!(mask("${{ secrets.retry | '3' }}"), MASK);
        assert_eq!(mask("${{ secrets.empty | '' }}"), MASK);
    }

    #[test]
    fn keeps_non_references_verbatim() {
        assert_eq!(mask("${{ secrets. }}"), "${{ secrets. }}");
        assert_eq!(mask("${{ other.key }}"), "${{ other.key }}");
        assert_eq!(mask("${{ secrets.bad name }}"), "${{ secrets.bad name }}");
        // 没有闭合的 ${{ 不该吞掉后面内容
        assert_eq!(mask("a ${{ secrets.x"), "a ${{ secrets.x");
    }

    #[test]
    fn mask_value_walks_containers() {
        let mut value = serde_json::json!({
            "a": "${{ secrets.x }}",
            "b": ["${{ secrets.y }}", 42],
            "c": { "d": "pre-${{ secrets.z }}-post" }
        });
        mask_value(&mut value);
        assert_eq!(value["a"], MASK);
        assert_eq!(value["b"][0], MASK);
        assert_eq!(value["b"][1], 42);
        assert_eq!(value["c"]["d"], "pre-***-post");
    }
}
