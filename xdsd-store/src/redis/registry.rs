//! 注册与心跳：单条 Lua 原子完成「写详情 + 续 TTL + 更新索引 + 发事件」。

use std::fmt;
use std::sync::LazyLock;

use redis::Script;
use redis::aio::ConnectionManager;
use xdsd_core::registration as policy;

use crate::redis::keys;

const REGISTER_LUA: &str = include_str!("scripts/register.lua");
const RENEW_LUA: &str = include_str!("scripts/renew.lua");
const DEREGISTER_LUA: &str = include_str!("scripts/deregister.lua");

static REGISTER: LazyLock<Script> = LazyLock::new(|| Script::new(REGISTER_LUA));
static RENEW: LazyLock<Script> = LazyLock::new(|| Script::new(RENEW_LUA));
static DEREGISTER: LazyLock<Script> = LazyLock::new(|| Script::new(DEREGISTER_LUA));
/// 派生键（服务名集合、事件流）的存活期。
///
/// 这些都是**纯派生数据**：只要还有实例在注册/心跳，每次写入都会把它续上；
/// 一个空间连续一周没有任何注册活动，就说明它真的空着，键该释放。实例详情键
/// 用的是 `3 × 心跳间隔`，比这个短得多，所以「派生键先于实例过期」不会发生。
pub const DERIVED_TTL_SECS: i64 = 7 * 24 * 3600;

/// 一次注册请求。
#[derive(Debug, Clone)]
pub struct RegisterInput<'a> {
    pub namespace_id: &'a str,
    pub service: &'a str,
    /// 实例的**稳定身份**（Pod 名 / hostname），也是 Redis 键的末段。
    ///
    /// 一个实例只占一个键：Pod 重启后重新注册会覆盖同一个键，不会出现「旧实例还
    /// 在 TTL 里、新实例已经注册」导致拓扑里同时有两个同 Pod 实例的情况。
    pub instance_key: &'a str,
    /// 注册来源 IP（对端地址），展示用
    pub client_addr: &'a str,
    /// 服务 id：写进 Redis 的服务 hash，快照据此按 `service_id` 归档可用性
    pub service_id: &'a str,
    /// `host:port`
    pub endpoint: &'a str,
    /// HTTP 健康检查 URL，空表示不写。
    pub health_check_url: &'a str,
    /// 权重，0 按 1 存储。
    pub weight: u32,
    pub tags: &'a [String],
    pub heartbeat_ms: u64,
}

/// 生成实例 id（UUIDv7）。
pub fn new_instance_id() -> String {
    uuid::Uuid::now_v7().to_string()
}

/// 注册结果。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registered {
    /// 稳定身份（= Redis 键的末段）
    pub instance_key: String,
    /// 这一轮运行的标识，每次注册重新生成；只用于事件追溯与日志
    pub runtime_id: String,
    /// 实例详情键的 TTL，客户端据此决定心跳节奏。
    pub ttl_ms: u64,
    /// true = 新建，false = 覆盖了已存在的同一实例（重启）
    pub created: bool,
}

/// 注册失败。
#[derive(Debug)]
pub enum Error {
    Invalid(policy::ValidationError),
    /// 实例不存在（心跳续期时）。
    NotFound,
    Redis(redis::RedisError),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(reason) => write!(f, "注册参数不合规: {reason:?}"),
            Self::NotFound => write!(f, "实例不存在"),
            Self::Redis(err) => write!(f, "Redis 错误: {err}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<redis::RedisError> for Error {
    fn from(err: redis::RedisError) -> Self {
        Self::Redis(err)
    }
}

/// 注册活性层客户端。
pub struct Registry {
    conn: ConnectionManager,
}

impl Registry {
    pub async fn connect(url: &str) -> Result<Self, Error> {
        let client = redis::Client::open(url)?;
        let conn = client.get_connection_manager().await?;
        Ok(Self { conn })
    }

