//! 本地配置：多个 registry 的地址与凭据。
//!
//! 落 `XDSD_CLI_CONFIG_DIR/registry.json`（容器显式指定），否则
//! `$XDG_CONFIG_HOME/xdsd/registry.json` 或 `~/.config/xdsd/registry.json`，**创建即 0600**。
//!
//! 结构（权威定义在 `AGENTS.md`「命令行」）：
//!
//! ```json
//! {
//!   "version": 1,
//!   "current": "local",
//!   "registries": {
//!     "local": {
//!       "url": "http://127.0.0.1:15001",
//!       "token": "…",        // 人（`xdsd login` 写，8h）
//!       "expiresAt": "…",
//!       "cliToken": "…",     // CLI 通道（ctl 写，不过期）
//!       "allowedCidrs": ["127.0.0.1/32"]
//!     }
//!   }
//! }
//! ```
//!
//! **两枚令牌互不覆盖**：`token` 只由 `xdsd login` 写、`cliToken` 只由 ctl 写。
//! 请求优先用人的令牌（审计能落到人），失效了再回退到通道令牌。

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// 管理面默认地址（ctl 的 `BIND_PORT`）。
pub const DEFAULT_URL: &str = "http://127.0.0.1:15001";

/// 一条 registry 记录。
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub url: String,
    /// 人的会话令牌（`xdsd login` 写）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// 人的令牌过期时间，UTC RFC3339
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<String>,
    /// CLI 通道令牌（ctl 写，不过期）
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cli_token: Option<String>,
    /// 该通道允许的来源网段，仅展示用
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub allowed_cidrs: Vec<String>,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Config {
    #[serde(default = "default_version")]
    pub version: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub current: Option<String>,
    #[serde(default)]
    pub registries: BTreeMap<String, Entry>,
}

fn default_version() -> u32 {
    1
}

impl Default for Config {
    fn default() -> Self {
        Self {
            version: default_version(),
            current: None,
            registries: BTreeMap::new(),
        }
    }
}

impl Config {
    /// 当前 registry 的名字与记录。
    pub fn current_entry(&self) -> Option<(&str, &Entry)> {
        let name = self.current.as_deref()?;
        self.registries.get(name).map(|entry| (name, entry))
    }

    /// 没有 current 时退到唯一一条记录（只有一个 registry 的人不用先 `use`）。
    pub fn resolve(&self) -> Option<(&str, &Entry)> {
        if let Some(found) = self.current_entry() {
            return Some(found);
        }
        (self.registries.len() == 1)
            .then(|| self.registries.iter().next())
            .flatten()
            .map(|(name, entry)| (name.as_str(), entry))
    }

    pub fn insert(&mut self, name: &str, entry: Entry) {
        self.registries.insert(name.to_string(), entry);
        if self.current.is_none() {
            self.current = Some(name.to_string());
        }
    }

    pub fn remove(&mut self, name: &str) -> Option<Entry> {
        let removed = self.registries.remove(name);
        if self.current.as_deref() == Some(name) {
            // 删掉当前上下文后，落到剩下的第一条（没剩就是空）
            self.current = self.registries.keys().next().cloned();
        }
        removed
    }
}

/// 配置文件路径：`XDSD_CLI_CONFIG_DIR/registry.json`（容器覆盖），否则
/// `$XDG_CONFIG_HOME/xdsd/registry.json`，再否则 `~/.config/xdsd/registry.json`。
pub fn path() -> Option<PathBuf> {
    if let Some(dir) = std::env::var_os("XDSD_CLI_CONFIG_DIR") {
        return Some(PathBuf::from(dir).join("registry.json"));
    }
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        return Some(PathBuf::from(dir).join("xdsd").join("registry.json"));
    }
    let home = std::env::var_os("HOME")?;
    Some(
        PathBuf::from(home)
            .join(".config")
            .join("xdsd")
            .join("registry.json"),
    )
}

