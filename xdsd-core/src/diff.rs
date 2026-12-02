//! 两份归一化配置的结构化差异。
//!
//! 比的是**字段**，不是文本：`timeout_ms: 15000` 改成 `15001` 报一条
//! `/timeout_ms` 的变化，而不是一整行 YAML 的增删。
//!
//! 输入是归一化后的 JSON（`xdsd_core::yaml::parse_loose` 的产物），所以对
//! 内容不做任何假定——配错字段名、写成数组、嵌套任意深度都能比。
//!
//! **数组按索引比较，不做 LCS 对齐**：配置里的数组基本是有序列表（路由规则、
//! 成员列表），调换两项在业务上就是「第 1 项变了」；做最小编辑距离反而会把
//! 一次交换报成「两项都改」，读起来更绕。

use serde::{Deserialize, Serialize};
use serde_json::Value;

/// 变化类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChangeKind {
    /// 新版本多出来的字段：只有 `to`
    Added,
    /// 新版本删掉的字段：只有 `from`
    Removed,
    /// 两边都有但值不同（类型变了也算）：`from` 与 `to` 都在
    Changed,
}

/// 一处字段级变化。
///
/// `path` 用点号分隔、数组下标用方括号，与策略解析的字段路径
/// 风格一致（例如 `retry.per_try_timeout_ms`、`routes[0].match.prefix`）。
/// 根节点整体变化时 `path` 为空串。
///
/// 用「`from` / `to` 两个可空字段」而不是带不同字段的枚举：前端与审计都能用
/// 同一个形状读，少一次判别。
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Change {
    pub path: String,
    pub kind: ChangeKind,
    /// 变化前的值；`Added` 时为 `None`
    pub from: Option<Value>,
    /// 变化后的值；`Removed` 时为 `None`
    pub to: Option<Value>,
}

impl Change {
    pub fn path(&self) -> &str {
        &self.path
    }

    fn added(path: String, value: Value) -> Self {
        Self {
            path,
            kind: ChangeKind::Added,
            from: None,
            to: Some(value),
        }
    }

    fn removed(path: String, value: Value) -> Self {
        Self {
            path,
            kind: ChangeKind::Removed,
            from: Some(value),
            to: None,
        }
    }

    fn changed(path: String, from: Value, to: Value) -> Self {
        Self {
            path,
            kind: ChangeKind::Changed,
            from: Some(from),
            to: Some(to),
        }
    }
}

/// 比较两份归一化配置，返回按路径稳定排序的变化列表。
///
/// 输出顺序确定（对象的键按字典序遍历、数组按下标），同样的输入永远得到
/// 同样的列表——审计与前端展示都依赖这一点。
pub fn diff(old: &Value, new: &Value) -> Vec<Change> {
    let mut out = Vec::new();
    walk("", old, new, &mut out);
    out
}

fn walk(path: &str, old: &Value, new: &Value, out: &mut Vec<Change>) {
    match (old, new) {
        (Value::Object(before), Value::Object(after)) => {
            let mut keys: Vec<&String> = before.keys().chain(after.keys()).collect();
            keys.sort_unstable();
            keys.dedup();
            for key in keys {
                let child = if path.is_empty() {
                    key.clone()
                } else {
                    format!("{path}.{key}")
                };
                match (before.get(key), after.get(key)) {
                    (Some(left), Some(right)) => walk(&child, left, right, out),
                    (Some(left), None) => out.push(Change::removed(child, left.clone())),
                    (None, Some(right)) => out.push(Change::added(child, right.clone())),
                    (None, None) => {}
                }
            }
        }
        (Value::Array(before), Value::Array(after)) => {
            for index in 0..before.len().max(after.len()) {
                let child = format!("{path}[{index}]");
                match (before.get(index), after.get(index)) {
                    (Some(left), Some(right)) => walk(&child, left, right, out),
                    (Some(left), None) => out.push(Change::removed(child, left.clone())),
                    (None, Some(right)) => out.push(Change::added(child, right.clone())),
                    (None, None) => {}
                }
            }
        }
        _ => {
            if old != new {
                out.push(Change::changed(path.to_string(), old.clone(), new.clone()));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn scalar_change_reports_one_field() {
        let changes = diff(&json!({"timeout_ms": 15000}), &json!({"timeout_ms": 15001}));
        assert_eq!(
            changes,
            vec![Change::changed(
                "timeout_ms".into(),
                json!(15000),
                json!(15001)
            )]
        );
    }

    #[test]
    fn nested_paths_use_dots() {
        let changes = diff(
            &json!({"retry": {"attempts": 3, "per_try_timeout_ms": 2000}}),
            &json!({"retry": {"attempts": 5, "per_try_timeout_ms": 2000}}),
        );
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path(), "retry.attempts");
        assert_eq!(changes[0].kind, ChangeKind::Changed);
    }

    #[test]
    fn added_and_removed_fields_are_distinguished() {
        let changes = diff(
            &json!({"a": 1, "gone": true}),
            &json!({"a": 1, "fresh": "x"}),
        );
        // 键名字典序：fresh 在 gone 之前
        assert_eq!(
            changes,
            vec![
                Change::added("fresh".into(), json!("x")),
                Change::removed("gone".into(), json!(true)),
            ]
        );
        assert!(changes[0].from.is_none());
        assert!(changes[1].to.is_none());
    }

    #[test]
    fn arrays_compare_by_index() {
        let changes = diff(
            &json!({"routes": [{"prefix": "/a"}, {"prefix": "/b"}]}),
            &json!({"routes": [{"prefix": "/a"}, {"prefix": "/c"}, {"prefix": "/d"}]}),
        );
        assert_eq!(changes.len(), 2);
        assert_eq!(changes[0].path(), "routes[1].prefix");
        assert_eq!(
            changes[1],
            Change::added("routes[2]".into(), json!({"prefix": "/d"}))
        );
    }

    #[test]
    fn type_change_is_a_change_not_a_remove_add() {
        let changes = diff(
            &json!({"timeout_ms": 15000}),
            &json!({"timeout_ms": "15000"}),
        );
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].kind, ChangeKind::Changed);
    }

    #[test]
    fn identical_documents_produce_nothing() {
        let doc = json!({"a": {"b": [1, 2, {"c": null}]}});
        assert!(diff(&doc, &doc).is_empty());
    }

    #[test]
    fn output_order_is_stable() {
        let old = json!({"z": 1, "a": 1, "m": 1});
        let new = json!({"z": 2, "a": 2, "m": 2});
        let first: Vec<String> = diff(&old, &new)
            .iter()
            .map(|c| c.path().to_string())
            .collect();
        let second: Vec<String> = diff(&old, &new)
            .iter()
            .map(|c| c.path().to_string())
            .collect();
        assert_eq!(first, second);
        assert_eq!(first, vec!["a", "m", "z"], "按键名排序，不依赖哈希序");
    }

    #[test]
    fn root_replacement_uses_empty_path() {
        let changes = diff(&json!([1]), &json!({"a": 1}));
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0].path(), "");
        assert_eq!(changes[0].kind, ChangeKind::Changed);
    }
}
