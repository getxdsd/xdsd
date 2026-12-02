//! 空库引导：第一个账号自动拿到系统级管理员。
//!
//! 单独一个测试文件是刻意的——这个用例要清空全库的系统级绑定来模拟空库，
//! 与库里其它用例并行会互相干扰。Cargo 按 target 顺序执行，这个二进制里只有
//! 一个用例，跑的时候不会有别人插进来。
//!
//! 为什么需要引导：`role_bindings` 空的时候，没有人能建空间、也没有人能给别人
//! 授权，整个系统锁死。而"启动时顺手建管理员"已经被明确否决（谁能让进程起来
//! 谁就是管理员），所以只能在**建第一个账号**这个显式动作里补这一步。

mod testdb;

use sea_orm::{ConnectionTrait, DbBackend, Statement};
use xdsd_store::rbac;

#[tokio::test]
async fn first_account_becomes_admin_only_once() {
    let db = testdb::db().await;

    // 模拟空库：清掉全部系统级绑定
    db.execute_raw(Statement::from_string(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."role_bindings" WHERE "namespace_id" IS NULL"#,
    ))
    .await
    .expect("清场失败");

    let first_email = format!("t-bootstrap-1-{}@example.test", std::process::id());
    let first = xdsd_store::auth::create_user(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &first_email,
        None,
        "correct horse",
    )
    .await
    .expect("建用户失败");
    assert_eq!(
        rbac::system_role_keys(&db, &first.id)
            .await
            .expect("读失败"),
        vec!["admin".to_string()],
        "空库的第一个账号应自动拿到系统级管理员"
    );

    // 审计顺序：**先记「账号建好了」，再记「给了什么角色」**。
    // 审计按语句时间戳排序，写入顺序反过来就成了「先分配角色、后创建账号」——读起来像
    // 时间倒流，排查时还会误以为有人先给了一个不存在的账号授权。
    let order = db
        .query_all_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"SELECT "action"::text AS "action", ("namespace_id" IS NULL) AS "system"
                 FROM "xdsd"."audits"
                WHERE "resource_key" = $1 OR "new_value" ->> 'userId' = $1
                ORDER BY "created_at", "id""#,
            [first.id.clone().into()],
        ))
        .await
        .expect("读审计失败")
        .into_iter()
        .map(|row| {
            (
                row.try_get::<String>("", "action").expect("action"),
                row.try_get::<bool>("", "system").expect("system"),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        order.first().map(|(action, _)| action.as_str()),
        Some("user.create"),
        "第一条必须是「建账号」：{order:?}"
    );
    assert!(
        order
            .iter()
            .skip(1)
            .all(|(action, _)| action == "role.grant"),
        "建号之后才该出现角色分配：{order:?}"
    );
    assert!(
        order
            .iter()
            .any(|(action, system)| action == "role.grant" && *system),
        "系统级管理员这条绑定也要留痕：{order:?}"
    );

    // 按启动流程补后面两步：人 → 空间 → 权限。
    // 空间在空库上会在这里被建出来（并记一条 namespace.create），在共享测试库上是空转。
    let meta = xdsd_store::audit::Meta {
        actor: first.email.clone(),
        client_ip: None,
    };
    let default_ns = xdsd_store::namespace::ensure_default(&db, &meta)
        .await
        .expect("默认空间失败");
    assert!(
        xdsd_store::namespace::bind_default_admin(&db, &meta, &first.id)
            .await
            .expect("绑定默认空间失败"),
        "初始账号应当被绑成默认空间管理员"
    );
    assert!(!default_ns.id.is_empty());

    let order = db
        .query_all_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"SELECT "action"::text AS "action", ("namespace_id" IS NULL) AS "system"
                 FROM "xdsd"."audits"
                WHERE "resource_key" = $1 OR "new_value" ->> 'userId' = $1
                ORDER BY "created_at", "id""#,
            [first.id.clone().into()],
        ))
        .await
        .expect("读审计失败")
        .into_iter()
        .map(|row| {
            (
                row.try_get::<String>("", "action").expect("action"),
                row.try_get::<bool>("", "system").expect("system"),
            )
        })
        .collect::<Vec<_>>();
    assert_eq!(
        order.first().map(|(action, _)| action.as_str()),
        Some("user.create"),
        "第一条必须是「建账号」：{order:?}"
    );
    assert_eq!(
        order
            .last()
            .map(|(action, system)| (action.as_str(), *system)),
        Some(("role.grant", false)),
        "最后一条是「空间级授权」：{order:?}"
    );
    assert!(
        order
            .iter()
            .all(|(action, _)| action == "user.create" || action == "role.grant"),
        "只该有建号与授权两类：{order:?}"
    );

    // 第二个账号不带角色：之后再建号一律由管理员显式授予
    let second_email = format!("t-bootstrap-2-{}@example.test", std::process::id());
    let second = xdsd_store::auth::create_user(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &second_email,
        None,
        "correct horse",
    )
    .await
    .expect("建用户失败");
    assert!(
        rbac::system_role_keys(&db, &second.id)
            .await
            .expect("读失败")
            .is_empty(),
        "后来建的账号不该自动拿管理员"
    );

    let _ = rbac::revoke_all(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &first.id,
        None,
    )
    .await;
    let _ = rbac::revoke_all(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &second.id,
        None,
    )
    .await;
    xdsd_store::auth::delete_user(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &first_email,
    )
    .await
    .expect("清理失败");
    xdsd_store::auth::delete_user(
        &db,
        &xdsd_store::audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        },
        &second_email,
    )
    .await
    .expect("清理失败");
}
