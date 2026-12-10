//! xdsd 的存储层：PostgreSQL（配置与审计）+ Redis（注册活性层）。

pub mod audit;
pub mod auth;
pub mod availability;
pub mod avatar;
pub mod combined;
pub mod config;
pub mod crypto;
pub mod deletion;
pub mod instance;
pub mod login_lock;
pub mod maintenance;
pub mod namespace;
pub mod policy;
pub mod proxy_token;
pub mod push_result;
pub mod rbac;
pub mod redis;
pub mod secret;
pub mod service;
pub mod settings;
pub mod timeline;
pub mod totp;
pub mod webhook;

/// 上层使用的数据库句柄类型，避免各 crate 直接依赖 `sea-orm`。
pub type Db = DatabaseConnection;

/// 把 `DbErr` 归成一个**有限枚举的代码**（SQLSTATE 或静态类别），用于运行统计。
///
/// 只回代码不回原文：`DbErr` 的 Display 里带 SQL 与参数，进监控系统就等于把库结构
/// 和数据一起交出去；而排障真正需要的是「23505 唯一键冲突」这种可以查手册的代码。
pub fn db_error_code(err: &DbErr) -> String {
    use sea_orm::error::RuntimeErr;
    match err {
        // 连接池打满：不是 SQL 错误，但这是最常见的一类「数据库错误」
        DbErr::ConnectionAcquire(_) => "pool_exhausted".to_string(),
        DbErr::Conn(RuntimeErr::SqlxError(source))
        | DbErr::Exec(RuntimeErr::SqlxError(source))
        | DbErr::Query(RuntimeErr::SqlxError(source)) => source
            .as_database_error()
            .and_then(|db| db.code())
            .map(|code| code.to_string())
            .unwrap_or_else(|| "sqlx_other".to_string()),
        DbErr::RecordNotFound(_) => "not_found".to_string(),
        DbErr::Json(_) => "json".to_string(),
        _ => "other".to_string(),
    }
}

/// 连接池水位：`(当前连接数, 空闲连接数, 上限)`。
///
/// 只在**抓取指标**这类低频路径上调用：`size()` / `num_idle()` 是原子读，但仍然不该进
/// 请求热路径——控制面不需要毫秒级的池水位，抓取那一刻的值足够回答「池子够不够用」。
///
/// 非 PostgreSQL 连接返回 `None`：本产品只跑 PG，这里保持不 panic 是为了让测试能复用它。
pub fn pool_stats(db: &Db) -> Option<(u32, u32, u32)> {
    if db.get_database_backend() != DbBackend::Postgres {
        return None;
    }
    let pool = db.get_postgres_connection_pool();
    Some((
        pool.size(),
        pool.num_idle() as u32,
        pool.options().get_max_connections(),
    ))
}

/// 数据库错误的上报钩子。
///
/// store 不该依赖上层的指标模块（分层方向相反），所以这里只留一个函数指针：
/// 进程启动时由上层的 `metrics` 装上，之后每个 `DbErr → Error` 的转换都会调用它。
static DB_ERROR_HOOK: std::sync::OnceLock<fn(&DbErr)> = std::sync::OnceLock::new();
/// 安装数据库错误钩子（重复调用无副作用，只有第一次生效）。
pub fn set_db_error_hook(hook: fn(&DbErr)) {
    let _ = DB_ERROR_HOOK.set(hook);
}

/// 通知一次数据库错误。没装钩子时什么都不做（测试里常见）。
pub(crate) fn notify_db_error(err: &DbErr) {
    if let Some(hook) = DB_ERROR_HOOK.get() {
        hook(err);
    }
}

use migration::MigratorTrait;
use sea_orm::{
    ConnectOptions, ConnectionTrait, Database, DatabaseConnection, DbBackend, DbErr, Statement,
};
use std::time::Duration;

/// 迁移期间持有的 advisory lock 键，防多个进程同时建表。
const MIGRATION_LOCK_KEY: i64 = 0x7864_7364;

