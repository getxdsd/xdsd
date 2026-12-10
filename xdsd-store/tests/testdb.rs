//! 各集成测试二进制的共享设施。
//!
//! 每个测试二进制都 `mod testdb;` 一次，各自用到的子集不同，未用到的不算死代码。
#![allow(dead_code)]

use tokio::sync::OnceCell;

static MIGRATED: OnceCell<()> = OnceCell::const_new();

/// 每个测试 runtime 单独建连接池；迁移在本测试进程内只执行一次。
///
/// 天表分区不必单独补：`migrate` 内部已经调了 `availability::ensure_partitions`
/// （上月/当月/次月），测试与生产走的是同一条路。
pub async fn db() -> xdsd_store::Db {
    let url = std::env::var("DATABASE_URL").expect("测试需要 DATABASE_URL");
    let migrate_url = url.clone();
    MIGRATED
        .get_or_init(move || async move {
            xdsd_store::migrate(&migrate_url).await.expect("迁移失败");
        })
        .await;
    xdsd_store::connect(&url).await.expect("连接 PG 失败")
}

/// 审计元信息：集成测试里所有写操作共用一个 actor。
pub fn meta() -> xdsd_store::audit::Meta {
    xdsd_store::audit::Meta {
        actor: "test@xdsd.test".into(),
        client_ip: None,
    }
}

/// 不重复、且符合 `[a-z0-9-]{1,32}` 的临时名。
///
/// 唯一段取 UUIDv7 的尾部随机位：用纳秒时间戳在并行用例下会同微秒撞名
/// （macOS 的时钟精度只到微秒）。
pub fn unique(prefix: &str) -> String {
    let hex = uuid::Uuid::now_v7().simple().to_string();
    format!("{prefix}-{}", &hex[hex.len() - 10..])
}

/// 「单根键」形状的配置内容：`key:` 打头，正文整体缩进两格。
pub fn doc(key: impl AsRef<str>, body: &str) -> String {
    let key = key.as_ref();
    let indented: String = body
        .lines()
        .map(|line| {
            if line.trim().is_empty() {
                String::new()
            } else {
                format!("  {line}")
            }
        })
        .collect::<Vec<_>>()
        .join("\n");
    format!("{key}:\n{indented}\n")
}
