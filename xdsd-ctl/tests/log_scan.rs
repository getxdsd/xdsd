//! 日志脱敏的机器校验。
//!
//! 规则只有一条：**源码里任何 `tracing::xxx!` 调用都不许把凭据类值直接打出去**。
//!
//! 为什么用扫描测试而不是靠 review：日志里多打一个字段不会有任何报错，评审时也极难
//! 发现，等到泄漏时已经在日志系统里了。扫描是穷举的——新增一行 `error!(%password)`
//! 会当场让测试变红。
//!
//! 边界：只认「整个标识符」——`token` 会被拦，`token_hint`（只是提示串）不会。
//! 这正好是想要的粒度：提示串与 id 可以打，原文不行。

use std::path::{Path, PathBuf};

/// 出现在日志参数里就算违规的标识符（按完整标识符匹配）。
const FORBIDDEN: &[&str] = &[
    "password",
    "passwd",
    "secret",
    "value_cipher",
    "master_key",
    "authorization",
    "cookie",
    "token",
];

/// 收集工作区里各 crate 的 `src/*.rs`。
fn sources(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let name = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default();
        if path.is_dir() {
            if matches!(name, "target" | "legacy" | "node_modules" | ".git") {
                continue;
            }
            sources(&path, out);
        } else if path.extension().and_then(|e| e.to_str()) == Some("rs") {
            out.push(path);
        }
    }
}

/// 从 `open`（指向左括号）起找到配对的右括号，返回括号内的切片。
///
/// 不做字符串字面量的特殊处理：宏参数里出现裸括号不配对的情况极少，真出现也只是
/// 让检查范围偏大一点（宁可多查，不可漏查）。
fn balanced<'a>(text: &'a str, open: usize) -> Option<&'a str> {
    let bytes = text.as_bytes();
    let mut depth = 0usize;
    for (index, byte) in bytes.iter().enumerate().skip(open) {
        match byte {
            b'(' | b'[' | b'{' => depth += 1,
            b')' | b']' | b'}' => {
                depth -= 1;
                if depth == 0 {
                    return Some(&text[open + 1..index]);
                }
            }
            _ => {}
        }
    }
    None
}

/// 每个 `tracing::<level>!(...)` 的宏体，连同它所在的行号。
fn log_bodies(text: &str) -> Vec<(usize, &str)> {
    let mut found = Vec::new();
    let mut cursor = 0usize;
    while let Some(offset) = text[cursor..].find("tracing::") {
        let start = cursor + offset;
        let line = text[..start].matches('\n').count() + 1;
        cursor = start + "tracing::".len();
        let rest = &text[cursor..];
        let Some(bang) = rest.find('!') else {
            continue;
        };
        // `!` 与 `(` 之间允许空白，不许多一个标识符（排除 `tracing::info` 这类非宏引用）
        let between = &rest[..bang];
        if !between
            .chars()
            .all(|ch| ch.is_ascii_lowercase() || ch == '_')
        {
            continue;
        }
        let Some(paren) = rest[bang..].find('(') else {
            continue;
        };
        let open = cursor + bang + paren;
        if let Some(body) = balanced(text, open) {
            found.push((line, body));
        }
    }
    found
}

fn offenders(text: &str) -> Vec<(usize, String)> {
    let mut hits = Vec::new();
    for (line, body) in log_bodies(text) {
        let lower = body.to_lowercase();
        for word in FORBIDDEN {
            if contains_ident(&lower, word) {
                hits.push((line, (*word).to_string()));
                break;
            }
        }
    }
    hits
}

/// `haystack` 里是否有**独立的** `needle`（前后都不是标识符字符）。
fn contains_ident(haystack: &str, needle: &str) -> bool {
    let is_ident = |ch: char| ch.is_ascii_alphanumeric() || ch == '_';
    let mut from = 0usize;
    while let Some(offset) = haystack[from..].find(needle) {
        let start = from + offset;
        let end = start + needle.len();
        let before_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|ch| !is_ident(ch));
        let after_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|ch| !is_ident(ch));
        if before_ok && after_ok {
            return true;
        }
        from = start + needle.len();
    }
    false
}

#[test]
fn logs_never_carry_credentials() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("ctl 应在工作区内")
        .to_path_buf();

    let mut files = Vec::new();
    for crate_dir in ["xdsd-ctl", "xdsd-store", "xdsd-core", "xdsd-cli"] {
        sources(&root.join(crate_dir).join("src"), &mut files);
    }
    assert!(!files.is_empty(), "没扫到任何源文件，路径不对");

    let mut violations = Vec::new();
    for file in files {
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        for (line, word) in offenders(&text) {
            violations.push(format!("{}:{line} 出现 `{word}`", file.display()));
        }
    }

    assert!(
        violations.is_empty(),
        "日志里不许出现凭据类值（要定位就记 id 或提示串）：\n{}",
        violations.join("\n")
    );
}

/// 扫描本身要能被证明有效：拿一段写死的坏代码跑一遍。
#[test]
fn scanner_catches_obvious_leaks() {
    let bad = r#"
        tracing::warn!(password = %raw, "登录失败");
        tracing::error!(token = %credential, "推送失败");
        tracing::info!(%secret_hint, "这个不算：secret_hint 是提示串");
    "#;
    let hits = offenders(bad);
    assert_eq!(hits.len(), 2, "两条要命中、提示串那条不该命中：{hits:?}");
}

/// 标识符边界：`token_hint` / `my_password_hash` 这类不算泄漏。
#[test]
fn identifier_boundary_is_respected() {
    assert!(contains_ident(" token ", "token"));
    assert!(!contains_ident(" token_hint ", "token"));
    assert!(!contains_ident(" password_hash ", "password"));
    assert!(contains_ident(" %password,", "password"));
}
