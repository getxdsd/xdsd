//! 系统设置的**唯一一份定义**（纯 Rust 静态定义，有特殊需要自行调整放行）。

use std::sync::LazyLock;

use xdsd_core::settings::{
    Control, Kind, Limits, SettingDef, SettingDesc, SettingGroup, SettingOption, SettingTexts,
};

// === 键 ===

/// 全局暂停推送的键。值为 JSON 布尔。
pub const PUSH_PAUSED_KEY: &str = "push.paused";

/// 数据面鉴权开关的键。值为文本：`required` / `off`。
///
/// **缺省按 `required` 处理**：读不到或写成别的值都算「要求凭证」——反过来的默认值
/// 会在库出问题时把整个数据面敞开。
pub const DATA_PLANE_AUTH_KEY: &str = "data_plane.auth";

/// `data_plane.auth` 的取值：不要求凭证（升级过渡期用）。
pub const DATA_PLANE_AUTH_OFF: &str = "off";
/// `data_plane.auth` 的取值：要求凭证（缺省值）。
pub const DATA_PLANE_AUTH_REQUIRED: &str = "required";

/// 控制台标题的键。公开项：登录页就要显示，不能等登录。
pub const UI_TITLE_KEY: &str = "ui.title";

/// 强制所有人绑定两步验证的键。值为 JSON 布尔。
///
/// 打开后未绑定的账号**登不进来**（密码对了也只拿到绑定票据），已经在线的会被踢下线。
pub const TOTP_REQUIRED_KEY: &str = "security.totp.required";

/// 同一个账号在短时间内允许连续失败的次数。值为 JSON 整数。
///
/// 触发后整个账号会被锁一段时间（见 `crate::login_lock`）——口令错与验证码错共用这个上限——
/// 6 位验证码只有一百万种可能，没有次数上限就是可以慢慢试穿的。
pub const LOGIN_MAX_FAILURES_KEY: &str = "security.login.max_failures";

/// 密文加密主密钥的键。
///
/// 库里存的是 JSON 对象 `{key, origin, confirmed}`（迁移种下，换钥时整体重写），
/// 但对设置接口而言它只有一个**标量**：写入的是「新密钥」，读到的是空串——
/// 密钥材料不回传。取值与写入都在 [`crate::settings`] 的通用路径里特判，
/// 不为它单开接口，也不为它改存储形态。
pub const SECRETS_MASTER_KEY: &str = "secrets.master_key";

/// 主密钥对象里 `origin` 的取值：迁移时随机生成。
pub const MASTER_KEY_ORIGIN_SYSTEM: &str = "system_generated";
/// 主密钥对象里 `origin` 的取值：用户自己换过。
pub const MASTER_KEY_ORIGIN_USER: &str = "user_provided";

// === 分组 ===

/// 基础配置：登录页、侧边栏这类「看得到的地方」长什么样。
pub const GROUP_COMMON: &str = "common";
/// 推送闸门：控制面往数据面下发新版本的开关。
pub const GROUP_PUSH: &str = "push";
/// 数据面接入：连接要不要凭证这类部署口径。
pub const GROUP_DATA_PLANE: &str = "data_plane";
/// 安全：密钥材料，改错了影响的是存量数据能不能解开。
pub const GROUP_SECURITY: &str = "security";

/// 分组的文案与**展示顺序**。组内顺序由 [`SETTINGS`] 里各项的相对位置决定。
pub static GROUPS: LazyLock<Vec<SettingGroup>> = LazyLock::new(|| {
    vec![
        SettingGroup {
            id: GROUP_COMMON.to_string(),
            texts: texts(
                "基础配置",
                "登录页与侧边栏上展示的名字。",
                "Branding",
                "The name shown on the sign-in page and in the sidebar.",
            ),
        },
        SettingGroup {
            id: GROUP_PUSH.to_string(),
            texts: texts(
                "推送",
                "控制面把新版本下发给数据面的闸门。",
                "Push",
                "Gates the control plane pushing new versions to data planes.",
            ),
        },
        SettingGroup {
            id: GROUP_DATA_PLANE.to_string(),
            texts: texts(
                "数据面接入",
                "数据面连上来时的握手口径。",
                "Data plane",
                "How data-plane connections are accepted.",
            ),
        },
        SettingGroup {
            id: GROUP_SECURITY.to_string(),
            texts: texts(
                "安全",
                "账号与密钥的安全口径，改动前先确认影响范围。",
                "Security",
                "Account and key policy — check the blast radius first.",
            ),
        },
    ]
});

