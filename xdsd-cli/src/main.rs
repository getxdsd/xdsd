//! `xdsd`：控制面的命令行入口。
//!
//! 所有子命令都走管理面 `/api/v1`，凭据二选一：
//! - **人的会话令牌**：`xdsd login` 用邮箱 + 口令换来，8 小时，审计落到人；
//! - **CLI 通道令牌**：ctl 启动时写进本机 `registry.json`，不过期，审计记 `cli`。
//!
//! 请求先用人令牌，收到 401 自动回退到通道令牌——登录过期不该让 CLI 突然不可用。
//! 两枚令牌互不覆盖：`token` 只由 `login` 写，`cliToken` 只由 ctl 写。
//!
//! 口令与令牌都不进命令行参数：`--password-stdin` / `--token-stdin` 从标准输入读。

mod api;
mod config;
mod plugin;

use clap::{CommandFactory, Parser, Subcommand};
use config::{Config, Entry};

#[derive(Parser)]
#[command(
    name = "xdsd",
    version,
    about = "xdsd 控制面命令行（0.x Beta）",
    long_about = None,
    after_help = "0.x 阶段可能发生不兼容变更；请勿直接用于关键生产环境。升级前请备份并阅读 release notes。"
)]
struct Cli {
    /// 用哪个 registry（覆盖配置里的 current）
    #[arg(long, global = true)]
    registry: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// 用邮箱与口令换取会话令牌
    Login {
        #[arg(long)]
        email: String,
        /// 从标准输入读口令，不交互
        #[arg(long)]
        password_stdin: bool,
    },
    /// 管理多个控制面地址与凭据
    Registry {
        #[command(subcommand)]
        action: RegistryAction,
    },
    /// 账号管理
    User {
        #[command(subcommand)]
        action: UserAction,
    },
    /// 清除本 registry 的登录凭据（不动本机通道令牌）
    Logout,
    /// 插件管理
    Plugin {
        #[command(subcommand)]
        action: PluginAction,
    },
    /// 其余一律当插件：`xdsd <name> [args...]` → `xdsd-<name>`
    #[command(external_subcommand)]
    External(Vec<String>),
}

#[derive(Subcommand)]
enum PluginAction {
    /// 列出可用插件
    List {
        /// 执行每个插件取首行描述（每个 200ms 超时）
        #[arg(short, long)]
        verbose: bool,
    },
}

#[derive(Subcommand)]
enum RegistryAction {
    /// 登记一个控制面（同名则更新地址，给了令牌才改令牌）
    Add {
        /// 管理面地址，例如 http://10.0.0.2:15001
        url: String,
        /// 名字；缺省从地址推导（回环叫 local，其余用 host:port）
        #[arg(long)]
        name: Option<String>,
        /// 通道令牌；不给就只登记地址
        #[arg(long)]
        token: Option<String>,
        /// 从标准输入读通道令牌（不进 shell 历史）
        #[arg(long)]
        token_stdin: bool,
    },
    /// 列出全部 registry
    List,
    /// 切换当前 registry
    Use { name: String },
    /// 删除一个 registry（连同它的凭据）
    Remove { name: String },
}

#[derive(Subcommand)]
enum UserAction {
    /// 建账号
    Create {
        #[arg(long)]
        email: String,
        /// 展示名，可空
        #[arg(long)]
        nickname: Option<String>,
        /// 从标准输入读口令，不交互
        #[arg(long)]
        password_stdin: bool,
        /// 输出 JSON 而不是一句话
        #[arg(long)]
        json: bool,
    },
    /// 列出账号
    List {
        /// 输出 JSON 而不是表格
        #[arg(long)]
        json: bool,
    },
    /// 改口令（同时吊销该账号全部会话）
    Passwd {
        /// 账号邮箱或 id
        key: String,
        #[arg(long)]
        password_stdin: bool,
    },
    /// 禁用账号（同时踢下线）
    Disable {
        /// 账号邮箱或 id
        key: String,
    },
    /// 启用账号
    Enable {
        /// 账号邮箱或 id
        key: String,
    },
    /// 删除账号
    Delete {
        /// 账号邮箱或 id
        key: String,
    },
}

fn main() {
    let cli = Cli::parse();
    let mut cfg = config::load();

    if let Some(name) = cli.registry.as_deref() {
        if !cfg.registries.contains_key(name) {
            eprintln!("错误：没有名为 {name} 的 registry（`xdsd registry list` 看看有哪些）");
            std::process::exit(1);
        }
        cfg.current = Some(name.to_string());
    }

    let result = match cli.command {
        // 无子命令：列插件 + 用法，而不是甩一段 clap 报错
        None => {
            let mut command = Cli::command();
            let _ = command.print_help();
            println!();
            println!("可用插件：");
            plugin::print_list(false);
            return;
        }
        Some(Command::Login {
            email,
            password_stdin,
        }) => login(&mut cfg, &email, password_stdin),
        Some(Command::Registry { action }) => registry(&mut cfg, action),
        Some(Command::User { action }) => user(&cfg, action),
        Some(Command::Logout) => logout(&mut cfg),
        Some(Command::Plugin { action }) => {
            match action {
                PluginAction::List { verbose } => plugin::print_list(verbose),
            }
            Ok(())
        }
        Some(Command::External(args)) => {
            let Some((name, rest)) = args.split_first() else {
                plugin::print_list(false);
                return;
            };
            // 不返回：成功时进程已被替换，失败时以 127 退出
            plugin::exec(name, rest)
        }
    };

    if let Err(message) = result {
        eprintln!("错误：{message}");
        std::process::exit(1);
    }
}

