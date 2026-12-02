//! 系统设置的**定义**：值类型、控件、约束、文案。
//!
//! 校验只有一份实现（[`validate`]）：服务端写入前跑一次，前端拿到的 `limits` 就是
//! 同一套约束的投影，两边不会各说各话。

use serde::{Deserialize, Serialize};
use serde_json::Value;
use ts_rs::TS;

/// 值的类型。服务端按它校验，前端按它解析 `value`。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum Kind {
    Bool,
    Int,
    Text,
    /// 取值必须在 `limits.options` 里
    Enum,
}

/// 前端该用哪个控件渲染。
///
/// 与 [`Kind`] 分开：同一个文本类型可以是单行输入也可以是文本域，同一个枚举可以是
/// 下拉也可以是单选组——控件是呈现选择，类型才是校验依据。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "snake_case")]
#[ts(export, export_to = "bindings.ts")]
pub enum Control {
    Switch,
    Text,
    Textarea,
    Number,
    Select,
    Radio,
}

/// 枚举项：值 + 两种语言的显示名。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SettingOption {
    pub value: String,
    pub zh_cn: String,
    pub en_us: String,
}

/// 约束。用不到的项留空（`None` / 空数组），前端据此决定要不要渲染提示。
#[derive(Debug, Clone, Default, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct Limits {
    /// 文本长度上限（按字符数，不是字节）
    pub max_length: Option<u32>,
    pub min: Option<i64>,
    pub max: Option<i64>,
    /// `kind = enum` 时的可选值
    pub options: Vec<SettingOption>,
}

/// 一条设置项在某种语言下的标题与说明。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SettingDesc {
    pub title: String,
    /// 简要说明
    pub desc: String,
}

/// 两种语言的文案。再加语言就把它扩成「语言 → 文案」的映射，结构不改。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SettingTexts {
    pub zh_cn: SettingDesc,
    pub en_us: SettingDesc,
}

/// 设置项的分组。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SettingGroup {
    /// 组标识，与 [`SettingDef::group`] 对应
    pub id: String,
    /// 组标题与说明（双语文案）
    pub texts: SettingTexts,
}

/// 设置项的完整定义（代码里声明的那份）。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SettingDef {
    pub key: String,
    /// 所属分组（[`SettingGroup::id`]）。前端按它决定这一项落进哪张卡片
    pub group: String,
    pub kind: Kind,
    pub control: Control,
    /// 库里没有这条记录时的取值
    #[ts(type = "boolean | number | string")]
    pub default: Value,
    pub limits: Limits,
    /// 必填：空值（空串）不收
    /// TODO 考虑将此语义删除，好像用不到。
    pub required: bool,
    /// 是否出现在设置页。`false` 时文案可以不写——它本来就不给任何人看
    /// 若你认为此内容可以暴露则修改默认值为 true
    pub visible: bool,
    /// 前端能否修改。`false` = 只读展示（状态类，比如「上次确认时间」）
    pub editable: bool,
    /// 是否可以在未登录时可读
    pub public: bool,
    /// 一些说明 ，也充当注释
    pub texts: Option<SettingTexts>,
}

/// 一项设置 + 它的当前值（库里没有就用 `default`）。
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SettingEntry {
    pub def: SettingDef,
    #[ts(type = "boolean | number | string")]
    pub value: Value,
}

/// `GET /api/v1/settings`：全部**可见**的普通设置 + 分组定义。
#[derive(Debug, Clone, Serialize, TS)]
#[serde(rename_all = "camelCase")]
#[ts(export, export_to = "bindings.ts")]
pub struct SettingsView {
    pub settings: Vec<SettingEntry>,
    /// 分组本身与它们的顺序。前端按这个数组出卡片，组内顺序沿用 `settings` 里的相对顺序；
    /// 只给 id 不给文案，前端就只能硬编码组名——加个分组还得改前端。
    pub groups: Vec<SettingGroup>,
}

/// 值不合规的原因。文案直接给用户看，所以写清「什么不行」而不是「校验失败」。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Invalid {
    NotBool,
    NotInt,
    BelowMin(i64),
    AboveMax(i64),
    NotText,
    TooLong(u32),
    Empty,
    NotAllowed(String),
}

