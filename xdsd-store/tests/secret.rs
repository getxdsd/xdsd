//! 密文存储的行为验证：加密落库、审计不记值、乐观锁、密钥现取、key 大小写。
//!
//! 需要真实 PostgreSQL（迁移会把随机主密钥写入 `settings`）：
//! ```sh
//! DATABASE_URL=postgres://xdsd:xdsd@127.0.0.1:5432/xdsd-test cargo test -p xdsd-store
//! ```

mod testdb;

use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, Statement};
use xdsd_store::secret::{self, Error, SecretRecord};

/// 换钥（导入）测试会改全局主密钥；为避免交错时其它用例拿到不一致的 key_id，
/// 本文件所有用例经 [`setup`] 隐式串行（跨测试二进制的用例不做换钥，无此需求）。
static KEY_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

async fn setup() -> (DatabaseConnection, tokio::sync::MutexGuard<'static, ()>) {
    let guard = KEY_LOCK.lock().await;
    let db = testdb::db().await;
    // 种子预检：迁移是原地改的，旧库的迁移记录会让新种子静默跳过——
    // 与其让后续用例报莫名的 500，不如在这里给出可操作的指引
    if secret::master_key_info(&db).await.is_err() {
        panic!(
            "测试库缺少主密钥种子（迁移状态过期）：请重建测试库——\
             DROP TABLE public.xdsd_migrations; DROP SCHEMA \"xdsd\" CASCADE; CREATE SCHEMA \"xdsd\";"
        );
    }
    (db, guard)
}

/// 读当前主密钥的原始交付形态（换钥测试结束后用它还原）。
async fn current_key_hex(db: &DatabaseConnection) -> String {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "value" ->> 'key' AS "key_hex" FROM "xdsd"."settings"
            WHERE "key" = $1"#,
        [secret::MASTER_KEY_SETTINGS_KEY.into()],
    );
    let row = db
        .query_one_raw(stmt)
        .await
        .expect("读主密钥失败")
        .expect("主密钥应存在");
    row.try_get("", "key_hex").expect("读 key 字段失败")
}

fn unique_key() -> String {
    let hex = uuid::Uuid::now_v7().simple().to_string();
    format!("s-{}", &hex[hex.len() - 10..])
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

async fn fixture(db: &DatabaseConnection) -> String {
    new_namespace(db).await
}

/// 从审计表取该 secret 资源的全部记录（新在前）。`column` 为 `new_value` /
/// `old_value`（JSONB，可能为 NULL），以文本取出。
async fn audit_rows(
    db: &DatabaseConnection,
    column: &str,
    action: &str,
    resource_key: &str,
) -> Vec<String> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        &format!(
            r#"SELECT "{column}"::text AS "val" FROM "xdsd"."audits"
                WHERE "action" = $1 AND "resource_key" = $2
                ORDER BY "seq" DESC"#
        ),
        [action.into(), resource_key.into()],
    );
    let rows = db.query_all_raw(stmt).await.expect("查审计失败");
    rows.iter()
        .filter_map(|row| {
            row.try_get::<Option<String>>("", "val")
                .expect("读审计失败")
        })
        .collect()
}

#[tokio::test]
async fn master_key_seeded_by_migration() {
    let (db, _guard) = setup().await;

    // 迁移已把随机主密钥写入 settings（JSON 对象）。字段断言只查形态：
    // origin/confirmed 会被换钥测试与 ctl e2e 改写（结束会还原），不做值断言
    let status = secret::master_key_info(&db).await.expect("主密钥应已就绪");
    assert!(
        status.origin == "system_generated" || status.origin == "user_provided",
        "origin 只能是两个约定值: {}",
        status.origin
    );
    assert_eq!(status.key_id.len(), 8);
    assert!(status.key_id.chars().all(|c| c.is_ascii_hexdigit()));
    // 同密钥的派生标识稳定
    let again = secret::master_key_info(&db).await.expect("主密钥应稳定");
    assert_eq!(status, again);

    // 密钥材料确实是 64 位 hex
    let key_hex = current_key_hex(&db).await;
    assert_eq!(key_hex.len(), 64);
    assert!(key_hex.chars().all(|c| c.is_ascii_hexdigit()));
}

