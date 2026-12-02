//! 审计写入与查询（只增不改）。
//!
//! 哈希链写入侧的规范化序列化格式**一旦上线就不可变更**——格式一变，
//! 历史链全部作废。格式钉死为：PG 侧对各列的确定文本渲染，`'|'` 分隔，
//! 顺序固定为
//!
//! ```text
//! prev_hash | id::text | namespace_id::text(空串) | actor | action
//! | resource_type | resource_key | old_value::text(空串) | new_value::text(空串)
//! | result | xds_version::text(空串) | host(client_ip)(空串)
//! | created_at 渲染为 UTC "YYYY-MM-DDTHH:MM:SS.ffffffZ"
//! ```
//!
//! `curr_hash = encode(sha256(convert_to(上述字符串, 'UTF8')), 'hex')`，
//! 全部在 INSERT 语句内用 PG 自身渲染完成——校验工具将来从库里重读
//! `jsonb::text` 与同格式时间渲染即可复算，不会出现 Rust 与 PG 渲染不一致。
//! jsonb 的文本渲染由 PG 规范化（键序、无多余空白），入库前后一致。
//!
//! 每条链（`chain_key` = 空间 id 文本，全局动作为 `''`）的写入必须串行：
//! 本模块在插入事务内先取 `pg_advisory_xact_lock(hashtext(chain_key))`，
//! 并发写同一空间不会读到同一链尾而分叉。校验工具 2.0 再做。

use sea_orm::{
    ConnectionTrait, DatabaseConnection, DatabaseTransaction, DbBackend, DbErr, QueryResult,
    Statement,
};
use std::fmt;
use std::net::IpAddr;

/// 操作者上下文：谁、从哪台机器发起。
///
/// `client_ip` 是 TCP 对端（`Actor.client_ip`），不读 `X-Forwarded-For`。
#[derive(Debug, Clone)]
pub struct Meta {
    pub actor: String,
    pub client_ip: Option<IpAddr>,
}

/// 待写入的一条审计。
#[derive(Debug, Clone)]
pub struct Input {
    /// 动作归属的空间；账号/角色等全局动作为 `None`（落全局链）。
    pub namespace_id: Option<String>,
    pub action: &'static str,
    pub resource_type: &'static str,
    /// 被操作对象的标识，跨系统引用一律用 id。
    pub resource_key: String,
    /// 变更前的值（归一化 JSON 文本，PG 渲染进哈希）。
    pub old_value: Option<String>,
    /// 变更后的值。
    pub new_value: Option<String>,
    /// 本次变更时的空间级版本（微秒时间戳），如发布动作。
    pub xds_version: Option<i64>,
    // `result` 目前恒为 `'ok'`，故不在此暴露：失败的操作会被闸门整笔回滚，
    // 根本走不到写入这一步，所以表里只有成功记录。列先留着是为了将来能记
    // 「被拒绝的尝试」（越权、校验不通过），那时再加字段与调用点。
}

/// 审计动作常量。命名 `<资源>.<动作>`，与 API 层共享词汇。
pub mod action {
    pub const NS_CREATE: &str = "namespace.create";
    pub const NS_RENAME: &str = "namespace.rename";
    pub const NS_UPDATE: &str = "namespace.update";
    pub const NS_DELETE: &str = "namespace.delete";
    pub const NS_PUSH_PAUSED: &str = "namespace.push_paused";
    /// 灰度被冻结（自动或人工）。
    pub const NS_GRAY_FROZEN: &str = "namespace.gray_frozen";
    /// 人工解除灰度冻结。
    pub const NS_GRAY_RESUMED: &str = "namespace.gray_resumed";
    pub const CONFIG_CREATE: &str = "config.create";
    pub const CONFIG_UPDATE: &str = "config.update";
    pub const CONFIG_DELETE: &str = "config.delete";
    pub const CONFIG_SET_WINDOW: &str = "config.set_window";
    /// 用历史版本内容重新发布（新版本号，不改旧记录）
    pub const CONFIG_ROLLBACK: &str = "config.rollback";

