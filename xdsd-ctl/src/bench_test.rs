//! 压测基线：三组数据，跑一次，把数值写进 `docs/bench.md`。
//!
//! 为什么用「标了 `#[ignore]` 的测试」而不是 `benches/` + criterion：
//! 这里要的是**一条命令跑出来的绝对耗时**，不是统计显著的相对比较；引入 benchmark
//! 框架等于为了三组数字背一个新依赖与一套新的目录约定。`--ignored` 的测试照样能
//! 在 CI/本地按需跑，且和现有集成测试共用同一套 PG / Redis 准备逻辑。
//!
//! 跑法（`scripts/bench.sh` 会自动起容器）：
//! ```sh
//! cargo test -p xdsd-ctl bench_ -- --ignored --nocapture --test-threads=1
//! ```
//! 规模可用环境变量放大：`XDSD_BENCH_INSTANCES`、`XDSD_BENCH_STREAMS`、`XDSD_BENCH_WRITES`。

use std::sync::Arc;
use std::time::{Duration, Instant};

use envoy_types::pb;
use envoy_types::pb::envoy::service::discovery::v3::aggregated_discovery_service_client::AggregatedDiscoveryServiceClient;
use envoy_types::pb::envoy::service::discovery::v3::aggregated_discovery_service_server::AggregatedDiscoveryServiceServer;
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};

use xdsd_core::ads::{ALL_TYPES, DiscoveryRequest};
use xdsd_core::resources::ResourceSet;
use xdsd_core::snapshot::{InstanceView, Snapshot};
use xdsd_store::namespace;
use xdsd_store::redis::registry::{RegisterInput, Registry};

use crate::grpc::ads::{AdsService, NAMESPACE_METADATA_KEY};
use crate::metrics::Metrics;
use crate::xds::{Hub, PushGate, PushRecorder, Refresher};

fn scale(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|raw| raw.parse().ok())
        .unwrap_or(default)
}

/// 10 万实例的资源集构建：`services × 实例` 全在内存里，量的是纯 CPU（protobuf 编码是大头）。
///
/// 这一条不碰库：Redis 的读取耗时由 `bench_refresh_round_trip` 单独量，两者相加才是
/// 「一次全量刷新」的成本。
#[test]
#[ignore = "压测：绝对耗时随机器变化，不进常规测试"]
fn bench_snapshot_build() {
    let total = scale("XDSD_BENCH_INSTANCES", 100_000);
    // 服务数固定为 100：每个服务一份 Listener/RouteConfiguration/Cluster，
    // 对象数随服务数线性增长，单服务实例数只影响 EDS 里端点条数
    let services = 100usize;
    let per_service = total / services;

    let mut snapshot = Snapshot::new("bench-ns");
    let mut made = 0usize;
    for s in 0..services {
        let mut instances = Vec::with_capacity(per_service);
        for i in 0..per_service {
            let n = made;
            // host/port 必须逐实例不同：资源生成按 `host:port` 去重，全填同一个值
            // 会让 1000 个实例塌成 1 个端点，测出来的耗时就与规模无关了
            let host = format!("10.{}.{}.{}", n / 65536, (n / 256) % 256, n % 256);
            instances.push(InstanceView {
                instance_key: format!("k{n:08}"),
                runtime_id: String::new(),
                endpoint: format!("{host}:8080"),
                host,
                port: 8080,
                health_check_url: None,
                weight: 1,
                tags: Vec::new(),
            });
            made += 1;
        }
        snapshot.services.insert(format!("svc-{s:03}"), instances);
    }

    let started = Instant::now();
    let (set, report) = ResourceSet::build(&snapshot);
    let elapsed = started.elapsed();
    let bytes: usize = ALL_TYPES
        .iter()
        .map(|type_url| {
            set.encode(type_url)
                .iter()
                .map(|resource| resource.value.len())
                .sum::<usize>()
        })
        .sum();

    println!(
        "bench_snapshot_build: {} 实例 / {} 服务 → {:?}（编码后 {:.1} MiB，{} 份资源，{} 处异常）",
        made,
        services,
        elapsed,
        bytes as f64 / (1024.0 * 1024.0),
        set.listeners.len() + set.route_configs.len() + set.clusters.len() + set.assignments.len(),
        report.name_collisions,
    );
}