/// 全部系统设置。顺序即设置页的展示顺序。
///
/// 需留意 visible、editable、public 的各自用途与影响
pub static SETTINGS: LazyLock<Vec<SettingDef>> = LazyLock::new(|| {
    vec![
        SettingDef {
            key: UI_TITLE_KEY.to_string(),
            group: GROUP_COMMON.to_string(),
            kind: Kind::Text,
            control: Control::Text,
            default: serde_json::json!("xdsd"),
            limits: Limits {
                max_length: Some(32),
                ..Default::default()
            },
            required: true,
            visible: true,
            editable: true,
            public: true,
            texts: Some(texts(
                "控制台标题",
                "登录页与侧边栏显示的站名。留空回到默认值。",
                "Console title",
                "Shown on the sign-in page and in the sidebar. Empty falls back to the default.",
            )),
        },
        SettingDef {
            key: PUSH_PAUSED_KEY.to_string(),
            group: GROUP_PUSH.to_string(),
            kind: Kind::Bool,
            control: Control::Switch,
            default: serde_json::json!(false),
            limits: Limits::default(),
            required: false,
            visible: true,
            editable: true,
            public: false,
            texts: Some(texts(
                "暂停推送",
                "打开后控制面停止向数据面下发新版本，已在线的连接保持不动。\n用于变更窗口内「先把存量推完再关闸」的场景。",
                "Pause pushing",
                "When on, the control plane stops sending new versions to data planes; existing streams keep running.\nUseful when draining in-flight changes before freezing the window.",
            )),
        },
        SettingDef {
            key: DATA_PLANE_AUTH_KEY.to_string(),
            group: GROUP_DATA_PLANE.to_string(),
            kind: Kind::Enum,
            control: Control::Select,
            default: serde_json::json!(DATA_PLANE_AUTH_REQUIRED),
            limits: Limits {
                options: vec![
                    SettingOption {
                        value: DATA_PLANE_AUTH_REQUIRED.to_string(),
                        zh_cn: "要求凭证".to_string(),
                        en_us: "Required".to_string(),
                    },
                    SettingOption {
                        value: DATA_PLANE_AUTH_OFF.to_string(),
                        zh_cn: "不要求（过渡期）".to_string(),
                        en_us: "Off (migration)".to_string(),
                    },
                ],
                ..Default::default()
            },
            required: true,
            visible: true,
            editable: true,
            // 部署鉴权口径，不给未登录的人看
            public: false,
            texts: Some(texts(
                "数据面鉴权",
                "数据面连接是否需要携带凭证。改成「不要求」会让任何能连上控制面的代理都能注册——只在升级过渡期临时使用。",
                "Data-plane auth",
                "Whether data-plane connections must present a token. Turning this off lets any proxy that can reach the control plane register — only for migration windows.",
            )),
        },
        // 强制两步验证：只决定「未绑定的人能干什么」，不决定「能不能登录」
        SettingDef {
            key: TOTP_REQUIRED_KEY.to_string(),
            group: GROUP_SECURITY.to_string(),
            kind: Kind::Bool,
            control: Control::Switch,
            default: serde_json::json!(false),
            limits: Limits::default(),
            required: false,
            visible: true,
            editable: true,
            // 账号策略，不给未登录的人看
            public: false,
            texts: Some(texts(
                "强制两步验证",
                "打开后，没绑定两步验证的账号登不进来：密码正确也只拿到一张绑定票据，必须在绑定页完成一次真实验证码校验才算登录成功。\n已经在线的未绑定账号会被立刻踢下线，管理员本人也一样——先绑好自己再打开这个开关。",
                "Require two-factor",
                "When on, accounts without a confirmed authenticator cannot sign in: a correct password only yields an enrollment ticket, and the sign-in completes after one real code is verified on the setup page.\nSigned-in accounts without two-factor are kicked immediately — bind yours before turning this on.",
            )),
        },
        // 登录失败上限：两步验证与口令都按这个数收口
        SettingDef {
            key: LOGIN_MAX_FAILURES_KEY.to_string(),
            group: GROUP_SECURITY.to_string(),
            kind: Kind::Int,
            control: Control::Number,
            default: serde_json::json!(5),
            limits: Limits {
                min: Some(1),
                max: Some(50),
                ..Default::default()
            },
            required: true,
            visible: true,
            editable: true,
            public: false,
            texts: Some(texts(
                "登录失败上限",
                "同一账号在短时间内连续失败的次数上限，达到后该账号会被临时锁定（约 5 分钟）。\n目前作用在两步验证码的校验上；6 位码只有一百万种可能，这个上限就是防爆破的那道闸。",
                "Max sign-in failures",
                "How many consecutive failures one account may hit in a short window before it is locked for about five minutes.\nApplies to two-factor code checks today — a 6-digit code has a million possibilities, so this is the brute-force gate.",
            )),
        },
        // 加密主密钥：对外是一个「只能写、读出来是空串」的文本项
        SettingDef {
            key: SECRETS_MASTER_KEY.to_string(),
            group: GROUP_SECURITY.to_string(),
            kind: Kind::Text,
            // 密钥是一长串，单行框看不全
            control: Control::Textarea,
            // 默认值只能由迁移随机生成，代码里给不出一个「合法的空密钥」
            default: serde_json::Value::Null,
            limits: Limits {
                max_length: Some(128),
                ..Default::default()
            },
            required: false,
            // 进设置页：能改，但**读不到**——`list_common` 把它的值拦成空串
            visible: true,
            editable: true,
            // ⚠️ 密钥材料绝不公开
            public: false,
            texts: Some(texts(
                "加密主密钥",
                "留空表示不改。填入新密钥（64 位 hex 或 base64）即换钥——全部存量密文会用新钥重新加密，任何一条解不开就整体回滚。\n当前密钥从不回显。",
                "Encryption master key",
                "Leave it empty to keep the current key. Entering a new one (64 hex chars or base64) rotates the key — every stored secret is re-encrypted, and if any single record fails to decrypt the whole change rolls back.\nThe current key is never echoed back.",
            )),
        },
    ]
});

