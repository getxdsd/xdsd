//! Webhook 通知：入队、限流、后台投递。
//!
//! 三段分工：
//! - **触发方**（管理写接口、可用性记账、删除作业、登录限速）只调
//!   [`Notifier::notify`] 一族：查订阅者（空间级 + 全局）→ 硬限流 →
//!   入 outbox。全程「尽力而为」，任何失败只记日志——管理写路径不能
//!   因为通知对端慢而变慢。入队成功后通过 Redis Stream 唤醒所有进程中的投递 worker。
//! - **冷却窗口**在 outbox 层（见 `xdsd_store::webhook::enqueue_one`）：
//!   窗口长度取自各 hook 的定义 YAML（`cooldown_secs`），窗口内重复事件
//!   不新建投递，`occurrences` 累加。
//! - **硬限流**（每 hook 60 条/分钟）在这里，入队**前**判断：队列里堆满
//!   注定被丢的记录没有意义。状态放进程内存，单实例重启丢失可接受。
//!
//! 投递传输用**系统 curl**（不经 shell，参数逐个进数组）：每 hook 独立的
//! 「跟随重定向 + 次数限制」是 curl 的现成参数；页面「复制命令」导出的
//! 与服务端执行的是同一份定义，排障零歧义。投递循环由 Redis Stream 跨进程
//! 唤醒，PostgreSQL outbox 仍是权威队列；失败重试按 `next_attempt_at`
//! 定时，低频对账负责 Redis 信号缺失和进程恢复。逐条并发投递；失败按指数
//! 退避重试，超过尝试上限标 `failed`。

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use prometheus_client::encoding::EncodeLabelSet;
use tokio::io::AsyncWriteExt;
use tokio::sync::{Mutex, Notify};
use xdsd_core::webhook::{self, CurlRequest, Event, EventKind, HookConfig};
use xdsd_store::Db;
use xdsd_store::webhook::{self as store, Delivery};

use crate::metrics::Metrics;

/// 空间级订阅者定义里冷却时间的缺省值（YAML 未写 `cooldown_secs` 时）。
pub const DEFAULT_WINDOW_SECS: u32 = store::DEFAULT_WINDOW_SECS;

/// 每 hook 每分钟的投递硬上限。
pub const HARD_LIMIT_PER_MIN: u32 = 60;

/// 每订阅者的限流窗口（固定 60 秒窗，不做滑动）。
const LIMIT_WINDOW: Duration = Duration::from_secs(60);

/// 首次失败后的退避基数；第 n 次失败后等 `BASE * 2^(n-1)` 秒。
pub const BACKOFF_BASE_SECS: i64 = 5;

/// 兜底检查其他进程写入队列的最大间隔；本进程入队和失败重试都走唤醒。
const RESCUE_POLL_INTERVAL: Duration = Duration::from_secs(60);
/// 另一 worker 暂时锁住到期行时，避免立即重复查询。
const CLAIM_BUSY_RETRY_INTERVAL: Duration = Duration::from_secs(1);
/// Redis 消费循环故障后的重连间隔。
const QUEUE_RETRY_INTERVAL: Duration = Duration::from_secs(5);
/// Stream 只是唤醒优化，Redis 不可用不能拖慢产生 webhook 的管理写请求。
const QUEUE_PUBLISH_TIMEOUT: Duration = Duration::from_millis(250);

struct LimitState {
    window_start: std::time::Instant,
    count: u32,
}

pub struct Notifier {
    db: Db,
    metrics: Arc<Metrics>,
    limits: Mutex<HashMap<String, LimitState>>,
    queue: Option<Arc<xdsd_store::redis::webhook_queue::WebhookQueue>>,
    /// 入队唤醒。投递循环睡在它上面，事件到了立即领取，平时不空转。
    wake: Arc<Notify>,
}

impl Notifier {
    pub fn new(
        db: Db,
        metrics: Arc<Metrics>,
        queue: Option<Arc<xdsd_store::redis::webhook_queue::WebhookQueue>>,
    ) -> Self {
        Self {
            db,
            metrics,
            limits: Mutex::new(HashMap::new()),
            queue,
            wake: Arc::new(Notify::new()),
        }
    }

