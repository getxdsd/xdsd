#!/usr/bin/env bash
#
# 测试容器的公共部分：起 / 停一对临时的 PostgreSQL 与 Redis。
#
# 被 `e2e-docker.sh`（跑测试）、`bench.sh`（压测）、`drill.sh`（故障演练）共用。
# 只被 source，不单独执行——单独跑会立刻退出并提示。
#
# 调用方负责 `set -euo pipefail` 与 trap；这里只提供函数，不改调用方的 shell 选项。

if [ "${BASH_SOURCE[0]}" = "$0" ]; then
  echo "这是被 source 的库，不单独执行：看 e2e-docker.sh / bench.sh / drill.sh" >&2
  exit 2
fi

PG_PORT="${XDSD_TEST_PG_PORT:-55432}"
REDIS_PORT="${XDSD_TEST_REDIS_PORT:-56379}"
PG_IMAGE="${XDSD_TEST_PG_IMAGE:-postgres:18}"
REDIS_IMAGE="${XDSD_TEST_REDIS_IMAGE:-redis:7.4-alpine}"
PG_USER=xdsd
PG_PASSWORD=xdsd
PG_DB=xdsd

PG_NAME="xdsd-test-pg-$$"
REDIS_NAME="xdsd-test-redis-$$"
export DATABASE_URL="postgres://${PG_USER}:${PG_PASSWORD}@127.0.0.1:${PG_PORT}/${PG_DB}"
export REDIS_URL="redis://127.0.0.1:${REDIS_PORT}/0"
# 测试对时间的断言一律按 UTC 写，宿主机时区不参与
export TZ=UTC

# 失败时是否要抓容器日志（调用方在 trap 里判断）
DRILL_STATUS=ok

require_docker() {
  command -v docker >/dev/null 2>&1 || {
    echo "错误：找不到 docker 命令" >&2
    exit 1
  }
  docker info >/dev/null 2>&1 || {
    echo "错误：docker 守护进程没在跑（或当前用户没有权限）" >&2
    exit 1
  }
}

# 本地有就用本地：镜像仓库不一定有每个 tag，硬拉会以一句难以理解的 registry 报错收场
ensure_image() {
  local image="$1"
  docker image inspect "$image" >/dev/null 2>&1 && return
  echo "本地没有 ${image}，尝试拉取…"
  docker pull "$image" >/dev/null 2>&1 && return
  echo "错误：拉不到镜像 ${image}" >&2
  echo "换一个本机已有/可拉取的镜像：" >&2
  echo "  XDSD_TEST_PG_IMAGE=postgres:18 XDSD_TEST_REDIS_IMAGE=redis:7.4-alpine $0" >&2
  exit 1
}

start_containers() {
  ensure_image "$PG_IMAGE"
  ensure_image "$REDIS_IMAGE"

  # 演练要能把容器「停掉再起来」：`docker stop` 一个 `--rm` 容器等于直接销毁，
  # 后续 `docker start` 会报 no such container。演练场景一律关掉 `--rm`。
  local rm_flag="--rm"
  if [ "${XDSD_TEST_KEEP:-0}" = "1" ]; then
    rm_flag=""
  fi

  docker run -d $rm_flag --name "$PG_NAME" \
    -e "POSTGRES_USER=${PG_USER}" \
    -e "POSTGRES_PASSWORD=${PG_PASSWORD}" \
    -e "POSTGRES_DB=${PG_DB}" \
    -p "127.0.0.1:${PG_PORT}:5432" \
    "$PG_IMAGE" >/dev/null
  docker run -d $rm_flag --name "$REDIS_NAME" \
    -p "127.0.0.1:${REDIS_PORT}:6379" \
    "$REDIS_IMAGE" >/dev/null

  # pg_isready 是镜像自带的：比「连上去试」更能区分「还没起来」与「连不上」
  for _ in $(seq 1 60); do
    if docker exec "$PG_NAME" pg_isready -U "$PG_USER" -d "$PG_DB" >/dev/null 2>&1; then
      echo "PostgreSQL 就绪：127.0.0.1:${PG_PORT}"
      break
    fi
    sleep 1
  done
  docker exec "$PG_NAME" pg_isready -U "$PG_USER" -d "$PG_DB" >/dev/null 2>&1 || {
    echo "错误：PostgreSQL 60 秒内没就绪（镜像 ${PG_IMAGE}）" >&2
    DRILL_STATUS=fail
    exit 1
  }

  for _ in $(seq 1 30); do
    if [ "$(docker exec "$REDIS_NAME" redis-cli ping 2>/dev/null)" = PONG ]; then
      echo "Redis 就绪：127.0.0.1:${REDIS_PORT}"
      break
    fi
    sleep 1
  done
  [ "$(docker exec "$REDIS_NAME" redis-cli ping 2>/dev/null)" = PONG ] || {
    echo "错误：Redis 30 秒内没就绪（镜像 ${REDIS_IMAGE}）" >&2
    DRILL_STATUS=fail
    exit 1
  }
}

stop_containers() {
  if [ "$DRILL_STATUS" != ok ]; then
    echo "--- 失败：抓一份容器日志（末尾 40 行）"
    docker logs --tail 40 "$PG_NAME" 2>&1 || true
    docker logs --tail 40 "$REDIS_NAME" 2>&1 || true
  fi
  docker rm -f "$PG_NAME" "$REDIS_NAME" >/dev/null 2>&1 || true
}
