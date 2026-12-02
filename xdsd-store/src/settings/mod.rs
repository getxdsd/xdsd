//! 系统设置：键值表 `settings`，**库里只存值，定义全在代码里**。
//!
//! 只有**一份**定义清单，每项带 `visible` / `public` / `editable`
//! 三个开关：可见的进设置页，公开的免登录可读，可编辑的能通过通用接口改。
//!
//! 另外有一类**不算设置**：内部状态键（如 [`CLI_ACK_KEY`]）是运行期标记，不在清单里，
//! 不展示、不多语言，只在代码里用常量引用。

use sea_orm::{ConnectionTrait, DatabaseConnection, DbBackend, DbErr, Statement, TransactionTrait};
use std::collections::BTreeMap;
use std::fmt;

use xdsd_core::settings::{Invalid, SettingDef, SettingEntry, validate};

use crate::audit;

pub mod defs;

pub use defs::{
    DATA_PLANE_AUTH_KEY, DATA_PLANE_AUTH_OFF, DATA_PLANE_AUTH_REQUIRED, GROUP_COMMON,
    GROUP_DATA_PLANE, GROUP_PUSH, GROUP_SECURITY, GROUPS, LOGIN_MAX_FAILURES_KEY,
    MASTER_KEY_ORIGIN_SYSTEM, MASTER_KEY_ORIGIN_USER, PUSH_PAUSED_KEY, SECRETS_MASTER_KEY,
    SETTINGS, TOTP_REQUIRED_KEY, UI_TITLE_KEY, find,
};

/// 「CLI 通道授权提示已确认」的键。值是确认时间（RFC3339 字符串）。
///
/// **内部状态，不是设置项**：这条提示是「这台控制面开了 CLI 通道」的告知，跟谁登录
/// 无关，也不该出现在设置页里。重签/新建授权时清掉它——凭据换了就该重新提示。
pub const CLI_ACK_KEY: &str = "cli.acknowledged_at";

#[derive(Debug)]
pub enum Error {
    Db(DbErr),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Db(err) => write!(f, "数据库错误: {err}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<DbErr> for Error {
    fn from(err: DbErr) -> Self {
        crate::notify_db_error(&err);
        Self::Db(err)
    }
}

/// 读一个布尔开关；键不存在时返回 `None`。
pub async fn get_bool(db: &DatabaseConnection, key: &str) -> Result<Option<bool>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "value"::text AS "value" FROM "xdsd"."settings" WHERE "key" = $1"#,
        [key.into()],
    );
    let Some(row) = db.query_one_raw(stmt).await.map_err(Error::Db)? else {
        return Ok(None);
    };
    let raw: String = row.try_get("", "value").map_err(Error::Db)?;
    match raw.trim() {
        "true" => Ok(Some(true)),
        "false" => Ok(Some(false)),
        other => Err(Error::Db(DbErr::Type(format!(
            "开关 `{key}` 的值不是布尔：{other}"
        )))),
    }
}

/// 写一个布尔开关（upsert）。
pub async fn set_bool(db: &DatabaseConnection, key: &str, value: bool) -> Result<(), Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."settings" ("key", "value")
           VALUES ($1, $2::jsonb)
           ON CONFLICT ("key") DO UPDATE
              SET "value" = EXCLUDED."value", "updated_at" = now()"#,
        [
            key.into(),
            if value { "true" } else { "false" }.to_string().into(),
        ],
    );
    db.execute_raw(stmt).await.map_err(Error::Db)?;
    Ok(())
}

/// 读一条文本值；键不存在返回 `None`。
///
/// `#>> '{}'` 取 jsonb 标量的文本表示——字符串会自动去掉外层引号，
/// 不用手工剥。
pub async fn get_text(db: &DatabaseConnection, key: &str) -> Result<Option<String>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "value" #>> '{}' AS "value" FROM "xdsd"."settings" WHERE "key" = $1"#,
        [key.into()],
    );
    let Some(row) = db.query_one_raw(stmt).await.map_err(Error::Db)? else {
        return Ok(None);
    };
    row.try_get("", "value").map_err(Error::Db)
}

