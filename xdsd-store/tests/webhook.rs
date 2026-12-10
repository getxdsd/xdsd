//! Webhook 订阅者与投递队列的行为验证：CRUD 与审计闸门、订阅过滤、
//! 冷却窗口（occurrences 累加）、领取与结果回写、全局 hook 的事件订阅
//! 与开关、context 发送日志。
//!
//! 需要真实 PostgreSQL：
//! ```sh
//! DATABASE_URL=postgres://xdsd:xdsd@127.0.0.1:5432/xdsd-test cargo test -p xdsd-store
//! ```

mod testdb;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use xdsd_core::webhook::{Event, EventKind};
use xdsd_store::audit::Meta;
use xdsd_store::webhook::{self, Error, Outcome};

/// 串行化本文件内全部用例：`claim_due` 是全局领取，共享测试库下并行用例
/// 会互相偷到对方的 due 行、把 attempts 计数偷加。其它测试文件不碰 webhook
/// 表，锁住本文件即可。
static TEST_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

const ACTOR: &str = "wh-test@xdsd.test";

fn meta() -> Meta {
    Meta {
        actor: ACTOR.into(),
        client_ip: None,
    }
}

/// 严格递增的临时名（纳秒时间戳在 macOS 上分辨率不够，再拼进程内序号兜底）。
fn unique_name() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("系统时间异常")
        .as_nanos();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("hook-{nanos}-{seq:04}")
}

