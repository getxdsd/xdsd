//! 控制面连接与身份：一条 `Channel`、一枚令牌、一个空间归属。
//!
//! [`Client`] 是 SDK 的唯一入口，内部持有可复用的 `tonic::transport::Channel`
//! （HTTP/2 多路复用，多次 RPC 与多条订阅共用一条连接）。连接时先做一次
//! `Registry.Join` 探活：**归属确定不下来就不该开始干活**，失败比带着错误的
//! 空间跑下去好。
//!
//! 令牌只在 `Join` 与后续每个 RPC 的 metadata 里出现，`Debug` 输出打码。

use std::fmt;
use std::future::Future;
use std::time::Duration;

use tonic::Request;
use tonic::Status;
use tonic::metadata::{Ascii, MetadataValue};
use tonic::transport::{Channel, Endpoint};
use xdsd_proto::registry::v1::JoinRequest;
use xdsd_proto::registry::v1::registry_client::RegistryClient;

use crate::error::Error;
use crate::token::Token;

/// 数据面凭证的 metadata 键，与控制面约定一致。
pub(crate) const TOKEN_METADATA: &str = "x-xdsd-token";

/// 单次 RPC 的默认超时。
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

/// 建立连接的默认超时。
pub const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// 已接入控制面的客户端。
///
/// 克隆很便宜：`Channel` 与 metadata 都是内部共享的句柄，克隆出来的是同一条连接。
#[derive(Clone)]
pub struct Client {
    channel: Channel,
    token: Option<MetadataValue<Ascii>>,
    namespace_id: String,
    namespace_name: String,
    request_timeout: Duration,
    connect_timeout: Duration,
}

impl Client {
    /// 用默认配置连接：令牌从环境变量读，超时取默认值。
    ///
    /// 等价于 [`Client::builder`] + [`Builder::connect`]。
    pub async fn connect(endpoint: impl Into<String>) -> Result<Self, Error> {
        Self::builder(endpoint).connect().await
    }

    /// 开始配置连接参数。
    pub fn builder(endpoint: impl Into<String>) -> Builder {
        Builder {
            endpoint: endpoint.into(),
            token: None,
            anonymous: false,
            connect_timeout: DEFAULT_CONNECT_TIMEOUT,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
        }
    }

    /// 令牌绑定的空间 ID。日志与可观测字段里带上它，排障第一问就是「落在哪个空间」。
    pub fn namespace_id(&self) -> &str {
        &self.namespace_id
    }

    /// 空间名称，仅供展示。
    pub fn namespace_name(&self) -> &str {
        &self.namespace_name
    }

    /// 单次 RPC 的超时。
    pub fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    /// 底层连接。只给注册与订阅两条链路内部使用。
    #[cfg(any(feature = "register", feature = "config"))]
    pub(crate) fn channel(&self) -> &Channel {
        &self.channel
    }

    /// 造一个带令牌的请求。令牌缺省时（匿名接入）不加任何 metadata。
    pub(crate) fn request<T>(&self, message: T) -> Request<T> {
        let mut request = Request::new(message);
        if let Some(value) = &self.token {
            request.metadata_mut().insert(TOKEN_METADATA, value.clone());
        }
        request
    }
}

impl fmt::Debug for Client {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Client")
            .field("namespace_id", &self.namespace_id)
            .field("namespace_name", &self.namespace_name)
            .field("token", &self.token.as_ref().map(|_| "<redacted>"))
            .field("request_timeout", &self.request_timeout)
            .field("connect_timeout", &self.connect_timeout)
            .finish()
    }
}

/// [`Client`] 的构造器。
pub struct Builder {
    endpoint: String,
    token: Option<String>,
    anonymous: bool,
    connect_timeout: Duration,
    request_timeout: Duration,
}

impl Builder {
    /// 直接给定令牌明文。留空不调用则从环境变量读（见 [`Token::from_env`]）。
    pub fn token(mut self, raw: impl Into<String>) -> Self {
        self.token = Some(raw.into());
        self
    }

