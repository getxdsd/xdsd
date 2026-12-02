//! 账号自助：昵称、头像、通知偏好、口令。
//!
//! 需要真实 PostgreSQL：
//! ```sh
//! DATABASE_URL=postgres://xdsd:xdsd@127.0.0.1:5432/xdsd-test cargo test -p xdsd-store
//! ```

mod testdb;

use sea_orm::{ConnectionTrait, DbBackend, Statement};
use xdsd_core::dto::SettingValue;
use xdsd_store::{auth, avatar};

struct Fixture {
    id: String,
    email: String,
    password: String,
}

/// 每个用例一个独立账号：邮箱带随机后缀，昵称默认不给（要测唯一性时再单独设）。
async fn new_user(db: &xdsd_store::Db, prefix: &str) -> Fixture {
    let hex = uuid::Uuid::now_v7().simple().to_string();
    let email = format!("t-{prefix}-{}@example.test", &hex[hex.len() - 10..]);
    let password = "correct horse battery".to_string();
    let user = auth::create_user(db, &testdb::meta(), &email, None, &password)
        .await
        .expect("建账号失败");
    Fixture {
        id: user.id,
        email,
        password,
    }
}

fn png(len: usize) -> Vec<u8> {
    // 内容随意：服务端不看魔数，只看 `Content-Type` 与大小
    vec![0x89; len]
}

#[tokio::test]
async fn avatar_roundtrip_replaces_by_new_id() {
    let db = testdb::db().await;
    let user = new_user(&db, "avatar").await;

    assert!(
        avatar::meta(&db, &user.id).await.expect("读失败").is_none(),
        "新账号没有头像"
    );

    let first = avatar::put(&db, &user.id, "image/png", &png(1024))
        .await
        .expect("写失败");
    assert_eq!(first.mime_type, "image/png");
    assert_eq!(first.id.len(), 36, "id 是 uuid，同时是地址里的文件名");

    let stored = avatar::get_by_id(&db, &first.id)
        .await
        .expect("读失败")
        .expect("应有头像");
    assert_eq!(stored.data.len(), 1024);
    assert_eq!(stored.meta, first);
    // 头像是公开资源：任何登录用户（管理员、审计页）都能按 id 取到别人的头像
    let other = new_user(&db, "avatar-other").await;
    assert!(
        avatar::get_by_id(&db, &first.id)
            .await
            .expect("读失败")
            .is_some(),
        "头像不该按人隔离"
    );
    let _ = &other;

    // 再写一张：先删后插，**新 id**（地址因此天然变新），库里仍只有一行
    let second = avatar::put(&db, &user.id, "image/webp; charset=binary", &png(64))
        .await
        .expect("写失败");
    assert_ne!(second.id, first.id, "换头像要拿到新 id，旧地址自然失效");
    assert_eq!(
        second.mime_type, "image/webp",
        "带参数的 Content-Type 要归一化"
    );
    assert!(
        avatar::get_by_id(&db, &first.id)
            .await
            .expect("读失败")
            .is_none(),
        "旧 id 已经不存在"
    );

    let rows = db
        .query_one_raw(Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"SELECT count(*)::bigint AS "n" FROM "xdsd"."user_avatar" WHERE "user_id" = $1::uuid"#,
            [user.id.clone().into()],
        ))
        .await
        .expect("查失败")
        .expect("必有结果");
    assert_eq!(
        rows.try_get::<i64>("", "n").expect("读失败"),
        1,
        "每人只有一张头像"
    );

    // 删除是幂等的：第二次返回 false，不报错
    assert!(avatar::delete(&db, &user.id).await.expect("删失败"));
    assert!(!avatar::delete(&db, &user.id).await.expect("删失败"));
    assert!(avatar::meta(&db, &user.id).await.expect("读失败").is_none());
}

#[tokio::test]
async fn avatar_rejects_what_it_cannot_serve() {
    let db = testdb::db().await;
    let user = new_user(&db, "avatar-bad").await;

    // 类型白名单：GIF / SVG 之类一律不收
    for mime in ["image/gif", "image/svg+xml", "text/html", ""] {
        assert!(
            matches!(
                avatar::put(&db, &user.id, mime, &png(16)).await,
                Err(avatar::Error::UnsupportedType)
            ),
            "{mime} 应被拒"
        );
    }
    assert!(matches!(
        avatar::put(&db, &user.id, "image/png", &[]).await,
        Err(avatar::Error::Empty)
    ));
    assert!(matches!(
        avatar::put(&db, &user.id, "image/png", &png(avatar::MAX_BYTES + 1)).await,
        Err(avatar::Error::TooLarge)
    ));
    // 上限本身是允许的
    avatar::put(&db, &user.id, "image/png", &png(avatar::MAX_BYTES))
        .await
        .expect("刚好 200KB 应通过");
}