    /// 手动重试等已提交的 outbox 更新可唤醒本进程 worker。
    pub fn wake(&self) {
        self.wake.notify_one();
    }

    /// 手动操作后唤醒所有进程的投递 worker；Redis 不可用时退回本进程唤醒。
    pub async fn wake_all(&self) {
        self.wake();
        if let Some(queue) = &self.queue {
            let _ = tokio::time::timeout(QUEUE_PUBLISH_TIMEOUT, queue.publish()).await;
        }
    }

    /// 发一条事件（尽力而为）。空间名在这里补齐——触发方手里只有 id。
    pub async fn notify(
        &self,
        namespace_id: &str,
        kind: EventKind,
        subject: Option<&str>,
        data: serde_json::Value,
    ) {
        let name = match xdsd_store::namespace::get(&self.db, namespace_id).await {
            Ok(Some(ns)) => {
                // 删除中的空间不再发普通事件：实例消失是删除作业的预期动作，
                // 收尾有专门的 namespace.deleted；两路都发只会让接收方看到
                // 「服务挂了 + 空间没了」的自相矛盾
                if ns.status == xdsd_core::namespace::Status::Deleting {
                    tracing::debug!(namespace = %namespace_id, "空间删除中，跳过通知");
                    return;
                }
                ns.name
            }
            Ok(None) => {
                tracing::debug!(namespace = %namespace_id, "空间已不存在，跳过通知");
                return;
            }
            Err(err) => {
                tracing::warn!(error = %err, "查空间失败，跳过通知");
                return;
            }
        };
        let event = Event {
            kind,
            subject: subject.map(str::to_owned),
            namespace_id: namespace_id.to_owned(),
            namespace_name: name,
            data,
        };
        self.fan_out(&event).await;
    }

    /// 空间删除完成事件：空间行已经删掉（查不到了），事件体里的空间
    /// id / 名是遗值，直接构造事件扇出。订阅者是全局 hook，不随空间
    /// 级联删除，正常入队走 outbox 投递即可。
    pub async fn notify_namespace_deleted(
        &self,
        namespace_id: &str,
        namespace_name: &str,
        mode: &str,
    ) {
        let event = Event {
            kind: EventKind::NamespaceDeleted,
            subject: None,
            namespace_id: namespace_id.to_owned(),
            namespace_name: namespace_name.to_owned(),
            data: serde_json::json!({ "mode": mode }),
        };
        self.fan_out(&event).await;
    }

    /// 登录异常事件：无空间归属，只进全局 hook。
    pub async fn notify_login_anomaly(&self, email: &str, client_ip: Option<&str>, reason: &str) {
        let event = Event {
            kind: EventKind::LoginAnomaly,
            subject: None,
            namespace_id: String::new(),
            namespace_name: String::new(),
            data: serde_json::json!({
                "email": email,
                "client_ip": client_ip.unwrap_or("unknown"),
                "reason": reason,
            }),
        };
        self.fan_out(&event).await;
    }

    /// 服务降级事件：服务名按 id 补齐后再发。
    pub async fn notify_service_degraded(&self, namespace_id: &str, service_id: &str) {
        let name = match xdsd_store::service::get(&self.db, service_id).await {
            Ok(Some(service)) => service.name,
            _ => {
                tracing::debug!(service = %service_id, "服务已不存在，跳过降级通知");
                return;
            }
        };
        self.notify(
            namespace_id,
            EventKind::ServiceDegraded,
            Some(&name),
            serde_json::json!({"serviceId": service_id, "healthy": 0}),
        )
        .await;
    }