async fn fixture(db: &xdsd_store::Db) -> String {
    let ns = xdsd_store::namespace::create(
        db,
        &meta(),
        &format!("t-{}", unique_name()),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");
    ns.id
}

fn event(kind: EventKind, namespace_id: &str, subject: Option<&str>) -> Event {
    Event {
        kind,
        subject: subject.map(str::to_owned),
        namespace_id: namespace_id.to_owned(),
        namespace_name: "t".to_owned(),
        data: serde_json::json!({"v": 1}),
    }
}

/// 只认自己 webhook 的领取：claim 是全局的，并行用例共享一个测试库时会
/// 互相「偷」到对方的 due 行（行仍保持可领，稍后再领就能拿回）。循环几次
/// 直到领到自己那条，消除共享库下的并行干扰。
async fn claim_own(db: &xdsd_store::Db, webhook_id: &str) -> webhook::Delivery {
    for _ in 0..40 {
        let claimed = webhook::claim_due(db, 50).await.expect("领取失败");
        if let Some(delivery) = claimed.into_iter().find(|d| d.webhook_id == webhook_id) {
            return delivery;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("多轮领取都没拿到自己的投递: {webhook_id}");
}

fn hook_definition(url: &str) -> String {
    format!("url: {url}\n")
}

async fn create_hook(db: &xdsd_store::Db, events: &[String]) -> webhook::Created {
    webhook::create(
        db,
        &meta(),
        &unique_name(),
        &hook_definition("https://example.com/hook"),
        None,
        events,
    )
    .await
    .expect("建 webhook 失败")
}

#[tokio::test]
async fn crud_lifecycle_and_validation() {
    let db = testdb::db().await;
    let _guard = TEST_LOCK.lock().await;
    let ns = fixture(&db).await;

    let created = create_hook(&db, &[]).await;
    assert_eq!(created.record.events, Vec::<String>::new());
    assert!(created.secret.len() == 64);
    assert!(created.record.disabled_at.is_none());
    assert!(created.record.last_triggered_at.is_none());

    // 同名重复被拒
    let dup = webhook::create(
        &db,
        &meta(),
        &created.record.name,
        &hook_definition("https://example.com/other"),
        None,
        &[],
    )
    .await
    .unwrap_err();
    assert!(matches!(dup, Error::DuplicateName));

    // 各项入参校验：定义里的 URL 不是 http(s)、密钥太短、名字不合规、
    // 订阅类型拼错
    assert!(matches!(
        webhook::create(&db, &meta(), "ok", "url: ftp://x/\n", None, &[]).await,
        Err(Error::InvalidDefinition(_))
    ));
    assert!(matches!(
        webhook::create(
            &db,
            &meta(),
            "ok",
            &hook_definition("https://x/"),
            Some("short".into()),
            &[]
        )
        .await,
        Err(Error::InvalidSecret)
    ));
    assert!(matches!(
        webhook::create(&db, &meta(), "", &hook_definition("https://x/"), None, &[]).await,
        Err(Error::InvalidName)
    ));
    assert!(matches!(
        webhook::create(
            &db,
            &meta(),
            "ok",
            &hook_definition("https://x/"),
            None,
            &["nope".into()]
        )
        .await,
        Err(Error::InvalidEvents(_))
    ));

    // 列表与详情不含 secret
    let listed = webhook::list(&db).await.expect("list 失败");
    assert!(listed.iter().any(|r| r.id == created.record.id));

    // 更新定义与订阅
    let events = vec![xdsd_core::webhook::CONFIG_UPDATED.to_owned()];
    let updated = webhook::update(
        &db,
        &meta(),
        &created.record.id,
        None,
        &hook_definition("https://example.com/v2"),
        &events,
    )
    .await
    .expect("update 失败");
    assert!(updated.definition.contains("https://example.com/v2"));
    assert_eq!(updated.events, events);

    // 禁用与恢复
    let disabled = webhook::set_disabled(&db, &meta(), &created.record.id, true)
        .await
        .expect("disable 失败");
    assert!(disabled.disabled_at.is_some());
    let enabled = webhook::set_disabled(&db, &meta(), &created.record.id, false)
        .await
        .expect("enable 失败");
    assert!(enabled.disabled_at.is_none());

    // 轮换密钥：新密钥可用、旧密钥不再返回
    let (rotated, secret) = webhook::rotate_secret(&db, &meta(), &created.record.id)
        .await
        .expect("rotate 失败");
    assert_eq!(rotated.id, created.record.id);
    assert_ne!(secret, created.secret);
    assert_eq!(secret.len(), 64);

    // 删除后查不到
    webhook::delete(&db, &meta(), &created.record.id)
        .await
        .expect("delete 失败");
    assert!(matches!(
        webhook::get(&db, &created.record.id).await,
        Err(Error::NotFound)
    ));
    // 不存在的 id 也是 NotFound（不是 Db 错误）
    assert!(matches!(
        webhook::get(&db, "0198c0de-0000-7000-8000-0000000000ff").await,
        Err(Error::NotFound)
    ));
}

#[tokio::test]
async fn subscription_filtering() {
    let db = testdb::db().await;
    let _guard = TEST_LOCK.lock().await;
    let ns = fixture(&db).await;

    // events 为空 = 全部订阅
    let all = create_hook(&db, &[]).await;
    // 只订阅 config.updated
    let only_config = create_hook(&db, &[xdsd_core::webhook::CONFIG_UPDATED.to_owned()]).await;
    // 订阅了但禁用
    let disabled = create_hook(&db, &[]).await;
    webhook::set_disabled(&db, &meta(), &disabled.record.id, true)
        .await
        .expect("disable 失败");

    // 服务降级事件：只有「全部订阅」的收到
    let degraded = webhook::subscribers(&db, EventKind::ServiceDegraded)
        .await
        .expect("subscribers 失败");
    let degraded_ids: Vec<&str> = degraded.iter().map(|s| s.id.as_str()).collect();
    assert!(degraded_ids.contains(&all.record.id.as_str()));
    assert!(!degraded_ids.contains(&only_config.record.id.as_str()));
    assert!(!degraded_ids.contains(&disabled.record.id.as_str()));

    // 配置变更事件：两个都收到
    let updated = webhook::subscribers(&db, EventKind::ConfigUpdated)
        .await
        .expect("subscribers 失败");
    let updated_ids: Vec<&str> = updated.iter().map(|s| s.id.as_str()).collect();
    assert!(updated_ids.contains(&all.record.id.as_str()));
    assert!(updated_ids.contains(&only_config.record.id.as_str()));
    // secret 与定义必须给到投递路径（签名与组请求都要用）
    assert!(updated.iter().all(|s| !s.secret.is_empty()));
    assert!(updated.iter().all(|s| s.definition.contains("example.com")));
}

#[tokio::test]
async fn merge_window_accumulates_occurrences() {
    let db = testdb::db().await;
    let _guard = TEST_LOCK.lock().await;
    let ns = fixture(&db).await;
    let hook = create_hook(&db, &[]).await;

    let degraded_event = event(EventKind::ServiceDegraded, &ns, Some("greeter"));

    // 第一次：新建 pending
    let first = webhook::enqueue_one(&db, &hook.record.id, &degraded_event, 60)
        .await
        .expect("入队失败");
    match &first {
        Outcome::Inserted { delivery_id } => assert!(!delivery_id.is_empty()),
        other => panic!("首次入队应新建，实际: {other:?}"),
    }

    // 同键重复：合并，occurrences 递增
    let second = webhook::enqueue_one(&db, &hook.record.id, &degraded_event, 60)
        .await
        .expect("入队失败");
    let merged_id = match &second {
        Outcome::Merged {
            delivery_id,
            occurrences,
        } => {
            assert_eq!(*occurrences, 2);
            delivery_id.clone()
        }
        other => panic!("重复事件应合并，实际: {other:?}"),
    };
    let first_id = match &first {
        Outcome::Inserted { delivery_id } => delivery_id.clone(),
        _ => unreachable!(),
    };
    assert_eq!(merged_id, first_id, "合并复用同一条 pending");

    // 不同主体是不同窗口键：新建，不合并
    let other = event(EventKind::ServiceDegraded, &ns, Some("billing"));
    assert!(matches!(
        webhook::enqueue_one(&db, &hook.record.id, &other, 60)
            .await
            .expect("入队失败"),
        Outcome::Inserted { .. }
    ));
}

#[tokio::test]
async fn claim_and_result_transitions() {
    let db = testdb::db().await;
    let _guard = TEST_LOCK.lock().await;
    let ns = fixture(&db).await;
    let hook = create_hook(&db, &[]).await;

    let event = event(EventKind::ConfigUpdated, &ns, Some("app/settings"));
    webhook::enqueue_one(&db, &hook.record.id, &event, 60)
        .await
        .expect("入队失败");

    // 领取：带出定义 / secret / attempts=1 / payload / context
    let delivery = claim_own(&db, &hook.record.id).await;
    assert!(delivery.definition.contains("https://example.com/hook"));
    assert!(!delivery.secret.is_empty());
    assert_eq!(delivery.attempts, 1);
    assert_eq!(delivery.event, "config.updated");
    let body: serde_json::Value =
        serde_json::from_str(&delivery.payload).expect("payload 应是 JSON");
    assert_eq!(body["occurrences"], 1);
    assert_eq!(body["window_secs"], 60);
    assert_eq!(body["namespace"]["id"], ns);
    assert_eq!(body["subject"], "app/settings");
    // context 是发送日志：模板替换用的变量取值，空间级事件必带空间上下文
    assert_eq!(delivery.context["namespace_id"], ns);
    assert_eq!(delivery.context["namespace_name"], "t");
    assert_eq!(delivery.context["subject"], "app/settings");
    assert_eq!(delivery.context["event"], "config.updated");

    // 失败 + 退避时间：保持 pending；退避时长为 0 秒表示「立刻到期可重领」，
    // 真实退避由投递任务按指数序列算
    let retry_secs = Some(0i64);
    webhook::record_result(
        &db,
        &delivery.id,
        false,
        Some("connection refused"),
        Some(503),
        retry_secs,
    )
    .await
    .expect("回写失败");
    let retry = claim_own(&db, &hook.record.id).await;
    assert_eq!(retry.id, delivery.id, "重领的是同一条 pending");
    assert_eq!(retry.attempts, 2, "重试时 attempts 累加");

    // 重试用尽（无退避时间）：failed
    webhook::record_result(
        &db,
        &delivery.id,
        false,
        Some("still failing"),
        Some(503),
        None,
    )
    .await
    .expect("回写失败");
    for _ in 0..3 {
        let claimed = webhook::claim_due(&db, 50).await.expect("领取失败");
        assert!(
            !claimed.iter().any(|d| d.id == delivery.id),
            "failed 的记录不再被领取"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // failed 之后同键可以重新入队（唯一索引只覆盖 pending），并走通成功路径
    let requeued = webhook::enqueue_one(&db, &hook.record.id, &event, 60)
        .await
        .expect("入队失败");
    assert!(matches!(requeued, Outcome::Inserted { .. }));
    let ok = claim_own(&db, &hook.record.id).await;
    assert_ne!(ok.id, delivery.id, "新入队是一条新记录");
    webhook::record_result(&db, &ok.id, true, None, None, None)
        .await
        .expect("回写失败");
    for _ in 0..3 {
        let claimed = webhook::claim_due(&db, 50).await.expect("领取失败");
        assert!(
            !claimed.iter().any(|d| d.id == ok.id),
            "delivered 的记录不再被领取"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // 成功投递把 last_triggered_at 前移
    let after = webhook::get(&db, &hook.record.id).await.expect("get 失败");
    assert!(after.last_triggered_at.is_some(), "成功投递应记录触发时刻");
}

/// 禁用订阅者后不再入新队（subscribers 已验证），但已在队列的继续投完。
#[tokio::test]
async fn queued_deliveries_finish_after_disable() {
    let db = testdb::db().await;
    let _guard = TEST_LOCK.lock().await;
    let ns = fixture(&db).await;
    let hook = create_hook(&db, &[]).await;

    let event = event(EventKind::NamespaceDeleted, &ns, None);
    webhook::enqueue_one(&db, &hook.record.id, &event, 60)
        .await
        .expect("入队失败");

    webhook::set_disabled(&db, &meta(), &hook.record.id, true)
        .await
        .expect("disable 失败");

    // 队列里这条照样领得出、照样能标成功
    let delivery = claim_own(&db, &hook.record.id).await;
    webhook::record_result(&db, &delivery.id, true, None, None, None)
        .await
        .expect("回写失败");

    // 但不再产生新投递（订阅者列表是全局的，按 id 判断自己那条）
    let fresh = webhook::subscribers(&db, EventKind::NamespaceDeleted)
        .await
        .expect("subscribers 失败");
    assert!(
        !fresh.iter().any(|s| s.id == hook.record.id),
        "禁用的 hook 不再收事件"
    );
}

/// 全局 hook：创建、事件订阅过滤、禁用开关、subscribers 按 events
/// 匹配（空数组 = 全部）。
#[tokio::test]
async fn global_hooks_lifecycle() {
    let db = testdb::db().await;
    let _guard = TEST_LOCK.lock().await;

    // 创建全局 hook：secret 只在创建结果里
    let created = webhook::create(
        &db,
        &meta(),
        &unique_name(),
        &hook_definition("https://ops.example.com/degraded"),
        None,
        &[xdsd_core::webhook::SERVICE_DEGRADED.to_owned()],
    )
    .await
    .expect("建全局 hook 失败");
    assert_eq!(
        created.record.events,
        vec![xdsd_core::webhook::SERVICE_DEGRADED.to_owned()]
    );

    // 重名也被拒（唯一约束按 name）
    let dup = webhook::create(
        &db,
        &meta(),
        &created.record.name,
        &hook_definition("https://example.com/other"),
        None,
        &[],
    )
    .await
    .unwrap_err();
    assert!(matches!(dup, Error::DuplicateName));

    // 空数组 = 订阅全部事件：两个事件都命中
    let all = webhook::create(
        &db,
        &meta(),
        &unique_name(),
        &hook_definition("https://example.com/all"),
        None,
        &[],
    )
    .await
    .expect("建全订阅 hook 失败");

    let subs_degraded = webhook::subscribers(&db, EventKind::ServiceDegraded)
        .await
        .expect("subscribers 失败");
    let degraded_ids: Vec<&str> = subs_degraded.iter().map(|s| s.id.as_str()).collect();
    assert!(degraded_ids.contains(&created.record.id.as_str()));
    assert!(degraded_ids.contains(&all.record.id.as_str()));

    let subs_login = webhook::subscribers(&db, EventKind::LoginAnomaly)
        .await
        .expect("subscribers 失败");
    let login_ids: Vec<&str> = subs_login.iter().map(|s| s.id.as_str()).collect();
    assert!(
        !login_ids.contains(&created.record.id.as_str()),
        "只订阅降级事件的不收登录异常"
    );
    assert!(login_ids.contains(&all.record.id.as_str()));

    // get / subscriber 按 id 查全局行（不过滤禁用）
    let fetched = webhook::get(&db, &created.record.id)
        .await
        .expect("get 失败");
    let subscriber = webhook::subscriber(&db, &created.record.id)
        .await
        .expect("subscriber 失败")
        .expect("投递视图应有行");
    assert!(!subscriber.secret.is_empty());

    // 禁用后不再进 subscribers，但 subscriber 仍可查（先测后开）
    webhook::set_disabled(&db, &meta(), &created.record.id, true)
        .await
        .expect("disable 失败");
    let subs = webhook::subscribers(&db, EventKind::ServiceDegraded)
        .await
        .expect("subscribers 失败");
    assert!(
        !subs.iter().any(|s| s.id == created.record.id),
        "禁用的全局 hook 不再收事件"
    );
    assert!(
        webhook::subscriber(&db, &created.record.id)
            .await
            .expect("subscriber 失败")
            .is_some()
    );

    // 更新定义与订阅，顺带改名（all 行还占着它的旧名以外的名字，改名安全）；
    // 清理：删掉本轮创建的全局行（共享测试库归位）
    let renamed = webhook::update(
        &db,
        &meta(),
        &created.record.id,
        Some(&unique_name()),
        &hook_definition("https://example.com/v2"),
        &[xdsd_core::webhook::CONFIG_UPDATED.to_owned()],
    )
    .await
    .expect("update 失败");
    assert_ne!(renamed.name, created.record.name, "名称应已修改");
    // 改到 all 行的名字 → 撞名
    let clash = webhook::update(
        &db,
        &meta(),
        &created.record.id,
        Some(&all.record.name),
        &hook_definition("https://example.com/v2"),
        &[],
    )
    .await
    .unwrap_err();
    assert!(matches!(clash, Error::DuplicateName));
    let updated = webhook::get(&db, &created.record.id)
        .await
        .expect("get 失败");
    assert_eq!(
        updated.events,
        vec![xdsd_core::webhook::CONFIG_UPDATED.to_owned()]
    );
    webhook::delete(&db, &meta(), &created.record.id)
        .await
        .expect("delete 失败");
    webhook::delete(&db, &meta(), &all.record.id)
        .await
        .expect("delete 失败");
    assert!(matches!(
        webhook::get(&db, &created.record.id).await,
        Err(Error::NotFound)
    ));
}

/// 无空间事件（登录异常）：投递行 namespace_id 为 NULL，context 里是
/// data 平铺的标量（email / client_ip / reason）。
#[tokio::test]
async fn namespaceless_event_context() {
    let db = testdb::db().await;
    let _guard = TEST_LOCK.lock().await;
    let ns = fixture(&db).await;
    let hook = create_hook(&db, &[]).await;

    let event = Event {
        kind: EventKind::LoginAnomaly,
        subject: None,
        namespace_id: String::new(),
        namespace_name: String::new(),
        data: serde_json::json!({
            "email": "admin@example.com",
            "client_ip": "203.0.113.7",
            "reason": "连续失败 5 次",
        }),
    };
    webhook::enqueue_one(&db, &hook.record.id, &event, 300)
        .await
        .expect("入队失败");
    let delivery = claim_own(&db, &hook.record.id).await;
    assert_eq!(delivery.event, "auth.login.anomaly");
    let body: serde_json::Value =
        serde_json::from_str(&delivery.payload).expect("payload 应是 JSON");
    assert!(body["namespace"].is_null(), "无空间事件不带 namespace");
    assert_eq!(delivery.context["email"], "admin@example.com");
    assert_eq!(delivery.context["client_ip"], "203.0.113.7");
    assert_eq!(delivery.context["event"], "auth.login.anomaly");
}

/// 投递记录：列表按 hook 取最近若干条、列表页摘要取每个 hook 最近一条、
/// 手动重试把失败记录放回队列（尝试次数归零）。
#[tokio::test]
async fn delivery_records_list_and_retry() {
    let db = testdb::db().await;
    let _guard = TEST_LOCK.lock().await;
    let ns = fixture(&db).await;
    let hook = create_hook(&db, &[]).await;

    let event = event(EventKind::ConfigUpdated, &ns, Some("app/settings"));
    webhook::enqueue_one(&db, &hook.record.id, &event, 60)
        .await
        .expect("入队失败");
    let delivery = claim_own(&db, &hook.record.id).await;

    // 失败回写：HTTP 码与原因都留档
    webhook::record_result(
        &db,
        &delivery.id,
        false,
        Some("HTTP 503（对端拒绝）"),
        Some(503),
        None,
    )
    .await
    .expect("回写失败");

    let records = webhook::list_deliveries(&db, &hook.record.id, 20)
        .await
        .expect("读投递记录失败");
    assert_eq!(records.len(), 1, "只有一个 hook 的记录");
    let record = &records[0];
    assert_eq!(record.id, delivery.id);
    assert_eq!(record.status, "failed");
    assert_eq!(record.http_code, Some(503));
    assert!(record.last_error.is_some());

    // 列表页摘要：一次拿到每个 hook 最近一条
    let last = webhook::last_deliveries(&db, &[hook.record.id.clone()])
        .await
        .expect("读摘要失败");
    let summary = last.get(&hook.record.id).expect("摘要应有这条");
    assert_eq!(summary.id, delivery.id);
    assert_eq!(summary.status, "failed");

    // 手动重试：回到 pending、次数归零、错误清空
    assert!(
        webhook::retry_delivery(&db, &delivery.id)
            .await
            .expect("重试失败")
    );
    let records = webhook::list_deliveries(&db, &hook.record.id, 20)
        .await
        .expect("读投递记录失败");
    assert_eq!(records[0].status, "pending");
    assert_eq!(records[0].attempts, 0);
    assert!(records[0].last_error.is_none());

    // 重投后能再被领到，并可以走成功路径
    let again = claim_own(&db, &hook.record.id).await;
    assert_eq!(again.id, delivery.id);
    webhook::record_result(&db, &again.id, true, None, None, None)
        .await
        .expect("回写失败");
    let records = webhook::list_deliveries(&db, &hook.record.id, 20)
        .await
        .expect("读投递记录失败");
    assert_eq!(records[0].status, "delivered");
    assert!(records[0].delivered_at.is_some());

    // 已成功的记录不再重投
    assert!(
        !webhook::retry_delivery(&db, &delivery.id)
            .await
            .expect("重试失败")
    );

    webhook::delete(&db, &meta(), &hook.record.id)
        .await
        .expect("delete 失败");
}

#[tokio::test]
async fn redis_wake_and_outbox_recovery_are_independent() {
    let db = testdb::db().await;
    let _guard = TEST_LOCK.lock().await;
    let ns = fixture(&db).await;
    let hook = create_hook(&db, &[]).await;
    let redis_url = std::env::var("REDIS_URL").expect("测试需要 REDIS_URL");
    let queue = xdsd_store::redis::webhook_queue::WebhookQueue::connect(&redis_url)
        .await
        .expect("连接 Webhook Redis 队列失败");

    let signaled = webhook::enqueue_one(
        &db,
        &hook.record.id,
        &event(EventKind::ConfigUpdated, &ns, Some("signaled")),
        60,
    )
    .await
    .expect("入队失败");
    let signaled_id = match signaled {
        Outcome::Inserted { delivery_id } => delivery_id,
        Outcome::Merged { .. } => panic!("信号测试应新建投递"),
    };
    queue.publish().await.expect("发布 Redis 唤醒失败");
    assert!(
        tokio::time::timeout(Duration::from_secs(2), queue.wait(Duration::from_secs(1)))
            .await
            .expect("等待 Redis 唤醒超时")
            .expect("读取 Redis 唤醒失败"),
        "发布信号后消费者应被唤醒"
    );
    let claimed = claim_own(&db, &hook.record.id).await;
    assert_eq!(claimed.id, signaled_id, "唤醒后仍以 PostgreSQL outbox 领取");

    // Redis 信号缺失时，pending 记录仍可由 outbox 对账领取。
    let unsignaled = webhook::enqueue_one(
        &db,
        &hook.record.id,
        &event(EventKind::ConfigUpdated, &ns, Some("unsignaled")),
        60,
    )
    .await
    .expect("入队失败");
    let unsignaled_id = match unsignaled {
        Outcome::Inserted { delivery_id } => delivery_id,
        Outcome::Merged { .. } => panic!("对账测试应新建投递"),
    };
    let claimed = claim_own(&db, &hook.record.id).await;
    assert_eq!(
        claimed.id, unsignaled_id,
        "没有 Redis 信号也能从 outbox 恢复"
    );
}
