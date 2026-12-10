//! 从活性快照构建 xDS 资源集（LDS / RDS / CDS / EDS）。
//!
//! 资源构成（gRPC 客户端 LDS → RDS → CDS → EDS 级联）：
//! - 每个拨号目标（服务及 `service@tag` 变体）一个同名 Listener，内嵌 HCM 引用本服务的 RDS
//! - 每个服务一份 RouteConfiguration：主 VirtualHost + 各 tag 变体 VirtualHost
//! - 每个服务一个主 Cluster，每个 (服务, tag) 组合一个 tag-Cluster
//! - 与 Cluster 一一对应的 ClusterLoadAssignment
//!
//! 构建时一次性编码并缓存各类型的 `Any` 与「资源名 → 下标」索引，下发路径只做
//! 字节拷贝：通配订阅零编码，按名订阅零编码。
//!
//! 版本由 [`ResourceSet::stamp`] 用空间级时间戳盖上——版本是「什么时候变的」，
//! 不是「内容是什么」；判断内容变没变用 [`ResourceSet::same_content`] 逐字节比。

use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use envoy_types::pb;
use prost::Message;

use crate::snapshot::{InstanceView, Snapshot};

use crate::registration as policy;

const TYPE_LISTENER: &str = "type.googleapis.com/envoy.config.listener.v3.Listener";
const TYPE_ROUTE_CONFIG: &str = "type.googleapis.com/envoy.config.route.v3.RouteConfiguration";
const TYPE_CLUSTER: &str = "type.googleapis.com/envoy.config.cluster.v3.Cluster";
const TYPE_CLUSTER_LOAD_ASSIGNMENT: &str =
    "type.googleapis.com/envoy.config.endpoint.v3.ClusterLoadAssignment";

const HCM_FILTER_NAME: &str = "envoy.filters.network.http_connection_manager";
const HCM_TYPE_URL: &str = "type.googleapis.com/envoy.extensions.filters.network.http_connection_manager.v3.HttpConnectionManager";
const ROUTER_FILTER_NAME: &str = "envoy.filters.http.router";
const ROUTER_TYPE_URL: &str = "type.googleapis.com/envoy.extensions.filters.http.router.v3.Router";

/// 全部受支持的 type_url
const ALL_TYPES: [&str; 4] = [
    TYPE_LISTENER,
    TYPE_ROUTE_CONFIG,
    TYPE_CLUSTER,
    TYPE_CLUSTER_LOAD_ASSIGNMENT,
];

/// 拨号目标标识：服务本身，或 `service@tag` 变体。
pub fn tag_ident(service: &str, tag: &str) -> String {
    format!("{service}@{tag}")
}

/// 资源名：所有类型统一 `<namespace_id>/<标识>`（同名靠 `type_url` 区分）。
pub fn resource_name(namespace_id: &str, ident: &str) -> String {
    format!("{namespace_id}/{ident}")
}

/// 资源生成的上限（防止单个写错的注册端把资源集撑爆）
#[derive(Debug, Clone, Copy)]
pub struct Limits {
    /// 单个服务允许生成的 tag 变体上限（`0` = 不限）
    pub max_tag_variants_per_service: usize,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            max_tag_variants_per_service: 32,
        }
    }
}

/// 构建期收集的数据质量问题计数。下发侧据此暴露为指标。
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BuildReport {
    /// 无法解析为合法 `host:port` 而被跳过的实例数
    pub invalid_endpoints: usize,
    /// 同一 `(host, port)` 出现多次而被合并的次数
    pub duplicate_endpoints: usize,
    /// 标签数超过上限被截断的服务数
    pub tag_variants_truncated: usize,
    /// 资源名撞名（后生成覆盖先生成）的次数
    pub name_collisions: usize,
    /// 配了但没翻译的字段个数（`gray` / `raw`）——避免「配了却没生效」变成静默
    pub ignored_policy_fields: usize,
    /// 有策略生效的服务数
    pub services_with_policy: usize,
}

/// 从快照构建的全部 xDS 资源
#[derive(Debug, Clone)]
pub struct ResourceSet {
    /// 每个拨号目标（服务名及 `service@tag` 变体）一个同名 Listener
    pub listeners: Vec<pb::envoy::config::listener::v3::Listener>,
    /// 按服务分片的路由表（无服务时为空）
    ///
    /// Envoy / gRPC 均要求 RouteConfiguration 至少含一个 VirtualHost，
    /// 空表下发会被客户端拒绝（NACK），因此没有服务时干脆不下发。
    pub route_configs: Vec<pb::envoy::config::route::v3::RouteConfiguration>,
    /// 每个服务一个主 Cluster；每个 (服务, tag) 变体另有一个 tag-Cluster
    pub clusters: Vec<pb::envoy::config::cluster::v3::Cluster>,
    /// 与 `clusters` 一一对应的负载分配
    pub assignments: Vec<pb::envoy::config::endpoint::v3::ClusterLoadAssignment>,
    /// 各 type_url 的编码结果缓存（元素顺序与上面对应 Vec 一致）
    encoded: HashMap<&'static str, Arc<Vec<wkt::Any>>>,
    /// 各 type_url 的「资源名 → `encoded` 下标」索引
    index: HashMap<&'static str, HashMap<String, usize>>,
    /// 各 type_url 的资源所有者，与编码缓存下标一一对应；旧快照缺少 service id 时为空。
    service_ids: HashMap<&'static str, Arc<Vec<Option<String>>>>,
    /// 各 type_url 的单资源版本（与 `encoded` 下标一一对应）：取值为
    /// 「该资源最后一次变化时的空间版本」。按名订阅靠它判断自己那份变没变，
    /// 别的资源变了不会惊动本订阅。
    per_resource: HashMap<&'static str, Arc<Vec<String>>>,
    /// 空间级版本（十进制微秒串）。构建期为空，[`ResourceSet::stamp`] 之后才有值。
    space_version: String,
}

/// well-known types（envoy-types 生成树里的 google.protobuf 部分）
mod wkt {
    pub use super::pb::google::protobuf::{Any, Duration, UInt32Value};
}

impl ResourceSet {
    /// 从快照构建资源集（默认上限）。
    pub fn build(snapshot: &Snapshot) -> (Self, BuildReport) {
        Self::build_with_limits(snapshot, Limits::default())
    }

    /// 带策略构建：`policies` 是「服务名 → 已合并的策略」，没配策略的服务不在表里。
    ///
    /// **空表必须与 [`build`] 逐字节一致**——这是策略功能的兼容底线。
    pub fn build_with_policies(
        snapshot: &Snapshot,
        policies: &std::collections::BTreeMap<String, crate::policy::Policy>,
    ) -> (Self, BuildReport) {
        Self::build_with_limits_and_policies(snapshot, Limits::default(), policies)
    }

    /// 从快照构建资源集，可指定 tag 变体上限。
    ///
    /// 服务按 `BTreeMap` 序遍历、实例在端点化前按 `instance_id` 排序，
    /// 因此**同一实例集无论以什么顺序进来，产出的字节与版本号都相同**。
    pub fn build_with_limits(snapshot: &Snapshot, limits: Limits) -> (Self, BuildReport) {
        Self::build_with_limits_and_policies(snapshot, limits, &Default::default())
    }