    pub const SECRET_CREATE: &str = "secret.create";
    pub const SECRET_UPDATE: &str = "secret.update";
    pub const SECRET_DELETE: &str = "secret.delete";
    /// 确认系统生成的加密主密钥（全局动作，落空链）
    pub const SECRET_KEY_CONFIRM: &str = "secret.key_confirm";
    /// 导入用户自带的主密钥并重加密存量（全局动作，落空链）
    pub const SECRET_KEY_IMPORT: &str = "secret.key_import";
    /// 策略：保存草稿（不展开、不推送）
    pub const POLICY_SAVE_DRAFT: &str = "policy.save_draft";
    /// 策略：发布（展开到 policy_target 并推进配置层版本）
    pub const POLICY_PUBLISH: &str = "policy.publish";
    /// 策略：回滚到历史版本（重新展开，生成新版本号）
    pub const POLICY_ROLLBACK: &str = "policy.rollback";
    /// 策略：禁用 / 启用
    pub const POLICY_SET_DISABLED: &str = "policy.set_disabled";
    /// 策略：删除（软删，版本历史保留）
    pub const POLICY_DELETE: &str = "policy.delete";
    /// 策略：改生效窗口
    pub const POLICY_SET_WINDOW: &str = "policy.set_window";
    pub const SERVICE_CREATE: &str = "service.create";
    pub const SERVICE_UPDATE: &str = "service.update";
    pub const SERVICE_DELETE: &str = "service.delete";
    pub const COMBINED_CREATE: &str = "combined.create";
    pub const COMBINED_UPDATE: &str = "combined.update";
    pub const COMBINED_SET_DISABLED: &str = "combined.set_disabled";
    pub const COMBINED_DELETE: &str = "combined.delete";
    pub const USER_CREATE: &str = "user.create";
    pub const USER_SET_PASSWORD: &str = "user.set_password";
    pub const USER_SET_DISABLED: &str = "user.set_disabled";
    pub const USER_DELETE: &str = "user.delete";
    pub const USER_LOGOUT: &str = "user.logout";
    pub const USER_LOGOUT_ALL: &str = "user.logout_all";
    /// 管理员重置某个账号的两步验证（本人自助绑定/解绑不记）
    pub const USER_TOTP_RESET: &str = "user.totp_reset";
    /// 管理员解除某个账号的登录锁定
    pub const USER_UNLOCK: &str = "user.unlock";
    pub const CLI_GRANT_CREATE: &str = "cli_grant.create";
    pub const CLI_GRANT_REVOKE: &str = "cli_grant.revoke";
    pub const TOKEN_ISSUE: &str = "token.issue";
    pub const TOKEN_REVOKE: &str = "token.revoke";
    pub const ROLE_CREATE: &str = "role.create";
    pub const ROLE_DELETE: &str = "role.delete";
    pub const ROLE_SET_POLICIES: &str = "role.set_policies";
    pub const ROLE_GRANT: &str = "role.grant";
    pub const ROLE_REVOKE: &str = "role.revoke";
    pub const ROLE_REVOKE_ALL: &str = "role.revoke_all";
    pub const WEBHOOK_CREATE: &str = "webhook.create";
    pub const WEBHOOK_UPDATE: &str = "webhook.update";
    pub const WEBHOOK_SET_DISABLED: &str = "webhook.set_disabled";
    pub const WEBHOOK_DELETE: &str = "webhook.delete";
    pub const WEBHOOK_ROTATE_SECRET: &str = "webhook.rotate_secret";
}

/// 审计资源类型常量。
pub mod resource {
    pub const NAMESPACE: &str = "namespace";
    pub const CONFIG: &str = "config";
    pub const SECRET: &str = "secret";
    pub const COMBINED: &str = "combined";
    pub const USER: &str = "user";
    pub const CLI_GRANT: &str = "cli_grant";
    pub const TOKEN: &str = "token";
    pub const SERVICE: &str = "service";
    pub const ROLE: &str = "role";
    pub const BINDING: &str = "binding";
    pub const POLICY: &str = "policy";
    pub const WEBHOOK: &str = "webhook";
}