#[tokio::test]
async fn settings_hold_bools_and_strings() {
    let db = testdb::db().await;
    let user = new_user(&db, "settings").await;

    let prefs = auth::prefs(&db, &user.id).await.expect("读偏好失败");
    assert_eq!(prefs.language, None);
    assert_eq!(prefs.notify_email, None, "没问过应当是 None 而不是 false");

    auth::set_setting(&db, &user.id, "notifyEmail", &SettingValue::Bool(true))
        .await
        .expect("写失败");
    auth::set_setting(
        &db,
        &user.id,
        "language",
        &SettingValue::Text("zh-CN".into()),
    )
    .await
    .expect("写失败");

    let prefs = auth::prefs(&db, &user.id).await.expect("读偏好失败");
    assert_eq!(prefs.notify_email, Some(true));
    assert_eq!(prefs.language.as_deref(), Some("zh-CN"));

    // 类型必须跟键对上：布尔项不许写字符串，反之亦然
    assert!(matches!(
        auth::set_setting(
            &db,
            &user.id,
            "notifyEmail",
            &SettingValue::Text("true".into())
        )
        .await,
        Err(auth::Error::Invalid(auth::Invalid::SettingType))
    ));
    assert!(matches!(
        auth::set_setting(&db, &user.id, "language", &SettingValue::Bool(true)).await,
        Err(auth::Error::Invalid(auth::Invalid::SettingType))
    ));
    assert!(matches!(
        auth::set_setting(&db, &user.id, "theme", &SettingValue::Text("dark".into())).await,
        Err(auth::Error::Invalid(auth::Invalid::UnknownSetting))
    ));

    // 只清一项，别的原样留着
    auth::clear_setting(&db, &user.id, "notifyEmail")
        .await
        .expect("清失败");
    let prefs = auth::prefs(&db, &user.id).await.expect("读偏好失败");
    assert_eq!(prefs.notify_email, None);
    assert_eq!(prefs.language.as_deref(), Some("zh-CN"), "清一项不该动别人");
}

#[tokio::test]
async fn nickname_can_be_set_changed_and_cleared() {
    let db = testdb::db().await;
    let first = new_user(&db, "nick-a").await;
    let second = new_user(&db, "nick-b").await;
    // 昵称全库唯一：用例自己的名字也要带随机后缀，否则上一次跑剩下的数据会撞车
    let nick = format!("运维-{}", &first.email[2..12]);

    let user = auth::update_profile(&db, &first.id, Some(&format!("  {nick}  ")))
        .await
        .expect("改昵称失败");
    assert_eq!(user.nickname.as_deref(), Some(nick.as_str()), "去首尾空白");

    // 昵称唯一：两个人不能同一个展示名（否则界面与审计里认不出谁是谁）
    assert!(matches!(
        auth::update_profile(&db, &second.id, Some(&nick)).await,
        Err(auth::Error::DuplicateNickname),
    ));

    // 空串 = 不设
    let user = auth::update_profile(&db, &first.id, Some("   "))
        .await
        .expect("清昵称失败");
    assert!(user.nickname.is_none());
    // 清掉之后这个名字可以被别人拿走
    auth::update_profile(&db, &second.id, Some(&nick))
        .await
        .expect("重建昵称失败");

    for email in [&first.email, &second.email] {
        auth::delete_user(&db, &testdb::meta(), email).await.ok();
    }
}

