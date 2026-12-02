//! 快照刷新：定时兜底 + 事件驱动。
//!
//! 事件只负责「尽快」：事件到达立刻刷新对应空间；定时扫描负责两件事件做不到的事
//! ——实例 TTL 自然过期（Redis 不会为过期发事件）和空间清单变化。

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{Mutex, mpsc};
use tokio::task::JoinHandle;
use tracing::{debug, info, warn};

use xdsd_core::ads::SnapshotProvider;
use xdsd_core::namespace::Status;
use xdsd_core::resources::ResourceSet;
use xdsd_store::Db;
use xdsd_store::namespace;
use xdsd_store::redis::events::EventStream;
use xdsd_store::redis::holder::{Outcome, SnapshotHolder};
use xdsd_store::redis::registry::{Error as RegistryError, Registry};

use super::Hub;
use super::Signals;
use super::gate::{PauseState, PushGate};
use crate::metrics::Metrics;

/// 实例数较上一版下降超过该比例即拒绝（默认口径）。
const MAX_DROP_RATIO: f64 = 0.5;
const MAX_CONSECUTIVE_REJECTS: u32 = 3;
/// 事件通道容量。满了只会丢掉「要刷新」的信号，下一轮扫描仍会收敛。
const EVENT_CHANNEL: usize = 64;
/// 事件读连接断开后的重连间隔。
const WATCH_RETRY: Duration = Duration::from_secs(1);

/// 快照刷新器：空间清单、每空间的骤降保护状态、每空间的事件监听都在这里。
///
/// 持有**独立的 Redis 连接**：快照拉取（最长数百毫秒）不能和注册 / 心跳抢
/// 同一条 multiplexed 连接，否则每次刷新都会卡住注册路径。
pub struct Refresher {
    db: Db,
    /// 快照拉取的独立连接（与注册 / 心跳的连接分开，见结构体注释）。
    redis: Registry,
    /// 事件监听建连用的连接串（每空间一条专属连接）。
    redis_url: String,
    hub: Arc<Hub>,
    /// 推送闸门：每秒随空间清单一起重读库里的开关状态
    gate: Arc<PushGate>,
    metrics: Arc<Metrics>,
    holders: HashMap<String, SnapshotHolder>,
    watchers: HashMap<String, JoinHandle<()>>,
    /// 各空间最近一次成功应用的实例数，用于汇总 `xdsd_instances`。
    counts: HashMap<String, usize>,
    /// 各空间「服务名 → 合并后的策略」的指纹。策略变了即便实例没变，
    /// 也必须重建资源集，否则代理永远看不到新策略。
    policy_prints: HashMap<String, u64>,
    /// 策略读取失败后的单空间重试期限，避免刷新事件风暴时派生大量重试任务。
    policy_retries: HashMap<String, Instant>,
    /// 各空间当前版本（微秒时间戳）。内容变了才升版，没变就沿用——
    /// 版本是「什么时候变的」，不是「内容是什么」。
    versions: HashMap<String, i64>,
    /// 各空间「资源集是按哪个版本构建的」。与库里的版本一致且实例集没变时，
    /// 定时兜底那一轮可以直接返回，不必再读策略。
    built_versions: HashMap<String, i64>,
    /// 进程内信号源：实例到期闹钟 + 管理面变更。**没有周期性查询**，
    /// 只在「有人登记了实例」「有人改了库」「实例到点」这三种时刻醒来。
    signals: Arc<Signals>,
    events: mpsc::Sender<String>,
    events_rx: Option<mpsc::Receiver<String>>,
    /// 可用性记账：把实例数的确认变化写成天表里的秒数。
    ///
    /// 用 `Arc<Mutex<_>>` 而不是内联字段：日切要每天跑一次，那是独立任务，
    /// 得能拿到同一个记账器。
    recorder: Arc<Mutex<super::Recorder>>,
}