    fn build_with_limits_and_policies(
        snapshot: &Snapshot,
        limits: Limits,
        policies: &std::collections::BTreeMap<String, crate::policy::Policy>,
    ) -> (Self, BuildReport) {
        let mut report = BuildReport::default();
        let ns = &snapshot.namespace_id;
        let mut listeners = Vec::new();
        let mut clusters = Vec::new();
        let mut assignments = Vec::new();
        let mut route_configs = Vec::new();
        let mut listener_service_ids = Vec::new();
        let mut route_service_ids = Vec::new();
        let mut cluster_service_ids = Vec::new();
        let mut assignment_service_ids = Vec::new();

        for (service, instances) in &snapshot.services {
            let service_id = snapshot.service_ids.get(service).cloned();
            // 策略按**服务名**匹配：tag 变体继承该服务的策略（策略只管服务，不管变体）
            let overlay = crate::translate::overlay(policies.get(service));
            if policies.contains_key(service) {
                report.services_with_policy += 1;
            }
            report.ignored_policy_fields += overlay.ignored.len();

            // 本服务的路由表：主 vhost + 各 tag 变体 vhost，服务之间彼此独立
            let mut vhosts = Vec::new();

            let all: Vec<&InstanceView> = instances.iter().collect();
            // tag 先算出来：灰度要用它判断「tag 集群在不在」，指向不存在的集群会让整份 RDS 被拒
            let tags = limited_tags(instances, limits, &mut report);

            clusters.push(build_cluster(&resource_name(ns, service), &overlay));
            cluster_service_ids.push(service_id.clone());
            assignments.push(build_assignment(ns, service, &all, &mut report));
            assignment_service_ids.push(service_id.clone());
            vhosts.push(build_vhost(&resource_name(ns, service), &overlay, &tags));
            // Listener 名 = 拨号目标（gRPC 客户端按名请求 LDS）
            listeners.push(build_listener(&resource_name(ns, service)));
            listener_service_ids.push(service_id.clone());

            // tag-cluster：每个 (服务, tag) 组合，仅含带该 tag 的实例
            for tag in &tags {
                let ident = tag_ident(service, tag);
                let tagged: Vec<&InstanceView> = instances
                    .iter()
                    .filter(|ins| ins.tags.contains(tag))
                    .collect();

                clusters.push(build_cluster(&resource_name(ns, &ident), &overlay));
                cluster_service_ids.push(service_id.clone());
                assignments.push(build_assignment(ns, &ident, &tagged, &mut report));
                assignment_service_ids.push(service_id.clone());
                // tag 变体自己不再分流：灰度只作用于主 vhost 的默认路由
                vhosts.push(build_vhost(&resource_name(ns, &ident), &overlay, &[]));
                listeners.push(build_listener(&resource_name(ns, &ident)));
                listener_service_ids.push(service_id.clone());
            }

            route_configs.push(build_route_config(&resource_name(ns, service), vhosts));
            route_service_ids.push(service_id);
        }

        let mut set = Self {
            listeners,
            route_configs,
            clusters,
            assignments,
            encoded: HashMap::new(),
            index: HashMap::new(),
            service_ids: HashMap::from([
                (TYPE_LISTENER, Arc::new(listener_service_ids)),
                (TYPE_ROUTE_CONFIG, Arc::new(route_service_ids)),
                (TYPE_CLUSTER, Arc::new(cluster_service_ids)),
                (
                    TYPE_CLUSTER_LOAD_ASSIGNMENT,
                    Arc::new(assignment_service_ids),
                ),
            ]),
            per_resource: HashMap::new(),
            space_version: String::new(),
        };

        for type_url in ALL_TYPES {
            let anys = set.encode_uncached(type_url);
            // 资源名 → 下标（与 anys 顺序一致）；重名 = 两个拨号目标解析到同一资源，
            // 后写覆盖先写、端点混发（服务名或 tag 含 `@` 时会发生）——必须计数
            let names = set.resource_names(type_url);
            let mut index: HashMap<String, usize> = HashMap::with_capacity(names.len());
            for (i, name) in names.iter().enumerate() {
                if index.insert(name.clone(), i).is_some() {
                    report.name_collisions += 1;
                }
            }
            set.encoded.insert(type_url, Arc::new(anys));
            set.index.insert(type_url, index);
        }

        (set, report)
    }

    /// 该类型全部资源的名字（顺序与 `encode` 输出一致）
    fn resource_names(&self, type_url: &str) -> Vec<String> {
        match type_url {
            TYPE_LISTENER => self.listeners.iter().map(|l| l.name.clone()).collect(),
            TYPE_ROUTE_CONFIG => self
                .route_configs
                .iter()
                .map(|rc| rc.name.clone())
                .collect(),
            TYPE_CLUSTER => self.clusters.iter().map(|c| c.name.clone()).collect(),
            TYPE_CLUSTER_LOAD_ASSIGNMENT => self
                .assignments
                .iter()
                .map(|a| a.cluster_name.clone())
                .collect(),
            _ => Vec::new(),
        }
    }

    /// 按类型编码资源为 Any 列表（用于 DiscoveryResponse.resources）
    ///
    /// 返回缓存内容的拷贝；`Any` 只是 `type_url + bytes`，
    /// 拷贝成本远低于重新 protobuf 编码。
    pub fn encode(&self, type_url: &str) -> Vec<wkt::Any> {
        self.encoded
            .get(type_url)
            .map(|cache| cache.as_ref().clone())
            .unwrap_or_default()
    }

    /// 未缓存的编码（仅在构建期使用）
    fn encode_uncached(&self, type_url: &str) -> Vec<wkt::Any> {
        match type_url {
            TYPE_LISTENER => self
                .listeners
                .iter()
                .map(|l| encode_any(l, TYPE_LISTENER))
                .collect(),
            TYPE_ROUTE_CONFIG => self
                .route_configs
                .iter()
                .map(|rc| encode_any(rc, TYPE_ROUTE_CONFIG))
                .collect(),
            TYPE_CLUSTER => self
                .clusters
                .iter()
                .map(|c| encode_any(c, TYPE_CLUSTER))
                .collect(),
            TYPE_CLUSTER_LOAD_ASSIGNMENT => self
                .assignments
                .iter()
                .map(|a| encode_any(a, TYPE_CLUSTER_LOAD_ASSIGNMENT))
                .collect(),
            _ => Vec::new(),
        }
    }

    /// 给资源集盖上空间版本，并逐个资源算出「它自己的版本」。
    ///
    /// 规则：与上一版**同名同字节**的资源沿用上一版的版本号；新增或内容变化的
    /// 资源取本次的空间版本。因此按名订阅只在自己那份变化时才会被重推——
    /// 版本是时间，但传播单位仍然是单个资源。
    ///
    /// `previous` 为空（进程刚起来、或该空间首次有资源）时，全部资源都取当前空间版本。
    pub fn stamp(&mut self, space_version: &str, previous: Option<&ResourceSet>) {
        let mut per_resource: HashMap<&'static str, Arc<Vec<String>>> = HashMap::new();

        for type_url in ALL_TYPES {
            let names = self.resource_names(type_url);
            let current = self.encoded.get(type_url);
            let previous_encoded = previous.and_then(|p| p.encoded.get(type_url));
            let previous_index = previous.and_then(|p| p.index.get(type_url));
            let previous_versions = previous.and_then(|p| p.per_resource.get(type_url));

            let versions: Vec<String> = names
                .iter()
                .enumerate()
                .map(|(i, name)| {
                    let unchanged = match (previous_encoded, previous_index, previous_versions) {
                        (Some(before), Some(before_index), Some(before_versions)) => {
                            match (before_index.get(name), current.and_then(|c| c.get(i))) {
                                (Some(&j), Some(now)) => {
                                    before.get(j).is_some_and(|old| old.value == now.value)
                                        && before_versions
                                            .get(j)
                                            .is_some_and(|version| !version.is_empty())
                                }
                                _ => false,
                            }
                        }
                        _ => false,
                    };
                    if unchanged {
                        // 上一版同一位置就是同名资源（index 按名字建立），可直接取
                        let j = previous_index
                            .and_then(|index| index.get(name))
                            .copied()
                            .expect("未变化的资源一定能在上一版找到下标");
                        previous_versions
                            .and_then(|versions| versions.get(j))
                            .cloned()
                            .unwrap_or_else(|| space_version.to_string())
                    } else {
                        space_version.to_string()
                    }
                })
                .collect();

            per_resource.insert(type_url, Arc::new(versions));
        }

        self.per_resource = per_resource;
        self.space_version = space_version.to_string();
    }

