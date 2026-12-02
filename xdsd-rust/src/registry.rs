//! 入网注册：把自己登记到控制面，并常驻心跳续期。
//!
//! ## 生命周期
//!
//! [`Client::register`] 的首拍是同步的——注册成功才算接入，失败直接返回错误，
//! 不留给心跳去补救。成功之后返回 [`RegistrationHandle`]，后台按服务端给的
//! `ttl_secs` 节奏续期：
//!
//! - **心跳间隔 = TTL 的一半**（至少 1 秒）。TTL 的唯一真值是服务端返回值，
//!   SDK 不自带兜底常量。
//! - **单拍失败不致命**：TTL 余量允许丢一拍，短暂重试后继续，不终止任务。
//! - **终局错误即停**：令牌吊销、参数非法、空间不存在这类「再试也一样」的
//!   错误会终止心跳，原因记入 [`RegistrationHandle::terminated`]；网络类可自愈
//!   故障则一直重试，控制面恢复后自动续上。两类由 [`Error::is_retryable`] 区分。
//! - **实例被判过期**（`NOT_FOUND`）说明控制面侧的数据已消失（TTL 到期、
//!   进程被挂起很久、空间被删后重建），原样重发注册即可恢复——同一个
//!   `instance_key` 是覆盖语义，天然幂等。
//! - **丢弃即停**：`Drop` 停心跳，实例在 TTL 到期后自然下线。要立刻摘除就调
//!   [`RegistrationHandle::deregister`]。
//!
//! 调用方必须先让自身服务就绪（端口在监听）再注册——注册成功的那一刻起，
//! 数据面就可能把流量导过来。

use std::fmt;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tonic::Code;
use xdsd_proto::registry::v1::registry_client::RegistryClient;
use xdsd_proto::registry::v1::{DeregisterRequest, HeartbeatRequest, RegisterRequest};

use crate::client::{Client, call};
use crate::error::Error;

/// 单拍心跳失败后的重试间隔。
///
/// 不直接用 TTL/2：TTL 余量足够丢一拍，短间隔重试能把「瞬时抖动」和「真的
/// 掉了」区分开，而不是等整整半个 TTL 才知道。
const HEARTBEAT_RETRY: Duration = Duration::from_secs(1);

/// 一次服务注册的描述。
///
/// [`Registration::new`] 给的是开箱即用的默认值，其余按需覆盖。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Registration {
    /// 服务名，字符集 `[A-Za-z0-9._-]{1,64}`，同一空间内唯一。
    pub service: String,
    /// 实例的可达地址 `host:port`。不能是 `0.0.0.0`——注册出去的地址必须可拨。
    pub endpoint: String,
    /// HTTP 健康检查地址（完整 URL）。留空 = 不上报。
    ///
    /// SDK 不替调用方猜：`endpoint` 是 `host:port`，对端是 HTTP、gRPC 还是裸
    /// TCP 只有调用方知道，凭空补一个 `http://` 会让控制面展示一个可能并不
    /// 存在的检查地址。
    pub health_check_url: String,
    /// 实例权重，`0` 按 `1` 处理。
    pub weight: u32,
    /// 实例标签，服务端 selector 准入与按标签寻址的依据。
    pub tags: Vec<String>,
    /// 稳定身份（Pod 名 / hostname），`[A-Za-z0-9._-]{1,64}`。
    ///
    /// 它决定实例在 Redis 里的键，**一个实例只占一个键**：同一个 Pod 重启后覆盖
    /// 同一个键，不会出现「旧实例还在 TTL 里、新实例已经注册」导致拓扑里同时有两条。
    /// 留空时服务端回落成 `host:port`——IP 不变就还是同一个实例，换个 IP 就是新实例。
    pub instance_key: String,
}

impl Registration {
    /// 只给服务和地址，其余取默认值。
    pub fn new(service: impl Into<String>, endpoint: impl Into<String>) -> Self {
        let endpoint = endpoint.into();
        // 默认 `hostname-port`：同机多实例靠端口区分，少了它会撞同一个键
        let instance_key = crate::identity::get_instance_key_for(&endpoint);
        Self {
            service: service.into(),
            endpoint,
            health_check_url: String::new(),
            weight: 1,
            tags: Vec::new(),
            instance_key,
        }
    }

