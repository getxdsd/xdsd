//! 业务配置的 gRPC 读取面：SDK 与代理从这里拿「现在生效的内容」。
//!
//! 与管理面的 `GET /configs` 有两点本质差别：
//! - **只给生效中的**：未到生效时刻、已过期、已禁用的组合都当作不存在；
//! - **密文已解析**：`${{ secrets.<key> }}` 换成真实值，所以这条路径必须带
//!   数据面凭证（见 [`super::auth`]）。
//!
//! 版本号取「这份内容最后一次变化的那个空间版本」：base 配置取最近一行版本历史，
//! 组合取关系变更时推进的 `version`。两者都来自同一条空间级版本线，可以直接比大小。
//!
//! 订阅（`Watch`）的口径：**事件只是叫醒信号**，内容永远从库里重读——所以
//! 事件丢了不会推错内容（30 秒兜底重读兜住），中间版本被合并（客户端只看到最新），
//! 删除也天然表现为「内容为空」，不需要给删除造一个版本号。

use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_stream::Stream;
use tokio_stream::wrappers::ReceiverStream;
use tonic::{Request, Response, Status};
use xdsd_core::resolve;
use xdsd_proto::config::v1::config_server::Config as ConfigApi;
use xdsd_proto::config::v1::{ConfigKind, ConfigRequest, ConfigResponse};
use xdsd_store::Db;

use super::auth::{self, Caller};
use super::config_events::ConfigEvents;
use xdsd_store::combined;
use xdsd_store::config;
use xdsd_store::namespace;
use xdsd_store::secret;

/// 订阅通道容量。小是故意的：消费慢时不该囤消息，囤最新一份就够。
const WATCH_BUFFER: usize = 4;
/// 兜底重读间隔。覆盖事件丢失、以及「到点生效 / 到点过期」这类没有写操作的迁移。
const WATCH_FALLBACK: Duration = Duration::from_secs(30);

/// 一份配置的下发形态。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Payload {
    /// 空间级版本号；不存在为 0。
    pub version: i64,
    pub kind: ConfigKind,
    /// 解析后的 YAML 文本；不存在或解析失败为空。
    pub yaml: String,
    /// 内容可用（能解析、密文能解开）。
    pub valid: bool,
    /// `valid = false` 时的原因。
    pub error: String,
}

impl Payload {
    fn missing() -> Self {
        Self {
            version: 0,
            kind: ConfigKind::Unspecified,
            yaml: String::new(),
            valid: true,
            error: String::new(),
        }
    }
}

/// Config 服务。
pub struct ConfigService {
    db: Db,
    /// 变更信号的分发器。空间内的所有订阅共享一条 Redis 连接。
    events: Arc<ConfigEvents>,
}

impl ConfigService {
    pub fn new(db: Db, events: Arc<ConfigEvents>) -> Self {
        Self { db, events }
    }
}

#[tonic::async_trait]
impl ConfigApi for ConfigService {
    async fn get(
        &self,
        request: Request<ConfigRequest>,
    ) -> Result<Response<ConfigResponse>, Status> {
        let caller = auth::caller(&request);
        let req = request.into_inner();
        let namespace_id = resolve_namespace(&self.db, &caller, &req.namespace_id).await?;
        if req.key.is_empty() {
            return Err(Status::invalid_argument("key: 不能为空"));
        }
        if !xdsd_core::ident::valid(&req.key) {
            return Err(Status::invalid_argument("key: 参数不合规"));
        }

        let payload = load(&self.db, &namespace_id, &req.key)
            .await
            .map_err(|err| Status::internal(format!("读取配置失败: {err}")))?;
        if !payload.valid {
            tracing::warn!(
                namespace = %namespace_id,
                key = %req.key,
                error = %payload.error,
                "配置下发内容不可用"
            );
        }
        Ok(Response::new(ConfigResponse {
            version: payload.version,
            kind: payload.kind as i32,
            payload: payload.yaml.into_bytes(),
            valid: payload.valid,
            error: payload.error,
        }))
    }

