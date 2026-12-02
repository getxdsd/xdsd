//! 业务配置的读取与订阅。
//!
//! 服务端已经做完三件事：挑出生效中的那一份（未到生效时刻、已过期、已禁用的
//! 组合都当作不存在）、把 `${{ secrets.* }}` 换成真实值、把组合按成员顺序拼好。
//! 所以这里的 `payload` 就是「现在能用的 YAML」，调用方不需要知道它是普通配置
//! 还是组合。
//!
//! ## 不存在与删除
//!
//! 「不存在」不是错误，两种接口用各自自然的方式表达它：
//!
//! - 一次性读取 [`Client::get`] / [`Client::get_as`] 返回 `Option`：`None` 就是
//!   当前没有生效中的内容，不会走到错误分支。返回的 [`Config`] 一定存在
//!   （`kind` 只会是 [`Kind::Config`] 或 [`Kind::Combined`]）。
//! - 订阅 [`Client::watch`] 的每一帧仍是 [`Config`]：**删除是一条推送消息**，
//!   不是「没有消息」，所以被删除的那一帧用 [`Config::is_absent`] 判断。
//!
//! 服务端不造删除版本号，只推一份空内容，客户端据此清本地缓存。
//!
//! ## 订阅的重连
//!
//! [`Client::watch`] 内部维持：断线按指数退避重连，重连时把上次收到的版本填进
//! `since_version` 续传；建流阶段的认证/空间错误是终局，直接把错误交给消费端后
//! 结束。内容没变不会重复推（客户端还做一层去重，覆盖「续传后首帧重复」）。

use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use serde::de::DeserializeOwned;
use tokio::sync::mpsc;
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use xdsd_proto::config::v1::config_client::ConfigClient;
use xdsd_proto::config::v1::{ConfigKind, ConfigRequest, ConfigResponse};

use crate::client::{Client, call};
use crate::error::{Error, is_fatal};
use crate::yaml;

/// 订阅断线后的首次重连间隔。
const RECONNECT_MIN: Duration = Duration::from_secs(1);

/// 重连间隔上限。
const RECONNECT_MAX: Duration = Duration::from_secs(30);

/// 交给消费端的缓冲容量。
///
/// 小是刻意的：消费慢时不该在后面积压一串过期快照。生产者用 `send` 等背压，
/// 不丢帧；服务端本身也只会推最新内容。
const BUFFER: usize = 4;

/// 一份配置的来源类型。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    /// 不存在（该 key 没有生效中的配置）。
    Absent,
    /// 普通配置。
    Config,
    /// 组合配置（服务端已展开）。
    Combined,
}

/// 一次读取或一帧推送的内容。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Config {
    /// 读取时用的 key。
    pub key: String,
    /// 空间级版本号（微秒时间戳）。只有订阅推送的「已删除」那一帧是 0。
    pub version: i64,
    /// 来源类型。
    pub kind: Kind,
    /// 服务端解析后的 YAML 文本（密文已展开）。
    pub payload: String,
    /// 内容是否可用（能解析、密文能解开）。
    pub valid: bool,
    /// `valid = false` 时的原因。
    pub error: Option<String>,
}

impl Config {
    /// 这条推送表示该 key 已被删除（当前没有生效中的内容）。
    ///
    /// 只对 [`Client::watch`] 推来的帧有意义：[`Client::get`] 用 `Option` 表达
    /// 不存在，它返回的 [`Config`] 一定存在。
    pub fn is_absent(&self) -> bool {
        self.kind == Kind::Absent
    }

    /// 按 YAML 反序列化为 `T`。
    ///
    /// 已被删除、内容不可用、类型对不上各有各的错误，不会混成一个。
    pub fn value<T: DeserializeOwned>(&self) -> Result<T, Error> {
        match self.kind {
            Kind::Absent => Err(Error::Absent {
                key: self.key.clone(),
            }),
            _ if !self.valid => Err(Error::Unusable {
                key: self.key.clone(),
                reason: self
                    .error
                    .clone()
                    .unwrap_or_else(|| "控制面未给出原因".to_string()),
            }),
            _ => yaml::parse(&self.payload).map_err(|source| Error::Yaml {
                key: self.key.clone(),
                source,
            }),
        }
    }

    /// 读接口用：只留下「确实存在」的那种。
    fn into_present(self) -> Option<Self> {
        (self.kind != Kind::Absent).then_some(self)
    }

    fn from_response(key: &str, response: ConfigResponse) -> Result<Self, Error> {
        let kind = if response.kind == ConfigKind::Config as i32 {
            Kind::Config
        } else if response.kind == ConfigKind::Combined as i32 {
            Kind::Combined
        } else {
            Kind::Absent
        };
        let payload = String::from_utf8(response.payload).map_err(|_| Error::NotUtf8 {
            key: key.to_string(),
        })?;
        Ok(Self {
            key: key.to_string(),
            version: response.version,
            kind,
            payload,
            valid: response.valid,
            error: Some(response.error).filter(|text| !text.is_empty()),
        })
    }
}