/// 写一条文本值（upsert）。
pub async fn set_text(db: &DatabaseConnection, key: &str, value: &str) -> Result<(), Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."settings" ("key", "value")
           VALUES ($1, to_jsonb($2::text))
           ON CONFLICT ("key") DO UPDATE
              SET "value" = EXCLUDED."value", "updated_at" = now()"#,
        [key.into(), value.to_string().into()],
    );
    db.execute_raw(stmt).await.map_err(Error::Db)?;
    Ok(())
}

/// 读一条设置的原始 JSON 值；键不存在返回 `None`。
pub async fn get_json(
    db: &DatabaseConnection,
    key: &str,
) -> Result<Option<serde_json::Value>, Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "value"::text AS "value" FROM "xdsd"."settings" WHERE "key" = $1"#,
        [key.into()],
    );
    let Some(row) = db.query_one_raw(stmt).await.map_err(Error::Db)? else {
        return Ok(None);
    };
    let raw: String = row.try_get("", "value").map_err(Error::Db)?;
    serde_json::from_str(&raw).map(Some).map_err(|err| {
        Error::Db(DbErr::Json(format!(
            "设置 `{key}` 的值不是合法 JSON：{err}"
        )))
    })
}

/// 一批设置的当前值（**一次查询**取回，缺的用定义里的 `default` 补齐）。
async fn values_of(
    db: &DatabaseConnection,
    defs: &[&'static SettingDef],
) -> Result<BTreeMap<String, serde_json::Value>, Error> {
    let keys: Vec<String> = defs.iter().map(|def| def.key.clone()).collect();
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT "key", "value"::text AS "value" FROM "xdsd"."settings" WHERE "key" = ANY($1)"#,
        [keys.into()],
    );
    let rows = db.query_all_raw(stmt).await.map_err(Error::Db)?;
    let mut stored: BTreeMap<String, serde_json::Value> = BTreeMap::new();
    for row in rows {
        let key: String = row.try_get("", "key").map_err(Error::Db)?;
        let raw: String = row.try_get("", "value").map_err(Error::Db)?;
        let value = serde_json::from_str(&raw).map_err(|err| {
            Error::Db(DbErr::Json(format!(
                "设置 `{key}` 的值不是合法 JSON：{err}"
            )))
        })?;
        stored.insert(key, value);
    }

    Ok(defs
        .iter()
        .map(|def| {
            let value = stored
                .get(&def.key)
                .cloned()
                .unwrap_or_else(|| def.default.clone());
            (def.key.clone(), value)
        })
        .collect())
}

/// 全部**可见**的普通设置 + 当前值，顺序沿用定义里的顺序（即设置页的展示顺序）。
///
/// 主密钥这一项的值恒为空串：它是「可写不可读」的，读接口不该把密钥材料交出去。
/// 前端因此看到的是一个空输入框，填新值就是换钥。
pub async fn list_common(db: &DatabaseConnection) -> Result<Vec<SettingEntry>, Error> {
    let defs: Vec<&'static SettingDef> = SETTINGS.iter().filter(|def| def.visible).collect();
    let mut values = values_of(db, &defs).await?;
    Ok(defs
        .into_iter()
        .map(|def| SettingEntry {
            // 值与定义按同一批 key 组装，取不到不可能；真取不到也只会是 null
            value: masked_value(def, values.remove(&def.key)),
            def: def.clone(),
        })
        .collect())
}

/// 对外可见的值：主密钥一律空串，其余按库里的（缺省 `null`）。
fn masked_value(def: &SettingDef, stored: Option<serde_json::Value>) -> serde_json::Value {
    if def.key == SECRETS_MASTER_KEY {
        return serde_json::Value::String(String::new());
    }
    stored.unwrap_or(serde_json::Value::Null)
}

/// `public = true` 的普通设置的值（免登录可读的那几个）。库里没有就用 `default`。
pub async fn public_values(
    db: &DatabaseConnection,
) -> Result<BTreeMap<String, serde_json::Value>, Error> {
    let defs: Vec<&'static SettingDef> = SETTINGS.iter().filter(|def| def.public).collect();
    values_of(db, &defs).await
}

