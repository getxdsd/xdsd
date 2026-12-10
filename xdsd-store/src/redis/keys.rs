//! Redis 键构造器。所有键必须在 `keys` 里生成，禁止各处手拼。
//!
//! 布局（`ns` = 空间 id，`svc` = 服务名，`iid` = 实例 id）：
//!
//! | 键 | Redis 类型 | 内容 | TTL |
//! |---|---|---|---|
//! | `xdsd:{ns}:services` | SET | 该空间下有实例的服务名 | 7 天，每次注册/心跳刷新 |
//! | `xdsd:{ns}:events` | STREAM | 注册变更事件 | `MAXLEN ~1000` + 7 天 |
//! | `xdsd:{ns}:config-events` | STREAM | 配置变更事件 | `MAXLEN ~1024` + 7 天 |
//! | `xdsd:webhook-queue` | STREAM | Webhook outbox 唤醒信号 | `MAXLEN ~10000` |
//! | `xdsd:{ns}:svc:{svc}:idx` | SET | 该服务的实例 id | 无（靠快照构建清理空集合与过期成员） |
//! | `xdsd:{ns}:svc:{svc}:i:{iid}` | HASH | 实例详情 | `3 × 心跳间隔` |
//! | `xdsd:{ns}:health:{svc}:{iid}` | STRING | 主动探测结果 `1`/`0` | 30 秒（3 × 探测周期） |
//!
//! 唯一的无 TTL 键是服务索引：给 set 加 TTL 的风险不对称（TTL 一旦短于心跳，
//! 索引先过期 = 实例从拓扑里消失 = 流量断），所以它靠**快照构建**兜底清理
//! （剔除详情已过期的 id；集合空了连键和服务名一起删）。
//!
//! 所有键共用 hash tag `{ns}`，因此同一空间的全部键落在同一个 Cluster slot，
//! 跨键 Lua（写详情 + 续 TTL + 更新索引 + 发事件）不需要跨 slot。

/// 键前缀，避免与同实例上的其它业务冲突。
const KEY_PREFIX: &str = "xdsd";

/// 键分隔符。
const KEY_SEP: &str = ":";

/// 唯一的拼接入口：所有键都由它生成，不存在第二条拼接路径。
fn join(parts: &[&str]) -> String {
    parts.join(KEY_SEP)
}

/// 空间级键前缀，同时充当 hash tag。
fn space(ns: &str) -> String {
    check_segment(ns, "空间 id");
    format!("{KEY_PREFIX}{KEY_SEP}{{{ns}}}")
}

/// 空间下有实例的服务名集合。
pub fn services(ns: &str) -> String {
    join(&[&space(ns), "services"])
}

/// 注册变更事件流。
pub fn events(ns: &str) -> String {
    join(&[&space(ns), "events"])
}

/// 主动探测结果：`1` 健康 / `0` 不健康，键不存在 = 没探到或已过期（不知道）。
///
/// 键的存活期只有三个探测周期：探测器挂掉之后，结论最多留 30 秒就自己消失，
/// 界面退回「不知道」，不会拿一份陈旧结论继续显示健康。
pub fn health(ns: &str, svc: &str, instance_key: &str) -> String {
    let ns = space(ns);
    check_segment(svc, "服务名");
    check_segment(instance_key, "实例身份");
    join(&[&ns, "health", svc, instance_key])
}

/// 配置变更事件流（业务配置 / 组合 / 密钥的写操作都落这里）。
pub fn config_events(ns: &str) -> String {
    join(&[&space(ns), "config-events"])
}

/// Webhook outbox 的全局唤醒事件流。
pub fn webhook_queue() -> String {
    join(&[KEY_PREFIX, "webhook-queue"])
}