impl std::fmt::Display for Invalid {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotBool => write!(f, "应为布尔值"),
            Self::NotInt => write!(f, "应为整数"),
            Self::BelowMin(min) => write!(f, "不能小于 {min}"),
            Self::AboveMax(max) => write!(f, "不能大于 {max}"),
            Self::NotText => write!(f, "应为文本"),
            Self::TooLong(max) => write!(f, "不能超过 {max} 个字符"),
            Self::Empty => write!(f, "不能为空"),
            Self::NotAllowed(value) => write!(f, "不接受取值 `{value}`"),
        }
    }
}

impl std::error::Error for Invalid {}

/// 按定义校验一个值。**唯一实现**：写入路径与测试都用它。
pub fn validate(def: &SettingDef, value: &Value) -> Result<(), Invalid> {
    match def.kind {
        Kind::Bool => match value {
            Value::Bool(_) => Ok(()),
            _ => Err(Invalid::NotBool),
        },
        Kind::Int => {
            let Some(number) = value.as_i64() else {
                return Err(Invalid::NotInt);
            };
            if let Some(min) = def.limits.min
                && number < min
            {
                return Err(Invalid::BelowMin(min));
            }
            if let Some(max) = def.limits.max
                && number > max
            {
                return Err(Invalid::AboveMax(max));
            }
            Ok(())
        }
        Kind::Text => {
            let Some(text) = value.as_str() else {
                return Err(Invalid::NotText);
            };
            if def.required && text.trim().is_empty() {
                return Err(Invalid::Empty);
            }
            if let Some(max) = def.limits.max_length
                && text.chars().count() > max as usize
            {
                return Err(Invalid::TooLong(max));
            }
            Ok(())
        }
        Kind::Enum => {
            let Some(text) = value.as_str() else {
                return Err(Invalid::NotText);
            };
            if def.limits.options.iter().any(|option| option.value == text) {
                Ok(())
            } else {
                Err(Invalid::NotAllowed(text.to_string()))
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn def(kind: Kind, limits: Limits, required: bool) -> SettingDef {
        SettingDef {
            key: "t".into(),
            group: "test".into(),
            kind,
            control: Control::Text,
            default: Value::Null,
            limits,
            required,
            visible: true,
            editable: true,
            public: false,
            texts: None,
        }
    }

    #[test]
    fn bool_accepts_only_bools() {
        let d = def(Kind::Bool, Limits::default(), false);
        assert!(validate(&d, &json!(true)).is_ok());
        assert_eq!(validate(&d, &json!("true")), Err(Invalid::NotBool));
        assert_eq!(validate(&d, &json!(1)), Err(Invalid::NotBool));
    }

    #[test]
    fn int_honours_range_and_rejects_fractions() {
        let d = def(
            Kind::Int,
            Limits {
                min: Some(1),
                max: Some(10),
                ..Default::default()
            },
            false,
        );
        assert!(validate(&d, &json!(1)).is_ok());
        assert!(validate(&d, &json!(10)).is_ok());
        assert_eq!(validate(&d, &json!(0)), Err(Invalid::BelowMin(1)));
        assert_eq!(validate(&d, &json!(11)), Err(Invalid::AboveMax(10)));
        assert_eq!(validate(&d, &json!(1.5)), Err(Invalid::NotInt));
    }

    #[test]
    fn text_counts_characters_not_bytes() {
        let d = def(
            Kind::Text,
            Limits {
                max_length: Some(3),
                ..Default::default()
            },
            true,
        );
        assert!(validate(&d, &json!("中文三")).is_ok(), "3 个字符不该超限");
        assert_eq!(
            validate(&d, &json!("中文四字")),
            Err(Invalid::TooLong(3)),
            "4 个中文字符超限"
        );
        assert_eq!(validate(&d, &json!("  ")), Err(Invalid::Empty));
        assert_eq!(validate(&d, &json!(1)), Err(Invalid::NotText));
    }

    #[test]
    fn enum_must_be_one_of_the_options() {
        let d = def(
            Kind::Enum,
            Limits {
                options: vec![SettingOption {
                    value: "off".into(),
                    zh_cn: "关".into(),
                    en_us: "Off".into(),
                }],
                ..Default::default()
            },
            false,
        );
        assert!(validate(&d, &json!("off")).is_ok());
        assert_eq!(
            validate(&d, &json!("on")),
            Err(Invalid::NotAllowed("on".into()))
        );
    }
}