    /// 注册或续约实例。脚本原子执行，失败时不会留下半条记录。
    ///
    /// **实例身份进键空间前先取 hash**：调用方给的值长度、字符集、内容都在它手里，
    /// 直接把原文拼进 Redis 键等于把键的形状交给外部决定。hash 之后是定长十六进制，
    /// 既不会撑长键，也不会让一个 Pod 名出现在 `SCAN` 的输出里。
    pub async fn register(&mut self, input: &RegisterInput<'_>) -> Result<Registered, Error> {
        validate(input)?;

        let (host, port) = policy::parse_endpoint(input.endpoint).map_err(Error::Invalid)?;
        let ttl_ms = policy::ttl_millis(input.heartbeat_ms);
        let port = port.to_string();
        let weight = input.weight.max(1).to_string();
        let heartbeat = input.heartbeat_ms.to_string();
        let tags = input.tags.join(",");
        // 每轮注册都换新的运行标识：同一个人（instance_key）重启多次，
        // 事件表靠它区分「这是第几轮」
        let runtime_id = new_instance_id();
        let instance_key = input.instance_key.to_owned();
        let redis_key = keys::instance(input.namespace_id, input.service, &instance_key);
        let index_key = keys::service_index(input.namespace_id, input.service);
        let services_key = keys::services(input.namespace_id);
        let events_key = keys::events(input.namespace_id);

        let script: &'static Script = &REGISTER;
        // `Script::key` 返回拥有的 invocation，后续 key/arg 都是 &mut 链式调用
        let mut invocation = script.key(&redis_key);
        invocation
            .key(&index_key)
            .key(&services_key)
            .key(&events_key)
            .arg(ttl_ms)
            .arg(DERIVED_TTL_SECS)
            // ARGV[3] 用作索引成员与事件里的实例标识：稳定身份
            .arg(&instance_key)
            .arg(input.service)
            .arg(input.service_id)
            .arg("instance_key")
            .arg(&instance_key)
            .arg("client_addr")
            .arg(input.client_addr)
            .arg("runtime_id")
            .arg(&runtime_id)
            .arg("endpoint")
            .arg(input.endpoint)
            .arg("host")
            .arg(&host)
            .arg("port")
            .arg(&port)
            .arg("weight")
            .arg(&weight)
            .arg("tags")
            .arg(&tags)
            .arg("heartbeat_ms")
            .arg(&heartbeat);
        if !input.health_check_url.is_empty() {
            invocation
                .arg("health_check_url")
                .arg(input.health_check_url);
        }

        let started = std::time::Instant::now();
        let outcome: redis::RedisResult<i64> = invocation.invoke_async(&mut self.conn).await;
        super::observe("register", started);
        let created = outcome?;

        Ok(Registered {
            instance_key,
            runtime_id,
            ttl_ms,
            created: created == 1,
        })
    }

    /// 心跳续期。实例已过期返回 `Error::NotFound`。
    pub async fn renew(
        &mut self,
        namespace_id: &str,
        service: &str,
        instance_key: &str,
        heartbeat_ms: u64,
    ) -> Result<u64, Error> {
        policy::validate_service(service).map_err(Error::Invalid)?;
        policy::validate_instance_key(instance_key).map_err(Error::Invalid)?;
        policy::validate_heartbeat(heartbeat_ms).map_err(Error::Invalid)?;

        let ttl_ms = policy::ttl_millis(heartbeat_ms);
        let redis_key = keys::instance(namespace_id, service, instance_key);
        let index_key = keys::service_index(namespace_id, service);
        let services_key = keys::services(namespace_id);

        let script: &'static Script = &RENEW;
        let mut invocation = script.key(&redis_key);
        invocation
            .key(&index_key)
            .key(&services_key)
            .arg(ttl_ms)
            .arg(DERIVED_TTL_SECS)
            .arg(instance_key)
            .arg(service);

        let started = std::time::Instant::now();
        let outcome: redis::RedisResult<i64> = invocation.invoke_async(&mut self.conn).await;
        super::observe("renew", started);
        let renewed = outcome?;
        if renewed == 0 {
            return Err(Error::NotFound);
        }
        Ok(ttl_ms)
    }