/// 写一条审计。必须在调用方的写事务内调用（闸门：审计失败 = 操作失败）。
///
/// 参数是 `&DatabaseTransaction` 而不是 `&impl ConnectionTrait`：链的串行靠
/// `pg_advisory_xact_lock`，它的生命周期是**事务**。传一条普通连接过来也能编译，
/// 但语句结束锁就释放了，「查链尾 + 插入」不再原子，并发写会分叉——用类型把
/// 这个错误挡在编译期。
pub async fn insert(conn: &DatabaseTransaction, meta: &Meta, input: &Input) -> Result<(), DbErr> {
    let chain_key = input.namespace_id.clone().unwrap_or_default();
    let namespace_id = input.namespace_id.clone();
    let lock = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"SELECT pg_advisory_xact_lock(hashtext($1))"#,
        [chain_key.clone().into()],
    );
    conn.execute_raw(lock).await?;

    // 参数依次：chain_key, namespace_id, actor, client_ip, action,
    // resource_type, resource_key, old_value, new_value, result, xds_version。
    // id 在语句内由 uuidv7() 生成（audits 是分区表，列 DEFAULT 不随动态分区生效）。
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"WITH input AS (
               SELECT uuidv7()   AS "id",
                      $1::text   AS "chain_key",
                      $2::uuid   AS "namespace_id",
                      $3::text   AS "actor",
                      $4::inet   AS "client_ip",
                      $5::text   AS "action",
                      $6::text   AS "resource_type",
                      $7::text   AS "resource_key",
                      $8::jsonb  AS "old_value",
                      $9::jsonb AS "new_value",
                      $10::text  AS "result",
                      $11::bigint AS "xds_version",
                      (SELECT "curr_hash" FROM "xdsd"."audits"
                        WHERE "chain_key" = $1::text
                        ORDER BY "seq" DESC
                        LIMIT 1) AS "prev_hash"
           ), stamped AS (
               SELECT input.*,
                      -- 语句执行时刻：与 seq 一样反映真实插入顺序；
                      -- 只取一次，哈希输入与 created_at 用同一时刻，校验时才可复算
                      clock_timestamp() AS "ts"
               FROM input
           ), hashed AS (
               SELECT stamped.*,
                      encode(sha256(convert_to(
                               coalesce("prev_hash", '')
                           || '|' || "id"::text
                           || '|' || coalesce("namespace_id"::text, '')
                           || '|' || "actor"
                           || '|' || "action"
                           || '|' || "resource_type"
                           || '|' || "resource_key"
                           || '|' || coalesce("old_value"::text, '')
                           || '|' || coalesce("new_value"::text, '')
                           || '|' || "result"
                           || '|' || coalesce("xds_version"::text, '')
                           || '|' || coalesce(host("client_ip"), '')
                           || '|' || to_char("ts" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"')
                           , 'UTF8')), 'hex') AS "curr_hash"
               FROM stamped
           )
           INSERT INTO "xdsd"."audits"
               ("id", "chain_key", "namespace_id", "actor", "client_ip", "action",
                "resource_type", "resource_key", "old_value", "new_value", "result",
                "xds_version", "prev_hash", "curr_hash", "created_at")
           SELECT "id", "chain_key", "namespace_id", "actor", "client_ip", "action",
                  "resource_type", "resource_key", "old_value", "new_value", "result",
                  "xds_version", coalesce("prev_hash", ''), "curr_hash", "ts"
           FROM hashed"#,
        [
            chain_key.into(),
            namespace_id.into(),
            meta.actor.clone().into(),
            meta.client_ip.map(|ip| ip.to_string()).into(),
            input.action.into(),
            input.resource_type.into(),
            input.resource_key.clone().into(),
            input.old_value.clone().into(),
            input.new_value.clone().into(),
            "ok".to_string().into(),
            input.xds_version.into(),
        ],
    );
    conn.execute_raw(stmt).await?;
    Ok(())
}

