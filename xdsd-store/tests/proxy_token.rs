//! 数据面凭证的行为验证。
//!
//! 需要真实 PostgreSQL：
//! ```sh
//! DATABASE_URL=postgres://xdsd:xdsd@127.0.0.1:5432/xdsd-test cargo test -p xdsd-store
//! ```

mod testdb;

use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use xdsd_store::proxy_token;

/// 从库里取一个相对当前时刻的 RFC3339 时间戳。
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
        &testdb::unique("t-token"),
        None,
        None,
        None,
    )
    .await
    .expect("建空间失败")
    .id
}

/// 签发 → 校验 → 吊销：明文只在签发时出现，吊销立刻生效。
#[tokio::test]
async fn issue_authenticate_revoke() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    let name = testdb::unique("prod");

    let issued = proxy_token::issue(&db, &testdb::meta(), &ns, &name, None)
        .await
        .expect("签发失败");
    let plain = issued.token.expose().to_string();
    assert_eq!(plain.len(), 64, "明文是 64 位十六进制");
    assert!(issued.record.hint.len() == 8);
    assert!(
        plain.starts_with(&issued.record.hint),
        "hint 应是明文前 8 位"
    );
    assert!(issued.record.expires_at.is_none(), "缺省长期有效");
    assert_eq!(issued.record.created_by, "test@xdsd.test");

    // 明文本身不落库：库里存的是哈希
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "token_hash"::text AS "hash" FROM "xdsd"."proxy_tokens" WHERE "id" = $1::uuid"#,
        [issued.record.id.clone().into()],
    );
    let row = db
        .query_one_raw(stmt)
        .await
        .expect("查哈希失败")
        .expect("应有行");
    let hash: String = row.try_get("", "hash").expect("读哈希失败");
    assert!(!hash.contains(&plain), "库里不得出现明文");

    // 校验通过，且拿得到绑定的空间
    let scope = proxy_token::authenticate(&db, &plain)
        .await
        .expect("校验失败")
        .expect("应通过");
    assert_eq!(scope.namespace_id, ns);
    assert_eq!(scope.name, name);

    // 十六进制大小写等价（`Token::parse` 归一化到小写），长度不对的直接否掉
    assert!(
        proxy_token::authenticate(&db, &plain.to_uppercase())
            .await
            .expect("校验失败")
            .is_some(),
        "十六进制大小写等价"
    );
    assert!(
        proxy_token::authenticate(&db, &plain[..63])
            .await
            .expect("校验失败")
            .is_none(),
        "长度不对的令牌不该被当成同一枚"
    );
    assert!(
        proxy_token::authenticate(&db, "not-a-token")
            .await
            .expect("校验失败")
            .is_none(),
        "格式不对的令牌直接否掉"
    );

    // 列里能看到「用过」
    let listed = proxy_token::list(&db, &ns).await.expect("列表失败");
    assert_eq!(listed.len(), 1);
    assert!(listed[0].last_used_at.is_some(), "校验过应记最近使用时间");

    // 吊销：立刻失效，重复吊销幂等
    assert!(
        proxy_token::revoke(&db, &testdb::meta(), &ns, &issued.record.id)
            .await
            .expect("吊销失败")
    );
    assert!(
        proxy_token::authenticate(&db, &plain)
            .await
            .expect("校验失败")
            .is_none(),
        "吊销后必须立刻失效"
    );
    assert!(
        !proxy_token::revoke(&db, &testdb::meta(), &ns, &issued.record.id)
            .await
            .expect("重复吊销应幂等"),
        "已吊销的不再算一次"
    );
    assert!(
        matches!(
            proxy_token::revoke(&db, &testdb::meta(), &ns, &uuid::Uuid::now_v7().to_string()).await,
            Err(proxy_token::Error::NotFound)
        ),
        "不存在的凭证要报 NotFound"
    );

    xdsd_store::namespace::delete(&db, &testdb::meta(), &ns)
        .await
        .ok();
}

/// 过期时间：过去的不认，未来的照常用；同名冲突要单独报。
#[tokio::test]
async fn expiry_and_duplicate_name() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    let name = testdb::unique("exp");

    // 已过期：签出来就不可用
    let past = stamp(&db, "- interval '1 minute'").await;
    let expired = proxy_token::issue(&db, &testdb::meta(), &ns, &name, Some(&past))
        .await
        .expect("签发失败");
    assert!(
        proxy_token::authenticate(&db, expired.token.expose())
            .await
            .expect("校验失败")
            .is_none(),
        "过期的凭证不该通过"
    );

    // 同名（同空间）冲突
    let future = stamp(&db, "+ interval '1 day'").await;
    assert!(
        matches!(
            proxy_token::issue(&db, &testdb::meta(), &ns, &name, Some(&future)).await,
            Err(proxy_token::Error::DuplicateName)
        ),
        "同空间同名应报 DuplicateName"
    );

    // 换个名字、未来过期：可用
    let ok = proxy_token::issue(
        &db,
        &testdb::meta(),
        &ns,
        &testdb::unique("exp"),
        Some(&future),
    )
    .await
    .expect("签发失败");
    let scope = proxy_token::authenticate(&db, ok.token.expose())
        .await
        .expect("校验失败")
        .expect("未来过期应通过");
    assert_eq!(scope.namespace_id, ns);

    // 非法名字
    assert!(matches!(
        proxy_token::issue(&db, &testdb::meta(), &ns, "has space", None).await,
        Err(proxy_token::Error::InvalidName)
    ));

    // 空间删除后凭证随之消失（外键级联）
    xdsd_store::namespace::delete(&db, &testdb::meta(), &ns)
        .await
        .expect("删空间失败");
    assert!(
        proxy_token::authenticate(&db, ok.token.expose())
            .await
            .expect("校验失败")
            .is_none(),
        "空间没了，凭证也不该再通过"
    );
}

/// 签发与吊销都要落审计，且审计里不出现令牌材料。
#[tokio::test]
async fn audit_records_metadata_only() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    let name = testdb::unique("audit");

    let issued = proxy_token::issue(&db, &testdb::meta(), &ns, &name, None)
        .await
        .expect("签发失败");
    let plain = issued.token.expose().to_string();
    proxy_token::revoke(&db, &testdb::meta(), &ns, &issued.record.id)
        .await
        .expect("吊销失败");

    let records = xdsd_store::audit::list(
        &db,
        &xdsd_store::audit::Filter {
            namespace_id: Some(ns.clone()),
            limit: 50,
            ..Default::default()
        },
    )
    .await
    .expect("查审计失败")
    .0;

    let issue = records
        .iter()
        .find(|record| record.action == "token.issue")
        .expect("应有 token.issue");
    assert!(
        issue
            .new_value
            .as_deref()
            .is_some_and(|v| v.contains(&name))
    );
    assert!(
        issue
            .new_value
            .as_deref()
            .is_some_and(|v| !v.contains(&plain)),
        "审计不得出现明文"
    );
    assert!(
        records.iter().any(|record| record.action == "token.revoke"),
        "应有 token.revoke"
    );

    xdsd_store::namespace::delete(&db, &testdb::meta(), &ns)
        .await
        .ok();
}