    /// 指定稳定身份（Pod 名 / hostname）。
    ///
    /// 不指定时服务端会回落成 `host:port`——机器 IP 不变就还能认出是同一个实例，
    /// 重建换了 IP 就成了新实例。想跨重启追踪就显式给一个。
    pub fn with_instance_key(mut self, key: impl Into<String>) -> Self {
        self.instance_key = key.into();
        self
    }

    /// 指定权重。
    pub fn with_weight(mut self, weight: u32) -> Self {
        self.weight = weight;
        self
    }

    /// 指定标签。
    pub fn with_tags(mut self, tags: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.tags = tags.into_iter().map(Into::into).collect();
        self
    }

    /// 指定健康检查地址。
    pub fn with_health_check_url(mut self, url: impl Into<String>) -> Self {
        self.health_check_url = url.into();
        self
    }
}

/// 心跳任务共享的注册状态。
struct State {
    client: Client,
    registration: Registration,
    /// 服务端确认过的实例身份。首拍可能由服务端回落生成（`host:port`），
    /// 之后每次心跳与重注册都用它。
    instance_key: Mutex<String>,
    /// 服务端给的最新 TTL（秒），心跳间隔由它推导。
    ttl_secs: AtomicU32,
    /// 终局终止原因（心跳任务退出前写入一次）。`None` = 心跳仍在运行。
    /// 调用方经 [`RegistrationHandle::terminated`] 巡检，判断实例为什么消失。
    termination: Mutex<Option<Arc<Error>>>,
}

impl State {
    fn new(client: Client, registration: Registration) -> Self {
        let instance_key = registration.instance_key.clone();
        Self {
            client,
            registration,
            instance_key: Mutex::new(instance_key),
            ttl_secs: AtomicU32::new(0),
            termination: Mutex::new(None),
        }
    }