impl Refresher {
    pub async fn new(
        db: Db,
        redis_url: String,
        hub: Arc<Hub>,
        gate: Arc<PushGate>,
        metrics: Arc<Metrics>,
        signals: Arc<Signals>,
    ) -> Result<Self, RegistryError> {
        let redis = Registry::connect(&redis_url).await?;
        let (events, events_rx) = mpsc::channel(EVENT_CHANNEL);
        let recorder = Arc::new(Mutex::new(super::Recorder::new(db.clone())));
        Ok(Self {
            db,
            redis,
            redis_url,
            hub,
            gate,
            metrics,
            holders: HashMap::new(),
            watchers: HashMap::new(),
            counts: HashMap::new(),
            policy_prints: HashMap::new(),
            policy_retries: HashMap::new(),
            versions: HashMap::new(),
            built_versions: HashMap::new(),
            signals,
            events,
            events_rx: Some(events_rx),
            recorder,
        })
    }

    /// 记账器的共享句柄。日切任务持有它，与刷新循环共用同一份状态。
    pub fn recorder(&self) -> Arc<Mutex<super::Recorder>> {
        Arc::clone(&self.recorder)
    }

    /// 每个服务当前的可用性档位。
    ///
    /// **读不到健康结果时按健康算**：健康结果的 TTL 只有 30 秒，控制面刚启动或探测器
    /// 刚重启时会有一小段空白。把空白记成「不健康」，等于每次重启都往账本里塞一段假故障。
    async fn phases(
        &mut self,
        namespace_id: &str,
        live: &BTreeMap<String, Vec<crate::xds::availability::LiveInstance>>,
    ) -> Vec<crate::xds::availability::LiveInstance> {
        let mut out = Vec::new();
        for (service, instances) in live {
            // 只有「有可探地址」的实例才去读结论；其余按健康算
            let probed: Vec<String> = instances
                .iter()
                .filter(|item| !item.healthy)
                .map(|item| item.instance_key.clone())
                .collect();
            let health = xdsd_store::redis::health::read_many(
                self.redis.connection(),
                namespace_id,
                service,
                &probed,
            )
            .await
            .unwrap_or_default();

            for item in instances {
                let mut item = item.clone();
                // `Some(false)` 是唯一能证明「坏了」的信号；其余都按健康算
                if item.healthy || !matches!(health.get(&item.instance_key), Some(false)) {
                    item.healthy = true;
                } else {
                    item.healthy = false;
                }
                out.push(item);
            }
        }
        out
    }

    /// 启动阶段的首次全量刷新。返回本次刷新的空间数。
    pub async fn prime(&mut self) -> Result<usize, String> {
        let namespaces = self
            .reconcile()
            .await
            .map_err(|err| format!("读取空间清单失败：{err}"))?;
        for (namespace_id, version) in &namespaces {
            let outcome = self.refresh(namespace_id, Some(*version)).await;
            if self.hub.resources(namespace_id).is_none() {
                return Err(format!(
                    "空间 {namespace_id} 的首份资源快照未建立：{outcome:?}"
                ));
            }
        }
        Ok(namespaces.len())
    }

