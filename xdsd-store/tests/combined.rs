//! 组合配置表的行为验证：直接生效无草稿、成员按 key 引用、禁用语义、
//! base 删除后引用悬空。
//!
//! 需要真实 PostgreSQL：
//! ```sh
//! DATABASE_URL=postgres://xdsd:xdsd@127.0.0.1:5432/xdsd-test cargo test -p xdsd-store
//! ```

mod testdb;
use std::time::{SystemTime, UNIX_EPOCH};

use sea_orm::DatabaseConnection;
use xdsd_store::{combined, config};

/// 严格递增的临时 key。纳秒时间戳在 macOS 上分辨率不够，连续两次调用会拿到
/// 同一个值，所以再拼一个进程内自增序号兜底。
/// 断言成员时只看 key：状态是派生信息，另有专门用例覆盖。
fn keys(members: &[xdsd_store::combined::Member]) -> Vec<&str> {
    members.iter().map(|member| member.key.as_str()).collect()
}

fn unique_key() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("系统时间异常")
        .as_nanos();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("cmb-{nanos}-{seq:04}")
}

const VERSION: i64 = 1_774_500_000_010_000;

async fn fixture(db: &DatabaseConnection) -> String {
    let ns = xdsd_store::namespace::create(
        db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &format!("t-{}", unique_key()),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");
    ns.id
}

#[tokio::test]
async fn create_then_find_members_ordered() {
    let db = testdb::db().await;
    let ns_id = fixture(&db).await;
    let key = unique_key();

    let created = combined::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &ns_id,
        &key,
        &["beta", "alpha"],
        VERSION,
    )
    .await
    .expect("建组合失败");
    assert_eq!(created.key, key);
    assert_eq!(created.version, VERSION);
    assert_eq!(created.rev, 1);
    assert_eq!(created.disabled_at, None);
    assert_eq!(
        keys(&created.members),
        vec!["beta", "alpha"],
        "成员按传入顺序保存"
    );

    let found = combined::find(&db, &ns_id, &key)
        .await
        .expect("查询失败")
        .expect("应能按 key 找到");
    assert_eq!(found.id, created.id);
    assert_eq!(keys(&found.members), vec!["beta", "alpha"]);

    let got = combined::get(&db, &created.id).await.expect("查询失败");
    assert_eq!(
        got.as_ref().map(|r| keys(&r.members)),
        Some(vec!["beta", "alpha"])
    );

    // 允许与 base 配置同名：两条独立记录
    config::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &ns_id,
        &testdb::doc(&key, "timeout_ms: 0\n"),
        None,
        None,
    )
    .await
    .expect("同名 base 配置应能创建");
    assert!(
        combined::find(&db, &ns_id, &key)
            .await
            .expect("查询失败")
            .is_some(),
        "同名并存互不影响"
    );
}

#[tokio::test]
async fn duplicate_and_invalid_members_rejected() {
    let db = testdb::db().await;
    let ns_id = fixture(&db).await;
    let key = unique_key();

    let dup = combined::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &ns_id,
        &key,
        &["a", "a"],
        VERSION,
    )
    .await
    .expect_err("重复成员应被拒绝");
    assert!(matches!(dup, combined::Error::InvalidMembers));

    let bad = combined::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &ns_id,
        &key,
        &["a/b"],
        VERSION,
    )
    .await
    .expect_err("含 / 的成员应被拒绝");
    assert!(matches!(bad, combined::Error::InvalidMembers));

    let bad_key = combined::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &ns_id,
        "a@b",
        &[],
        VERSION,
    )
    .await
    .expect_err("不合规 key 应被拒绝");
    assert!(matches!(bad_key, combined::Error::InvalidKey));

    let missing_ns = uuid::Uuid::now_v7().to_string();
    let ns = combined::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &missing_ns,
        &unique_key(),
        &[],
        VERSION,
    )
    .await
    .expect_err("不存在的空间应被拒绝");
    assert!(matches!(ns, combined::Error::NamespaceNotFound));
}

#[tokio::test]
async fn empty_members_allowed() {
    let db = testdb::db().await;
    let ns_id = fixture(&db).await;

    let created = combined::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &ns_id,
        &unique_key(),
        &[],
        VERSION,
    )
    .await
    .expect("空成员列表应允许");
    assert!(created.members.is_empty());
}