#[tokio::test]
async fn self_service_password_change_keeps_current_session() {
    let db = testdb::db().await;
    let user = new_user(&db, "pwd").await;

    let ttl = std::time::Duration::from_secs(3600);
    let (current, _) = auth::issue_token(&db, &user.id, "session", ttl, None, Some("test-agent"))
        .await
        .expect("签发失败");
    let (other, _) = auth::issue_token(&db, &user.id, "session", ttl, None, Some("test-agent"))
        .await
        .expect("签发失败");
    let current_session = auth::authenticate(&db, &current)
        .await
        .expect("校验失败")
        .expect("当前会话应有效")
        .session_id;

    // 当前口令不对：不动库、不踢人
    assert!(matches!(
        auth::change_own_password(
            &db,
            &user.id,
            &current_session,
            "wrong password",
            "another password"
        )
        .await,
        Err(auth::Error::WrongPassword)
    ));
    assert!(
        matches!(
            auth::login(&db, &user.email, &user.password)
                .await
                .expect("登录查询失败"),
            auth::LoginOutcome::Ok(_)
        ),
        "口令没被改掉"
    );

    // 新口令与当前相同：拒
    assert!(matches!(
        auth::change_own_password(
            &db,
            &user.id,
            &current_session,
            &user.password,
            &user.password
        )
        .await,
        Err(auth::Error::Invalid(auth::Invalid::PasswordUnchanged))
    ));

    auth::change_own_password(
        &db,
        &user.id,
        &current_session,
        &user.password,
        "brand new password",
    )
    .await
    .expect("改口令失败");

    // 旧口令失效、新口令可用
    assert!(matches!(
        auth::login(&db, &user.email, &user.password)
            .await
            .expect("登录查询失败"),
        auth::LoginOutcome::Invalid
    ));
    assert!(matches!(
        auth::login(&db, &user.email, "brand new password")
            .await
            .expect("登录查询失败"),
        auth::LoginOutcome::Ok(_)
    ));

    // 当前会话留着，其它设备上的会话被吊销
    assert!(
        auth::authenticate(&db, &current)
            .await
            .expect("校验失败")
            .is_some(),
        "改口令不该把当前会话一起踢掉"
    );
    assert!(
        auth::authenticate(&db, &other)
            .await
            .expect("校验失败")
            .is_none(),
        "其它会话应当失效"
    );
}

/// 登录的顺序：先读回「上一次登录」，签发会话之后才刷新 `users.last_logged_*`。
///
/// 这条用例钉的是顺序本身——反过来（先刷再读）界面上永远看到「本次登录」，
/// 「是否首次登录」也永远判断不出来。
#[tokio::test]
async fn last_login_comes_from_session_history() {
    let db = testdb::db().await;
    let user = new_user(&db, "prev-login").await;
    let ttl = std::time::Duration::from_secs(3600);

    // 首次登录：签发第一条会话，前面没有任何记录
    let (first_token, _) = auth::issue_token(
        &db,
        &user.id,
        "session",
        ttl,
        Some("203.0.113.7".parse().expect("IP 字面量")),
        Some("Mozilla/5.0 (first)"),
    )
    .await
    .expect("签发失败");
    let first_session = auth::authenticate(&db, &first_token)
        .await
        .expect("校验失败")
        .expect("会话应有效")
        .session_id;
    let none = auth::last_login(&db, &user.id, &first_session)
        .await
        .expect("查上次登录失败");
    assert_eq!(none, auth::LastLogin::default(), "首次登录没有「上一次」");

    // 第二次登录：新会话的「上一次」= 第一条会话，连同它的 IP 与 UA
    let (second_token, _) = auth::issue_token(
        &db,
        &user.id,
        "session",
        ttl,
        Some("198.51.100.9".parse().expect("IP 字面量")),
        Some("Mozilla/5.0 (second)"),
    )
    .await
    .expect("签发失败");
    let second_session = auth::authenticate(&db, &second_token)
        .await
        .expect("校验失败")
        .expect("会话应有效")
        .session_id;
    let prev = auth::last_login(&db, &user.id, &second_session)
        .await
        .expect("查上次登录失败");
    assert!(prev.at.is_some(), "第二次登录应能看到上一次的时间");
    assert_eq!(
        prev.ip.as_deref(),
        Some("203.0.113.7"),
        "取的是上一条会话的 IP"
    );
    assert_eq!(prev.user_agent.as_deref(), Some("Mozilla/5.0 (first)"));

    // 新开的会话不能倒着把更晚的登录当成「上一次」
    let older = auth::last_login(&db, &user.id, &first_session)
        .await
        .expect("查上次登录失败");
    assert_eq!(
        older,
        auth::LastLogin::default(),
        "更早的会话不该看到后面的登录"
    );

    // `cli` 那种机器凭据不算「一次登录」
    let (_, _) = auth::issue_token(&db, &user.id, "cli", ttl, None, None)
        .await
        .expect("签发失败");
    let (third_token, _) = auth::issue_token(&db, &user.id, "session", ttl, None, None)
        .await
        .expect("签发失败");
    let third_session = auth::authenticate(&db, &third_token)
        .await
        .expect("校验失败")
        .expect("会话应有效")
        .session_id;
    let prev = auth::last_login(&db, &user.id, &third_session)
        .await
        .expect("查上次登录失败");
    assert_eq!(
        prev.ip.as_deref(),
        Some("198.51.100.9"),
        "cli 记录不该被当成「上一次登录」"
    );

    auth::delete_user(&db, &testdb::meta(), &user.email)
        .await
        .ok();
}
