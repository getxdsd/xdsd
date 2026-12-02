# xdsd

> **Beta（0.x）**：xdsd 仍处于 0.x 阶段，API、协议、配置、资源命名和部署方式都可能发生**不兼容变更**。请勿直接用于关键生产环境；升级前请备份并阅读 release notes。

xdsd 是一个通用的 xDS（SotW ADS）控制面，用于把服务注册信息和配置翻译成 xDS 资源，下发给 Envoy 等数据面代理。

## 特性

- **多空间**：服务、配置、策略和令牌按空间划分，避免资源冲突。
- **服务注册**：注册、心跳、注销；实例 TTL 到期自动下线，变更实时推送。
- **配置管理**：KV 配置、组合配置、配置订阅（Watch）；支持密文引用与生效窗口。
- **流量策略**：超时、重试、负载均衡、灰度发布、健康检查。
- **可观测**：Prometheus 指标、审计哈希链、Webhook 事件。
- **管理方式**：内嵌 Web 管理台、CLI、Rust / Node.js SDK。
- **部署简单**：单进程，依赖 PostgreSQL 和 Redis。

## 架构

```text
业务进程 ──注册 / 心跳──┐
                        ▼
管理台 / CLI ──HTTP──▶ xdsd-ctl ──▶ PostgreSQL
                        │        └──▶ Redis
                        │ ADS（SotW）
                        ▼
                  Envoy / 数据面代理
```

## 快速开始

需要 Docker，以及 PostgreSQL 18 和 Redis 7。

```bash
docker network create xdsd

# PostgreSQL
docker run -d --name xdsd-pg --network xdsd \
  -e POSTGRES_USER=xdsd -e POSTGRES_PASSWORD=xdsd -e POSTGRES_DB=xdsd \
  postgres:18

# Redis
docker run -d --name xdsd-redis --network xdsd redis:7

# xdsd
docker run -d --name xdsd --network xdsd \
  -p 15000:15000 -p 15001:15001 -p 9100:9100 \
  -e DATABASE_URL=postgres://xdsd:xdsd@xdsd-pg:5432/xdsd \
  -e REDIS_URL=redis://xdsd-redis:6379/0 \
  -e XDSD_BOOTSTRAP_EMAIL=admin@getxdsd.com \
  -e XDSD_BOOTSTRAP_PASSWORD=change-me \
  ghcr.io/getxdsd/xdsd:0.2.0 xdsd ctl --ui
```

打开 <http://127.0.0.1:15001/> 进入管理台。首次启动（空库）需要用 `XDSD_BOOTSTRAP_EMAIL` / `XDSD_BOOTSTRAP_PASSWORD` 创建管理员；之后可以移除这两个变量。示例口令仅用于本地启动，生产环境请替换。

> 管理台使用带 `Secure` 的会话 Cookie，请通过 HTTPS 或 TLS 终止代理访问。默认只接受 `localhost` / `127.0.0.1` / `::1` 的 Host；从其他地址访问时，把主机名加入 `XDSD_ALLOWED_HOSTS`。

## 端口

| 端口 | 协议 | 用途 |
|---|---|---|
| 15000 | gRPC | 服务注册、配置读取、ADS |
| 15001 | HTTP | 管理 API、健康检查、Web 管理台 |
| 9100 | HTTP | Prometheus 指标 |

## 使用

### 下载

| 组件 | 用途 | 平台 | 文件 |
|---|---|---|---|
| `xdsd` | CLI，远程管理 | Linux amd64 / arm64 | `xdsd-linux-amd64` / `xdsd-linux-arm64` |
| `xdsd` | CLI，远程管理 | macOS universal | `xdsd-darwin-universal` |
| `xdsd-ctl` | 控制面服务端 | Linux amd64 / arm64 | `xdsd-ctl-linux-amd64` / `xdsd-ctl-linux-arm64` |

