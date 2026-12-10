//! xdsd-ctl：控制面进程入口。

mod grpc;
mod http;
mod metrics;
mod registry_file;
mod summary;
mod utils;
mod xds;

#[cfg(test)]
pub(crate) mod testdb;

#[cfg(test)]
mod sdk_test;

#[cfg(test)]
mod e2e_test;

#[cfg(test)]
mod bench_test;

use http::HostPolicy;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{Mutex, watch};
use tracing::{error, info, warn};
use tracing_subscriber::EnvFilter;
use xdsd_store::redis::registry as store;

pub const DATABASE_URL_KEY: &str = "DATABASE_URL";
pub const REDIS_URL_KEY: &str = "REDIS_URL";
/// 注册实例的 TTL = 3 × 心跳间隔；心跳由服务端决定并通过 `ttl_secs` 告知客户端。
const HEARTBEAT_SECS_KEY: &str = "XDSD_HEARTBEAT_SECS";
const DEFAULT_HEARTBEAT_SECS: u64 = 10;
/// 停机时等待 gRPC/ADS 收敛的宽限期；超时后强制 abort。
const SHUTDOWN_GRACE_SECS_KEY: &str = "XDSD_SHUTDOWN_GRACE_SECS";
const DEFAULT_SHUTDOWN_GRACE_SECS: u64 = 10;
/// 全局 ADS 并发流上限；0 = 不限。
const MAX_STREAMS_KEY: &str = "XDSD_MAX_CONCURRENT_STREAMS";
const DEFAULT_MAX_STREAMS: usize = 512;
/// 单条 ADS 流空闲超时；0 = 不超时。
const STREAM_IDLE_SECS_KEY: &str = "XDSD_STREAM_IDLE_TIMEOUT_SECS";
const DEFAULT_STREAM_IDLE_SECS: u64 = 3600;
/// 依赖探活：每 30s 探一次 PG / Redis，连续 2 次失败才撤销就绪。
const READY_PROBE_SECS: u64 = 30;
const READY_PROBE_TIMEOUT_SECS: u64 = 3;
const READY_PROBE_FAILURES: u32 = 2;
/// 兜底轮询间隔，**默认关闭**（0 = 不轮询）。
///
/// 正常路径一条都不轮询：注册/注销有 Redis 事件，实例到期由本机闹钟
/// （`xds::deadlines`）按最早到期时刻叫醒，空间清单/闸门由写接口发信号。
/// 这个兜底只为「有人绕过 API 直接改库」这种不受支持的操作留一条路，
/// 需要时把它设成毫秒数（例如 `60000`）。
const REFRESH_MS_KEY: &str = "XDSD_SNAPSHOT_REFRESH_MS";
/// 可用性天表的保留期（天）。约 13 个月，足够看年同比又不至于无限增长。
const AVAILABILITY_KEEP_DAYS: i64 = 400;
/// 实例事件表（注册/注销/心跳丢失）的保留期（天）。排障按需回溯半年足够。
const INSTANCE_EVENT_KEEP_DAYS: i64 = 180;
const DEFAULT_REFRESH_MS: u64 = 0;
const MIN_REFRESH_MS: u64 = 100;

fn main() {
    // 先处理 --version：不读环境变量、不连库，供发布物自检和版本对齐。
    if std::env::args().any(|arg| arg == "--version" || arg == "-V") {
        println!("xdsd-ctl {}", env!("CARGO_PKG_VERSION"));
        return;
    }

    let log_filter = std::env::var("RUST_LOG")
        .unwrap_or_else(|_| "info,sqlx=warn,sea_orm=warn,hyper=warn".to_string());
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::new(log_filter.clone()))
        .init();

    let ui_enabled = std::env::args().any(|arg| arg == "--ui");
    let hosts = HostPolicy::from_env();
    let database_url = std::env::var(DATABASE_URL_KEY)
        .ok()
        .filter(|value| !value.trim().is_empty());
    let redis_url = std::env::var(REDIS_URL_KEY)
        .ok()
        .filter(|value| !value.trim().is_empty());

    // 摘要先于任何连接与绑定：配置出错时也能看到生效的是什么
    print!(
        "{}",
        summary::render(
            ui_enabled,
            &hosts,
            database_url.as_deref(),
            redis_url.as_deref(),
            &log_filter
        )
    );

    let Some(database_url) = database_url else {
        error!("缺少环境变量 {DATABASE_URL_KEY}");
        std::process::exit(2);
    };
    let Some(redis_url) = redis_url else {
        error!("缺少环境变量 {REDIS_URL_KEY}");
        std::process::exit(2);
    };

    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            error!("创建 async 运行时失败：{err}");
            std::process::exit(1);
        }
    };
    let exit_code = runtime.block_on(run(database_url, redis_url, ui_enabled, hosts));
    drop(runtime);
    if exit_code != 0 {
        std::process::exit(exit_code);
    }
}