/// 写入一条普通设置：先按定义校验，再落库，回写后的完整项。
///
/// 不在清单里的键（内部状态、拼错的名字）返回 `None`，调用方回 404；定义里标了
/// `editable = false` 的项返回 [`PutError::NotEditable`]。
///
/// 主密钥是唯一带副作用的项：它的值就是密钥本身，换掉必须连带把存量密文重加密
/// （否则旧密文的 `key_id` 对不上新钥，全部解不开），所以走 [`crate::secret::import_master_key`]
/// 而不是普通落库。特判留在这里而不是路由层，是为了让「谁能改」和「改完要做什么」
/// 落在同一处——路由层只认 `settings:write`，不该知道某个 key 背后的副作用。
pub async fn put_common(
    db: &DatabaseConnection,
    meta: &audit::Meta,
    key: &str,
    value: &serde_json::Value,
) -> Result<Option<SettingEntry>, PutError> {
    let Some(def) = defs::find(key) else {
        return Ok(None);
    };
    if !def.editable {
        return Err(PutError::NotEditable);
    }
    validate(def, value).map_err(PutError::Invalid)?;

    if key == SECRETS_MASTER_KEY {
        let text = value
            .as_str()
            .ok_or(PutError::Invalid(Invalid::NotText))?
            .to_string();
        // 留空 = 不改：这一项在页面上是个空框，用户不填就不该触发换钥
        if text.trim().is_empty() {
            return Ok(Some(SettingEntry {
                def: def.clone(),
                value: serde_json::Value::String(String::new()),
            }));
        }
        crate::secret::import_master_key(db, meta, &text)
            .await
            .map_err(|err| match err {
                crate::secret::Error::MasterKeyState(message) => {
                    PutError::MasterKey(message.to_string())
                }
                crate::secret::Error::Crypto(err) => PutError::MasterKey(err.to_string()),
                other => PutError::Db(Error::Db(DbErr::Custom(other.to_string()))),
            })?;
        // 值已由换钥流程写入；回给调用方的仍然是空串，不回传密钥材料
        return Ok(Some(SettingEntry {
            def: def.clone(),
            value: serde_json::Value::String(String::new()),
        }));
    }

    let json = serde_json::to_string(value)
        .map_err(|err| Error::Db(DbErr::Json(format!("设置 `{key}` 无法序列化：{err}"))))?;
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"INSERT INTO "xdsd"."settings" ("key", "value")
           VALUES ($1, $2::jsonb)
           ON CONFLICT ("key") DO UPDATE
              SET "value" = EXCLUDED."value", "updated_at" = now()"#,
        [key.into(), json.into()],
    );
    if key == TOTP_REQUIRED_KEY && value.as_bool() == Some(true) {
        // 开关与会话吊销必须一起提交，否则中途失败会留下「已强制但旧会话仍有效」。
        let txn = db
            .begin()
            .await
            .map_err(|err| PutError::Db(Error::Db(err)))?;
        txn.execute_raw(stmt)
            .await
            .map_err(|err| PutError::Db(Error::Db(err)))?;
        revoke_unenrolled_sessions(&txn).await?;
        txn.commit()
            .await
            .map_err(|err| PutError::Db(Error::Db(err)))?;
    } else {
        db.execute_raw(stmt).await.map_err(Error::Db)?;
    }

    Ok(Some(SettingEntry {
        def: def.clone(),
        value: value.clone(),
    }))
}

/// 吊销所有「没有完成两步验证绑定」的账号的会话。
///
/// 只动真人会话：`cli` 通道的行没有 `user_id`，它本来就不属于某个人。
async fn revoke_unenrolled_sessions(db: &impl ConnectionTrait) -> Result<(), Error> {
    let stmt = Statement::from_string(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."sessions" s
              SET "revoked_at" = now()
            WHERE s."revoked_at" IS NULL
              AND s."user_id" IS NOT NULL
              AND NOT EXISTS (
                    SELECT 1 FROM "xdsd"."user_totp" t
                     WHERE t."user_id" = s."user_id"
                       AND t."confirmed_at" IS NOT NULL)"#,
    );
    let revoked = db
        .execute_raw(stmt)
        .await
        .map_err(Error::Db)?
        .rows_affected();
    if revoked > 0 {
        tracing::info!(revoked, "强制两步验证已打开，未绑定账号的会话已吊销");
    }
    Ok(())
}