impl Client {
    /// 取一份配置的当前值；当前没有生效中的内容时返回 `None`。
    ///
    /// 返回的 [`Config`] 一定存在，`kind` 只会是 [`Kind::Config`] 或
    /// [`Kind::Combined`]。「还没建」和「已被删除」都归到 `None`——一次性读取
    /// 看到的就是「现在有没有」，不需要区分它们是怎么没的。
    pub async fn get(&self, key: impl AsRef<str>) -> Result<Option<Config>, Error> {
        let key = key.as_ref();
        let response = self.fetch(key, 0).await?;
        Ok(Config::from_response(key, response)?.into_present())
    }

    /// 取一份配置并反序列化为 `T`；当前没有生效中的内容时返回 `None`。
    ///
    /// 内容不可用（密文解不开、YAML 非法）与类型对不上仍然是错误——那些是
    /// 「有内容但用不了」，与「没有内容」不是一回事。
    pub async fn get_as<T: DeserializeOwned>(
        &self,
        key: impl AsRef<str>,
    ) -> Result<Option<T>, Error> {
        match self.get(key).await? {
            Some(config) => Ok(Some(config.value()?)),
            None => Ok(None),
        }
    }

    /// 订阅一份配置：首帧是当前值，之后只在内容变化（含删除）时送达。
    ///
    /// 返回的 [`Watcher`] 丢弃即停。建流阶段的错误（令牌无效、空间不存在）
    /// 由本方法直接返回；之后的中断在内部重连，不打扰消费端。
    pub async fn watch(&self, key: impl Into<String>) -> Result<Watcher, Error> {
        let key = key.into();
        let stream = self.open_watch(&key, 0).await?;

        let (tx, rx) = mpsc::channel(BUFFER);
        let client = self.clone();
        let task_key = key;
        let task = tokio::spawn(async move {
            drive(client, task_key, stream, tx).await;
        });

        Ok(Watcher {
            rx: ReceiverStream::new(rx),
            abort: task.abort_handle(),
        })
    }

    /// 发起一次 `Config.Get`。
    async fn fetch(&self, key: &str, since_version: i64) -> Result<ConfigResponse, Error> {
        let mut client = ConfigClient::new(self.channel().clone());
        let request = self.request(ConfigRequest {
            namespace_id: self.namespace_id().to_string(),
            key: key.to_string(),
            since_version,
        });
        call("Config.Get", self.request_timeout(), client.get(request)).await
    }

    /// 建立一条订阅流。只负责建流这一步，建流失败原样上报。
    async fn open_watch(
        &self,
        key: &str,
        since_version: i64,
    ) -> Result<tonic::Streaming<ConfigResponse>, Error> {
        let mut client = ConfigClient::new(self.channel().clone());
        let request = self.request(ConfigRequest {
            namespace_id: self.namespace_id().to_string(),
            key: key.to_string(),
            since_version,
        });
        call(
            "Config.Watch",
            self.request_timeout(),
            client.watch(request),
        )
        .await
    }
}

/// 一份配置的常驻订阅。丢弃即停止后台任务。
pub struct Watcher {
    rx: ReceiverStream<Result<Config, Error>>,
    abort: tokio::task::AbortHandle,
}

impl Watcher {
    /// 等下一条更新。
    ///
    /// 只在内容变化时返回；`None` 表示订阅已结束（出现不可重试的错误时，
    /// 会先返回那条 `Err` 再结束）。
    pub async fn next(&mut self) -> Option<Result<Config, Error>> {
        tokio_stream::StreamExt::next(self).await
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.abort.abort();
    }
}

impl Stream for Watcher {
    type Item = Result<Config, Error>;

    fn poll_next(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        let this = self.get_mut();
        Pin::new(&mut this.rx).poll_next(cx)
    }
}

impl fmt::Debug for Watcher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Watcher").finish_non_exhaustive()
    }
}

