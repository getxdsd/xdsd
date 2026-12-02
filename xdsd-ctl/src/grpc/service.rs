//! Registry gRPC 服务实现。

use std::sync::Arc;

use tokio::sync::Mutex;
use tonic::{Request, Response, Status};
use tracing::warn;
use xdsd_core::namespace::Namespace;
use xdsd_core::registration::ValidationError;
use xdsd_core::selector::{self, Candidate, Ownership, Selector};
use xdsd_proto::registry::v1::registry_server::Registry as RegistryApi;
use xdsd_proto::registry::v1::{
    DeregisterRequest, DeregisterResponse, HeartbeatRequest, HeartbeatResponse, JoinRequest,
    JoinResponse, RegisterRequest, RegisterResponse,
};
use xdsd_store::namespace;
use xdsd_store::redis::registry::{self as store, RegisterInput};

/// Registry 服务。
pub struct RegistryService {
    db: xdsd_store::Db,
    redis: Arc<Mutex<store::Registry>>,
    /// 服务端下发的 TTL = 3 × 心跳间隔；客户端按返回的 `ttl_secs` 自行决定节奏。
    heartbeat_ms: u64,
    /// 到期闹钟：注册/心跳成功后记一笔，刷新循环据此在该醒的时候醒（不轮询）。
    /// 测试里不接也能跑（`None` 时只是没人替刷新循环定闹钟）。
    signals: Option<crate::xds::Signals>,
    /// 心跳的「最后见过」攒批器。心跳里只往内存塞 id，由后台定期批量落库——
    /// 逐条写 PG 会把一次 10 秒级的心跳变成数据库写热点。
    seen: Option<Arc<crate::xds::lifecycle::SeenTracker>>,
}

impl RegistryService {
    pub fn with_signals(mut self, signals: crate::xds::Signals) -> Self {
        self.signals = Some(signals);
        self
    }

    /// 接上「最后见过」的攒批器。不接时心跳不更新 `last_seen_at`——
    /// 只有测试会这么用，生产必须接，否则巡检会把在线实例判成离线。
    pub fn with_seen(mut self, seen: Arc<crate::xds::lifecycle::SeenTracker>) -> Self {
        self.seen = Some(seen);
        self
    }

    pub fn new(db: xdsd_store::Db, redis: Arc<Mutex<store::Registry>>, heartbeat_ms: u64) -> Self {
        Self {
            db,
            signals: None,
            seen: None,
            redis,
            heartbeat_ms,
        }
    }

