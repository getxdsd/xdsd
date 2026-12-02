//! 把 CLI 通道凭据写进本机 CLI 的配置文件。
//!
//! 默认 `$XDG_CONFIG_HOME/xdsd/registry.json`，容器里用 `XDSD_CLI_CONFIG_DIR`
//! 指定目录（见 Dockerfile），文件名为固定的 `registry.json`。
//!

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

/// 管理面在回环上的默认地址：ctl 写进 `registry.json` 的 `url` 就是它。
pub const LOCAL_URL: &str = "http://127.0.0.1:15001";

/// 读本机 `registry.json` 里 `local` 那条的 `cliToken`。
///
/// 文件不存在、被改坏、没有这个字段、令牌格式不对——一律返回 `None`，
/// 由调用方决定要不要重签。**不做兼容、不抛错**：这份文件是我们自己写的。
pub fn read_cli_token() -> Option<xdsd_store::auth::Token> {
    read_cli_token_at(&registry_path().ok()?)
}

fn read_cli_token_at(path: &Path) -> Option<xdsd_store::auth::Token> {
    let raw = std::fs::read_to_string(path).ok()?;
    let doc: Value = serde_json::from_str(&raw).ok()?;
    let token = doc
        .get("registries")?
        .get(name_of(LOCAL_URL))?
        .get("cliToken")?
        .as_str()?;
    xdsd_store::auth::Token::parse(token)
}

/// 写 CLI 通道令牌到本机配置，返回写入的文件路径。
pub fn write_cli_token(token: &str, allowed_cidrs: &[String]) -> std::io::Result<PathBuf> {
    let path = registry_path()?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
        set_dir_mode(dir)?;
    }

    let mut doc = read_or_default(&path);
    let name = name_of(LOCAL_URL);

    // `registries` 必须是个对象；文件被人改坏时直接重建，不在这里做兼容
    if !doc.get("registries").is_some_and(Value::is_object) {
        doc = json!({ "version": 1, "current": name, "registries": {} });
    }
    if doc.get("version").is_none() {
        doc["version"] = json!(1);
    }

    doc["registries"][&name] = json!({
        "url": LOCAL_URL,
        "cliToken": token,
        "allowedCidrs": allowed_cidrs,
    });
    // 只在没有当前上下文时接管；人手工切到别的 registry 不该被 ctl 启动改回去
    if doc.get("current").and_then(Value::as_str).is_none() {
        doc["current"] = json!(name);
    }

    atomic_write(&path, &doc)?;
    Ok(path)
}

/// `XDSD_CLI_CONFIG_DIR/registry.json`（容器覆盖），否则
/// `$XDG_CONFIG_HOME/xdsd/registry.json`，再否则 `~/.config/xdsd/registry.json`。
fn registry_path() -> std::io::Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDSD_CLI_CONFIG_DIR") {
        return Ok(PathBuf::from(dir).join("registry.json"));
    }
    if let Some(dir) = std::env::var_os("XDG_CONFIG_HOME") {
        return Ok(PathBuf::from(dir).join("xdsd").join("registry.json"));
    }
    let home = std::env::var_os("HOME")
        .ok_or_else(|| std::io::Error::other("HOME 未设置，找不到 CLI 配置目录"))?;
    Ok(PathBuf::from(home)
        .join(".config")
        .join("xdsd")
        .join("registry.json"))
}

fn read_or_default(path: &Path) -> Value {
    std::fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
        .filter(Value::is_object)
        .unwrap_or_else(|| json!({ "version": 1, "registries": {} }))
}

/// 回环地址叫 `local`，其余用 `host:port` 当名字。
fn name_of(url: &str) -> String {
    let rest = url.split("://").nth(1).unwrap_or(url);
    let authority = rest.split('/').next().unwrap_or(rest);
    let hostname = match authority.strip_prefix('[') {
        // IPv6 字面量：`[::1]:15001`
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

/// 先写临时文件再 `rename`：中途失败不会留下半个 JSON。
///
/// 临时文件**创建即 0600**（不是先 644 再 chmod），令牌不会有一瞬间对同机其他用户可读。
fn atomic_write(path: &Path, doc: &Value) -> std::io::Result<()> {
    let body = serde_json::to_string_pretty(doc).map_err(std::io::Error::other)?;
    let tmp = path.with_extension("json.tmp");

    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&tmp)?;
    set_file_mode(&file)?;
    use std::io::Write;
    file.write_all(body.as_bytes())?;
    file.write_all(b"\n")?;
    file.sync_all()?;
    drop(file);

    std::fs::rename(&tmp, path)
}

#[cfg(unix)]
fn set_dir_mode(path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
}

#[cfg(not(unix))]
fn set_dir_mode(_path: &Path) -> std::io::Result<()> {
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
    fn name_derivation() {
        assert_eq!(name_of("http://127.0.0.1:15001"), "local");
        assert_eq!(name_of("http://localhost:15001"), "local");
        assert_eq!(name_of("http://[::1]:15001"), "local");
        assert_eq!(
            name_of("https://xdsd.example.com:15001"),
            "xdsd.example.com:15001"
        );
    }

    #[test]
    fn writes_and_keeps_human_token() {
        let dir = std::env::temp_dir().join(format!("xdsd-registry-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录失败");
        let path = dir.join("registry.json");

        // 人先登录过（有 token），ctl 再写 cliToken：两者必须共存
        std::fs::write(
            &path,
            r#"{"version":1,"current":"local","registries":{"local":{"url":"http://127.0.0.1:15001","token":"human","expiresAt":"2030-01-01T00:00:00.000000Z"}}}"#,
        )
        .expect("写初始文件失败");

        let written = {
            let mut doc = read_or_default(&path);
            doc["registries"]["local"]["cliToken"] = json!("cli-token");
            atomic_write(&path, &doc).expect("写文件失败");
            path.clone()
        };

        let raw = std::fs::read_to_string(written).expect("读文件失败");
        let doc: Value = serde_json::from_str(&raw).expect("不是 JSON");
        assert_eq!(doc["registries"]["local"]["token"], "human");
        assert_eq!(doc["registries"]["local"]["cliToken"], "cli-token");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reads_back_only_valid_cli_token() {
        let dir = std::env::temp_dir().join(format!("xdsd-registry-read-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("建临时目录失败");
        let path = dir.join("registry.json");

        // 正常写入后能读回同一枚
        let token = "a".repeat(64);
        atomic_write(
            &path,
            &json!({
                "version": 1,
                "current": "local",
                "registries": { "local": { "url": LOCAL_URL, "cliToken": token } }
            }),
        )
        .expect("写文件失败");
        assert_eq!(
            read_cli_token_at(&path).map(|token| token.expose().to_string()),
            Some(token)
        );

        // 格式不对的令牌当没有：调用方会重签
        atomic_write(
            &path,
            &json!({
                "version": 1,
                "current": "local",
                "registries": { "local": { "url": LOCAL_URL, "cliToken": "not-a-token" } }
            }),
        )
        .expect("写文件失败");
        assert!(read_cli_token_at(&path).is_none());

        // 字段缺失、JSON 坏了、文件不在：一律 None，不抛错
        atomic_write(
            &path,
            &json!({ "version": 1, "registries": { "local": { "url": LOCAL_URL } } }),
        )
        .expect("写文件失败");
        assert!(read_cli_token_at(&path).is_none());
        std::fs::write(&path, "{ not json").expect("写坏文件失败");
        assert!(read_cli_token_at(&path).is_none());
        assert!(read_cli_token_at(&dir.join("missing.json")).is_none());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