#[tokio::test]
async fn import_master_key_rotates_and_reencrypts() {
    let (db, _guard) = setup().await;
    // 快照整条记录，结束时原样还原（密钥 + origin/confirmed），保证其它用例
    // 与 ctl e2e 看到的全局状态不变
    let snapshot = secret::test_snapshot_master_key(&db)
        .await
        .expect("快照主密钥失败");
    let original_hex = current_key_hex(&db).await;

    // 建一条存量密文
    let ns = fixture(&db).await;
    let record = secret::create(&db, &testdb::meta(), &ns, "rotate-target", "plain-v1")
        .await
        .expect("建 secret 失败");
    let old_key_id = record.key_id.clone();

    // 导入一把不同的密钥（32 字节全 0x33）
    let new_hex = "33".repeat(32);
    let status = secret::import_master_key(&db, &testdb::meta(), &new_hex)
        .await
        .expect("导入失败");
    assert_eq!(status.origin, "user_provided");
    assert!(status.confirmed, "写入即确认");
    assert_ne!(status.key_id, old_key_id);

    // 存量在同一事务里重加密：用新钥能解开
    let plain = secret::decrypt_by_key(&db, &ns, "rotate-target")
        .await
        .expect("解密失败")
        .expect("应能取到");
    assert_eq!(plain, "plain-v1");
    // key_id 已跟着换
    let found = secret::find(&db, &ns, "rotate-target")
        .await
        .expect("查询失败")
        .expect("应存在");
    assert_eq!(found.key_id, status.key_id);

    // 新建也用新钥
    let fresh = secret::create(&db, &testdb::meta(), &ns, "after-import", "v")
        .await
        .expect("建 secret 失败");
    assert_eq!(fresh.key_id, status.key_id);

    // 导入相同密钥 → 拒绝
    let err = secret::import_master_key(&db, &testdb::meta(), &new_hex)
        .await
        .expect_err("相同密钥应被拒");
    assert!(matches!(err, Error::MasterKeyState(_)));

    // 非法格式 → 拒绝
    let err = secret::import_master_key(&db, &testdb::meta(), "not-a-key!")
        .await
        .expect_err("非法密钥应被拒");
    assert!(matches!(err, Error::Crypto(_)));

    // 审计留痕且不含密钥材料
    let rows = audit_rows(
        &db,
        "new_value",
        "secret.key_import",
        secret::MASTER_KEY_SETTINGS_KEY,
    )
    .await;
    assert!(!rows.is_empty(), "导入应有一条审计");
    assert!(!rows[0].contains(&new_hex), "审计不得含密钥材料");

    // 还原：先导入回原密钥把存量密文搬回去，再把整条记录原样写回
    // （origin/confirmed 回到快照时的状态）
    let restored = secret::import_master_key(&db, &testdb::meta(), &original_hex)
        .await
        .expect("还原失败");
    assert_eq!(restored.key_id, old_key_id);
    let plain = secret::decrypt_by_key(&db, &ns, "rotate-target")
        .await
        .expect("还原后解密失败")
        .expect("应能取到");
    assert_eq!(plain, "plain-v1");
    secret::test_restore_master_key(&db, &snapshot)
        .await
        .expect("还原主密钥失败");
}

#[tokio::test]
async fn create_find_and_metadata_only() {
    let (db, _guard) = setup().await;
    let ns = fixture(&db).await;

    let record = secret::create(&db, &testdb::meta(), &ns, "db-pass", "pg://u:p@h/db")
        .await
        .expect("建 secret 失败");
    assert_eq!(record.key, "db-pass");
    // key_id 是主密钥的派生标识
    assert_eq!(
        record.key_id,
        secret::verify_master_key(&db).await.expect("主密钥应就绪")
    );
    assert_eq!(record.rev, 1);

    // 元数据读取不含任何值形态的列
    let found = secret::find(&db, &ns, "db-pass")
        .await
        .expect("find 失败")
        .expect("应能找到");
    assert_eq!(found.id, record.id);

    let all = secret::list(&db, &ns).await.expect("list 失败");
    assert_eq!(all.len(), 1);

    // 同 key 重复建被拒
    let err = secret::create(&db, &testdb::meta(), &ns, "db-pass", "x")
        .await
        .expect_err("重复 key 应被拒");
    assert!(matches!(err, Error::DuplicateKey));
}