    async fn watch(
        &self,
        request: Request<ConfigRequest>,
    ) -> Result<Response<Self::WatchStream>, Status> {
        let caller = auth::caller(&request);
        let req = request.into_inner();
        let namespace_id = resolve_namespace(&self.db, &caller, &req.namespace_id).await?;
        if req.key.is_empty() {
            return Err(Status::invalid_argument("key: 不能为空"));
        }
        if !xdsd_core::ident::valid(&req.key) {
            return Err(Status::invalid_argument("key: 参数不合规"));
        }

        let (tx, rx) = mpsc::channel(WATCH_BUFFER);
        let db = self.db.clone();
        let events = Arc::clone(&self.events);
        tokio::spawn(async move {
            let result =
                serve_watch(db, events, namespace_id, req.key, req.since_version, &tx).await;
            if let Err(status) = result {
                let _ = tx.send(Err(status)).await;
            }
        });
        Ok(Response::new(Box::pin(ReceiverStream::new(rx))))
    }

    type WatchStream = Pin<Box<dyn Stream<Item = Result<ConfigResponse, Status>> + Send>>;
}

/// 订阅循环：首帧发当前值（`since_version` 已是它时跳过），之后只在内容变化时推。
///
/// 每个唤醒（事件或兜底定时）都重读库再比对，所以：
/// - 事件里的信息量无所谓，丢了也不推错；
/// - 连写十次只会看到最新那份；
/// - 删除自然表现为「内容为空」。
///
/// 变更信号来自进程内分发器：同一空间的所有订阅共享一条 Redis 连接，
/// 这里只等自己空间的那一份信号。
async fn serve_watch(
    db: Db,
    events: Arc<ConfigEvents>,
    namespace_id: String,
    key: String,
    since_version: i64,
    tx: &mpsc::Sender<Result<ConfigResponse, Status>>,
) -> Result<(), Status> {
    let mut signals = events.subscribe(&namespace_id);

    let first = load(&db, &namespace_id, &key)
        .await
        .map_err(|err| Status::internal(format!("读取配置失败: {err}")))?;
    let mut last = first.clone();
    // `since_version` 就是当前版本 = 客户端已经是最新的，省掉这一次发送
    if since_version == 0 || first.version != since_version {
        send(tx, &first).await?;
    }

    let mut ticker = tokio::time::interval(WATCH_FALLBACK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    ticker.tick().await; // 首个 tick 立即返回，跳过（首帧已经在上面发过）

    loop {
        let wake = tokio::select! {
            changed = signals.changed() => {
                if changed.is_err() {
                    // 分发器没了（进程在收尾）：流没有继续下去的意义
                    return Ok(());
                }
                true
            }
            _ = ticker.tick() => true,
        };
        if !wake {
            continue;
        }

        let payload = load(&db, &namespace_id, &key)
            .await
            .map_err(|err| Status::internal(format!("读取配置失败: {err}")))?;
        if payload == last {
            continue;
        }
        // 内容变成「不存在」时要分清是哪一种：配置被删了（继续守着，可能还会
        // 建回来），还是空间整个没了（该结束流，让客户端按 NOT_FOUND 处理）。
        // 后者若按「空配置」推下去，客户端会一直挂着等一份永远不会回来的内容。
        if payload.kind == ConfigKind::Unspecified {
            match namespace::get(&db, &namespace_id).await {
                Ok(Some(ns)) if ns.status != xdsd_core::namespace::Status::Deleting => {}
                Ok(_) => return Err(Status::not_found("namespace: 空间不存在")),
                // 查不动库时按「配置被删」处理：误杀一条流比漏一个删除更糟
                Err(err) => {
                    tracing::warn!(namespace = %namespace_id, error = %err, "确认空间状态失败，按配置删除处理");
                }
            }
        }
        send(tx, &payload).await?;
        last = payload;
    }
}

/// 把一个 Payload 写进订阅流。客户端断开时 `send` 失败，直接结束本流。
async fn send(
    tx: &mpsc::Sender<Result<ConfigResponse, Status>>,
    payload: &Payload,
) -> Result<(), Status> {
    if !payload.valid {
        tracing::warn!(error = %payload.error, "下发的配置内容不可用");
    }
    tx.send(Ok(ConfigResponse {
        version: payload.version,
        kind: payload.kind as i32,
        payload: payload.yaml.clone().into_bytes(),
        valid: payload.valid,
        error: payload.error.clone(),
    }))
    .await
    .map_err(|_| Status::cancelled("客户端已断开"))
}

/// 定空间：带凭证时凭证说了算（空 = 凭证绑定的空间），匿名时按请求解析。
///
/// 请求里显式写了空间就必须与凭证一致——拿测试空间的令牌声称要生产空间，
/// 直接拒，不做「自动纠正」。
async fn resolve_namespace(db: &Db, caller: &Caller, claimed: &str) -> Result<String, Status> {
    match caller {
        Caller::Verified(scope) => {
            if !(claimed.is_empty()
                || claimed == scope.namespace_id
                || claimed.eq_ignore_ascii_case(&scope.name))
            {
                return Err(Status::permission_denied(format!(
                    "凭证绑定的空间是 {}，与请求声明的 {claimed} 不一致",
                    scope.namespace_id
                )));
            }
            // 令牌还在不代表空间还在：签发之后空间可能已进入 deleting 或被删。
            // 对使用侧一律「不存在」，不提控制面正在做什么。
            match namespace::get(db, &scope.namespace_id).await {
                Ok(Some(ns)) if ns.status != xdsd_core::namespace::Status::Deleting => Ok(ns.id),
                Ok(_) => Err(Status::not_found("namespace: 空间不存在")),
                Err(err) => Err(Status::internal(format!("存储错误: {err}"))),
            }
        }
        Caller::Anonymous => match namespace::resolve(db, claimed).await {
            Ok(Some(ns)) => Ok(ns.id),
            Ok(None) => Err(Status::not_found(format!("namespace: 未找到 `{claimed}`"))),
            Err(err) => Err(Status::internal(format!("存储错误: {err}"))),
        },
    }
}

/// 取一份配置的下发形态：base 优先，其次组合，都没有就是不存在。
///
/// 两类存储错误的共同出口是「读取失败」——调用方都会转成 `INTERNAL`，
/// 不需要在这里区分是谁报的错。
async fn load(db: &Db, namespace_id: &str, key: &str) -> Result<Payload, String> {
    if let Some(record) = config::find_effective(db, namespace_id, key)
        .await
        .map_err(|err| err.to_string())?
    {
        let version = config::current_version(db, &record.id)
            .await
            .map_err(|err| err.to_string())?
            .unwrap_or_default();
        return Ok(
            match resolve_secrets(db, namespace_id, &record.source).await {
                Ok(yaml) => Payload {
                    version,
                    kind: ConfigKind::Config,
                    yaml,
                    valid: true,
                    error: String::new(),
                },
                Err(err) => Payload {
                    version,
                    kind: ConfigKind::Config,
                    yaml: String::new(),
                    valid: false,
                    error: err.to_string(),
                },
            },
        );
    }

    let Some(record) = combined::find(db, namespace_id, key)
        .await
        .map_err(|err| err.to_string())?
    else {
        return Ok(Payload::missing());
    };
    // 禁用的组合对使用侧等同于不存在
    if record.disabled_at.is_some() {
        return Ok(Payload::missing());
    }

    let keys: Vec<&str> = record.members.iter().map(|m| m.key.as_str()).collect();
    let sources = combined::effective_member_sources(db, namespace_id, &keys)
        .await
        .map_err(|err| err.to_string())?;
    let inputs: Vec<xdsd_core::combine::Member<'_>> = record
        .members
        .iter()
        .map(|member| xdsd_core::combine::Member {
            key: &member.key,
            // 库里回来的是 base 的原始大小写；成员引用可能写成别的形式（两边都是
            // citext，比对大小写不敏感）
            source: sources
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(&member.key))
                .map(|(_, source)| source.as_str()),
        })
        .collect();
    let resolved = xdsd_core::combine::resolve(&inputs);

    Ok(
        match resolve_secrets(db, namespace_id, &resolved.yaml).await {
            Ok(yaml) => Payload {
                version: record.version,
                kind: ConfigKind::Combined,
                yaml,
                valid: true,
                error: String::new(),
            },
            Err(err) => Payload {
                version: record.version,
                kind: ConfigKind::Combined,
                yaml: String::new(),
                valid: false,
                error: err.to_string(),
            },
        },
    )
}

