//! 组合的 resolved 产出：把成员内容按顺序**首尾拼接**。
//!
//! 每份成员内容自带根键（内容是一个恰好含一个键的 mapping，那个键就是它的名字），
//! 所以拼接不需要额外包 `key:` 一层——那样会变成两层，而且会把注释和缩进吃掉。
//! 拼接是纯文本操作：段与段之间空一行，其余（注释、顺序、缩进）一律原样保留。
//!
//! 两类成员会被**跳过**（不参与产出，但调用方拿得到名单）：
//! - 调用方判定为缺失/过期的成员（传入的 `source` 为 `None`）；
//! - 内容解析失败的成员（理论上进不了库——写入时已校验语法，防御性处理）。
//!
//! 跳过不整份失败：产出照常生成，缺谁在 `skipped` 里看得见。

/// 一个成员的输入：`source` 为 `None` 表示该成员不参与（缺失或已过期）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Member<'a> {
    pub key: &'a str,
    /// 成员内容（YAML 原文）；`None` = 跳过
    pub source: Option<&'a str>,
}

/// resolved 产出。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Resolved {
    /// 拼接产出的 YAML 文本；全部成员被跳过时是 `{}`。
    pub yaml: String,
    /// 被跳过的成员 key，按成员顺序排列。
    pub skipped: Vec<String>,
}

/// 拼接产出。成员顺序即输入顺序。
pub fn resolve(members: &[Member<'_>]) -> Resolved {
    let mut skipped = Vec::new();
    let mut parts: Vec<&str> = Vec::new();
    for member in members {
        let Some(source) = member.source else {
            skipped.push(member.key.to_string());
            continue;
        };
        // 空内容（或只有空白）算跳过：拼进去只会多几个空行
        if source.trim().is_empty() {
            skipped.push(member.key.to_string());
            continue;
        }
        parts.push(source.trim_end());
    }

    if parts.is_empty() {
        return Resolved {
            yaml: "{}\n".to_string(),
            skipped,
        };
    }

    // 段间空一行：注释结尾的段落不会和下一段的根键黏在一起
    let mut yaml = parts.join("\n\n");
    yaml.push('\n');

    // 每段在写入时都已校验成「单个根键的 mapping」，拼接结果必然可解析；
    // 真要出问题（例如历史脏数据），调用方的结构解析会失败并暴露出来
    Resolved { yaml, skipped }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn member<'a>(key: &'a str, source: Option<&'a str>) -> Member<'a> {
        Member { key, source }
    }

    /// 拼接是纯文本：每段自带根键，直接首尾相接，不再额外包一层。
    #[test]
    fn concatenates_sources_verbatim() {
        let out = resolve(&[
            member("db", Some("db:\n  host: localhost\n  port: 5432")),
            member("cache", Some("cache:\n  ttl: 30")),
        ]);
        assert!(out.skipped.is_empty());
        let back: serde_yaml_ng::Value = serde_yaml_ng::from_str(&out.yaml).expect("产出可解析");
        assert_eq!(back["db"]["host"], "localhost");
        assert_eq!(back["db"]["port"], 5432);
        assert_eq!(back["cache"]["ttl"], 30);
        // 结构只有一层：根键由成员内容自己提供
        assert!(
            out.yaml.starts_with("db:"),
            "第一段应原样开头：{}",
            out.yaml
        );
    }

    /// 注释、空行、缩进都跟着原文走——这是改文本拼接的理由。
    #[test]
    fn keeps_comments_and_spacing() {
        let out = resolve(&[
            member("db", Some("# 数据库配置\ndb:\n  host: a  # 主库\n")),
            member("cache", Some("# 缓存\ncache:\n  ttl: 30")),
        ]);
        assert!(out.yaml.contains("# 数据库配置"), "{}", out.yaml);
        assert!(out.yaml.contains("# 主库"), "{}", out.yaml);
        assert!(out.yaml.contains("# 缓存"), "{}", out.yaml);
        // 两段之间有且只有一个空行
        assert!(
            out.yaml.contains("host: a  # 主库\n\n# 缓存"),
            "{}",
            out.yaml
        );
    }

    #[test]
    fn preserves_member_order() {
        let out = resolve(&[
            member("z-last", Some("z-last:\n  a: 1")),
            member("a-first", Some("a-first:\n  b: 2")),
        ]);
        let idx = out.yaml.find("z-last").expect("含 z-last");
        assert!(
            idx < out.yaml.find("a-first").expect("含 a-first"),
            "成员应按 position 顺序出现"
        );
    }

    #[test]
    fn missing_members_are_skipped() {
        let out = resolve(&[member("gone", None), member("here", Some("here:\n  v: 1"))]);
        assert_eq!(out.skipped, vec!["gone".to_string()]);
        let back: serde_yaml_ng::Value = serde_yaml_ng::from_str(&out.yaml).expect("可解析");
        assert!(back.get("gone").is_none(), "跳过的成员不出现在产出里");
        assert_eq!(back["here"]["v"], 1);
    }

    /// 空白内容拼进去只会多几个空行，按跳过处理。
    #[test]
    fn blank_member_is_skipped() {
        let out = resolve(&[
            member("blank", Some("   \n\n")),
            member("ok", Some("ok: 1")),
        ]);
        assert_eq!(out.skipped, vec!["blank".to_string()]);
        let back: serde_yaml_ng::Value = serde_yaml_ng::from_str(&out.yaml).expect("可解析");
        assert!(back.get("blank").is_none());
        assert_eq!(back["ok"], 1);
    }

    #[test]
    fn all_skipped_yields_empty_mapping() {
        let out = resolve(&[member("gone", None)]);
        assert_eq!(out.skipped, vec!["gone".to_string()]);
        let back: serde_yaml_ng::Value = serde_yaml_ng::from_str(&out.yaml).expect("可解析");
        assert!(
            back.as_mapping().is_some_and(|m| m.is_empty()),
            "全跳过的产出是空映射"
        );
    }

    #[test]
    fn no_members_at_all() {
        let out = resolve(&[]);
        assert!(out.skipped.is_empty());
        assert_eq!(out.yaml, "{}\n");
    }
}