    /// 解析目标空间。`namespace` 非空 = 指定空间（要过 selector 准入），
    /// 空 = 按标签归属，匹配不到落默认空间。
    ///
    /// 带凭证时**凭证说了算**：空 = 凭证绑定的空间，显式写了别的空间直接拒。
    /// selector 只在没有归属来源（开关关闭、匿名）时才用来猜。
    async fn resolve(
        &self,
        caller: &super::auth::Caller,
        namespace: &str,
        tags: &[String],
    ) -> Result<Namespace, Status> {
        if let Some(bound) = caller.namespace_id() {
            let claimed = if namespace.is_empty() {
                bound.to_string()
            } else {
                namespace.to_string()
            };
            let Some(ns) = namespace::resolve(&self.db, &claimed)
                .await
                .map_err(internal)?
            else {
                return Err(Status::not_found(format!("namespace: 未找到 `{claimed}`")));
            };
            if ns.id != bound {
                return Err(Status::permission_denied(format!(
                    "凭证绑定的空间是 {bound}，与请求声明的 {claimed} 不一致"
                )));
            }
            return Ok(ns);
        }

        if !namespace.is_empty() {
            let Some(ns) = namespace::resolve(&self.db, namespace)
                .await
                .map_err(internal)?
            else {
                return Err(Status::not_found(format!(
                    "namespace: 未找到 `{namespace}`"
                )));
            };
            // 显式指定空间：标签不满足该空间的 selector 就拒绝，不做「猜一个差不多」的降级
            if let Some(raw) = ns.selector.as_deref().filter(|raw| !raw.is_empty()) {
                let selector = Selector::parse(raw).map_err(|err| {
                    Status::failed_precondition(format!("空间 selector 不合法：{err}"))
                })?;
                if !selector.matches(tags) {
                    return Err(Status::invalid_argument(format!(
                        "labels 不满足空间 `{}` 的 selector `{raw}`",
                        ns.name
                    )));
                }
            }
            return Ok(ns);
        }

        // 未指定空间：按 selector 归属，0 个落默认空间，≥2 个拒绝（不许猜）
        let rows = namespace::with_selector(&self.db).await.map_err(internal)?;
        let parsed: Vec<(String, Selector)> = rows
            .iter()
            .filter_map(|(id, name, raw)| match Selector::parse(raw) {
                Ok(selector) => Some((id.clone(), selector)),
                Err(err) => {
                    // 库里的 selector 坏了不能变成「谁都进得来」，也不能整条注册链路挂掉
                    warn!(namespace = %id, name = %name, error = %err, "空间 selector 不合法，本次归属判定忽略它");
                    None
                }
            })
            .collect();
        let candidates: Vec<Candidate<'_>> = parsed
            .iter()
            .map(|(id, selector)| Candidate {
                id,
                selector: Some(selector),
            })
            .collect();

        match selector::resolve(&candidates, tags) {
            Ownership::Single(id) => {
                // 选中之后到落库之间空间可能刚进 deleting/被删：对使用侧一律「不存在」，
                // 不透露控制面正在做什么（`with_selector` 已经过滤，这里只是补上竞态窗口）
                match namespace::get(&self.db, &id).await.map_err(internal)? {
                    Some(ns) if ns.status != xdsd_core::namespace::Status::Deleting => Ok(ns),
                    _ => Err(Status::not_found("namespace: 空间不存在")),
                }
            }
            Ownership::Ambiguous(ids) => Err(Status::failed_precondition(format!(
                "labels 同时匹配多个空间（{}），请显式指定 namespace",
                ids.join(", ")
            ))),
            Ownership::None => match namespace::resolve(&self.db, "").await.map_err(internal)? {
                Some(ns) => Ok(ns),
                None => Err(Status::not_found("namespace: 默认空间不存在")),
            },
        }
    }
}

/// 把这次注册记进实例生命周期表。
///
/// **只归档，不影响注册结果**：Redis 已经写成功了，这张表写不进去只说明追溯少一段，
/// 不该让数据面的生命线跟着失败。所有错误都吞掉并告警。
///
/// `instance_key` 由调用方给好（进存储的 hash）。这里不再自己回落——回落规则只能
/// 有一处，两处就会对不上。
async fn record_lifecycle(
    db: &xdsd_store::Db,
    namespace_id: &str,
    service_id: &str,
    req: &RegisterRequest,
    instance_key: &str,
    client_addr: &str,
    runtime_id: &str,
) {
    let (host, port) = match xdsd_core::registration::parse_endpoint(&req.endpoint) {
        Ok(pair) => pair,
        Err(err) => {
            tracing::warn!(error = ?err, "endpoint 解析失败，实例未归档");
            return;
        }
    };

    let metadata = serde_json::json!({
        "weight": req.weight,
        "tags": req.tags,
        "healthCheckUrl": req.health_check_url,
    });

    let input = xdsd_store::instance::Registration {
        namespace_id,
        service_id,
        instance_key,
        client_addr,
        runtime_id,
        host: &host,
        port,
        metadata: &metadata,
    };

    match xdsd_store::instance::record(db, &input).await {
        Ok(xdsd_store::instance::Outcome::Registered) => {}
        Ok(outcome) => {
            tracing::info!(
                service = %req.service,
                instance_key = %instance_key,
                outcome = outcome.as_str(),
                "实例重新注册"
            );
        }
        Err(err) => {
            tracing::warn!(error = %err, "实例生命周期落库失败，注册继续");
        }
    }
}

