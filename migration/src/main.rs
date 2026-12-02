//! 迁移命令行：`up` / `down` / `status` / `fresh` / `reset` / `refresh`，默认 `up`。
//!
//! ```sh
//! DATABASE_URL=postgres://xdsd:xdsd@127.0.0.1:5432/xdsd cargo run -p migration
//! DATABASE_URL=... cargo run -p migration -- status
//! DATABASE_URL=... cargo run -p migration -- down -n 2   # 回滚最后两条
//! ```
//!

use sea_orm_migration::MigrationStatus;
use sea_orm_migration::prelude::*;

#[tokio::main]
async fn main() {
    let (command, steps) = match parse_args(std::env::args().skip(1).collect()) {
        Ok(parsed) => parsed,
        Err(message) => {
            eprintln!("{message}");
            std::process::exit(2);
        }
    };

    let url = match std::env::var("DATABASE_URL") {
        Ok(url) => url,
        Err(_) => {
            eprintln!("缺少环境变量 DATABASE_URL");
            std::process::exit(2);
        }
    };
    // `search_path = public`：迁移记录表留在 public，业务表在 xdsd。混用默认
    // search_path 会读到（并新建）另一个 schema 里的空记录表，于是明明迁移过
    // 却全显示 pending。与 `xdsd_store::migrate()` 保持同一口径。
    let mut options = sea_orm::ConnectOptions::new(&url);
    options
        .max_connections(1)
        .min_connections(1)
        .set_schema_search_path("public")
        .map_sqlx_postgres_opts(|opts| opts.options([("timezone", "UTC")]));
    let db = match sea_orm::Database::connect(options).await {
        Ok(db) => db,
        Err(err) => {
            eprintln!("连接数据库失败：{err}");
            std::process::exit(1);
        }
    };

    let result = match command.as_str() {
        "up" => migration::Migrator::up(&db, steps).await,
        "down" => migration::Migrator::down(&db, steps).await,
        "fresh" => migration::Migrator::fresh(&db).await,
        "reset" => migration::Migrator::reset(&db).await,
        "refresh" => migration::Migrator::refresh(&db).await,
        "status" => {
            // 自己打印：`MigratorTrait::status` 走的是 `log::info!`，命令行里没有
            // logger 就什么都不显示
            match migration::Migrator::get_migration_with_status(&db).await {
                Ok(list) => {
                    for migration in list {
                        let label = match migration.status() {
                            MigrationStatus::Applied => "applied",
                            MigrationStatus::Pending => "pending",
                        };
                        println!("{label:<8} {}", migration.name());
                    }
                    Ok(())
                }
                Err(err) => Err(err),
            }
        }
        other => {
            eprintln!("未知命令 `{other}`，可用：up | down | status | fresh | reset | refresh");
            std::process::exit(2);
        }
    };

    if let Err(err) = result {
        eprintln!("迁移失败：{err}");
        std::process::exit(1);
    }
}

/// 解析命令行：第一个非选项是子命令，`-n N` / `--num N` / `-n=N` 是条数。
///
/// `status` / `fresh` 这类不带条数的命令收到 `-n` 直接报错，不做静默忽略。
fn parse_args(args: Vec<String>) -> Result<(String, Option<u32>), String> {
    let mut command: Option<String> = None;
    let mut steps: Option<u32> = None;
    let mut iter = args.into_iter();

    while let Some(arg) = iter.next() {
        match arg.as_str() {
            "-n" | "--num" => {
                let raw = iter.next().ok_or_else(|| "`-n` 后面要跟条数".to_string())?;
                steps = Some(parse_steps(&raw)?);
            }
            "-h" | "--help" => {
                return Err(
                    "用法：migration [up|down|status|fresh|reset|refresh] [-n 条数]".to_string(),
                );
            }
            other if other.starts_with("-n=") || other.starts_with("--num=") => {
                let raw = other.split_once('=').map(|(_, value)| value).unwrap_or("");
                steps = Some(parse_steps(raw)?);
            }
            other if other.starts_with('-') => {
                return Err(format!("未知选项 `{other}`"));
            }
            other => {
                if command.is_some() {
                    return Err(format!("多余的参数 `{other}`（一次只能跑一个命令）"));
                }
                command = Some(other.to_string());
            }
        }
    }

    let command = command.unwrap_or_else(|| "up".to_string());
    if steps.is_some() && !matches!(command.as_str(), "up" | "down") {
        return Err(format!("`{command}` 不接受 `-n`（只有 up / down 有条数）"));
    }
    Ok((command, steps))
}

fn parse_steps(raw: &str) -> Result<u32, String> {
    raw.parse::<u32>()
        .map_err(|_| format!("条数必须是非负整数，收到 `{raw}`"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(raw: &[&str]) -> Vec<String> {
        // `prelude::*` 把 `Iden::to_string` 也带进来了，这里要显式指定
        raw.iter().map(|value| ToString::to_string(value)).collect()
    }

    #[test]
    fn defaults_to_up() {
        assert_eq!(parse_args(args(&[])), Ok(("up".to_string(), None)));
    }

    #[test]
    fn parses_steps_in_both_forms() {
        assert_eq!(
            parse_args(args(&["down", "-n", "2"])),
            Ok(("down".to_string(), Some(2)))
        );
        assert_eq!(
            parse_args(args(&["down", "--num", "2"])),
            Ok(("down".to_string(), Some(2)))
        );
        assert_eq!(
            parse_args(args(&["up", "-n=3"])),
            Ok(("up".to_string(), Some(3)))
        );
        assert_eq!(
            parse_args(args(&["-n", "1", "up"])),
            Ok(("up".to_string(), Some(1)))
        );
    }

    #[test]
    fn rejects_nonsense() {
        assert!(parse_args(args(&["down", "-n"])).is_err(), "缺条数要报错");
        assert!(
            parse_args(args(&["down", "-n", "x"])).is_err(),
            "非数字要报错"
        );
        assert!(
            parse_args(args(&["status", "-n", "2"])).is_err(),
            "status 不接受条数"
        );
        assert!(parse_args(args(&["up", "down"])).is_err(), "两个命令要报错");
        assert!(parse_args(args(&["--nope"])).is_err(), "未知选项要报错");
    }
}