    /// 刷新单个空间并写入 [`Hub`]。返回本次刷新结果。
    ///
    /// `db_version` 是空间清单里读到的当前版本（事件驱动路径给 `None`，因为那条路
    /// 只知道「空间变了」）。**稳态下这里必须能一路短路到返回**：定时兜底每隔几秒
    /// 把所有空间过一遍，如果每轮都去读策略、重建资源集，纯属拿 CPU 换不变的结果。
    pub async fn refresh(&mut self, namespace_id: &str, db_version: Option<i64>) -> Outcome {
        // 计时用 Drop 守卫：这个函数有多处早退，手写 stop 迟早漏一个
        let _timing = SnapshotTiming {
            metrics: self.metrics.clone(),
            started: std::time::Instant::now(),
        };
        if !self.holders.contains_key(namespace_id) {
            self.holders.insert(
                namespace_id.to_string(),
                SnapshotHolder::new(MAX_DROP_RATIO, MAX_CONSECUTIVE_REJECTS),
            );
        }

        let (outcome, built, retained, live) = {
            let holder = self
                .holders
                .get_mut(namespace_id)
                .expect("刷新前已确保存在");
            let outcome = holder.refresh(&mut self.redis, namespace_id).await;
            // 实例集没变 + 库里的版本也没动（策略/配置不可能变）→ 什么都不用做
            if matches!(outcome, Outcome::Unchanged { .. })
                && db_version.is_some_and(|version| {
                    self.built_versions.get(namespace_id).copied() == Some(version)
                })
            {
                return outcome;
            }
            // 快照有变化才重建资源集：`Unchanged` 由持有者直接短路，
            // 定时兜底每秒都跑，内容没变还去 protobuf 编码是纯浪费。
            // 策略也要参与「变了没」的判定：实例没动、只改了策略时，
            // `holder` 会报 `Unchanged`，不额外比一次就永远不会重建
            // 灰度冻结状态先读：它要参与「变了没」的指纹——冻结/解除本身不改进策略内容，
            // 不进指纹就永远不会重建资源集，冻结就成了一纸空文。
            //
            // 读失败按「未冻结」处理（fail open）：一次库抖动不该悄悄把灰度停掉，
            // 真正的止损判定在回执侧，那里才是该报警的地方。
            let gray_frozen = match xdsd_store::namespace::gray_frozen(&self.db, namespace_id).await
            {
                Ok(frozen) => frozen,
                Err(err) => {
                    tracing::warn!(
                        namespace = %namespace_id,
                        error = %err,
                        "读灰度冻结状态失败，本次按未冻结处理"
                    );
                    false
                }
            };

            let (policies, policy_changed) =
                match xdsd_store::policy::resolved_namespace(&self.db, namespace_id).await {
                    Ok(mut policies) => {
                        self.policy_retries.remove(namespace_id);
                        if gray_frozen {
                            // 剔除后翻译出的资源与「没配 gray」逐字节一致（等价 weight = 0）
                            for policy in policies.values_mut() {
                                policy.gray = None;
                            }
                        }
                        let policy_print = print_policies(&policies) ^ u64::from(gray_frozen);
                        let changed = self.policy_prints.get(namespace_id) != Some(&policy_print);
                        self.policy_prints
                            .insert(namespace_id.to_string(), policy_print);
                        (Some(policies), changed)
                    }
                    Err(err) => {
                        tracing::warn!(
                            error = %err,
                            namespace = %namespace_id,
                            "读策略失败，保留上一版资源并稍后重试"
                        );
                        self.policy_retries
                            .insert(namespace_id.to_string(), Instant::now() + WATCH_RETRY);
                        (None, false)
                    }
                };

            let built = match (&policies, &outcome) {
                (Some(policies), Outcome::Applied { .. } | Outcome::DegradedAccepted { .. }) => {
                    holder
                        .snapshot()
                        .map(|snapshot| ResourceSet::build_with_policies(snapshot, &policies))
                }
                (Some(policies), Outcome::Unchanged { .. }) if policy_changed => holder
                    .snapshot()
                    .map(|snapshot| ResourceSet::build_with_policies(snapshot, &policies)),
                _ => None,
            };
            let retained = holder.snapshot().map(|snapshot| snapshot.instance_count());
            // 可用性记账的输入：服务 → 存活实例。只在实例集真的变了的时候取，
            // `Unchanged` 走的是上面的短路，不会到这里。
            //
            // `service_id` 来自快照（Redis 的服务 hash），拿不到就留空——记账会跳过
            // 那些条目，总比记到一个错误的服务名下好。
            let live = match &outcome {
                Outcome::Applied { .. } | Outcome::DegradedAccepted { .. } => {
                    holder.snapshot().map(|snapshot| {
                        snapshot
                            .services
                            .iter()
                            .map(|(name, instances)| {
                                let service_id =
                                    snapshot.service_ids.get(name).cloned().unwrap_or_default();
                                let briefs = instances
                                    .iter()
                                    .map(|item| crate::xds::availability::LiveInstance {
                                        service_id: service_id.clone(),
                                        runtime_id: item.runtime_id.clone(),
                                        instance_key: item.instance_key.clone(),
                                        // 先按「有可探地址」占位，健康结果在 phases 里读
                                        healthy: item
                                            .health_check_url
                                            .as_deref()
                                            .is_none_or(|url| url.trim().is_empty()),
                                    })
                                    .collect();
                                (name.clone(), briefs)
                            })
                            .collect::<BTreeMap<_, _>>()
                    })
                }
                Outcome::Unchanged { .. }
                | Outcome::Rejected { .. }
                | Outcome::ReadFailed { .. } => None,
            };
            (outcome, built, retained, live)
        };

        self.record(namespace_id, &outcome);

        // 状态确认变化才写库，稳态零写入
        if let Some(live) = live {
            let phases = self.phases(namespace_id, &live).await;
            self.recorder
                .lock()
                .await
                .observe(namespace_id, &phases)
                .await;
        }

        if let Some((mut resources, report)) = built {
            let previous = self.hub.resources(namespace_id);

            // 指纹变了但下发字节没变（例如只改了不下发的字段）：沿用旧版本，
            // 不写库、不广播——版本必须只在「客户端看到的资源真的变了」时才前进。
            // 记下「资源集是按哪个版本构建的」：与库里的版本一致时，下一轮 tick 直接短路
            let built_version = self.versions.get(namespace_id).copied().or(db_version);
            if let Some(version) = built_version {
                self.built_versions
                    .insert(namespace_id.to_string(), version);
            }

            if previous
                .as_ref()
                .is_some_and(|old| resources.same_content(old))
            {
                debug!(namespace = %namespace_id, "快照变了但资源未变，沿用当前版本");
            } else if let Some(version) = self
                .allocate_version(namespace_id, previous.is_some())
                .await
            {
                resources.stamp(&version.to_string(), previous.as_deref());
                let changed = self.hub.store(namespace_id, Arc::new(resources));
                debug!(
                    namespace = %namespace_id,
                    version,
                    changed,
                    invalid_endpoints = report.invalid_endpoints,
                    duplicate_endpoints = report.duplicate_endpoints,
                    tag_variants_truncated = report.tag_variants_truncated,
                    name_collisions = report.name_collisions,
                    "资源集已更新"
                );
            } else {
                warn!(namespace = %namespace_id, "版本分配失败，保留上一版资源");
            }
        }

        if let Some(instances) = retained {
            self.counts.insert(namespace_id.to_string(), instances);
            self.publish_instance_count();
        }

        outcome
    }