/// 清掉登录凭据。**不动通道令牌**——那是 ctl 写进本机的机器凭据，与「谁登录了」无关。
///
/// 幂等：没登录过也返回成功，脚本里可以无脑调用。
fn logout(cfg: &mut Config) -> Result<(), String> {
    let Some((name, _)) = cfg.resolve() else {
        println!("（没有登记 registry，无需登出）");
        return Ok(());
    };
    let name = name.to_string();
    let Some(entry) = cfg.registries.get_mut(&name) else {
        println!("（没有登记 registry，无需登出）");
        return Ok(());
    };
    let had_token = entry.token.take().is_some();
    entry.expires_at = None;
    if !had_token {
        println!("{name} 上没有登录凭据（通道令牌不算登录态）");
        return Ok(());
    }
    config::save(cfg).map_err(|err| format!("写配置失败：{err}"))?;
    println!("已登出：{name}（通道令牌仍在，机器凭据不受影响）");
    Ok(())
}

fn registry(cfg: &mut Config, action: RegistryAction) -> Result<(), String> {
    match action {
        RegistryAction::Add {
            url,
            name,
            token,
            token_stdin,
        } => {
            let url = url.trim().trim_end_matches('/').to_string();
            if !url.starts_with("http://") && !url.starts_with("https://") {
                return Err("地址要带 scheme，例如 http://10.0.0.2:15001".to_string());
            }
            let name = name.unwrap_or_else(|| config::name_of(&url));
            let token = match (token, token_stdin) {
                (Some(_), true) => return Err("--token 与 --token-stdin 只能给一个".to_string()),
                (Some(token), false) => Some(token),
                (None, true) => Some(read_line("通道令牌")?),
                (None, false) => None,
            };

            let mut entry = cfg.registries.get(&name).cloned().unwrap_or_default();
            entry.url = url.clone();
            if token.is_some() {
                entry.cli_token = token;
            }
            cfg.insert(&name, entry);
            cfg.current = Some(name.clone());
            config::save(cfg).map_err(|err| format!("写配置失败：{err}"))?;

            println!("已登记：{name} → {url}");
            if cfg.registries[&name].cli_token.is_none() {
                println!(
                    "（还没有通道令牌：ctl 在本机启动会自动写入，跨机请从 Web 上轮换后复制过来）"
                );
            }
            Ok(())
        }
        RegistryAction::List => {
            if cfg.registries.is_empty() {
                println!("（没有登记任何 registry；`xdsd registry add http://127.0.0.1:15001`）");
                return Ok(());
            }
            println!("{:<28} {:<32} {:<10} 凭据", "名字", "地址", "当前");
            for (name, entry) in &cfg.registries {
                let cred = match (entry.token.is_some(), entry.cli_token.is_some()) {
                    (true, true) => "人 + 通道",
                    (true, false) => "人",
                    (false, true) => "通道",
                    (false, false) => "无",
                };
                println!(
                    "{:<28} {:<32} {:<10} {cred}",
                    name,
                    entry.url,
                    if cfg.current.as_deref() == Some(name) {
                        "是"
                    } else {
                        "—"
                    }
                );
            }
            Ok(())
        }
        RegistryAction::Use { name } => {
            if !cfg.registries.contains_key(&name) {
                return Err(format!("没有名为 {name} 的 registry"));
            }
            cfg.current = Some(name.clone());
            config::save(cfg).map_err(|err| format!("写配置失败：{err}"))?;
            println!("已切换到：{name}");
            Ok(())
        }
        RegistryAction::Remove { name } => {
            if cfg.remove(&name).is_none() {
                return Err(format!("没有名为 {name} 的 registry"));
            }
            config::save(cfg).map_err(|err| format!("写配置失败：{err}"))?;
            println!("已删除：{name}（它的凭据也一并删除）");
            Ok(())
        }
    }
}