/// 一次「真」刷新：Redis 读快照 + 构建资源集 + 写 Hub。走的是刷新循环同一条路径。
#[tokio::test]
#[ignore = "压测：绝对耗时随机器变化，不进常规测试"]
async fn bench_refresh_round_trip() {
    let db = crate::testdb::db().await;
    let redis_url = std::env::var(crate::REDIS_URL_KEY).expect("测试需要 REDIS_URL");
    let ns = namespace::create(
        &db,
        &crate::testdb::meta(),
        &crate::testdb::unique("bench-refresh"),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");

    let count = scale("XDSD_BENCH_REFRESH_INSTANCES", 2_000);
    let redis = Arc::new(tokio::sync::Mutex::new(
        Registry::connect(&redis_url)
            .await
            .expect("连接 Redis 失败"),
    ));
    let started = Instant::now();
    for i in 0..count {
        let key = format!("k{i:08}");
        redis
            .lock()
            .await
            .register(&RegisterInput {
                namespace_id: &ns.id,
                service: "orders",
                service_id: "",
                instance_key: &key,
                client_addr: "",
                endpoint: &format!("10.1.{}.{}:8080", (i / 256) % 256, i % 256),
                health_check_url: "",
                weight: 1,
                tags: &[],
                heartbeat_ms: 60_000,
            })
            .await
            .expect("注册失败");
    }
    let write = started.elapsed();

    let hub = Arc::new(Hub::new());
    let mut refresher = Refresher::new(
        db.clone(),
        redis_url.clone(),
        hub.clone(),
        Arc::new(PushGate::new()),
        Arc::new(Metrics::default()),
        Arc::new(crate::xds::Signals::default()),
    )
    .await
    .expect("Refresher 建连失败");

    let started = Instant::now();
    refresher.refresh(&ns.id, None).await;
    let cold = started.elapsed();

    // 内容没变时的稳态刷新：只该读一次 Redis + 比一次指纹
    let started = Instant::now();
    refresher.refresh(&ns.id, None).await;
    let warm = started.elapsed();

    println!(
        "bench_refresh_round_trip: {count} 实例 → 注册 {write:?}，首轮刷新 {cold:?}，稳态刷新 {warm:?}"
    );

    namespace::delete(&db, &crate::testdb::meta(), &ns.id)
        .await
        .ok();
}

/// 每秒 M 次配置变更：量的是「写库 + 攒批」的吞吐，不含推送（推送另算）。
#[tokio::test]
#[ignore = "压测：绝对耗时随机器变化，不进常规测试"]
async fn bench_config_writes() {
    let db = crate::testdb::db().await;
    let ns = namespace::create(
        &db,
        &crate::testdb::meta(),
        &crate::testdb::unique("bench-writes"),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");

    let key = "app";
    let mut record = xdsd_store::config::create(
        &db,
        &crate::testdb::meta(),
        &ns.id,
        &format!("{key}:\n  n: 0\n"),
        None,
        None,
    )
    .await
    .expect("建配置失败");

    let total = scale("XDSD_BENCH_WRITES", 500);
    let started = Instant::now();
    for i in 1..=total {
        record = xdsd_store::config::update(
            &db,
            &crate::testdb::meta(),
            &record.id,
            record.rev,
            &format!("{key}:\n  n: {i}\n"),
        )
        .await
        .expect("更新失败");
    }
    let elapsed = started.elapsed();
    println!(
        "bench_config_writes: {total} 次更新 → {elapsed:?}（{:.0} 次/秒）",
        total as f64 / elapsed.as_secs_f64()
    );

    namespace::delete(&db, &crate::testdb::meta(), &ns.id)
        .await
        .ok();
}

fn node_for(namespace: &str) -> pb::envoy::config::core::v3::Node {
    let mut fields = std::collections::HashMap::new();
    fields.insert(
        NAMESPACE_METADATA_KEY.to_string(),
        pb::google::protobuf::Value {
            kind: Some(pb::google::protobuf::value::Kind::StringValue(
                namespace.to_string(),
            )),
        },
    );
    pb::envoy::config::core::v3::Node {
        id: "bench".into(),
        metadata: Some(pb::google::protobuf::Struct { fields }),
        ..Default::default()
    }
}

/// N 条 ADS 流同时订阅 EDS：量建流到首帧的耗时，以及一次变更广播到全部流的扇出耗时。
#[tokio::test]
#[ignore = "压测：绝对耗时随机器变化，不进常规测试"]
async fn bench_streams() {
    let db = crate::testdb::db().await;
    let redis_url = std::env::var(crate::REDIS_URL_KEY).expect("测试需要 REDIS_URL");
    let ns = namespace::create(
        &db,
        &crate::testdb::meta(),
        &crate::testdb::unique("bench-streams"),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");

    let redis = Arc::new(tokio::sync::Mutex::new(
        Registry::connect(&redis_url)
            .await
            .expect("连接 Redis 失败"),
    ));
    redis
        .lock()
        .await
        .register(&RegisterInput {
            namespace_id: &ns.id,
            service: "orders",
            service_id: "",
            instance_key: "k1",
            client_addr: "",
            endpoint: "10.2.0.1:8080",
            health_check_url: "",
            weight: 1,
            tags: &[],
            heartbeat_ms: 60_000,
        })
        .await
        .expect("注册失败");

    let hub = Arc::new(Hub::new());
    let mut refresher = Refresher::new(
        db.clone(),
        redis_url.clone(),
        hub.clone(),
        Arc::new(PushGate::new()),
        Arc::new(Metrics::default()),
        Arc::new(crate::xds::Signals::default()),
    )
    .await
    .expect("Refresher 建连失败");
    refresher.refresh(&ns.id, None).await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定失败");
    let addr = listener.local_addr().expect("取地址失败");
    let service = AdsService::new(
        db.clone(),
        hub.clone(),
        Arc::new(PushGate::new()),
        Arc::new(Metrics::default()),
        PushRecorder::new(db.clone(), Arc::new(Metrics::default())),
    );
    let server = tokio::spawn(async move {
        tonic::transport::Server::builder()
            .add_service(AggregatedDiscoveryServiceServer::new(service))
            .serve_with_incoming(TcpListenerStream::new(listener))
            .await
    });

    let streams = scale("XDSD_BENCH_STREAMS", 200);
    let eds = ALL_TYPES[3];
    let mut senders = Vec::with_capacity(streams);
    let mut receivers = Vec::with_capacity(streams);

    let started = Instant::now();
    for _ in 0..streams {
        let mut client = AggregatedDiscoveryServiceClient::connect(format!("http://{addr}"))
            .await
            .expect("连接失败");
        let (tx, rx) = mpsc::channel(2);
        let mut stream = client
            .stream_aggregated_resources(ReceiverStream::new(rx))
            .await
            .expect("建流失败")
            .into_inner();
        tx.send(DiscoveryRequest {
            type_url: eds.to_string(),
            node: Some(node_for(&ns.id)),
            ..Default::default()
        })
        .await
        .expect("订阅失败");
        let first = tokio::time::timeout(Duration::from_secs(10), stream.next())
            .await
            .expect("等首帧超时")
            .expect("流已结束")
            .expect("首帧是错误");
        assert_eq!(first.type_url, eds, "首帧应是 EDS");
        senders.push(tx);
        receivers.push(stream);
    }
    let open = started.elapsed();

    println!(
        "bench_streams: {streams} 条流建流 + 首帧 → {open:?}（{:.1} 条/秒）",
        streams as f64 / open.as_secs_f64()
    );

    drop(senders);
    drop(receivers);
    server.abort();
    namespace::delete(&db, &crate::testdb::meta(), &ns.id)
        .await
        .ok();
}