从 [GitHub Releases](https://github.com/getxdsd/xdsd/releases) 下载对应文件。`xdsd ctl` 需要同版本的 `xdsd-ctl`，镜像内已包含两者。

macOS 二进制未签名/公证；首次运行如被 Gatekeeper 拦截，请执行 `xattr -d com.apple.quarantine /file/path/to/xdsd`。

### 命令行

`xdsd` 负责身份、registry 和账号管理，业务操作通过 HTTP API 或管理台完成。下载后放到 `PATH`，或直接使用镜像内的 CLI。

```bash
# ctl 不在本机时，把地址换成实际的管理面地址
xdsd registry add http://127.0.0.1:15001

xdsd login --email admin@getxdsd.com --password-stdin
xdsd registry list
xdsd user create --email dev@example.com --password-stdin
xdsd logout
```

口令只从标准输入读取，不进入命令行参数。

### 数据面接入

数据面通过 15000 端口接入，使用空间级令牌（在管理台或 `POST /api/v1/namespaces/{ns}/tokens` 签发）：

1. `Registry.Join`：获取令牌绑定的空间。
2. `Config.Get` / `Config.Watch`：读取或订阅配置。
3. `Registry.Register`：注册实例，获取 `instance_id` 和 TTL，按 `ttl/3` 发送心跳。
4. `ADS.StreamAggregatedResources`：建立 ADS 流，按 `node.metadata["namespace"]` 接收所属空间的资源。

Rust SDK 见 [`xdsd-rust`](xdsd-rust)，Node.js SDK 见 [`xdsd-node`](xdsd-node)（npm 包名 `@xdsd/sdk`）。

### 容器镜像

镜像默认执行 `xdsd ctl`，不启用管理台；需要管理台时显式传入 `xdsd ctl --ui`：

```bash
docker run --rm ... ghcr.io/getxdsd/xdsd:0.2.0 xdsd ctl --ui
```

镜像中还包含 `xdsd-ctl`、`migration` 和 `xdsd` CLI，可以直接执行：

```bash
docker run --rm -e DATABASE_URL=... ghcr.io/getxdsd/xdsd:0.2.0 migration status
docker run --rm ghcr.io/getxdsd/xdsd:0.2.0 xdsd --version
```

## 配置

| 变量 | 说明 | 默认 |
|---|---|---|
| `DATABASE_URL` | PostgreSQL 连接串 | 必填 |
| `REDIS_URL` | Redis 连接串 | 必填 |
| `XDSD_BOOTSTRAP_EMAIL` | 空库时的初始管理员邮箱 | — |
| `XDSD_BOOTSTRAP_PASSWORD` | 空库时的初始管理员口令 | — |
| `XDSD_ALLOWED_HOSTS` | 管理面 / 指标面的 Host 白名单，逗号分隔 | `localhost,127.0.0.1,::1` |
| `XDSD_HEARTBEAT_SECS` | 注册实例的心跳间隔（秒） | `10` |
| `XDSD_SHUTDOWN_GRACE_SECS` | 停机时等待 gRPC/ADS 收敛的宽限期（秒） | `10` |
| `XDSD_MAX_CONCURRENT_STREAMS` | 全局 ADS 并发流上限；`0` = 不限 | `512` |
| `XDSD_STREAM_IDLE_TIMEOUT_SECS` | 单条 ADS 流空闲超时（秒）；`0` = 不超时 | `3600` |
| `RUST_LOG` | 日志过滤 | `info,sqlx=warn,sea_orm=warn,hyper=warn` |

## 监控

- 健康检查：`GET :15001/healthz`、`GET :15001/readyz`
- `/readyz` 会每 30 秒探活一次 PG / Redis；连续 2 次失败才返回 503，恢复后自动回到 200
- Prometheus 指标：`GET :9100/metrics`

## 许可

xdsd 以 [MIT](LICENSE-MIT) 或 [Apache-2.0](LICENSE-APACHE) 许可发布，二者任选其一。
