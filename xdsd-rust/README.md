# xdsd（Rust SDK）

> **Beta（0.x）**：当前版本处于 0.x 阶段，接口、配置与资源命名可能发生不兼容变更；请勿直接用于关键生产环境，升级前请备份并阅读 release notes。

xdsd 的 Rust 客户端 SDK：让服务进程接入控制面——登记自己、读写业务配置。

## 职责边界

本 crate 只做两件事：

- **注册**：把本进程登记为一个服务实例，并常驻心跳续期（`Registry` 面）。
- **配置**：读取与订阅业务配置，内容已由控制面解析（`Config` 面）。

xDS 资源（cluster / listener / route / endpoint）的下发由数据面代理直连控制面的
ADS 完成。本 crate 不参与资源下发，也不提供用于服务发现的 `Channel`：服务发现是
代理的职责，应用侧再维护一份视图只会与代理不一致。

## 用法

```toml
[dependencies]
xdsd = "0.2"
tokio = { version = "1", features = ["rt-multi-thread", "macros"] }
```

连接并注册：

```rust,no_run
use xdsd::{Client, Registration};

async fn demo() -> Result<(), xdsd::Error> {
let client = Client::connect("http://127.0.0.1:15000").await?;

// 先自身就绪（端口已在监听），后注册
let handle = client
    .register(Registration::new("orders", "10.0.0.5:8080").with_tags(["zone=a"]))
    .await?;

println!("实例 {} 已注册，TTL {}s", handle.instance_id(), handle.ttl_secs());

// 正常关停时立即摘除；直接丢弃句柄则等 TTL 到期
handle.deregister().await?;
Ok(())
}
```

读取与订阅配置：

```rust,no_run
# use serde::Deserialize;
use xdsd::Client;

async fn demo() -> Result<(), xdsd::Error> {
let client = Client::connect("http://127.0.0.1:15000").await?;

// 一次性读取：没有生效中的内容就是 None，不是错误
match client.get("app").await? {
    Some(config) => println!("版本 {}", config.version),
    None => println!("还没有配置"),
}

// 按类型读；类型对不上会带 key 与 YAML 位置报错
#[derive(Deserialize)]
struct App {
    host: String,
}
let app: Option<App> = client.get_as("app").await?;

// 常驻订阅：首帧当前值，之后只在内容变化时送达
let mut watcher = client.watch("app").await?;
while let Some(frame) = watcher.next().await {
    let frame = frame?;
    // 订阅里的「删除」是一条推送，不是「没有推送」
    if frame.is_absent() {
        println!("配置已被删除");
    }
}
Ok(())
}
```

## 准入约束

空间可以配置 selector 作为注册准入约束，例如 `version=v1`。注册实例时必须把对应标签放进 `tags`：

```rust,no_run
# use xdsd::Registration;
let registration = Registration::new("orders", "10.0.0.1:8080")
    .with_tags(["version=v1"]);
```

`Client::connect()` 的 `Join` 探活不带 service/tags，不触发 selector 校验；真正的 `Register` 会校验。标签不满足时服务端返回 `INVALID_ARGUMENT`，SDK 视为不可重试，不会无限重连。

> 标签由客户端自报，selector 用于防误配置/版本入错空间，不是身份鉴权；身份仍由数据面令牌保证。

## 令牌
数据面令牌按以下顺序读取：

1. 环境变量 `XDSD_TOKEN`
2. 环境变量 `XDSD_TOKEN_FILE` 指向的文件（内容去掉首尾空白）

**不从命令行参数读取**：argv 对同机任何进程都可见。`Token` 的 `Debug` 输出打码，
令牌明文不会随日志泄漏。

也可以显式给：

```rust,no_run
use xdsd::Client;

async fn demo() -> Result<(), xdsd::Error> {
let client = Client::builder("http://127.0.0.1:15000")
    .token("...")
    .request_timeout(std::time::Duration::from_secs(3))
    .connect()
    .await?;
Ok(())
}
```

控制面关闭了数据面鉴权时（升级过渡期）用 `Builder::without_token()`。默认不带
令牌会直接报错，不会悄悄变成匿名调用。

## 行为约定

| 场景 | 行为 |
|---|---|
| 连接时 | 先做一次归属探活（`Registry.Join`），失败即返回错误；成功后打一条带 `namespace_id` / `namespace_name` 的 info 日志 |
| 心跳间隔 | 服务端返回 TTL 的一半，最少 1 秒；TTL 只认服务端返回值 |
| 单拍心跳失败 | 1 秒后重试，不终止任务（TTL 余量允许丢一拍） |
| 实例被判过期（`NOT_FOUND`） | 用同一 `instance_id` 重新注册，幂等恢复 |
| 订阅断线 | 指数退避重连（1s 起，上限 30s），重连带上次版本续传；内容没变不重复推 |
| 订阅遇到认证/权限/空间不存在 | 作为终局错误交给消费端，不重试 |
| 句柄丢弃 | `RegistrationHandle` 停心跳（实例等 TTL 到期下线），`Watcher` 停订阅 |

## Feature

| feature | 默认 | 内容 |
|---|---|---|
| `register` | 开 | `Registry.Register` / `Heartbeat` / `Deregister` |
| `config` | 开 | `Config.Get` / `Config.Watch`，含 YAML 反序列化 |
| `tls` | 关 | 控制面走 TLS 时开启（`tls-ring` + 系统根证书） |

`Client::connect` 的归属探活不受 feature 影响。关掉两个 feature 时 crate 只剩连接
与令牌处理。

## 错误处理

`xdsd::Error` 按来源分档，`Error::is_retryable()` 直接可用于「要不要重试」：

- `Transport` / `Timeout`：连接与超时
- `Rpc`：RPC 返回非 OK，保留完整 `tonic::Status`，可按 `code()` 区分不存在、无权限、
  暂时不可用
- `Token`：令牌缺失、为空、含非法字符、文件读不出来
- `Absent` / `Unusable` / `Yaml` / `NotUtf8`：配置内容本身的问题

公开 API 里出现 `tonic` 0.14 的类型（`Status`、`Channel` 在内部），升级 tonic 大版本
属于破坏性变更。

## 示例

```bash
XDSD_TOKEN=... XDSD_SERVICE=orders XDSD_INSTANCE_ENDPOINT=10.0.0.5:8080 \
    cargo run -p xdsd --example register

XDSD_TOKEN=... XDSD_CONFIG_KEY=app cargo run -p xdsd --example config
```

## 许可

MIT OR Apache-2.0
