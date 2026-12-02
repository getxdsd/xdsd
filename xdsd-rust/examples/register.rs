//! 注册本进程服务并常驻心跳，收到 Ctrl-C 后立即摘除。
//!
//! 运行前准备：
//! - `XDSD_ENDPOINT`：控制面地址，默认 `http://127.0.0.1:15000`
//! - `XDSD_TOKEN` 或 `XDSD_TOKEN_FILE`：数据面令牌
//! - `XDSD_SERVICE` / `XDSD_INSTANCE_ENDPOINT`：服务名与自身可达地址
//!
//! ```text
//! XDSD_TOKEN=... XDSD_SERVICE=orders XDSD_INSTANCE_ENDPOINT=10.0.0.5:8080 \
//!     cargo run -p xdsd --example register
//! ```

use std::time::Duration;

use xdsd::{Client, Registration};

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .init();

    let endpoint = env_or("XDSD_ENDPOINT", "http://127.0.0.1:15000");
    let service = env_or("XDSD_SERVICE", "demo");
    let instance_endpoint = env_or("XDSD_INSTANCE_ENDPOINT", "127.0.0.1:8080");

    // 令牌从环境变量读；连不上或归属定不下来会直接失败，不静默降级
    let client = Client::connect(endpoint).await?;
    println!(
        "已接入控制面：namespace={}（{}）",
        client.namespace_name(),
        client.namespace_id()
    );

    // 真实进程要在开始监听之后才注册：注册成功的那一刻流量就可能过来
    let handle = client
        .register(Registration::new(service, instance_endpoint).with_tags(["example"]))
        .await?;
    println!(
        "实例 {} 已注册，TTL {}s，心跳间隔约 {}s",
        handle.instance_key(),
        handle.ttl_secs(),
        Duration::from_secs(u64::from(handle.ttl_secs() / 2).max(1)).as_secs(),
    );

    println!("按 Ctrl-C 注销并退出");
    tokio::signal::ctrl_c().await?;

    // 不注销也可以：丢弃句柄后实例在 TTL 到期时自然下线，
    // 但正常关停应该立刻摘除，别让调用方白等一个 TTL
    handle.deregister().await?;
    println!("已注销");
    Ok(())
}

fn env_or(key: &str, fallback: &str) -> String {
    std::env::var(key).unwrap_or_else(|_| fallback.to_string())
}
