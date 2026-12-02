//! gRPC 面：ADS、Registry、Config 共用同一端口。

pub mod ads;
pub mod auth;
pub mod config;
pub mod config_events;
pub mod server;
pub mod service;

/// 入网注册、配置读取与 ADS 的默认端口。客户端只配一个 endpoint。
pub const BIND_PORT: u16 = 15000;