#[tokio::test]
async fn update_replaces_members_with_rev_lock() {
    let db = testdb::db().await;
    let ns_id = fixture(&db).await;
    let key = unique_key();
    let created = combined::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &ns_id,
        &key,
        &["a", "b"],
        VERSION,
    )
    .await
    .expect("建组合失败");

    // rev 不匹配：拒绝且不产生任何变更
    let conflict = combined::update(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &created.id,
        created.rev + 10,
        &created.key,
        &["c"],
        VERSION + 1,
    )
    .await
    .expect_err("rev 不匹配应被拒绝");
    assert!(matches!(conflict, combined::Error::RevConflict));
    let unchanged = combined::get(&db, &created.id)
        .await
        .expect("查询失败")
        .expect("组合应仍在");
    assert_eq!(
        keys(&unchanged.members),
        vec!["a", "b"],
        "冲突的事务不能改动成员"
    );
    assert_eq!(unchanged.rev, 1);

    // rev 匹配：整体替换成员、推进 rev 与 version
    let updated = combined::update(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &created.id,
        created.rev,
        &created.key,
        &["c", "a"],
        VERSION + 1,
    )
    .await
    .expect("更新失败");
    assert_eq!(keys(&updated.members), vec!["c", "a"]);
    assert_eq!(updated.rev, 2);
    assert_eq!(updated.version, VERSION + 1);

    // 更新为空列表也合法
    let emptied = combined::update(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &created.id,
        updated.rev,
        &created.key,
        &[],
        VERSION + 2,
    )
    .await
    .expect("清空成员失败");
    assert!(emptied.members.is_empty());
    assert_eq!(emptied.rev, 3);

    let missing = combined::update(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &uuid::Uuid::now_v7().to_string(),
        1,
        "whatever",
        &[],
        VERSION,
    )
    .await
    .expect_err("应报 NotFound");
    assert!(matches!(missing, combined::Error::NotFound));
}

/// 两个客户端以相同 rev 并发提交不同成员：必须恰好一个成功、另一个收到
/// `RevConflict`，且库里留下的是赢家的成员——败者不能静默覆盖。
///
/// 走到 UPDATE 的 rev 条件判定（SELECT 检查与 UPDATE 之间的 CAS 窗口）才算
/// 覆盖到修复点；若一方在 SELECT 阶段就发现 rev 变了，同样是 `RevConflict`，
/// 终态断言不变。
#[tokio::test]
async fn concurrent_updates_same_rev_exactly_one_wins() {
    let db = testdb::db().await;
    let ns_id = fixture(&db).await;
    let key = unique_key();
    let created = combined::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &ns_id,
        &key,
        &["a"],
        VERSION,
    )
    .await
    .expect("建组合失败");

    let meta = xdsd_store::audit::Meta {
        actor: "test@xdsd.test".into(),
        client_ip: None,
    };
    let id = created.id.clone();
    let (first, second) = tokio::join!(
        combined::update(&db, &meta, &id, created.rev, &key, &["x", "y"], VERSION + 1),
        combined::update(&db, &meta, &id, created.rev, &key, &["z"], VERSION + 2),
    );

    let winners = [&first, &second].iter().filter(|r| r.is_ok()).count();
    assert_eq!(winners, 1, "同 rev 并发提交必须恰好一个成功");
    let conflicts = [&first, &second]
        .iter()
        .filter(|r| matches!(r, Err(combined::Error::RevConflict)))
        .count();
    assert_eq!(
        conflicts, 1,
        "另一个必须收到 RevConflict（实际：{first:?} / {second:?}）"
    );

    // 败者不能留下任何痕迹：成员是赢家写的其中一个，rev 只推了一次
    let after = combined::get(&db, &id)
        .await
        .expect("查询失败")
        .expect("组合应仍在");
    assert_eq!(after.rev, created.rev + 1, "rev 只应推进一步");
    let member_keys = keys(&after.members);
    assert!(
        member_keys == vec!["x", "y"] || member_keys == vec!["z"],
        "成员必须是赢家的写入，得到 {member_keys:?}"
    );
}