/// 启动阶段顺序固定，任何一步失败即退出，全部走完才置就绪：
///
/// 1. 数据库迁移（schema 必须先就位）
/// 2. 连接 PostgreSQL
/// 3. 版本计数器就位 —— 由 `namespaces.version` 行内维护，无独立对象
/// 4. 空间载入
/// 5. 首份快照
/// 6. 绑定常开面 —— gRPC、管理面、指标面
/// 7. 置就绪，`/readyz` 从此返回 200
async fn run(database_url: String, redis_url: String, ui_enabled: bool, hosts: HostPolicy) -> i32 {
    if let Err(err) = xdsd_store::migrate(&database_url).await {
        error!("migration 失败：{err}");
        std::process::exit(1);
    }
    info!("migration 已完成");

    let db = match xdsd_store::connect(&database_url).await {
        Ok(db) => db,
        Err(err) => {
            error!("连接 PostgreSQL 失败（连接串来自环境变量 {DATABASE_URL_KEY}）：{err}");
            error!("请检查 PG 是否已启动、端口与连接串是否一致");
            std::process::exit(1);
        }
    };
    info!("PostgreSQL 已连接");

    let heartbeat_ms = match std::env::var(HEARTBEAT_SECS_KEY) {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(secs) => secs * 1000,
            Err(_) => {
                error!("{HEARTBEAT_SECS_KEY} 不是合法整数：{raw}");
                std::process::exit(2);
            }
        },
        Err(_) => DEFAULT_HEARTBEAT_SECS * 1000,
    };
    if let Err(reason) = xdsd_core::registration::validate_heartbeat(heartbeat_ms) {
        error!("心跳间隔非法（{HEARTBEAT_SECS_KEY}）：{reason:?}");
        std::process::exit(2);
    }
    let shutdown_grace = match std::env::var(SHUTDOWN_GRACE_SECS_KEY) {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(secs) => secs,
            Err(_) => {
                error!("{SHUTDOWN_GRACE_SECS_KEY} 不是合法整数：{raw}");
                std::process::exit(2);
            }
        },
        Err(_) => DEFAULT_SHUTDOWN_GRACE_SECS,
    };
    let max_streams = match std::env::var(MAX_STREAMS_KEY) {
        Ok(raw) => match raw.trim().parse::<usize>() {
            Ok(limit) => limit,
            Err(_) => {
                error!("{MAX_STREAMS_KEY} 不是合法整数：{raw}");
                std::process::exit(2);
            }
        },
        Err(_) => DEFAULT_MAX_STREAMS,
    };
    let stream_idle_secs = match std::env::var(STREAM_IDLE_SECS_KEY) {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(secs) => secs,
            Err(_) => {
                error!("{STREAM_IDLE_SECS_KEY} 不是合法整数：{raw}");
                std::process::exit(2);
            }
        },
        Err(_) => DEFAULT_STREAM_IDLE_SECS,
    };

    let registry = match store::Registry::connect(&redis_url).await {
        Ok(registry) => registry,
        Err(err) => {
            error!("连接 Redis 失败（连接串来自环境变量 {REDIS_URL_KEY}）：{err}");
            std::process::exit(1);
        }
    };
    // gRPC 注册路径与管理面的实例列表共用这条连接：内部是 multiplexed 连接，
    // 一把 Mutex 足够，不必再开第二条
    let registry = Arc::new(Mutex::new(registry));
    info!("Redis 已连接");

    // 审计分区：启动时补齐当前月与次月；运行期每天再查一次，
    // 长驻进程跨月也不会把审计写崩
    match xdsd_store::audit::ensure_partitions(&db).await {
        Ok(()) => {}
        Err(err) => {
            error!("审计分区就绪失败：{err}");
            std::process::exit(1);
        }
    }
    // 可用性天表同样按月分区：写入时没有对应分区会直接失败，所以启动一次
    if let Err(err) = xdsd_store::availability::ensure_partitions(&db).await {
        error!("可用性分区就绪失败：{err}");
        std::process::exit(1);
    }
    // 数据清理：会话、推送回执、投递记录都有保留期（见 `xdsd_store::maintenance`）。
    // 启动时先跑一次，长驻进程每天再跑一次——两件事都不该等到下一个重启
    match xdsd_store::maintenance::purge(&db).await {
        Ok(purged) => info!(
            sessions = purged.sessions,
            push_results = purged.push_results,
            webhook_deliveries = purged.webhook_deliveries,
            "已清理过期的会话、推送回执与投递记录"
        ),
        Err(err) => warn!(error = %err, "启动清理失败（不影响启动）"),
    }
    tokio::spawn({
        let db = db.clone();
        async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(86_400));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                if let Err(err) = xdsd_store::audit::ensure_partitions(&db).await {
                    warn!(error = %err, "审计分区补建失败");
                }
                if let Err(err) = xdsd_store::availability::ensure_partitions(&db).await {
                    warn!(error = %err, "可用性分区补建失败");
                }
                if let Err(err) = xdsd_store::instance::ensure_partitions(&db).await {
                    warn!(error = %err, "实例事件分区补建失败");
                }
                // 保留 400 天（约 13 个月），更早的整月分区直接丢掉
                if let Err(err) =
                    xdsd_store::availability::drop_old_partitions(&db, AVAILABILITY_KEEP_DAYS).await
                {
                    warn!(error = %err, "可用性过期分区清理失败");
                }
                if let Err(err) =
                    xdsd_store::instance::drop_old_partitions(&db, INSTANCE_EVENT_KEEP_DAYS).await
                {
                    warn!(error = %err, "实例事件过期分区清理失败");
                }
                match xdsd_store::maintenance::purge(&db).await {
                    Ok(purged) => info!(
                        sessions = purged.sessions,
                        push_results = purged.push_results,
                        webhook_deliveries = purged.webhook_deliveries,
                        "已清理过期的会话、推送回执与投递记录"
                    ),
                    Err(err) => warn!(error = %err, "定期清理失败"),
                }
            }
        }
    });

    // 阶段 4：初始状态按 **人 → 空间 → 权限** 的顺序落。

    // ① 根账号：空库里的第一个账号，自动拿到系统级管理员（规则在 `create_user` 里）
    let bootstrap_admin = match ensure_bootstrap_admin(&db).await {
        Ok(admin) => admin,
        Err(err) => {
            error!("首启管理员初始化失败：{err}");
            std::process::exit(1);
        }
    };

    // ② 默认空间：未声明空间的客户端要有落点（服务起来之前就得有）。
    let root_meta = xdsd_store::audit::Meta {
        actor: bootstrap_admin
            .as_ref()
            .map_or_else(|| "system".to_string(), |admin| admin.email.clone()),
        client_ip: None,
    };
    let default_namespace = match xdsd_store::namespace::ensure_default(&db, &root_meta).await {
        Ok(namespace) => namespace,
        Err(err) => {
            error!("默认空间就绪失败：{err}");
            std::process::exit(1);
        }
    };
    info!(id = %default_namespace.id, "默认空间就绪");

    // ③ 空间权限：把这个空间的 admin 给根账号（建号那一刻空间还不存在，所以只能补在这里）
    if let Some(admin) = &bootstrap_admin {
        if let Err(err) =
            xdsd_store::namespace::bind_default_admin(&db, &root_meta, &admin.id).await
        {
            // 绑定失败不退出：账号与默认空间都已就位，人登进来还能自己补；
            // 但要说清楚，否则「第一个账号进不去任何空间」会变成一次无头悬案
            error!(error = %err, user = %admin.email, "初始账号的默认空间管理员绑定失败");
        } else {
            info!(id = %admin.id, "初始账号已就位（系统级管理员 + 默认空间管理员）");
        }
    }

    ensure_cli_credential(&db).await;

    // 密文加密主密钥在迁移时已写入 settings；启动时校验一次可解，
    // 缺失/非法 = 密文功能整体不可用，拒绝启动比装死诚实。
    match xdsd_store::secret::verify_master_key(&db).await {
        Ok(key_id) => info!(key_id, "密文加密主密钥就绪"),
        Err(err) => {
            error!("密文加密主密钥不可用：{err}");
            error!("请使用 xdsd set master-key");
            error!("   或 openssl rand -hex 32 | xdsd set master-key --stdin # 手动指定");
            error!("重新指定后，已存储的密文内容将会清空。");
            std::process::exit(1);
        }
    }

    // 0 = 不轮询（默认）；>0 = 保留一条稀疏的兜底扫描
    let refresh_fallback = match std::env::var(REFRESH_MS_KEY) {
        Ok(raw) => match raw.trim().parse::<u64>() {
            Ok(0) => None,
            Ok(ms) => Some(Duration::from_millis(ms.max(MIN_REFRESH_MS))),
            Err(_) => {
                error!("{REFRESH_MS_KEY} 不是合法整数：{raw}");
                std::process::exit(2);
            }
        },
        Err(_) => match DEFAULT_REFRESH_MS {
            0 => None,
            ms => Some(Duration::from_millis(ms)),
        },
    };

    // 授权矩阵：来自数据库，装载失败即退出——没有矩阵等于没有权限边界，
    // 宁可起不来。空矩阵不拦（可能只是还没配策略），但必须让人看见。
    let policies = xdsd_store::rbac::PolicyAdapter::new(db.clone());
    let authorizer = match xdsd_store::rbac::Authorizer::load(&policies).await {
        Ok(authorizer) => Arc::new(authorizer),
        Err(err) => {
            error!("装载角色矩阵失败：{err}");
            std::process::exit(1);
        }
    };
    if authorizer.is_empty() {
        warn!("策略表为空：所有权限判定都会拒绝（包括 CLI 通道）。请检查 casbin_rule 是否有数据");
    } else if let Ok(count) = xdsd_store::rbac::list_roles(&db, None).await {
        info!(
            policies = authorizer.len(),
            roles = count.len(),
            "授权矩阵已装载"
        );
    }

    // 配置变更事件发布器：Config.Watch 的订阅者靠它「尽快」重读
    let config_events = match xdsd_store::redis::config_events::Publisher::connect(&redis_url).await
    {
        Ok(publisher) => Arc::new(publisher),
        Err(err) => {
            error!("配置变更事件通道连接 Redis 失败：{err}");
            std::process::exit(1);
        }
    };
    // 删除空间的清场通道：独立连接，不跟注册热路径抢
    let purge_channel = match xdsd_store::redis::purge::Channel::connect(&redis_url).await {
        Ok(channel) => Arc::new(channel),
        Err(err) => {
            error!("删除清场通道连接 Redis 失败：{err}");
            std::process::exit(1);
        }
    };
    let hub = Arc::new(xds::Hub::new());
    let gate = Arc::new(xds::PushGate::new());
    // 进程内信号源：一处构造，刷新循环 / 注册路径 / 管理面写接口共用
    let signals = Arc::new(xds::Signals::default());
    // 登录限速：连不上就只告警，把限速降级成「不可用」（放行），
    // 不能让管理面因为限速器连不上而彻底进不去
    let rate_limit = match xdsd_store::redis::rate_limit::Limiter::connect(&redis_url).await {
        Ok(limiter) => Some(Arc::new(limiter)),
        Err(err) => {
            warn!(error = %err, "登录限速器连接失败，本次启动不限速");
            None
        }
    };
    let webhook_queue = match xdsd_store::redis::webhook_queue::WebhookQueue::connect(&redis_url)
        .await
    {
        Ok(queue) => Some(Arc::new(queue)),
        Err(err) => {
            warn!(error = %err, "Webhook Redis 唤醒队列连接失败，将仅使用 PostgreSQL outbox 对账");
            None
        }
    };

    let mut ctx = http::Ctx::new(
        hosts,
        db.clone(),
        authorizer,
        Some(config_events),
        Some(purge_channel),
        Some(hub.clone()),
        signals.clone(),
        Some(registry.clone()),
        webhook_queue,
    )
    .with_ui(ui_enabled);
    if let Some(limiter) = rate_limit {
        ctx = ctx.with_rate_limit(limiter);
    }

    // 阶段 5：首份快照。资源集在位之后再开端口，代理连上就能拿到东西。
    // Refresher 用独立的 Redis 连接，快照拉取不与注册 / 心跳抢带宽。
    let mut refresher = match xds::Refresher::new(
        db.clone(),
        redis_url.clone(),
        hub.clone(),
        gate.clone(),
        ctx.metrics(),
        signals.clone(),
    )
    .await
    {
        Ok(refresher) => refresher,
        Err(err) => {
            error!("快照刷新通道连接 Redis 失败：{err}");
            std::process::exit(1);
        }
    };
    let primed = match refresher.prime().await {
        Ok(primed) => primed,
        Err(err) => {
            error!("首份快照未能就绪：{err}");
            std::process::exit(1);
        }
    };
    info!(namespaces = primed, "首份快照就绪");

    // 服务降级事件：记账器确认的状态翻转喂给 webhook 通知器
    refresher
        .recorder()
        .lock()
        .await
        .set_notifier(ctx.webhooks());

    probe_curl();

    // 可用性日切：每天 UTC 00:05 把还在进行中的状态段结到昨天。
    // 不跑的话，一个连续 up 三天的服务要等到下次状态变化才会落库。
    let availability = refresher.recorder();
    tokio::spawn(async move {
        loop {
            tokio::time::sleep(xds::availability::until_next_roll()).await;
            availability.lock().await.roll_day().await;
            info!("可用性日切完成");
        }
    });

    // 实例生命周期的两个后台动作：心跳「最后见过」的攒批刷新与巡检下线。
    // 必须成对存在——只上巡检不上刷新，在线实例会被判成心跳超时。
    let seen = std::sync::Arc::new(xds::lifecycle::SeenTracker::new(db.clone()));
    {
        let seen = std::sync::Arc::clone(&seen);
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(xds::lifecycle::FLUSH_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            ticker.tick().await; // 首个 tick 立即返回，跳过
            loop {
                ticker.tick().await;
                match seen.flush().await {
                    Ok(0) => {}
                    Ok(count) => tracing::debug!(count, "心跳时间已批量刷新"),
                    Err(err) => tracing::warn!(error = %err, "心跳时间批量刷新失败，下一轮重试"),
                }
            }
        });
    }
    // 可用性定期结账：让当天的数据在几分钟内就能看到，而不是等下次状态变化或日切
    {
        let availability = refresher.recorder();
        tokio::spawn(async move {
            // 首轮提前：重启后 30 秒就能看到数据，不必等满一个周期
            tokio::time::sleep(xds::availability::FIRST_FLUSH).await;
            loop {
                availability.lock().await.flush().await;
                tokio::time::sleep(xds::availability::FLUSH_INTERVAL).await;
            }
        });
    }
    {
        let db = db.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(xds::lifecycle::PATROL_INTERVAL);
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            // 首轮跳过：刚启动时库里的 last_seen_at 还是上次运行留下的，心跳还没来得及
            // 刷新，这时候巡检会把活跃实例整批判成离线
            ticker.tick().await;
            loop {
                ticker.tick().await;
                xds::lifecycle::patrol(&db, xds::lifecycle::STALE_SECS).await;
            }
        });
    }

    // 健康探测：只喂徽章与将来的健康度统计，不参与下发
    let prober = std::sync::Arc::new(xds::health::Prober::new(
        db.clone(),
        std::sync::Arc::clone(&registry),
    ));
    tokio::spawn(async move { prober.run().await });

    // Webhook 投递循环：领取 outbox 里到期的投递，逐条并发发出
    tokio::spawn(std::sync::Arc::clone(&ctx.webhooks()).run());

    // 任一端口绑不上即退出；先 gRPC，再管理面，最后指标面
    let service = grpc::service::RegistryService::new(db.clone(), registry, heartbeat_ms)
        .with_signals((*signals).clone())
        .with_seen(std::sync::Arc::clone(&seen));
    // 推送回执：指标即时 +1，明细每 5s 攒批落 `push_results`
    let recorder = xds::PushRecorder::new(db.clone(), ctx.metrics());
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let ads = grpc::ads::AdsService::new(db.clone(), hub, gate, ctx.metrics(), recorder.clone())
        .with_shutdown(shutdown_rx.clone())
        .with_limits(
            max_streams,
            (stream_idle_secs > 0).then(|| Duration::from_secs(stream_idle_secs)),
        );
    // 变更信号按空间共享一条 Redis 订阅：订阅数再多也不增加连接
    let config_events = Arc::new(grpc::config_events::ConfigEvents::new(redis_url.clone()));
    let config = grpc::config::ConfigService::new(db.clone(), config_events);
    // 数据面鉴权开关在启动时读一次：它是升级过渡用的，改完重启即可
    let auth_required = xdsd_store::settings::data_plane_auth_required(&db).await;
    if !auth_required {
        warn!(
            "数据面鉴权已关闭（settings.{} = {}）：xDS 端口匿名可读，仅限升级过渡期使用",
            xdsd_store::settings::DATA_PLANE_AUTH_KEY,
            xdsd_store::settings::DATA_PLANE_AUTH_OFF
        );
    }
    let mut grpc_task = Some(
        grpc::server::run(
            service,
            ads,
            config,
            db.clone(),
            auth_required,
            shutdown_rx.clone(),
        )
        .await,
    );
    let mut server_task = Some(http::server::run(ctx.clone()).await);
    let mut metrics_task = Some(http::metrics::run(ctx.clone()).await);
    let mut refresh_task = Some(tokio::spawn(refresher.run(refresh_fallback)));
    let mut push_task = Some(tokio::spawn(recorder.clone().run()));

    ctx.mark_ready();
    info!(
        ui = ui_enabled,
        fallback_ms = refresh_fallback.map_or(0, |every| every.as_millis() as u64),
        "就绪（无兜底轮询时该值为 0）"
    );

    // 依赖探活：启动成功不等于依赖一直健康。连续失败才摘就绪，成功立即恢复；
    // 单次抖动不翻转，避免 LB 因一次 Redis 超时把整批请求抽走。
    let probe_ctx = ctx.clone();
    let probe_db = db.clone();
    let probe_registry = ctx.instance_registry().cloned();
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_secs(READY_PROBE_SECS));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut failures = 0u32;
        loop {
            ticker.tick().await;
            let pg_ok = matches!(
                tokio::time::timeout(
                    Duration::from_secs(READY_PROBE_TIMEOUT_SECS),
                    probe_db.ping(),
                )
                .await,
                Ok(Ok(()))
            );
            let redis_ok = match &probe_registry {
                Some(registry) => matches!(
                    tokio::time::timeout(Duration::from_secs(READY_PROBE_TIMEOUT_SECS), async {
                        let mut guard = registry.lock().await;
                        guard.ping().await
                    },)
                    .await,
                    Ok(Ok(()))
                ),
                None => false,
            };
            if pg_ok && redis_ok {
                if failures > 0 {
                    info!("PG / Redis 依赖探活恢复，重新就绪");
                }
                failures = 0;
                probe_ctx.mark_ready();
                continue;
            }
            failures += 1;
            warn!(
                failures,
                pg_ok,
                redis_ok,
                "PG/Redis 依赖探活失败{}",
                if failures >= READY_PROBE_FAILURES {
                    "，撤销就绪"
                } else {
                    "，暂不摘就绪"
                }
            );
            if failures >= READY_PROBE_FAILURES {
                probe_ctx.mark_not_ready();
            }
        }
    });

    // 核心服务或刷新任务意外退出时撤销就绪并停止进程，让外部监督器决定是否重启。
    let mut exit_code = 0;
    let mut exiting_cleanly = false;
    loop {
        tokio::select! {
            signal = shutdown_signal() => {
                ctx.mark_not_ready();
                match signal {
                    Ok(()) => {
                        info!("收到退出信号，开始停机");
                        let _ = shutdown_tx.send(true);
                        exiting_cleanly = true;
                    }
                    Err(err) => {
                        error!("监听退出信号失败：{err}");
                        exit_code = 1;
                    }
                }
                break;
            }
            result = async { grpc_task.as_mut().expect("已判定存在").await },
                if grpc_task.is_some() =>
            {
                report_exit("gRPC 服务", result);
                ctx.mark_not_ready();
                exit_code = 1;
                grpc_task = None;
                break;
            }
            result = async { server_task.as_mut().expect("已判定存在").await },
                if server_task.is_some() =>
            {
                report_exit("管理服务", result);
                ctx.mark_not_ready();
                exit_code = 1;
                server_task = None;
                break;
            }
            result = async { metrics_task.as_mut().expect("已判定存在").await },
                if metrics_task.is_some() =>
            {
                report_exit("指标服务", result);
                metrics_task = None;
            }
            result = async { refresh_task.as_mut().expect("已判定存在").await },
                if refresh_task.is_some() =>
            {
                match result {
                    Ok(()) => error!("快照刷新任务在没有退出信号的情况下结束"),
                    Err(err) => error!("快照刷新任务异常终止：{err}"),
                }
                ctx.mark_not_ready();
                exit_code = 1;
                refresh_task = None;
                break;
            }
            result = async { push_task.as_mut().expect("已判定存在").await },
                if push_task.is_some() =>
            {
                match result {
                    Ok(()) => error!("推送结果落库任务在没有退出信号的情况下结束"),
                    Err(err) => error!("推送结果落库任务异常终止：{err}"),
                }
                ctx.mark_not_ready();
                exit_code = 1;
                push_task = None;
                break;
            }
        }
    }

    // 停机：先通知 gRPC/ADS 收敛，最多等 grace；再清掉其余任务并落盘回执。
    if exiting_cleanly && let Some(mut task) = grpc_task.take() {
        match tokio::time::timeout(Duration::from_secs(shutdown_grace), &mut task).await {
            Ok(Ok(Ok(()))) => info!(grace_secs = shutdown_grace, "gRPC 面已优雅停机"),
            Ok(Ok(Err(err))) => warn!(error = %err, "gRPC 面停机时返回错误"),
            Ok(Err(err)) => warn!(error = %err, "gRPC 面任务异常结束"),
            Err(_) => {
                warn!(
                    grace_secs = shutdown_grace,
                    "gRPC 面在宽限期内未收敛，强制退出"
                );
                task.abort();
            }
        }
    }

    // 停机：先把攒下的回执落库，再按启动的反向顺序收尾
    if let Some(task) = push_task {
        task.abort();
    }
    recorder.flush().await;

    if let Some(task) = refresh_task {
        task.abort();
    }
    if let Some(task) = metrics_task {
        task.abort();
    }
    if let Some(task) = server_task {
        task.abort();
    }
    if let Some(task) = grpc_task {
        task.abort();
    }
    exit_code
}