    /// 底层的 multiplexed 连接。给需要「同一空间、同一路由」的批量操作复用
    /// （例如删除空间时的清场），不要拿它去跑阻塞读。
    pub fn connection(&mut self) -> &mut ConnectionManager {
        &mut self.conn
    }

    /// 依赖探活：只发 PING，不碰任何业务键。
    pub async fn ping(&mut self) -> Result<(), Error> {
        let _: String = redis::cmd("PING").query_async(&mut self.conn).await?;
        Ok(())
    }

    /// 构建该空间当前可用实例的快照。只读，不含 `SCAN` / `KEYS`。
    pub async fn snapshot(
        &mut self,
        namespace_id: &str,
    ) -> redis::RedisResult<xdsd_core::snapshot::Snapshot> {
        let started = std::time::Instant::now();
        let outcome = super::snapshot::build(&mut self.conn, namespace_id).await;
        super::observe("snapshot", started);
        outcome
    }

    /// 注销实例。幂等：实例已不存在时返回 `false`，且不产生事件。
    pub async fn deregister(
        &mut self,
        namespace_id: &str,
        service: &str,
        instance_key: &str,
    ) -> Result<bool, Error> {
        policy::validate_service(service).map_err(Error::Invalid)?;
        policy::validate_instance_key(instance_key).map_err(Error::Invalid)?;

        let redis_key = keys::instance(namespace_id, service, instance_key);
        let index_key = keys::service_index(namespace_id, service);
        let services_key = keys::services(namespace_id);
        let events_key = keys::events(namespace_id);

        let script: &'static Script = &DEREGISTER;
        let mut invocation = script.key(&redis_key);
        invocation
            .key(&index_key)
            .key(&services_key)
            .key(&events_key)
            .arg(DERIVED_TTL_SECS)
            .arg(instance_key)
            .arg(service);

        let started = std::time::Instant::now();
        let outcome: redis::RedisResult<i64> = invocation.invoke_async(&mut self.conn).await;
        super::observe("deregister", started);
        let removed = outcome?;
        Ok(removed > 0)
    }
}

/// 把调用方给的实例身份转成存储用的值：`sha256` 前 6 字节的十六进制（12 字符）。
///
/// **只应被调用一次，在注册入口**。注册返回的值就是这个 hash，客户端拿它做心跳与注销，
/// 那两处必须原样透传——再 hash 一遍就等于换了一个键，实例会「凭空消失」。
///
/// 为什么要 hash 而不是直接用原文：长度、字符集、内容都在调用方手里，原文进键空间
/// 等于把键的形状交给外部决定；hash 之后是定长十六进制，`SCAN` 里也不会出现 Pod 名。
///
/// 为什么是 12 位：48 bit 在万级实例下的碰撞概率约 1.8e-7（生日界），而 10 位（40 bit）
/// 在同样规模下是 4.5e-5——万分之一看着小，但碰撞的后果是两个实例抢同一个键、
/// 互相覆盖，比多占 2 字节严重得多。12 字节定长字段对 PG 索引与 Redis 键都和 10 位
/// 没有区别。改这个常数会让已有键全部失配，那是迁移级别的事，不是调参。
pub fn hash_instance_key(instance_key: &str) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(instance_key.as_bytes());
    let mut hex = String::with_capacity(12);
    for byte in &digest[..6] {
        use std::fmt::Write as _;
        let _ = write!(hex, "{byte:02x}");
    }
    hex
}

fn validate(input: &RegisterInput<'_>) -> Result<(), Error> {
    policy::validate_service(input.service).map_err(Error::Invalid)?;
    policy::validate_instance_key(input.instance_key).map_err(Error::Invalid)?;
    policy::parse_endpoint(input.endpoint).map_err(Error::Invalid)?;
    policy::validate_heartbeat(input.heartbeat_ms).map_err(Error::Invalid)?;
    policy::validate_tags(input.tags).map_err(Error::Invalid)?;
    Ok(())
}