fn login(cfg: &mut Config, email: &str, password_stdin: bool) -> Result<(), String> {
    // 没有任何 registry 时默认用本机管理面，省掉「先 add 再 login」这一步
    if cfg.registries.is_empty() {
        let name = config::name_of(config::DEFAULT_URL);
        cfg.insert(
            &name,
            Entry {
                url: config::DEFAULT_URL.to_string(),
                ..Default::default()
            },
        );
    }
    let (name, url) = {
        let (name, entry) = cfg
            .resolve()
            .ok_or("没有可用的 registry：`xdsd registry add <url>`")?;
        (name.to_string(), entry.url.clone())
    };

    let password = read_password(password_stdin, "口令")?;
    let response = api::login(&url, email, &password).map_err(|err| {
        if err.code == "invalid_credentials" {
            "邮箱或口令错误".to_string()
        } else {
            err.to_string()
        }
    })?;

    if let Some(entry) = cfg.registries.get_mut(&name) {
        entry.token = Some(response.token);
        entry.expires_at = Some(response.expires_at.clone());
    }
    config::save(cfg).map_err(|err| format!("写配置失败：{err}"))?;

    let who = match response.user.nickname.as_deref() {
        Some(nickname) => format!("{}（{nickname}）", response.user.email),
        None => response.user.email.clone(),
    };
    println!(
        "已登录 {name}：{who}（{}，到期 {}）",
        response.kind, response.expires_at
    );
    Ok(())
}

fn user(cfg: &Config, action: UserAction) -> Result<(), String> {
    let (name, entry) = cfg
        .resolve()
        .ok_or("没有可用的 registry：`xdsd registry add <url>`")?;
    let base = entry.url.clone();

    let result = match action {
        UserAction::Create {
            email,
            nickname,
            password_stdin,
            json,
        } => {
            let password = read_password(password_stdin, "新账号口令")?;
            let body = api::NewUser {
                email: &email,
                nickname: nickname.as_deref(),
                password: &password,
            };
            let row = call(entry, |token| api::create_user(&base, token, &body))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&row).map_err(|err| err.to_string())?
                );
            } else {
                println!("已创建：{}（id {}）", row.email, row.id);
            }
            return Ok(());
        }
        UserAction::List { json } => {
            let users = call(entry, |token| api::list_users(&base, token))?;
            if json {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&users).map_err(|err| err.to_string())?
                );
            } else if users.is_empty() {
                println!("（没有账号）");
            } else {
                println!("{:<40} {:<16} 账号 id", "邮箱", "昵称");
                for user in users {
                    println!(
                        "{:<40} {:<16} {}",
                        user.email,
                        user.nickname.unwrap_or_else(|| "—".to_string()),
                        user.id
                    );
                }
            }
            return Ok(());
        }
        UserAction::Passwd {
            key,
            password_stdin,
        } => {
            let password = read_password(password_stdin, "新口令")?;
            let body = api::NewPassword {
                password: &password,
            };
            call(entry, |token| api::set_password(&base, token, &key, &body))?;
            println!("已更新口令，并吊销该账号全部会话");
            return Ok(());
        }
        UserAction::Disable { key } => {
            let body = api::NewState { disabled: true };
            call(entry, |token| api::set_state(&base, token, &key, &body))?;
            format!("已禁用账号：{key}（同时踢下线）")
        }
        UserAction::Enable { key } => {
            let body = api::NewState { disabled: false };
            call(entry, |token| api::set_state(&base, token, &key, &body))?;
            format!("已启用账号：{key}")
        }
        UserAction::Delete { key } => {
            call(entry, |token| api::delete_user(&base, token, &key))?;
            format!("已删除账号：{key}")
        }
    };
    println!("{result}（registry: {name}）");
    Ok(())
}

/// 先用人令牌，401 时回退到通道令牌。
///
/// 两者都没有就给出可执行的下一步，而不是把 401 原文甩给用户。
fn call<T>(entry: &Entry, request: impl Fn(&str) -> Result<T, api::ApiError>) -> Result<T, String> {
    if let Some(human) = entry.token.as_deref() {
        match request(human) {
            Ok(value) => return Ok(value),
            // 人令牌过期或被吊销：落到通道令牌，不打断操作
            Err(err) if err.is_unauthorized() => {}
            Err(err) => return Err(err.to_string()),
        }
    }
    if let Some(cli) = entry.cli_token.as_deref() {
        return request(cli).map_err(|err| {
            if err.is_unauthorized() {
                format!("CLI 通道令牌已失效（多半是已吊销）：{err}")
            } else {
                err.to_string()
            }
        });
    }
    Err("没有可用凭据：先 `xdsd login`，或确认 ctl 已把通道令牌写进 registry.json".to_string())
}

/// 读口令：`--password-stdin` 从标准输入读一行，否则交互输入（不回显、要确认）。
fn read_password(from_stdin: bool, what: &str) -> Result<String, String> {
    if from_stdin {
        return read_line(what);
    }

    let password = rpassword::prompt_password(format!("{what}："))
        .map_err(|err| format!("读取口令失败：{err}"))?;
    let again = rpassword::prompt_password(format!("{what}（再输一次）："))
        .map_err(|err| format!("读取口令失败：{err}"))?;
    if password != again {
        return Err("两次输入不一致".to_string());
    }
    Ok(password)
}

/// 从标准输入读一行，去掉行尾。
fn read_line(what: &str) -> Result<String, String> {
    let mut buffer = String::new();
    std::io::stdin()
        .read_line(&mut buffer)
        .map_err(|err| format!("读标准输入失败：{err}"))?;
    let value = buffer.trim_end_matches(['\r', '\n']).trim().to_string();
    if value.is_empty() {
        return Err(format!("标准输入里没有{what}"));
    }
    Ok(value)
}
