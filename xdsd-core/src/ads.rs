//! ADS SotW 流状态机：订阅、版本、nonce / ACK / NACK 语义。
//!
//! 只做协议判定，不做传输：上层（`xdsd-ctl` 的 gRPC 装配）把
//! [`Action::Respond`] 的内容写到响应通道、把 [`Action::Close`] 落成流结束，
//! 并在流结束时释放连接指标。资源视图经 [`SnapshotProvider`] trait 注入，
//! core 不依赖任何存储实现。

use std::collections::HashMap;
use std::sync::Arc;

use envoy_types::pb;
pub use pb::envoy::service::discovery::v3::{DiscoveryRequest, DiscoveryResponse};

use crate::resources::ResourceSet;

const TYPE_LISTENER: &str = "type.googleapis.com/envoy.config.listener.v3.Listener";
const TYPE_ROUTE_CONFIG: &str = "type.googleapis.com/envoy.config.route.v3.RouteConfiguration";
const TYPE_CLUSTER: &str = "type.googleapis.com/envoy.config.cluster.v3.Cluster";
const TYPE_CLUSTER_LOAD_ASSIGNMENT: &str =
    "type.googleapis.com/envoy.config.endpoint.v3.ClusterLoadAssignment";

/// 全部受支持的 type_url
pub const ALL_TYPES: [&str; 4] = [
    TYPE_LISTENER,
    TYPE_ROUTE_CONFIG,
    TYPE_CLUSTER,
    TYPE_CLUSTER_LOAD_ASSIGNMENT,
];

/// 资源视图：按空间取当前资源集。空间被删除或尚未就绪时返回 `None`。
pub trait SnapshotProvider {
    fn resources(&self, namespace_id: &str) -> Option<Arc<ResourceSet>>;
}

/// 单个 type_url 的订阅状态。
#[derive(Debug, Default, Clone)]
struct Subscription {
    /// 客户端订阅的资源名；空 = 通配
    resource_names: Vec<String>,
    /// 上一次下发时用的订阅范围。订阅范围变了就必须重算并重发，
    /// 否则客户端收窄订阅后会被告知「版本没变」，永远拿不到它要的子集。
    last_sent_names: Vec<String>,
    /// 上一次响应实际包含的服务；回执只能关联到这组响应范围。
    last_sent_service_ids: Vec<String>,
    last_sent_version: Option<String>,
    last_sent_nonce: Option<String>,
    /// 客户端拒收的版本：该版本在内容变化前不再下发
    nacked_version: Option<String>,
    nack_count: u64,
}

/// 一条请求的处理结论。
#[derive(Debug)]
pub enum Action {
    /// 无需任何动作（无效请求、过期 nonce、NACK 记录、版本已同步）。
    Ignore,
    /// 向客户端下发一份响应。
    Respond(DiscoveryResponse),
    /// 关闭这条流，附原因（客户端会拿到错误并重连）。
    Close { reason: String },
}

impl PartialEq for Action {
    fn eq(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Ignore, Self::Ignore) => true,
            (Self::Close { reason: a }, Self::Close { reason: b }) => a == b,
            (Self::Respond(a), Self::Respond(b)) => {
                a.type_url == b.type_url
                    && a.version_info == b.version_info
                    && a.nonce == b.nonce
                    && a.resources.len() == b.resources.len()
            }
            _ => false,
        }
    }
}

/// 客户端对上一次下发的回执。
///
/// SotW 的 NACK 只给 `type_url` + 错误消息，**不指明是哪个资源出错**。
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Feedback {
    /// 不是回执：新订阅、过期 nonce、无效请求。
    None,
    /// 客户端确认收下该版本。
    Ack {
        type_url: String,
        version: String,
        /// 实际下发响应所涉及的服务；不代表每个服务均有独立回执。
        service_ids: Vec<String>,
    },
    /// 客户端拒收该版本，`message` 是它给的理由。
    Nack {
        type_url: String,
        version: String,
        message: String,
        /// 实际下发响应所涉及的服务；NACK 不能进一步定位具体失败资源。
        service_ids: Vec<String>,
    },
}