    /// 查订阅者、限流、入队。订阅者查询失败不重试——事件丢一条可接受，
    /// 把管理写路径拖住不可接受。新建 pending 后唤醒投递循环；命中冷却
    /// 窗口（只累加计数）不用唤醒。
    async fn fan_out(&self, event: &Event) {
        let subscribers = match store::subscribers(&self.db, event.kind).await {
            Ok(subscribers) => subscribers,
            Err(err) => {
                tracing::warn!(error = %err, event = event.kind.as_str(), "查 webhook 订阅者失败");
                return;
            }
        };

        // 冷却窗口缺省值取自事件目录（每个事件建议的合并间隔）。界面上
        // 占位提示显示的也是这份值——两边必须同源，否则「写着 300 秒、
        // 实际 60 秒合并」这种偏差会一直存在。
        let default_cooldown = webhook::event_def(event.kind.as_str())
            .map(|def| def.default_cooldown_secs)
            .unwrap_or(DEFAULT_WINDOW_SECS);

        let mut inserted_any = false;
        for subscriber in subscribers {
            // 定义解析失败/未配置 URL 的 hook 跳过：配置坏了不该投垃圾请求
            let config = match HookConfig::parse(&subscriber.definition, default_cooldown) {
                Ok(config) if config.deliverable() => config,
                Ok(_) => continue,
                Err(err) => {
                    tracing::warn!(
                        webhook = %subscriber.name,
                        error = %err,
                        "webhook 定义无法解析，跳过"
                    );
                    continue;
                }
            };
            if !self.admit(&subscriber.id).await {
                self.metrics
                    .webhook_suppressed
                    .get_or_create(&WebhookSuppressLabels {
                        reason: "rate_limit",
                    })
                    .inc();
                continue;
            }
            let window_secs = config.cooldown_secs(default_cooldown);
            match store::enqueue_one(&self.db, &subscriber.id, event, window_secs).await {
                Ok(store::Outcome::Inserted { delivery_id }) => {
                    tracing::debug!(
                        webhook = %subscriber.name,
                        delivery = %delivery_id,
                        event = event.kind.as_str(),
                        "webhook 已入队"
                    );
                    inserted_any = true;
                }
                Ok(store::Outcome::Merged { occurrences, .. }) => {
                    tracing::debug!(
                        webhook = %subscriber.name,
                        occurrences,
                        event = event.kind.as_str(),
                        "webhook 命中冷却窗口"
                    );
                }
                Err(err) => {
                    tracing::warn!(error = %err, webhook = %subscriber.name, "webhook 入队失败");
                }
            }
        }
        if inserted_any {
            if let Some(queue) = &self.queue {
                match tokio::time::timeout(QUEUE_PUBLISH_TIMEOUT, queue.publish()).await {
                    Ok(Ok(())) => {}
                    Ok(Err(err)) => tracing::warn!(
                        error = %err,
                        "发布 webhook Redis 唤醒信号失败，等待 outbox 对账"
                    ),
                    Err(_) => {
                        tracing::warn!("发布 webhook Redis 唤醒信号超时，等待 outbox 对账")
                    }
                }
            }
            // 一个业务事件只需发一次唤醒信号，所有新建投递由批量领取处理。
            self.wake.notify_one();
        }
    }

    /// 硬限流：60 秒固定窗口内超过上限就拒绝。判断在入队前。
    async fn admit(&self, webhook_id: &str) -> bool {
        let mut limits = self.limits.lock().await;
        let now = std::time::Instant::now();
        let state = limits.entry(webhook_id.to_owned()).or_insert(LimitState {
            window_start: now,
            count: 0,
        });
        if now.duration_since(state.window_start) >= LIMIT_WINDOW {
            state.window_start = now;
            state.count = 0;
        }
        if state.count >= HARD_LIMIT_PER_MIN {
            return false;
        }
        state.count += 1;
        true
    }