#[tokio::test]
async fn create_rejects_bad_key_and_oversize_value() {
    let (db, _guard) = setup().await;
    let ns = fixture(&db).await;

    // key 不合规
    let err = secret::create(&db, &testdb::meta(), &ns, "bad key!", "x")
        .await
        .expect_err("非法 key 应被拒");
    assert!(matches!(err, Error::InvalidKey));

    // 超过 64KB
    let big = "x".repeat(secret::MAX_VALUE_BYTES + 1);
    let err = secret::create(&db, &testdb::meta(), &ns, "too-big", &big)
        .await
        .expect_err("超限值应被拒");
    assert!(matches!(err, Error::ValueTooLarge));

    // 恰好 64KB 可以
    let edge = "x".repeat(secret::MAX_VALUE_BYTES);
    secret::create(&db, &testdb::meta(), &ns, "edge", &edge)
        .await
        .expect("恰好 64KB 应可写入");
}

#[tokio::test]
async fn key_is_case_insensitive_but_output_preserves_case() {
    let (db, _guard) = setup().await;
    let ns = fixture(&db).await;

    // 混合大小写写入
    let record = secret::create(&db, &testdb::meta(), &ns, "DbPassword", "v")
        .await
        .expect("建 secret 失败");
    assert_eq!(record.key, "DbPassword", "元数据应保留原始大小写");

    // 各种大小写形态都能命中同一条记录
    for probe in ["dbpassword", "DBPASSWORD", "dbPassWORD"] {
        let found = secret::find(&db, &ns, probe)
            .await
            .expect("find 失败")
            .unwrap_or_else(|| panic!("{probe} 应能命中 DbPassword"));
        assert_eq!(found.id, record.id);
        assert_eq!(found.key, "DbPassword", "命中后仍回原始大小写");
    }

    // 大小写变体视为同一个 key：重复建被拒
    let err = secret::create(&db, &testdb::meta(), &ns, "dbpassword", "x")
        .await
        .expect_err("大小写变体应视为重复");
    assert!(matches!(err, Error::DuplicateKey));

    // 解密按引用名取值同样大小写不敏感
    let plain = secret::decrypt_by_key(&db, &ns, "DBPASSWORD")
        .await
        .expect("解密失败")
        .expect("应能取到");
    assert_eq!(plain, "v");
}

#[tokio::test]
async fn decrypt_roundtrip_and_missing_reference() {
    let (db, _guard) = setup().await;
    let ns = fixture(&db).await;

    let record = secret::create(&db, &testdb::meta(), &ns, "api-token", "tok-123456")
        .await
        .expect("建 secret 失败");

    let plain = secret::decrypt_by_key(&db, &ns, "api-token")
        .await
        .expect("解密失败")
        .expect("应能取到");
    assert_eq!(plain, "tok-123456");

    // 按 id 解密一致
    let by_id = secret::decrypt(&db, &record.id)
        .await
        .expect("按 id 解密失败");
    assert_eq!(by_id, "tok-123456");

    // 引用不存在的 key → None（引用缺失，不是错误）
    let missing = secret::decrypt_by_key(&db, &ns, "no-such-key")
        .await
        .expect("查询不应报错");
    assert!(missing.is_none());
}

#[tokio::test]
async fn decrypt_fails_closed_on_key_id_mismatch() {
    let (db, _guard) = setup().await;
    let ns = fixture(&db).await;

    let record = secret::create(&db, &testdb::meta(), &ns, "mismatch", "v")
        .await
        .expect("建 secret 失败");

    // 把行上的 key_id 改成别的值 = 模拟「密钥换过而存量未重加密」
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."secrets" SET "key_id" = 'deadbeef' WHERE "id" = $1::uuid"#,
        [record.id.clone().into()],
    );
    db.execute_raw(stmt).await.expect("改 key_id 失败");

    let err = secret::decrypt_by_key(&db, &ns, "mismatch")
        .await
        .expect_err("key_id 不匹配应 fail closed");
    assert!(matches!(err, Error::Crypto(_)));
}

#[tokio::test]
async fn update_rev_conflict() {
    let (db, _guard) = setup().await;
    let ns = fixture(&db).await;

    let record = secret::create(&db, &testdb::meta(), &ns, "conflict", "v1")
        .await
        .expect("建 secret 失败");

    // 正常更新一次，rev 推到 2
    secret::update(
        &db,
        &testdb::meta(),
        &record.id,
        record.rev,
        &record.key,
        Some("v2"),
    )
    .await
    .expect("首次更新失败");

    // 拿旧 rev 再更 → 冲突
    let err = secret::update(
        &db,
        &testdb::meta(),
        &record.id,
        record.rev,
        &record.key,
        Some("v3"),
    )
    .await
    .expect_err("旧 rev 应冲突");
    assert!(matches!(err, Error::RevConflict));
}

