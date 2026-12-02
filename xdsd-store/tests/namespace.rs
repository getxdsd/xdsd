//! 空间 CRUD 的行为验证。需要真实 PostgreSQL：
//!
//! ```sh
//! DATABASE_URL=postgres://xdsd:xdsd@127.0.0.1:5432/xdsd-test cargo test -p xdsd-store
//! ```

mod testdb;

use xdsd_core::namespace::Status;
use xdsd_store::namespace;

fn test_meta() -> xdsd_store::audit::Meta {
    xdsd_store::audit::Meta {
        actor: "test@xdsd.test".into(),
        client_ip: None,
    }
}

#[tokio::test]
async fn create_then_get() {
    let db = testdb::db().await;
    let name = testdb::unique("t");

    let created = namespace::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &name,
        Some("tag=a"),
        Some(r#"{"instances":10}"#),
        None,
    )
    .await
    .expect("建空间失败");
    assert_eq!(created.name, name);
    assert_eq!(created.status, Status::Active);
    assert_eq!(created.selector.as_deref(), Some("tag=a"));
    assert_eq!(created.quota_json.as_deref(), Some(r#"{"instances": 10}"#));
    assert_eq!(created.version, 0);

    let fetched = namespace::get(&db, &created.id)
        .await
        .expect("取空间失败")
        .expect("空间应当存在");
    assert_eq!(fetched, created);

    namespace::delete(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &created.id,
    )
    .await
    .expect("清理失败");
}

#[tokio::test]
async fn update_name_and_selector() {
    let db = testdb::db().await;
    let name = testdb::unique("t");
    let created = namespace::create(&db, &test_meta(), &name, Some("tag=a"), None, None)
        .await
        .expect("建空间失败");

    let new_name = testdb::unique("t");
    let updated = namespace::update(
        &db,
        &test_meta(),
        &created.id,
        Some(&new_name),
        Some("env=prod,team=infra"),
    )
    .await
    .expect("更新名称和选择器失败");
    assert_eq!(updated.name, new_name);
    assert_eq!(updated.selector.as_deref(), Some("env=prod,team=infra"));

    // 只改 selector，名称保持；空串表示清空
    let cleared = namespace::update(&db, &test_meta(), &created.id, None, Some(""))
        .await
        .expect("清空选择器失败");
    assert_eq!(cleared.name, new_name);
    assert_eq!(cleared.selector, None);

    let invalid = namespace::update(&db, &test_meta(), &created.id, None, Some("=bad"))
        .await
        .expect_err("非法选择器应被拒绝");
    assert!(matches!(invalid, namespace::Error::InvalidSelector(_)));

    namespace::delete(&db, &test_meta(), &created.id)
        .await
        .expect("清理失败");
}

#[tokio::test]
async fn list_includes_created() {
    let db = testdb::db().await;
    let name = testdb::unique("t");
    let created = namespace::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &name,
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");

    let all = namespace::list(&db).await.expect("列出失败");
    assert!(all.iter().any(|ns| ns.id == created.id));

    namespace::delete(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &created.id,
    )
    .await
    .expect("清理失败");
}

#[tokio::test]
async fn duplicate_name_is_rejected() {
    let db = testdb::db().await;
    let name = testdb::unique("t");
    let created = namespace::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &name,
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");

    let err = namespace::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &name,
        None,
        None,
        None,
    )
    .await
    .expect_err("重名应当被拒");
    assert!(
        matches!(err, namespace::Error::DuplicateName),
        "实际: {err}"
    );

    namespace::delete(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &created.id,
    )
    .await
    .expect("清理失败");
}

/// `name` 是 citext：查询与唯一性都不分大小写，但入库形态仍由代码要求小写。
#[tokio::test]
async fn name_lookup_is_case_insensitive() {
    let db = testdb::db().await;
    let name = testdb::unique("t");
    let created = namespace::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &name,
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");

    // 外部传入大写也能解析到同一个空间（注册 RPC / ADS 建流走这条路）
    let resolved = namespace::resolve(&db, &name.to_uppercase())
        .await
        .expect("解析失败")
        .expect("大写应解析到已存在的空间");
    assert_eq!(resolved.id, created.id);

    let by_name = namespace::get_by_name(&db, &name.to_uppercase())
        .await
        .expect("查询失败")
        .expect("按名查询应命中");
    assert_eq!(by_name.id, created.id);

    // 绕过代码校验直接写大写同名：citext 的唯一约束必须拦住
    let stmt = sea_orm::Statement::from_sql_and_values(
        sea_orm::DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."namespaces" ("id", "name", "status")
           VALUES (uuidv7(), $1, 'active')"#,
        [name.to_uppercase().into()],
    );
    let err = sea_orm::ConnectionTrait::execute_raw(&db, stmt)
        .await
        .expect_err("大小写不同也算重名");
    assert!(
        err.to_string().contains("namespaces_name_key"),
        "实际: {err}"
    );

    namespace::delete(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &created.id,
    )
    .await
    .expect("清理失败");
}

#[tokio::test]
async fn invalid_name_is_rejected_before_sql() {
    let db = testdb::db().await;

    let err = namespace::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        "Prod",
        None,
        None,
        None,
    )
    .await
    .expect_err("大写名应当被拒");
    assert!(
        matches!(err, namespace::Error::InvalidName(_)),
        "实际: {err}"
    );
}

