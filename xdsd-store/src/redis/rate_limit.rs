//! 登录失败限速，按「邮箱哈希 + 来源 IP」计数。
//!
//! ## 与账号锁的分工
//!
//! - [`crate::login_lock`] 按**账号**锁（库里 `users.locked_until`），管「这个账号
//!   被反复试」；
//! - 这里按**来源**计数（Redis），管「这个 IP 在撞库」。
//!
//! 后者不能省：撞库试的恰恰是**不存在的邮箱**，账号表里没有行，账号锁根本没有落点。
//! 反过来也一样——同一个人从一百个 IP 试一个账号，账号锁会生效但每个 IP 只留下
//! 一次失败，所以两层都要有。
//!
//! ## 键里不放明文邮箱
//!
//! 用 `sha256(email)` 的前 8 字节。计数键只用来「同样输入落进同一个桶」，
//! 不需要可读性；如果键里带明文邮箱，这份计数库本身就是用户名单的副本。
//!
//! ## Redis 不可用时放行
//!
//! 限速是**降低撞库速度**的手段，不是唯一防线（还有账号锁、强口令、管理面不暴露
//! 公网）。Redis 挂掉时拒绝一切登录会让控制面彻底进不去，比被撞库更糟，所以
//! 调用方应当 fail open 并记告警与指标。
//!
//! ## 计数口径
//!
//! 窗口从**第一次失败**起算 15 分钟，窗口内累计 5 次就锁；锁定时把剩余时间重置成
//! 完整的 15 分钟，而不是「跟着窗口一起过期」——否则在第 14 分钟触发的锁只剩 1 分钟。
//! 成功登录清零。

use std::fmt::Write as _;
use std::net::IpAddr;
use std::sync::LazyLock;

use redis::aio::ConnectionManager;
use redis::{AsyncCommands, Client, RedisResult, Script};
use sha2::{Digest, Sha256};

use crate::redis::keys;

/// 计数窗口（秒），从第一次失败起算。
pub const WINDOW_SECS: i64 = 900;

/// 窗口内允许的失败次数。
pub const MAX_FAILURES: i64 = 5;

/// 触发后的锁定时间（秒）。
pub const BLOCK_SECS: i64 = 900;

/// 这个来源正处于限速中，`retry_secs` 是剩余秒数。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Blocked {
    pub retry_secs: i64,
}

/// 记一次失败：加一、首次设窗口、到达阈值则把窗口延长成完整锁定时长。
///
/// 三件事必须在一条脚本里做完。分成 `INCR` + `EXPIRE` 两步的话，进程在中间退出
/// 会留下一个**永不过期**的计数键——那个来源就被永久挡在门外了。
static RECORD: LazyLock<Script> = LazyLock::new(|| {
    Script::new(
        r#"
local count = redis.call('INCR', KEYS[1])
local ttl = redis.call('TTL', KEYS[1])
if count == 1 or ttl < 0 then
    redis.call('EXPIRE', KEYS[1], ARGV[1])
    ttl = tonumber(ARGV[1])
end
if count >= tonumber(ARGV[2]) then
    redis.call('EXPIRE', KEYS[1], ARGV[3])
    return {1, tonumber(ARGV[3])}
end
return {0, ttl}
"#,
    )
});

/// 限速器。持一条 multiplexed 连接，可跨任务共享。
#[derive(Clone)]
pub struct Limiter {
    conn: ConnectionManager,
}

impl Limiter {
    pub async fn connect(url: &str) -> RedisResult<Self> {
        let client = Client::open(url)?;
        Ok(Self {
            conn: client.get_connection_manager().await?,
        })
    }

    /// 这个「邮箱 + 来源」现在被挡着吗？挡着返回剩余秒数。
    ///
    /// 只读，不改计数：被挡住期间不该继续累计，否则一次合法的重试会把锁越拖越久。
    pub async fn check(&self, email: &str, source: Option<IpAddr>) -> RedisResult<Option<Blocked>> {
        let mut conn = self.conn.clone();
        let key = keys::login_failures(&tag(email), &source_key(source));

        let count: Option<i64> = conn.get(&key).await?;
        if count.unwrap_or(0) < MAX_FAILURES {
            return Ok(None);
        }
        let ttl: i64 = redis::cmd("TTL").arg(&key).query_async(&mut conn).await?;
        Ok((ttl > 0).then_some(Blocked { retry_secs: ttl }))
    }

    /// 记一次失败；返回 `Some` 表示**这一次**触发了限速。
    pub async fn record(
        &self,
        email: &str,
        source: Option<IpAddr>,
    ) -> RedisResult<Option<Blocked>> {
        let mut conn = self.conn.clone();
        let key = keys::login_failures(&tag(email), &source_key(source));
        let (blocked, ttl): (i64, i64) = RECORD
            .key(key)
            .arg(WINDOW_SECS)
            .arg(MAX_FAILURES)
            .arg(BLOCK_SECS)
            .invoke_async(&mut conn)
            .await?;
        Ok((blocked == 1).then_some(Blocked { retry_secs: ttl }))
    }

