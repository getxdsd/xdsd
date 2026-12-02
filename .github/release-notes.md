# xdsd @TAG@

控制面 **@VERSION@** 的 Linux musl 静态二进制与容器镜像。

## 下载

下面是 `xdsd` 命令行（由 `xdsd-cli` 构建）的两个架构产物；控制面与迁移工具随容器镜像发布。

| 平台 | 文件 |
| --- | --- |
| Linux x86_64 (musl) | `xdsd-linux-amd64` |
| Linux arm64 (musl) | `xdsd-linux-arm64` |

- `SHA256SUMS`：两个二进制的 SHA-256 校验和
- `SHA256SUMS.bundle`：Sigstore keyless 签名（cosign bundle）

## 校验

```bash
curl -LO https://github.com/@REPO@/releases/download/@TAG@/xdsd-linux-amd64
curl -LO https://github.com/@REPO@/releases/download/@TAG@/xdsd-linux-arm64
curl -LO https://github.com/@REPO@/releases/download/@TAG@/SHA256SUMS
curl -LO https://github.com/@REPO@/releases/download/@TAG@/SHA256SUMS.bundle

cosign verify-blob \
  --bundle SHA256SUMS.bundle \
  --certificate-identity-regexp '^https://github.com/@REPO@/.github/workflows/release.yml@refs/tags/[01]\..*$' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  SHA256SUMS

sha256sum -c SHA256SUMS
```

`cosign` 安装见 <https://docs.sigstore.dev/cosign/system_config/installation/>。

## 安装

```bash
install -m 0755 xdsd-linux-amd64 /usr/local/bin/xdsd
xdsd --version
```

## 容器镜像

```bash
docker pull ghcr.io/@REPO@:@VERSION@
docker pull @DOCKER_IMAGE@:@VERSION@
```

镜像 digest（两个仓库相同）：`@DIGEST@`

镜像基于 `alpine:3.22`，包含：

- `xdsd-ctl`：控制面（默认通过 `xdsd ctl` 启动）
- `xdsd`：CLI（由 `xdsd-cli` 构建）
- `migration`：数据库迁移（`migration up|down|status|...`）

```bash
# 默认启动控制面（不带管理台）：tini -- xdsd ctl
docker run --rm -p 15000:15000 -p 15001:15001 -p 9100:9100 \
  -e DATABASE_URL=postgres://... -e REDIS_URL=redis://... \
  ghcr.io/@REPO@:@VERSION@

# 需要管理台时显式加 --ui
docker run --rm -p 15000:15000 -p 15001:15001 -p 9100:9100 \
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

cosign verify @DOCKER_IMAGE@:@VERSION@ \
  --certificate-identity-regexp '^https://github.com/@REPO@/.github/workflows/release.yml@refs/tags/[01]\..*$' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com
```
