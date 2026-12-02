use tokio::sync::OnceCell;

static MIGRATED: OnceCell<()> = OnceCell::const_new();

/// 每个测试 runtime 单独建连接池；迁移在本测试进程内只执行一次。
pub async fn db() -> xdsd_store::Db {
    let url = std::env::var(super::DATABASE_URL_KEY).expect("测试需要 DATABASE_URL");
    let migrate_url = url.clone();
    MIGRATED
        .get_or_init(move || async move {
            xdsd_store::migrate(&migrate_url).await.expect("迁移失败");
        })
        .await;
    xdsd_store::connect(&url).await.expect("连接 PG 失败")
}

/// 为某空间签发一枚数据面凭证，返回明文。
///
/// 名字带 pid 与纳秒：同空间内重名会被唯一约束挡住，而测试库是共享的，
/// pid 单独用有复用风险（上一次运行异常退出会留下同名行）。
pub async fn data_plane_token(db: &xdsd_store::Db, namespace_id: &str) -> String {
    let run_id = format!(
        "{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("系统时间异常")
            .as_nanos()
    );
    let meta = xdsd_store::audit::Meta {
        actor: "test@xdsd.test".into(),
        client_ip: None,
    };
    xdsd_store::proxy_token::issue(db, &meta, namespace_id, &format!("t-{run_id}"), None)
        .await
        .expect("签发数据面凭证失败")
        .token
        .expose()
        .to_string()
}

/// 给请求挂上数据面凭证。
pub fn with_token<T>(message: T, token: &str) -> tonic::Request<T> {
    let mut request = tonic::Request::new(message);
    request.metadata_mut().insert(
        super::grpc::auth::TOKEN_METADATA,
        token.parse().expect("令牌是 ASCII"),
    );
    request
}

/// 起一张完整的 gRPC 面（注册 + ADS + 配置），返回监听地址与后台任务。
///
/// `auth_required` 直接传给鉴权图层：需要「匿名」语义的用例传 `false`，
/// 不必去改库里的全局开关——那会让同一进程里并行的用例互相干扰。
pub async fn grpc_face(
    db: xdsd_store::Db,
    auth_required: bool,
) -> (String, tokio::task::JoinHandle<std::io::Result<()>>) {
    grpc_face_with_heartbeat(db, auth_required, 10_000).await
}

/// 同上，但自定义服务端心跳间隔。
///
/// 实例 TTL = 3 × 心跳，所以想在不等待 30 秒的前提下验证「心跳真的在续期」，
/// 只能把心跳压到下限（1 秒）——TTL 3 秒，进程被挂住就会掉。
pub async fn grpc_face_with_heartbeat(
    db: xdsd_store::Db,
    auth_required: bool,
    heartbeat_ms: u64,
) -> (String, tokio::task::JoinHandle<std::io::Result<()>>) {
    use std::sync::Arc;

    let redis_url = std::env::var(super::REDIS_URL_KEY).expect("测试需要 REDIS_URL");
    let registry = xdsd_store::redis::registry::Registry::connect(&redis_url)
        .await
        .expect("连接 Redis 失败");
    let service = super::grpc::service::RegistryService::new(
        db.clone(),
        Arc::new(tokio::sync::Mutex::new(registry)),
        heartbeat_ms,
    );
    let recorder =
        super::xds::PushRecorder::new(db.clone(), Arc::new(super::metrics::Metrics::default()));
    let ads = super::grpc::ads::AdsService::new(
        db.clone(),
        Arc::new(super::xds::Hub::new()),
        Arc::new(super::xds::PushGate::new()),
        Arc::new(super::metrics::Metrics::default()),
        recorder,
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("绑定随机端口失败");
    let addr = listener.local_addr().expect("取地址失败").to_string();
    let config = super::grpc::config::ConfigService::new(
        db.clone(),
        Arc::new(super::grpc::config_events::ConfigEvents::new(
            redis_url.clone(),
        )),
    );
    let handle = tokio::spawn(super::grpc::server::serve_on(
        listener,
        service,
        ads,
        config,
        db,
        auth_required,
    ));
    (addr, handle)
}
/// 审计元信息：进程内测试共用一个 actor。
pub fn meta() -> xdsd_store::audit::Meta {
    xdsd_store::audit::Meta {
        actor: "test@xdsd.test".into(),
        client_ip: None,
    }
}

/// 不重复、且符合 `[a-z0-9-]{1,32}` 的临时名。
///
/// 唯一段是「纳秒 + 进程内序号」折叠出的 40 位十六进制：本 crate 没有 uuid 依赖，
/// 而纳秒单独用会在高并发下撞（macOS 时钟精度只到微秒），加个序号就稳妥了。
pub fn unique(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("系统时间异常")
        .as_nanos() as u64;
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}-{:010x}", (nanos ^ (seq << 40)) & 0xff_ffff_ffff)
}

/// 「单根键」形状的配置内容：`key:` 打头，正文整体缩进两格。
pub fn doc(key: impl AsRef<str>, body: &str) -> String {
    let key = key.as_ref();
    let indented: String = body
        .lines()
        .map(|line| {
            if line.trim().is_empty() {
                String::new()
            } else {
                format!("  {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("{key}:\n{indented}\n")
}
