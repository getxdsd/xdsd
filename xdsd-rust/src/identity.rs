//! 实例身份的推荐来源。
//!
//! `instance_key` 是「同一个实例重启前后不该变」的那个值。各环境的稳定来源不一样：
//!
//! - 裸机 / 虚机：hostname 稳定，但**同一台机器上跑多个实例就撞了**
//! - 容器：`HOSTNAME` 是 Pod 名，容器重建才换（滚动更新换新 Pod，正是新实例）
//! - StatefulSet：Pod 名带序号，稳定，是最理想的来源
//!
//! 所以默认值是 `hostname-port`，而不是单独的 hostname：同一台机器上起两个进程监听
//! 不同端口，靠端口才能区分开；少了它，两边会抢同一个 Redis 键，互相覆盖。
//!
//! **不落盘、不生成随机值**：hostname 在容器生命周期内本来就稳定，进程重启读到的
//! 还是它；容器重建本该是新实例。真需要「随机但持久」的身份，那是显式配置的活，
//! 不该由 SDK 猜。

/// 显式指定身份的变量名。
pub const ENV_INSTANCE_KEY: &str = "XDSD_INSTANCE_KEY";

/// 推荐的实例身份（不含端口）。
///
/// 顺序：`XDSD_INSTANCE_KEY` → hostname。取不到返回空串，注册时控制面会明确报
/// 「instance_key 必填」——那比悄悄注册成一个随机身份好。
///
/// 需要区分同机多实例时用 [`get_instance_key_for`]，它会带上端口。
pub fn get_instance_key() -> String {
    if let Some(value) = explicit() {
        return value;
    }
    hostname()
}

/// 按 endpoint 推导的实例身份：`hostname-port`。
///
/// 端口取自 `endpoint`（`host:port`）——这是调用方唯一确定、且同一台机器上能区分
/// 两个进程的信息。显式给了 `XDSD_INSTANCE_KEY` 时原样返回，不拼端口。
///
/// `endpoint` 的端口解析不出来（IPv6 字面量、缺端口）时退回纯 hostname。
pub fn get_instance_key_for(endpoint: &str) -> String {
    if let Some(value) = explicit() {
        return value;
    }
    let host = hostname();
    if host.is_empty() {
        return host;
    }
    match port_of(endpoint) {
        Some(port) => with_port(&host, port),
        None => host,
    }
}

/// 从 `host:port` 里取端口。只认最后一段全是数字的情况，避免把 IPv6 的
/// `[::1]:8080` 解成 `::1]`。
fn port_of(endpoint: &str) -> Option<u16> {
    let raw = endpoint.rsplit(':').next()?.trim();
    if raw.is_empty() || !raw.chars().all(|c| c.is_ascii_digit()) {
        return None;
    }
    raw.parse::<u16>().ok()
}

/// 拼 `host-port`，并保证不超过控制面的 64 字符上限。
///
/// 超长时**截 hostname 而不是截端口**：端口才是区分同机多实例的那一位，截掉它
/// 就等于让两个进程撞键。hostname 是 ASCII，按字节切不会破 UTF-8。
fn with_port(host: &str, port: u16) -> String {
    let suffix = format!("-{port}");
    let max_host = 64usize.saturating_sub(suffix.len());
    if host.len() > max_host {
        format!("{}{suffix}", &host[..max_host])
    } else {
        format!("{host}{suffix}")
    }
}

fn explicit() -> Option<String> {
    let value = std::env::var(ENV_INSTANCE_KEY).ok()?;
    let trimmed = value.trim().to_string();
    is_valid(&trimmed).then_some(trimmed)
}

/// 宿主名。先看 `HOSTNAME`（容器里一定有），再看 `/proc`（裸机常见）。
fn hostname() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .or_else(|| {
            std::fs::read_to_string("/proc/sys/kernel/hostname")
                .ok()
                .map(|value| value.trim().to_owned())
        })
        .map(|value| sanitize(&value))
        .unwrap_or_default()
}

/// hostname 理论上就是 `[a-z0-9.-]`，但见过带下划线和大小写的实现；冒号、空格、
/// 斜杠必须挡掉——它们会破坏 Redis 键结构。
fn sanitize(value: &str) -> String {
    let cleaned: String = value
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    cleaned.chars().take(64).collect()
}

/// 与控制面的校验规则一致：`[A-Za-z0-9._-]{1,64}`。
fn is_valid(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 64
        && value
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn port_distinguishes_instances_on_one_host() {
        let a = with_port("worker", 8080);
        let b = with_port("worker", 9090);
        assert_ne!(a, b);
        assert_eq!(a, "worker-8080");
    }

    #[test]
    fn long_host_keeps_the_port() {
        let host = "a".repeat(63);
        let key = with_port(&host, 65535);
        assert_eq!(key.len(), 64, "{key}");
        assert!(key.ends_with("-65535"), "端口必须保留：{key}");
    }

    #[test]
    fn parses_port_but_not_ipv6_colons() {
        assert_eq!(port_of("10.0.0.1:8080"), Some(8080));
        // IPv6 的剩余部分也是「最后一段数字」，取到端口是对的；host 不参与拼接
        assert_eq!(port_of("[::1]:9090"), Some(9090));
        assert_eq!(port_of("10.0.0.1"), None);
    }

    #[test]
    fn sanitizes_hostile_hostnames() {
        assert_eq!(sanitize("pod a:b"), "pod-a-b");
        assert!(is_valid(&sanitize("pod a:b")));
    }
}