    /// 给空间分配版本：内容变了才升，首次建立（库里还没有版本）也升一次。
    ///
    /// 进程重启后 `Hub` 是空的，此时不能升版——否则每次重启都给所有代理推一遍
    /// 同样的内容。所以「没有上一版」时直接用库里现存的版本。
    async fn allocate_version(&mut self, namespace_id: &str, had_previous: bool) -> Option<i64> {
        let known = self.versions.get(namespace_id).copied().unwrap_or_default();

        // 重启后 Hub 为空但库里已有版本：直接用现值，别让每次重启都推一遍同样的内容
        if !had_previous && known > 0 {
            return Some(known);
        }

        let now_us = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_micros() as i64)
            .unwrap_or_default();
        match xdsd_store::next_version(&self.db, namespace_id, now_us).await {
            Ok(version) => {
                self.versions.insert(namespace_id.to_string(), version);
                debug!(namespace = %namespace_id, version, "分配新版本");
                Some(version)
            }
            Err(err) => {
                warn!(namespace = %namespace_id, error = %err, "版本分配失败，保留上一版资源");
                None
            }
        }
    }

    /// 刷新循环：事件驱动 + 到期闹钟，直到进程停掉。
    pub async fn run(mut self, fallback: Option<Duration>) {
        let Some(mut events_rx) = self.events_rx.take() else {
            warn!("刷新循环重复启动，忽略");
            return;
        };

        let mut dirty: BTreeSet<String> = BTreeSet::new();
        loop {
            // 醒来方式：实例到点 / 管理面变更 / 注册事件 / 策略读取重试。
            // 兜底（`fallback`）是可选的：只在「有人绕过 API 直接改库」时才需要，
            // 设为 None 就彻底没有周期性查询。
            let deadlines = self.signals.deadlines.clone();
            let admin = self.signals.admin.clone();
            let mut wake_at = deadlines.next();
            if let Some(retry_at) = self.policy_retries.values().copied().min() {
                wake_at = Some(wake_at.map_or(retry_at, |at| at.min(retry_at)));
            }
            if let Some(every) = fallback {
                let fallback_at = Instant::now() + every;
                wake_at = Some(wake_at.map_or(fallback_at, |at| at.min(fallback_at)));
            }

            tokio::select! {
                _ = sleep_until_opt(wake_at) => {
                    let now = Instant::now();
                    let due = deadlines.take_due(now);
                    let policy_due: Vec<String> = self.policy_retries.iter()
                        .filter(|(_, at)| **at <= now)
                        .map(|(namespace_id, _)| namespace_id.clone())
                        .collect();
                    for namespace_id in &policy_due {
                        self.policy_retries.remove(namespace_id);
                    }
                    if due.is_empty() && policy_due.is_empty() {
                        // 兜底到点（或只剩陈旧条目）：全量核对一次
                        self.reconcile_and_refresh().await;
                    } else {
                        // 到期或重试的空间都走完整路径重读 Redis 与策略。
                        let due: BTreeSet<String> = due.into_iter().chain(policy_due).collect();
                        for namespace_id in due {
                            if self.watchers.contains_key(&namespace_id) {
                                self.refresh(&namespace_id, None).await;
                            }
                        }
                    }
                }
                _ = admin.notified() => {
                    // 建空间 / 删空间 / 改闸门：立即核对，别等到下一次事件
                    self.reconcile_and_refresh().await;
                }
                event = events_rx.recv() => {
                    let Some(namespace_id) = event else {
                        return; // 监听器全部消失 = 停机
                    };
                    dirty.insert(namespace_id);
                    // 把同一批涌进来的事件合成一次刷新：注册风暴时不能一事件一刷新
                    while let Ok(more) = events_rx.try_recv() {
                        dirty.insert(more);
                    }
                    for namespace_id in std::mem::take(&mut dirty) {
                        if self.watchers.contains_key(&namespace_id) {
                            // 事件只说「空间变了」，不知道版本：保守地走完整路径
                            self.refresh(&namespace_id, None).await;
                        }
                    }
                }
            }
        }
    }

    /// 重新对账一次空间清单，并刷新所有存活空间。
    async fn reconcile_and_refresh(&mut self) {
        let namespaces = match self.reconcile().await {
            Ok(namespaces) => namespaces,
            Err(err) => {
                warn!(error = %err, "空间清单对账失败，沿用上一次的资源集");
                return;
            }
        };
        for (namespace_id, version) in namespaces {
            self.refresh(&namespace_id, Some(version)).await;
        }
    }

    async fn reconcile(&mut self) -> Result<Vec<(String, i64)>, xdsd_store::namespace::Error> {
        // 空间清单读不到时不能把「未知」误当成「空」并清除现有资源。
        let namespaces = namespace::list(&self.db).await?;

        // 闸门状态与空间清单一起刷新：直接改库也能一秒内生效
        let global_paused =
            match xdsd_store::settings::get_bool(&self.db, xdsd_store::settings::PUSH_PAUSED_KEY)
                .await
            {
                Ok(value) => value.unwrap_or(false),
                Err(err) => {
                    // 读失败不能当「没暂停」：那会在故障时把变更推出去
                    warn!(error = %err, "全局暂停开关读取失败，按已暂停处理");
                    true
                }
            };
        let paused: BTreeSet<String> = namespaces
            .iter()
            .filter(|namespace| namespace.push_paused)
            .map(|namespace| namespace.id.clone())
            .collect();
        if self.gate.replace(PauseState {
            global: global_paused,
            namespaces: paused,
        }) {
            info!(global = global_paused, "推送闸门状态已更新");
        }
        self.metrics
            .push_paused
            .set(i64::from(self.gate.anything_paused()));

        let mut live: Vec<(String, i64)> = Vec::new();
        let mut live_ids = BTreeSet::new();
        for namespace in &namespaces {
            if namespace.status == Status::Deleting {
                continue; // 删除中：数据正在清理，不再提供资源
            }
            live.push((namespace.id.clone(), namespace.version));
            live_ids.insert(namespace.id.clone());
            // 库里是版本的唯一真相：重启、外部改动都以它为准
            self.versions
                .insert(namespace.id.clone(), namespace.version);
            if !self.watchers.contains_key(&namespace.id) {
                let handle = tokio::spawn(watch_events(
                    self.redis_url.clone(),
                    namespace.id.clone(),
                    self.events.clone(),
                ));
                self.watchers.insert(namespace.id.clone(), handle);
                info!(namespace = %namespace.id, "开始监听注册变更");
            }
        }

        let gone: Vec<String> = self
            .watchers
            .keys()
            .filter(|id| !live_ids.contains(*id))
            .cloned()
            .collect();
        for namespace_id in &gone {
            if let Some(handle) = self.watchers.remove(namespace_id) {
                handle.abort();
            }
            self.holders.remove(namespace_id);
            self.counts.remove(namespace_id);
            self.versions.remove(namespace_id);
            self.policy_retries.remove(namespace_id);
            // 记账状态跟着走：空间都没了，不能留着永远等不到结账的条目
            self.recorder.lock().await.forget(namespace_id);
            if self.hub.remove(namespace_id) {
                info!(namespace = %namespace_id, "空间已移除，撤销其资源集");
            }
        }
        if !gone.is_empty() {
            self.publish_instance_count();
        }

        Ok(live)
    }

    fn record(&self, namespace_id: &str, outcome: &Outcome) {
        // 耗时由 `SnapshotTiming` 的 Drop 收口，这里只记结果分类
        match outcome {
            Outcome::Applied { .. } => {
                self.metrics.snapshot_refreshed.inc();
            }
            Outcome::DegradedAccepted {
                after_rejects,
                instances,
            } => {
                self.metrics.snapshot_forced.inc();
                warn!(
                    namespace = %namespace_id,
                    after_rejects,
                    instances,
                    "连续骤降后强制应用新快照：数据源持续这么说时，冻结比跟随更危险"
                );
            }
            Outcome::Rejected {
                drop_ratio,
                retained,
                attempted,
            } => {
                self.metrics.snapshot_rejected.inc();
                warn!(
                    namespace = %namespace_id,
                    drop_ratio,
                    retained,
                    attempted,
                    "实例数骤降，拒绝应用新快照并保留上一版"
                );
            }
            Outcome::ReadFailed { error } => {
                self.metrics.snapshot_read_failed.inc();
                warn!(namespace = %namespace_id, %error, "注册层读取失败，沿用上一版快照");
            }
            // 内容没变：不算一次刷新，也不该动任何计数
            Outcome::Unchanged { .. } => {}
        }
    }

    fn publish_instance_count(&self) {
        let total: usize = self.counts.values().sum();
        self.metrics.instances.set(total as i64);
    }
}