/// 一次请求处理的全部结论：给客户端做什么、以及记下什么。
#[derive(Debug)]
pub struct Handled {
    pub action: Action,
    pub feedback: Feedback,
}

impl Handled {
    fn ignore() -> Self {
        Self {
            action: Action::Ignore,
            feedback: Feedback::None,
        }
    }

    fn close(reason: impl Into<String>) -> Self {
        Self {
            action: Action::Close {
                reason: reason.into(),
            },
            feedback: Feedback::None,
        }
    }

    fn with(self, feedback: Feedback) -> Self {
        Self {
            action: self.action,
            feedback,
        }
    }

    fn respond_with(self, response: DiscoveryResponse) -> Self {
        Self {
            action: Action::Respond(response),
            feedback: self.feedback,
        }
    }
}

/// 单条 ADS 流的协议状态。
#[derive(Debug, Default)]
pub struct StreamState {
    namespace: Option<String>,
    subscribed: HashMap<String, Subscription>,
    nonce_counter: u64,
}

/// 该 `Status` 是否表达了「客户端拒收这一版」。
///
/// 带非零状态码或错误文案都算拒绝；两者皆空的 `error_detail` 是空壳，
/// 语义上等于「没有错误」，不能当成 NACK 记账。
fn is_rejecting(status: &pb::google::rpc::Status) -> bool {
    status.code != 0 || !status.message.is_empty()
}

impl StreamState {
    /// 绑定本条流所属的空间。**只认首次绑定**：一条 SotW 流是一个客户的视角，
    /// 中途换空间会让已下发资源与另一空间的同名资源混在一起。
    ///
    /// 返回 `false` 表示这条流已经绑定过别的空间（调用方应记日志并忽略）。
    pub fn bind(&mut self, namespace_id: &str) -> bool {
        match &self.namespace {
            Some(bound) => bound == namespace_id,
            None => {
                self.namespace = Some(namespace_id.to_string());
                true
            }
        }
    }

    /// 已绑定的空间。
    pub fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    /// 某 type_url 的累计 NACK 次数（指标挂点）。
    pub fn nack_count(&self, type_url: &str) -> u64 {
        self.subscribed
            .get(type_url)
            .map(|s| s.nack_count)
            .unwrap_or(0)
    }