/// 把 `${{ secrets.<key> }}` 换成真实值。
///
/// 两遍：先收集引用名（此时一律按「缺失」展开，只为拿名单），并行解出需要的
/// 密文，再正式展开一次。引用缺失但有默认值 → 用默认值；无默认值 → 空串，
/// 名字记进日志。
async fn resolve_secrets(db: &Db, namespace_id: &str, template: &str) -> Result<String, String> {
    let names = {
        // 作用域收在这一段里：`RefCell` 不能跨 await 存活，否则 future 不再是 `Send`
        let collected = std::cell::RefCell::new(Vec::<String>::new());
        let first = resolve::resolve(template, &|name: &str| {
            collected.borrow_mut().push(name.to_string());
            None
        });
        if let Err(err) = first {
            return Err(format!("内容不是合法 YAML: {err}"));
        }
        collected.into_inner()
    };

    let mut values: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    for name in names {
        if values.contains_key(&name) {
            continue;
        }
        match secret::decrypt_by_key(db, namespace_id, &name).await {
            Ok(Some(plain)) => {
                values.insert(name, plain);
            }
            Ok(None) => {}
            Err(err) => return Err(format!("密钥 `{name}` 解不开: {err}")),
        }
    }

    match resolve::resolve(template, &|name: &str| values.get(name).cloned()) {
        Ok(outcome) => {
            if !outcome.missing.is_empty() {
                tracing::warn!(
                    namespace = %namespace_id,
                    missing = %outcome.missing.join(", "),
                    "配置引用的密钥不存在，已按空值下发"
                );
            }
            Ok(outcome.yaml)
        }
        Err(err) => Err(format!("内容不是合法 YAML: {err}")),
    }
}

