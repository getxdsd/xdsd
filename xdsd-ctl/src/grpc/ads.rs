//! ADS gRPC 服务：建流绑定空间、把状态机的结论写进响应流、断开时释放指标。
//!
//! 协议判定全部在 `xdsd_core::ads`；本文件只做三件传输层的事：
//! 从 `node.metadata` 解析空间、把 [`Action`] 落成响应或流错误、把资源变更广播转成推送。

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use envoy_types::pb;
use tokio::sync::{mpsc, watch};
use tokio::time::Instant;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status, Streaming};
use tracing::{debug, warn};

use xdsd_core::ads::{Action, DiscoveryRequest, DiscoveryResponse, StreamState};
use xdsd_store::Db;
use xdsd_store::namespace;

use super::super::metrics::Metrics;
use super::super::xds::{Hub, PushGate, PushRecorder};
use crate::xds::push::kind_of;

/// `node.metadata` 里承载空间标识的字段。
pub const NAMESPACE_METADATA_KEY: &str = "namespace";

/// 单条流的响应缓冲。慢客户端会在这条通道上堆积，堆满即断开——
/// 让客户端重连拿到最新版本，好过在服务端无限占内存。
const STREAM_BUFFER: usize = 16;

pub struct AdsService {
    db: Db,
    hub: Arc<Hub>,
    gate: Arc<PushGate>,
    metrics: Arc<Metrics>,
    recorder: PushRecorder,
    /// 进程停机信号。收到后每条 ADS 流主动结束，交给 gRPC 面按 grace 收尾。
    shutdown: Option<watch::Receiver<bool>>,
    /// 0 = 不限；全局并发 ADS 流上限（不区分连接）。
    max_streams: usize,
    active_streams: Arc<AtomicUsize>,
    /// `None` = 不超时；超时后主动结束流，让客户端重连。
    idle_timeout: Option<Duration>,
}

impl AdsService {
    pub fn new(
        db: Db,
        hub: Arc<Hub>,
        gate: Arc<PushGate>,
        metrics: Arc<Metrics>,
        recorder: PushRecorder,
    ) -> Self {
        Self {
            db,
            hub,
            gate,
            metrics,
            recorder,
            shutdown: None,
            max_streams: 0,
            active_streams: Arc::new(AtomicUsize::new(0)),
            idle_timeout: None,
        }
    }

    /// 挂上停机信号；测试里不调用，等价于永不主动结束流。
    pub fn with_shutdown(mut self, shutdown: watch::Receiver<bool>) -> Self {
        self.shutdown = Some(shutdown);
        self
    }

    /// 全局并发流上限与空闲超时。`max_streams = 0` / `idle_timeout = None` 表示不限。
    pub fn with_limits(mut self, max_streams: usize, idle_timeout: Option<Duration>) -> Self {
        self.max_streams = max_streams;
        self.idle_timeout = idle_timeout;
        self
    }
}

/// 并发流计数守卫：流任务结束（含 panic）时把名额还回去。
struct StreamLimitGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for StreamLimitGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::AcqRel);
    }
}

type ResponseStream =
    Pin<Box<dyn tokio_stream::Stream<Item = Result<DiscoveryResponse, Status>> + Send>>;