    /// 处理客户端请求（新订阅 / ACK / NACK），返回要做的动作与要记下的回执。
    pub fn handle(&mut self, req: &DiscoveryRequest, provider: &dyn SnapshotProvider) -> Handled {
        let type_url = req.type_url.clone();
        if type_url.is_empty() {
            return Handled::ignore(); // 无效请求，忽略
        }

        let Some(bound) = self.namespace.clone() else {
            return Handled::close("流尚未绑定空间");
        };
        let Some(rs) = provider.resources(&bound) else {
            // 空间刚建好、资源集还在算（或刚被删除）：让客户端重试
            return Handled::close(format!("空间 `{bound}` 暂无资源集，请重试"));
        };

        {
            let entry = self.subscribed.entry(type_url.clone()).or_default();
            entry.resource_names = req.resource_names.clone();
        }

        let last_sent_nonce = self.subscribed[&type_url]
            .last_sent_nonce
            .clone()
            .unwrap_or_default();

        // ACK / NACK：response_nonce 匹配最近一次下发
        if !req.response_nonce.is_empty() {
            if req.response_nonce != last_sent_nonce {
                return Handled::ignore(); // 过期请求（nonce 不匹配）
            }

            // NACK 的判定依据是 `error_detail` 本身（存在即表达了拒绝），不是
            // 它的 message——只设状态码、文案为空的 NACK 是合法形态，按文案
            // 判会把真 NACK 误记成 ACK。空壳 `error_detail`（code=0 且无文案）
            // 语义上是「无错误」，按 ACK 处理。
            let is_nack = req.error_detail.as_ref().is_some_and(is_rejecting);

            if is_nack {
                // NACK：只记录，不重发同一份内容。
                // 重发被拒版本会形成 NACK → 重发 → NACK 的死循环；
                // 正确语义是等配置内容变化后再下发。
                let message = req
                    .error_detail
                    .as_ref()
                    .map(|status| status.message.clone())
                    .unwrap_or_default();
                let entry = self.subscribed.get_mut(&type_url).expect("订阅已存在");
                // SotW 的 NACK 会把 version_info 留在上一个已接受版本；被拒响应的版本与
                // 服务范围只能靠匹配的 nonce 找回。
                let rejected_version = entry
                    .last_sent_version
                    .clone()
                    .expect("已匹配的响应 nonce 必须有下发版本");
                entry.nacked_version = Some(rejected_version.clone());
                entry.nack_count += 1;
                return Handled::ignore().with(Feedback::Nack {
                    type_url,
                    version: rejected_version,
                    message,
                    service_ids: entry.last_sent_service_ids.clone(),
                });
            }

            // ACK：不论版本是否落后，客户端确实收下了 `version_info` 这一版
            let service_ids = self.subscribed[&type_url].last_sent_service_ids.clone();
            let ack = Feedback::Ack {
                type_url: type_url.clone(),
                version: req.version_info.clone(),
                service_ids,
            };

            // 客户端确认的版本落后于当前版本（丢了更新）→ 补发
            let current = self.current_version(&type_url, &rs);
            if req.version_info != current {
                let nacked =
                    self.subscribed[&type_url].nacked_version.as_deref() == Some(current.as_str());
                if nacked {
                    // 客户端已拒收该版本，跳过补发
                    return Handled::ignore().with(ack);
                }
                return Handled::ignore()
                    .with(ack)
                    .respond_with(self.send_response(&type_url, &rs));
            }
            return Handled::ignore().with(ack);
        }

        // 新订阅 / 显式请求：版本落后则下发；版本一致或已被 NACK 则跳过
        if self.pending_version(&type_url, &rs).is_some() {
            let response = self.send_response(&type_url, &rs);
            return Handled::ignore().respond_with(response);
        }
        Handled::ignore()
    }

    /// 只取动作、丢弃回执（不关心 ACK/NACK 统计的调用方用）。
    pub fn handle_request(
        &mut self,
        req: &DiscoveryRequest,
        provider: &dyn SnapshotProvider,
    ) -> Action {
        self.handle(req, provider).action
    }

    /// 资源集变更后，向所有版本落后的订阅推送更新。
    ///
    /// 返回响应列表；空间被删除时返回 `Err(原因)`，调用方应关闭这条流。
    pub fn on_resources_changed(
        &mut self,
        provider: &dyn SnapshotProvider,
    ) -> Result<Vec<DiscoveryResponse>, String> {
        // 尚未绑定空间 = 还没收到任何请求 = 没有订阅需要推送
        let Some(bound) = self.namespace.clone() else {
            return Ok(Vec::new());
        };
        let Some(rs) = provider.resources(&bound) else {
            // 空间在流存活期间被删除：继续挂着的流永远收不到更新，
            // 明确结束它，让客户端拿到错误并重连
            return Err(format!("空间 `{bound}` 已被删除"));
        };

        let type_urls: Vec<String> = self.subscribed.keys().cloned().collect();
        let mut out = Vec::new();
        for type_url in type_urls {
            if self.pending_version(&type_url, &rs).is_some() {
                out.push(self.send_response(&type_url, &rs));
            }
        }
        Ok(out)
    }

