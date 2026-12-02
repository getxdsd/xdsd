//! 策略配置：草稿/发布两态、发布时展开、版本历史与回滚、禁用与软删。
//!
//! 需要真实 PostgreSQL：
//! ```sh
//! DATABASE_URL=postgres://xdsd:xdsd@127.0.0.1:5432/xdsd-test cargo test -p xdsd-store
//! ```

mod testdb;

use sea_orm::DatabaseConnection;
use xdsd_store::{config, policy, service};

async fn new_namespace(db: &DatabaseConnection) -> String {
    let hex = uuid::Uuid::now_v7().simple().to_string();
    xdsd_store::namespace::create(
        db,
        &testdb::meta(),
        &format!("p-{}", &hex[hex.len() - 10..]),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败")
    .id
}

/// 测试用：登记服务（走注册路径的 [`service::ensure`]），需要标签时再改一次。
///
/// 生产代码里服务只能由实例注册建出来，测试没实例，直接调同一个入口。
async fn create_service(
    db: &DatabaseConnection,
    meta: &xdsd_store::audit::Meta,
    ns: &str,
    name: &str,
    tags: &str,
    description: Option<&str>,
) -> Result<service::ServiceRecord, service::Error> {
    let record = service::ensure(db, ns, name).await?;
    if tags != "{}" || description.is_some() {
        return service::update(db, meta, &record.id, Some(tags), description.map(Some)).await;
    }
    Ok(record)
}

/// 显式列表策略的最小合法内容。
fn explicit(services: &str) -> String {
    format!("priority: 10\nmatch:\n  type: explicit\n  services: [{services}]\ntimeout_ms: 5000\n")
}

#[tokio::test]
async fn draft_is_not_expanded_until_published() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    create_service(&db, &testdb::meta(), &ns, "orders", "{}", None)
        .await
        .expect("建服务失败");

    let created = policy::create(&db, &testdb::meta(), &ns, "slow-api", &explicit("orders"))
        .await
        .expect("建策略失败");
    assert_eq!(created.draft_rev, 1);
    assert!(created.value_source.is_none(), "新建只落在草稿");
    assert_eq!(created.version, 0, "没发布就没有配置层版本");

    // 草稿不展开
    let orders = service::find(&db, &ns, "orders")
        .await
        .expect("查服务失败")
        .expect("服务应存在");
    assert!(
        policy::for_service(&db, &ns, &orders.id)
            .await
            .expect("查策略失败")
            .is_empty(),
        "草稿不参与展开"
    );

    // 发布后才展开
    let published = policy::publish(&db, &testdb::meta(), &created.id, None)
        .await
        .expect("发布失败");
    assert!(published.version > 0, "发布推进配置层版本");
    let hit = policy::for_service(&db, &ns, &orders.id)
        .await
        .expect("查策略失败");
    assert_eq!(hit.len(), 1);
    assert_eq!(hit[0].name, "slow-api");

    // 版本历史：一行 publish，带当时的展开结果
    let versions = policy::list_versions(&db, &created.id)
        .await
        .expect("查历史失败");
    assert_eq!(versions.len(), 1);
    assert_eq!(versions[0].change_kind, "publish");
    let targets: serde_json::Value = serde_json::from_str(&versions[0].targets).expect("应是 JSON");
    assert_eq!(targets.as_array().expect("数组").len(), 1);
    assert_eq!(targets[0]["serviceName"], "orders");
    assert_eq!(targets[0]["matchedBy"], "explicit");
}