/// 建立运行期 PostgreSQL 连接池。连接串由调用方提供，本函数不读环境变量。
pub async fn connect(database_url: &str) -> Result<DatabaseConnection, DbErr> {
    let mut options = ConnectOptions::new(database_url);
    options
        .max_connections(10)
        .min_connections(1)
        .connect_timeout(Duration::from_secs(5))
        .acquire_timeout(Duration::from_secs(5))
        .set_schema_search_path("xdsd,public")
        .map_sqlx_postgres_opts(|opts| opts.options([("timezone", "UTC")]));

    Database::connect(options).await
}

/// 执行全部未应用的迁移；已应用的不会重跑。
///
/// 用一条独立连接（`search_path = public`）执行，跑完即关闭：迁移记录表与业务表
/// 不在同一个 schema，混用同一条连接会让记录表跟着业务 schema 的 `down` 一起消失。
pub async fn migrate(database_url: &str) -> Result<(), DbErr> {
    let mut options = ConnectOptions::new(database_url);
    options
        .max_connections(1)
        .min_connections(1)
        .connect_timeout(Duration::from_secs(5))
        .acquire_timeout(Duration::from_secs(5))
        .set_schema_search_path("public")
        .map_sqlx_postgres_opts(|opts| opts.options([("timezone", "UTC")]));
    let db = Database::connect(options).await?;
    // 并发启动时只让一个进程建表，其余等锁后看到已应用状态直接返回
    let locked = db
        .execute_unprepared(&format!("SELECT pg_advisory_lock({MIGRATION_LOCK_KEY})"))
        .await;
    let result = match locked {
        // 迁移完顺手把分区表补上：迁移只预建「建库那一刻的当月+次月」，而日切、
        // 跨午夜拆分都要写「昨天」，事件表还会跨月持续写入。放在这里是为了让
        // **所有**入口一致——生产启动、测试、CI 都走 migrate，谁都不必记得单独补一次
        Ok(_) => match migration::Migrator::up(&db, None).await {
            Ok(()) => match availability::ensure_partitions(&db).await {
                Ok(()) => instance::ensure_partitions(&db).await,
                Err(err) => Err(err),
            },
            Err(err) => Err(err),
        },
        Err(err) => Err(err),
    };
    // 关闭连接即释放会话级 advisory lock
    db.close().await?;
    result
}

/// 为指定空间分配下一个版本号。
///
/// 单条 `UPDATE ... RETURNING` 靠行锁串行化，并发调用不会拿到重复值；
/// 规则与 `xdsd_core::version::next` 一致：取 `max(now_us, 当前版本 + 1)`。
pub async fn next_version(
    db: &impl ConnectionTrait,
    namespace_id: &str,
    now_us: i64,
) -> Result<i64, DbErr> {
    let stmt = Statement::from_sql_and_values(
        DbBackend::Postgres,
        r#"UPDATE "xdsd"."namespaces"
              SET "version" = GREATEST($1::bigint, "version" + 1)
            WHERE "id" = $2::uuid
        RETURNING "version""#,
        [now_us.into(), namespace_id.into()],
    );
    let row = db.query_one_raw(stmt).await?;
    let Some(row) = row else {
        return Err(DbErr::RecordNotFound(format!("空间 {namespace_id} 不存在")));
    };
    row.try_get::<i64>("", "version")
}

/// 当前时刻的微秒时间戳（UTC 纪元起），用作版本号候选值。
///
/// 系统时钟读不到时返回 0：`next_version` 取 `max(now_us, 上版 + 1)`，
/// 0 会退化成「严格递增 +1」，不会产生回退的版本号。
pub fn now_us() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_micros() as i64)
        .unwrap_or_default()
}

/// Crate 名称。
pub fn name() -> &'static str {
    env!("CARGO_PKG_NAME")
}

/// Crate 版本。
pub fn version() -> &'static str {
    env!("CARGO_PKG_VERSION")
}

#[cfg(test)]
mod tests {
    #[test]
    fn reports_own_identity() {
        assert_eq!(super::name(), "xdsd-store");
        assert_eq!(super::version(), env!("CARGO_PKG_VERSION"));
    }
}
