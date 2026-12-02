//! # xdsd
//!
//! xdsd 的 Rust 客户端 SDK：让服务进程接入控制面——登记自己、读写业务配置。
//!
//! ## 职责边界
//!
//! SDK 只管两件事：**把本进程注册到控制面**（`Registry` 面）与**读写业务配置**
//! （`Config` 面）。xDS 资源的下发（cluster / listener / route / endpoint）由
//! 数据面代理直连控制面的 ADS，本 crate 不参与，也不提供拨号用的 `Channel`——
//! 服务发现是代理的活，应用侧再做一套只会得到与代理不一致的第二份视图。
//!
//! ## 接入流程
//!
//! 1. [`Client::connect`]：建连接 + `Join` 探活，拿回令牌绑定的空间归属，
//!    并打一条带 `namespace_id` / `namespace_name` 的日志。
//! 2. [`Client::get`] / [`Client::get_as`]：取一份配置的当前值（密文已展开）。
//! 3. [`Client::watch`]：常驻订阅，内容变化才推；断线自动重连并续传。
//! 4. [`Client::register`]：把自己登记进去，返回的 [`RegistrationHandle`] 常驻
//!    心跳，丢弃即停。
//!
//! ## 令牌
//!
//! 数据面令牌从环境变量 `XDSD_TOKEN` 读，其次读 `XDSD_TOKEN_FILE` 指向的文件。
//! **不从命令行参数读**——argv 对同机任何进程都可见。令牌的 `Debug` 输出打码。
//!
//! 只在不要求凭证的部署（升级过渡期）才需要 [`Builder::without_token`]。
//!
//! ## 示例
//!
//! 注册并常驻心跳：
//!
//! ```no_run
//! use xdsd::{Client, Registration};
//!
//! # async fn demo() -> Result<(), xdsd::Error> {
//! // 令牌由 XDSD_TOKEN / XDSD_TOKEN_FILE 提供
//! let client = Client::connect("http://127.0.0.1:15000").await?;
//!
//! // 先自身就绪（端口已在监听），后注册——调用方责任
//! let handle = client
//!     .register(Registration::new("orders", "10.0.0.5:8080").with_tags(["zone=a"]))
//!     .await?;
//! println!("实例 {} 已注册", handle.instance_key());
//!
//! // 退出前立即摘除；直接丢弃则要等 TTL 到期
//! handle.deregister().await?;
//! # Ok(())
//! # }
//! ```
//!
//! 取配置并订阅变更：
//!
//! ```no_run
//! use xdsd::Client;
//!
//! # async fn demo() -> Result<(), xdsd::Error> {
//! let client = Client::connect("http://127.0.0.1:15000").await?;
//!
//! // 一次性读取：没有生效中的内容就是 None，不是错误
//! match client.get("app").await? {
//!     Some(config) => println!("当前版本 {}：{}", config.version, config.payload),
//!     None => println!("还没有配置 `app`"),
//! }
//!
//! // 订阅：每一帧都可能表示「已被删除」
//! let mut watcher = client.watch("app").await?;
//! while let Some(frame) = watcher.next().await {
//!     let frame = frame?;
//!     if frame.is_absent() {
//!         println!("`app` 已被删除");
//!     } else {
//!         println!("新版本 {}（{} 字节）", frame.version, frame.payload.len());
//!     }
//! }
//! # Ok(())
//! # }
//! ```

pub mod client;

#[cfg(feature = "config")]
pub mod config;

mod error;

#[cfg(feature = "register")]
pub mod identity;
pub mod registry;

mod token;

#[cfg(feature = "config")]
mod yaml;

pub use client::{Builder, Client, DEFAULT_CONNECT_TIMEOUT, DEFAULT_REQUEST_TIMEOUT};
pub use error::{Error, TokenError, YamlError};
pub use identity::{get_instance_key, get_instance_key_for};
pub use token::Token;

#[cfg(feature = "config")]
pub use config::{Config, Kind, Watcher};

#[cfg(feature = "register")]
pub use registry::{Registration, RegistrationHandle};