/// 按 key 找定义。
pub fn find(key: &str) -> Option<&'static SettingDef> {
    SETTINGS.iter().find(|def| def.key == key)
}

fn texts(zh_title: &str, zh_desc: &str, en_title: &str, en_desc: &str) -> SettingTexts {
    SettingTexts {
        zh_cn: SettingDesc {
            title: zh_title.to_string(),
            desc: zh_desc.to_string(),
        },
        en_us: SettingDesc {
            title: en_title.to_string(),
            desc: en_desc.to_string(),
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xdsd_core::settings::validate;

    /// 清单要自洽：key 不重复且形状合法、公开必然可见、`group` 已登记、
    /// 可见必须写文案、**可编辑项的默认值必须过得了自己的校验**、控件与类型匹配。
    ///
    /// 这些规则用代码表达，比写在文档里靠谱——加一条定义时忘了写文案或默认值填错，
    /// 测试会直接拦住。
    #[test]
    fn every_entry_is_self_consistent() {
        let mut seen = std::collections::HashSet::new();
        for def in SETTINGS.iter() {
            assert!(seen.insert(def.key.clone()), "key 重复：{}", def.key);
            assert!(
                def.key.chars().all(|ch| ch.is_ascii_lowercase()
                    || ch.is_ascii_digit()
                    || ch == '.'
                    || ch == '_'),
                "key 只该是小写字母/数字/点/下划线：{}",
                def.key
            );
            if def.public {
                assert!(def.visible, "公开项必然可见：{}", def.key);
            }
            assert!(
                GROUPS.iter().any(|group| group.id == def.group),
                "分组未登记（会被前端塞进「其他」）：{}（{}）",
                def.group,
                def.key
            );
            if def.visible {
                let texts = def
                    .texts
                    .as_ref()
                    .unwrap_or_else(|| panic!("可见项必须写文案（zh_cn/en_us）：{}", def.key));
                assert!(!texts.zh_cn.title.is_empty(), "中文标题不能空：{}", def.key);
                assert!(!texts.en_us.title.is_empty(), "英文标题不能空：{}", def.key);
                assert!(
                    !texts.zh_cn.desc.contains("<p>"),
                    "说明只写纯文本，不写 HTML：{}",
                    def.key
                );
            }
            // 不可编辑的项（状态类）值由专用流程维护，不套 `kind` 那套校验；
            // 默认值为 `null` 的项同理——主密钥只会由迁移随机生成，代码里没有
            // 「合法的空密钥」可写，硬塞一个占位串反而会被当成真密钥
            if def.editable && !def.default.is_null() {
                assert!(
                    validate(def, &def.default).is_ok(),
                    "可编辑项的默认值必须过得了自己的校验：{}（{:?}）",
                    def.key,
                    validate(def, &def.default)
                );
                match def.kind {
                    Kind::Bool => assert_eq!(def.control, Control::Switch, "{}", def.key),
                    Kind::Int => assert_eq!(def.control, Control::Number, "{}", def.key),
                    Kind::Text => assert!(
                        matches!(def.control, Control::Text | Control::Textarea),
                        "{}",
                        def.key
                    ),
                    Kind::Enum => {
                        assert!(
                            matches!(def.control, Control::Select | Control::Radio),
                            "{}",
                            def.key
                        );
                        assert!(
                            !def.limits.options.is_empty(),
                            "枚举必须给选项：{}",
                            def.key
                        );
                    }
                }
            }
        }
    }

    /// 分组本身要自洽：id 不重复、标题两种语言都有、每个组下确实挂着设置项。
    /// 空组在页面上就是一张只有标题的卡片，与其让它出现，不如在这里拦住。
    #[test]
    fn groups_are_unique_and_used() {
        let mut seen = std::collections::HashSet::new();
        for group in GROUPS.iter() {
            assert!(seen.insert(group.id.as_str()), "分组 id 重复：{}", group.id);
            assert!(
                !group.texts.zh_cn.title.is_empty(),
                "分组缺少中文标题：{}",
                group.id
            );
            assert!(
                !group.texts.en_us.title.is_empty(),
                "分组缺少英文标题：{}",
                group.id
            );
            assert!(
                SETTINGS.iter().any(|def| def.group == group.id),
                "分组下没有任何设置项：{}",
                group.id
            );
        }
    }

    /// 主密钥是一条**普通设置项**：可见、可编辑，但值由存储层的通用路径特判
    /// （读出来是空串、写进去触发换钥）。`public` 是唯一的硬红线。
    #[test]
    fn master_key_is_a_plain_writable_setting() {
        let def = find(SECRETS_MASTER_KEY).expect("主密钥应登记在清单里");
        assert_eq!(def.group, GROUP_SECURITY);
        assert!(def.visible, "它要出现在设置页里，才能从页面上换钥");
        assert!(def.editable, "可编辑：走通用 PUT /settings/{{key}}");
        assert!(!def.public, "密钥材料绝不能免登录可读");
        // 不是 required：这一项「留空」有明确语义（= 不改），不该被必填校验拦下
        assert!(!def.required, "留空等于不改，不收必填约束");
        // 对外是标量（对象只在库里）：标量才走得了通用的 validate
        assert_eq!(def.kind, Kind::Text);
        assert_eq!(def.control, Control::Textarea);
    }
}