/// 写普通设置失败的原因。
#[derive(Debug)]
pub enum PutError {
    Invalid(Invalid),
    /// 定义里标了只读
    NotEditable,
    /// 值本身形状对，但这一项改不了（目前只有主密钥：解析失败、与当前密钥相同等）
    MasterKey(String),
    Db(Error),
}

impl fmt::Display for PutError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invalid(invalid) => write!(f, "{invalid}"),
            Self::NotEditable => write!(f, "这一项是只读的"),
            Self::MasterKey(message) => write!(f, "{message}"),
            Self::Db(err) => write!(f, "{err}"),
        }
    }
}

impl std::error::Error for PutError {}

impl From<Error> for PutError {
    fn from(err: Error) -> Self {
        Self::Db(err)
    }
}

/// 删一条键（不存在也算成功）。
pub async fn delete(db: &DatabaseConnection, key: &str) -> Result<(), Error> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"DELETE FROM "xdsd"."settings" WHERE "key" = $1"#,
        [key.into()],
    );
    db.execute_raw(stmt).await.map_err(Error::Db)?;
    Ok(())
}

/// 记下「CLI 通道提示已确认」，值用当前 UTC 时间。
pub async fn set_cli_ack(db: &DatabaseConnection) -> Result<(), Error> {
    let now = now_rfc3339(db).await?;
    set_text(db, CLI_ACK_KEY, &now).await
}

/// 「CLI 通道提示」的确认时间；没确认过返回 `None`。
pub async fn cli_ack_at(db: &DatabaseConnection) -> Result<Option<String>, Error> {
    get_text(db, CLI_ACK_KEY).await
}

/// 清掉确认标记——凭据换了就该重新提示。
pub async fn clear_cli_ack(db: &DatabaseConnection) -> Result<(), Error> {
    delete(db, CLI_ACK_KEY).await
}

/// 数据面是否要求凭证。**读失败或值不认识都返回 `true`**（fail closed）。
pub async fn data_plane_auth_required(db: &DatabaseConnection) -> bool {
    match get_text(db, DATA_PLANE_AUTH_KEY).await {
        Ok(Some(value)) => value.trim() != DATA_PLANE_AUTH_OFF,
        Ok(None) => true,
        Err(err) => {
            tracing::warn!(error = %err, "数据面鉴权开关读取失败，按要求凭证处理");
            true
        }
    }
}

/// 从库里取当前 UTC 时间（与其它 `*_at` 列的时钟保持一致，不用进程时钟）。
async fn now_rfc3339(db: &DatabaseConnection) -> Result<String, Error> {
    let stmt = Statement::from_string(
        DbBackend::Postgres,
        r#"SELECT to_char(now() AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "now""#,
    );
    let row = db
        .query_one_raw(stmt)
        .await
        .map_err(Error::Db)?
        .ok_or_else(|| Error::Db(DbErr::RecordNotFound("now() 应总有结果".into())))?;
    row.try_get("", "now").map_err(Error::Db)
}