    /// 后台投递循环：Redis Stream 唤醒，重试按数据库到期时间调度，并低频
    /// 对账以覆盖 Redis 信号丢失、进程重启和跨进程竞态。
    pub async fn run(self: Arc<Self>) {
        if let Some(queue) = &self.queue {
            let queue = Arc::clone(queue);
            let wake = Arc::clone(&self.wake);
            tokio::spawn(async move {
                loop {
                    match queue.wait(RESCUE_POLL_INTERVAL).await {
                        Ok(true) => wake.notify_one(),
                        Ok(false) => {}
                        Err(err) => {
                            tracing::warn!(error = %err, "读取 webhook Redis 唤醒队列失败");
                            tokio::time::sleep(QUEUE_RETRY_INTERVAL).await;
                        }
                    }
                }
            });
        }

        loop {
            let due = match store::claim_due(&self.db, 50).await {
                Ok(due) => due,
                Err(err) => {
                    tracing::warn!(error = %err, "领取 webhook 投递失败");
                    self.wait_for_work(RESCUE_POLL_INTERVAL).await;
                    continue;
                }
            };
            if !due.is_empty() {
                for delivery in due {
                    let this = Arc::clone(&self);
                    tokio::spawn(async move {
                        this.deliver(delivery).await;
                    });
                }
                // 立即继续领取下一批；不必等兜底定时器才处理积压。
                continue;
            }

            let wait = match store::next_due_in_secs(&self.db).await {
                Ok(seconds) => claim_wait_duration(seconds),
                Err(err) => {
                    tracing::warn!(error = %err, "查询下次 webhook 投递时间失败");
                    RESCUE_POLL_INTERVAL
                }
            };
            self.wait_for_work(wait).await;
        }
    }

    async fn wait_for_work(&self, timeout: Duration) {
        tokio::select! {
            _ = tokio::time::sleep(timeout) => {}
            _ = self.wake.notified() => {}
        }
    }

    /// 投一条并回写结果。
    async fn deliver(&self, delivery: Delivery) {
        let kind = match EventKind::parse(&delivery.event) {
            Some(kind) => kind,
            None => {
                // 库里有 CHECK 兜着，走到这里说明约束被绕过了：直接判失败
                tracing::error!(delivery = %delivery.id, event = %delivery.event, "未知事件类型");
                let _ = store::record_result(
                    &self.db,
                    &delivery.id,
                    false,
                    Some("unknown event"),
                    None,
                    None,
                )
                .await;
                self.metrics
                    .webhook_deliveries
                    .get_or_create(&WebhookResultLabels { result: "failed" })
                    .inc();
                self.wake.notify_one();
                return;
            }
        };
        // 定义解析失败 / 未配置 URL：重试没有意义，直接判失败留档
        let config = match HookConfig::parse(&delivery.definition, DEFAULT_WINDOW_SECS) {
            Ok(config) if config.deliverable() => config,
            Ok(_) => {
                self.retry_or_fail(&delivery, "hook 未配置回调地址", None)
                    .await;
                return;
            }
            Err(err) => {
                self.retry_or_fail(&delivery, &err.to_string(), None).await;
                return;
            }
        };
        let mut request = config.to_request(&delivery.context, &delivery.payload);
        inject_headers(&mut request, &delivery.secret, kind, &delivery.id);
        match run_curl(request, kind).await {
            CurlOutcome::Delivered => {
                let _ = store::record_result(&self.db, &delivery.id, true, None, None, None).await;
                self.metrics
                    .webhook_deliveries
                    .get_or_create(&WebhookResultLabels {
                        result: "delivered",
                    })
                    .inc();
                self.wake.notify_one();
            }
            CurlOutcome::Rejected { code, message } => {
                // HTTP 拒绝（4xx/5xx、超时、连不上）按退避重试
                self.retry_or_fail(&delivery, &message, code).await;
            }
            CurlOutcome::Failed(reason) => {
                self.retry_or_fail(&delivery, &reason, None).await;
            }
        }
    }

    async fn retry_or_fail(&self, delivery: &Delivery, error: &str, http_code: Option<i32>) {
        tracing::warn!(
            webhook = %delivery.webhook_name,
            delivery = %delivery.id,
            attempt = delivery.attempts,
            error = %error,
            "webhook 投递失败"
        );
        if delivery.attempts >= store::MAX_ATTEMPTS {
            let _ =
                store::record_result(&self.db, &delivery.id, false, Some(error), http_code, None)
                    .await;
            self.metrics
                .webhook_deliveries
                .get_or_create(&WebhookResultLabels { result: "failed" })
                .inc();
            self.wake.notify_one();
            return;
        }
        let backoff = BACKOFF_BASE_SECS << (delivery.attempts - 1);
        if let Err(err) = store::record_result(
            &self.db,
            &delivery.id,
            false,
            Some(error),
            http_code,
            Some(backoff),
        )
        .await
        {
            tracing::warn!(error = %err, delivery = %delivery.id, "回写 webhook 重试时间失败");
        }
        // 让调度循环读取持久化的 next_attempt_at，并等到准确的重试时间。
        self.wake.notify_one();
    }
}