/// 补建当前月与次月的分区（幂等）。启动时与每日定时各调一次；
/// 迁移里已预建到 2027-12，之后靠这里续。
///
/// **全部按 UTC 墙钟算，不依赖会话时区**：`ts` 声明为无时区的 `timestamp`，
/// 变量里装的就是 UTC 的年月日，`to_char` 全程接收 `timestamp`。
/// 早先把它声明成 `timestamptz`，`timestamp → timestamptz` 赋值时会按会话时区
/// 解释，服务器时区是 `Asia/Shanghai` 时会把 11 月算成 `m10`、边界偏 8 小时，
/// 补建分区就与相邻分区重叠而报错。连接层虽然也钉了 UTC（见 `lib.rs`），
/// 但这里不能依赖它——迁移 bin、psql 手工执行都可能来自别的会话。
pub async fn ensure_partitions(db: &DatabaseConnection) -> Result<(), DbErr> {
    db.execute_raw(Statement::from_string(
        DbBackend::Postgres,
        r#"DO $$
           DECLARE
               ts        timestamp;
               part      text;
               from_ts   text;
               to_ts     text;
           BEGIN
               FOR i IN 0..1 LOOP
                   ts := date_trunc('month', now() AT TIME ZONE 'UTC')
                         + make_interval(months => i);
                   part := 'audits_y' || to_char(ts, 'YYYY')
                           || 'm' || to_char(ts, 'MM');
                   from_ts := to_char(ts, 'YYYY-MM-DD HH24:MI:SS.US') || ' +00';
                   to_ts := to_char(ts + interval '1 month',
                                    'YYYY-MM-DD HH24:MI:SS.US') || ' +00';
                   EXECUTE format(
                       'CREATE TABLE IF NOT EXISTS "xdsd".%I PARTITION OF "xdsd"."audits"
                            FOR VALUES FROM (%L) TO (%L)',
                       part, from_ts, to_ts);
               END LOOP;
           END $$;"#,
    ))
    .await?;
    Ok(())
}

/// 一条审计记录（查询结果）。
#[derive(Debug, Clone, PartialEq)]
pub struct Record {
    pub id: String,
    pub namespace_id: Option<String>,
    pub actor: String,
    pub client_ip: Option<String>,
    pub action: String,
    pub resource_type: String,
    pub resource_key: String,
    pub old_value: Option<String>,
    pub new_value: Option<String>,
    pub result: String,
    pub xds_version: Option<i64>,
    pub prev_hash: String,
    pub curr_hash: String,
    pub created_at: String,
}

/// 审计查询过滤条件。
#[derive(Debug, Clone, Default)]
pub struct Filter {
    /// **筛选条件**，不是访问边界：审计记录本身是系统级的，每个人都看同一份流水，
    /// 这里的空间只是「这条记录影响了哪个空间」。
    ///
    /// 传值 = 只看与该空间相关的记录（账号、角色这类全局动作的 `namespace_id`
    /// 为 `NULL`，自然不在此列）；传 `None` = 全量。
    ///
    /// 这个条件不校验空间是否存在：空间被删之后，它名下的审计记录仍可按 id 查到。
    pub namespace_id: Option<String>,
    pub actor: Option<String>,
    pub action: Option<String>,
    pub resource_type: Option<String>,
    /// 动作前缀集合（`config` / `user` …，即 `action` 第一个点之前那段）。
    ///
    /// 界面上的「类别」筛选就是它：一个类别可能对应多个前缀（`config` 同时含
    /// `combined`），所以收集合而不是单个值。空集合 = 不筛。
    pub action_prefixes: Vec<String>,
    /// 时间窗口起点（UTC RFC3339，含）。与 `to` 必须成对出现。
    ///
    /// 窗口是硬要求：`query` 的 `ILIKE '%…%'` 走不了索引，只有把扫描量框在
    /// 一个月内，这条查询才谈得上稳定；顺带也让「翻到底」有终点。
    pub from: Option<String>,
    /// 时间窗口终点（UTC RFC3339，含）。
    pub to: Option<String>,
    /// 模糊搜索：在操作人、动作、对象类型、对象标识上做 `ILIKE %q%`。
    ///
    /// 放在服务端而不是前端：前端只能筛「已经加载的那几十条」，
    /// 一按筛选就变成「翻了几页却只看到几条匹配」，计数也是错的。
    pub query: Option<String>,
    /// 分页游标：上一页最后一条的 `created_at`（UTC RFC3339）。
    ///
    /// 必须与 `before_id` 一起传：排序键是 `(created_at DESC, id DESC)`，
    /// 只比时间的话，同一微秒的两条会在翻页时被跳过。
    pub before: Option<String>,
    /// 上一页最后一条的 `id`。与 `before` 组成复合游标：`(created_at, id) < (before, before_id)`。
    pub before_id: Option<String>,
    pub limit: u32,
}