/// 订阅的后台驱动：消费当前流，断了就退避重连，直到消费端放弃或遇到终局错误。
async fn drive(
    client: Client,
    key: String,
    mut stream: tonic::Streaming<ConfigResponse>,
    tx: mpsc::Sender<Result<Config, Error>>,
) {
    let mut last: Option<Config> = None;
    let mut backoff = RECONNECT_MIN;

    loop {
        // 消费到流结束（服务端关流或可重试的中断）
        loop {
            match stream.message().await {
                Ok(Some(response)) => {
                    let config = match Config::from_response(&key, response) {
                        Ok(config) => config,
                        // 内容不是 UTF-8 属于协议层破坏，重连也还是那份内容
                        Err(error) => {
                            let _ = tx.send(Err(error)).await;
                            return;
                        }
                    };
                    if last.as_ref() == Some(&config) {
                        continue;
                    }
                    last = Some(config.clone());
                    backoff = RECONNECT_MIN;
                    if tx.send(Ok(config)).await.is_err() {
                        return;
                    }
                }
                Ok(None) => {
                    tracing::warn!(key = %key, "配置订阅被控制面关闭，准备重连");
                    break;
                }
                Err(status) if is_fatal(&status) => {
                    let _ = tx
                        .send(Err(Error::Rpc {
                            rpc: "Config.Watch",
                            source: status,
                        }))
                        .await;
                    return;
                }
                Err(status) => {
                    tracing::warn!(key = %key, error = %status, "配置订阅中断，准备重连");
                    break;
                }
            }
        }

        // 重连到成功为止；终局错误直接结束
        loop {
            tokio::time::sleep(backoff).await;
            let since = last.as_ref().map(|config| config.version).unwrap_or(0);
            match client.open_watch(&key, since).await {
                Ok(fresh) => {
                    stream = fresh;
                    backoff = RECONNECT_MIN;
                    break;
                }
                Err(error) if !error.is_retryable() => {
                    let _ = tx.send(Err(error)).await;
                    return;
                }
                Err(error) => {
                    tracing::warn!(
                        key = %key,
                        error = %error,
                        retry_in = ?backoff,
                        "配置订阅重连失败"
                    );
                    backoff = (backoff * 2).min(RECONNECT_MAX);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response(kind: ConfigKind, version: i64, payload: &str) -> ConfigResponse {
        ConfigResponse {
            version,
            kind: kind as i32,
            payload: payload.as_bytes().to_vec(),
            valid: true,
            error: String::new(),
        }
    }

    #[derive(Debug, PartialEq, serde::Deserialize)]
    struct App {
        host: String,
    }

    #[test]
    fn maps_kind_and_version() {
        let config = Config::from_response("app", response(ConfigKind::Combined, 42, "a: 1\n"))
            .expect("应映射");
        assert_eq!(config.key, "app");
        assert_eq!(config.kind, Kind::Combined);
        assert_eq!(config.version, 42);
        assert!(config.valid);
        assert!(config.error.is_none());
        assert!(!config.is_absent());
    }

    #[test]
    fn maps_deleted_to_absent() {
        let mut raw = response(ConfigKind::Unspecified, 0, "");
        raw.valid = true;
        let config = Config::from_response("app", raw).expect("应映射");
        assert!(config.is_absent());
        assert_eq!(config.version, 0);
        assert!(config.payload.is_empty());
    }

    #[test]
    fn unknown_kind_falls_back_to_absent() {
        let mut raw = response(ConfigKind::Config, 1, "a: 1\n");
        raw.kind = 99;
        let config = Config::from_response("app", raw).expect("应映射");
        assert_eq!(config.kind, Kind::Absent);
    }

    #[test]
    fn value_parses_both_kinds() {
        let plain = Config::from_response("a", response(ConfigKind::Config, 1, "host: redis\n"))
            .expect("应映射");
        assert_eq!(
            plain.value::<App>().expect("应解析"),
            App {
                host: "redis".into()
            }
        );

        let combined = Config::from_response("b", response(ConfigKind::Combined, 2, "app: {}\n"))
            .expect("应映射");
        let parsed: std::collections::BTreeMap<String, serde_yaml_ng::Value> =
            combined.value().expect("组合顶层是 { key: 内容 }");
        assert!(parsed.contains_key("app"));
    }

    #[test]
    fn value_rejects_absent_with_key_in_message() {
        let config = Config::from_response("feature", response(ConfigKind::Unspecified, 0, ""))
            .expect("应映射");
        // 这条路径只剩订阅帧会走到：一次性读取已经用 Option 表达不存在
        let error = config.value::<App>().expect_err("已删除的帧取不出值");
        assert!(matches!(error, Error::Absent { .. }), "{error}");
        assert!(error.to_string().contains("feature"), "{error}");
    }

    #[test]
    fn value_rejects_unusable_with_reason() {
        let mut raw = response(ConfigKind::Config, 7, "");
        raw.valid = false;
        raw.error = "密钥 `db` 解不开".into();
        let config = Config::from_response("app", raw).expect("应映射");
        let error = config.value::<App>().expect_err("不可用");
        assert!(error.to_string().contains("解不开"), "{error}");
    }

    #[test]
    fn value_reports_type_mismatch() {
        let config = Config::from_response("app", response(ConfigKind::Config, 1, "port: 1\n"))
            .expect("应映射");
        let error = config.value::<App>().expect_err("缺 host");
        assert!(matches!(error, Error::Yaml { .. }), "{error}");
    }

    #[test]
    fn non_utf8_payload_is_reported() {
        let mut raw = response(ConfigKind::Config, 1, "");
        raw.payload = vec![0xff, 0xfe];
        let error = Config::from_response("app", raw).expect_err("非 UTF-8");
        assert!(matches!(error, Error::NotUtf8 { .. }), "{error}");
    }

    #[test]
    fn identical_frames_compare_equal() {
        let a = Config::from_response("app", response(ConfigKind::Config, 5, "a: 1\n"))
            .expect("应映射");
        let b = Config::from_response("app", response(ConfigKind::Config, 5, "a: 1\n"))
            .expect("应映射");
        assert_eq!(a, b, "去重依赖结构相等");
        let c = Config::from_response("app", response(ConfigKind::Config, 6, "a: 1\n"))
            .expect("应映射");
        assert_ne!(a, c);
    }
}