#[cfg(test)]
mod tests {

    use super::*;
    use xdsd_proto::config::v1::config_client::ConfigClient;

    /// 真 PG + 进程内 gRPC 面：密文解析、组合拼接、禁用等同不存在、
    /// 缺凭证与跨空间凭证都拒绝。
    #[tokio::test]
    async fn serves_effective_content_and_enforces_scope() {
        let db = crate::testdb::db().await;
        let pid = std::process::id();
        // 用独立空间：默认空间是共享的，留在里面的凭证会污染后续运行
        let ns = namespace::create(
            &db,
            &crate::testdb::meta(),
            &format!("t-cfg-{pid}"),
            None,
            None,
            None,
        )
        .await
        .expect("建空间失败");
        let (addr, server) = crate::testdb::grpc_face(db.clone(), true).await;
        let token = crate::testdb::data_plane_token(&db, &ns.id).await;
        let client = ConfigClient::connect(format!("http://{addr}"))
            .await
            .expect("连接 gRPC 失败");

        // 取一份配置：闭包里带上凭证，省得每次手写
        let get = |key: String, token: String, namespace: String| {
            let mut client = client.clone();
            async move {
                client
                    .get(crate::testdb::with_token(
                        ConfigRequest {
                            namespace_id: namespace,
                            key,
                            since_version: 0,
                        },
                        &token,
                    ))
                    .await
                    .map(|response| response.into_inner())
            }
        };

        // 1) base 配置 + 密文引用：下发的是解析后的内容
        let secret_key = format!("db-pass-{pid}");
        secret::create(&db, &crate::testdb::meta(), &ns.id, &secret_key, "hunter2")
            .await
            .expect("建密文失败");
        let base_key = format!("api-{pid}");
        let _base = config::create(&db, &crate::testdb::meta(), &ns.id, &crate::testdb::doc(&base_key, &format!(
                "database_url: postgres://app:${{{{ secrets.{secret_key} }}}}@db/app\nport: 5432\n"
            )), None, None)
        .await
        .expect("建配置失败");

        let response = get(base_key.clone(), token.clone(), ns.id.clone())
            .await
            .expect("Get 失败");
        assert_eq!(response.kind, ConfigKind::Config as i32);
        assert!(response.valid, "内容应可用: {}", response.error);
        assert!(response.version > 0, "版本必须来自版本历史");
        let yaml = String::from_utf8(response.payload).expect("payload 是 UTF-8");
        assert!(
            !yaml.contains("secrets."),
            "下发的必须是解析后的内容: {yaml}"
        );
        let parsed = xdsd_core::yaml::parse_loose(&yaml).expect("产出可解析");
        // 内容形态是「单根键 = 这份配置的名字」，下发的就是整份文档，不剥根键
        assert_eq!(
            parsed[base_key.as_str()]["database_url"],
            "postgres://app:hunter2@db/app",
            "下发的产出不符预期，实际内容: {yaml}"
        );
        assert_eq!(parsed[base_key.as_str()]["port"], 5432, "实际内容: {yaml}");

        // 2) 不存在的 key
        let missing = get(format!("nope-{pid}"), token.clone(), ns.id.clone())
            .await
            .expect("Get 失败");
        assert_eq!(missing.kind, ConfigKind::Unspecified as i32);
        assert_eq!(missing.version, 0);

        // 3) 组合：两个成员按顺序挂到各自 key 名下
        let member_a = format!("a-{pid}");
        let member_b = format!("b-{pid}");
        let _cfg_a = config::create(
            &db,
            &crate::testdb::meta(),
            &ns.id,
            &crate::testdb::doc(&member_a, "host: localhost\n"),
            None,
            None,
        )
        .await
        .expect("建成员 A");
        let _cfg_b = config::create(
            &db,
            &crate::testdb::meta(),
            &ns.id,
            &crate::testdb::doc(&member_b, "ttl: 30\n"),
            None,
            None,
        )
        .await
        .expect("建成员 B");
        let combined_key = format!("cmb-{pid}");
        let version = xdsd_store::next_version(&db, &ns.id, xdsd_store::now_us())
            .await
            .expect("分配版本失败");
        let record = combined::create(
            &db,
            &crate::testdb::meta(),
            &ns.id,
            &combined_key,
            &[member_a.as_str(), member_b.as_str()],
            version,
        )
        .await
        .expect("建组合失败");

        let response = get(combined_key.clone(), token.clone(), ns.id.clone())
            .await
            .expect("Get 失败");
        assert_eq!(response.kind, ConfigKind::Combined as i32);
        assert_eq!(response.version, version, "组合版本 = 关系变更时的空间版本");
        let yaml = String::from_utf8(response.payload).expect("payload 是 UTF-8");
        let parsed = xdsd_core::yaml::parse_loose(&yaml).expect("产出可解析");
        assert_eq!(parsed[member_a.as_str()]["host"], "localhost");
        assert_eq!(parsed[member_b.as_str()]["ttl"], 30);

        // 4) 禁用的组合对使用侧等同于不存在
        let version = xdsd_store::next_version(&db, &ns.id, xdsd_store::now_us())
            .await
            .expect("分配版本失败");
        combined::set_disabled(&db, &crate::testdb::meta(), &record.id, true, version)
            .await
            .expect("禁用失败");
        let response = get(combined_key.clone(), token.clone(), ns.id.clone())
            .await
            .expect("Get 失败");
        assert_eq!(response.kind, ConfigKind::Unspecified as i32);

        // 5) 未来的生效时刻：对使用侧隐身
        let scheduled_key = format!("scheduled-{pid}");
        config::create(
            &db,
            &crate::testdb::meta(),
            &ns.id,
            &crate::testdb::doc(&scheduled_key, "timeout_ms: 1\n"),
            Some("2099-01-01T00:00:00.000000Z"),
            None,
        )
        .await
        .expect("建定时生效配置失败");
        let response = get(scheduled_key.clone(), token.clone(), ns.id.clone())
            .await
            .expect("Get 失败");
        assert_eq!(
            response.kind,
            ConfigKind::Unspecified as i32,
            "未到生效时刻不该下发"
        );

        // 6) 没有凭证 / 跨空间凭证
        let err = client
            .clone()
            .get(ConfigRequest {
                namespace_id: ns.id.clone(),
                key: base_key.clone(),
                since_version: 0,
            })
            .await
            .expect_err("无凭证必须拒绝");
        assert_eq!(err.code(), tonic::Code::Unauthenticated);

        let other = namespace::create(
            &db,
            &crate::testdb::meta(),
            &format!("t-cfg-other-{pid}"),
            None,
            None,
            None,
        )
        .await
        .expect("建另一空间");
        let other_token = crate::testdb::data_plane_token(&db, &other.id).await;
        let err = get(base_key.clone(), other_token, ns.id.clone())
            .await
            .expect_err("跨空间必须拒绝");
        assert_eq!(err.code(), tonic::Code::PermissionDenied);

        // 7) 空 namespace = 凭证绑定的空间
        let response = get(base_key.clone(), token.clone(), String::new())
            .await
            .expect("空 namespace 应按凭证归属");
        assert_eq!(response.kind, ConfigKind::Config as i32);

        // 清理：删空间会级联带走配置、密文与凭证
        server.abort();
        namespace::delete(&db, &crate::testdb::meta(), &other.id)
            .await
            .ok();
        namespace::delete(&db, &crate::testdb::meta(), &ns.id)
            .await
            .ok();
    }

