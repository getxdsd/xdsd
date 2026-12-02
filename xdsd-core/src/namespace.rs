//! 空间模型与状态机。

/// 空间名允许的最大长度。
pub const NAME_MAX_LEN: usize = 32;

/// 默认空间的名字。库中至多存在一个默认空间。
pub const DEFAULT_NAME: &str = "main";

/// 空间生命周期状态。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Status {
    /// 正常服务中。
    Active,
    /// 已禁用：不再接受新注册，保留既有数据。
    Disabling,
    /// 删除中：数据正在清理，终态。
    Deleting,
}

impl Status {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Disabling => "disabling",
            Self::Deleting => "deleting",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "active" => Some(Self::Active),
            "disabling" => Some(Self::Disabling),
            "deleting" => Some(Self::Deleting),
            _ => None,
        }
    }

    /// 是否允许从当前状态进入 `next`。同状态不算迁移。
    pub const fn can_transition_to(self, next: Self) -> bool {
        use Status::{Active, Deleting, Disabling};
        matches!(
            (self, next),
            (Active, Disabling) | (Disabling, Active) | (Active, Deleting) | (Disabling, Deleting)
        )
    }
}

/// 状态迁移被拒。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IllegalTransition {
    pub from: Status,
    pub to: Status,
}

/// 计算迁移结果：同状态为幂等空操作，`deleting` 是终态。
pub fn transition(current: Status, next: Status) -> Result<Status, IllegalTransition> {
    if current == next {
        return Ok(current);
    }
    if current.can_transition_to(next) {
        Ok(next)
    } else {
        Err(IllegalTransition {
            from: current,
            to: next,
        })
    }
}

/// 空间名不合规。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NameError {
    Empty,
    TooLong,
    BadCharacter(char),
}

/// 空间名校验：`[a-z0-9-]{1,32}`，与库里的 CHECK 约束一致。
pub fn validate_name(name: &str) -> Result<(), NameError> {
    if name.is_empty() {
        return Err(NameError::Empty);
    }
    if name.chars().count() > NAME_MAX_LEN {
        return Err(NameError::TooLong);
    }
    match name
        .chars()
        .find(|c| !(c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-'))
    {
        Some(bad) => Err(NameError::BadCharacter(bad)),
        None => Ok(()),
    }
}

/// 空间。跨系统引用一律用 `id`，`name` 只作展示。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Namespace {
    pub id: String,
    pub name: String,
    pub status: Status,
    /// 默认空间标记：全局唯一，不可删除、不可禁用。
    pub is_default: bool,
    /// 空间级版本，微秒时间戳，严格递增。
    pub version: i64,
    pub selector: Option<String>,
    /// 该空间是否暂停推送：置位后资源照常构建、新流照常拿首份配置，
    /// 只是「变更」不再推给已有流。恢复时由流自己补推最新版本。
    pub push_paused: bool,
    pub quota_json: Option<String>,
    pub setting_json: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;
    use Status::{Active, Deleting, Disabling};

    #[test]
    fn status_round_trips_through_string() {
        for status in [Active, Disabling, Deleting] {
            assert_eq!(Status::parse(status.as_str()), Some(status));
        }
        assert_eq!(Status::parse("Active"), None);
        assert_eq!(Status::parse(""), None);
    }

    #[test]
    fn allowed_transitions() {
        assert_eq!(transition(Active, Disabling), Ok(Disabling));
        assert_eq!(transition(Disabling, Active), Ok(Active));
        assert_eq!(transition(Active, Deleting), Ok(Deleting));
        assert_eq!(transition(Disabling, Deleting), Ok(Deleting));
    }

    #[test]
    fn same_status_is_idempotent() {
        for status in [Active, Disabling, Deleting] {
            assert_eq!(transition(status, status), Ok(status));
        }
    }

    #[test]
    fn deleting_is_terminal() {
        assert_eq!(
            transition(Deleting, Active),
            Err(IllegalTransition {
                from: Deleting,
                to: Active
            })
        );
        assert_eq!(
            transition(Deleting, Disabling),
            Err(IllegalTransition {
                from: Deleting,
                to: Disabling
            })
        );
    }

    #[test]
    fn accepts_valid_names() {
        for name in ["a", "prod", "team-a-prod", "0", "a-b-c", &"x".repeat(32)] {
            assert_eq!(validate_name(name), Ok(()), "{name} 应当合法");
        }
    }

    #[test]
    fn rejects_invalid_names() {
        assert_eq!(validate_name(""), Err(NameError::Empty));
        assert_eq!(validate_name(&"x".repeat(33)), Err(NameError::TooLong));
        assert_eq!(validate_name("Prod"), Err(NameError::BadCharacter('P')));
        assert_eq!(validate_name("a_b"), Err(NameError::BadCharacter('_')));
        assert_eq!(validate_name("a b"), Err(NameError::BadCharacter(' ')));
    }
}