fn claim_wait_duration(next_due_in_secs: Option<i64>) -> Duration {
    match next_due_in_secs {
        Some(seconds) if seconds > 0 => {
            Duration::from_secs(seconds as u64).min(RESCUE_POLL_INTERVAL)
        }
        Some(_) => CLAIM_BUSY_RETRY_INTERVAL,
        None => RESCUE_POLL_INTERVAL,
    }
}

/// 注入内置请求头：签名三件套 + （有请求体时）Content-Type。
///
/// 内置头排在自定义头**之前**——curl 同名头后者生效，用户配的头能覆盖
/// 默认值。
///
/// **Content-Type 只在有请求体时注入**：给无 body 的 GET 挂上
/// `application/json`，不少服务会判成非法请求直接回 400（api.day.app
/// 就是这样：同一个 URL，带这个头 400、不带 200）。
///
/// 注入发生在**导出命令之前**，页面复制到的命令与服务端实际发出的请求
/// 完全一致——否则「复制出来能跑通、服务端就是失败」没法排查。
fn inject_headers(request: &mut CurlRequest, secret: &str, kind: EventKind, delivery_key: &str) {
    let timestamp = unix_secs();
    let body = request.body.clone().unwrap_or_default();
    let signature = webhook::signature(secret, timestamp, body.as_bytes());
    let mut headers = vec![
        ("X-Xdsd-Event".to_owned(), kind.as_str().to_owned()),
        ("X-Xdsd-Delivery".to_owned(), delivery_key.to_owned()),
        ("X-Xdsd-Timestamp".to_owned(), timestamp.to_string()),
        ("X-Xdsd-Signature".to_owned(), signature),
    ];
    if request.body.is_some() {
        headers.push(("Content-Type".to_owned(), "application/json".to_owned()));
    }
    headers.extend(request.headers.clone());
    request.headers = headers;
}

/// 跑一次 curl。请求体走 stdin（不出现在进程参数里），`--write-out
/// %{http_code}` 带回状态码。
async fn run_curl(request: CurlRequest, _kind: EventKind) -> CurlOutcome {
    let mut child = match tokio::process::Command::new("curl")
        .args(webhook::curl_args(&request))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(err) => return CurlOutcome::Failed(format!("curl 启动失败: {err}")),
    };
    let body = request.body.clone().unwrap_or_default();
    if let Some(mut stdin) = child.stdin.take()
        && let Err(err) = stdin.write_all(body.as_bytes()).await
    {
        tracing::debug!(error = %err, "curl stdin 写入失败（对端可能提前退出）");
    }
    let output = match child.wait_with_output().await {
        Ok(output) => output,
        Err(err) => return CurlOutcome::Failed(format!("curl 执行失败: {err}")),
    };
    let exit_code = output.status.code().unwrap_or(-1);
    let stdout = String::from_utf8_lossy(&output.stdout);
    // 退出码只表示传输层成败；HTTP 状态码由 %{http_code} 带回来，成败按
    // 状态码判（2xx/3xx 成功，4xx/5xx 是对端拒绝，要重试）。
    let http_code = webhook::parse_http_code(&stdout).map(i32::from);
    match exit_code {
        0 => match http_code {
            Some(code) if code >= 400 => CurlOutcome::Rejected {
                code: Some(code),
                message: format!("HTTP {code}（对端拒绝）"),
            },
            _ => CurlOutcome::Delivered,
        },
        code => CurlOutcome::Failed(format!(
            "{}{}",
            webhook::curl_exit_message(code),
            stderr_suffix(&output.stderr)
        )),
    }
}

enum CurlOutcome {
    Delivered,
    /// 对端收到了请求但拒绝（4xx/5xx）。
    Rejected {
        /// 对端返回的状态码；curl 没拿到就为空
        code: Option<i32>,
        message: String,
    },
    /// 请求没到达对端或本地执行失败。
    Failed(String),
}