#[tokio::test]
async fn label_and_prefix_expand_to_matching_services() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    for (name, tags) in [
        ("order-svc", r#"{"team":"pay"}"#),
        ("pay-svc", r#"{"team":"pay"}"#),
        ("cart-svc", r#"{"team":"shop"}"#),
    ] {
        create_service(&db, &testdb::meta(), &ns, name, tags, None)
            .await
            .expect("建服务失败");
    }

    let by_label = policy::create(
        &db,
        &testdb::meta(),
        &ns,
        "team-pay",
        "match:\n  type: label\n  selector: {team: pay}\ntimeout_ms: 1000\n",
    )
    .await
    .expect("建策略失败");
    policy::publish(&db, &testdb::meta(), &by_label.id, None)
        .await
        .expect("发布失败");
    let versions = policy::list_versions(&db, &by_label.id)
        .await
        .expect("查历史失败");
    let targets: serde_json::Value = serde_json::from_str(&versions[0].targets).expect("JSON");
    let names: Vec<&str> = targets
        .as_array()
        .expect("数组")
        .iter()
        .map(|one| one["serviceName"].as_str().unwrap_or_default())
        .collect();
    assert_eq!(names, vec!["order-svc", "pay-svc"], "标签命中两个服务");

    let by_prefix = policy::create(
        &db,
        &testdb::meta(),
        &ns,
        "order-prefix",
        "match:\n  type: prefix\n  prefix: order-\ntimeout_ms: 2000\n",
    )
    .await
    .expect("建策略失败");
    policy::publish(&db, &testdb::meta(), &by_prefix.id, None)
        .await
        .expect("发布失败");
    let versions = policy::list_versions(&db, &by_prefix.id)
        .await
        .expect("查历史失败");
    let targets: serde_json::Value = serde_json::from_str(&versions[0].targets).expect("JSON");
    assert_eq!(targets.as_array().expect("数组").len(), 1);
    assert_eq!(targets[0]["serviceName"], "order-svc");
}

/// 一条策略匹配多个服务：显式列表。
#[tokio::test]
async fn explicit_list_matches_multiple_services() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    for name in ["a-svc", "b-svc", "c-svc"] {
        create_service(&db, &testdb::meta(), &ns, name, "{}", None)
            .await
            .expect("建服务失败");
    }
    let created = policy::create(
        &db,
        &testdb::meta(),
        &ns,
        "multi",
        &explicit("a-svc, b-svc"),
    )
    .await
    .expect("建策略失败");
    policy::publish(&db, &testdb::meta(), &created.id, None)
        .await
        .expect("发布失败");

    for (name, expect_hit) in [("a-svc", true), ("b-svc", true), ("c-svc", false)] {
        let svc = service::find(&db, &ns, name)
            .await
            .expect("查服务失败")
            .expect("服务应存在");
        let hit = policy::for_service(&db, &ns, &svc.id)
            .await
            .expect("查策略失败");
        assert_eq!(hit.len(), if expect_hit { 1 } else { 0 }, "{name}");
    }
}

#[tokio::test]
async fn invalid_content_is_rejected_and_not_stored() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    for bad in [
        "timeout_ms: 1",                           // 缺 match
        "match:\n  type: explicit\n",              // explicit 没给 services
        "match:\n  type: all\n  services: [a]\n",  // all 却带了 services
        "match:\n  type: all\ntimeout_ms: 999999", // 超范围
        "match:\n  type: all\nlb: magic",          // 非法枚举
    ] {
        let err = policy::create(&db, &testdb::meta(), &ns, "bad", bad)
            .await
            .unwrap_err();
        assert!(
            matches!(err, policy::Error::Invalid(_)),
            "{bad:?} 应被拒，实际: {err:?}"
        );
    }
    assert!(
        policy::list(&db, &ns, false)
            .await
            .expect("列表失败")
            .is_empty()
    );
}

/// 草稿编辑有乐观锁；发布不改 `draft_rev`。
#[tokio::test]
async fn draft_rev_guards_concurrent_edits() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    let created = policy::create(&db, &testdb::meta(), &ns, "p", &explicit("a"))
        .await
        .expect("建策略失败");

    let updated = policy::save_draft(
        &db,
        &testdb::meta(),
        &created.id,
        created.draft_rev,
        &explicit("b"),
    )
    .await
    .expect("保存草稿失败");
    assert_eq!(updated.draft_rev, 2);

    let err = policy::save_draft(&db, &testdb::meta(), &created.id, 1, &explicit("c"))
        .await
        .unwrap_err();
    assert!(matches!(err, policy::Error::RevConflict), "实际: {err:?}");
}

