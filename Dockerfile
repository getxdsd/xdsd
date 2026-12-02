# syntax=docker/dockerfile:1

# 运行层只负责装配：三个二进制由 CI 用 cross 以 musl 静态编译，镜像里没有 Rust 工具链。
# 基础镜像固定到 Alpine 3.22（满足 >= 3.18 的要求，且仍在支持期内）。
FROM alpine:3.22

# buildx 自动注入：linux/amd64 -> amd64，linux/arm64 -> arm64
ARG TARGETARCH
ARG XDSD_VERSION=dev
ARG XDSD_SOURCE=https://github.com/getxdsd/xdsd

# curl 是 webhook 投递的运行时依赖（ctl 通过系统 curl 发请求）；
# ca-certificates 供 TLS 校验；tini 负责 PID 1 的信号转发与僵尸回收。
RUN apk add --no-cache ca-certificates curl tini \
    && addgroup -S -g 10001 xdsd \
    && adduser -S -D -H -u 10001 -G xdsd -h /var/lib/xdsd -s /sbin/nologin xdsd \
    && mkdir -p /var/lib/xdsd/config \
    && chown -R xdsd:xdsd /var/lib/xdsd \
    && chmod 0700 /var/lib/xdsd/config

COPY dist/linux-${TARGETARCH}/xdsd-ctl /usr/local/bin/xdsd-ctl
COPY dist/linux-${TARGETARCH}/xdsd /usr/local/bin/xdsd
COPY dist/linux-${TARGETARCH}/migration /usr/local/bin/migration

RUN chmod 0755 \
    /usr/local/bin/xdsd-ctl \
    /usr/local/bin/xdsd \
    /usr/local/bin/migration

# 构建期冒烟：确认这个架构的二进制真能在 Alpine 里跑起来（arm64 下由 buildx/QEMU 执行）。
RUN /usr/local/bin/xdsd --version \
    && /usr/local/bin/xdsd-ctl --version

LABEL org.opencontainers.image.title="xdsd" \
      org.opencontainers.image.description="通用 xDS 控制面（0.x Beta）" \
      org.opencontainers.image.version="${XDSD_VERSION}" \
      org.opencontainers.image.licenses="MIT OR Apache-2.0" \
      org.opencontainers.image.source="${XDSD_SOURCE}"

USER xdsd
# CLI 配置目录显式用 XDSD_CLI_CONFIG_DIR，不再在服务 home 下套 .config/xdsd：
# ctl 把 CLI 通道凭据写到 /var/lib/xdsd/config/registry.json，xdsd CLI 读同一份。
# 目录预建好并交给运行用户；ctl 自己也会兜底 create_dir_all。
ENV HOME=/var/lib/xdsd \
    XDSD_CLI_CONFIG_DIR=/var/lib/xdsd/config \
    RUST_LOG=info,sqlx=warn,sea_orm=warn,hyper=warn

EXPOSE 15000 15001 9100

# /readyz 依赖 PG / Redis：容器编排可以把“依赖没齐”与“进程挂了”分开处理。
HEALTHCHECK --interval=30s --timeout=3s --start-period=20s --retries=3 \
    CMD curl -fsS --noproxy '*' -o /dev/null http://127.0.0.1:15001/readyz || exit 1

# 默认通过 xdsd 的外部子命令约定启动同目录的 xdsd-ctl（`xdsd ctl` -> `xdsd-ctl`）。
# 需要管理台时显式加参数：`docker run ... <image> xdsd ctl --ui`
ENTRYPOINT ["/sbin/tini", "--"]
CMD ["xdsd", "ctl"]