fn stderr_suffix(stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stderr).trim().to_owned();
    if text.is_empty() {
        String::new()
    } else {
        format!("：{}", truncate(&text, 200))
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        text.to_owned()
    } else {
        let mut out: String = text.chars().take(max).collect();
        out.push('…');
        out
    }
}

fn unix_secs() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("系统时间异常")
        .as_secs() as i64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_wait_tracks_due_time_and_caps_rescue_interval() {
        assert_eq!(claim_wait_duration(Some(5)), Duration::from_secs(5));
        assert_eq!(claim_wait_duration(Some(120)), RESCUE_POLL_INTERVAL);
        assert_eq!(claim_wait_duration(None), RESCUE_POLL_INTERVAL);
        assert_eq!(claim_wait_duration(Some(0)), CLAIM_BUSY_RETRY_INTERVAL);
        assert_eq!(claim_wait_duration(Some(-1)), CLAIM_BUSY_RETRY_INTERVAL);
    }
}

/// 模拟发送：走真实 curl 路径（库里已保存的定义 + 事件样例上下文），
/// 不落 outbox、不回写 last_triggered_at，结果直接返回给页面。`event`
/// 必须在 hook 的订阅集合里（调用方校验），样例取自事件目录。
pub async fn send_test(
    db: &Db,
    webhook_id: &str,
    event_kind: EventKind,
) -> Result<TestResult, store::Error> {
    let subscriber = match store::subscriber(db, webhook_id).await? {
        Some(subscriber) => subscriber,
        None => return Err(store::Error::NotFound),
    };
    let config = HookConfig::parse(&subscriber.definition, DEFAULT_WINDOW_SECS)
        .map_err(store::Error::InvalidDefinition)?;
    let def = webhook::event_def(event_kind.as_str()).ok_or(store::Error::NotFound)?;
    let event = (def.sample)();
    let payload = serde_json::to_string(&event.body(1, config.cooldown_secs(DEFAULT_WINDOW_SECS)))
        .expect("事件体序列化不会失败");
    let ctx = webhook::context_of(&event);
    // 模板里引用了但这个事件没有的变量：渲染时替换成空串，页面要说清楚
    let mut missing = webhook::missing_ctx_vars(&config.url, &ctx);
    for value in config.headers.values() {
        missing.extend(webhook::missing_ctx_vars(value, &ctx));
    }
    if let Some(body) = &config.body {
        missing.extend(webhook::missing_ctx_vars(body, &ctx));
    }
    missing.dedup();
    let mut request = config.to_request(&ctx, &payload);
    inject_headers(&mut request, &subscriber.secret, event_kind, "test");
    // 命令在注入头之后导出：复制出来的那条与服务端发出的完全一致
    let command = webhook::curl_command(&request);
    Ok(match run_curl(request, event_kind).await {
        CurlOutcome::Delivered => TestResult {
            ok: true,
            error: None,
            http_code: None,
            missing_vars: missing,
            command,
        },
        CurlOutcome::Rejected { code, message } => TestResult {
            ok: false,
            error: Some(message),
            http_code: code,
            missing_vars: missing,
            command,
        },
        CurlOutcome::Failed(reason) => TestResult {
            ok: false,
            error: Some(reason),
            http_code: None,
            missing_vars: missing,
            command,
        },
    })
}

/// 模拟发送的结果。`command` 是样例上下文代入后的完整命令，页面复制用。
pub struct TestResult {
    pub ok: bool,
    pub error: Option<String>,
    /// 对端返回的 HTTP 状态码；连不上时为空
    pub http_code: Option<i32>,
    /// 模板里引用了、但这个事件没有的变量（渲染时替换成空串）
    pub missing_vars: Vec<String>,
    pub command: String,
}

/// 投递结果标签。
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct WebhookResultLabels {
    pub result: &'static str,
}

/// 压制原因标签。
#[derive(Clone, Debug, Hash, PartialEq, Eq, EncodeLabelSet)]
pub struct WebhookSuppressLabels {
    pub reason: &'static str,
}