/// 回滚：重新展开（不是复用旧快照），生成新版本号。
#[tokio::test]
async fn rollback_reexpands_and_bumps_version() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    create_service(&db, &testdb::meta(), &ns, "a-svc", "{}", None)
        .await
        .expect("建服务失败");
    create_service(&db, &testdb::meta(), &ns, "b-svc", "{}", None)
        .await
        .expect("建服务失败");

    let created = policy::create(&db, &testdb::meta(), &ns, "p", &explicit("a-svc"))
        .await
        .expect("建策略失败");
    let first = policy::publish(&db, &testdb::meta(), &created.id, None)
        .await
        .expect("首次发布失败");

    // 改成匹配 b-svc 再发布
    policy::save_draft(
        &db,
        &testdb::meta(),
        &created.id,
        first.draft_rev,
        &explicit("b-svc"),
    )
    .await
    .expect("改草稿失败");
    let second = policy::publish(&db, &testdb::meta(), &created.id, None)
        .await
        .expect("二次发布失败");

    // 回滚到第一版
    let rolled = policy::rollback(&db, &testdb::meta(), &created.id, first.version)
        .await
        .expect("回滚失败");
    assert!(
        rolled.version > second.version,
        "回滚生成更大的配置层版本号"
    );

    // 重新展开：a-svc 又命中，b-svc 不再命中
    let a = service::find(&db, &ns, "a-svc")
        .await
        .expect("查失败")
        .expect("应存在");
    let b = service::find(&db, &ns, "b-svc")
        .await
        .expect("查失败")
        .expect("应存在");
    assert_eq!(
        policy::for_service(&db, &ns, &a.id)
            .await
            .expect("查失败")
            .len(),
        1
    );
    assert!(
        policy::for_service(&db, &ns, &b.id)
            .await
            .expect("查失败")
            .is_empty()
    );

    let versions = policy::list_versions(&db, &created.id)
        .await
        .expect("查历史失败");
    assert_eq!(versions.len(), 3, "两次发布 + 一次回滚");
    assert_eq!(versions[0].change_kind, "rollback");
    assert_eq!(versions[0].rolled_back_from, Some(first.version));
}

/// 禁用：清空展开、写版本；启用：重新展开。
#[tokio::test]
async fn disable_clears_targets_and_enable_reexpands() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    let svc = create_service(&db, &testdb::meta(), &ns, "a-svc", "{}", None)
        .await
        .expect("建服务失败");
    let created = policy::create(&db, &testdb::meta(), &ns, "p", &explicit("a-svc"))
        .await
        .expect("建策略失败");
    policy::publish(&db, &testdb::meta(), &created.id, None)
        .await
        .expect("发布失败");

    policy::set_disabled(&db, &testdb::meta(), &created.id, true)
        .await
        .expect("禁用失败");
    assert!(
        policy::for_service(&db, &ns, &svc.id)
            .await
            .expect("查失败")
            .is_empty(),
        "禁用后不该命中"
    );

    policy::set_disabled(&db, &testdb::meta(), &created.id, false)
        .await
        .expect("启用失败");
    assert_eq!(
        policy::for_service(&db, &ns, &svc.id)
            .await
            .expect("查失败")
            .len(),
        1,
        "启用后重新展开"
    );

    let versions = policy::list_versions(&db, &created.id)
        .await
        .expect("查历史失败");
    assert_eq!(versions.len(), 3, "发布 + 禁用 + 启用各一行");
    // 禁用与启用要能分开追溯
    let kinds: Vec<&str> = versions
        .iter()
        .map(|one| one.change_kind.as_str())
        .collect();
    assert_eq!(kinds, vec!["enable", "disable", "publish"]);
}