    fn instance_key(&self) -> String {
        match self.instance_key.lock() {
            Ok(guard) => guard.clone(),
            // 中毒只可能来自别的持有者 panic，值本身仍然有效
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn remember_instance_key(&self, key: &str) {
        if key.is_empty() {
            return;
        }
        let next = key.to_string();
        match self.instance_key.lock() {
            Ok(mut guard) => *guard = next,
            Err(poisoned) => *poisoned.into_inner() = next,
        }
    }

    fn ttl_secs(&self) -> u32 {
        self.ttl_secs.load(Ordering::Relaxed)
    }

    fn store_ttl(&self, ttl_secs: u32) {
        self.ttl_secs.store(ttl_secs, Ordering::Relaxed);
    }

    /// 记录终局终止原因。心跳任务只在退出前调用一次，之后不再有写入方。
    fn terminate(&self, error: Error) {
        let termination = Arc::new(error);
        match self.termination.lock() {
            Ok(mut guard) => *guard = Some(termination),
            // 中毒只可能来自别的持有者 panic；终止原因照记，宁可多写不丢
            Err(poisoned) => *poisoned.into_inner() = Some(termination),
        }
    }

    /// 终局终止原因；`None` 表示心跳仍在运行。
    fn terminated(&self) -> Option<Arc<Error>> {
        match self.termination.lock() {
            Ok(guard) => guard.clone(),
            Err(poisoned) => poisoned.into_inner().clone(),
        }
    }

    fn register_request(&self) -> RegisterRequest {
        RegisterRequest {
            namespace: self.client.namespace_id().to_string(),
            service: self.registration.service.clone(),
            endpoint: self.registration.endpoint.clone(),
            health_check_url: self.registration.health_check_url.clone(),
            weight: self.registration.weight,
            tags: self.registration.tags.clone(),
            instance_key: self.instance_key(),
        }
    }
}

/// 一次心跳的结果。
enum Beat {
    /// 续期成功，附带服务端给的最新 TTL。
    Renewed { ttl_secs: u32 },
    /// 实例已不存在（`NOT_FOUND`），需要重新注册。
    Expired,
}

/// 常驻注册句柄。**丢弃即停**：心跳任务结束，实例在 TTL 到期后从控制面消失。
pub struct RegistrationHandle {
    abort: tokio::task::AbortHandle,
    state: Arc<State>,
}

impl RegistrationHandle {
    /// 注册的服务名。
    pub fn service(&self) -> &str {
        &self.state.registration.service
    }

    /// 服务端确认的实例 ID。
    pub fn instance_key(&self) -> String {
        self.state.instance_key()
    }

    /// 当前 TTL（秒）。续期时服务端可能调整它，这里读到的是最新值。
    pub fn ttl_secs(&self) -> u32 {
        self.state.ttl_secs()
    }

    /// 心跳是否已因终局错误终止，返回原因。
    ///
    /// `None` 表示心跳仍在运行（或从未遇到终局错误）。令牌吊销、空间删除、
    /// 参数非法这类「再试也一样」的错误会让任务退出；实例随后在 TTL 到期
    /// 从控制面消失。换好令牌、修好参数后重新 [`Client::register`] 即恢复。
    ///
    /// 调用方应周期性巡检这里：返回 `Some` 说明这个实例已经不在拓扑里，
    /// 不处理的话故障会被 TTL 的「自然过期」掩盖成静默下线。
    pub fn terminated(&self) -> Option<Arc<Error>> {
        self.state.terminated()
    }

    /// 令牌绑定的空间 ID。
    pub fn namespace_id(&self) -> &str {
        self.state.client.namespace_id()
    }

    /// 立即注销：停掉心跳并调用 `Deregister`。
    ///
    /// 与 `Drop` 的差别是「立刻」——`Drop` 之后实例要等 TTL 到期才消失，
    /// 本方法让它马上从控制面摘除。重复调用安全。
    pub async fn deregister(&self) -> Result<(), Error> {
        self.abort.abort();
        let mut client = RegistryClient::new(self.state.client.channel().clone());
        let request = self.state.client.request(DeregisterRequest {
            namespace_id: self.state.client.namespace_id().to_string(),
            service: self.state.registration.service.clone(),
            instance_key: self.state.instance_key(),
        });
        call(
            "Registry.Deregister",
            self.state.client.request_timeout(),
            client.deregister(request),
        )
        .await?;
        Ok(())
    }
}

impl Drop for RegistrationHandle {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

impl fmt::Debug for RegistrationHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RegistrationHandle")
            .field("service", &self.state.registration.service)
            .field("instance_key", &self.state.instance_key())
            .field("namespace_id", &self.state.client.namespace_id())
            .field("ttl_secs", &self.state.ttl_secs())
            .field("terminated", &self.state.terminated())
            .finish()
    }
}

impl Client {
    /// 注册本进程实例并开始常驻心跳。
    ///
    /// 首拍注册失败直接返回错误（不重试）；成功之后的中断由后台任务自己收敛。
    pub async fn register(&self, registration: Registration) -> Result<RegistrationHandle, Error> {
        let state = Arc::new(State::new(self.clone(), registration));

        let mut client = RegistryClient::new(self.channel().clone());
        let request = self.request(state.register_request());
        let response = call(
            "Registry.Register",
            self.request_timeout(),
            client.register(request),
        )
        .await?;

        state.remember_instance_key(&response.instance_key);
        state.store_ttl(response.ttl_secs);

        tracing::info!(
            namespace_id = %self.namespace_id(),
            namespace_name = %self.namespace_name(),
            service = %state.registration.service,
            endpoint = %state.registration.endpoint,
            instance_key = %state.instance_key(),
            ttl_secs = state.ttl_secs(),
            "实例已注册"
        );

        let task_state = state.clone();
        let task = tokio::spawn(async move {
            heartbeat_loop(task_state).await;
        });

        Ok(RegistrationHandle {
            abort: task.abort_handle(),
            state,
        })
    }
}

/// 一次心跳失败的处置，由 [`action_on`] 按错误分类给出。
enum Action {
    /// 可自愈故障：等一拍再试（[`HEARTBEAT_RETRY`]）。
    Retry,
    /// 终局错误：重试不会改变结果，终止心跳任务。
    Terminate,
}

/// 按错误分类决定处置：可自愈的重试，终局的终止。
///
/// 网络抖动、控制面重启属于前者——**永远重试**，控制面恢复后自动续上；
/// 令牌吊销、参数非法、空间不存在属于后者——重试一万次也是同一个答案，
/// 只会把 RPC 与日志刷成噪声。
fn action_on(error: &Error) -> Action {
    if error.is_retryable() {
        Action::Retry
    } else {
        Action::Terminate
    }
}

/// 终局终止心跳：打一条 error 说明实例为什么即将下线，原因记入
/// [`State::termination`] 供 [`RegistrationHandle::terminated`] 巡检。
fn terminate_with(state: &State, error: Error) {
    tracing::error!(
        service = %state.registration.service,
        instance_key = %state.instance_key(),
        error = %error,
        "心跳任务终止：这类错误重试不会变好，实例将在 TTL 到期后从控制面消失（修复后重新 register 即恢复）"
    );
    state.terminate(error);
}

/// 心跳循环。
///
/// 每轮只 `sleep` 一次，时长由上一拍的结果决定。不要写成「顶部 sleep(interval)
/// 加上失败分支再 sleep(retry)」——那样失败后实际间隔是两者之和，超过 TTL 余量，
/// 丢一拍就必然过期。
async fn heartbeat_loop(state: Arc<State>) {
    tokio::time::sleep(interval(state.ttl_secs())).await;

    loop {
        let delay = match beat(&state).await {
            Ok(Beat::Renewed { ttl_secs }) => {
                state.store_ttl(ttl_secs);
                tracing::debug!(
                    service = %state.registration.service,
                    instance_key = %state.instance_key(),
                    ttl_secs,
                    "心跳续期"
                );
                interval(ttl_secs)
            }
            Ok(Beat::Expired) => {
                tracing::warn!(
                    service = %state.registration.service,
                    instance_key = %state.instance_key(),
                    "实例已不在控制面，重新注册"
                );
                match re_register(&state).await {
                    Ok(ttl_secs) => {
                        state.store_ttl(ttl_secs);
                        interval(ttl_secs)
                    }
                    Err(error) => match action_on(&error) {
                        Action::Retry => {
                            tracing::warn!(error = %error, "重新注册失败，稍后重试");
                            HEARTBEAT_RETRY
                        }
                        Action::Terminate => {
                            terminate_with(&state, error);
                            return;
                        }
                    },
                }
            }
            Err(error) => match action_on(&error) {
                Action::Retry => {
                    tracing::warn!(error = %error, "心跳失败，稍后重试");
                    HEARTBEAT_RETRY
                }
                Action::Terminate => {
                    terminate_with(&state, error);
                    return;
                }
            },
        };
        tokio::time::sleep(delay).await;
    }
}

/// 发一拍心跳。
async fn beat(state: &State) -> Result<Beat, Error> {
    let mut client = RegistryClient::new(state.client.channel().clone());
    let request = state.client.request(HeartbeatRequest {
        namespace_id: state.client.namespace_id().to_string(),
        service: state.registration.service.clone(),
        instance_key: state.instance_key(),
    });

    match call(
        "Registry.Heartbeat",
        state.client.request_timeout(),
        client.heartbeat(request),
    )
    .await
    {
        Ok(response) => Ok(Beat::Renewed {
            ttl_secs: response.ttl_secs,
        }),
        // 服务端说实例不存在了：这是「需要重新注册」的信号，不是故障
        Err(Error::Rpc { source, .. }) if source.code() == Code::NotFound => Ok(Beat::Expired),
        Err(error) => Err(error),
    }
}

/// 原样重发注册。实例 ID 已回填，服务端按覆盖处理，结果与首次注册等价。
async fn re_register(state: &State) -> Result<u32, Error> {
    let mut client = RegistryClient::new(state.client.channel().clone());
    let request = state.client.request(state.register_request());
    let response = call(
        "Registry.Register",
        state.client.request_timeout(),
        client.register(request),
    )
    .await?;

    state.remember_instance_key(&response.instance_key);
    tracing::info!(
        service = %state.registration.service,
        instance_key = %state.instance_key(),
        ttl_secs = response.ttl_secs,
        "实例已重新注册"
    );
    Ok(response.ttl_secs)
}

/// TTL → 心跳间隔：一半，至少 1 秒。
///
/// `ttl = 0` 意味着服务端没给出有效租约，按 1 秒快速续期——而不是用本地假值
/// 掩盖契约被破坏。
fn interval(ttl_secs: u32) -> Duration {
    Duration::from_secs(u64::from(ttl_secs / 2).max(1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use tonic::Code;

    fn rpc_error(code: Code) -> Error {
        Error::Rpc {
            rpc: "Registry.Heartbeat",
            source: tonic::Status::new(code, "boom"),
        }
    }

    /// 心跳失败处置的完整口径：分类来自 `is_retryable`，这里只守「分类落地」——
    /// 网络类重试、终局类停。谁改了分类或处置映射，这条先红。
    #[test]
    fn heartbeat_failures_are_classified_for_termination() {
        // 网络与暂时故障：永远重试（控制面恢复后自动续上）
        for code in [Code::Unavailable, Code::DeadlineExceeded, Code::Internal] {
            assert!(
                matches!(action_on(&rpc_error(code)), Action::Retry),
                "{code:?} 不该终止心跳"
            );
        }
        // 终局错误：重试不会变好，停下并上报
        for code in [
            Code::Unauthenticated,
            Code::PermissionDenied,
            Code::InvalidArgument,
        ] {
            assert!(
                matches!(action_on(&rpc_error(code)), Action::Terminate),
                "{code:?} 该终止心跳"
            );
        }
    }

    /// 终止原因必须能被调用方读到：`terminated()` 从「心跳仍在跑」到「已终止」
    /// 的状态转移是这条修复的对外契约。
    #[tokio::test]
    async fn termination_is_recorded_and_queryable() {
        let state = State::new(
            crate::client::test_client(Some("abc")),
            Registration::new("orders", "10.0.0.1:8080"),
        );
        assert!(state.terminated().is_none(), "初始没有终止原因");

        state.terminate(rpc_error(Code::Unauthenticated));
        let recorded = state.terminated().expect("终止原因应可读");
        assert!(
            matches!(&*recorded, Error::Rpc { source, .. } if source.code() == Code::Unauthenticated),
            "记录的应是原始终局错误，得到 {recorded:?}"
        );
    }

    #[test]
    fn interval_is_half_the_ttl() {
        assert_eq!(interval(10), Duration::from_secs(5));
        assert_eq!(interval(30), Duration::from_secs(15));
    }

    #[test]
    fn interval_never_drops_below_one_second() {
        assert_eq!(interval(0), Duration::from_secs(1));
        assert_eq!(interval(1), Duration::from_secs(1));
        assert_eq!(interval(3), Duration::from_secs(1));
    }

    #[test]
    fn instance_key_defaults_to_hostname() {
        // 默认值必须能过控制面的白名单：不含冒号——冒号是 Redis 键的分隔符
        let registration = Registration::new("orders", "10.0.0.1:8080");
        assert!(
            !registration.instance_key.contains(':'),
            "默认身份不能含冒号：{}",
            registration.instance_key
        );
    }

    #[test]
    fn instance_key_can_be_set() {
        let registration = Registration::new("orders", "10.0.0.1:8080").with_instance_key("pod-a");
        assert_eq!(registration.instance_key, "pod-a");
    }

    #[tokio::test]
    async fn state_keeps_and_overrides_instance_key() {
        let state = State::new(
            crate::client::test_client(Some("abc")),
            Registration::new("orders", "10.0.0.1:8080"),
        );
        // 默认值取决于宿主名：macOS/精简镜像上可能取不到，那就留空、由控制面明确报错；
        // 取到就必须能过白名单
        let default = state.instance_key();
        assert!(
            default.is_empty() || (default.len() <= 64 && !default.contains(':')),
            "默认身份必须合法：{default}"
        );

        state.remember_instance_key("generated-by-server");
        assert_eq!(state.instance_key(), "generated-by-server");

        // 服务端后续给出新值时应以它为准，而不是卡在第一次的值上
        state.remember_instance_key("rotated");
        assert_eq!(state.instance_key(), "rotated");

        // 空值不该把已知的 ID 抹掉
        state.remember_instance_key("");
        assert_eq!(state.instance_key(), "rotated");
    }

    #[tokio::test]
    async fn register_request_carries_namespace_and_instance_key() {
        let state = State::new(
            crate::client::test_client(None),
            Registration::new("orders", "10.0.0.1:8080")
                .with_weight(5)
                .with_tags(["zone=a"]),
        );
        state.remember_instance_key("i-1");
        state.store_ttl(12);

        let request = state.register_request();
        assert_eq!(request.namespace, "01a1", "空间取令牌绑定的那个");
        assert_eq!(request.service, "orders");
        assert_eq!(request.endpoint, "10.0.0.1:8080");
        assert_eq!(request.weight, 5);
        assert_eq!(request.tags, vec!["zone=a".to_string()]);
        assert_eq!(request.instance_key, "i-1");
        assert!(request.health_check_url.is_empty());
        assert_eq!(state.ttl_secs(), 12);
    }
}