    /// 给一枚已经读好的令牌。
    pub fn token_value(mut self, token: &Token) -> Self {
        self.token = Some(token.expose().to_string());
        self
    }

    /// 不发送令牌，也不去读环境变量。
    ///
    /// 只用于控制面关闭了数据面鉴权的部署（升级过渡期）。默认不这么用：
    /// 少配一个环境变量时应该失败，而不是悄悄变成匿名。
    pub fn without_token(mut self) -> Self {
        self.anonymous = true;
        self
    }

    /// 建立连接的超时。
    pub fn connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout;
        self
    }

    /// 单次 RPC 的超时。
    pub fn request_timeout(mut self, timeout: Duration) -> Self {
        self.request_timeout = timeout;
        self
    }

    /// 建立连接并完成归属探活。
    ///
    /// 失败分三类，都直接返回而不重试：地址不合法、连不上、`Join` 不通过
    /// （令牌无效、空间不存在）。这里 service 为空，只做连接探活，不校验 selector。
    pub async fn connect(self) -> Result<Client, Error> {
        let token = self.resolve_token()?;

        let channel = endpoint_from(&self.endpoint)?
            .connect_timeout(self.connect_timeout)
            .connect()
            .await?;

        let mut client = Client {
            channel,
            token,
            namespace_id: String::new(),
            namespace_name: String::new(),
            request_timeout: self.request_timeout,
            connect_timeout: self.connect_timeout,
        };

        // 归属探活：namespace 与 service 都留空 = 只解析令牌绑定的空间，
        // 不触发 selector 准入判定
        let mut registry = RegistryClient::new(client.channel.clone());
        let request = client.request(JoinRequest {
            namespace: String::new(),
            service: String::new(),
            tags: Vec::new(),
        });
        let joined = call(
            "Registry.Join",
            client.request_timeout,
            registry.join(request),
        )
        .await?;

        client.namespace_id = joined.namespace_id;
        client.namespace_name = joined.namespace_name;

        tracing::info!(
            namespace_id = %client.namespace_id,
            namespace_name = %client.namespace_name,
            "已接入控制面"
        );

        Ok(client)
    }

    /// 决定这次连接带不带令牌、带哪一枚。
    fn resolve_token(&self) -> Result<Option<MetadataValue<Ascii>>, Error> {
        if self.anonymous {
            return Ok(None);
        }
        let token = match &self.token {
            Some(raw) => Token::new(raw.clone())?,
            None => Token::from_env()?,
        };
        Ok(Some(token.metadata()?))
    }
}

/// 解析控制面地址。
///
/// 只收带 `http://` / `https://` 的完整地址。`Endpoint::from_shared` 会把缺
/// scheme 的串当成 path 收下，直到连接时才以一个含糊的传输错误失败——那种
/// 报错看不出「配置写错了」，所以在这里先拦住。
fn endpoint_from(raw: &str) -> Result<Endpoint, Error> {
    if !(raw.starts_with("http://") || raw.starts_with("https://")) {
        return Err(Error::Endpoint {
            endpoint: raw.to_string(),
            reason: "缺少 http:// 或 https:// 前缀".to_string(),
        });
    }
    Endpoint::from_shared(raw.to_string()).map_err(|err| Error::Endpoint {
        endpoint: raw.to_string(),
        reason: err.to_string(),
    })
}