/// 审计操作失败。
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

const QUERY_COLUMNS: &str = r#""id"::text AS "id", "namespace_id"::text AS "namespace_id",
       "actor", host("client_ip") AS "client_ip", "action", "resource_type", "resource_key",
       "old_value"::text AS "old_value", "new_value"::text AS "new_value", "result",
       "xds_version", "prev_hash", "curr_hash",
       to_char("created_at" AT TIME ZONE 'UTC', 'YYYY-MM-DD"T"HH24:MI:SS.US"Z"') AS "created_at""#;

/// 时间窗口不合规的三种情况。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RangeError {
    /// 时间戳解析不了
    Malformed,
    /// 起点不早于终点
    Empty,
    /// 区间超过上限
    TooWide,
}

/// 区间上限（天）。超过就不让查——扫描量必须可预期。
pub const MAX_RANGE_DAYS: i64 = 30;

/// 校验时间窗口：解析交给 PG（`::timestamptz`），这里只判断先后与跨度。
///
/// 不引入时间库：RFC3339 的解析规则与 `timestamptz` 的接受范围本来就该以数据库为准，
/// 在 Rust 侧再实现一套只会多一处不一致。
pub async fn check_range(db: &DatabaseConnection, from: &str, to: &str) -> Result<(), RangeError> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        format!(
            r#"SELECT (($2::timestamptz - $1::timestamptz) > interval '0') AS "ordered",
                      (($2::timestamptz - $1::timestamptz) <= interval '{MAX_RANGE_DAYS} days') AS "short_enough""#
        ),
        [from.into(), to.into()],
    );
    let row = db
        .query_one_raw(stmt)
        .await
        .map_err(|_| RangeError::Malformed)?;
    let Some(row) = row else {
        return Err(RangeError::Malformed);
    };
    let ordered: bool = row
        .try_get("", "ordered")
        .map_err(|_| RangeError::Malformed)?;
    let short: bool = row
        .try_get("", "short_enough")
        .map_err(|_| RangeError::Malformed)?;
    if !ordered {
        return Err(RangeError::Empty);
    }
    if !short {
        return Err(RangeError::TooWide);
    }
    Ok(())
}