#[cfg(test)]
mod tests {
    use super::*;
    /// 真 PG：没写过 → None；写 true → true；再写 false → false（upsert 不报冲突）
    #[tokio::test]
    async fn roundtrips_boolean_switches() {
        let db_url = std::env::var("DATABASE_URL").expect("测试需要 DATABASE_URL");
        crate::migrate(&db_url).await.expect("迁移失败");
        let db = crate::connect(&db_url).await.expect("连接 PG 失败");

        let key = format!("t.switch.{}", std::process::id());
        assert_eq!(get_bool(&db, &key).await.expect("读失败"), None);

        set_bool(&db, &key, true).await.expect("写失败");
        assert_eq!(get_bool(&db, &key).await.expect("读失败"), Some(true));

        set_bool(&db, &key, false).await.expect("写失败");
        assert_eq!(get_bool(&db, &key).await.expect("读失败"), Some(false));

        // 清理
        let stmt = Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"DELETE FROM "xdsd"."settings" WHERE "key" = $1"#,
            [key.into()],
        );
        db.execute_raw(stmt).await.expect("清理失败");
    }

    fn test_meta() -> audit::Meta {
        audit::Meta {
            actor: "test@xdsd.test".into(),
            client_ip: None,
        }
    }

    /// 公开值只来自代码里标了 `public` 的项；库里没有记录时用 `default`；
    /// 写入后立刻生效；绝密键/内部状态键写不进去。
    #[tokio::test]
    async fn public_and_common_reads_follow_the_definition() {
        let db_url = std::env::var("DATABASE_URL").expect("测试需要 DATABASE_URL");
        crate::migrate(&db_url).await.expect("迁移失败");
        let db = crate::connect(&db_url).await.expect("连接 PG 失败");

        // 先把被改过的键恢复成默认，避免上一次跑的残留影响结论
        delete(&db, UI_TITLE_KEY).await.expect("清理失败");

        // 库里没有记录 → 用定义里的默认值
        let public = public_values(&db).await.expect("读公开失败");
        assert_eq!(
            public.get(UI_TITLE_KEY).and_then(|value| value.as_str()),
            Some("xdsd"),
            "缺省应回默认值"
        );
        assert!(
            !public.contains_key(DATA_PLANE_AUTH_KEY),
            "`public = false` 的项不该出现在公开值里"
        );
        assert!(
            !public.contains_key(SECRETS_MASTER_KEY),
            "绝密项永远不该出现在公开值里"
        );

        // 写入 → 公开值与设置列表都跟着变
        let entry = put_common(
            &db,
            &test_meta(),
            UI_TITLE_KEY,
            &serde_json::json!("运维台"),
        )
        .await
        .expect("写失败")
        .expect("应认得这个键");
        assert_eq!(entry.value, serde_json::json!("运维台"));
        let public = public_values(&db).await.expect("读公开失败");
        assert_eq!(
            public.get(UI_TITLE_KEY).and_then(|value| value.as_str()),
            Some("运维台")
        );

        // 列表包含可见项（含不可公开的），按定义顺序
        let listed = list_common(&db).await.expect("读设置失败");
        assert!(
            listed
                .iter()
                .any(|entry| entry.def.key == DATA_PLANE_AUTH_KEY),
            "可见项都该出现在列表里"
        );
        // 主密钥进列表，但**值是空串**：可写不可读
        let master_key = listed
            .iter()
            .find(|entry| entry.def.key == SECRETS_MASTER_KEY)
            .expect("主密钥应出现在设置页里");
        assert_eq!(
            master_key.value,
            serde_json::json!(""),
            "密钥材料不能通过读接口出去"
        );

        // 校验不过：类型错、超长
        assert!(matches!(
            put_common(
                &db,
                &test_meta(),
                PUSH_PAUSED_KEY,
                &serde_json::json!("true")
            )
            .await,
            Err(PutError::Invalid(Invalid::NotBool))
        ));
        assert!(matches!(
            put_common(
                &db,
                &test_meta(),
                UI_TITLE_KEY,
                &serde_json::json!("x".repeat(33))
            )
            .await,
            Err(PutError::Invalid(Invalid::TooLong(32)))
        ));

        // 主密钥走通用写入：值不是合法密钥时给出原因，而不是假装它不存在
        assert!(matches!(
            put_common(
                &db,
                &test_meta(),
                SECRETS_MASTER_KEY,
                &serde_json::json!("x")
            )
            .await,
            Err(PutError::MasterKey(_))
        ));
        // 空值 = 不改：原样返回，且不该走到换钥
        let before = crate::secret::test_master_key_value(&db)
            .await
            .expect("读密钥失败");
        let entry = put_common(
            &db,
            &test_meta(),
            SECRETS_MASTER_KEY,
            &serde_json::json!(""),
        )
        .await
        .expect("空值不该报错")
        .expect("主密钥是可见项，应返回 entry");
        assert_eq!(entry.value, serde_json::json!(""), "回给调用方的仍是空串");
        assert_eq!(
            crate::secret::test_master_key_value(&db)
                .await
                .expect("读密钥失败"),
            before,
            "空值不该换钥"
        );
        // 内部状态键不在清单里：找不到 → None（调用方回 404）
        assert!(
            put_common(&db, &test_meta(), CLI_ACK_KEY, &serde_json::json!("x"))
                .await
                .expect("不该报错")
                .is_none(),
            "内部状态键不是设置项"
        );

        // 复位
        delete(&db, UI_TITLE_KEY).await.expect("清理失败");
    }
}