    /// 两份资源集的内容是否完全一致（不看版本）。
    ///
    /// 四个 `type_url` 的编码字节逐一比较即可：编码只依赖资源本身，
    /// 版本是 `DiscoveryResponse` 的字段，不在资源字节里。
    pub fn same_content(&self, other: &ResourceSet) -> bool {
        ALL_TYPES.iter().all(|type_url| {
            match (self.encoded.get(type_url), other.encoded.get(type_url)) {
                (Some(a), Some(b)) => a.as_ref() == b.as_ref(),
                (None, None) => true,
                _ => false,
            }
        })
    }

    /// 空间级版本（通配订阅看到的就是它）。未 `stamp` 时为空串。
    ///
    /// 参数 `type_url` 保留是为了调用点不区分类型——版本是空间级的，
    /// 四类资源共用同一个时间戳，靠 `type_url` 区分的是资源而不是版本。
    pub fn version(&self, _type_url: &str) -> String {
        debug_assert!(
            !self.space_version.is_empty(),
            "资源集尚未 stamp，版本为空会让客户端收到空 version_info"
        );
        self.space_version.clone()
    }

    /// 该类型是否有实际资源（用于判断是否需要下发）
    pub fn has_resources(&self, type_url: &str) -> bool {
        self.encoded
            .get(type_url)
            .map(|cache| !cache.is_empty())
            .unwrap_or(false)
    }

    /// 订阅视角下的资源子集：`(资源, 版本号)`
    ///
    /// 空 `names` = 通配，返回整份缓存与空间版本。按名订阅按索引挑缓存字节，
    /// 不做 protobuf 编码；版本取所订资源版本的最大值——只有这些资源变了才会变。
    pub fn subset(&self, type_url: &str, names: &[String]) -> (Vec<wkt::Any>, String) {
        if names.is_empty() {
            return (self.encode(type_url), self.version(type_url));
        }

        let Some(cache) = self.encoded.get(type_url) else {
            return (Vec::new(), self.version(type_url));
        };
        let Some(index) = self.index.get(type_url) else {
            return (Vec::new(), self.version(type_url));
        };

        // 按资源集顺序（而非客户端传入顺序）收集，保证同一订阅集合的版本号稳定
        let mut hits: Vec<usize> = names
            .iter()
            .filter_map(|name| index.get(name).copied())
            .collect();
        hits.sort_unstable();
        hits.dedup();

        if hits.is_empty() {
            // 订阅了不存在的资源：空集也要有版本，跟随空间版本
            return (Vec::new(), self.version(type_url));
        }

        let resources = hits.iter().map(|i| cache[*i].clone()).collect();
        (resources, self.subset_version_of_hits(type_url, &hits))
    }

    /// 服务 id 集合，与 `subset` 实际返回的资源范围一致。
    ///
    /// 仅返回资源确实携带的服务 id；旧快照或资源名冲突导致无法建立映射时不猜测归属。
    pub fn service_ids_for_subset(&self, type_url: &str, names: &[String]) -> Vec<String> {
        let Some(service_ids) = self.service_ids.get(type_url) else {
            return Vec::new();
        };
        let hits: Vec<usize> = if names.is_empty() {
            (0..service_ids.len()).collect()
        } else {
            let Some(index) = self.index.get(type_url) else {
                return Vec::new();
            };
            let mut hits: Vec<usize> = names
                .iter()
                .filter_map(|name| index.get(name).copied())
                .collect();
            hits.sort_unstable();
            hits.dedup();
            hits
        };

        hits.into_iter()
            .filter_map(|index| service_ids.get(index).and_then(Option::as_ref))
            .cloned()
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect()
    }

    /// 订阅视角下的版本号（不克隆资源）
    pub fn subset_version(&self, type_url: &str, names: &[String]) -> String {
        if names.is_empty() {
            return self.version(type_url);
        }
        let (Some(index), Some(_)) = (self.index.get(type_url), self.per_resource.get(type_url))
        else {
            return self.version(type_url);
        };

        let mut hits: Vec<usize> = names
            .iter()
            .filter_map(|name| index.get(name).copied())
            .collect();
        hits.sort_unstable();
        hits.dedup();
        if hits.is_empty() {
            return self.version(type_url);
        }
        self.subset_version_of_hits(type_url, &hits)
    }

    /// 命中资源里取最大版本：版本是时间戳，最大者就是这组资源最近一次变化的时间。
    /// 任何一个资源变化都会把它的版本推到当前空间版本，因而最大值必然变大。
    ///
    /// 订阅范围变化（收窄/换资源）不体现在版本里——那是订阅事件，
    /// 由 `StreamState` 直接触发重算，同一个空间版本下发不同子集是正常语义。
    fn subset_version_of_hits(&self, type_url: &str, hits: &[usize]) -> String {
        self.per_resource
            .get(type_url)
            .and_then(|versions| {
                hits.iter()
                    .filter_map(|i| versions.get(*i))
                    .filter_map(|version| version.parse::<i64>().ok())
                    .max()
            })
            .map(|version| version.to_string())
            .unwrap_or_else(|| self.version(type_url))
    }
}

/// ADS ConfigSource（所有动态资源统一走 ADS）
fn ads_config_source() -> pb::envoy::config::core::v3::ConfigSource {
    use pb::envoy::config::core::v3 as core;

    core::ConfigSource {
        config_source_specifier: Some(core::config_source::ConfigSourceSpecifier::Ads(
            core::AggregatedConfigSource {},
        )),
        ..Default::default()
    }
}