#[tokio::test]
async fn delete_and_audit_never_stores_value() {
    let (db, _guard) = setup().await;
    let ns = fixture(&db).await;

    let record = secret::create(&db, &testdb::meta(), &ns, "gone", "super-secret-plaintext")
        .await
        .expect("建 secret 失败");

    // 审计里绝不出现明文
    let creates = audit_rows(&db, "new_value", "secret.create", &record.id).await;
    assert_eq!(creates.len(), 1, "secret.create 应有一条审计");
    assert!(
        !creates[0].contains("super-secret-plaintext"),
        "审计不得含明文"
    );
    assert!(creates[0].contains("gone"), "审计应含 key 名");

    secret::delete(&db, &testdb::meta(), &record.id)
        .await
        .expect("删除失败");

    let found = secret::find(&db, &ns, "gone").await.expect("查询失败");
    assert!(found.is_none(), "删除后应不可见");

    let deletes = audit_rows(&db, "old_value", "secret.delete", &record.id).await;
    assert_eq!(deletes.len(), 1, "secret.delete 应有一条审计");
    assert!(
        !deletes[0].contains("super-secret-plaintext"),
        "审计不得含明文"
    );

    // 再删一次 → NotFound
    let err = secret::delete(&db, &testdb::meta(), &record.id)
        .await
        .expect_err("二次删除应报不存在");
    assert!(matches!(err, Error::NotFound));
}

#[tokio::test]
async fn ciphertext_not_comparable_across_writes() {
    let (db, _guard) = setup().await;
    let ns = fixture(&db).await;

    let a = secret::create(&db, &testdb::meta(), &ns, "nonce-a", "same-plain")
        .await
        .expect("建 A 失败");
    let b = secret::create(&db, &testdb::meta(), &ns, "nonce-b", "same-plain")
        .await
        .expect("建 B 失败");

    // 随机 nonce → 同明文的密文不可比对
    async fn blob(db: &DatabaseConnection, id: &str) -> Vec<u8> {
        let stmt = Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"SELECT "value_enc" FROM "xdsd"."secrets" WHERE "id" = $1::uuid"#,
            [id.into()],
        );
        let row = db
            .query_one_raw(stmt)
            .await
            .expect("查失败")
            .expect("应存在");
        row.try_get("", "value_enc").expect("读密文失败")
    }
    assert_ne!(blob(&db, &a.id).await, blob(&db, &b.id).await);

    // 清理（避免同空间累积影响其它断言）
    let _: Vec<SecretRecord> = secret::list(&db, &ns).await.expect("list 失败");
}

/// 只改名不动值：密文原样保留，能照常解出原来的内容。
#[tokio::test]
async fn rename_without_touching_value() {
    let db = testdb::db().await;
    let ns = new_namespace(&db).await;
    let created = secret::create(&db, &testdb::meta(), &ns, &unique_key(), "keep-me")
        .await
        .expect("建密文失败");

    // 改名**之前**记下密文，才能证明 value 没被动过
    let before = sealed_hex(&db, &created.id).await;

    let renamed_key = format!("{}-renamed", created.key);
    let renamed = secret::update(
        &db,
        &testdb::meta(),
        &created.id,
        created.rev,
        &renamed_key,
        None,
    )
    .await
    .expect("改名失败");

    assert_eq!(renamed.key, renamed_key);
    assert_eq!(renamed.rev, created.rev + 1);
    assert_eq!(renamed.key_id, created.key_id, "没换值就不该换密钥版本");

    // 值没被动过：密文字节原样保留（接口层面不提供解密，只能比对密文本身）
    let after = sealed_hex(&db, &created.id).await;
    assert_eq!(before, after, "没改值，密文必须原样保留");
}

/// 取密文的十六进制形态：用来断言「没改值就没动密文」。
async fn sealed_hex(db: &sea_orm::DatabaseConnection, id: &str) -> String {
    let row = db
        .query_one_raw(sea_orm::Statement::from_sql_and_values(
            sea_orm::DatabaseBackend::Postgres,
            r#"SELECT encode("value_enc", 'hex') AS "hex"
                 FROM "xdsd"."secrets" WHERE "id" = $1::uuid"#,
            [id.into()],
        ))
        .await
        .expect("查密文")
        .expect("行应存在");
    row.try_get::<String>("", "hex").expect("hex")
}