/// 空库时建一个种子管理员账号，作为一切的起点。
///
/// 只在**一个账号都没有**时动手：否则每次启动都会试图建号（而且会撞邮箱唯一约束）。
/// 首次初始化必须显式提供 `XDSD_BOOTSTRAP_EMAIL` 与 `XDSD_BOOTSTRAP_PASSWORD`。
///
/// 账号由 `create_user` 建，顺带吃到「空库第一个账号自动成为系统级管理员」这条
/// bootstrap 规则；所以创建之后立刻就能建空间、管账号，不需要再做授权动作。
/// 启动时探测系统 curl 的版本。webhook 投递走系统 curl，版本差异影响
/// 行为（如错误码语义），提前记录便于排障。找不到 curl 只告警——hook
/// 未配置时不会发起投递，配了才会在投递时失败并记账。
fn probe_curl() {
    match std::process::Command::new("curl").arg("--version").output() {
        Ok(output) => {
            let first_line = String::from_utf8_lossy(&output.stdout)
                .lines()
                .next()
                .unwrap_or("")
                .to_owned();
            info!(version = %first_line, "webhook 投递使用系统 curl");
        }
        Err(err) => {
            warn!(error = %err, "系统里找不到 curl，webhook 投递将失败");
        }
    }
}

async fn ensure_bootstrap_admin(
    db: &xdsd_store::Db,
) -> Result<Option<xdsd_store::auth::UserRecord>, String> {
    if xdsd_store::auth::has_users(db)
        .await
        .map_err(|err| format!("查账号表失败：{err}"))?
    {
        return Ok(None);
    }

    let Some((email, password)) = bootstrap_credentials(
        std::env::var("XDSD_BOOTSTRAP_EMAIL").ok(),
        std::env::var("XDSD_BOOTSTRAP_PASSWORD").ok(),
    ) else {
        print_bootstrap_tutorial();
        return Err(
            "缺少初始管理员配置；请设置 XDSD_BOOTSTRAP_EMAIL 与 XDSD_BOOTSTRAP_PASSWORD"
                .to_string(),
        );
    };

    let user = xdsd_store::auth::create_user(
        db,
        &xdsd_store::audit::Meta {
            actor: "bootstrap".to_string(),
            client_ip: None,
        },
        &email,
        None,
        &password,
    )
    .await
    .map_err(|err| format!("创建初始管理员失败：{err}"))?;

    info!(email = %user.email, "空库：已按显式配置创建初始管理员账号");
    Ok(Some(user))
}

