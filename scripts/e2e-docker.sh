#!/usr/bin/env bash
#
# 用 docker 跑集成测试：临时起 PostgreSQL + Redis，跑完即删。
#
# 只依赖 docker：不装本地的 PG/Redis，也不碰它们的默认端口（这里用 55432 / 56379）。
# 容器用 `--rm` + trap 清理，异常退出也不会留垃圾。
#
# 用法：
#   scripts/e2e-docker.sh                                 # store + ctl + migration 全部集成测试
#   XDSD_E2E_CRATES="xdsd-store" scripts/e2e-docker.sh    # 只跑一个 crate
#
# 退出码即 cargo test 的退出码；失败时把容器日志的最后几十行打出来。

set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/containers.sh

CRATES="${XDSD_E2E_CRATES:-xdsd-store xdsd-ctl migration}"

trap 'stop_containers' EXIT INT TERM

require_docker
start_containers

# 集成测试共享同一个库与 Redis：并发跑会互相踩（同一进程内的迁移锁也会打架）
for crate in $CRATES; do
  echo "=== cargo test -p ${crate}"
  if ! cargo test -p "$crate" -- --test-threads=1; then
    DRILL_STATUS=fail
    exit 1
  fi
done

echo "全部通过。"
