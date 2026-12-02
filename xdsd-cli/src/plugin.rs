//! 插件路由：`xdsd <name> [args...]` → 同目录或 PATH 里的 `xdsd-<name>`。
//!
//! 为什么是 exec 而不是「起子进程等它结束」：插件拿到的 PID、信号、退出码、终端
//! 控制权都该和直接跑 `xdsd-<name>` 一模一样。Unix 上 `exec()` 直接把当前进程替换掉，
//! 这些天然成立；其它平台只能退化成 spawn + wait + 透传退出码，信号透传不了的差异
//! 写在实现里，不假装一致。
//!
//! 查找顺序**同目录优先**：ctl 和它的插件一起发在同一层目录时，PATH 里那套旧版本
//! 不该插队。内建子命令由 clap 先匹配，插件永远抢不到同名（防 PATH 劫持）。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// 插件文件名的前缀。
const PREFIX: &str = "xdsd-";
/// 取描述的超时：插件是可执行文件，卡死的一个不该拖住整张列表。
const DESCRIBE_TIMEOUT: Duration = Duration::from_millis(200);

/// 插件名允许的字符集：与二进制名一一对应，不允许路径分隔符与大小写变体。
pub fn is_plugin_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

fn is_executable(path: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|path| path.parent().map(Path::to_path_buf))
}

fn path_dirs() -> Vec<PathBuf> {
    std::env::var_os("PATH")
        .map(|paths| std::env::split_paths(&paths).collect())
        .unwrap_or_default()
}

/// 查找目录顺序：同目录 → PATH 各项。
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    if let Some(dir) = exe_dir() {
        dirs.push(dir);
    }
    dirs.extend(path_dirs());
    dirs
}

/// 按「同目录 → PATH」找一个插件，跳过目录与非可执行文件。
pub fn find(name: &str) -> Option<PathBuf> {
    let file = format!("{PREFIX}{name}");
    search_dirs()
        .into_iter()
        .map(|dir| dir.join(&file))
        .find(|candidate| is_executable(candidate))
}

/// 一个被发现的插件。
pub struct Plugin {
    pub name: String,
    pub path: PathBuf,
    /// 同名但排在后面、**不会被用到**的那几份（按目录顺序）
    pub shadowed: Vec<PathBuf>,
}

/// 扫描全部目录，按出现顺序去重：**同名只看第一个**，后面的标成遮蔽。
pub fn scan() -> Vec<Plugin> {
    let mut found: Vec<Plugin> = Vec::new();
    for dir in search_dirs() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        // 目录内的顺序不稳定，排一下让输出可复现
        let mut names: Vec<(String, PathBuf)> = Vec::new();
        for entry in entries.flatten() {
            let path = entry.path();
            let Some(file) = path.file_name().and_then(|name| name.to_str()) else {
                continue;
            };
            let Some(rest) = file.strip_prefix(PREFIX) else {
                continue;
            };
            if is_plugin_name(rest) && is_executable(&path) {
                names.push((rest.to_string(), path));
            }
        }
        names.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, path) in names {
            match found.iter_mut().find(|plugin| plugin.name == name) {
                // 已经找到过：这一份用不到，只记下来让人知道 PATH 里有重名
                Some(existing) => existing.shadowed.push(path),
                None => found.push(Plugin {
                    name,
                    path,
                    shadowed: Vec::new(),
                }),
            }
        }
    }
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