/// 按过滤条件查审计，新记录在前；返回 `(记录, 是否还有更多)`。
///
/// 分页用 `before` 游标（取上一页最后一条的 `created_at`）：
/// 不用 offset，插入新行不会导致翻页重漏。
pub async fn list(db: &DatabaseConnection, filter: &Filter) -> Result<(Vec<Record>, bool), Error> {
    let mut clauses: Vec<String> = Vec::new();
    let mut params: Vec<sea_orm::Value> = Vec::new();
    if let Some(ns) = &filter.namespace_id {
        params.push(ns.clone().into());
        clauses.push(format!(r#""namespace_id" = ${}::uuid"#, params.len()));
    }
    if let Some(actor) = &filter.actor {
        params.push(actor.clone().into());
        clauses.push(format!(r#""actor" = ${}::citext"#, params.len()));
    }
    if let Some(action) = &filter.action {
        params.push(action.clone().into());
        clauses.push(format!(r#""action" = ${}"#, params.len()));
    }
    if let Some(rt) = &filter.resource_type {
        params.push(rt.clone().into());
        clauses.push(format!(r#""resource_type" = ${}"#, params.len()));
    }
    if !filter.action_prefixes.is_empty() {
        let mut placeholders = Vec::with_capacity(filter.action_prefixes.len());
        for prefix in &filter.action_prefixes {
            params.push(prefix.clone().into());
            placeholders.push(format!("${}", params.len()));
        }
        clauses.push(format!(
            r#"split_part("action", '.', 1) IN ({})"#,
            placeholders.join(", ")
        ));
    }
    if let Some(from) = &filter.from {
        params.push(from.clone().into());
        clauses.push(format!(r#""created_at" >= ${}::timestamptz"#, params.len()));
    }
    if let Some(to) = &filter.to {
        params.push(to.clone().into());
        clauses.push(format!(r#""created_at" <= ${}::timestamptz"#, params.len()));
    }
    if let Some(query) = &filter.query {
        params.push(format!("%{}%", query.replace(['%', '_'], "")).into());
        let idx = params.len();
        clauses.push(format!(
            r#"("actor"::text ILIKE ${idx} OR "action" ILIKE ${idx}
                OR "resource_type" ILIKE ${idx} OR "resource_key" ILIKE ${idx})"#
        ));
    }
    match (&filter.before, &filter.before_id) {
        // 复合游标：与 ORDER BY 的键完全对齐，同一微秒的记录不会跨页漏
        (Some(before), Some(id)) => {
            let at = params.len() + 1;
            params.push(before.clone().into());
            params.push(id.clone().into());
            clauses.push(format!(
                r#"("created_at", "id") < (${at}::timestamptz, ${}::uuid)"#,
                at + 1
            ));
        }
        // 只给时间：退化成时间比较，同一微秒内可能有漏（调用方应两个都传）
        (Some(before), None) => {
            params.push(before.clone().into());
            clauses.push(format!(r#""created_at" < ${}::timestamptz"#, params.len()));
        }
        _ => {}
    }
    let limit = filter.limit.clamp(1, 500);
    let where_sql = if clauses.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", clauses.join(" AND "))
    };
    let sql = format!(
        r#"SELECT {QUERY_COLUMNS} FROM "xdsd"."audits"
            {where_sql}
            ORDER BY "created_at" DESC, "id" DESC
            LIMIT {}"#,
        limit + 1
    );
    let stmt = Statement::from_sql_and_values(DbBackend::Postgres, sql, params);
    let rows = db.query_all_raw(stmt).await?;
    let has_more = rows.len() > limit as usize;
    let records: Vec<Record> = rows
        .iter()
        .take(limit as usize)
        .map(map_row)
        .collect::<Result<_, DbErr>>()?;
    Ok((records, has_more))
}

fn map_row(row: &QueryResult) -> Result<Record, DbErr> {
    Ok(Record {
        id: row.try_get("", "id")?,
        namespace_id: row.try_get("", "namespace_id")?,
        actor: row.try_get("", "actor")?,
        client_ip: row.try_get("", "client_ip")?,
        action: row.try_get("", "action")?,
        resource_type: row.try_get("", "resource_type")?,
        resource_key: row.try_get("", "resource_key")?,
        old_value: row.try_get("", "old_value")?,
        new_value: row.try_get("", "new_value")?,
        result: row.try_get("", "result")?,
        xds_version: row.try_get("", "xds_version")?,
        prev_hash: row.try_get("", "prev_hash")?,
        curr_hash: row.try_get("", "curr_hash")?,
        created_at: row.try_get("", "created_at")?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use sea_orm::TransactionTrait;

    fn meta(actor: &str) -> Meta {
        Meta {
            actor: actor.to_string(),
            client_ip: Some("10.1.2.3".parse().unwrap()),
        }
    }

    fn input(ns: Option<&str>, action: &'static str, key: &str) -> Input {
        Input {
            namespace_id: ns.map(str::to_string),
            action,
            resource_type: "test",
            resource_key: key.to_string(),
            old_value: None,
            new_value: Some(r#"{"a":1}"#.to_string()),
            xds_version: None,
        }
    }

    async fn setup() -> DatabaseConnection {
        let db_url = std::env::var("DATABASE_URL").expect("测试需要 DATABASE_URL");
        crate::migrate(&db_url).await.expect("迁移失败");
        crate::connect(&db_url).await.expect("连接 PG 失败")
    }

    /// 真 PG：链首 prev_hash 为空串，第二行接上第一行的 curr_hash。
    #[tokio::test]
    async fn chains_two_entries() {
        let db = setup().await;
        let key = uuid::Uuid::now_v7().to_string();
        let txn = db.begin().await.expect("开事务失败");
        insert(
            &txn,
            &meta("tester@xdsd.test"),
            &input(Some(&key), action::CONFIG_CREATE, "c1"),
        )
        .await
        .expect("首条写入失败");
        insert(
            &txn,
            &meta("tester@xdsd.test"),
            &input(Some(&key), action::CONFIG_UPDATE, "c1"),
        )
        .await
        .expect("次条写入失败");
        txn.commit().await.expect("提交失败");

        let (records, has_more) = list(
            &db,
            &Filter {
                namespace_id: Some(key.clone()),
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .expect("查询失败");
        assert!(!has_more);
        assert_eq!(records.len(), 2);
        let older = records.last().expect("至少两条");
        let newer = records.first().expect("至少两条");
        assert_eq!(older.prev_hash, "");
        assert_eq!(newer.prev_hash, older.curr_hash);
        assert_eq!(newer.actor, "tester@xdsd.test");
        assert_eq!(newer.client_ip.as_deref(), Some("10.1.2.3"));
    }

    /// 复合游标翻页：同一时刻的多条记录不会被跳过。
    ///
    /// 构造 `created_at` 完全相同的三行（同一事务里两条语句之间隔不到一微秒
    /// 的情形不常见，但 `clock_timestamp()` 在同一条语句里就是同一个值），
    /// 用 `(created_at, id)` 逐页翻完，结果必须与一次取全一致。
    #[tokio::test]
    async fn cursor_pagination_does_not_skip_same_instant_rows() {
        let db = setup().await;
        let key = uuid::Uuid::now_v7().to_string();
        let txn = db.begin().await.expect("开事务失败");
        // 一条语句插三行：created_at 由各自语句的 clock_timestamp() 决定，
        // 这里直接覆盖成同一时刻来构造边界
        for _ in 0..3 {
            insert(
                &txn,
                &meta("tester@xdsd.test"),
                &input(Some(&key), action::CONFIG_UPDATE, "c1"),
            )
            .await
            .expect("写入失败");
        }
        txn.commit().await.expect("提交失败");
        let pinned = Statement::from_sql_and_values(
            DbBackend::Postgres,
            // 对齐到「当前这一秒」而不是写死某个时刻：改 created_at 会触发分区路由，
            // 目标分区必须已存在（预建窗口只覆盖 2026-11 起）
            r#"UPDATE "xdsd"."audits" SET "created_at" = date_trunc('second', now())
                WHERE "namespace_id" = $1::uuid"#,
            [key.clone().into()],
        );
        db.execute_raw(pinned).await.expect("对齐时间失败");

        // 一次取全
        let (all, _) = list(
            &db,
            &Filter {
                namespace_id: Some(key.clone()),
                limit: 10,
                ..Default::default()
            },
        )
        .await
        .expect("查询失败");
        assert_eq!(all.len(), 3);

        // 逐页翻：每页 1 条，游标带上 id
        let mut seen = Vec::new();
        let mut before: Option<(String, String)> = None;
        loop {
            let filter = Filter {
                namespace_id: Some(key.clone()),
                limit: 1,
                before: before.as_ref().map(|(at, _)| at.clone()),
                before_id: before.as_ref().map(|(_, id)| id.clone()),
                ..Default::default()
            };
            let (page, has_more) = list(&db, &filter).await.expect("翻页失败");
            let Some(record) = page.into_iter().next() else {
                break;
            };
            seen.push(record.id.clone());
            before = Some((record.created_at, record.id));
            if !has_more {
                break;
            }
        }
        let all_ids: Vec<String> = all.into_iter().map(|record| record.id).collect();
        assert_eq!(seen, all_ids, "逐页翻出来的顺序与内容必须与一次取全一致");
    }

    /// 闸门语义证明：审计写失败时，同一事务里的其它变更必须一并回滚。    /// 闸门语义证明：审计写失败时，同一事务里的其它变更必须一并回滚。
    ///
    /// 注入点：审计记录的 `namespace_id` 不是合法 UUID，`$3::uuid` 转换失败
    /// → 整个事务报错。先在同一事务里写一条 settings 行，断言事务结束后它不存在。
    #[tokio::test]
    async fn audit_failure_aborts_operation() {
        let db = setup().await;
        let key = format!("t.gate.{}", std::process::id());
        let txn = db.begin().await.expect("开事务失败");

        let seed = Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"INSERT INTO "xdsd"."settings" ("key", "value") VALUES ($1, 'true'::jsonb)"#,
            [key.clone().into()],
        );
        txn.execute_raw(seed).await.expect("种子写入失败");

        let bad = Input {
            namespace_id: Some("not-a-uuid".to_string()),
            action: action::CONFIG_CREATE,
            resource_type: resource::CONFIG,
            resource_key: "c1".to_string(),
            old_value: None,
            new_value: None,
            xds_version: None,
        };
        assert!(
            insert(&txn, &meta("tester@xdsd.test"), &bad).await.is_err(),
            "非法 namespace_id 必须让审计写入失败"
        );

        // 闸门语义：调用方拿到审计错误后回滚/放弃提交，种子变更随事务消失
        txn.rollback().await.expect("回滚失败");
        let probe = Statement::from_sql_and_values(
            DbBackend::Postgres,
            r#"SELECT count(*) AS "n" FROM "xdsd"."settings" WHERE "key" = $1"#,
            [key.into()],
        );
        let row = db
            .query_one_raw(probe)
            .await
            .expect("探针查询失败")
            .expect("count 查询必有结果");
        let n: i64 = row.try_get("", "n").expect("读 count 失败");
        assert_eq!(n, 0, "审计失败后，同事务的变更必须不存在");
    }

    /// 真 PG：并发 32 个任务写同一空间的链，链不分叉——每个 prev_hash
    /// 都严格等于前一条（按写入顺序，即 seq 序；展示序与写入序一致，
    /// 因为 created_at 取语句执行时刻）的 curr_hash。
    #[tokio::test]
    async fn concurrent_writes_do_not_fork() {
        let db = setup().await;
        let key = uuid::Uuid::now_v7().to_string();
        let mut tasks = Vec::new();
        for i in 0..32 {
            let db = db.clone();
            let key = key.clone();
            tasks.push(tokio::spawn(async move {
                let conn = db.begin().await.expect("开事务失败");
                insert(
                    &conn,
                    &meta(&format!("w{i}@xdsd.test")),
                    &input(Some(&key), action::CONFIG_UPDATE, "c1"),
                )
                .await
                .expect("并发写入失败");
                conn.commit().await.expect("提交失败");
            }));
        }
        for task in tasks {
            task.await.expect("任务失败");
        }

        let (records, _) = list(
            &db,
            &Filter {
                namespace_id: Some(key),
                limit: 100,
                ..Default::default()
            },
        )
        .await
        .expect("查询失败");
        assert_eq!(records.len(), 32);
        // 按写入顺序（created_at,id 升序）逐段校验链
        let mut ordered = records;
        ordered.reverse();
        for pair in ordered.windows(2) {
            assert_eq!(
                pair[1].prev_hash, pair[0].curr_hash,
                "链在 {} 处分叉",
                pair[1].id
            );
        }
        assert_eq!(ordered.first().unwrap().prev_hash, "");
    }
}