#[tonic::async_trait]
impl RegistryApi for RegistryService {
    async fn join(&self, request: Request<JoinRequest>) -> Result<Response<JoinResponse>, Status> {
        let caller = super::auth::caller(&request);
        // 调用方地址：只在注册落档时记一笔，用于「这个实例是从哪儿来的」。
        // 取不到就是空串，不影响注册
        let client_addr = request
            .remote_addr()
            .map(|addr| addr.ip().to_string())
            .unwrap_or_default();
        let req = request.into_inner();
        // 入网就是「定归属」的时刻：客户端只上报标签，落哪个空间由 selector 决定。
        // 归属一旦返回，客户端后续注册必须带上 namespace_id，不再重新判定。
        let ns = self.resolve(&caller, &req.namespace, &req.tags).await?;

        Ok(Response::new(JoinResponse {
            namespace_id: ns.id,
            namespace_name: ns.name,
        }))
    }

    async fn register(
        &self,
        request: Request<RegisterRequest>,
    ) -> Result<Response<RegisterResponse>, Status> {
        let caller = super::auth::caller(&request);
        // 调用方地址：只在注册落档时记一笔，用于「这个实例是从哪儿来的」。
        // 取不到就是空串，不影响注册
        let client_addr = request
            .remote_addr()
            .map(|addr| addr.ip().to_string())
            .unwrap_or_default();
        let req = request.into_inner();
        let ns = self.resolve(&caller, &req.namespace, &req.tags).await?;

        // 稳定身份：客户端给了就用，没给回落成 `host:port`——IP 不变就还是同一个
        // 实例，IP 变了就是新实例，这比凭空生成一个 uuid 更接近事实
        // 必填，不回落：身份是调用方必须知道的事。服务端替它猜（拿 `host:port` 拼一个）
        // 只会在 IP 变化时悄悄换身份，还得为「拼出来的值是否合法」再写一套清洗规则
        let instance_key = req.instance_key.trim();
        if instance_key.is_empty() {
            return Err(Status::invalid_argument(
                "instance_key 必填：Pod 名或 hostname",
            ));
        }
        // 入口唯一一次 hash：之后所有环节（Redis 键、PG、心跳、注销）用的都是它。
        // 原文不进任何存储，只在这一帧里存在
        let raw_key = instance_key;
        let instance_key = xdsd_store::redis::registry::hash_instance_key(raw_key);
        // 原文不进存储，但要留在日志里：排障时「界面上的 12 位」和「Pod 名」靠这条对上
        tracing::debug!(raw = %raw_key, hash = %instance_key, "实例身份");

        // 服务是声明式实体，要落库：策略按服务匹配、备份要保住归属。
        // 不存在就顺手建一行（`auto_created`），不打断注册——保持「注册即发现」。
        // 建失败只告警：注册是数据面的生命线，不能因为服务表的写失败而拒收。
        //
        // 先建再注册：服务 id 要写进 Redis 的服务 hash，快照据此按 `service_id`
        // 归档可用性。拿不到 id 就传空，记账会跳过这次运行。
        let service = match xdsd_store::service::ensure(&self.db, &ns.id, &req.service).await {
            Ok(record) => Some(record),
            Err(err) => {
                tracing::warn!(error = %err, service = %req.service, "服务声明落库失败，注册继续");
                None
            }
        };

        let input = RegisterInput {
            namespace_id: &ns.id,
            service: &req.service,
            service_id: service
                .as_ref()
                .map(|record| record.id.as_str())
                .unwrap_or(""),
            instance_key: &instance_key,
            client_addr: &client_addr,
            endpoint: &req.endpoint,
            health_check_url: &req.health_check_url,
            weight: req.weight,
            tags: &req.tags,
            heartbeat_ms: self.heartbeat_ms,
        };

        let registered = {
            let mut redis = self.redis.lock().await;
            redis.register(&input).await
        }
        .map_err(map_store_error)?;

        // 生命周期归档是旁路：活性以 Redis 为准，写不进去也不该让注册失败
        if let Some(service) = &service {
            record_lifecycle(
                &self.db,
                &ns.id,
                &service.id,
                &req,
                &registered.instance_key,
                &client_addr,
                &registered.runtime_id,
            )
            .await;
        }

        // 到期时刻是本机算的，直接记在闹钟上：到点刷新循环自己会醒
        if let Some(signals) = &self.signals {
            signals.deadlines.touch(
                &ns.id,
                &req.service,
                &registered.instance_key,
                std::time::Duration::from_millis(registered.ttl_ms),
            );
        }

        Ok(Response::new(RegisterResponse {
            namespace_id: ns.id,
            namespace_name: ns.name,
            instance_key: registered.instance_key,
            runtime_id: registered.runtime_id,
            ttl_secs: to_secs(registered.ttl_ms),
        }))
    }

