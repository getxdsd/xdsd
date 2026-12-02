//! 业务配置与版本历史的行为验证。
//!
//! 需要真实 PostgreSQL：
//! ```sh
//! DATABASE_URL=postgres://xdsd:xdsd@127.0.0.1:5432/xdsd-test cargo test -p xdsd-store
//! ```

mod testdb;

use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use xdsd_store::config;

const DRAFT: &str = "timeout_ms: 15000\n";

fn unique_key() -> String {
    let hex = uuid::Uuid::now_v7().simple().to_string();
    format!("c-{}", &hex[hex.len() - 10..])
}

/// YAML 原文 → 语义 JSON。业务配置只存原文，断言语义时在测试侧解析。
fn parse_yaml(text: &str) -> serde_json::Value {
    xdsd_core::yaml::parse_loose(text).expect("YAML 应能解析")
}

/// 从库里取一个相对当前时刻的 RFC3339 时间戳（构造「未来 / 过去」用）。
async fn stamp(db: &xdsd_store::Db, offset: &str) -> String {
    let stmt = Statement::from_string(
        DbBackend::Postgres,
        format!(
            r#"SELECT to_char((now() {offset}) AT TIME ZONE 'UTC',
                              'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "at""#
        ),
    );
    let row = db
        .query_one_raw(stmt)
        .await
        .expect("取时间失败")
        .expect("必有结果");
    row.try_get("", "at").expect("读时间失败")
}