/// 构建 EDS 类型的 Cluster（ROUND_ROBIN）
///
/// 注意：`lb_policy` 为 `ROUND_ROBIN`，端点级 `load_balancing_weight` 只是如实透传，
/// 是否生效取决于客户端实现——不要在文档里暗示权重一定生效。
fn build_cluster(
    name: &str,
    overlay: &crate::translate::Overlay,
) -> pb::envoy::config::cluster::v3::Cluster {
    use pb::envoy::config::cluster::v3 as cluster_pb;

    let mut cluster = cluster_pb::Cluster {
        name: name.to_string(),
        cluster_discovery_type: Some(cluster_pb::cluster::ClusterDiscoveryType::Type(
            cluster_pb::cluster::DiscoveryType::Eds as i32,
        )),
        eds_cluster_config: Some(cluster_pb::cluster::EdsClusterConfig {
            eds_config: Some(ads_config_source()),
            service_name: String::new(),
        }),
        lb_policy: cluster_pb::cluster::LbPolicy::RoundRobin as i32,
        connect_timeout: Some(wkt::Duration {
            seconds: 5,
            ..Default::default()
        }),
        ..Default::default()
    };
    // 策略覆盖：不配就是上面这套默认，逐字节不变
    if let Some(lb) = overlay.cluster.lb {
        cluster.lb_policy = lb as i32;
    }
    if let Some(max) = overlay.cluster.max_connections {
        cluster.circuit_breakers = Some(core_break(cluster_pb::CircuitBreakers {
            thresholds: vec![cluster_pb::circuit_breakers::Thresholds {
                max_connections: Some(wkt::UInt32Value { value: max }),
                ..Default::default()
            }],
            ..Default::default()
        }));
    }
    if let Some(check) = overlay.cluster.health_check.clone() {
        cluster.health_checks = vec![check];
    }
    // 被动检查：数据面按真实请求自己摘实例，控制面不参与判定
    if let Some(outlier) = overlay.cluster.outlier_detection.clone() {
        cluster.outlier_detection = Some(outlier);
    }
    cluster
}

/// 直接给 `CircuitBreakers` 包一层（类型别名只是为了让上面的代码短一点）。
fn core_break(
    value: pb::envoy::config::cluster::v3::CircuitBreakers,
) -> pb::envoy::config::cluster::v3::CircuitBreakers {
    value
}