#[tokio::test]
async fn set_disabled_toggles_visibility_flag() {
    let db = testdb::db().await;
    let ns_id = fixture(&db).await;
    let created = combined::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &ns_id,
        &unique_key(),
        &["a"],
        VERSION,
    )
    .await
    .expect("建组合失败");

    let disabled = combined::set_disabled(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &created.id,
        true,
        VERSION + 1,
    )
    .await
    .expect("禁用失败");
    assert!(disabled.disabled_at.is_some());
    assert_eq!(disabled.rev, 2, "禁用也是一次编辑，推进 rev");
    assert_eq!(disabled.version, VERSION + 1);

    let enabled = combined::set_disabled(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &created.id,
        false,
        VERSION + 2,
    )
    .await
    .expect("启用失败");
    assert_eq!(enabled.disabled_at, None);
    assert_eq!(enabled.rev, 3);

    // 列表不过滤禁用项，由 disabled_at 区分
    let all = combined::list(&db, &ns_id).await.expect("列表失败");
    assert_eq!(all.len(), 1);
}

#[tokio::test]
async fn base_deletion_leaves_refs_dangling() {
    let db = testdb::db().await;
    let ns_id = fixture(&db).await;
    let member_key = unique_key();
    // 建一个被引用的 base 配置
    let base = config::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &ns_id,
        &testdb::doc(&member_key, "timeout_ms: 0\n"),
        None,
        None,
    )
    .await
    .expect("建 base 配置失败");
    let created = combined::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &ns_id,
        &unique_key(),
        &[&member_key],
        VERSION,
    )
    .await
    .expect("建组合失败");

    // base 直接删除：组合原样保留，引用悬空（合并层按缺失跳过）
    config::delete(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &base.id,
    )
    .await
    .expect("删除 base 失败");
    let after = combined::get(&db, &created.id)
        .await
        .expect("查询失败")
        .expect("组合不应随 base 删除");
    assert_eq!(
        keys(&after.members),
        vec![member_key],
        "引用按 key 保留，悬空不清理"
    );
}

#[tokio::test]
async fn delete_removes_combined_and_refs() {
    let db = testdb::db().await;
    let ns_id = fixture(&db).await;
    let created = combined::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &ns_id,
        &unique_key(),
        &["a", "b"],
        VERSION,
    )
    .await
    .expect("建组合失败");

    combined::delete(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &created.id,
    )
    .await
    .expect("删除失败");
    assert!(
        combined::get(&db, &created.id)
            .await
            .expect("查询失败")
            .is_none()
    );
    assert!(
        combined::list(&db, &ns_id)
            .await
            .expect("列表失败")
            .is_empty()
    );

    let missing = combined::delete(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &uuid::Uuid::now_v7().to_string(),
    )
    .await
    .expect_err("应报 NotFound");
    assert!(matches!(missing, combined::Error::NotFound));
}

#[tokio::test]
async fn list_orders_by_key_and_groups_members() {
    let db = testdb::db().await;
    let ns_id = fixture(&db).await;
    let ka = unique_key();
    let kb = unique_key();
    assert!(ka < kb, "unique_key 单调递增，a 应排前");
    combined::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &ns_id,
        &kb,
        &["x"],
        VERSION,
    )
    .await
    .expect("建组合失败");
    combined::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &ns_id,
        &ka,
        &["p", "q", "r"],
        VERSION,
    )
    .await
    .expect("建组合失败");

    let all = combined::list(&db, &ns_id).await.expect("列表失败");
    assert_eq!(all.len(), 2);
    assert_eq!(all[0].key, ka);
    assert_eq!(
        keys(&all[0].members),
        vec!["p", "q", "r"],
        "成员按 position 分组"
    );
    assert_eq!(all[1].key, kb);
    assert_eq!(keys(&all[1].members), vec!["x"]);
}