    /// 订阅：首帧给当前值，之后推变更；密钥变化也算变更；删除推空内容；
    /// `since_version` 与当前版本相同时跳过首帧。
    ///
    /// 写操作在这里直接调存储层，所以事件要手工发一次——发布是控制面 handler
    /// 的职责（`Ctx::notify_config_changed`），存储层不认识 Redis。
    #[tokio::test]
    async fn watch_streams_changes_and_resumes() {
        let db = crate::testdb::db().await;
        let pid = std::process::id();
        let ns = namespace::create(
            &db,
            &crate::testdb::meta(),
            &format!("t-watch-{pid}"),
            None,
            None,
            None,
        )
        .await
        .expect("建空间失败");
        let redis_url = std::env::var(crate::REDIS_URL_KEY).expect("测试需要 REDIS_URL");
        let publisher = xdsd_store::redis::config_events::Publisher::connect(&redis_url)
            .await
            .expect("连接 Redis 失败");
        let (addr, server) = crate::testdb::grpc_face(db.clone(), true).await;
        let token = crate::testdb::data_plane_token(&db, &ns.id).await;
        let client = ConfigClient::connect(format!("http://{addr}"))
            .await
            .expect("连接 gRPC 失败");
        let key = format!("w-{pid}");

        // 建一份引用密文的配置
        let secret_key = format!("token-{pid}");
        secret::create(&db, &crate::testdb::meta(), &ns.id, &secret_key, "v1")
            .await
            .expect("建密文失败");
        let record = config::create(
            &db,
            &crate::testdb::meta(),
            &ns.id,
            &crate::testdb::doc(
                &key,
                &format!("password: ${{{{ secrets.{secret_key} }}}}\n"),
            ),
            None,
            None,
        )
        .await
        .expect("建配置失败");

        // 订阅（since_version = 0）：首帧就是当前值
        let mut stream = client
            .clone()
            .watch(crate::testdb::with_token(
                ConfigRequest {
                    namespace_id: ns.id.clone(),
                    key: key.clone(),
                    since_version: 0,
                },
                &token,
            ))
            .await
            .expect("订阅失败")
            .into_inner();
        let first = next(&mut stream).await;
        assert_eq!(first.kind, ConfigKind::Config as i32);
        assert!(first.valid, "{}", first.error);
        let yaml = String::from_utf8(first.payload.clone()).expect("UTF-8");
        assert_eq!(
            xdsd_core::yaml::parse_loose(&yaml).expect("可解析")[key.as_str()]["password"],
            "v1",
            "内容是整份文档（根键 = 配置名），不剥根键"
        );

        // 改内容 → 推新版本
        config::update(
            &db,
            &crate::testdb::meta(),
            &record.id,
            record.rev,
            &crate::testdb::doc(&key, "password: plain\n"),
        )
        .await
        .expect("更新失败");
        publisher.publish(&ns.id).await.expect("发布事件失败");
        let second = next(&mut stream).await;
        assert!(
            second.version > first.version,
            "版本必须前进：{} -> {}",
            first.version,
            second.version
        );
        let yaml = String::from_utf8(second.payload.clone()).expect("UTF-8");
        assert_eq!(
            xdsd_core::yaml::parse_loose(&yaml).expect("可解析")[key.as_str()]["password"],
            "plain",
            "实际内容: {yaml}"
        );

        // 改回引用密文，再改密文的值：解析结果变了也算变更
        let current = config::find(&db, &ns.id, &key)
            .await
            .expect("读配置失败")
            .expect("配置应存在");
        config::update(
            &db,
            &crate::testdb::meta(),
            &current.id,
            current.rev,
            &crate::testdb::doc(
                &key,
                &format!("password: ${{{{ secrets.{secret_key} }}}}\n"),
            ),
        )
        .await
        .expect("更新失败");
        publisher.publish(&ns.id).await.expect("发布事件失败");
        let _ = next(&mut stream).await;

        let secret_record = secret::find(&db, &ns.id, &secret_key)
            .await
            .expect("读密文失败")
            .expect("密文应存在");
        secret::update(
            &db,
            &crate::testdb::meta(),
            &secret_record.id,
            secret_record.rev,
            &secret_key,
            Some("v2"),
        )
        .await
        .expect("改密文失败");
        publisher.publish(&ns.id).await.expect("发布事件失败");
        let after_secret = next(&mut stream).await;
        let yaml = String::from_utf8(after_secret.payload.clone()).expect("UTF-8");
        assert_eq!(
            xdsd_core::yaml::parse_loose(&yaml).expect("可解析")[key.as_str()]["password"],
            "v2",
            "密文变化要触发重推，实际内容: {yaml}"
        );

        // 删除 → 推「内容为空」
        config::delete(&db, &crate::testdb::meta(), &current.id)
            .await
            .expect("删除失败");
        publisher.publish(&ns.id).await.expect("发布事件失败");
        let gone = next(&mut stream).await;
        assert_eq!(gone.kind, ConfigKind::Unspecified as i32);
        assert_eq!(gone.version, 0);
        assert!(gone.payload.is_empty(), "删除应推空内容");

        // since_version = 当前版本：首帧跳过，等下一次变更
        let other_key = format!("w2-{pid}");
        let other = config::create(
            &db,
            &crate::testdb::meta(),
            &ns.id,
            &crate::testdb::doc(&other_key, "flag: on\n"),
            None,
            None,
        )
        .await
        .expect("建配置失败");
        let version = config::current_version(&db, &other.id)
            .await
            .expect("读版本失败")
            .expect("应有版本");
        let mut resumed = client
            .clone()
            .watch(crate::testdb::with_token(
                ConfigRequest {
                    namespace_id: ns.id.clone(),
                    key: other_key.clone(),
                    since_version: version,
                },
                &token,
            ))
            .await
            .expect("订阅失败")
            .into_inner();
        assert!(
            tokio::time::timeout(std::time::Duration::from_millis(300), resumed.message())
                .await
                .is_err(),
            "版本一致时不该发首帧"
        );
        config::update(
            &db,
            &crate::testdb::meta(),
            &other.id,
            other.rev,
            &crate::testdb::doc(&other_key, "flag: off\n"),
        )
        .await
        .expect("更新失败");
        publisher.publish(&ns.id).await.expect("发布事件失败");
        let changed = next(&mut resumed).await;
        assert!(
            changed.version > version,
            "续传后应收到新版本：{version} -> {}",
            changed.version
        );

        drop(stream);
        drop(resumed);
        server.abort();
        namespace::delete(&db, &crate::testdb::meta(), &ns.id)
            .await
            .ok();
    }