/// 事件监听：只把「该空间有变更」塞进通道，断开就重连。
/// 等到某个时刻；没有时刻（没有实例在册）就永远等下去，靠信号唤醒。
async fn sleep_until_opt(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at.into()).await,
        None => std::future::pending::<()>().await,
    }
}

async fn watch_events(redis_url: String, namespace_id: String, events: mpsc::Sender<String>) {
    loop {
        match EventStream::open(&redis_url, &namespace_id).await {
            Ok(mut stream) => loop {
                match stream.wait().await {
                    Ok(true) => {
                        // 通道满了说明刷新已经在排队，丢掉这条信号不影响正确性
                        let _ = events.try_send(namespace_id.clone());
                    }
                    Ok(false) => {}
                    Err(err) => {
                        warn!(namespace = %namespace_id, %err, "事件流读取失败，稍后重连");
                        break;
                    }
                }
            },
            Err(err) => {
                warn!(namespace = %namespace_id, %err, "事件流连接失败，稍后重试");
            }
        }
        tokio::time::sleep(WATCH_RETRY).await;
    }
}

/// 策略集合的指纹：只要有任何一份策略的内容或命中集合变了，指纹就变。
///
/// 用 `DefaultHasher` 而不是引依赖：这里只做「一样不一样」的判断，
/// 不落库、不对外暴露，够用。
fn print_policies(policies: &std::collections::BTreeMap<String, xdsd_core::policy::Policy>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    for (service, policy) in policies {
        service.hash(&mut hasher);
        // 归一化 JSON 的文本形式稳定，适合当指纹
        xdsd_core::policy::to_json_value(policy)
            .to_string()
            .hash(&mut hasher);
    }
    hasher.finish()
}

/// 一轮刷新的计时守卫：进入 `refresh` 时创建，任何路径返回都会在 Drop 里记一次。
///
/// 用守卫而不是「函数末尾记一次」：`refresh` 有多处早退（Unchanged / 被拒 / 出错），
/// 手写 stop 迟早漏掉一条路径，而漏掉的那条往往正是最慢的那条。
struct SnapshotTiming {
    metrics: std::sync::Arc<crate::metrics::Metrics>,
    started: std::time::Instant,
}

impl Drop for SnapshotTiming {
    fn drop(&mut self) {
        self.metrics
            .observe_snapshot_duration(self.started.elapsed().as_secs_f64());
    }
}