/// 删除是软删：行还在、版本历史还在，能靠回滚恢复。
#[tokio::test]
async fn delete_is_soft_and_recoverable() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    let svc = create_service(&db, &testdb::meta(), &ns, "a-svc", "{}", None)
        .await
        .expect("建服务失败");
    let created = policy::create(&db, &testdb::meta(), &ns, "p", &explicit("a-svc"))
        .await
        .expect("建策略失败");
    let published = policy::publish(&db, &testdb::meta(), &created.id, None)
        .await
        .expect("发布失败");

    let deleted = policy::delete(&db, &testdb::meta(), &created.id)
        .await
        .expect("删除失败");
    assert!(deleted.deleted_at.is_some());
    assert!(
        policy::list(&db, &ns, false)
            .await
            .expect("列表失败")
            .is_empty(),
        "默认列表看不到已删的"
    );
    assert_eq!(
        policy::list(&db, &ns, true).await.expect("列表失败").len(),
        1,
        "含已删时能看到"
    );
    assert!(
        policy::for_service(&db, &ns, &svc.id)
            .await
            .expect("查失败")
            .is_empty(),
        "删除后不再命中"
    );

    // 回滚到发布版本即恢复
    let restored = policy::rollback(&db, &testdb::meta(), &created.id, published.version)
        .await
        .expect("回滚恢复失败");
    assert!(restored.deleted_at.is_none());
    assert_eq!(
        policy::for_service(&db, &ns, &svc.id)
            .await
            .expect("查失败")
            .len(),
        1,
        "恢复后重新命中"
    );
}

/// 服务删除时展开结果级联清理，策略本身保留。
#[tokio::test]
async fn deleting_service_drops_targets() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    let svc = create_service(&db, &testdb::meta(), &ns, "a-svc", "{}", None)
        .await
        .expect("建服务失败");
    let created = policy::create(&db, &testdb::meta(), &ns, "p", &explicit("a-svc"))
        .await
        .expect("建策略失败");
    policy::publish(&db, &testdb::meta(), &created.id, None)
        .await
        .expect("发布失败");

    service::delete(&db, &testdb::meta(), &svc.id)
        .await
        .expect("删服务失败");
    let policy_after = policy::get(&db, &created.id)
        .await
        .expect("查策略失败")
        .expect("策略应保留");
    assert!(policy_after.value_source.is_some(), "策略本身不受影响");
    assert!(
        policy::for_service(&db, &ns, &svc.id)
            .await
            .expect("查失败")
            .is_empty(),
        "服务没了，关联也没了"
    );
}

/// 注册路径的 ensure：不存在就建，存在就复用。
#[tokio::test]
async fn ensure_creates_once() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    let first = service::ensure(&db, &ns, "orders")
        .await
        .expect("ensure 失败");
    let second = service::ensure(&db, &ns, "orders")
        .await
        .expect("ensure 失败");
    assert_eq!(first.id, second.id, "同名只建一次");
    assert_eq!(service::list(&db, &ns).await.expect("列表失败").len(), 1);
}

/// 与业务配置分表：同名不冲突。
#[tokio::test]
async fn services_and_configs_are_independent() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    create_service(&db, &testdb::meta(), &ns, "orders", "{}", None)
        .await
        .expect("建服务失败");
    config::create(
        &db,
        &testdb::meta(),
        &ns,
        &testdb::doc(&"orders", "foo: bar"),
        None,
        None,
    )
    .await
    .expect("建同名业务配置失败");
    assert_eq!(service::list(&db, &ns).await.expect("列表失败").len(), 1);
    assert_eq!(config::list(&db, &ns).await.expect("列表失败").len(), 1);
}