    /// 空间进入 `deleting`：令牌还没被清掉，但使用侧不该再拿到内容，
    /// 也不该被告知控制面正在删它。
    #[tokio::test]
    async fn deleting_space_looks_absent_to_token_callers() {
        let db = crate::testdb::db().await;
        let pid = std::process::id();
        let ns = namespace::create(
            &db,
            &crate::testdb::meta(),
            &format!("t-cfg-del-{pid}"),
            None,
            None,
            None,
        )
        .await
        .expect("建空间失败");
        let (addr, server) = crate::testdb::grpc_face(db.clone(), true).await;
        let token = crate::testdb::data_plane_token(&db, &ns.id).await;
        let client = ConfigClient::connect(format!("http://{addr}"))
            .await
            .expect("连接 gRPC 失败");
        let key = format!("d-{pid}");
        config::create(
            &db,
            &crate::testdb::meta(),
            &ns.id,
            &crate::testdb::doc(&key, "a: 1\n"),
            None,
            None,
        )
        .await
        .expect("建配置失败");

        // 正常：拿得到
        let request = || ConfigRequest {
            namespace_id: String::new(),
            key: key.clone(),
            since_version: 0,
        };
        client
            .clone()
            .get(crate::testdb::with_token(request(), &token))
            .await
            .expect("删除前应能取到配置");

        // 进入 deleting：同一个令牌、同一次请求，回答变成「空间不存在」
        namespace::set_status(&db, &ns.id, xdsd_core::namespace::Status::Deleting)
            .await
            .expect("置 deleting 失败");
        let err = client
            .clone()
            .get(crate::testdb::with_token(request(), &token))
            .await
            .expect_err("deleting 中不该再下发配置");
        assert_eq!(err.code(), tonic::Code::NotFound);
        assert_eq!(err.message(), "namespace: 空间不存在");
        assert!(
            !err.message().contains("删除") && !err.message().contains("下线"),
            "不该透露控制面状态: {}",
            err.message()
        );

        // 建流同样拒绝
        let err = client
            .clone()
            .watch(crate::testdb::with_token(request(), &token))
            .await
            .expect_err("deleting 中不该建立订阅");
        assert_eq!(err.code(), tonic::Code::NotFound);

        server.abort();
        namespace::delete(&db, &crate::testdb::meta(), &ns.id)
            .await
            .ok();
    }

    /// 取订阅流的下一条消息，超时即失败。
    async fn next(stream: &mut tonic::Streaming<ConfigResponse>) -> ConfigResponse {
        tokio::time::timeout(std::time::Duration::from_secs(5), stream.message())
            .await
            .expect("等待推送超时")
            .expect("订阅流出错")
            .expect("订阅流已结束")
    }
}