#[tokio::test]
async fn status_machine_is_enforced() {
    let db = testdb::db().await;
    let created = namespace::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &testdb::unique("t"),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");

    let disabling = namespace::set_status(&db, &created.id, Status::Disabling)
        .await
        .expect("active → disabling 应当允许");
    assert_eq!(disabling.status, Status::Disabling);

    let active = namespace::set_status(&db, &created.id, Status::Active)
        .await
        .expect("disabling → active 应当允许");
    assert_eq!(active.status, Status::Active);

    let deleting = namespace::set_status(&db, &created.id, Status::Deleting)
        .await
        .expect("active → deleting 应当允许");
    assert_eq!(deleting.status, Status::Deleting);

    let err = namespace::set_status(&db, &created.id, Status::Active)
        .await
        .expect_err("deleting 是终态");
    assert!(matches!(err, namespace::Error::Illegal(_)), "实际: {err}");

    namespace::delete(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &created.id,
    )
    .await
    .expect("清理失败");
}

#[tokio::test]
async fn same_status_is_idempotent() {
    let db = testdb::db().await;
    let created = namespace::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &testdb::unique("t"),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");

    let again = namespace::set_status(&db, &created.id, Status::Active)
        .await
        .expect("重复置同一状态应当成功");
    assert_eq!(again.status, Status::Active);

    namespace::delete(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &created.id,
    )
    .await
    .expect("清理失败");
}

#[tokio::test]
async fn missing_namespace_reports_not_found() {
    let db = testdb::db().await;

    assert!(
        namespace::get(&db, "not-a-uuid")
            .await
            .expect("查询失败")
            .is_none()
    );
    assert!(matches!(
        namespace::delete(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None
            },
            "00000000-0000-0000-0000-000000000000"
        )
        .await,
        Err(namespace::Error::NotFound)
    ));
    assert!(matches!(
        namespace::set_status(
            &db,
            "00000000-0000-0000-0000-000000000000",
            Status::Disabling
        )
        .await,
        Err(namespace::Error::NotFound)
    ));
}

#[tokio::test]
async fn delete_removes_row() {
    let db = testdb::db().await;
    let created = namespace::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &testdb::unique("t"),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");

    namespace::delete(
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
        namespace::get(&db, &created.id)
            .await
            .expect("查询失败")
            .is_none()
    );
    assert!(matches!(
        namespace::delete(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None
            },
            &created.id
        )
        .await,
        Err(namespace::Error::NotFound)
    ));
}