/// 逐字段生效：同字段只取优先级最高的那份，不同字段可组合。
#[tokio::test]
async fn effective_takes_one_value_per_field() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    let svc = create_service(&db, &testdb::meta(), &ns, "a-svc", "{}", None)
        .await
        .expect("建服务失败");

    // A：priority 10，设 timeout 与 lb
    let a = policy::create(
        &db,
        &testdb::meta(),
        &ns,
        "a",
        "priority: 10\nmatch:\n  type: explicit\n  services: [a-svc]\ntimeout_ms: 5000\nlb: least_request\n",
    )
    .await
    .expect("建 A 失败");
    policy::publish(&db, &testdb::meta(), &a.id, None)
        .await
        .expect("发布 A 失败");

    // B：priority 100，只设 retry（不与 A 冲突的字段）
    let b = policy::create(
        &db,
        &testdb::meta(),
        &ns,
        "b",
        "priority: 100\nmatch:\n  type: explicit\n  services: [a-svc]\nretry:\n  attempts: 3\n",
    )
    .await
    .expect("建 B 失败");
    policy::publish(&db, &testdb::meta(), &b.id, None)
        .await
        .expect("发布 B 失败");

    // C：priority 1000，也设 timeout（会被 A 覆盖）
    let c = policy::create(
        &db,
        &testdb::meta(),
        &ns,
        "c",
        "priority: 1000\nmatch:\n  type: explicit\n  services: [a-svc]\ntimeout_ms: 3000\n",
    )
    .await
    .expect("建 C 失败");
    policy::publish(&db, &testdb::meta(), &c.id, None)
        .await
        .expect("发布 C 失败");

    let result = policy::effective(&db, &ns, &svc.id)
        .await
        .expect("计算失败");
    assert_eq!(result.policies.len(), 3, "命中的策略链一并返回");
    let fields = result.fields;
    let find = |name: &str| fields.iter().find(|f| f.field == name).expect(name);

    // 同字段：A 赢，C 记在 shadowed_by
    let timeout = find("timeout_ms");
    assert_eq!(timeout.value, serde_json::json!(5000));
    assert_eq!(timeout.policy_name, "a");
    assert_eq!(timeout.shadowed_by, vec!["c".to_string()], "C 被覆盖");

    // 不同字段：各来自不同策略
    assert_eq!(find("lb").policy_name, "a");
    assert_eq!(find("retry").policy_name, "b");
    // 回显带版本号
    assert!(find("timeout_ms").version > 0);
}

/// 命中 0 个服务拒绝发布（`all` 类型除外）。
#[tokio::test]
async fn publish_without_targets_is_rejected() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    let created = policy::create(&db, &testdb::meta(), &ns, "p", &explicit("no-such-svc"))
        .await
        .expect("建策略失败");
    let err = policy::publish(&db, &testdb::meta(), &created.id, None)
        .await
        .unwrap_err();
    assert!(matches!(err, policy::Error::NoTarget), "实际: {err:?}");

    // all 类型命中 0 个（空间没服务）不拦
    let all = policy::create(
        &db,
        &testdb::meta(),
        &ns,
        "all",
        "match:\n  type: all\ntimeout_ms: 1\n",
    )
    .await
    .expect("建策略失败");
    policy::publish(&db, &testdb::meta(), &all.id, None)
        .await
        .expect("all 类型应允许发布");
}

/// 并发发布：基于旧草稿发布必须失败。
#[tokio::test]
async fn concurrent_publish_is_rejected() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    create_service(&db, &testdb::meta(), &ns, "a-svc", "{}", None)
        .await
        .expect("建服务失败");
    let created = policy::create(&db, &testdb::meta(), &ns, "p", &explicit("a-svc"))
        .await
        .expect("建策略失败");
    policy::save_draft(
        &db,
        &testdb::meta(),
        &created.id,
        created.draft_rev,
        &explicit("a-svc"),
    )
    .await
    .expect("存草稿失败");

    // 用旧 rev（1）发布：实际已经是 2
    let err = policy::publish(&db, &testdb::meta(), &created.id, Some(created.draft_rev))
        .await
        .unwrap_err();
    assert!(matches!(err, policy::Error::RevConflict), "实际: {err:?}");
}

/// 服务目录变化后重解析：新服务自动进入标签策略。
#[tokio::test]
async fn reparse_picks_up_new_services() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    create_service(
        &db,
        &testdb::meta(),
        &ns,
        "pay-1",
        r#"{"team":"pay"}"#,
        None,
    )
    .await
    .expect("建服务失败");
    let created = policy::create(
        &db,
        &testdb::meta(),
        &ns,
        "team",
        "match:\n  type: label\n  selector: {team: pay}\ntimeout_ms: 1000\n",
    )
    .await
    .expect("建策略失败");
    policy::publish(&db, &testdb::meta(), &created.id, None)
        .await
        .expect("发布失败");
    assert_eq!(
        policy::targets_of(&db, &created.id)
            .await
            .expect("查失败")
            .len(),
        1
    );

    // 新服务带同样标签：先不重解析，结果不变
    create_service(
        &db,
        &testdb::meta(),
        &ns,
        "pay-2",
        r#"{"team":"pay"}"#,
        None,
    )
    .await
    .expect("建服务失败");
    assert_eq!(
        policy::targets_of(&db, &created.id)
            .await
            .expect("查失败")
            .len(),
        1,
        "不重解析时命中不变"
    );

    // 重解析后命中 2 个
    let count = policy::reparse_namespace(&db, &ns)
        .await
        .expect("重解析失败");
    assert_eq!(count, 1);
    let targets = policy::targets_of(&db, &created.id).await.expect("查失败");
    assert_eq!(targets.len(), 2, "新服务进入标签策略");
    assert!(targets.iter().all(|t| t.matched_by == "label"));
}