fn bootstrap_credentials(
    email: Option<String>,
    password: Option<String>,
) -> Option<(String, String)> {
    let email = email.filter(|value| !value.trim().is_empty())?;
    let password = password.filter(|value| !value.trim().is_empty())?;
    Some((email, password))
}

fn print_bootstrap_tutorial() {
    eprintln!(
        "\n尚未检测到初始管理员账号，拒绝启动。\n\
         首次启动前必须显式设置并导出以下两个环境变量，如：\n\
         export XDSD_BOOTSTRAP_EMAIL=\"admin@getxdsd.com\"\n\
         export XDSD_BOOTSTRAP_PASSWORD=\"xdsd@admin\"\n\n\
         设置后须重新启动；系统将使用这两个值创建初始管理员账号。\n\
         请勿将真实口令提交到代码库或分享给他人。\n"
    );
}

/// 保证本机有一枚可用的 CLI 通道凭据。
///
/// **不是每次启动都换**：本机 `registry.json` 里的 `cliToken` 还存在且仍然有效
/// （是 ctl 托管那条、未吊销、未过期）就什么都不做。只有下面几种情况才重签：
/// 文件不存在、被改坏、没有这个字段、令牌已失效。
///
/// 重签走 `rotate_auto_cli_grant`（吊销托管的旧行 + 签新的，同一事务），
/// **不碰人工创建给远程机器的授权**。写不进客户端配置（容器、权限、无 `HOME`）
/// 只打日志——令牌不进日志，人可以去 Web 上新建授权拿新的。
async fn ensure_cli_credential(db: &xdsd_store::Db) {
    let cidrs = vec!["127.0.0.1/32".to_string(), "::1/128".to_string()];

    if let Some(token) = registry_file::read_cli_token() {
        match xdsd_store::auth::is_valid_auto_cli_token(db, &token).await {
            Ok(true) => {
                info!("本机 CLI 通道凭据有效，保持不变");
                return;
            }
            Ok(false) => warn!("本机 CLI 通道凭据已失效，重新签发"),
            // 查不动库就按「不确定」处理：不重签，免得一个瞬时故障把所有 CLI 踢下线
            Err(err) => {
                warn!(error = %err, "校验本机 CLI 通道凭据失败，本次跳过签发");
                return;
            }
        }
    }

    match xdsd_store::auth::rotate_auto_cli_grant(db, &cidrs).await {
        Ok(token) => match registry_file::write_cli_token(token.expose(), &cidrs) {
            Ok(path) => info!(path = %path.display(), "已签发 CLI 通道凭据并写入本机"),
            Err(err) => warn!(
                error = %err,
                "已签发 CLI 通道凭据，但写入本机 CLI 配置失败；请在 Web 上新建授权以获取新令牌"
            ),
        },
        Err(err) => warn!(error = %err, "签发 CLI 通道凭据失败"),
    }
}