#[tokio::test]
async fn ensure_default_is_idempotent() {
    let db = testdb::db().await;

    let first = namespace::ensure_default(&db, &test_meta())
        .await
        .expect("建默认空间失败");
    // 身份由 is_default 标识；name 只作展示，不参与断言
    assert!(first.is_default);
    assert_eq!(first.status, Status::Active);

    let second = namespace::ensure_default(&db, &test_meta())
        .await
        .expect("再次调用失败");
    assert_eq!(second.id, first.id, "不应重复创建默认空间");
}

#[tokio::test]
async fn default_namespace_cannot_be_removed_or_disabled() {
    let db = testdb::db().await;
    let default = namespace::ensure_default(&db, &test_meta())
        .await
        .expect("建默认空间失败");

    assert!(matches!(
        namespace::delete(
            &db,
            &xdsd_store::audit::Meta {
                actor: "test@xdsd.test".into(),
                client_ip: None
            },
            &default.id
        )
        .await,
        Err(namespace::Error::DefaultImmutable)
    ));
    assert!(matches!(
        namespace::set_status(&db, &default.id, Status::Disabling).await,
        Err(namespace::Error::DefaultImmutable)
    ));
    assert!(matches!(
        namespace::set_status(&db, &default.id, Status::Deleting).await,
        Err(namespace::Error::DefaultImmutable)
    ));

    let still_there = namespace::get(&db, &default.id)
        .await
        .expect("查询失败")
        .expect("默认空间应当仍在");
    assert_eq!(still_there.status, Status::Active);
}

