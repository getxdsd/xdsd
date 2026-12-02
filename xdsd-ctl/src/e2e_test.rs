//! 全链路 e2e：注册 → 快照 → ADS 首帧 → 发布策略 → 回滚 → 拒收落账。
//!
//! 各 crate 的用例都只覆盖自己那一段（注册在 `sdk_test`、快照与回执在 `grpc::ads`、
//! 策略在 `http::server`），但最容易脱节的地方恰恰是**接缝**：库里的变更什么时候
//! 真的变成数据面上的一次推送。这条用例就是把接缝串起来的那一根线。
//!
//! 全程用真 PG + 真 Redis（`scripts/e2e-docker.sh` 起一套临时的），没有内存替身。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use envoy_types::pb;
use envoy_types::pb::envoy::config::cluster::v3 as cluster_pb;
use envoy_types::pb::envoy::config::core::v3 as core_pb;
use envoy_types::pb::envoy::config::endpoint::v3 as endpoint_pb;
use envoy_types::pb::envoy::service::discovery::v3::aggregated_discovery_service_client::AggregatedDiscoveryServiceClient;
use envoy_types::pb::envoy::service::discovery::v3::aggregated_discovery_service_server::AggregatedDiscoveryServiceServer;
use prost::Message as _;
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tonic::Streaming;

use xdsd_core::ads::{ALL_TYPES, DiscoveryRequest, DiscoveryResponse};
use xdsd_store::namespace;
use xdsd_store::redis::registry::{RegisterInput, Registry};

use crate::grpc::ads::{AdsService, NAMESPACE_METADATA_KEY};
use crate::metrics::Metrics;
use crate::xds::{Hub, PushGate, PushRecorder, Refresher};

const EDS: &str = ALL_TYPES[3];
const CDS: &str = ALL_TYPES[2];
const SERVICE: &str = "orders";

/// 名字带纳秒：测试库是共享的，上一次异常退出会留下同名行。
fn run_suffix() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("系统时间异常")
        .as_nanos();
    format!("{}-{nanos}", std::process::id())
}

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
        id: "e2e-proxy".into(),
        metadata: Some(pb::google::protobuf::Struct { fields }),
        ..Default::default()
    }
}

fn subscribe(namespace: &str, type_url: &str) -> DiscoveryRequest {
    DiscoveryRequest {
        type_url: type_url.to_string(),
        node: Some(node_for(namespace)),
        ..Default::default()
    }
}

fn feedback(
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

/// 取下一条**指定类型且满足条件**的响应。
///
/// 两个理由必须带条件：① 一条流同时订了几种类型，顺序不由我们决定；
/// ② 上一次变更产生的帧可能还排在队列里（同类型、内容旧），只按类型取会拿到它，
/// 断言就变成「跑得够快才通过」。带条件后语义是「一直读到出现预期的内容为止」。
async fn next_of(
    stream: &mut Streaming<DiscoveryResponse>,
    type_url: &str,
    accept: impl Fn(&DiscoveryResponse) -> bool,
) -> DiscoveryResponse {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        let response = tokio::time::timeout(left, stream.next())
            .await
            .expect("等待推送超时")
            .expect("流已结束")
            .expect("推送是错误");
        if response.type_url == type_url && accept(&response) {
            return response;
        }
    }
}

fn cluster_by_name<'a>(response: &'a DiscoveryResponse, name: &str) -> Option<cluster_pb::Cluster> {
    response.resources.iter().find_map(|resource| {
        let cluster = cluster_pb::Cluster::decode(resource.value.as_slice()).expect("CDS 解码失败");
        (cluster.name == name).then_some(cluster)
    })
}

fn lb_of(response: &DiscoveryResponse, name: &str) -> Option<cluster_pb::cluster::LbPolicy> {
    cluster_by_name(response, name).map(|cluster| {
        cluster_pb::cluster::LbPolicy::try_from(cluster.lb_policy)
            .unwrap_or(cluster_pb::cluster::LbPolicy::RoundRobin)
    })
}

fn endpoints(response: &DiscoveryResponse) -> Vec<String> {
    response
        .resources
        .iter()
        .flat_map(|resource| {
            let assignment = endpoint_pb::ClusterLoadAssignment::decode(resource.value.as_slice())
                .expect("CLA 解码失败");
            assignment
                .endpoints
                .into_iter()
                .flat_map(|locality| locality.lb_endpoints)
                .map(|lb| {
                    let Some(endpoint_pb::lb_endpoint::HostIdentifier::Endpoint(endpoint)) =
                        lb.host_identifier
                    else {
                        panic!("端点缺少地址");
                    };
                    let Some(core_pb::address::Address::SocketAddress(socket)) =
                        endpoint.address.and_then(|address| address.address)
                    else {
                        panic!("端点不是 socket 地址");
                    };
                    let Some(core_pb::socket_address::PortSpecifier::PortValue(port)) =
                        socket.port_specifier
                    else {
                        panic!("端点缺少数值端口");
                    };
                    format!("{}:{port}", socket.address)
                })
                .collect::<Vec<_>>()
        })
        .collect()
}