#[tonic::async_trait]
impl pb::envoy::service::discovery::v3::aggregated_discovery_service_server::AggregatedDiscoveryService
    for AdsService
{
    type StreamAggregatedResourcesStream = ResponseStream;

    async fn stream_aggregated_resources(
        &self,
        request: Request<Streaming<DiscoveryRequest>>,
    ) -> Result<Response<Self::StreamAggregatedResourcesStream>, Status> {
        // 凭证在图层里已经验过，这里只取结果：绑定的空间就是这条流的归属
        let caller = super::auth::caller(&request);
        let inbound = request.into_inner();

        // 全局限流：超过上限直接拒绝，不把任务堆进内存。
        let limit_guard = if self.max_streams > 0 {
            let current = self.active_streams.fetch_add(1, Ordering::AcqRel);
            if current >= self.max_streams {
                self.active_streams.fetch_sub(1, Ordering::AcqRel);
                return Err(Status::resource_exhausted("ADS 并发流已达上限"));
            }
            Some(StreamLimitGuard {
                active: Arc::clone(&self.active_streams),
            })
        } else {
            None
        };
        let (tx, rx) = mpsc::channel(STREAM_BUFFER);

        let db = self.db.clone();
        let hub = self.hub.clone();
        let gate = self.gate.clone();
        let metrics = self.metrics.clone();
        let recorder = self.recorder.clone();
        let shutdown = self.shutdown.clone();
        let idle_timeout = self.idle_timeout;
        tokio::spawn(async move {
            let _limit_guard = limit_guard;
            if let Err(status) = serve(
                caller,
                inbound,
                &tx,
                db,
                hub,
                gate,
                metrics,
                recorder,
                shutdown,
                idle_timeout,
            )
            .await
            {
                // 流已建立，错误只能从响应流里交给客户端
                let _ = tx.send(Err(status)).await;
            }
        });

        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    type DeltaAggregatedResourcesStream =
        Pin<Box<dyn tokio_stream::Stream<Item = Result<pb::envoy::service::discovery::v3::DeltaDiscoveryResponse, Status>> + Send>>;

    async fn delta_aggregated_resources(
        &self,
        _request: Request<Streaming<pb::envoy::service::discovery::v3::DeltaDiscoveryRequest>>,
    ) -> Result<Response<Self::DeltaAggregatedResourcesStream>, Status> {
        Err(Status::unimplemented("增量 ADS 未实现，请使用 SotW 全量订阅"))
    }
}

/// 一条流的完整生命周期：先由首条请求的 Node 决定归属空间，再按协议状态机收发。
#[allow(clippy::too_many_arguments)]
async fn serve(
    caller: super::auth::Caller,
    mut inbound: Streaming<DiscoveryRequest>,
    tx: &mpsc::Sender<Result<DiscoveryResponse, Status>>,
    db: Db,
    hub: Arc<Hub>,
    gate: Arc<PushGate>,
    metrics: Arc<Metrics>,
    recorder: PushRecorder,
    mut shutdown: Option<watch::Receiver<bool>>,
    idle_timeout: Option<Duration>,
) -> Result<(), Status> {
    let Some(first) = inbound.next().await else {
        return Ok(()); // 建流后一个请求都没发就断开
    };
    let first = first?;

    let requested = requested_namespace(first.node.as_ref())?;
    let namespace = match caller.namespace_id() {
        // 带凭证：凭证绑定的空间说了算。请求里显式写了别的空间直接拒，
        // 不做「按请求走」——否则一枚测试空间的令牌就能读到生产拓扑
        Some(bound) => {
            let claimed = requested.unwrap_or_else(|| bound.to_string());
            let Some(ns) = namespace::resolve(&db, &claimed)
                .await
                .map_err(map_namespace_error)?
            else {
                return Err(Status::not_found(format!("namespace: 未找到 `{claimed}`")));
            };
            if ns.id != bound {
                return Err(Status::permission_denied(format!(
                    "凭证绑定的空间是 {bound}，与请求声明的 {claimed} 不一致"
                )));
            }
            ns
        }
        None => {
            let Some(ns) = namespace::resolve(&db, requested.as_deref().unwrap_or_default())
                .await
                .map_err(map_namespace_error)?
            else {
                return Err(Status::not_found(format!(
                    "namespace: 未找到 `{}`",
                    requested.unwrap_or_default()
                )));
            };
            ns
        }
    };

    // 绑上空间之后才开始计连接数：失败的建流不该让指标里出现负数
    let _stream_guard = StreamGuard::new(metrics.clone());
    // 客户端标识只在首条请求里可靠：后续请求通常不再带 node
    let bound_client = first
        .node
        .as_ref()
        .map(node_id)
        .unwrap_or_else(|| "unknown".to_string());
    let mut state = StreamState::default();
    state.bind(&namespace.id);
    debug!(namespace = %namespace.id, "ADS 流已绑定空间");

    let mut events = hub.subscribe();
    // 解除暂停时收到信号：重算一次，版本没变的流不会重复下发
    let mut resumed = gate.subscribe();
    let mut next = Some(first);
    let idle_window = idle_timeout.unwrap_or(Duration::from_secs(3600));
    let idle = tokio::time::sleep(idle_window);
    tokio::pin!(idle);

    loop {
        if let Some(timeout) = idle_timeout {
            idle.as_mut().reset(Instant::now() + timeout);
        }
        tokio::select! {

            // 停机：主动结束流，让 tonic 的 graceful shutdown 能真正收敛。
            _ = async {
                match shutdown.as_mut() {
                    Some(rx) => {
                        let _ = rx.wait_for(|value| *value).await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {
                debug!("收到停机信号，结束 ADS 流");
                return Ok(());
            }
            // 空闲超时只回收「既没请求、也没资源变更」的流；拓扑稳定时安静客户端
            // 会被周期性断开，所以默认值必须足够大（3600s），0 可关闭。
            _ = &mut idle, if idle_timeout.is_some() => {
                debug!("ADS 流空闲超时，结束");
                return Ok(());
            }
            incoming = async { match next.take() { Some(request) => Some(Ok(request)), None => inbound.next().await } } => {
                let Some(request) = incoming else {
                    return Ok(()); // 客户端关闭
                };
                let request = request?;

                // 只认首次绑定：中途换空间会让两个空间的同名资源混在一条流里。
                // 后续请求的 metadata 类型写错则忽略——客户端 bug 不值得杀掉一条
                // 已经在正常下发的流（与首条请求的响亮失败不同）。
                if let Some(other) = requested_namespace_lenient(request.node.as_ref())?
                    && other != namespace.id
                    // name 列是 citext：这里也要大小写不敏感，否则 `PROD` 会被误判成换了空间
                    && !other.eq_ignore_ascii_case(&namespace.name)
                {
                    return Err(Status::invalid_argument(
                        "一条 ADS 流只能绑定一个空间，换空间请重连",
                    ));
                }

                let client = request
                    .node
                    .as_ref()
                    .map(node_id)
                    .unwrap_or_else(|| bound_client.clone());
                let handled = state.handle(&request, hub.as_ref());
                recorder.record(&namespace.id, &client, &handled.feedback).await;

                match emit(handled.action, tx, &metrics).await? {
                    Emitted::Continue => {}
                    Emitted::Stop => return Ok(()),
                    Emitted::Close { reason } => {
                        return Err(close_status(&db, &namespace.id, reason).await);
                    }
                }
            }
            signal = resumed.recv() => {
                match signal {
                    // 状态有变（暂停或解除）：解除时补推最新版本
                    Ok(()) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
                }
                if gate.paused(&namespace.id) {
                    continue;
                }
                match state.on_resources_changed(hub.as_ref()) {
                    Ok(responses) => {
                        for response in responses {
                            record_response_bytes(&metrics, &response);
                            if tx.send(Ok(response)).await.is_err() {
                                return Ok(());
                            }
                            metrics.ads_responses.inc();
                        }
                    }
                    Err(reason) => {
                        return Err(close_status(&db, &namespace.id, reason).await);
                    }
                }
            }
            event = events.recv() => {
                let relevant = match &event {
                    Ok(namespace_id) => namespace_id == &namespace.id,
                    // 落后丢事件：宁可全量重推一次，也不能让某条流停在旧版本上
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(missed)) => {
                        warn!(missed, "ADS 流落后于变更广播，按全量重推处理");
                        true
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Closed) => return Ok(()),
                };
                if !relevant {
                    continue;
                }
                if gate.paused(&namespace.id) {
                    // 暂停期间只记账不推：恢复后一次性补最新版本
                    metrics.push_suppressed.inc();
                    debug!(namespace = %namespace.id, "推送已暂停，跳过本次变更");
                    continue;
                }

                match state.on_resources_changed(hub.as_ref()) {
                    Ok(responses) => {
                        for response in responses {
                            record_response_bytes(&metrics, &response);
                            if tx.send(Ok(response)).await.is_err() {
                                return Ok(()); // 客户端已经走了
                            }
                            metrics.ads_responses.inc();
                        }
                    }
                    // 空间在流存活期间被删：结束这条流，让客户端重连拿明确错误
                    Err(reason) => {
                        return Err(close_status(&db, &namespace.id, reason).await);
                    }
                }
            }
        }
    }
}

/// 一次下发的结论。
enum Emitted {
    /// 继续服务这条流。
    Continue,
    /// 客户端已经走了，安静收尾。
    Stop,
    /// 需要关流，`reason` 来自状态机（「暂无资源集」这类），由调用方翻译成
    /// 对使用侧合适的说法。
    Close { reason: String },
}

/// 记录一次响应的资源字节数；只按 type_url 聚合，避免空间基数放大时序。
fn record_response_bytes(metrics: &Metrics, response: &DiscoveryResponse) {
    let bytes = response
        .resources
        .iter()
        .map(|resource| resource.value.len() as u64)
        .sum();
    metrics.record_response_bytes(kind_of(&response.type_url), bytes);
}

/// 把状态机结论落成响应。
async fn emit(
    action: Action,
    tx: &mpsc::Sender<Result<DiscoveryResponse, Status>>,
    metrics: &Metrics,
) -> Result<Emitted, Status> {
    match action {
        Action::Ignore => Ok(Emitted::Continue),
        Action::Respond(response) => {
            record_response_bytes(metrics, &response);
            if tx.send(Ok(response)).await.is_err() {
                return Ok(Emitted::Stop);
            }
            metrics.ads_responses.inc();
            Ok(Emitted::Continue)
        }
        Action::Close { reason } => Ok(Emitted::Close { reason }),
    }
}

/// 关流时给使用侧的说法。
///
/// 数据面只关心「这个空间还能不能用」，不关心控制面正在删它。所以空间被删或
/// 进入 `deleting` 一律回「不存在」——把它和「资源集还在算」区分开是为了不误导
/// 客户端一直重试一个已经没了的空间。
async fn close_status(db: &Db, namespace_id: &str, reason: String) -> Status {
    match namespace::get(db, namespace_id).await {
        Ok(Some(ns)) if ns.status != xdsd_core::namespace::Status::Deleting => {
            Status::unavailable(reason)
        }
        Ok(_) => Status::not_found("namespace: 空间不存在"),
        // 查库都失败了就别编「不存在」：这种情况是暂时不可用
        Err(err) => {
            tracing::warn!(error = %err, namespace = %namespace_id, "判定空间存续状态失败");
            Status::unavailable(reason)
        }
    }
}

/// 从 `node.metadata["namespace"]` 取空间标识：缺失或空串 = 默认空间。
///
/// 首条请求用严格版：类型写错比缺失危险，静默落默认空间会让代理收到错空间的资源。
fn requested_namespace(
    node: Option<&pb::envoy::config::core::v3::Node>,
) -> Result<Option<String>, Status> {
    parse_namespace(node).map_err(|()| {
        Status::invalid_argument(format!(
            "node.metadata[\"{NAMESPACE_METADATA_KEY}\"] 必须是非空字符串（空间 id 或 name）"
        ))
    })
}

/// 后续请求用宽松版：metadata 类型写错只忽略本条请求，不断流。
fn requested_namespace_lenient(
    node: Option<&pb::envoy::config::core::v3::Node>,
) -> Result<Option<String>, Status> {
    Ok(parse_namespace(node).unwrap_or(None))
}

fn parse_namespace(node: Option<&pb::envoy::config::core::v3::Node>) -> Result<Option<String>, ()> {
    let Some(metadata) = node.and_then(|node| node.metadata.as_ref()) else {
        return Ok(None);
    };
    let Some(value) = metadata.fields.get(NAMESPACE_METADATA_KEY) else {
        return Ok(None);
    };

    match &value.kind {
        Some(pb::google::protobuf::value::Kind::StringValue(raw)) => {
            let raw = raw.trim();
            if raw.is_empty() {
                Ok(None)
            } else {
                Ok(Some(raw.to_string()))
            }
        }
        _ => Err(()),
    }
}

fn node_id(node: &pb::envoy::config::core::v3::Node) -> String {
    if node.id.is_empty() {
        "unknown".to_string()
    } else {
        node.id.clone()
    }
}

fn map_namespace_error(err: namespace::Error) -> Status {
    Status::internal(format!("存储错误: {err}"))
}

/// 流结束时把连接指标还回去。
struct StreamGuard(Arc<Metrics>);

impl StreamGuard {
    fn new(metrics: Arc<Metrics>) -> Self {
        metrics.ads_streams.inc();
        Self(metrics)
    }
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.0.ads_streams.dec();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_meta() -> xdsd_store::audit::Meta {
        xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        }
    }
    use std::collections::HashMap;
    use std::time::Duration;

    use envoy_types::pb::envoy::config::core::v3 as core;
    use envoy_types::pb::envoy::config::endpoint::v3 as endpoint_pb;
    use envoy_types::pb::envoy::service::discovery::v3::aggregated_discovery_service_client::AggregatedDiscoveryServiceClient;
    use envoy_types::pb::envoy::service::discovery::v3::aggregated_discovery_service_server::AggregatedDiscoveryServiceServer;
    use prost::Message as _;
    use tokio::sync::Mutex;
    use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};

    use xdsd_core::ads::ALL_TYPES;
    use xdsd_store::redis::registry::{RegisterInput, Registry};

    use crate::xds::Refresher;

    /// 关流时使用侧看不到「删除中」：被删与进入 deleting 都是同一句「空间不存在」。
    #[tokio::test]
    async fn close_reason_never_reveals_deleting_state() {
        let db = crate::testdb::db().await;
        let meta = xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        };
        let run_id = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("系统时间异常")
                .as_nanos()
        );
        let tail = &run_id[run_id.len() - 10..];
        let namespace = xdsd_store::namespace::create(
            &db,
            &meta,
            &format!("t-ads-gone-{tail}"),
            None,
            None,
            None,
        )
        .await
        .expect("建空间失败");

        // 活着但资源集还在算：保留「暂无资源集」的说法，回 UNAVAILABLE
        let reason = "空间 `x` 暂无资源集，请重试".to_string();
        let status = close_status(&db, &namespace.id, reason.clone()).await;
        assert_eq!(status.code(), tonic::Code::Unavailable);
        assert_eq!(status.message(), reason);

        // 进入 deleting：对使用侧就是不存在
        xdsd_store::namespace::set_status(
            &db,
            &namespace.id,
            xdsd_core::namespace::Status::Deleting,
        )
        .await
        .expect("置 deleting 失败");
        let deleting = close_status(&db, &namespace.id, reason.clone()).await;
        assert_eq!(deleting.code(), tonic::Code::NotFound);
        assert!(
            !deleting.message().contains("删除") && !deleting.message().contains("下线"),
            "不该透露控制面状态: {}",
            deleting.message()
        );

        // 行被删掉：与 deleting 完全同一句话，使用侧分辨不出区别
        xdsd_store::namespace::delete(&db, &meta, &namespace.id)
            .await
            .expect("删空间失败");
        let gone = close_status(&db, &namespace.id, reason).await;
        assert_eq!(gone.code(), tonic::Code::NotFound);
        assert_eq!(gone.message(), deleting.message(), "两种情形对外必须一致");
    }

    /// `ALL_TYPES` 里 EDS 的位置固定：全量订阅一次只订一种资源，用 EDS 验端点最直接
    const CLA_TYPE: &str = ALL_TYPES[3];

    fn node_for(namespace: &str) -> pb::envoy::config::core::v3::Node {
        let mut fields = HashMap::new();
        fields.insert(
            NAMESPACE_METADATA_KEY.to_string(),
            pb::google::protobuf::Value {
                kind: Some(pb::google::protobuf::value::Kind::StringValue(
                    namespace.to_string(),
                )),
            },
        );
        pb::envoy::config::core::v3::Node {
            id: "test-proxy".into(),
            metadata: Some(pb::google::protobuf::Struct { fields }),
            ..Default::default()
        }
    }

    fn subscribe(node: Option<pb::envoy::config::core::v3::Node>) -> DiscoveryRequest {
        DiscoveryRequest {
            type_url: CLA_TYPE.to_string(),
            node,
            ..Default::default()
        }
    }

    /// 解出 `(ClusterLoadAssignment 名, 端点列表)`，用于断言隔离子空间是否串了
    fn assignments(response: &DiscoveryResponse) -> Vec<(String, Vec<String>)> {
        response
            .resources
            .iter()
            .map(|resource| {
                let assignment =
                    endpoint_pb::ClusterLoadAssignment::decode(resource.value.as_slice())
                        .expect("CLA 解码失败");
                let endpoints = assignment
                    .endpoints
                    .iter()
                    .flat_map(|locality| {
                        locality.lb_endpoints.iter().map(|lb| {
                            let Some(endpoint_pb::lb_endpoint::HostIdentifier::Endpoint(endpoint)) =
                                lb.host_identifier.as_ref()
                            else {
                                panic!("端点缺少地址");
                            };
                            let Some(core::address::Address::SocketAddress(socket)) = endpoint
                                .address
                                .as_ref()
                                .and_then(|address| address.address.as_ref())
                            else {
                                panic!("端点不是 socket 地址");
                            };
                            let Some(core::socket_address::PortSpecifier::PortValue(port)) =
                                socket.port_specifier
                            else {
                                panic!("端点缺少数值端口");
                            };
                            format!("{}:{port}", socket.address)
                        })
                    })
                    .collect();
                (assignment.cluster_name, endpoints)
            })
            .collect()
    }

    async fn register(redis: &Arc<Mutex<Registry>>, namespace_id: &str, endpoint: &str) {
        let instance_id = xdsd_store::redis::registry::new_instance_id();
        redis
            .lock()
            .await
            .register(&RegisterInput {
                namespace_id,
                service: "orders",
                service_id: "",
                instance_key: &instance_id,
                client_addr: "",
                endpoint,
                health_check_url: "",
                weight: 1,
                tags: &[],
                heartbeat_ms: 10_000,
            })
            .await
            .expect("注册实例失败");
    }

    /// 建一条 ADS 流：`namespace = None` 表示 Node 不带 metadata（应落默认空间）。
    async fn open_stream(
        addr: std::net::SocketAddr,
        namespace: Option<&str>,
    ) -> (
        AggregatedDiscoveryServiceClient<tonic::transport::Channel>,
        mpsc::Sender<DiscoveryRequest>,
        Streaming<DiscoveryResponse>,
    ) {
        let mut client = AggregatedDiscoveryServiceClient::connect(format!("http://{addr}"))
            .await
            .expect("连接 gRPC 失败");
        let (tx, rx) = mpsc::channel(4);
        tx.send(subscribe(namespace.map(node_for)))
            .await
            .expect("发送首条请求失败");
        let stream = client
            .stream_aggregated_resources(ReceiverStream::new(rx))
            .await
            .expect("建流失败")
            .into_inner();
        (client, tx, stream)
    }

    /// 针对某次下发造一条 ACK（`message = None`）或 NACK。
    fn feedback_request(
        namespace: &str,
        response: &DiscoveryResponse,
        message: Option<&str>,
    ) -> DiscoveryRequest {
        DiscoveryRequest {
            version_info: response.version_info.clone(),
            response_nonce: response.nonce.clone(),
            type_url: response.type_url.clone(),
            node: Some(node_for(namespace)),
            error_detail: message.map(|message| pb::google::rpc::Status {
                message: message.to_string(),
                ..Default::default()
            }),
            ..Default::default()
        }
    }

    /// 服务端处理回执是异步的，落库也攒批：这里轮询到出现 NACK 为止。
    async fn wait_for_push_result(
        recorder: &PushRecorder,
        db: &xdsd_store::Db,
        namespace_id: &str,
    ) -> xdsd_store::push_result::StoredPushResult {
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(50)).await;
            recorder.flush().await;
            let rows = xdsd_store::push_result::list(db, namespace_id, None, 10)
                .await
                .expect("查询 push_results 失败");
            if let Some(row) = rows.into_iter().find(|row| row.nack_count > 0) {
                return row;
            }
        }
        panic!("等不到写入 push_results 的回执");
    }

    async fn next(stream: &mut Streaming<DiscoveryResponse>) -> DiscoveryResponse {
        tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .expect("等待响应超时")
            .expect("流已结束")
            .expect("响应是错误")
    }

    /// 真 PG + 真 Redis + 进程内 ADS：两个空间的同名服务不得互相串。
    #[tokio::test]
    async fn binds_stream_to_its_namespace() {
        let redis_url = std::env::var("REDIS_URL").expect("测试需要 REDIS_URL");

        let db = crate::testdb::db().await;

        let suffix = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("系统时间早于纪元")
                .as_millis()
        );
        let ns_a = namespace::create(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &format!("t-ads-a-{suffix}"),
            None,
            None,
            None,
        )
        .await
        .expect("建空间 A 失败");
        let ns_b = namespace::create(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &format!("t-ads-b-{suffix}"),
            None,
            None,
            None,
        )
        .await
        .expect("建空间 B 失败");
        let default_ns = namespace::ensure_default(&db, &test_meta())
            .await
            .expect("默认空间就绪失败");

        let redis = Arc::new(Mutex::new(
            Registry::connect(&redis_url)
                .await
                .expect("连接 Redis 失败"),
        ));
        // 两个空间注册**同名**服务，端点不同：串了就一定看得出来
        register(&redis, &ns_a.id, "10.1.0.1:8080").await;
        register(&redis, &ns_b.id, "10.2.0.2:9090").await;
        register(&redis, &default_ns.id, "10.0.0.9:7070").await;

        let hub = Arc::new(Hub::new());
        let gate = Arc::new(PushGate::new());
        let metrics = Arc::new(Metrics::default());
        let mut refresher = Refresher::new(
            db.clone(),
            redis_url.clone(),
            hub.clone(),
            gate.clone(),
            metrics.clone(),
            std::sync::Arc::new(crate::xds::Signals::default()),
        )
        .await
        .expect("Refresher 建连失败");
        refresher.prime().await.expect("初始资源快照未能就绪");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定随机端口失败");
        let addr = listener.local_addr().expect("取地址失败");
        let recorder = PushRecorder::new(db.clone(), metrics.clone());
        let service = AdsService::new(
            db.clone(),
            hub.clone(),
            gate.clone(),
            metrics.clone(),
            recorder.clone(),
        );
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(AggregatedDiscoveryServiceServer::new(service))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
        });

        // 两个空间各一条流
        let (_client_a, tx_a, mut stream_a) = open_stream(addr, Some(&ns_a.id)).await;
        let (_client_b, _tx_b, mut stream_b) = open_stream(addr, Some(&ns_b.id)).await;

        let response_a = next(&mut stream_a).await;
        let received_a = assignments(&response_a);
        assert_eq!(received_a.len(), 1);
        assert_eq!(received_a[0].0, format!("{}/orders", ns_a.id));
        assert_eq!(received_a[0].1, vec!["10.1.0.1:8080".to_string()]);

        // ACK 一次、NACK 一次：回执要落进 push_results
        tx_a.send(feedback_request(&ns_a.id, &response_a, None))
            .await
            .expect("发送 ACK 失败");
        tx_a.send(feedback_request(&ns_a.id, &response_a, Some("vhost 为空")))
            .await
            .expect("发送 NACK 失败");
        let stored = wait_for_push_result(&recorder, &db, &ns_a.id).await;
        assert_eq!(stored.ack_count, 1, "ACK 应计入 push_results");
        assert_eq!(stored.nack_count, 1, "NACK 应计入 push_results");
        assert_eq!(stored.version.to_string(), response_a.version_info);
        assert!(
            stored
                .nack_summary
                .as_deref()
                .is_some_and(|summary| summary.contains("vhost 为空")),
            "NACK 摘要应保留错误原文，实际: {:?}",
            stored.nack_summary
        );

        let received_b = assignments(&next(&mut stream_b).await);
        assert_eq!(received_b[0].0, format!("{}/orders", ns_b.id));
        assert_eq!(
            received_b[0].1,
            vec!["10.2.0.2:9090".to_string()],
            "B 空间不得看到 A 空间的端点"
        );

        // 资源变化 → 不用客户端再问，直接在流上推送
        register(&redis, &ns_a.id, "10.1.0.3:8080").await;
        refresher.refresh(&ns_a.id, None).await;

        let pushed = assignments(&next(&mut stream_a).await);
        let mut endpoints = pushed[0].1.clone();
        endpoints.sort();
        assert_eq!(
            endpoints,
            vec!["10.1.0.1:8080".to_string(), "10.1.0.3:8080".to_string()],
            "A 空间变更应主动推送"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(300), stream_b.next())
                .await
                .is_err(),
            "A 空间的变更不得推给 B 空间的流"
        );

        // 空间不存在：建流后拿到 NOT_FOUND，而不是静默落默认空间
        let (_client_c, _tx_c, mut stream_c) = open_stream(addr, Some("t-ads-missing")).await;
        let error = tokio::time::timeout(Duration::from_secs(5), stream_c.next())
            .await
            .expect("等待错误超时")
            .expect("流应返回错误")
            .expect_err("不存在的空间必须报错");
        assert_eq!(error.code(), tonic::Code::NotFound);
        assert!(
            error.message().contains("t-ads-missing"),
            "实际: {}",
            error.message()
        );

        // Node 不带 metadata：落默认空间
        let (_client_d, _tx_d, mut stream_d) = open_stream(addr, None).await;
        let received_d = assignments(&next(&mut stream_d).await);
        assert_eq!(received_d[0].0, format!("{}/orders", default_ns.id));

        namespace::delete(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &ns_a.id,
        )
        .await
        .expect("删空间 A 失败");
        namespace::delete(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &ns_b.id,
        )
        .await
        .expect("删空间 B 失败");
        server.abort();
    }

    /// 真 PG + 真 Redis：暂停后变更不推、已有流不断、新流仍拿首份配置，
    /// 恢复时一次性补推**最新**版本（不补中间版本）。
    #[tokio::test]
    async fn pause_gate_stops_updates_but_keeps_streams() {
        let redis_url = std::env::var("REDIS_URL").expect("测试需要 REDIS_URL");

        let db = crate::testdb::db().await;

        let name = format!("t-pause-{}", std::process::id());
        let ns = namespace::create(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &name,
            None,
            None,
            None,
        )
        .await
        .expect("建空间失败");

        let redis = Arc::new(Mutex::new(
            Registry::connect(&redis_url)
                .await
                .expect("连接 Redis 失败"),
        ));
        register(&redis, &ns.id, "10.1.0.1:8080").await;

        let hub = Arc::new(Hub::new());
        let gate = Arc::new(PushGate::new());
        let metrics = Arc::new(Metrics::default());
        let mut refresher = Refresher::new(
            db.clone(),
            redis_url.clone(),
            hub.clone(),
            gate.clone(),
            metrics.clone(),
            std::sync::Arc::new(crate::xds::Signals::default()),
        )
        .await
        .expect("Refresher 建连失败");
        refresher.prime().await.expect("初始资源快照未能就绪");

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定随机端口失败");
        let addr = listener.local_addr().expect("取地址失败");
        let recorder = PushRecorder::new(db.clone(), metrics.clone());
        let service = AdsService::new(
            db.clone(),
            hub.clone(),
            gate.clone(),
            metrics.clone(),
            recorder,
        );
        let server = tokio::spawn(async move {
            tonic::transport::Server::builder()
                .add_service(AggregatedDiscoveryServiceServer::new(service))
                .serve_with_incoming(TcpListenerStream::new(listener))
                .await
        });

        let (_client, _tx, mut stream) = open_stream(addr, Some(&ns.id)).await;
        let first = assignments(&next(&mut stream).await);
        assert_eq!(first[0].1, vec!["10.1.0.1:8080".to_string()]);

        // 打开空间级闸门，并让刷新循环把状态读进闸门
        namespace::set_push_paused(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &ns.id,
            true,
        )
        .await
        .expect("置暂停失败");
        refresher.prime().await.expect("初始资源快照未能就绪");
        assert!(gate.paused(&ns.id), "闸门应已生效");

        // 暂停期间的变更：资源照常构建，但不推给已有流
        register(&redis, &ns.id, "10.1.0.2:8080").await;
        refresher.refresh(&ns.id, None).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(400), stream.next())
                .await
                .is_err(),
            "暂停期间不得推送变更"
        );
        assert_eq!(metrics.push_suppressed.get(), 1, "被压下的推送要有计数");

        // 已有流不断：暂停止期间再来一条流仍能拿到当前配置
        let (_client2, _tx2, mut fresh) = open_stream(addr, Some(&ns.id)).await;
        let snapshot_while_paused = assignments(&next(&mut fresh).await);
        assert_eq!(
            snapshot_while_paused[0].1.len(),
            2,
            "新流应拿到包含两个端点的当前配置"
        );

        // 恢复：一次性补推最新版本，中间版本不补
        namespace::set_push_paused(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &ns.id,
            false,
        )
        .await
        .expect("解除暂停失败");
        refresher.prime().await.expect("初始资源快照未能就绪");
        let resumed = assignments(&next(&mut stream).await);
        let mut endpoints = resumed[0].1.clone();
        endpoints.sort();
        assert_eq!(
            endpoints,
            vec!["10.1.0.1:8080".to_string(), "10.1.0.2:8080".to_string()],
            "恢复后应补推最新版本"
        );
        assert!(
            tokio::time::timeout(Duration::from_millis(300), stream.next())
                .await
                .is_err(),
            "恢复只补一次最新版本，不重放中间版本"
        );

        namespace::delete(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &ns.id,
        )
        .await
        .expect("删空间失败");
        server.abort();
    }

    #[test]
    fn missing_metadata_means_default_namespace() {
        assert_eq!(requested_namespace(None).unwrap(), None);
        let node = pb::envoy::config::core::v3::Node::default();
        assert_eq!(requested_namespace(Some(&node)).unwrap(), None);
    }

    #[test]
    fn empty_metadata_value_means_default_namespace() {
        let node = node_for("");
        assert_eq!(requested_namespace(Some(&node)).unwrap(), None);
    }

    #[test]
    fn metadata_value_is_used_as_is() {
        let node = node_for("dev-a");
        assert_eq!(
            requested_namespace(Some(&node)).unwrap(),
            Some("dev-a".to_string())
        );
    }

    /// 类型写错比缺失危险：静默落默认空间会让代理收到错空间的资源
    #[test]
    fn non_string_metadata_is_rejected() {
        let mut fields = HashMap::new();
        fields.insert(
            NAMESPACE_METADATA_KEY.to_string(),
            pb::google::protobuf::Value {
                kind: Some(pb::google::protobuf::value::Kind::NumberValue(1.0)),
            },
        );
        let node = pb::envoy::config::core::v3::Node {
            metadata: Some(pb::google::protobuf::Struct { fields }),
            ..Default::default()
        };
        let error = requested_namespace(Some(&node)).expect_err("非字符串应被拒");
        assert_eq!(error.code(), tonic::Code::InvalidArgument);
    }
}