async fn new_namespace(db: &DatabaseConnection) -> String {
    xdsd_store::namespace::create(
        db,
        &testdb::meta(),
        &format!("t-{}", unique_key()),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败")
    .id
}

/// 建一个空间 + 一条配置，返回 `(ns_id, config_id)`。
async fn fixture(db: &DatabaseConnection) -> (String, String) {
    let ns_id = new_namespace(db).await;
    let record = config::create(
        db,
        &testdb::meta(),
        &ns_id,
        &testdb::doc(&unique_key(), DRAFT),
        None,
        None,
    )
    .await
    .expect("建配置失败");
    (ns_id, record.id)
}

#[tokio::test]
async fn create_writes_first_version_and_is_effective_immediately() {
    let db = testdb::db().await;
    let ns_id = new_namespace(&db).await;
    let key = unique_key();
    let record = config::create(
        &db,
        &testdb::meta(),
        &ns_id,
        &testdb::doc(&key, DRAFT),
        None,
        None,
    )
    .await
    .expect("建配置失败");

    assert_eq!(
        record.source,
        testdb::doc(&key, DRAFT),
        "写入即生效：source 是用户输入的原文（含根键），一字不改"
    );
    assert_eq!(record.rev, 1, "首个版本修订号为 1");
    assert!(!record.pending, "默认立即生效");
    assert!(!record.expired);

    // 建的同时就写了一行版本历史
    let versions = config::list_versions(&db, &record.id)
        .await
        .expect("查历史失败");
    assert_eq!(versions.len(), 1, "创建即产生首个版本");
    assert_eq!(
        versions[0].source,
        testdb::doc(&key, DRAFT),
        "版本历史存的也是原文"
    );
    assert_eq!(versions[0].rolled_back_from, None);

    // 立即生效 = 在生效集合里
    let effective = config::list_effective(&db, &ns_id)
        .await
        .expect("读生效集合失败");
    assert!(effective.iter().any(|one| one.id == record.id));
}

#[tokio::test]
async fn duplicate_key_rejected() {
    let db = testdb::db().await;
    let ns_id = new_namespace(&db).await;
    let key = unique_key();
    config::create(
        &db,
        &testdb::meta(),
        &ns_id,
        &testdb::doc(&key, DRAFT),
        None,
        None,
    )
    .await
    .expect("首次创建失败");
    let err = config::create(
        &db,
        &testdb::meta(),
        &ns_id,
        &testdb::doc(&key, DRAFT),
        None,
        None,
    )
    .await
    .expect_err("同 key 应被拒");
    assert!(matches!(err, config::Error::DuplicateKey), "实际: {err:?}");
}

#[tokio::test]
async fn invalid_key_and_missing_namespace_rejected() {
    let db = testdb::db().await;
    let ns_id = new_namespace(&db).await;
    // 根键名不合规：报 InvalidContent 并指出是哪个键（不再是独立的 InvalidKey）
    let err = config::create(
        &db,
        &testdb::meta(),
        &ns_id,
        &testdb::doc(&"bad key", DRAFT),
        None,
        None,
    )
    .await
    .expect_err("非法根键应被拒");
    assert!(
        matches!(&err, config::Error::InvalidContent(reason) if reason.contains("bad key")),
        "实际: {err:?}"
    );

    let missing_ns = uuid::Uuid::now_v7().to_string();
    let err = config::create(
        &db,
        &testdb::meta(),
        &missing_ns,
        &testdb::doc(&unique_key(), DRAFT),
        None,
        None,
    )
    .await
    .expect_err("不存在的空间应被拒");
    assert!(matches!(err, config::Error::NamespaceNotFound));
}

#[tokio::test]
async fn list_orders_by_key() {
    let db = testdb::db().await;
    let ns_id = new_namespace(&db).await;
    for key in ["b", "a"] {
        config::create(
            &db,
            &testdb::meta(),
            &ns_id,
            &testdb::doc(&format!("{key}-{}", unique_key()), DRAFT),
            None,
            None,
        )
        .await
        .expect("建配置失败");
    }
    let all = config::list(&db, &ns_id).await.expect("列表失败");
    assert_eq!(all.len(), 2);
    assert!(all[0].key < all[1].key, "按 key 排序");
}

/// key 可改，且改 key 会同步改掉引用它的组合成员。
///
/// 不同步的话组合会静默少一段内容（合并时按缺失跳过），排查起来极难。
#[tokio::test]
async fn rename_key_updates_combined_refs() {
    let db = testdb::db().await;
    let ns_id = new_namespace(&db).await;
    let old_key = unique_key();
    let new_key = format!("{}-renamed", old_key);

    let created = config::create(
        &db,
        &testdb::meta(),
        &ns_id,
        &testdb::doc(&old_key, DRAFT),
        None,
        None,
    )
    .await
    .expect("建配置失败");

    xdsd_store::combined::create(
        &db,
        &testdb::meta(),
        &ns_id,
        &unique_key(),
        &[old_key.as_str()],
        1,
    )
    .await
    .expect("建组合失败");

    let updated = config::update(
        &db,
        &testdb::meta(),
        &created.id,
        created.rev,
        &testdb::doc(&new_key, "timeout_ms: 9000\n"),
    )
    .await
    .expect("改名失败");

    assert_eq!(updated.key, new_key, "key 应被改成新值");

    // 引用跟着改：combined_refs 里已经没有旧 key，只剩新的
    let rows = db
        .query_all_raw(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            r#"SELECT "member_key"::text AS "member_key"
                 FROM "xdsd"."combined_refs"
                WHERE "namespace_id" = $1::uuid"#,
            [ns_id.clone().into()],
        ))
        .await
        .expect("查引用");
    let keys: Vec<String> = rows
        .iter()
        .map(|row| row.try_get::<String>("", "member_key").expect("member_key"))
        .collect();
    assert!(keys.contains(&new_key), "引用应改成新 key：{keys:?}");
    assert!(!keys.contains(&old_key), "旧 key 不应残留：{keys:?}");
}