    /// 登录成功：清零。
    ///
    /// 写失败由调用方决定是告警还是忽略——它只影响「下一次失败要从几次开始数」。
    pub async fn clear(&self, email: &str, source: Option<IpAddr>) -> RedisResult<()> {
        let mut conn = self.conn.clone();
        let key = keys::login_failures(&tag(email), &source_key(source));
        let _: i64 = conn.del(&key).await?;
        Ok(())
    }
}

/// 邮箱指纹：`sha256(小写去空白)` 的前 8 字节，16 位十六进制。
///
/// 大小写与首尾空白先归一，否则 `A@x.com` 和 `a@x.com ` 会各占一个桶，限速形同虚设。
fn tag(email: &str) -> String {
    let digest = Sha256::digest(email.trim().to_lowercase().as_bytes());
    let mut out = String::with_capacity(16);
    for byte in &digest[..8] {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

/// 来源段。认不出来源时归到 `unknown`——总比不限速强，且不会因为缺 IP 就跳过。
fn source_key(source: Option<IpAddr>) -> String {
    source.map_or_else(|| "unknown".to_string(), |ip| ip.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    const EMAIL: &str = "victim@example.test";

    fn ip(raw: &str) -> Option<IpAddr> {
        Some(raw.parse().expect("合法 IP"))
    }

    async fn limiter() -> Limiter {
        let url = std::env::var("REDIS_URL").expect("测试需要 REDIS_URL");
        Limiter::connect(&url).await.expect("连接 Redis 失败")
    }

    /// 邮箱指纹：定长十六进制、大小写与首尾空白归一、不同邮箱不同桶。
    #[test]
    fn tag_is_stable_and_normalised() {
        let base = tag(EMAIL);
        assert_eq!(base.len(), 16, "{base}");
        assert!(base.chars().all(|c| c.is_ascii_hexdigit()), "{base}");

        assert_eq!(tag("  VICTIM@Example.TEST "), base);
        assert_ne!(tag("other@example.test"), base);
        // 指纹不能把原文带出来
        assert!(!base.contains("victim"), "{base}");
    }

    #[test]
    fn source_falls_back_to_unknown() {
        assert_eq!(source_key(None), "unknown");
        assert_eq!(source_key(ip("10.0.0.7")), "10.0.0.7");
    }

    /// 键里不能出现明文邮箱（计数库不能变成用户名单）。
    #[test]
    fn key_never_contains_the_email() {
        let key = keys::login_failures(&tag(EMAIL), &source_key(ip("10.0.0.7")));
        assert!(!key.contains("victim"), "{key}");
        assert!(!key.contains("example.test"), "{key}");
        assert!(key.starts_with("xdsd:login-fail:"), "{key}");
    }

    /// 真 Redis：数到阈值才挡，挡住后 `check` 给出剩余时间，清零后放行。
    #[tokio::test]
    async fn blocks_only_after_the_threshold_and_clears_on_success() {
        let limiter = limiter().await;
        let email = format!("t-rate-{}@example.test", std::process::id());
        let source = ip("192.0.2.44");
        limiter.clear(&email, source).await.expect("清理失败");

        for attempt in 1..MAX_FAILURES {
            let blocked = limiter.record(&email, source).await.expect("计数失败");
            assert!(blocked.is_none(), "第 {attempt} 次不该触发");
            assert!(
                limiter
                    .check(&email, source)
                    .await
                    .expect("查询失败")
                    .is_none(),
                "第 {attempt} 次后不该被挡"
            );
        }

        let blocked = limiter
            .record(&email, source)
            .await
            .expect("计数失败")
            .expect("第 5 次应触发");
        assert_eq!(blocked.retry_secs, BLOCK_SECS, "锁定时长应是完整窗口");

        let current = limiter
            .check(&email, source)
            .await
            .expect("查询失败")
            .expect("应处于限速中");
        assert!(
            current.retry_secs > BLOCK_SECS - 5,
            "剩余时间应接近锁定时长，实际 {}",
            current.retry_secs
        );

        limiter.clear(&email, source).await.expect("清零失败");
        assert!(
            limiter
                .check(&email, source)
                .await
                .expect("查询失败")
                .is_none(),
            "清零后应放行"
        );
    }

    /// 不同来源各算各的：一个 IP 被锁不影响同一账号的另一个 IP。
    #[tokio::test]
    async fn different_sources_are_counted_separately() {
        let limiter = limiter().await;
        let email = format!("t-rate-src-{}@example.test", std::process::id());
        let busy = ip("192.0.2.51");
        let quiet = ip("192.0.2.52");
        limiter.clear(&email, busy).await.expect("清理失败");
        limiter.clear(&email, quiet).await.expect("清理失败");

        for _ in 0..MAX_FAILURES {
            limiter.record(&email, busy).await.expect("计数失败");
        }
        assert!(
            limiter
                .check(&email, busy)
                .await
                .expect("查询失败")
                .is_some()
        );
        assert!(
            limiter
                .check(&email, quiet)
                .await
                .expect("查询失败")
                .is_none(),
            "另一个来源不该受影响"
        );

        limiter.clear(&email, busy).await.expect("清理失败");
    }
}