/// 前缀匹配是字面量：`order_` 不该命中 `order1`（`_` 在 LIKE 里是通配符）。
#[tokio::test]
async fn prefix_is_literal_not_wildcard() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    for name in ["order_a", "orderXa"] {
        create_service(&db, &testdb::meta(), &ns, name, "{}", None)
            .await
            .expect("建服务失败");
    }
    let created = policy::create(
        &db,
        &testdb::meta(),
        &ns,
        "p",
        "match:\n  type: prefix\n  prefix: order_\ntimeout_ms: 1\n",
    )
    .await
    .expect("建策略失败");
    policy::publish(&db, &testdb::meta(), &created.id, None)
        .await
        .expect("发布失败");
    let targets = policy::targets_of(&db, &created.id).await.expect("查失败");
    assert_eq!(targets.len(), 1, "只命中 order_a，实际: {targets:?}");
    assert_eq!(targets[0].service_name, "order_a");
}

/// 同优先级 + 同具体度 + 目标重叠：拒绝发布，不许运行时靠名字兜底。
#[tokio::test]
async fn same_priority_and_specificity_conflict_is_rejected() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    create_service(&db, &testdb::meta(), &ns, "a-svc", "{}", None)
        .await
        .expect("建服务失败");

    let first = policy::create(&db, &testdb::meta(), &ns, "first", &explicit("a-svc"))
        .await
        .expect("建策略失败");
    policy::publish(&db, &testdb::meta(), &first.id, None)
        .await
        .expect("发布失败");

    // 同样的 priority(10) + 同样的 explicit + 同样的目标
    let second = policy::create(&db, &testdb::meta(), &ns, "second", &explicit("a-svc"))
        .await
        .expect("建策略失败");
    let err = policy::publish(&db, &testdb::meta(), &second.id, None)
        .await
        .unwrap_err();
    assert!(
        matches!(err, policy::Error::TargetConflict(_)),
        "实际: {err:?}"
    );

    // 把优先级调开就放行
    policy::save_draft(
        &db,
        &testdb::meta(),
        &second.id,
        second.draft_rev,
        "priority: 20\nmatch:\n  type: explicit\n  services: [a-svc]\ntimeout_ms: 3000\n",
    )
    .await
    .expect("改草稿失败");
    policy::publish(&db, &testdb::meta(), &second.id, None)
        .await
        .expect("优先级不同应放行");
}

/// 丢弃草稿：恢复成发布态，不写审计。
#[tokio::test]
async fn discard_draft_restores_published_content() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    create_service(&db, &testdb::meta(), &ns, "a-svc", "{}", None)
        .await
        .expect("建服务失败");
    let created = policy::create(&db, &testdb::meta(), &ns, "p", &explicit("a-svc"))
        .await
        .expect("建策略失败");
    policy::publish(&db, &testdb::meta(), &created.id, None)
        .await
        .expect("发布失败");

    policy::save_draft(
        &db,
        &testdb::meta(),
        &created.id,
        created.draft_rev,
        "priority: 10\nmatch:\n  type: explicit\n  services: [a-svc]\ntimeout_ms: 9999\n",
    )
    .await
    .expect("改草稿失败");
    let discarded = policy::discard_draft(&db, &created.id)
        .await
        .expect("丢弃失败");
    assert_eq!(
        discarded.draft_source,
        discarded.value_source.clone().expect("有发布态"),
        "草稿应恢复成发布态"
    );

    // 不写审计
    let records = xdsd_store::audit::list(
        &db,
        &xdsd_store::audit::Filter {
            namespace_id: Some(ns),
            action: Some("policy.discard_draft".to_string()),
            limit: 10,
            ..Default::default()
        },
    )
    .await
    .expect("查审计失败");
    assert!(records.0.is_empty(), "丢弃草稿不该写审计");
}