/// 读配置。文件不存在、读不了、不是 JSON、旧格式（没有 `registries`）都当成空配置。
pub fn load() -> Config {
    let Some(path) = path() else {
        return Config::default();
    };
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Config::default();
    };
    let Ok(value) = serde_json::from_str::<serde_json::Value>(&raw) else {
        return Config::default();
    };
    if !value
        .get("registries")
        .is_some_and(serde_json::Value::is_object)
    {
        // 旧版扁平结构（`{server, admin, token, expiresAt}`）不再兼容：未发布，直接丢弃
        return Config::default();
    }
    serde_json::from_value(value).unwrap_or_default()
}

/// 保存。临时文件**创建即 0600**，写完 `rename`——中途失败不会留下半个 JSON。
pub fn save(config: &Config) -> std::io::Result<()> {
    let Some(path) = path() else {
        return Err(std::io::Error::other("找不到配置目录（HOME 未设置）"));
    };
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        set_mode(dir, 0o700)?;
    }

    let body = serde_json::to_string_pretty(config).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");
    let file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)?;
    set_file_mode(&file)?;
    use std::io::Write;
    let mut file = file;
    file.write_all(body.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);

    std::fs::rename(&tmp, path)
}

/// 由 URL 推导 registry 名字：回环叫 `local`，其余用 `host:port`。
pub fn name_of(url: &str) -> String {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let authority = rest.split('/').next().unwrap_or(rest);
    let hostname = match authority.strip_prefix('[') {
        Some(inner) => inner.split(']').next().unwrap_or(inner),
        None => authority.split(':').next().unwrap_or(authority),
    };
    let loopback = hostname == "localhost"
        || hostname == "::1"
        || hostname
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|ip| ip.is_loopback());
    if loopback {
        "local".to_string()
    } else {
        authority.to_string()
    }
}

#[cfg(unix)]
fn set_mode(path: &std::path::Path, mode: u32) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))
}

#[cfg(not(unix))]
fn set_mode(_path: &std::path::Path, _mode: u32) -> std::io::Result<()> {
    Ok(())
}

#[cfg(unix)]
fn set_file_mode(file: &std::fs::File) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))
}

#[cfg(not(unix))]
fn set_file_mode(_file: &std::fs::File) -> std::io::Result<()> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn name_derivation_matches_ctl() {
        assert_eq!(name_of("http://127.0.0.1:15001"), "local");
        assert_eq!(name_of("http://localhost:15001"), "local");
        assert_eq!(name_of("http://[::1]:15001"), "local");
        assert_eq!(
            name_of("https://xdsd.example.com:15001"),
            "xdsd.example.com:15001"
        );
    }

    #[test]
    fn resolve_falls_back_to_single_entry() {
        let mut config = Config::default();
        config.insert(
            "prod",
            Entry {
                url: "https://a:15001".into(),
                ..Default::default()
            },
        );
        // 只有一条时不用先 use
        assert_eq!(config.resolve().expect("应解析到").0, "prod");

        config.insert(
            "dev",
            Entry {
                url: "http://b:15001".into(),
                ..Default::default()
            },
        );
        // 两条时只看 current
        assert_eq!(config.resolve().expect("应解析到").0, "prod");
        config.current = Some("dev".into());
        assert_eq!(config.resolve().expect("应解析到").0, "dev");

        // 删掉当前的，落到剩下的
        config.remove("dev");
        assert_eq!(config.current.as_deref(), Some("prod"));
    }

    #[test]
    fn entry_serializes_camel_case() {
        let entry = Entry {
            url: "http://127.0.0.1:15001".into(),
            token: Some("human".into()),
            expires_at: Some("2030-01-01T00:00:00.000000Z".into()),
            cli_token: Some("machine".into()),
            allowed_cidrs: vec!["127.0.0.1/32".into()],
        };
        let raw = serde_json::to_string(&entry).expect("序列化失败");
        assert!(raw.contains("\"cliToken\":\"machine\""), "实际: {raw}");
        assert!(raw.contains("\"expiresAt\""), "实际: {raw}");
        assert!(raw.contains("\"allowedCidrs\""), "实际: {raw}");
        // 空字段不写出来
        let bare = serde_json::to_string(&Entry {
            url: "http://x".into(),
            ..Default::default()
        })
        .expect("序列化失败");
        assert_eq!(bare, r#"{"url":"http://x"}"#);
    }
}