/// 改成已存在的 key 要被拒（同空间唯一）。
#[tokio::test]
async fn rename_to_existing_key_is_rejected() {
    let db = testdb::db().await;
    let ns_id = new_namespace(&db).await;
    let first = config::create(
        &db,
        &testdb::meta(),
        &ns_id,
        &testdb::doc(&unique_key(), DRAFT),
        None,
        None,
    )
    .await
    .expect("建配置失败");
    let second_key = unique_key();
    config::create(
        &db,
        &testdb::meta(),
        &ns_id,
        &testdb::doc(&second_key, DRAFT),
        None,
        None,
    )
    .await
    .expect("建配置失败");

    let err = config::update(
        &db,
        &testdb::meta(),
        &first.id,
        first.rev,
        &testdb::doc(&second_key, "timeout_ms: 1\n"),
    )
    .await
    .expect_err("重复 key 应被拒");
    assert!(matches!(err, config::Error::DuplicateKey), "{err}");
}

/// 写入即生效：每次更新推一个 rev、写一行版本，内容立刻对使用侧可见。
#[tokio::test]
async fn update_takes_effect_immediately_and_records_version() {
    let db = testdb::db().await;
    let ns_id = new_namespace(&db).await;
    let key = unique_key();
    let created = config::create(
        &db,
        &testdb::meta(),
        &ns_id,
        &testdb::doc(&key, DRAFT),
        None,
        None,
    )
    .await
    .expect("建配置失败");

    let updated = config::update(
        &db,
        &testdb::meta(),
        &created.id,
        created.rev,
        &testdb::doc(&key, "timeout_ms: 5000\n"),
    )
    .await
    .expect("更新失败");
    assert_eq!(updated.rev, created.rev + 1);
    assert_eq!(
        parse_yaml(&updated.source),
        serde_json::json!({ key.clone(): { "timeout_ms": 5000 } }),
        "更新直接改变当前值，没有草稿层"
    );

    let versions = config::list_versions(&db, &created.id)
        .await
        .expect("查历史失败");
    assert_eq!(versions.len(), 2, "每次写入都留一行历史");
    assert!(versions[0].version > versions[1].version, "新版本号更大");
    assert_eq!(versions[0].source, updated.source);
}

/// rev 不匹配：拒绝且内容不变。
#[tokio::test]
async fn update_with_stale_rev_is_rejected() {
    let db = testdb::db().await;
    let (_, config_id) = fixture(&db).await;
    let created = config::get(&db, &config_id)
        .await
        .expect("查询失败")
        .expect("应存在");

    config::update(
        &db,
        &testdb::meta(),
        &config_id,
        created.rev,
        &testdb::doc(&created.key, "timeout_ms: 1\n"),
    )
    .await
    .expect("首次更新失败");
    let err = config::update(
        &db,
        &testdb::meta(),
        &config_id,
        created.rev,
        &testdb::doc(&created.key, "timeout_ms: 2\n"),
    )
    .await
    .expect_err("旧 rev 应被拒");
    assert!(matches!(err, config::Error::RevConflict), "实际: {err:?}");

    let after = config::get(&db, &config_id)
        .await
        .expect("查询失败")
        .expect("应存在");
    assert_eq!(
        parse_yaml(&after.source),
        serde_json::json!({ created.key.clone(): { "timeout_ms": 1 } }),
        "冲突的更新不能改动内容"
    );
    assert_eq!(after.rev, created.rev + 1);
}

#[tokio::test]
async fn update_missing_config_not_found() {
    let db = testdb::db().await;
    let missing = uuid::Uuid::now_v7().to_string();
    let err = config::update(
        &db,
        &testdb::meta(),
        &missing,
        1,
        &testdb::doc(&"whatever", DRAFT),
    )
    .await
    .expect_err("应报 NotFound");
    assert!(matches!(err, config::Error::NotFound));
}

#[tokio::test]
async fn delete_removes_config_and_versions() {
    let db = testdb::db().await;
    let (_, config_id) = fixture(&db).await;
    config::delete(&db, &testdb::meta(), &config_id)
        .await
        .expect("删除失败");
    assert!(
        config::get(&db, &config_id)
            .await
            .expect("查询失败")
            .is_none()
    );
    assert!(
        config::list_versions(&db, &config_id)
            .await
            .expect("查历史失败")
            .is_empty(),
        "版本历史随配置级联删除"
    );
}