/// 服务退出时的统一上报。没有退出信号却结束，一定是异常。
fn report_exit(face: &str, result: Result<std::io::Result<()>, tokio::task::JoinError>) {
    match result {
        Ok(Ok(())) => error!("{face} 在没有退出信号的情况下结束"),
        Ok(Err(err)) => error!("{face} 异常退出：{err}"),
        Err(err) => error!("{face} 任务异常终止：{err}"),
    }
}

async fn shutdown_signal() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        let mut terminate =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
        tokio::select! {
            result = tokio::signal::ctrl_c() => result,
            _ = terminate.recv() => Ok(()),
        }
    }
    #[cfg(not(unix))]
    {
        tokio::signal::ctrl_c().await
    }
}

#[cfg(test)]
mod tests {
    use super::bootstrap_credentials;

    #[test]
    fn bootstrap_credentials_require_both_nonblank_values() {
        assert_eq!(
            bootstrap_credentials(
                Some("admin@example.com".to_string()),
                Some("configured-secret".to_string())
            ),
            Some((
                "admin@example.com".to_string(),
                "configured-secret".to_string()
            ))
        );
        assert!(bootstrap_credentials(None, Some("configured-secret".to_string())).is_none());
        assert!(bootstrap_credentials(Some("admin@example.com".to_string()), None).is_none());
        assert!(
            bootstrap_credentials(Some("  ".to_string()), Some("secret".to_string())).is_none()
        );
        assert!(
            bootstrap_credentials(
                Some("admin@example.com".to_string()),
                Some("\t".to_string())
            )
            .is_none()
        );
    }
}
