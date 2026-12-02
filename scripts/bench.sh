#!/usr/bin/env bash
#
# 压测基线：起临时 PG + Redis，跑 `bench_test` 里那几条标了 `#[ignore]` 的用例。
#
# **必须 release**：debug 下的 protobuf 编码慢一个数量级，量出来的数没有参考价值。
#
# 用法：
#   scripts/bench.sh                          # 默认规模（10 万实例 / 200 条流 / 500 次写）
#   XDSD_BENCH_INSTANCES=300000 scripts/bench.sh
#
# 输出直接贴进 `docs/bench.md`，并在那里记机器型号与日期——脱离硬件的毫秒数没有意义。

set -euo pipefail
cd "$(dirname "$0")/.."
source scripts/containers.sh

trap 'stop_containers' EXIT INT TERM

require_docker
start_containers

echo "=== 压测（release）"
if ! cargo test -p xdsd-ctl --release bench_ -- --ignored --nocapture --test-threads=1; then
  DRILL_STATUS=fail
  exit 1
fi

echo
echo "把上面 bench_* 那几行贴进 docs/bench.md，并记下机器型号与内核版本。"