    async fn heartbeat(
        &self,
        request: Request<HeartbeatRequest>,
    ) -> Result<Response<HeartbeatResponse>, Status> {
        let caller = super::auth::caller(&request);
        // 调用方地址：只在注册落档时记一笔，用于「这个实例是从哪儿来的」。
        // 取不到就是空串，不影响注册
        let client_addr = request
            .remote_addr()
            .map(|addr| addr.ip().to_string())
            .unwrap_or_default();
        let req = request.into_inner();
        // 心跳与注销按 namespace_id 定位，只做一致性校验：令牌不能替别的空间续命
        caller.enforce(&req.namespace_id)?;
        let ttl_ms = {
            let mut redis = self.redis.lock().await;
            redis
                .renew(
                    &req.namespace_id,
                    &req.service,
                    &req.instance_key,
                    self.heartbeat_ms,
                )
                .await
        }
        .map_err(map_store_error)?;

        // 「最后见过」只往内存塞一个 id：逐条 UPDATE 会把一次心跳变成一次写库
        if let Some(seen) = &self.seen {
            seen.touch(&req.namespace_id, &req.instance_key).await;
        }

        // 续约同样要推后闹钟，否则会按旧到期时刻白醒一次
        if let Some(signals) = &self.signals {
            signals.deadlines.touch(
                &req.namespace_id,
                &req.service,
                &req.instance_key,
                std::time::Duration::from_millis(ttl_ms),
            );
        }

        Ok(Response::new(HeartbeatResponse {
            ttl_secs: to_secs(ttl_ms),
        }))
    }

    async fn deregister(
        &self,
        request: Request<DeregisterRequest>,
    ) -> Result<Response<DeregisterResponse>, Status> {
        let caller = super::auth::caller(&request);
        // 调用方地址：只在注册落档时记一笔，用于「这个实例是从哪儿来的」。
        // 取不到就是空串，不影响注册
        let client_addr = request
            .remote_addr()
            .map(|addr| addr.ip().to_string())
            .unwrap_or_default();
        let req = request.into_inner();
        caller.enforce(&req.namespace_id)?;
        let removed = {
            let mut redis = self.redis.lock().await;
            redis
                .deregister(&req.namespace_id, &req.service, &req.instance_key)
                .await
        }
        .map_err(map_store_error)?;

        // 客户端已经明说要走了，归档不能等巡检：等五分钟的话，界面上会挂着一个
        // 早就不在的实例。幂等注销（`removed == false`）不写事件，免得刷出空事件。
        if removed
            && let Err(err) = xdsd_store::instance::mark_deregistered(
                &self.db,
                &req.namespace_id,
                &req.instance_key,
            )
            .await
        {
            tracing::warn!(error = %err, "实例注销归档失败，注销本身已生效");
        }

        Ok(Response::new(DeregisterResponse {}))
    }
}

/// 毫秒向上取整到秒：TTL 只能报大不能报小，否则客户端会早于服务端过期。
fn to_secs(ttl_ms: u64) -> u32 {
    ttl_ms.div_ceil(1000).min(u32::MAX as u64) as u32
}

fn internal(err: xdsd_store::namespace::Error) -> Status {
    Status::internal(format!("存储错误: {err}"))
}

fn map_store_error(err: store::Error) -> Status {
    match err {
        store::Error::Invalid(reason) => match reason {
            ValidationError::ServiceName => rejected("service"),
            ValidationError::InstanceId => rejected("instance_key"),
            ValidationError::Host | ValidationError::Port => rejected("endpoint"),
            ValidationError::Tag => rejected("tags"),
            ValidationError::Heartbeat => Status::internal("服务端心跳配置非法"),
        },
        store::Error::NotFound => Status::not_found("instance: 实例不存在或已过期"),
        store::Error::Redis(err) => Status::unavailable(format!("注册层不可用: {err}")),
    }
}