#[tokio::test]
async fn non_default_namespace_is_not_affected_by_default_rules() {
    let db = testdb::db().await;
    let created = namespace::create(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &testdb::unique("t"),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败");

    assert!(!created.is_default);
    let disabled = namespace::set_status(&db, &created.id, Status::Disabling)
        .await
        .expect("非默认空间可禁用");
    assert_eq!(disabled.status, Status::Disabling);

    namespace::delete(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &created.id,
    )
    .await
    .expect("非默认空间可删除");
}

/// 删空间要连同从属数据一起清干净，并留下一条带账单的审计。
///
/// 从属表靠外键级联，`push_results` 没有外键——它是最容易被忘掉的那一份孤儿数据。
#[tokio::test]
async fn delete_purges_children_and_records_audit() {
    let db = testdb::db().await;
    let meta = xdsd_store::audit::Meta {
        actor: "test@xdsd.test".into(),
        client_ip: None,
    };
    let ns = namespace::create(&db, &meta, &testdb::unique("t"), None, None, None)
        .await
        .expect("建空间失败");
    let config = xdsd_store::config::create(
        &db,
        &meta,
        &ns.id,
        &testdb::doc(&"a.yaml", "a: 1\n"),
        None,
        None,
    )
    .await
    .expect("建配置失败");
    xdsd_store::combined::create(&db, &meta, &ns.id, "b.yaml", &["a.yaml"], 1)
        .await
        .expect("建组合失败");
    xdsd_store::secret::create(&db, &meta, &ns.id, "db-pass", "hunter2")
        .await
        .expect("建密文失败");
    xdsd_store::service::ensure(&db, &ns.id, "orders")
        .await
        .expect("建服务失败");
    xdsd_store::proxy_token::issue(&db, &meta, &ns.id, "edge", None)
        .await
        .expect("签发凭证失败");
    xdsd_store::push_result::record(
        &db,
        &xdsd_store::push_result::PushResult {
            namespace_id: ns.id.clone(),
            version: 1,
            ack_count: 1,
            nack_count: 0,
            nack_summary: None,
        },
    )
    .await
    .expect("写发布结果失败");

    let purged = namespace::delete(&db, &meta, &ns.id)
        .await
        .expect("删除失败");
    assert_eq!(purged.name, ns.name);
    assert_eq!(purged.configs, 1);
    assert_eq!(purged.combineds, 1);
    assert_eq!(purged.secrets, 1);
    assert_eq!(purged.services, 1);
    assert_eq!(purged.tokens, 1);
    assert_eq!(purged.push_results, 1);

    assert!(
        namespace::get(&db, &ns.id)
            .await
            .expect("查空间失败")
            .is_none(),
        "空间行应被删除"
    );
    assert!(
        xdsd_store::config::get(&db, &config.id)
            .await
            .expect("查配置失败")
            .is_none(),
        "配置应级联删除"
    );
    assert!(
        xdsd_store::push_result::list(&db, &ns.id, None, 10)
            .await
            .expect("查发布结果失败")
            .is_empty(),
        "push_results 是无外键的孤儿数据，必须显式删"
    );

    // 审计留着，且带得出「删了什么」
    let records = xdsd_store::audit::list(
        &db,
        &xdsd_store::audit::Filter {
            namespace_id: Some(ns.id.clone()),
            limit: 50,
            ..Default::default()
        },
    )
    .await
    .expect("查审计失败")
    .0;
    let deleted = records
        .iter()
        .find(|record| record.action == "namespace.delete")
        .expect("应有 namespace.delete 审计");
    let old_value = deleted.old_value.as_deref().unwrap_or_default();
    assert!(old_value.contains(&ns.name), "审计应记空间名: {old_value}");
    // jsonb 回读的文本会在冒号后带空格，这里只断言键在、值对
    assert!(
        old_value.contains("\"pushResults\": 1"),
        "审计应记账单（含孤儿发布结果）: {old_value}"
    );

    // 默认空间不给删
    let default_ns = namespace::ensure_default(&db, &test_meta())
        .await
        .expect("默认空间失败");
    assert!(matches!(
        namespace::delete(&db, &meta, &default_ns.id).await,
        Err(namespace::Error::DefaultImmutable)
    ));
}

/// 初始管理员的「默认空间管理员」这一步：给一次、可重入、真的能拿到空间级只读权限。
///
/// 系统级权限**不外溢**到空间域，所以没有这条绑定，第一个账号即使有系统管理员帽子，
/// 也打不开任何空间的页面——这正是默认空间曾经「谁都进不去」的原因。
#[tokio::test]
async fn bind_default_admin_grants_space_permissions_once() {
    let db = testdb::db().await;
    let meta = xdsd_store::audit::Meta {
        actor: "test@xdsd.test".into(),
        client_ip: None,
    };
    let default = namespace::get_default(&db)
        .await
        .expect("查默认空间失败")
        .expect("默认空间应存在（迁移时建好）");

    let email = format!("t-default-admin{}@example.test", std::process::id());
    let _ = xdsd_store::auth::delete_user(&db, &meta, &email).await;
    let user = xdsd_store::auth::create_user(&db, &meta, &email, None, "correct horse")
        .await
        .expect("建用户失败");

    // 这里只钉两件事：**这个账号在默认空间里是管理员**，以及**重复绑定不再插第二条**。
    assert!(
        namespace::bind_default_admin(&db, &meta, &user.id)
            .await
            .expect("绑定失败"),
        "第一次应当插入"
    );
    assert!(
        !namespace::bind_default_admin(&db, &meta, &user.id)
            .await
            .expect("重复绑定失败"),
        "重复绑定是幂等的，不该再插一次"
    );

    let effective = xdsd_store::rbac::effective(&db, &user.id)
        .await
        .expect("算权限失败");
    let perms = effective
        .namespaces
        .get(&default.id)
        .expect("默认空间应当有空间级权限");
    assert!(
        perms.iter().any(|perm| perm.starts_with("config:")),
        "应当拿到默认空间的管理员权限：{perms:?}"
    );
    // 不断言「没有系统级权限」：共享测试库上 `create_user` 可能刚好命中了「第一个账号
    // 自动成为系统管理员」那条规则，那不是这一步给的。

    // 清场：绑定 + 账号
    xdsd_store::rbac::revoke_all(&db, &meta, &user.id, Some(&default.id))
        .await
        .ok();
    xdsd_store::auth::delete_user(&db, &meta, &email).await.ok();
}