#[tokio::test]
async fn delete_missing_config_not_found() {
    let db = testdb::db().await;
    let missing = uuid::Uuid::now_v7().to_string();
    let err = config::delete(&db, &testdb::meta(), &missing)
        .await
        .expect_err("应报 NotFound");
    assert!(matches!(err, config::Error::NotFound));
}

/// 定时生效：`published_at` 在未来时对使用侧隐身，到点前不进生效集合。
#[tokio::test]
async fn future_published_at_hides_from_effective() {
    let db = testdb::db().await;
    let ns_id = new_namespace(&db).await;
    let future = stamp(&db, "+ interval '1 hour'").await;
    let record = config::create(
        &db,
        &testdb::meta(),
        &ns_id,
        &testdb::doc(&unique_key(), DRAFT),
        Some(&future),
        None,
    )
    .await
    .expect("建定时生效配置失败");

    assert!(record.pending, "未到生效时刻应标记 pending");
    assert_eq!(record.published_at, future);
    let effective = config::list_effective(&db, &ns_id)
        .await
        .expect("读生效集合失败");
    assert!(
        !effective.iter().any(|one| one.id == record.id),
        "定时生效的配置此刻不该对使用侧可见"
    );
    // 管理面仍然看得见
    let all = config::list(&db, &ns_id).await.expect("读列表失败");
    assert!(all.iter().any(|one| one.id == record.id));

    // 把时间改到刚才 → 立刻生效
    let now = stamp(&db, "").await;
    let live = config::set_window(&db, &testdb::meta(), &record.id, Some(&now), None)
        .await
        .expect("设置窗口失败");
    assert!(!live.pending);
    let effective = config::list_effective(&db, &ns_id)
        .await
        .expect("读生效集合失败");
    assert!(effective.iter().any(|one| one.id == record.id));
}

/// 到期后：生效集合看不到，管理列表仍能看到并标注——**行不删**，续期即恢复。
#[tokio::test]
async fn expiry_hides_from_effective_but_keeps_row() {
    let db = testdb::db().await;
    let (ns_id, config_id) = fixture(&db).await;

    let future = stamp(&db, "+ interval '1 hour'").await;
    let with_expiry = config::set_window(&db, &testdb::meta(), &config_id, None, Some(&future))
        .await
        .expect("设置过期失败");
    assert_eq!(with_expiry.expires_at.as_deref(), Some(future.as_str()));
    assert!(!with_expiry.expired);

    // 直接把时间推到过去，模拟「到点了」
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."configs" SET "expires_at" = now() - interval '1 minute'
            WHERE "id" = $1::uuid"#,
        [config_id.clone().into()],
    ))
    .await
    .expect("改成已过期失败");

    let effective = config::list_effective(&db, &ns_id).await.expect("读失败");
    assert!(
        !effective.iter().any(|one| one.id == config_id),
        "到期后不应出现在生效集合里"
    );
    let all = config::list(&db, &ns_id).await.expect("读失败");
    let mine = all.iter().find(|one| one.id == config_id).expect("应还在");
    assert!(mine.expired, "管理面应标注已过期");

    // 续期后立刻恢复，行从未被删
    let future = stamp(&db, "+ interval '2 hours'").await;
    let renewed = config::set_window(&db, &testdb::meta(), &config_id, None, Some(&future))
        .await
        .expect("续期失败");
    assert!(!renewed.expired);
    let effective = config::list_effective(&db, &ns_id).await.expect("读失败");
    assert!(effective.iter().any(|one| one.id == config_id));
}