/// 禁用推进 version 但不推进 published_version；回显用后者。
#[tokio::test]
async fn published_version_ignores_disable() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    create_service(&db, &testdb::meta(), &ns, "a-svc", "{}", None)
        .await
        .expect("建服务失败");
    let created = policy::create(&db, &testdb::meta(), &ns, "p", &explicit("a-svc"))
        .await
        .expect("建策略失败");
    let published = policy::publish(&db, &testdb::meta(), &created.id, None)
        .await
        .expect("发布失败");
    assert_eq!(published.published_version, published.version);

    let disabled = policy::set_disabled(&db, &testdb::meta(), &created.id, true)
        .await
        .expect("禁用失败");
    assert!(disabled.version > published.version, "禁用推进 version");
    assert_eq!(
        disabled.published_version, published.version,
        "published_version 只跟发布/回滚走"
    );
}

/// 空间级合并：按优先级逐字段取第一个，供 xDS 构建直接用。
#[tokio::test]
async fn resolved_namespace_merges_by_priority() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    create_service(&db, &testdb::meta(), &ns, "a-svc", "{}", None)
        .await
        .expect("建服务失败");

    let high = policy::create(
        &db,
        &testdb::meta(),
        &ns,
        "high",
        "priority: 10\nmatch:\n  type: explicit\n  services: [a-svc]\ntimeout_ms: 5000\n",
    )
    .await
    .expect("建策略失败");
    policy::publish(&db, &testdb::meta(), &high.id, None)
        .await
        .expect("发布失败");
    let low = policy::create(
        &db,
        &testdb::meta(),
        &ns,
        "low",
        "priority: 100\nmatch:\n  type: explicit\n  services: [a-svc]\ntimeout_ms: 3000\nretry:\n  attempts: 3\n",
    )
    .await
    .expect("建策略失败");
    policy::publish(&db, &testdb::meta(), &low.id, None)
        .await
        .expect("发布失败");

    let resolved = policy::resolved_namespace(&db, &ns)
        .await
        .expect("合并失败");
    let merged = resolved.get("a-svc").expect("应有 a-svc 的策略");
    assert_eq!(merged.timeout_ms, Some(5000), "同字段取优先级高的");
    assert_eq!(
        merged.retry.as_ref().map(|r| r.attempts),
        Some(3),
        "不同字段从低优先级策略补"
    );
}

/// 软删之后：改草稿、禁用、丢草稿都要报 NotFound，不能"对死人说活话"。
#[tokio::test]
async fn soft_deleted_policy_is_read_only() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    create_service(&db, &testdb::meta(), &ns, "a-svc", "{}", None)
        .await
        .expect("建服务失败");
    let created = policy::create(&db, &testdb::meta(), &ns, "p", &explicit("a-svc"))
        .await
        .expect("建策略失败");
    policy::publish(&db, &testdb::meta(), &created.id, None)
        .await
        .expect("发布失败");
    policy::delete(&db, &testdb::meta(), &created.id)
        .await
        .expect("删除失败");

    let err = policy::save_draft(&db, &testdb::meta(), &created.id, 1, &explicit("a-svc"))
        .await
        .unwrap_err();
    assert!(matches!(err, policy::Error::NotFound), "改草稿: {err:?}");

    let err = policy::set_disabled(&db, &testdb::meta(), &created.id, true)
        .await
        .unwrap_err();
    assert!(matches!(err, policy::Error::NotFound), "禁用: {err:?}");

    let err = policy::discard_draft(&db, &created.id).await.unwrap_err();
    assert!(matches!(err, policy::Error::NotFound), "丢草稿: {err:?}");

    // 回滚仍然可以从删除态恢复——这是设计上的唯一出口
    let versions = policy::list_versions(&db, &created.id)
        .await
        .expect("查历史失败");
    let published = versions
        .iter()
        .find(|one| one.change_kind == "publish")
        .expect("应有发布版本");
    let restored = policy::rollback(&db, &testdb::meta(), &created.id, published.version)
        .await
        .expect("回滚恢复失败");
    assert!(restored.deleted_at.is_none());
}