/// 登录失败计数：`邮箱哈希 + 来源 IP`。
///
/// 与业务键不同，它不属于任何空间、不参与跨键 Lua，所以**不带 hash tag**。
/// `email_tag` 必须是邮箱的哈希（调用方算好）——键里出现明文邮箱，这个计数库
/// 本身就是一份用户名单。
///
/// `source` 是 IP 或 `unknown`；IPv6 自带冒号，这里不做清洗，键只用于查找、不解析。
pub fn login_failures(email_tag: &str, source: &str) -> String {
    join(&[KEY_PREFIX, "login-fail", email_tag, source])
}

/// 服务内实例 id 索引。
pub fn service_index(ns: &str, svc: &str) -> String {
    let ns = space(ns);
    check_segment(svc, "服务名");
    join(&[&ns, "svc", svc, "idx"])
}

/// 单个实例的详情。末段是稳定身份（Pod 名 / hostname），重启不变。
pub fn instance(ns: &str, svc: &str, instance_key: &str) -> String {
    let ns = space(ns);
    check_segment(svc, "服务名");
    check_segment(instance_key, "实例身份");
    join(&[&ns, "svc", svc, "id", instance_key])
}

/// 键的每一段都必须非空、不含分隔符、不含花括号，
/// 否则键结构会被撑破，或 hash tag 被提前闭合。
fn check_segment(value: &str, what: &str) {
    debug_assert!(
        !value.is_empty()
            && !value.contains('{')
            && !value.contains('}')
            && !value.contains(KEY_SEP),
        "{what}不能为空，也不能含 `{KEY_SEP}` 或花括号：{value}"
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    const NS: &str = "01a1fd80-a232-7287-b44d-179af2807f7c";

    #[test]
    fn renders_exact_keys() {
        assert_eq!(
            services(NS),
            "xdsd:{01a1fd80-a232-7287-b44d-179af2807f7c}:services"
        );
        assert_eq!(
            events(NS),
            "xdsd:{01a1fd80-a232-7287-b44d-179af2807f7c}:events"
        );
        assert_eq!(
            config_events(NS),
            "xdsd:{01a1fd80-a232-7287-b44d-179af2807f7c}:config-events"
        );
        assert_eq!(webhook_queue(), "xdsd:webhook-queue");
        assert_eq!(
            service_index(NS, "orders"),
            "xdsd:{01a1fd80-a232-7287-b44d-179af2807f7c}:svc:orders:idx"
        );
        assert_eq!(
            instance(NS, "orders", "i-1"),
            "xdsd:{01a1fd80-a232-7287-b44d-179af2807f7c}:svc:orders:id:i-1"
        );
    }

    /// 同一空间的每个键都必须带同一个 hash tag，否则跨键 Lua 在 Cluster 下会失败。
    #[test]
    fn every_key_of_a_space_shares_one_hash_tag() {
        let keys = [
            services(NS),
            events(NS),
            config_events(NS),
            service_index(NS, "orders"),
            service_index(NS, "payments"),
            instance(NS, "orders", "i-1"),
            instance(NS, "payments", "i-9"),
        ];
        for key in keys {
            let tag = hash_tag(&key).unwrap_or_else(|| panic!("{key} 缺少 hash tag"));
            assert_eq!(tag, NS, "{key} 的 hash tag 不一致");
        }
    }

    #[test]
    fn different_spaces_land_on_different_tags() {
        let other = "01a1fd80-a232-7287-b44d-179af2807f7d";
        assert_ne!(
            hash_tag(&services(NS)).unwrap(),
            hash_tag(&services(other)).unwrap()
        );
    }

    /// 段数固定，错拼（少一段或多一段）会立刻暴露。
    #[test]
    fn segment_counts_are_stable() {
        let count = |key: &str| key.split(':').count();
        assert_eq!(count(&services(NS)), 3);
        assert_eq!(count(&events(NS)), 3);
        assert_eq!(count(&config_events(NS)), 3);
        assert_eq!(count(&service_index(NS, "orders")), 5);
        assert_eq!(count(&instance(NS, "orders", "i-1")), 6);
    }

    fn hash_tag(key: &str) -> Option<&str> {
        let start = key.find('{')?;
        let end = key[start..].find('}')? + start;
        Some(&key[start + 1..end])
    }
}