/// 成员过期：**行不删**，只在读取时标成 `Expired`，合并层据此跳过。
#[tokio::test]
async fn expired_member_is_marked_and_kept() {
    use sea_orm::{ConnectionTrait, DbBackend, Statement};
    let db = testdb::db().await;
    // 空间名上限 32 字符，`unique_key()` 已经 25+，不能再加前缀
    let ns_name: String = unique_key().chars().take(24).collect();
    let ns = xdsd_store::namespace::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &ns_name,
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");
    let meta = xdsd_store::audit::Meta {
        actor: "test@xdsd.test".into(),
        client_ip: None,
    };
    let a = unique_key();
    let b = unique_key();
    for key in [&a, &b] {
        config::create(
            &db,
            &meta,
            &ns.id,
            &testdb::doc(&key, "timeout_ms: 1000\n"),
            None,
            None,
        )
        .await
        .expect("建 base 失败");
    }
    let combined = combined::create(&db, &meta, &ns.id, &unique_key(), &[&a, &b], 1)
        .await
        .expect("建组合失败");

    // 初始两个都 Active
    assert_eq!(
        combined.members.iter().map(|m| m.state).collect::<Vec<_>>(),
        vec![combined::MemberState::Active, combined::MemberState::Active]
    );

    // 把 a 推到过期；删掉 b
    db.execute_raw(Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."configs" SET "expires_at" = now() - interval '1 minute'
            WHERE "namespace_id" = $1::uuid AND "key" = $2"#,
        [ns.id.clone().into(), a.clone().into()],
    ))
    .await
    .expect("改过期失败");
    let b_id = config::find(&db, &ns.id, &b)
        .await
        .expect("查询失败")
        .expect("b 应存在")
        .id;
    config::delete(&db, &meta, &b_id)
        .await
        .expect("删 base 失败");

    let after = combined::get(&db, &combined.id)
        .await
        .expect("查询失败")
        .expect("组合应还在");
    assert_eq!(
        after.members.len(),
        2,
        "过期与缺失的引用都保留在列表里，管理面才看得见"
    );
    assert_eq!(after.members[0].key, a);
    assert_eq!(
        after.members[0].state,
        combined::MemberState::Expired,
        "过期的成员应标为 Expired（行还在）"
    );
    assert_eq!(after.members[1].key, b);
    assert_eq!(
        after.members[1].state,
        combined::MemberState::Missing,
        "被删的成员应标为 Missing"
    );

    // base 行没被清掉：续期就能恢复
    assert!(
        config::find(&db, &ns.id, &a)
            .await
            .expect("查询失败")
            .is_some(),
        "过期不等于删除，行必须还在"
    );
}

#[tokio::test]
async fn member_key_matches_case_insensitively() {
    let db = testdb::db().await;
    let ns_id = fixture(&db).await;
    let meta = xdsd_store::audit::Meta {
        actor: "test@xdsd.test".into(),
        client_ip: None,
    };

    // base 配置用混合大小写 key 落库
    config::create(
        &db,
        &meta,
        &ns_id,
        &testdb::doc(&"Alpha", "timeout_ms: 7\n"),
        None,
        None,
    )
    .await
    .expect("建 base 失败");

    // 成员引用用不同大小写写法，citext 比对应能命中
    let sources = combined::member_sources(&db, &ns_id, &["alpha", "ALPHA", "no-such"])
        .await
        .expect("取成员内容失败");
    assert_eq!(sources.len(), 1, "两种写法命中的是同一条 base");
    assert_eq!(sources[0].0, "Alpha", "返回 base 的原始大小写");
    assert!(sources[0].1.contains("timeout_ms"));

    // 成员列表大小写变体视为重复
    let err = combined::create(&db, &meta, &ns_id, &unique_key(), &["app", "APP"], VERSION)
        .await
        .expect_err("大小写变体成员应视为重复");
    assert!(matches!(err, combined::Error::InvalidMembers));
}

/// 组合也能改名：key 是可编辑的，改完 rev 与 version 一起推进。
#[tokio::test]
async fn rename_combined_key() {
    let db = testdb::db().await;
    let ns_id = fixture(&db).await;
    let old_key = unique_key();
    let new_key = format!("{}-renamed", old_key);

    let created = combined::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &ns_id,
        &old_key,
        &["a"],
        VERSION,
    )
    .await
    .expect("建组合失败");

    let renamed = combined::update(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &created.id,
        created.rev,
        &new_key,
        &["a"],
        VERSION + 1,
    )
    .await
    .expect("改名失败");

    assert_eq!(renamed.key, new_key);
    assert_eq!(renamed.rev, created.rev + 1);
    // 旧 key 不再指向这一行
    let by_old = combined::find(&db, &ns_id, &old_key)
        .await
        .expect("查询失败");
    assert!(by_old.is_none(), "旧 key 应查不到");
    let by_new = combined::find(&db, &ns_id, &new_key)
        .await
        .expect("查询失败")
        .expect("新 key 应能查到");
    assert_eq!(by_new.id, created.id);
}