async fn register(redis: &Arc<tokio::sync::Mutex<Registry>>, namespace_id: &str, endpoint: &str) {
    let instance_key = xdsd_store::redis::registry::new_instance_id();
    redis
        .lock()
        .await
        .register(&RegisterInput {
            namespace_id,
            service: SERVICE,
            service_id: "",
            instance_key: &instance_key,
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

async fn wait_for_nack(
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
    panic!("等不到写入 push_results 的拒收");
}

/// 一条链走完：寄存器 → 首份快照 → ADS 首帧 → 发策略 → 回滚 → 拒收。
///
/// 断言的重点不在「每个组件自己对不对」，而在**顺序**：每一次库里的变更之后，
/// 数据面都必须收到一个**版本更高**的下发，而不是等下次重连才发现配置变了。
#[tokio::test]
async fn register_publish_rollback_nack_end_to_end() {
    let db = crate::testdb::db().await;
    let redis_url = std::env::var(crate::REDIS_URL_KEY).expect("测试需要 REDIS_URL");
    let suffix = run_suffix();
    let ns = namespace::create(
        &db,
        &crate::testdb::meta(),
        &format!("t-e2e-{suffix}"),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");
    // 服务行由注册路径自动建；这里显式建一次，策略展开才有目标可命中
    let service = xdsd_store::service::ensure(&db, &ns.id, SERVICE)
        .await
        .expect("建服务失败");

    // 1) 注册：数据面启动做的第一件事
    let redis = Arc::new(tokio::sync::Mutex::new(
        Registry::connect(&redis_url)
            .await
            .expect("连接 Redis 失败"),
    ));
    register(&redis, &ns.id, "10.9.0.1:8080").await;

    // 2) 首份资源集
    let hub = Arc::new(Hub::new());
    let gate = Arc::new(PushGate::new());
    let metrics = Arc::new(Metrics::default());
    let mut refresher = Refresher::new(
        db.clone(),
        redis_url.clone(),
        hub.clone(),
        gate.clone(),
        metrics.clone(),
        Arc::new(crate::xds::Signals::default()),
    )
    .await
    .expect("Refresher 建连失败");
    let version = namespace::get(&db, &ns.id)
        .await
        .expect("读空间失败")
        .expect("空间应存在")
        .version;
    refresher.refresh(&ns.id, Some(version)).await;

    // 3) ADS 面
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定随机端口失败");
    let addr = listener.local_addr().expect("取地址失败");
    let recorder = PushRecorder::new(db.clone(), metrics.clone());
    let service_face = AdsService::new(
        db.clone(),
        hub.clone(),
        gate.clone(),
        metrics.clone(),
        recorder.clone(),
    );
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(AggregatedDiscoveryServiceServer::new(service_face))
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
    });

    // 4) 一条流同时订 EDS 与 CDS：策略改的是 CDS/RDS，实例改的是 EDS
    let mut client = AggregatedDiscoveryServiceClient::connect(format!("http://{addr}"))
        .await
        .expect("连接 gRPC 失败");
    let (tx, rx) = mpsc::channel(8);
    let mut stream = client
        .stream_aggregated_resources(ReceiverStream::new(rx))
        .await
        .expect("建流失败")
        .into_inner();
    tx.send(subscribe(&ns.id, EDS)).await.expect("订阅 EDS");
    tx.send(subscribe(&ns.id, CDS)).await.expect("订阅 CDS");

    let cla = next_of(&mut stream, EDS, |r| endpoints(r).len() == 1).await;
    assert_eq!(
        endpoints(&cla),
        vec!["10.9.0.1:8080".to_string()],
        "首帧应含刚注册的端点"
    );
    let cluster_name = format!("{}/{SERVICE}", ns.id);
    let cds = next_of(&mut stream, CDS, |r| {
        lb_of(r, &cluster_name) == Some(cluster_pb::cluster::LbPolicy::RoundRobin)
    })
    .await;
    let cluster = cluster_by_name(&cds, &cluster_name).expect("应有本服务的集群");
    assert_eq!(
        cluster.lb_policy,
        cluster_pb::cluster::LbPolicy::RoundRobin as i32,
        "没配策略时是默认轮询"
    );
    tx.send(feedback(&ns.id, &cla, None))
        .await
        .expect("ACK EDS");
    tx.send(feedback(&ns.id, &cds, None))
        .await
        .expect("ACK CDS");

    // 5) 发布策略：负载均衡换 least_request，CDS 必须跟着变并推送
    let policy = xdsd_store::policy::create(
        &db,
        &crate::testdb::meta(),
        &ns.id,
        &format!("p-{suffix}"),
        "match:\n  type: all\nlb: least_request\ntimeout_ms: 1500\n",
    )
    .await
    .expect("建策略失败");
    let published = xdsd_store::policy::publish(&db, &crate::testdb::meta(), &policy.id, None)
        .await
        .expect("发布失败");
    // 回滚只能回到**已发布过的**版本（历史表里有那一版），建策略时的版本不在历史里
    let first_published = published.version;
    let bumped = namespace::get(&db, &ns.id)
        .await
        .expect("读空间失败")
        .expect("空间应存在")
        .version;
    assert!(
        bumped > version,
        "发布要推进空间版本：{version} -> {bumped}"
    );
    refresher.refresh(&ns.id, Some(bumped)).await;

    let cds_after = next_of(&mut stream, CDS, |r| {
        lb_of(r, &cluster_name) == Some(cluster_pb::cluster::LbPolicy::LeastRequest)
    })
    .await;
    assert_ne!(
        cds_after.version_info, cds.version_info,
        "发布后必须推一个新版本，而不是等下次重连"
    );
    let cluster = cluster_by_name(&cds_after, &cluster_name).expect("应有本服务的集群");
    assert_eq!(
        cluster.lb_policy,
        cluster_pb::cluster::LbPolicy::LeastRequest as i32,
        "策略要落到集群上"
    );
    tx.send(feedback(&ns.id, &cds_after, None))
        .await
        .expect("ACK CDS");

    // 6) 再发一版（ring_hash），然后回滚到上一版：CDS 要回到 least_request
    let draft = xdsd_store::policy::save_draft(
        &db,
        &crate::testdb::meta(),
        &policy.id,
        published.draft_rev,
        "match:\n  type: all\nlb: ring_hash\n",
    )
    .await
    .expect("存草稿失败");
    xdsd_store::policy::publish(
        &db,
        &crate::testdb::meta(),
        &policy.id,
        Some(draft.draft_rev),
    )
    .await
    .expect("二次发布失败");
    let bumped = namespace::get(&db, &ns.id)
        .await
        .expect("读空间失败")
        .expect("空间应存在")
        .version;
    refresher.refresh(&ns.id, Some(bumped)).await;

    let cds_second = next_of(&mut stream, CDS, |r| {
        lb_of(r, &cluster_name) == Some(cluster_pb::cluster::LbPolicy::RingHash)
    })
    .await;
    let cluster = cluster_by_name(&cds_second, &cluster_name).expect("应有本服务的集群");
    assert_eq!(
        cluster.lb_policy,
        cluster_pb::cluster::LbPolicy::RingHash as i32,
        "第二版策略要生效"
    );
    tx.send(feedback(&ns.id, &cds_second, None))
        .await
        .expect("ACK CDS");

    // 7) 回滚到第一版：内容回到 least_request，版本继续往前推
    xdsd_store::policy::rollback(&db, &crate::testdb::meta(), &policy.id, first_published)
        .await
        .expect("回滚失败");
    let rolled = namespace::get(&db, &ns.id)
        .await
        .expect("读空间失败")
        .expect("空间应存在")
        .version;
    assert!(rolled > bumped, "回滚也是往前推版本：{bumped} -> {rolled}");
    refresher.refresh(&ns.id, Some(rolled)).await;

    let cds_rolled = next_of(&mut stream, CDS, |r| {
        lb_of(r, &cluster_name) == Some(cluster_pb::cluster::LbPolicy::LeastRequest)
    })
    .await;
    let cluster = cluster_by_name(&cds_rolled, &cluster_name).expect("应有本服务的集群");
    assert_eq!(
        cluster.lb_policy,
        cluster_pb::cluster::LbPolicy::LeastRequest as i32,
        "回滚后应回到第一版的内容"
    );
    tx.send(feedback(&ns.id, &cds_rolled, None))
        .await
        .expect("ACK CDS");

    // 8) 再起一个实例 → EDS 变化；这次**拒收**，验证回执真的落账
    register(&redis, &ns.id, "10.9.0.2:8080").await;
    refresher.refresh(&ns.id, None).await;
    let cla_second = next_of(&mut stream, EDS, |r| endpoints(r).len() == 2).await;
    let mut seen = endpoints(&cla_second);
    seen.sort();
    assert_eq!(
        seen,
        vec!["10.9.0.1:8080".to_string(), "10.9.0.2:8080".to_string()],
        "扩容后两个端点都要在"
    );
    tx.send(feedback(&ns.id, &cla_second, Some("端点列表解析失败")))
        .await
        .expect("NACK EDS");

    let stored = wait_for_nack(&recorder, &db, &ns.id).await;
    assert_eq!(
        stored.version.to_string(),
        cla_second.version_info,
        "回执要记在这一次下发上"
    );
    assert!(
        stored
            .nack_summary
            .as_deref()
            .is_some_and(|summary| summary.contains("端点列表解析失败")),
        "摘要要保留错误原文，实际: {:?}",
        stored.nack_summary
    );

    drop(tx);
    drop(client);
    server.abort();
    namespace::delete(&db, &crate::testdb::meta(), &ns.id)
        .await
        .ok();
    let _ = service;
}