/// 执行插件。**不返回**：成功时进程已被替换，失败时以 127 退出（与 shell 的「找不到命令」一致）。
pub fn exec(name: &str, args: &[String]) -> ! {
    if !is_plugin_name(name) {
        eprintln!("错误：{name} 不是合法的插件名（只允许小写字母、数字、连字符）");
        std::process::exit(127);
    }
    let Some(path) = find(name) else {
        if name == "ctl" {
            eprintln!(
                "错误：找不到 xdsd-ctl（需要与 xdsd {} 同版本）",
                env!("CARGO_PKG_VERSION")
            );
            if cfg!(target_os = "linux") {
                eprintln!(
                    "下载：{}/releases/tag/{}",
                    env!("CARGO_PKG_REPOSITORY"),
                    env!("CARGO_PKG_VERSION")
                );
                eprintln!("或使用 Docker 镜像（镜像内已包含 xdsd-ctl）。");
            } else {
                eprintln!(
                    "xdsd-ctl 目前只发布 Linux 版本；请使用 Docker 镜像，或在 Linux 主机上运行。"
                );
            }
            eprintln!("也可以把 xdsd-ctl 放到 xdsd 同目录或 PATH。");
            std::process::exit(127);
        }
        eprintln!("错误：找不到插件 {PREFIX}{name}");
        let dirs: Vec<String> = search_dirs()
            .iter()
            .map(|dir| dir.join(format!("{PREFIX}{name}")).display().to_string())
            .collect();
        eprintln!("已查找：{}", dirs.join("，"));
        eprintln!("列出现有插件：`xdsd plugin list`");
        std::process::exit(127);
    };

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // exec 只在失败时返回：PID、信号、退出码都由内核原样交给插件
        let error = Command::new(&path).args(args).exec();
        eprintln!("错误：无法执行 {}：{error}", path.display());
        std::process::exit(127);
    }
    #[cfg(not(unix))]
    {
        match Command::new(&path).args(args).status() {
            Ok(status) => std::process::exit(status.code().unwrap_or(1)),
            Err(error) => {
                eprintln!("错误：无法执行 {}：{error}", path.display());
                std::process::exit(127);
            }
        }
    }
}

/// 打印插件列表。`verbose` 时执行每个插件取首行描述（**每个 200ms 超时**，超时就空着）。
pub fn print_list(verbose: bool) {
    let plugins = scan();
    if plugins.is_empty() {
        println!("（没有插件：把可执行文件命名成 {PREFIX}<名字> 放进 PATH 或本程序同目录即可）");
        return;
    }
    for plugin in plugins {
        let path = plugin.path.display().to_string();
        if verbose {
            let description =
                describe(&plugin.path).unwrap_or_else(|| "（未取到描述）".to_string());
            println!("{:<20} {:<36} {description}", plugin.name, path);
        } else {
            println!("{:<20} {path}", plugin.name);
        }
        // 重名要说出来：否则「PATH 里明明有却跑的是旧版本」没人查得出来
        for hidden in &plugin.shadowed {
            println!("{:<20} ↑ 被遮蔽：{}", "", hidden.display());
        }
    }
}

/// 跑一次 `--help` 取首行。卡住或没有输出都返回 `None`，不影响列表的其它项。
fn describe(path: &Path) -> Option<String> {
    let mut child = Command::new(path)
        .arg("--help")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;

    let started = Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) if started.elapsed() < DESCRIBE_TIMEOUT => {
                std::thread::sleep(Duration::from_millis(10));
            }
            // 超时：杀掉，宁可没有描述也不让一个坏插件拖住整张列表
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    }

    let mut text = String::new();
    child.stdout.take()?.read_to_string(&mut text).ok()?;
    text.lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .map(|line| line.chars().take(120).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_name_charset() {
        assert!(is_plugin_name("ctl"));
        assert!(is_plugin_name("migrate-2"));
        assert!(!is_plugin_name(""));
        assert!(!is_plugin_name("Ctl"));
        assert!(!is_plugin_name("../etc"));
        assert!(!is_plugin_name("a/b"));
        assert!(!is_plugin_name("ctl "));
    }

    /// 名字与可执行权限都满足才算插件：目录、普通文件、非法名字一律跳过。
    #[test]
    fn scan_skips_directories_and_plain_files() {
        let dir = std::env::temp_dir().join(format!("xdsd-plugin-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建目录");
        std::fs::write(dir.join("xdsd-plain"), b"#!/bin/sh\n").expect("写普通文件");
        std::fs::create_dir_all(dir.join("xdsd-dir")).expect("建子目录");

        // 只验证过滤规则本身：不依赖 PATH 的全局状态
        assert!(!is_executable(&dir.join("xdsd-dir")), "目录不算插件");
        assert!(
            !is_executable(&dir.join("xdsd-plain")),
            "没有执行位的普通文件不算插件"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