/// 带超时地等一次 RPC，把两种失败分成不同错误。
pub(crate) async fn call<T, F>(rpc: &'static str, timeout: Duration, future: F) -> Result<T, Error>
where
    F: Future<Output = Result<tonic::Response<T>, Status>>,
{
    match tokio::time::timeout(timeout, future).await {
        Ok(Ok(response)) => Ok(response.into_inner()),
        Ok(Err(source)) => Err(Error::Rpc { rpc, source }),
        Err(_) => Err(Error::Timeout { rpc, timeout }),
    }
}

/// 造一个不会真去连接的 `Client`，供 crate 内各模块的单测复用。
///
/// `connect_lazy` 只准备连接状态：只要不发 RPC，就不会有连接尝试。
#[cfg(test)]
pub(crate) fn test_client(token: Option<&str>) -> Client {
    let channel = Endpoint::from_static("http://127.0.0.1:1").connect_lazy();
    Client {
        channel,
        token: token.map(|raw| MetadataValue::try_from(raw).expect("测试令牌是 ASCII")),
        namespace_id: "01a1".into(),
        namespace_name: "prod".into(),
        request_timeout: DEFAULT_REQUEST_TIMEOUT,
        connect_timeout: DEFAULT_CONNECT_TIMEOUT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use tonic::metadata::MetadataMap;

    fn client() -> Client {
        test_client(Some("abc"))
    }

    #[tokio::test]
    async fn request_carries_token_metadata() {
        let request = client().request(());
        let map: &MetadataMap = request.metadata();
        assert_eq!(
            map.get(TOKEN_METADATA).and_then(|v| v.to_str().ok()),
            Some("abc")
        );
    }

    #[tokio::test]
    async fn anonymous_request_carries_no_token() {
        let mut anonymous = client();
        anonymous.token = None;
        let request = anonymous.request(());
        assert!(request.metadata().get(TOKEN_METADATA).is_none());
    }

    #[tokio::test]
    async fn debug_does_not_leak_token() {
        let text = format!("{:?}", client());
        assert!(!text.contains("abc"), "令牌泄漏: {text}");
        assert!(text.contains("redacted"), "{text}");
        assert!(text.contains("01a1"), "{text}");
    }

    #[test]
    fn explicit_token_skips_environment() {
        let builder = Client::builder("http://127.0.0.1:15000").token("given");
        let metadata = builder.resolve_token().expect("应成功").expect("应带令牌");
        assert_eq!(metadata.to_str().ok(), Some("given"));
    }

    #[test]
    fn without_token_yields_no_metadata() {
        let builder = Client::builder("http://127.0.0.1:15000").without_token();
        assert!(builder.resolve_token().expect("应成功").is_none());
    }

    #[test]
    fn empty_token_is_rejected_before_connecting() {
        let builder = Client::builder("http://127.0.0.1:15000").token("  ");
        let error = builder.resolve_token().expect_err("空白令牌应拒");
        assert!(matches!(error, Error::Token(_)), "{error}");
    }

    #[test]
    fn builder_defaults_are_the_documented_ones() {
        let builder = Client::builder("http://127.0.0.1:15000");
        assert_eq!(builder.connect_timeout, DEFAULT_CONNECT_TIMEOUT);
        assert_eq!(builder.request_timeout, DEFAULT_REQUEST_TIMEOUT);
        assert!(!builder.anonymous);
    }

    #[test]
    fn endpoint_requires_an_explicit_scheme() {
        let error = endpoint_from("127.0.0.1:15000").expect_err("缺 scheme 应拒");
        assert!(matches!(error, Error::Endpoint { .. }), "{error}");
        assert!(endpoint_from("http://127.0.0.1:15000").is_ok());
        assert!(endpoint_from("https://control.example:15000").is_ok());
    }

    #[tokio::test]
    async fn bad_endpoint_is_reported_without_connecting() {
        let error = Client::builder("127.0.0.1:15000")
            .without_token()
            .connect()
            .await
            .expect_err("缺 scheme 应拒");
        assert!(matches!(error, Error::Endpoint { .. }), "{error}");
    }

    #[test]
    fn connect_timeout_is_a_real_limit() {
        // 只校验 Duration 语义，避免依赖网络
        assert!(DEFAULT_CONNECT_TIMEOUT > Duration::ZERO);
    }
}
