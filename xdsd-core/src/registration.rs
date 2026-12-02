//! 注册入参校验与 TTL 策略。

/// TTL 是心跳间隔的倍数：容忍连续两次心跳丢失。
pub const TTL_MULTIPLIER: u64 = 3;

/// 心跳间隔下限，防止客户端用极小间隔把 Redis 打爆。
pub const MIN_HEARTBEAT_MS: u64 = 1_000;
/// 心跳间隔上限，防止实例在 Redis 里赖着不走。
pub const MAX_HEARTBEAT_MS: u64 = 300_000;

/// 实例详情的 TTL。
pub const fn ttl_millis(heartbeat_ms: u64) -> u64 {
    heartbeat_ms.saturating_mul(TTL_MULTIPLIER)
}

/// 注册入参不合规。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ValidationError {
    ServiceName,
    InstanceId,
    Host,
    Port,
    Heartbeat,
    Tag,
}

/// 解析 `host:port`。IPv6 需写成 `[::1]:8080`。
pub fn parse_endpoint(endpoint: &str) -> Result<(String, u16), ValidationError> {
    let (host, port) = endpoint.rsplit_once(':').ok_or(ValidationError::Host)?;
    let port: u16 = port.parse().map_err(|_| ValidationError::Port)?;
    validate_endpoint(host, port)?;
    Ok((host.to_owned(), port))
}

/// 标签：非空、不含逗号（存储时按逗号拼接）。
pub fn validate_tags(tags: &[String]) -> Result<(), ValidationError> {
    for tag in tags {
        if tag.trim().is_empty() || tag.contains(',') {
            return Err(ValidationError::Tag);
        }
    }
    Ok(())
}

/// 服务名：`[A-Za-z0-9._-]{1,64}`，不能含键分隔符或花括号。
pub fn validate_service(name: &str) -> Result<(), ValidationError> {
    if name.is_empty() || name.len() > 64 {
        return Err(ValidationError::ServiceName);
    }
    let ok = name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(ValidationError::ServiceName)
    }
}

/// 实例身份（`instance_key`）：`[A-Za-z0-9._-]{1,64}`。
///
/// 它同时是 Redis 键的末段，所以用**白名单**而不是「挡掉几个危险字符」：黑名单永远
/// 会漏（`@`、`#`、`%`、全角字符都能过），而白名单就是全部可能性。这条规则与服务名
/// 一致，因为两者最后都落在同一个键空间里。
///
/// 收成这么窄也意味着**不需要对键做哈希**：长度上限 64、字符集可控，键长固定在
/// 一百多字节，`SCAN` 时还能直接认出是哪个 Pod——哈希会毁掉这两点，换来一个用不到
/// 的定长。
pub fn validate_instance_key(instance_key: &str) -> Result<(), ValidationError> {
    if instance_key.is_empty() || instance_key.len() > 64 {
        return Err(ValidationError::InstanceId);
    }
    let ok = instance_key
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'));
    if ok {
        Ok(())
    } else {
        Err(ValidationError::InstanceId)
    }
}

/// 端点：主机非空、端口非 0。
pub fn validate_endpoint(host: &str, port: u16) -> Result<(), ValidationError> {
    if host.trim().is_empty() {
        return Err(ValidationError::Host);
    }
    if port == 0 {
        return Err(ValidationError::Port);
    }
    Ok(())
}

/// 心跳间隔必须落在 `[MIN_HEARTBEAT_MS, MAX_HEARTBEAT_MS]`。
pub fn validate_heartbeat(heartbeat_ms: u64) -> Result<(), ValidationError> {
    if !(MIN_HEARTBEAT_MS..=MAX_HEARTBEAT_MS).contains(&heartbeat_ms) {
        return Err(ValidationError::Heartbeat);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ttl_is_three_heartbeats() {
        assert_eq!(ttl_millis(1_000), 3_000);
        assert_eq!(ttl_millis(30_000), 90_000);
    }

    #[test]
    fn ttl_saturates_instead_of_overflowing() {
        assert_eq!(ttl_millis(u64::MAX), u64::MAX);
    }

    #[test]
    fn accepts_valid_service_names() {
        for name in ["orders", "a", "svc.v1", "my_service-1", &"x".repeat(64)] {
            assert_eq!(validate_service(name), Ok(()), "{name} 应当合法");
        }
    }

    #[test]
    fn rejects_invalid_service_names() {
        assert_eq!(validate_service(""), Err(ValidationError::ServiceName));
        assert_eq!(
            validate_service(&"x".repeat(65)),
            Err(ValidationError::ServiceName)
        );
        assert_eq!(validate_service("svc:1"), Err(ValidationError::ServiceName));
        assert_eq!(validate_service("svc 1"), Err(ValidationError::ServiceName));
    }

    #[test]
    fn instance_id_cannot_break_key_structure() {
        assert_eq!(validate_instance_key("i-1"), Ok(()));
        assert_eq!(
            validate_instance_key("a{b"),
            Err(ValidationError::InstanceId)
        );
        assert_eq!(
            validate_instance_key("a:b"),
            Err(ValidationError::InstanceId)
        );
        assert_eq!(validate_instance_key(""), Err(ValidationError::InstanceId));
    }

    #[test]
    fn heartbeat_bounds() {
        assert_eq!(validate_heartbeat(MIN_HEARTBEAT_MS), Ok(()));
        assert_eq!(validate_heartbeat(MAX_HEARTBEAT_MS), Ok(()));
        assert_eq!(
            validate_heartbeat(MIN_HEARTBEAT_MS - 1),
            Err(ValidationError::Heartbeat)
        );
        assert_eq!(
            validate_heartbeat(MAX_HEARTBEAT_MS + 1),
            Err(ValidationError::Heartbeat)
        );
    }

    #[test]
    fn endpoint_rules() {
        assert_eq!(validate_endpoint("10.0.0.1", 8080), Ok(()));
        assert_eq!(validate_endpoint("  ", 8080), Err(ValidationError::Host));
        assert_eq!(validate_endpoint("10.0.0.1", 0), Err(ValidationError::Port));
    }

    #[test]
    fn parses_host_port() {
        assert_eq!(
            parse_endpoint("10.0.0.1:8080"),
            Ok(("10.0.0.1".to_string(), 8080))
        );
        assert_eq!(
            parse_endpoint("[::1]:9090"),
            Ok(("[::1]".to_string(), 9090))
        );
        assert_eq!(parse_endpoint("10.0.0.1"), Err(ValidationError::Host));
        assert_eq!(parse_endpoint("10.0.0.1:0"), Err(ValidationError::Port));
        assert_eq!(parse_endpoint(":8080"), Err(ValidationError::Host));
        assert_eq!(parse_endpoint("10.0.0.1:abc"), Err(ValidationError::Port));
    }

    #[test]
    fn tag_rules() {
        assert_eq!(validate_tags(&[]), Ok(()));
        assert_eq!(validate_tags(&["a".into(), "b=c".into()]), Ok(()));
        assert_eq!(validate_tags(&["".into()]), Err(ValidationError::Tag));
        assert_eq!(validate_tags(&["a,b".into()]), Err(ValidationError::Tag));
    }
}