fn rejected(field: &str) -> Status {
    Status::invalid_argument(format!("{field}: 参数不合规"))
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
    use xdsd_proto::registry::v1::registry_client::RegistryClient;

    #[test]
    fn ttl_rounds_up() {
        assert_eq!(to_secs(30_000), 30);
        assert_eq!(to_secs(30_001), 31);
        assert_eq!(to_secs(1), 1);
        assert_eq!(to_secs(0), 0);
    }

    /// 真 PG + 真 Redis：selector 决定归属，歧义要拒绝，显式空间要过准入。
    #[tokio::test]
    async fn selector_decides_ownership() {
        let redis_url = std::env::var("REDIS_URL").expect("测试需要 REDIS_URL");

        let db = crate::testdb::db().await;

        // 标签带 pid，避免与库里其它测试空间的选择器互相命中
        let pid = std::process::id();
        let area = format!("area=t{pid}");
        let tier = format!("tier=t{pid}");
        let name_a = format!("t-sel-a-{pid}");
        let name_b = format!("t-sel-b-{pid}");
        let name_wide = format!("t-sel-w-{pid}");

        let ns_a = namespace::create(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &name_a,
            Some(area.as_str()),
            None,
            None,
        )
        .await
        .expect("建空间 A");
        let ns_b = namespace::create(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &name_b,
            Some(&format!("area=other{pid}")),
            None,
            None,
        )
        .await
        .expect("建空间 B");
        // 宽选择器：与 A 同时命中 → 歧义
        let ns_wide = namespace::create(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None,
            },
            &name_wide,
            Some(tier.as_str()),
            None,
            None,
        )
        .await
        .expect("建空间 W");

        let registry = store::Registry::connect(&redis_url)
            .await
            .expect("连接 Redis");
        let service = RegistryService::new(db.clone(), Arc::new(Mutex::new(registry)), 10_000);
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定随机端口");
        let addr = listener.local_addr().expect("取地址");
        let recorder =
            crate::xds::PushRecorder::new(db.clone(), Arc::new(crate::metrics::Metrics::default()));
        let ads = crate::grpc::ads::AdsService::new(
            db.clone(),
            Arc::new(crate::xds::Hub::new()),
            Arc::new(crate::xds::PushGate::new()),
            Arc::new(crate::metrics::Metrics::default()),
            recorder,
        );
        let server = tokio::spawn(super::super::server::serve_on(
            listener,
            service,
            ads,
            crate::grpc::config::ConfigService::new(
                db.clone(),
                std::sync::Arc::new(crate::grpc::config_events::ConfigEvents::new(
                    redis_url.clone(),
                )),
            ),
            db.clone(),
            // 本用例验证的是 selector 归属，那套逻辑只在无凭证时生效
            false,
        ));
        let mut client = RegistryClient::connect(format!("http://{addr}"))
            .await
            .expect("连接 gRPC");

        let join = |namespace: &str, tags: Vec<String>| {
            let mut client = client.clone();
            let namespace = namespace.to_string();
            async move {
                client
                    .join(JoinRequest {
                        namespace,
                        service: "orders".into(),
                        tags,
                    })
                    .await
            }
        };

        // 未指定空间 + 只命中 A → 落 A
        let joined = join("", vec![area.clone()])
            .await
            .expect("Join 失败")
            .into_inner();
        assert_eq!(joined.namespace_id, ns_a.id, "按 selector 归属到 A");

        // 命中 A 与 W → 拒绝，不许猜
        let ambiguous = join("", vec![area.clone(), tier.clone()])
            .await
            .expect_err("歧义必须拒绝");
        assert_eq!(ambiguous.code(), tonic::Code::FailedPrecondition);
        assert!(
            ambiguous.message().contains("多个空间"),
            "实际: {}",
            ambiguous.message()
        );

        // 不命中任何 selector → 默认空间
        let default_ns = namespace::ensure_default(&db, &test_meta())
            .await
            .expect("默认空间就绪");
        let joined = join("", vec![format!("nope=t{pid}")])
            .await
            .expect("Join 失败")
            .into_inner();
        assert_eq!(joined.namespace_id, default_ns.id, "匹配不到落默认空间");

        // 显式指定 B，但标签只满足 A → 拒绝
        let rejected = join(&ns_b.id, vec![area.clone()])
            .await
            .expect_err("不满足 B 的 selector 必须拒绝");
        assert_eq!(rejected.code(), tonic::Code::InvalidArgument);
        assert!(
            rejected.message().contains("selector"),
            "实际: {}",
            rejected.message()
        );

        // 显式指定 A + 标签满足 → 通过
        let joined = join(&ns_a.id, vec![area.clone()])
            .await
            .expect("显式空间应通过")
            .into_inner();
        assert_eq!(joined.namespace_id, ns_a.id);

        // 显式指定无 selector 的空间 → 不看标签
        let joined = join(&default_ns.id, vec![])
            .await
            .expect("无 selector 的空间不校验标签")
            .into_inner();
        assert_eq!(joined.namespace_id, default_ns.id);

        // Register 走同一条解析：未指定空间 + 命中 A → 实例落在 A
        let registered = client
            .register(RegisterRequest {
                namespace: String::new(),
                service: "orders".into(),
                endpoint: "10.0.0.1:8080".into(),
                health_check_url: String::new(),
                weight: 1,
                tags: vec![area.clone()],
                instance_key: "pod-test".into(),
            })
            .await
            .expect("Register 失败")
            .into_inner();
        assert_eq!(
            registered.namespace_id, ns_a.id,
            "Register 与 Join 用同一套归属规则"
        );

        for ns in [&ns_a, &ns_b, &ns_wide] {
            namespace::delete(
                &db,
                &xdsd_store::audit::Meta {
                    actor: "test@xdsd.test".into(),
                    client_ip: None,
                },
                ns.id.as_str(),
            )
            .await
            .expect("删空间失败");
        }
        server.abort();
    }

    /// 端到端：真 PG + 真 Redis + 进程内 gRPC 服务。
    #[tokio::test]
    async fn serves_full_registry_flow() {
        let redis_url = std::env::var("REDIS_URL").expect("测试需要 REDIS_URL");

        let db = crate::testdb::db().await;
        let name = format!("t-grpc-{}", std::process::id());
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
        .unwrap_or_else(|err| panic!("建空间失败: {err}"));

        let registry = store::Registry::connect(&redis_url)
            .await
            .expect("连接 Redis 失败");
        let service = RegistryService::new(db.clone(), Arc::new(Mutex::new(registry)), 10_000);
        let recorder =
            crate::xds::PushRecorder::new(db.clone(), Arc::new(crate::metrics::Metrics::default()));
        let ads = crate::grpc::ads::AdsService::new(
            db.clone(),
            Arc::new(crate::xds::Hub::new()),
            Arc::new(crate::xds::PushGate::new()),
            Arc::new(crate::metrics::Metrics::default()),
            recorder,
        );

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("绑定随机端口失败");
        let addr = listener.local_addr().expect("取地址失败");
        let server = tokio::spawn(super::super::server::serve_on(
            listener,
            service,
            ads,
            crate::grpc::config::ConfigService::new(
                db.clone(),
                std::sync::Arc::new(crate::grpc::config_events::ConfigEvents::new(
                    redis_url.clone(),
                )),
            ),
            db.clone(),
            // 本用例验证的是 selector 归属，那套逻辑只在无凭证时生效
            false,
        ));

        let mut client = RegistryClient::connect(format!("http://{addr}"))
            .await
            .expect("连接 gRPC 失败");

        // Join：空 namespace 落默认空间
        let default_ns = namespace::ensure_default(&db, &test_meta())
            .await
            .expect("默认空间就绪失败");
        let default_joined = client
            .join(JoinRequest {
                namespace: String::new(),
                service: String::new(),
                tags: vec![],
            })
            .await
            .expect("Join 默认空间失败")
            .into_inner();
        assert_eq!(default_joined.namespace_id, default_ns.id);

        // Join：按 id 解析指定空间
        let joined = client
            .join(JoinRequest {
                namespace: ns.id.clone(),
                service: "orders".into(),
                tags: vec![],
            })
            .await
            .expect("Join 失败")
            .into_inner();
        assert_eq!(joined.namespace_id, ns.id);
        assert_eq!(joined.namespace_name, ns.name);

        // Register：返回实例 id 与 TTL（3 × 10s）
        let registered = client
            .register(RegisterRequest {
                namespace: ns.id.clone(),
                service: "orders".into(),
                endpoint: "10.0.0.1:8080".into(),
                health_check_url: "http://10.0.0.1:8080/healthz".into(),
                weight: 0,
                tags: vec!["zone=a".into()],
                instance_key: "pod-test".into(),
            })
            .await
            .expect("Register 失败")
            .into_inner();
        assert!(!registered.instance_key.is_empty(), "服务端应生成实例 id");
        assert_eq!(registered.ttl_secs, 30);
        let instance_id = registered.instance_key;

        // Heartbeat：续期成功
        let beat = client
            .heartbeat(HeartbeatRequest {
                namespace_id: ns.id.clone(),
                service: "orders".into(),
                instance_key: instance_id.clone(),
            })
            .await
            .expect("Heartbeat 失败")
            .into_inner();
        assert_eq!(beat.ttl_secs, 30);

        // Heartbeat：实例不存在 → NOT_FOUND
        let missing = client
            .heartbeat(HeartbeatRequest {
                namespace_id: ns.id.clone(),
                service: "orders".into(),
                instance_key: "nope".into(),
            })
            .await
            .expect_err("不存在的实例应返回错误");
        assert_eq!(missing.code(), tonic::Code::NotFound);

        // Register：非法 endpoint → INVALID_ARGUMENT 且点名 endpoint
        let bad = client
            .register(RegisterRequest {
                namespace: ns.id.clone(),
                service: "orders".into(),
                endpoint: "10.0.0.1".into(),
                health_check_url: String::new(),
                weight: 1,
                tags: vec![],
                instance_key: "pod-test".into(),
            })
            .await
            .expect_err("非法 endpoint 应被拒");
        assert_eq!(bad.code(), tonic::Code::InvalidArgument);
        assert!(
            bad.message().contains("endpoint"),
            "实际: {}",
            bad.message()
        );

        // Deregister：幂等
        client
            .deregister(DeregisterRequest {
                namespace_id: ns.id.clone(),
                service: "orders".into(),
                instance_key: instance_id.clone(),
            })
            .await
            .expect("Deregister 失败");
        client
            .deregister(DeregisterRequest {
                namespace_id: ns.id.clone(),
                service: "orders".into(),
                instance_key: instance_id.clone(),
            })
            .await
            .expect("重复 Deregister 应成功");

        // 空间进入 deleting：注册直接 NOT_FOUND（状态即下线）
        namespace::set_status(&db, &ns.id, xdsd_core::namespace::Status::Deleting)
            .await
            .expect("置 deleting 失败");
        let retired = client
            .register(crate::testdb::with_token(
                RegisterRequest {
                    namespace: ns.id.clone(),
                    service: "orders".into(),
                    endpoint: "10.0.0.1:8080".into(),
                    health_check_url: String::new(),
                    weight: 1,
                    tags: vec![],
                    instance_key: "pod-test".into(),
                },
                "",
            ))
            .await;
        // 该用例不带凭证（AuthLayer 关闭），这里只关心状态判定
        assert!(
            retired.is_err(),
            "deleting 中的空间不该接受注册: {retired:?}"
        );
        let err = retired.unwrap_err();
        assert_eq!(err.code(), tonic::Code::NotFound);
        // 使用侧不该看到「删除中」这类控制面状态：和「这个 id 不存在」是同一类回答
        assert!(
            !err.message().contains("删除") && !err.message().contains("下线"),
            "不该透露删除状态: {}",
            err.message()
        );
        assert!(
            err.message().contains("未找到") || err.message().contains("不存在"),
            "应是「找不到这个空间」的说法: {}",
            err.message()
        );

        // 清理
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
}