/// 过期时间**允许设在过去**（等于「立刻下线但保留记录」）；格式非法仍要报出来。
#[tokio::test]
async fn expiry_accepts_past_and_rejects_malformed() {
    let db = testdb::db().await;
    let (_, config_id) = fixture(&db).await;

    // 过去时刻是合法输入：设完立刻就是「已过期」
    let past = stamp(&db, "- interval '1 hour'").await;
    let record = config::set_window(&db, &testdb::meta(), &config_id, None, Some(&past))
        .await
        .expect("过去的时刻应当允许");
    assert!(record.expired, "设成过去应当立刻过期");

    // 建配置时同样允许——「先建好、立刻下线」是真实用法
    let ns_id = new_namespace(&db).await;
    let created = config::create(
        &db,
        &testdb::meta(),
        &ns_id,
        &testdb::doc(&format!("past-{}", unique_key()), DRAFT),
        None,
        Some(&past),
    )
    .await
    .expect("建配置带过去的过期时间应当允许");
    assert!(created.expired);

    // 格式非法仍然要报 `InvalidExpiry`，而不是留到 INSERT 变成 500
    let err = config::set_window(&db, &testdb::meta(), &config_id, None, Some("not-a-time"))
        .await
        .expect_err("非法格式应被拒");
    assert!(matches!(err, config::Error::InvalidExpiry), "实际: {err:?}");
}

/// 回滚 = 用历史内容覆盖当前值：新版本号、旧记录不动。
#[tokio::test]
async fn rollback_restores_history_content() {
    let db = testdb::db().await;
    let (ns_id, config_id) = fixture(&db).await;

    let first = config::get(&db, &config_id)
        .await
        .expect("查询失败")
        .expect("应存在");
    let first_version = config::list_versions(&db, &config_id)
        .await
        .expect("查历史失败")[0]
        .version;

    config::update(
        &db,
        &testdb::meta(),
        &config_id,
        first.rev,
        &testdb::doc(&first.key, "timeout_ms: 20000\n"),
    )
    .await
    .expect("更新失败");

    let rolled = config::rollback(&db, &testdb::meta(), &config_id, first_version)
        .await
        .expect("回滚失败");
    assert_eq!(
        parse_yaml(&rolled.source),
        serde_json::json!({ first.key.clone(): { "timeout_ms": 15000 } }),
        "当前值必须回到历史版本"
    );
    assert_eq!(rolled.rev, first.rev + 2, "回滚也是一次写入，rev 继续加");

    let versions = config::list_versions(&db, &config_id)
        .await
        .expect("查历史失败");
    assert_eq!(versions.len(), 3, "回滚新增一行，不是覆盖");
    assert_eq!(
        versions[0].rolled_back_from,
        Some(first_version),
        "最新一行应记明从哪一版回滚来"
    );
    assert!(
        versions[0].version > versions[1].version,
        "回滚必须分配更大的版本号，不能篡改历史"
    );
    assert_eq!(
        versions[0].source, versions[2].source,
        "回滚后的内容与目标历史版本一致"
    );
    assert_eq!(versions[2].version, first_version);
    assert_eq!(versions[2].rolled_back_from, None);

    // 审计：config.rollback 一条
    let records = xdsd_store::audit::list(
        &db,
        &xdsd_store::audit::Filter {
            namespace_id: Some(ns_id),
            action: Some("config.rollback".to_string()),
            limit: 10,
            ..Default::default()
        },
    )
    .await
    .expect("查审计失败");
    assert_eq!(records.0.len(), 1, "回滚必须落审计");
    assert_eq!(records.0[0].resource_key, config_id);
}

#[tokio::test]
async fn rollback_unknown_version_is_not_found() {
    let db = testdb::db().await;
    let (_, config_id) = fixture(&db).await;
    let before = config::get(&db, &config_id)
        .await
        .expect("查询失败")
        .expect("应存在");
    let err = config::rollback(&db, &testdb::meta(), &config_id, 1)
        .await
        .expect_err("不存在的版本应被拒");
    assert!(matches!(err, config::Error::NotFound), "实际: {err:?}");
    let after = config::get(&db, &config_id)
        .await
        .expect("查询失败")
        .expect("应存在");
    assert_eq!(before.source, after.source, "失败的回滚不能改状态");
    assert_eq!(before.rev, after.rev);
}
