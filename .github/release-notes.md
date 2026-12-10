# xdsd @TAG@

> **版本阶段**：0.x 为 Beta，API、协议、配置、资源命名与部署方式可能发生**不兼容变更**；请勿直接用于关键生产环境，升级前请备份。1.x 的兼容性以对应 release notes 为准。

xdsd **@VERSION@** 的 CLI、控制面二进制与容器镜像。

## 下载

| 组件 | 用途 | 平台 | 文件 |
| --- | --- | --- | --- |
| `xdsd` | CLI，远程管理 | Linux x86_64 (musl) | `xdsd-linux-amd64` |
| `xdsd` | CLI，远程管理 | Linux arm64 (musl) | `xdsd-linux-arm64` |
| `xdsd` | CLI，远程管理 | macOS universal | `xdsd-darwin-universal` |
| `xdsd-ctl` | 控制面服务端 | Linux x86_64 (musl) | `xdsd-ctl-linux-amd64` |
| `xdsd-ctl` | 控制面服务端 | Linux arm64 (musl) | `xdsd-ctl-linux-arm64` |

- `migration` 不单独提供下载，随 Docker 镜像分发。
- `xdsd ctl` 需要与 `xdsd` 同版本的 `xdsd-ctl`；Docker 镜像内已包含两者。
- macOS 只发布 CLI；控制面请部署在 Linux 或容器中。
- `SHA256SUMS` 覆盖上述 5 个文件；`SHA256SUMS.bundle` 是 Sigstore keyless 签名。

## 校验

```bash
curl -LO https://github.com/@REPO@/releases/download/@TAG@/xdsd-linux-amd64
curl -LO https://github.com/@REPO@/releases/download/@TAG@/xdsd-linux-arm64
curl -LO https://github.com/@REPO@/releases/download/@TAG@/xdsd-ctl-linux-amd64
curl -LO https://github.com/@REPO@/releases/download/@TAG@/xdsd-ctl-linux-arm64
curl -LO https://github.com/@REPO@/releases/download/@TAG@/xdsd-darwin-universal
curl -LO https://github.com/@REPO@/releases/download/@TAG@/SHA256SUMS
curl -LO https://github.com/@REPO@/releases/download/@TAG@/SHA256SUMS.bundle

cosign verify-blob \
  --bundle SHA256SUMS.bundle \
  --certificate-identity-regexp '^https://github.com/@REPO@/.github/workflows/release.yml@refs/tags/[01]\..*$' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  SHA256SUMS

sha256sum -c SHA256SUMS
# macOS 没有 sha256sum 时：shasum -a 256 -c SHA256SUMS
```

`cosign` 安装见 <https://docs.sigstore.dev/cosign/system_config/installation/>。

## 安装

### CLI

```bash
# Linux amd64（arm64 换成 xdsd-linux-arm64）
install -m 0755 xdsd-linux-amd64 /usr/local/bin/xdsd

# macOS universal
install -m 0755 xdsd-darwin-universal /usr/local/bin/xdsd

xdsd --version
```

> macOS 二进制未做 Apple Developer ID 签名/公证。首次运行如被 Gatekeeper 拦截，执行：
>
> ```bash
> xattr -d com.apple.quarantine /usr/local/bin/xdsd
> ```

### 控制面

裸机运行时下载同版本的 `xdsd-ctl`：

```bash
install -m 0755 xdsd-ctl-linux-amd64 /usr/local/bin/xdsd-ctl
xdsd-ctl --version
xdsd ctl
```

`xdsd ctl` 会在 `xdsd` 同目录和 `PATH` 中查找 `xdsd-ctl`。服务器上通常直接用容器镜像，不需要单独安装控制面。

## 容器镜像

```bash
docker pull ghcr.io/@REPO@:@VERSION@
<!-- dockerhub:start -->
docker pull @DOCKER_IMAGE@:@VERSION@
<!-- dockerhub:end -->
```

镜像 digest：`@DIGEST@`

镜像基于 `alpine:3.22`，包含：

- `xdsd-ctl`：控制面（默认通过 `xdsd ctl` 启动）
- `xdsd`：CLI（由 `xdsd-cli` 构建）
- `migration`：数据库迁移（`migration up|down|status|...`）

```bash
# 默认启动控制面（不带管理台）：tini -- xdsd ctl
docker run --rm -p 15000:15000 -p 15001:15001 \
  -e DATABASE_URL=postgres://... -e REDIS_URL=redis://... \
  ghcr.io/@REPO@:@VERSION@

# 需要管理台时显式加 --ui
docker run --rm -p 15000:15000 -p 15001:15001 \
  -e DATABASE_URL=postgres://... -e REDIS_URL=redis://... \
  ghcr.io/@REPO@:@VERSION@ xdsd ctl --ui

# 在容器里跑迁移
docker run --rm -e DATABASE_URL=postgres://... \
  ghcr.io/@REPO@:@VERSION@ migration status
```

> 管理台的会话 Cookie 在 release 构建带 `Secure`，请经 HTTPS（或 TLS 终止反代）访问；
> 纯 HTTP 下浏览器登录不会保持。反代需保留 Host，并把外部主机名加入 `XDSD_ALLOWED_HOSTS`。

验证镜像签名：

```bash
cosign verify ghcr.io/@REPO@:@VERSION@ \
  --certificate-identity-regexp '^https://github.com/@REPO@/.github/workflows/release.yml@refs/tags/[01]\..*$' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
<!-- dockerhub:start -->

cosign verify @DOCKER_IMAGE@:@VERSION@ \
  --certificate-identity-regexp '^https://github.com/@REPO@/.github/workflows/release.yml@refs/tags/[01]\..*$' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
<!-- dockerhub:end -->
```