/// 构建 ClusterLoadAssignment：实例 → LbEndpoint（host:port + 权重）
///
/// 同一 `(host, port)` 出现多次会被合并为一个端点（保留较大权重），
/// 否则流量会翻倍且权重错乱。端点按 `instance_id` 排序，保证版本与顺序无关。
fn build_assignment(
    namespace_id: &str,
    ident: &str,
    instances: &[&InstanceView],
    report: &mut BuildReport,
) -> pb::envoy::config::endpoint::v3::ClusterLoadAssignment {
    use pb::envoy::config::core::v3 as core;
    use pb::envoy::config::endpoint::v3 as endpoint_pb;

    let name = resource_name(namespace_id, ident);

    // 先按 id 排序再生成端点：实例顺序不得影响版本号
    let mut sorted: Vec<&InstanceView> = instances.to_vec();
    sorted.sort_by(|a, b| a.instance_key.cmp(&b.instance_key));

    let mut endpoints: Vec<endpoint_pb::LbEndpoint> = Vec::with_capacity(sorted.len());
    // (host, port) → 已写入的端点下标，用于去重
    let mut seen: HashMap<(String, u16), usize> = HashMap::with_capacity(sorted.len());

    for ins in sorted {
        if policy::validate_endpoint(&ins.host, ins.port).is_err() {
            report.invalid_endpoints += 1;
            continue;
        }
        // 权重 0 在 xDS 中无效，钳制为 1
        let weight = ins.weight.max(1);

        if let Some(&existing) = seen.get(&(ins.host.clone(), ins.port)) {
            // 重复端点：保留较大权重，避免「同一后端在 CLA 里出现两次」
            let slot = &mut endpoints[existing];
            let current = slot.load_balancing_weight.map_or(1, |w| w.value);
            slot.load_balancing_weight = Some(wkt::UInt32Value {
                value: weight.max(current),
            });
            report.duplicate_endpoints += 1;
            continue;
        }

        seen.insert((ins.host.clone(), ins.port), endpoints.len());
        endpoints.push(endpoint_pb::LbEndpoint {
            load_balancing_weight: Some(wkt::UInt32Value { value: weight }),
            host_identifier: Some(endpoint_pb::lb_endpoint::HostIdentifier::Endpoint(
                endpoint_pb::Endpoint {
                    address: Some(core::Address {
                        address: Some(core::address::Address::SocketAddress(core::SocketAddress {
                            protocol: core::socket_address::Protocol::Tcp as i32,
                            address: ins.host.clone(),
                            port_specifier: Some(core::socket_address::PortSpecifier::PortValue(
                                u32::from(ins.port),
                            )),
                            ..Default::default()
                        })),
                    }),
                    ..Default::default()
                },
            )),
            ..Default::default()
        });
    }

    endpoint_pb::ClusterLoadAssignment {
        cluster_name: name,
        endpoints: vec![endpoint_pb::LocalityLbEndpoints {
            lb_endpoints: endpoints,
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// 构建 VirtualHost：domain 匹配拨号目标，路由到同名 cluster
///
/// `tags` 决定灰度能不能生效：策略里写了 `gray.tag`，但当前没有实例带这个标签时，
/// 指向 `service@tag` 集群的 `weighted_clusters` 会让 Envoy 整份 RDS 拒收——
/// 此时退回「只有主集群」，配置无效但不把数据面打挂。tag 变体自身传空切片，不再二次分流。
fn build_vhost(
    ident: &str,
    overlay: &crate::translate::Overlay,
    tags: &[String],
) -> pb::envoy::config::route::v3::VirtualHost {
    use pb::envoy::config::route::v3 as route_pb;

    // 灰度：weight 1~99 走加权，100 直接全量切过去（Envoy 的 ClusterWeight 不接受 0 权重）
    let gray = overlay
        .route
        .gray
        .as_ref()
        .filter(|gray| tags.iter().any(|tag| tag == &gray.tag));
    let cluster_specifier = match gray {
        None => route_pb::route_action::ClusterSpecifier::Cluster(ident.to_string()),
        Some(gray) if gray.weight >= 100 => {
            route_pb::route_action::ClusterSpecifier::Cluster(tag_ident(ident, &gray.tag))
        }
        Some(gray) => {
            route_pb::route_action::ClusterSpecifier::WeightedClusters(route_pb::WeightedCluster {
                clusters: vec![
                    route_pb::weighted_cluster::ClusterWeight {
                        name: ident.to_string(),
                        weight: Some(wkt::UInt32Value {
                            value: 100 - gray.weight,
                        }),
                        ..Default::default()
                    },
                    route_pb::weighted_cluster::ClusterWeight {
                        name: tag_ident(ident, &gray.tag),
                        weight: Some(wkt::UInt32Value { value: gray.weight }),
                        ..Default::default()
                    },
                ],
                ..Default::default()
            })
        }
    };

    // 默认路由：「/ → 本服务」，超时默认 0（gRPC 要求，由应用层控制）
    let mut default_route = route_pb::Route {
        r#match: Some(route_pb::RouteMatch {
            path_specifier: Some(route_pb::route_match::PathSpecifier::Prefix(
                "/".to_string(),
            )),
            ..Default::default()
        }),
        action: Some(route_pb::route::Action::Route(route_pb::RouteAction {
            cluster_specifier: Some(cluster_specifier),
            timeout: Some(wkt::Duration {
                seconds: 0,
                nanos: 0,
            }),
            ..Default::default()
        })),
        ..Default::default()
    };
    if let Some(action) = default_route.action.as_mut()
        && let route_pb::route::Action::Route(action) = action
    {
        if let Some(timeout) = overlay.route.timeout {
            action.timeout = Some(timeout);
        }
        if let Some(retry) = overlay.route.retry.clone() {
            action.retry_policy = Some(retry);
        }
    }

    // 策略里的额外路由插在默认路由**之前**：更具体的匹配先命中
    let mut routes: Vec<route_pb::Route> = overlay
        .route
        .extra
        .iter()
        .cloned()
        .map(|mut route| {
            if let Some(matched) = route.r#match.take() {
                route.r#match = Some(matched);
            }
            route.action = Some(route_pb::route::Action::Route(route_pb::RouteAction {
                cluster_specifier: Some(route_pb::route_action::ClusterSpecifier::Cluster(
                    ident.to_string(),
                )),
                timeout: overlay.route.timeout,
                retry_policy: overlay.route.retry.clone(),
                ..Default::default()
            }));
            route
        })
        .collect();
    routes.push(default_route);

    route_pb::VirtualHost {
        name: format!("{ident}-vhost"),
        domains: vec![ident.to_string()],
        routes,
        ..Default::default()
    }
}

/// 构建拨号目标同名 Listener：api_listener 内嵌 HCM（RDS 引用本服务路由表）+ router filter
///
/// gRPC 客户端按拨号目标名请求 LDS，Listener 名必须与目标一致（gRFC A27）。
/// 路由表名与 Listener 名相同（`{ns}/{service}`），同一服务的所有 tag 变体共用一份。
fn build_listener(name: &str) -> pb::envoy::config::listener::v3::Listener {
    use pb::envoy::config::core::v3 as core;
    use pb::envoy::config::listener::v3 as listener_pb;
    use pb::envoy::extensions::filters::network::http_connection_manager::v3 as hcm_pb;

    let hcm = hcm_pb::HttpConnectionManager {
        stat_prefix: "ingress".to_string(),
        route_specifier: Some(hcm_pb::http_connection_manager::RouteSpecifier::Rds(
            hcm_pb::Rds {
                config_source: Some(ads_config_source()),
                route_config_name: name.to_string(),
            },
        )),
        http_filters: vec![hcm_pb::HttpFilter {
            name: ROUTER_FILTER_NAME.to_string(),
            // 空 Router 消息（编码为零字节），无需引入 router proto 类型
            config_type: Some(hcm_pb::http_filter::ConfigType::TypedConfig(wkt::Any {
                type_url: ROUTER_TYPE_URL.to_string(),
                value: Vec::new(),
            })),
            ..Default::default()
        }],
        ..Default::default()
    };

    listener_pb::Listener {
        name: name.to_string(),
        // 客户端侧 Listener 地址无实际意义，占位 0.0.0.0:0
        address: Some(core::Address {
            address: Some(core::address::Address::SocketAddress(core::SocketAddress {
                protocol: core::socket_address::Protocol::Tcp as i32,
                address: "0.0.0.0".to_string(),
                port_specifier: Some(core::socket_address::PortSpecifier::PortValue(0)),
                ..Default::default()
            })),
        }),
        // gRPC 客户端路径：api_listener 内嵌 HCM（gRFC A27）
        api_listener: Some(listener_pb::ApiListener {
            api_listener: Some(encode_any(&hcm, HCM_TYPE_URL)),
        }),
        // Envoy 兼容路径：filter_chains + HCM filter
        filter_chains: vec![listener_pb::FilterChain {
            filters: vec![listener_pb::Filter {
                name: HCM_FILTER_NAME.to_string(),
                config_type: Some(listener_pb::filter::ConfigType::TypedConfig(encode_any(
                    &hcm,
                    HCM_TYPE_URL,
                ))),
            }],
            ..Default::default()
        }],
        ..Default::default()
    }
}

/// 构建单个服务的 RouteConfiguration：只含该服务（及其 tag 变体）的 VirtualHost
fn build_route_config(
    name: &str,
    vhosts: Vec<pb::envoy::config::route::v3::VirtualHost>,
) -> pb::envoy::config::route::v3::RouteConfiguration {
    pb::envoy::config::route::v3::RouteConfiguration {
        name: name.to_string(),
        virtual_hosts: vhosts,
        ..Default::default()
    }
}

/// 收集实例的去重标签（有序，保证资源生成稳定）
fn distinct_tags(instances: &[InstanceView]) -> BTreeSet<String> {
    instances
        .iter()
        .flat_map(|ins| ins.tags.iter())
        .cloned()
        .collect()
}

/// 收集标签，并在超过上限时截断（护栏，避免资源数被注册端撑爆）
fn limited_tags(
    instances: &[InstanceView],
    limits: Limits,
    report: &mut BuildReport,
) -> Vec<String> {
    let tags = distinct_tags(instances);
    if limits.max_tag_variants_per_service == 0 || tags.len() <= limits.max_tag_variants_per_service
    {
        return tags.into_iter().collect();
    }

    report.tag_variants_truncated += 1;
    tags.into_iter()
        .take(limits.max_tag_variants_per_service)
        .collect()
}

/// 编码 protobuf 消息为 Any
fn encode_any<M: Message>(msg: &M, type_url: &str) -> wkt::Any {
    let mut buf = Vec::new();
    // Vec 预分配编码不会失败
    msg.encode(&mut buf).expect("protobuf 编码到 Vec 不会失败");
    wkt::Any {
        type_url: type_url.to_string(),
        value: buf,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NS: &str = "01a1fd80-a232-7287-b44d-179af2807f7c";

    fn view(id: &str, endpoint: &str, weight: u32, tags: &[&str]) -> InstanceView {
        let (host, port) = policy::parse_endpoint(endpoint).expect("测试端点必须合法");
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

    fn sample_snapshot() -> Snapshot {
        let mut snapshot = Snapshot::new(NS);
        snapshot.services.insert(
            "user-service".into(),
            vec![
                view("u1", "10.0.0.1:8080", 10, &["area=hz"]),
                view("u2", "10.0.0.2:8081", 20, &["area=sh"]),
            ],
        );
        snapshot.services.insert(
            "order-service".into(),
            vec![view("o1", "10.0.1.1:9090", 1, &[])],
        );
        snapshot
    }

    #[test]
    fn names_follow_convention() {
        assert_eq!(resource_name(NS, "orders"), format!("{NS}/orders"));
        assert_eq!(tag_ident("orders", "area=hz"), "orders@area=hz");
        assert_eq!(
            resource_name(NS, &tag_ident("orders", "area=hz")),
            format!("{NS}/orders@area=hz")
        );
    }

    #[test]
    fn listener_name_is_dial_target() {
        let (set, _) = ResourceSet::build(&sample_snapshot());
        let names: Vec<_> = set.listeners.iter().map(|l| l.name.clone()).collect();
        assert!(names.contains(&format!("{NS}/user-service")));
        assert!(names.contains(&format!("{NS}/user-service@area=hz")));
        assert!(names.contains(&format!("{NS}/user-service@area=sh")));
        assert!(names.contains(&format!("{NS}/order-service")));
    }

    #[test]
    fn build_cluster_shape() {
        let (set, _) = ResourceSet::build(&sample_snapshot());
        let cluster = &set.clusters[0];
        assert_eq!(cluster.name, format!("{NS}/order-service"));
        assert_eq!(
            cluster.lb_policy,
            pb::envoy::config::cluster::v3::cluster::LbPolicy::RoundRobin as i32
        );
        assert!(matches!(
            cluster.cluster_discovery_type,
            Some(pb::envoy::config::cluster::v3::cluster::ClusterDiscoveryType::Type(t))
                if t == pb::envoy::config::cluster::v3::cluster::DiscoveryType::Eds as i32
        ));
        let eds = cluster.eds_cluster_config.as_ref().unwrap();
        let cs = eds.eds_config.as_ref().unwrap();
        assert!(matches!(
            cs.config_source_specifier,
            Some(pb::envoy::config::core::v3::config_source::ConfigSourceSpecifier::Ads(_))
        ));
    }

    #[test]
    fn assignment_endpoints_and_weight_clamp() {
        let mut snapshot = Snapshot::new(NS);
        snapshot.services.insert(
            "svc".into(),
            vec![
                view("a", "10.0.0.1:8080", 10, &[]),
                view("b", "10.0.0.2:8081", 0, &[]),
            ],
        );
        let (set, report) = ResourceSet::build(&snapshot);

        assert_eq!(report.invalid_endpoints, 0);
        let cla = &set.assignments[0];
        assert_eq!(cla.cluster_name, format!("{NS}/svc"));
        let eps = &cla.endpoints[0].lb_endpoints;
        assert_eq!(eps.len(), 2);
        // 端点按 instance_id 排序
        assert_eq!(
            eps[0].load_balancing_weight.as_ref().map(|w| w.value),
            Some(10)
        );
        assert_eq!(
            eps[1].load_balancing_weight.as_ref().map(|w| w.value),
            Some(1),
            "权重 0 应钳制为 1"
        );

        let ep = match &eps[0].host_identifier {
            Some(pb::envoy::config::endpoint::v3::lb_endpoint::HostIdentifier::Endpoint(e)) => e,
            _ => panic!("期望 Endpoint"),
        };
        let addr = ep.address.as_ref().unwrap();
        match &addr.address {
            Some(pb::envoy::config::core::v3::address::Address::SocketAddress(sa)) => {
                assert_eq!(sa.address, "10.0.0.1");
                assert_eq!(
                    sa.port_specifier,
                    Some(
                        pb::envoy::config::core::v3::socket_address::PortSpecifier::PortValue(8080)
                    )
                );
            }
            _ => panic!("期望 SocketAddress"),
        }
    }

    /// 同一 (host, port) 多实例并存不得产生重复端点，保留较大权重
    #[test]
    fn assignment_dedupes_same_host_port() {
        let mut snapshot = Snapshot::new(NS);
        snapshot.services.insert(
            "svc".into(),
            vec![
                view("old", "10.0.0.1:8080", 5, &[]),
                view("new", "10.0.0.1:8080", 20, &[]),
            ],
        );
        let (set, report) = ResourceSet::build(&snapshot);

        assert_eq!(report.duplicate_endpoints, 1);
        let eps = &set.assignments[0].endpoints[0].lb_endpoints;
        assert_eq!(eps.len(), 1, "同 host:port 应合并为一个端点");
        assert_eq!(
            eps[0].load_balancing_weight.as_ref().map(|w| w.value),
            Some(20)
        );
    }

    /// 非法端点被跳过并计数
    #[test]
    fn invalid_endpoint_is_skipped_and_counted() {
        let mut bad = view("bad", "10.0.0.1:8080", 1, &[]);
        bad.host = String::new(); // 伪造非法端点
        let mut snapshot = Snapshot::new(NS);
        snapshot
            .services
            .insert("svc".into(), vec![view("ok", "10.0.0.2:8081", 1, &[]), bad]);
        let (set, report) = ResourceSet::build(&snapshot);

        assert_eq!(report.invalid_endpoints, 1);
        let eps = &set.assignments[0].endpoints[0].lb_endpoints;
        assert_eq!(eps.len(), 1, "非法端点不应出现在 CLA 里");
    }

    /// 版本由调用方按空间时间戳盖：同一内容无论构建多少次、插入顺序如何，
    /// 字节一致；版本相同与否只看 stamp 给的值。
    #[test]
    fn version_comes_from_stamp_not_content() {
        let a = sample_snapshot();
        let mut b = Snapshot::new(NS);
        // 逆序插入 + 调换服务插入顺序
        b.services.insert(
            "order-service".into(),
            vec![view("o1", "10.0.1.1:9090", 1, &[])],
        );
        b.services.insert(
            "user-service".into(),
            vec![
                view("u2", "10.0.0.2:8081", 20, &["area=sh"]),
                view("u1", "10.0.0.1:8080", 10, &["area=hz"]),
            ],
        );

        let (mut set_a, _) = ResourceSet::build(&a);
        let (mut set_b, _) = ResourceSet::build(&b);
        set_a.stamp("1000", None);
        set_b.stamp("1000", None);

        for type_url in ALL_TYPES {
            assert_eq!(
                set_a.encode(type_url),
                set_b.encode(type_url),
                "{type_url} 字节应一致"
            );
            assert_eq!(set_a.version(type_url), "1000", "通配版本 = 空间版本");
            assert_eq!(set_a.subset_version(type_url, &[]), "1000");
        }

        // 内容相同、时间不同：版本跟着时间走，内容判等与版本无关
        let (mut later, _) = ResourceSet::build(&a);
        later.stamp("2000", None);
        assert!(set_a.same_content(&later), "内容一致就该判等，不看版本");
        assert_ne!(set_a.version(TYPE_CLUSTER), later.version(TYPE_CLUSTER));
    }

    /// 只有变化的资源拿到新版本：其余资源的按名订阅不应被惊动
    #[test]
    fn stamp_advances_only_changed_resources() {
        let (mut before, _) = ResourceSet::build(&sample_snapshot());
        before.stamp("1000", None);

        // 只动 order-service 的端点，user-service 不变
        let mut snapshot = Snapshot::new(NS);
        snapshot.services.insert(
            "user-service".into(),
            vec![
                view("u1", "10.0.0.1:8080", 10, &["area=hz"]),
                view("u2", "10.0.0.2:8081", 20, &["area=sh"]),
            ],
        );
        snapshot.services.insert(
            "order-service".into(),
            vec![view("o1", "10.0.9.9:9090", 1, &[])],
        );

        let (mut after, _) = ResourceSet::build(&snapshot);
        assert!(!after.same_content(&before), "端点变了应判为不同");
        after.stamp("2000", Some(&before));

        let user = format!("{NS}/user-service");
        let order = format!("{NS}/order-service");
        assert_eq!(after.version(TYPE_CLUSTER), "2000", "通配取空间版本");
        // 端点变了 → CLA 变，Cluster 本身没变（只有名字与 LB 策略）
        let version_of =
            |type_url: &str, name: &str| after.subset_version(type_url, &[name.to_string()]);
        assert_eq!(
            version_of(TYPE_CLUSTER_LOAD_ASSIGNMENT, &user),
            "1000",
            "没变的资源必须留在旧版本上"
        );
        assert_eq!(
            version_of(TYPE_CLUSTER_LOAD_ASSIGNMENT, &order),
            "2000",
            "变了的资源取新版本"
        );
        assert_eq!(
            after.subset_version(TYPE_CLUSTER_LOAD_ASSIGNMENT, &[user.clone(), order.clone()]),
            "2000",
            "多资源订阅取最大值"
        );
        assert_eq!(
            version_of(TYPE_CLUSTER, &order),
            "1000",
            "只是端点变化时，Cluster 资源本身不该被判为变更"
        );

        // 再加一个没见过的资源：它拿当前空间版本
        let mut third = snapshot.clone();
        third.services.insert(
            "pay-service".into(),
            vec![view("p1", "10.0.3.1:7070", 1, &[])],
        );
        let (mut newest, _) = ResourceSet::build(&third);
        newest.stamp("3000", Some(&after));
        assert_eq!(
            newest.subset_version(TYPE_CLUSTER_LOAD_ASSIGNMENT, &[format!("{NS}/pay-service")]),
            "3000",
            "新出现的资源拿当前空间版本"
        );
    }

    #[test]
    fn empty_snapshot_produces_no_resources() {
        let snapshot = Snapshot::new(NS);
        let (mut set, report) = ResourceSet::build(&snapshot);
        set.stamp("1000", None);
        assert_eq!(report, BuildReport::default());
        for type_url in ALL_TYPES {
            assert!(!set.has_resources(type_url));
            assert_eq!(set.version(type_url), "1000", "空集也有空间版本");
            assert_eq!(set.encode(type_url), Vec::<wkt::Any>::new());
        }
    }

    #[test]
    fn tag_variants_are_capped() {
        let tags: Vec<String> = (0..40).map(|i| format!("t{i}")).collect();
        let mut snapshot = Snapshot::new(NS);
        snapshot.services.insert(
            "svc".into(),
            vec![view(
                "i",
                "10.0.0.1:8080",
                1,
                &tags.iter().map(String::as_str).collect::<Vec<_>>(),
            )],
        );
        let (set, report) = ResourceSet::build_with_limits(&snapshot, Limits::default());

        assert_eq!(report.tag_variants_truncated, 1);
        // 1 主 + 32 tag 变体
        assert_eq!(set.clusters.len(), 33);
        assert_eq!(set.listeners.len(), 33);
        assert_eq!(set.assignments.len(), 33);
        // 每个服务一份 RDS
        assert_eq!(set.route_configs.len(), 1);
    }

    #[test]
    fn subset_returns_stable_version() {
        let (mut set, _) = ResourceSet::build(&sample_snapshot());
        set.stamp("1000", None);

        // 通配
        let (resources, version) = set.subset(TYPE_CLUSTER, &[]);
        assert_eq!(resources.len(), set.clusters.len());
        assert_eq!(version, set.version(TYPE_CLUSTER));

        // 按名：无论传入顺序，版本一致
        let want = [format!("{NS}/user-service"), format!("{NS}/order-service")];
        let (_, v1) = set.subset(TYPE_CLUSTER, &want);
        let (_, v2) = set.subset(TYPE_CLUSTER, &[want[1].clone(), want[0].clone()]);
        assert_eq!(v1, v2);

        // 未知名字 → 空集 + 空间版本（空集也有版本，客户端不会收到空串）
        let (resources, version) = set.subset(TYPE_CLUSTER, &["nope".to_string()]);
        assert!(resources.is_empty());
        assert_eq!(version, "1000");

        // 单资源子集版本 = 单资源版本
        let (single, single_version) = set.subset(TYPE_CLUSTER, &[want[0].clone()]);
        assert_eq!(single.len(), 1);
        assert_eq!(
            single_version,
            set.subset_version(TYPE_CLUSTER, &want[0..1])
        );
    }

    #[test]
    fn rds_embeds_vhost_per_dial_target() {
        let (set, _) = ResourceSet::build(&sample_snapshot());
        let routes: Vec<_> = set
            .route_configs
            .iter()
            .filter(|rc| rc.name == format!("{NS}/user-service"))
            .collect();
        assert_eq!(routes.len(), 1);
        // 主 vhost + 2 个 tag 变体 vhost
        assert_eq!(routes[0].virtual_hosts.len(), 3);
        assert!(
            routes[0]
                .virtual_hosts
                .iter()
                .any(|v| v.domains == vec![format!("{NS}/user-service@area=hz")])
        );
    }
}

#[cfg(test)]
mod policy_tests {
    use super::*;
    use std::collections::BTreeMap;

    fn snapshot_with(service: &str) -> Snapshot {
        let mut snapshot = Snapshot::new("ns-1");
        snapshot.services.insert(
            service.to_string(),
            vec![InstanceView {
                runtime_id: String::new(),
                instance_key: "i-1".into(),
                endpoint: "10.0.0.1:8080".into(),
                host: "10.0.0.1".into(),
                port: 8080,
                health_check_url: None,
                weight: 1,
                tags: vec![],
            }],
        );
        snapshot
    }

    fn policy(source: &str) -> crate::policy::Policy {
        let policy = crate::policy::parse(&format!("match:\n  type: all\n{source}")).unwrap();
        crate::policy::validate(&policy).unwrap();
        policy
    }

    /// 兼容底线：没配策略时，带策略的构建与原来的构建逐字节一致。
    #[test]
    fn empty_policies_match_plain_build() {
        let snapshot = snapshot_with("orders");
        let (plain, _) = ResourceSet::build(&snapshot);
        let (with_empty, _) = ResourceSet::build_with_policies(&snapshot, &BTreeMap::new());
        assert_eq!(
            plain.listeners.len(),
            with_empty.listeners.len(),
            "资源数量一致"
        );
        use prost::Message;
        for (a, b) in plain.clusters.iter().zip(&with_empty.clusters) {
            assert_eq!(
                a.encode_to_vec(),
                b.encode_to_vec(),
                "无策略时 cluster 字节必须一致"
            );
        }
        for (a, b) in plain.route_configs.iter().zip(&with_empty.route_configs) {
            assert_eq!(
                a.encode_to_vec(),
                b.encode_to_vec(),
                "无策略时路由字节必须一致"
            );
        }
        for (a, b) in plain.listeners.iter().zip(&with_empty.listeners) {
            assert_eq!(a.encode_to_vec(), b.encode_to_vec(), "Listener 也要一致");
        }
    }

    /// 策略落到 cluster 与 route 上。
    #[test]
    fn policy_fields_land_on_resources() {
        let snapshot = snapshot_with("orders");
        let mut policies = BTreeMap::new();
        policies.insert(
            "orders".to_string(),
            policy(
                "timeout_ms: 15000\nlb: least_request\nconnect_pool:\n  max_connections: 256\n\
                 retry:\n  attempts: 3\nroutes:\n  - match:\n      prefix: /api/",
            ),
        );
        let (set, report) = ResourceSet::build_with_policies(&snapshot, &policies);
        assert_eq!(report.services_with_policy, 1);

        use pb::envoy::config::cluster::v3 as cluster_pb;
        let cluster = &set.clusters[0];
        assert_eq!(
            cluster.lb_policy,
            cluster_pb::cluster::LbPolicy::LeastRequest as i32,
            "lb 落到 cluster"
        );
        let breakers = cluster.circuit_breakers.as_ref().expect("应有熔断配置");
        assert_eq!(
            breakers.thresholds[0]
                .max_connections
                .map(|value| value.value),
            Some(256)
        );
        assert_eq!(cluster.health_checks.len(), 0, "没配就不注入");

        use envoy_types::pb::envoy::config::route::v3 as route_pb;
        let config = &set.route_configs[0];
        let routes = &config.virtual_hosts[0].routes;
        assert_eq!(routes.len(), 2, "额外路由 + 默认路由");
        let first = match routes[0].r#match.as_ref().unwrap().path_specifier.as_ref() {
            Some(route_pb::route_match::PathSpecifier::Prefix(prefix)) => prefix.clone(),
            other => panic!("应是前缀，实际: {other:?}"),
        };
        assert_eq!(first, "/api/", "额外路由在前");
        for route in routes {
            let Some(route_pb::route::Action::Route(action)) = route.action.as_ref() else {
                panic!("应是 route action");
            };
            assert_eq!(
                action.timeout.map(|timeout| timeout.seconds),
                Some(15),
                "timeout 落到每条路由"
            );
            assert_eq!(
                action
                    .retry_policy
                    .as_ref()
                    .and_then(|retry| retry.num_retries)
                    .map(|value| value.value),
                Some(3),
                "retry 落到每条路由"
            );
        }
    }

    /// tag 变体继承所属服务的策略。
    #[test]
    fn tag_variants_inherit_service_policy() {
        let mut snapshot = Snapshot::new("ns-1");
        snapshot.services.insert(
            "orders".to_string(),
            vec![
                InstanceView {
                    runtime_id: String::new(),
                    instance_key: "i-1".into(),
                    endpoint: "10.0.0.1:8080".into(),
                    host: "10.0.0.1".into(),
                    port: 8080,
                    health_check_url: None,
                    weight: 1,
                    tags: vec!["v1".into()],
                },
                InstanceView {
                    runtime_id: String::new(),
                    instance_key: "i-2".into(),
                    endpoint: "10.0.0.2:8080".into(),
                    host: "10.0.0.2".into(),
                    port: 8080,
                    health_check_url: None,
                    weight: 1,
                    tags: vec!["v2".into()],
                },
            ],
        );
        let mut policies = BTreeMap::new();
        policies.insert("orders".to_string(), policy("lb: ring_hash"));
        let (set, _) = ResourceSet::build_with_policies(&snapshot, &policies);
        use pb::envoy::config::cluster::v3 as cluster_pb;
        assert!(
            set.clusters
                .iter()
                .all(|cluster| cluster.lb_policy == cluster_pb::cluster::LbPolicy::RingHash as i32),
            "主集群与 tag 变体都吃这份策略"
        );
        assert_eq!(set.clusters.len(), 3, "1 主 + 2 变体");
    }

    /// `raw` 仍是没翻译的字段，要计数，不能静默。
    #[test]
    fn ignored_fields_are_counted() {
        let snapshot = snapshot_with("orders");
        let mut policies = BTreeMap::new();
        policies.insert(
            "orders".to_string(),
            policy("raw:\n  cluster:\n    connect_timeout: 5s"),
        );
        let (_, report) = ResourceSet::build_with_policies(&snapshot, &policies);
        assert_eq!(report.ignored_policy_fields, 1, "raw 未翻译要计数");
    }

    /// 带 tag 实例的快照：一个普通实例 + 一个 `canary` 实例。
    fn snapshot_with_canary() -> Snapshot {
        let mut snapshot = Snapshot::new("ns-1");
        snapshot.services.insert(
            "orders".to_string(),
            vec![
                InstanceView {
                    runtime_id: String::new(),
                    instance_key: "i-1".into(),
                    endpoint: "10.0.0.1:8080".into(),
                    host: "10.0.0.1".into(),
                    port: 8080,
                    health_check_url: None,
                    weight: 1,
                    tags: vec![],
                },
                InstanceView {
                    runtime_id: String::new(),
                    instance_key: "i-2".into(),
                    endpoint: "10.0.0.2:8080".into(),
                    host: "10.0.0.2".into(),
                    port: 8080,
                    health_check_url: None,
                    weight: 1,
                    tags: vec!["canary".into()],
                },
            ],
        );
        snapshot
    }

    /// 主 vhost 的默认路由按 `gray.weight` 拆成 weighted_clusters：主集群 (100-w) + tag 集群 w。
    #[test]
    fn gray_splits_default_route() {
        use envoy_types::pb::envoy::config::route::v3 as route_pb;

        let snapshot = snapshot_with_canary();
        let mut policies = BTreeMap::new();
        policies.insert(
            "orders".to_string(),
            policy("gray:\n  tag: canary\n  weight: 10"),
        );
        let (set, report) = ResourceSet::build_with_policies(&snapshot, &policies);
        assert_eq!(report.ignored_policy_fields, 0, "gray 已翻译，不再计数");

        let routes = &set.route_configs[0].virtual_hosts[0].routes;
        let Some(route_pb::route::Action::Route(action)) = routes[0].action.as_ref() else {
            panic!("应是 route action");
        };
        let Some(route_pb::route_action::ClusterSpecifier::WeightedClusters(weighted)) =
            action.cluster_specifier.as_ref()
        else {
            panic!(
                "gray 应落成 weighted_clusters，实际: {:?}",
                action.cluster_specifier
            );
        };
        let pairs: Vec<(String, u32)> = weighted
            .clusters
            .iter()
            .map(|cluster| {
                (
                    cluster.name.clone(),
                    cluster.weight.map(|w| w.value).unwrap_or(0),
                )
            })
            .collect();
        assert_eq!(
            pairs,
            vec![
                ("ns-1/orders".to_string(), 90),
                ("ns-1/orders@canary".to_string(), 10),
            ],
            "主集群 100-weight，灰度集群 weight"
        );

        // tag 变体自己的 vhost 不再二次分流
        let variant = set.route_configs[0]
            .virtual_hosts
            .iter()
            .find(|vhost| vhost.name == "ns-1/orders@canary-vhost")
            .expect("应有 tag 变体 vhost");
        let Some(route_pb::route::Action::Route(variant_action)) =
            variant.routes[0].action.as_ref()
        else {
            panic!("应是 route action");
        };
        assert!(
            matches!(
                variant_action.cluster_specifier,
                Some(route_pb::route_action::ClusterSpecifier::Cluster(_))
            ),
            "tag 变体保持直连集群"
        );
    }

    /// 手动转全量的两条路径：`weight: 0` = 关掉，`weight: 100` = 全量切到 tag 集群。
    #[test]
    fn gray_weights_zero_and_hundred_are_not_weighted() {
        use envoy_types::pb::envoy::config::route::v3 as route_pb;

        let snapshot = snapshot_with_canary();
        for (weight, expect) in [(0u32, "ns-1/orders"), (100u32, "ns-1/orders@canary")] {
            let mut policies = BTreeMap::new();
            policies.insert(
                "orders".to_string(),
                policy(&format!("gray:\n  tag: canary\n  weight: {weight}")),
            );
            let (set, _) = ResourceSet::build_with_policies(&snapshot, &policies);
            let routes = &set.route_configs[0].virtual_hosts[0].routes;
            let Some(route_pb::route::Action::Route(action)) = routes[0].action.as_ref() else {
                panic!("应是 route action");
            };
            match action.cluster_specifier.as_ref() {
                Some(route_pb::route_action::ClusterSpecifier::Cluster(name)) => {
                    assert_eq!(name, expect, "weight {weight} 应直连单个集群");
                }
                other => panic!("weight {weight} 不该用加权，实际: {other:?}"),
            }
        }
    }

    /// 策略写了 tag，但没有实例带这个标签：退回主集群，不生成指向空集群的加权路由。
    #[test]
    fn gray_with_missing_tag_falls_back_to_main_cluster() {
        use envoy_types::pb::envoy::config::route::v3 as route_pb;

        // 只有不带标签的实例
        let snapshot = snapshot_with("orders");
        let mut policies = BTreeMap::new();
        policies.insert(
            "orders".to_string(),
            policy("gray:\n  tag: canary\n  weight: 20"),
        );
        let (set, _) = ResourceSet::build_with_policies(&snapshot, &policies);
        let routes = &set.route_configs[0].virtual_hosts[0].routes;
        let Some(route_pb::route::Action::Route(action)) = routes[0].action.as_ref() else {
            panic!("应是 route action");
        };
        match action.cluster_specifier.as_ref() {
            Some(route_pb::route_action::ClusterSpecifier::Cluster(name)) => {
                assert_eq!(name, "ns-1/orders");
            }
            other => panic!("tag 不存在时不该加权，实际: {other:?}"),
        }
    }
}
