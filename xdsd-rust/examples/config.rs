//! 取一份配置的当前值，然后常驻订阅变更。
//!
//! 运行前准备：
//! - `XDSD_ENDPOINT`：控制面地址，默认 `http://127.0.0.1:15000`
//! - `XDSD_TOKEN` 或 `XDSD_TOKEN_FILE`：数据面令牌
//! - `XDSD_CONFIG_KEY`：要读的配置 key，默认 `app`
//!
//! ```text
//! XDSD_TOKEN=... XDSD_CONFIG_KEY=app cargo run -p xdsd --example config
//! ```

use xdsd::Client;

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let endpoint =
        std::env::var("XDSD_ENDPOINT").unwrap_or_else(|_| "http://127.0.0.1:15000".into());
    let key = std::env::var("XDSD_CONFIG_KEY").unwrap_or_else(|_| "app".into());

    let client = Client::connect(endpoint).await?;
    println!(
        "已接入控制面：namespace={}（{}）",
        client.namespace_name(),
        client.namespace_id()
    );

    // 不存在不是错误：配置可能稍后才建
    match client.get(&key).await? {
        Some(config) => println!("`{key}` 当前版本 {}：\n{}", config.version, config.payload),
        None => println!("`{key}` 还没有生效中的配置"),
    }

    // 订阅：首帧是当前值，之后只在内容变化（含删除）时送达
    let mut watcher = client.watch(&key).await?;
    println!("开始订阅 `{key}`，按 Ctrl-C 退出");
    while let Some(frame) = watcher.next().await {
        match frame {
            // 订阅里的「删除」是一条推送，不是「没有推送」
            Ok(config) if config.is_absent() => println!("`{key}` 已被删除，清掉本地缓存"),
            Ok(config) => println!(
                "`{key}` 更新到版本 {}：\n{}",
                config.version, config.payload
            ),
            // 只有不可重试的错误才会走到这里（内部已按退避重连过）
            Err(error) => {
                eprintln!("订阅终止：{error}");
                break;
            }
        }
    }

    Ok(())
}