    /// 该订阅当前需要下发的版本；无需下发时返回 `None`
    fn pending_version(&self, type_url: &str, rs: &ResourceSet) -> Option<String> {
        let current = self.current_version(type_url, rs);
        let entry = self.subscribed.get(type_url)?;
        // 订阅范围变了：版本可能没变，但客户端要的东西变了，必须重发
        let subscription_changed = entry.resource_names != entry.last_sent_names;
        if !subscription_changed && entry.last_sent_version.as_deref() == Some(current.as_str()) {
            return None;
        }
        if entry.nacked_version.as_deref() == Some(current.as_str()) {
            return None;
        }
        if entry.nacked_version.as_deref() == Some(current.as_str()) {
            return None;
        }
        Some(current)
    }

    /// 计算该订阅视角下的当前版本（考虑资源名过滤）。
    ///
    /// 按名订阅直接取构建期预计算的单资源版本，零 protobuf 编码、零全量哈希。
    fn current_version(&self, type_url: &str, rs: &ResourceSet) -> String {
        let names = self
            .subscribed
            .get(type_url)
            .map(|e| e.resource_names.as_slice())
            .unwrap_or(&[]);
        rs.subset_version(type_url, names)
    }

    /// 生成下发响应（新 nonce + 新版本），更新流状态。
    fn send_response(&mut self, type_url: &str, rs: &ResourceSet) -> DiscoveryResponse {
        self.nonce_counter += 1;
        let nonce = self.nonce_counter.to_string();

        let names = self
            .subscribed
            .get(type_url)
            .expect("订阅已存在")
            .resource_names
            .clone();
        let wildcard = names.is_empty();
        // 通配订阅直接取整份缓存；按名订阅按索引挑缓存字节（不重新编码）
        let (resources, version) = if wildcard {
            (rs.encode(type_url), rs.version(type_url))
        } else {
            rs.subset(type_url, &names)
        };
        let service_ids = rs.service_ids_for_subset(type_url, &names);

        let entry = self.subscribed.get_mut(type_url).expect("订阅已存在");
        entry.last_sent_names = entry.resource_names.clone();
        entry.last_sent_service_ids = service_ids;
        entry.last_sent_version = Some(version.clone());
        entry.last_sent_nonce = Some(nonce.clone());
        // 新版本已下发，解除 NACK 抑制（若客户端再次拒收会重新记录）
        entry.nacked_version = None;

        DiscoveryResponse {
            version_info: version,
            resources,
            type_url: type_url.to_string(),
            nonce,
            canary: false,
            control_plane: None,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::resources::Limits;
    use crate::snapshot::{InstanceView, Snapshot};
    use prost::Message as _;

    const NS: &str = "01a1fd80-a232-7287-b44d-179af2807f7c";

    /// 固定资源视图（绝大多数协议用例只关心一个空间）
    struct Fixed(Option<Arc<ResourceSet>>);

    impl SnapshotProvider for Fixed {
        fn resources(&self, _: &str) -> Option<Arc<ResourceSet>> {
            self.0.clone()
        }
    }

    fn view(id: &str, endpoint: &str, weight: u32, tags: &[&str]) -> InstanceView {
        let (host, port) = crate::registration::parse_endpoint(endpoint).expect("合法端点");
        InstanceView {
            runtime_id: String::new(),
            instance_key: id.to_string(),
            endpoint: endpoint.to_string(),
            host,
            port,
            health_check_url: None,
            weight,
            tags: tags.iter().map(|t| t.to_string()).collect(),
        }
    }

    /// 构建并盖上测试用的空间版本（协议层只认版本是否变化，具体数值无关）
    fn stamped(mut set: ResourceSet, version: &str) -> Arc<ResourceSet> {
        set.stamp(version, None);
        Arc::new(set)
    }

    fn sample_set() -> Arc<ResourceSet> {
        let mut snapshot = Snapshot::new(NS);
        snapshot
            .service_ids
            .insert("user-service".into(), "service-id".into());
        snapshot.services.insert(
            "user-service".into(),
            vec![view("u1", "10.0.0.1:8080", 10, &[])],
        );
        let (set, _) = ResourceSet::build_with_limits(&snapshot, Limits::default());
        stamped(set, "1000")
    }

    fn make_request(type_url: &str, version: &str, nonce: &str) -> DiscoveryRequest {
        DiscoveryRequest {
            type_url: type_url.to_string(),
            version_info: version.to_string(),
            response_nonce: nonce.to_string(),
            ..Default::default()
        }
    }

    fn make_sub_request(type_url: &str, names: &[&str]) -> DiscoveryRequest {
        DiscoveryRequest {
            type_url: type_url.to_string(),
            resource_names: names.iter().map(|s| s.to_string()).collect(),
            ..Default::default()
        }
    }

    fn bound_state() -> StreamState {
        let mut state = StreamState::default();
        assert!(state.bind(NS));
        state
    }

    /// 空间被删时的视图
    struct Deleted;
    impl SnapshotProvider for Deleted {
        fn resources(&self, _: &str) -> Option<Arc<ResourceSet>> {
            None
        }
    }

    #[test]
    fn first_request_sends_response_with_nonce() {
        let provider = Fixed(Some(sample_set()));
        let mut state = bound_state();

        let action = state.handle_request(&make_request(TYPE_CLUSTER, "", ""), &provider);
        let Action::Respond(resp) = action else {
            panic!("首次订阅应下发响应");
        };
        assert_eq!(resp.nonce, "1");
        assert!(!resp.version_info.is_empty());
        assert_eq!(resp.resources.len(), 1, "一个服务一个 Cluster");
    }

    #[test]
    fn ack_with_matching_nonce_and_version_is_silent() {
        let provider = Fixed(Some(sample_set()));
        let mut state = bound_state();
        let Action::Respond(resp) =
            state.handle_request(&make_request(TYPE_CLUSTER, "", ""), &provider)
        else {
            panic!("首次订阅应下发");
        };

        let action = state.handle_request(
            &make_request(TYPE_CLUSTER, &resp.version_info, &resp.nonce),
            &provider,
        );
        assert_eq!(action, Action::Ignore, "ACK 且版本一致：静默");
    }

    #[test]
    fn stale_nonce_is_ignored() {
        let provider = Fixed(Some(sample_set()));
        let mut state = bound_state();
        let Action::Respond(_) =
            state.handle_request(&make_request(TYPE_CLUSTER, "", ""), &provider)
        else {
            panic!("首次订阅应下发");
        };

        let action = state.handle_request(&make_request(TYPE_CLUSTER, "v", "999"), &provider);
        assert_eq!(action, Action::Ignore, "nonce 不匹配的请求应被忽略");
    }

    #[test]
    fn nack_does_not_resend_same_version() {
        let provider = Fixed(Some(sample_set()));
        let mut state = bound_state();
        let Action::Respond(resp) = state.handle_request(
            &make_request(TYPE_CLUSTER_LOAD_ASSIGNMENT, "", ""),
            &provider,
        ) else {
            panic!("首次订阅应下发");
        };

        // NACK：带 error_detail
        let mut nack = make_request(TYPE_CLUSTER_LOAD_ASSIGNMENT, "", &resp.nonce);
        nack.error_detail = Some(pb::google::rpc::Status {
            message: "vhost 为空".into(),
            ..Default::default()
        });
        assert_eq!(state.handle_request(&nack, &provider), Action::Ignore);
        assert_eq!(state.nack_count(TYPE_CLUSTER_LOAD_ASSIGNMENT), 1);

        // 客户端重试同版本 → 不重发（避免 NACK 死循环）
        let mut retry = make_request(
            TYPE_CLUSTER_LOAD_ASSIGNMENT,
            &resp.version_info,
            &resp.nonce,
        );
        retry.error_detail = None;
        assert_eq!(state.handle_request(&retry, &provider), Action::Ignore);

        // 资源集没变 → on_resources_changed 也不重发
        let out = state.on_resources_changed(&provider).expect("推送失败");
        assert!(out.is_empty(), "NACK 后同版本不应重发");

        // 资源集内容变化（实例数变化）→ 版本变化 → 重发
        let mut changed = Snapshot::new(NS);
        changed.services.insert(
            "user-service".into(),
            vec![
                view("u1", "10.0.0.1:8080", 10, &[]),
                view("u2", "10.0.0.2:8081", 1, &[]),
            ],
        );
        let (set2, _) = ResourceSet::build_with_limits(&changed, Limits::default());
        let provider2 = Fixed(Some(stamped(set2, "2000")));
        let out = state.on_resources_changed(&provider2).expect("推送失败");
        assert_eq!(out.len(), 1, "版本变化后应重发");
        assert_ne!(out[0].version_info, resp.version_info);
        assert_ne!(out[0].nonce, resp.nonce);
    }

    /// 空文案的 NACK（只设状态码）必须按 NACK 记账并设置拒发抑制——
    /// 按文案判会把它误记成 ACK，统计漏计且同版本会继续被补发。
    #[test]
    fn nack_without_message_is_counted_as_nack() {
        let provider = Fixed(Some(sample_set()));
        let mut state = bound_state();
        let Action::Respond(resp) = state.handle_request(
            &make_request(TYPE_CLUSTER_LOAD_ASSIGNMENT, "", ""),
            &provider,
        ) else {
            panic!("首次订阅应下发");
        };

        // NACK：只设非零状态码，文案为空
        let mut nack = make_request(TYPE_CLUSTER_LOAD_ASSIGNMENT, "", &resp.nonce);
        nack.error_detail = Some(pb::google::rpc::Status {
            code: 3, // INVALID_ARGUMENT，文案留空
            ..Default::default()
        });
        assert_eq!(state.handle_request(&nack, &provider), Action::Ignore);
        assert_eq!(
            state.nack_count(TYPE_CLUSTER_LOAD_ASSIGNMENT),
            1,
            "空文案 NACK 也必须计数"
        );

        // 拒发抑制同样要生效：客户端确认的版本落后时不补发被拒版本
        let retry = make_request(TYPE_CLUSTER_LOAD_ASSIGNMENT, "落后版本", &resp.nonce);
        assert_eq!(state.handle_request(&retry, &provider), Action::Ignore);
    }

    /// 空壳 `error_detail`（状态码 0、无文案）语义上等于「没有错误」，
    /// 不能当成 NACK 记账。
    #[test]
    fn empty_error_detail_is_not_a_nack() {
        let provider = Fixed(Some(sample_set()));
        let mut state = bound_state();
        let Action::Respond(resp) = state.handle_request(
            &make_request(TYPE_CLUSTER_LOAD_ASSIGNMENT, "", ""),
            &provider,
        ) else {
            panic!("首次订阅应下发");
        };

        let mut hollow = make_request(
            TYPE_CLUSTER_LOAD_ASSIGNMENT,
            &resp.version_info,
            &resp.nonce,
        );
        hollow.error_detail = Some(pb::google::rpc::Status::default());
        assert_eq!(state.handle_request(&hollow, &provider), Action::Ignore);
        assert_eq!(
            state.nack_count(TYPE_CLUSTER_LOAD_ASSIGNMENT),
            0,
            "空壳 error_detail 不该记 NACK"
        );
    }

    /// 空资源集时 RDS 下发空资源列表，而不是无 vhost 的非法 RouteConfiguration
    #[test]
    fn empty_snapshot_rds_sends_empty_resources() {
        let empty = stamped(
            ResourceSet::build_with_limits(&Snapshot::new(NS), Limits::default()).0,
            "1000",
        );
        let provider = Fixed(Some(empty));
        let mut state = bound_state();

        let action = state.handle_request(&make_request(TYPE_ROUTE_CONFIG, "", ""), &provider);
        let Action::Respond(resp) = action else {
            panic!("订阅 RDS 应有响应");
        };
        assert!(
            resp.resources.is_empty(),
            "空快照下 RDS 应下发空资源集，而不是无 vhost 的 RouteConfiguration"
        );
    }

    #[test]
    fn subscription_change_triggers_recompute() {
        // 两个服务：通配与按名的版本才能拉开差距
        let mut snapshot = Snapshot::new(NS);
        snapshot.services.insert(
            "user-service".into(),
            vec![view("u1", "10.0.0.1:8080", 10, &[])],
        );
        snapshot.services.insert(
            "order-service".into(),
            vec![view("o1", "10.0.1.1:9090", 1, &[])],
        );
        let (set, _) = ResourceSet::build_with_limits(&snapshot, Limits::default());
        let provider = Fixed(Some(stamped(set, "1000")));
        let mut state = bound_state();

        // 通配订阅：两个 Cluster
        let Action::Respond(wild) =
            state.handle_request(&make_request(TYPE_CLUSTER, "", ""), &provider)
        else {
            panic!("通配订阅应下发");
        };
        assert_eq!(wild.resources.len(), 2);

        // 收窄订阅：只订一个 → 订阅范围变了 → 重新下发（版本不变，版本只是时间）
        let action = state.handle_request(
            &make_sub_request(TYPE_CLUSTER, &[&format!("{NS}/user-service")]),
            &provider,
        );
        let Action::Respond(narrow) = action else {
            panic!("订阅变化应重新下发");
        };
        assert_eq!(narrow.resources.len(), 1, "应只下发订阅的那个资源");
        assert_eq!(
            narrow.version_info, wild.version_info,
            "同一个空间版本下子集与全集版本相同，重发由订阅变化触发而不是版本变化"
        );

        // 相同订阅重复请求 → 版本一致 → 不重发
        let action = state.handle_request(
            &make_sub_request(TYPE_CLUSTER, &[&format!("{NS}/user-service")]),
            &provider,
        );
        assert_eq!(action, Action::Ignore);
    }

    #[test]
    fn rebind_is_refused_but_same_bind_is_ok() {
        let mut state = bound_state();
        assert!(!state.bind("another-ns"), "换空间绑定必须被拒");
        assert!(state.bind(NS), "重复绑定同空间应成功");
        assert_eq!(state.namespace(), Some(NS));
    }

    #[test]
    fn deleted_namespace_closes_stream_on_push() {
        let provider = Fixed(Some(sample_set()));
        let mut state = bound_state();
        assert!(matches!(
            state.handle_request(&make_request(TYPE_CLUSTER, "", ""), &provider),
            Action::Respond(_)
        ));

        let deleted = Deleted;
        let err = state
            .on_resources_changed(&deleted)
            .expect_err("空间被删应要求关闭流");
        assert!(err.contains("已被删除"));
    }

    #[test]
    fn unbound_stream_closes_on_request() {
        let provider = Fixed(Some(sample_set()));
        let mut state = StreamState::default();
        assert!(matches!(
            state.handle_request(&make_request(TYPE_CLUSTER, "", ""), &provider),
            Action::Close { .. }
        ));
    }

    #[test]
    fn by_name_subscription_uses_subset_version() {
        let provider = Fixed(Some(sample_set()));
        let mut state = bound_state();

        let name = format!("{NS}/user-service");
        let Action::Respond(resp) = state.handle_request(
            &make_sub_request(TYPE_CLUSTER_LOAD_ASSIGNMENT, &[&name]),
            &provider,
        ) else {
            panic!("按名订阅应下发");
        };
        assert_eq!(resp.resources.len(), 1);
        // 单资源子集版本 = 构建期预计算的单资源版本
        let rs = provider.resources(NS).unwrap();
        assert_eq!(
            resp.version_info,
            rs.subset_version(TYPE_CLUSTER_LOAD_ASSIGNMENT, &[name])
        );
    }

    /// protoc 生成的 error_detail 用 google.rpc.Status，这里验证消息能正常编码
    #[test]
    fn nack_error_detail_encodes() {
        let status = pb::google::rpc::Status {
            message: "boom".into(),
            ..Default::default()
        };
        let mut buf = Vec::new();
        status.encode(&mut buf).expect("编码不应失败");
        assert!(!buf.is_empty());
    }

    /// `handle` 必须把 ACK / NACK 作为回执交出来：上层靠它做统计，协议判定不能只留在 core 里
    #[test]
    fn ack_and_nack_are_reported_as_feedback() {
        let provider = Fixed(Some(sample_set()));
        let mut state = bound_state();

        // 首次订阅：只有动作，没有回执
        let first = state.handle(&make_request(TYPE_CLUSTER, "", ""), &provider);
        let Action::Respond(resp) = first.action else {
            panic!("首次订阅应下发");
        };
        assert_eq!(first.feedback, Feedback::None);

        // ACK：回执带上客户端确认的版本
        let ack = state.handle(
            &make_request(TYPE_CLUSTER, &resp.version_info, &resp.nonce),
            &provider,
        );
        assert_eq!(ack.action, Action::Ignore);
        assert_eq!(
            ack.feedback,
            Feedback::Ack {
                type_url: TYPE_CLUSTER.to_string(),
                version: resp.version_info.clone(),
                service_ids: vec!["service-id".to_string()],
            }
        );

        // NACK：回执带上错误消息
        let mut nack = make_request(TYPE_CLUSTER, "", &resp.nonce);
        nack.error_detail = Some(pb::google::rpc::Status {
            message: "vhost 为空".into(),
            ..Default::default()
        });
        let handled = state.handle(&nack, &provider);
        assert_eq!(handled.action, Action::Ignore);
        assert_eq!(
            handled.feedback,
            Feedback::Nack {
                type_url: TYPE_CLUSTER.to_string(),
                version: resp.version_info.clone(),
                message: "vhost 为空".into(),
                service_ids: vec!["service-id".to_string()],
            }
        );

        // 过期 nonce：不算回执，否则会把客户端重放当成新确认重复计数
        let stale = state.handle(&make_request(TYPE_CLUSTER, "v", "999"), &provider);
        assert_eq!(stale.feedback, Feedback::None);
    }

    #[test]
    fn feedback_tracks_only_services_in_the_emitted_response() {
        let mut snapshot = Snapshot::new(NS);
        for (name, id, ip) in [
            ("orders", "service-orders", "10.0.0.1:8080"),
            ("payments", "service-payments", "10.0.0.2:8080"),
        ] {
            snapshot.service_ids.insert(name.into(), id.into());
            snapshot
                .services
                .insert(name.into(), vec![view(id, ip, 10, &[])]);
        }
        let (set, _) = ResourceSet::build(&snapshot);
        let provider = Fixed(Some(stamped(set, "1000")));
        let mut state = bound_state();
        let name = crate::resources::resource_name(NS, "orders");
        let request = make_sub_request(TYPE_CLUSTER, &[&name]);

        let response = state.handle(&request, &provider);
        let Action::Respond(response) = response.action else {
            panic!("按名订阅应收到响应");
        };
        assert_eq!(response.resources.len(), 1);
        let ack = state.handle(
            &make_request(TYPE_CLUSTER, &response.version_info, &response.nonce),
            &provider,
        );
        assert_eq!(
            ack.feedback,
            Feedback::Ack {
                type_url: TYPE_CLUSTER.to_string(),
                version: response.version_info,
                service_ids: vec!["service-orders".to_string()],
            }
        );
    }
}
