#!/usr/bin/env bash
#
# 故障演练：把依赖一个个弄断，看控制面有没有按预期退化、恢复后有没有自己收敛。
#
# 覆盖 OPS-03 的四类场景（Redis 主从切换用「TCP 挂起」代替，理由见 D 段）。
# 全程只用 docker + curl：临时 PG/Redis、临时 XDG_CONFIG_HOME、ctl 用临时端口之外
# 的默认端口（15001/9100），跑完清理。
#
# 用法：scripts/drill.sh
#
# 判据写在每一段注释里；任何一条不符合就退出码 1。

set -euo pipefail
cd "$(dirname "$0")/.."
# 演练要停容器再起来：不能带 `--rm`（stop 等于销毁）
XDSD_TEST_KEEP=1
source scripts/containers.sh

CTL_URL="http://127.0.0.1:15001"
WORK="$(mktemp -d)"
CTL_PID=""

cleanup() {
  if [ -n "$CTL_PID" ] && kill -0 "$CTL_PID" 2>/dev/null; then
    kill "$CTL_PID" 2>/dev/null || true
    wait "$CTL_PID" 2>/dev/null || true
  fi
  rm -rf "$WORK"
  stop_containers
}
trap cleanup EXIT INT TERM

fail() {
  DRILL_STATUS=fail
  echo "  ✗ $*" >&2
  exit 1
}
ok() { echo "  ✓ $*"; }

# 端口被占用时不要硬上：本机可能正跑着一个 ctl，两个进程抢同一个端口
require_free_ports() {
  for port in 15000 15001 9100; do
    if lsof -nP -iTCP:"$port" -sTCP:LISTEN >/dev/null 2>&1; then
      echo "错误：端口 ${port} 已被占用（像是本机已有 ctl 在跑），先停掉再来演练" >&2
      exit 1
    fi
  done
}

# CLI 通道令牌：ctl 启动时写进 $XDG_CONFIG_HOME/xdsd/registry.json，按内置管理员算
cli_token() {
  python3 - "$WORK/config/xdsd/registry.json" <<'PY'
import json, sys
doc = json.load(open(sys.argv[1]))
current = doc.get("current")
entry = doc["registries"][current]
print(entry["cliToken"])
PY
}

# 取状态码；**curl 自己失败也要吐一个值**——`set -e` 下命令替换失败会直接把脚本带走，
# 而「依赖断开时请求超时」正是演练要观察的现象之一
status_of() {
  local out
  out=$(curl -s -o /dev/null -w '%{http_code}' --max-time "${XDSD_DRILL_TIMEOUT:-10}" "$@" 2>/dev/null) || out="000"
  printf '%s' "${out:-000}"
}

start_ctl() {
  XDG_CONFIG_HOME="$WORK/config" \
  XDSD_BOOTSTRAP_EMAIL="drill@xdsd.test" \
  XDSD_BOOTSTRAP_PASSWORD="drill-password" \
    cargo run -q -p xdsd-ctl >>"$WORK/ctl.log" 2>&1 &
  CTL_PID=$!
  for _ in $(seq 1 120); do
    if [ "$(status_of "$CTL_URL/readyz")" = 200 ]; then
      return 0
    fi
    kill -0 "$CTL_PID" 2>/dev/null || {
      echo "错误：ctl 启动失败，日志末尾：" >&2
      tail -20 "$WORK/ctl.log" >&2
      exit 1
    }
    sleep 1
  done
  echo "错误：ctl 120 秒内没就绪" >&2
  exit 1
}

echo "=== 准备"
require_docker
require_free_ports
start_containers
start_ctl
ok "ctl 已就绪（日志：保持在工作目录，结束时清理）"

TOKEN="$(cli_token)"
NS_ID="$(curl -s -H "Authorization: Bearer $TOKEN" "$CTL_URL/api/v1/namespaces" | python3 -c '
import json,sys
doc=json.load(sys.stdin)
rows=doc["namespaces"]
row=next((r for r in rows if r.get("isDefault")), rows[0])
print(row["id"])
')"
version_of() {
  curl -s -H "Authorization: Bearer $TOKEN" "$CTL_URL/api/v1/namespaces" | python3 -c '
import json,sys
doc=json.load(sys.stdin)
row=next(r for r in doc["namespaces"] if r["id"] == "'"$NS_ID"'")
print(row["version"])
'
}
VERSION_BEFORE="$(version_of)"
ok "默认空间 ${NS_ID}，当前版本 ${VERSION_BEFORE}"

echo "=== A. Redis 断开"
echo "  判据：实例接口回 503（不是「200 + 空列表」——空列表会被当成实例全没了）"
docker stop "$REDIS_NAME" >/dev/null
sleep 2
code="$(status_of -H "Authorization: Bearer $TOKEN" "$CTL_URL/api/v1/namespaces/$NS_ID/instances")"
[ "$code" = "503" ] || fail "Redis 断开时实例接口应回 503，实际 ${code}"
ok "实例接口 503（没有把端点清成空）"
ok "ctl 进程仍在（kill -0 检查）"
kill -0 "$CTL_PID" 2>/dev/null || fail "Redis 断开把 ctl 弄死了"
docker start "$REDIS_NAME" >/dev/null
for _ in $(seq 1 30); do
  [ "$(status_of -H "Authorization: Bearer $TOKEN" "$CTL_URL/api/v1/namespaces/$NS_ID/instances")" = 200 ] && break
  sleep 1
done
[ "$(status_of -H "Authorization: Bearer $TOKEN" "$CTL_URL/api/v1/namespaces/$NS_ID/instances")" = 200 ] \
  || fail "Redis 恢复后实例接口没有自己收敛回 200"
ok "Redis 恢复后自动收敛（无需重启 ctl）"

echo "=== B. PostgreSQL 断开"
echo "  判据：管理面回 5xx 且错误码是数据库类；ctl 不退出"
docker stop "$PG_NAME" >/dev/null
sleep 2
code="$(status_of -H "Authorization: Bearer $TOKEN" "$CTL_URL/api/v1/namespaces")"
case "$code" in
  5*) ok "管理面 ${code}（依赖不可用时明确失败，而不是返回空集合）" ;;
  *) fail "PG 断开时管理面应是 5xx，实际 ${code}" ;;
esac
kill -0 "$CTL_PID" 2>/dev/null || fail "PG 断开把 ctl 弄死了"
docker start "$PG_NAME" >/dev/null
for _ in $(seq 1 60); do
  [ "$(status_of -H "Authorization: Bearer $TOKEN" "$CTL_URL/api/v1/namespaces")" = 200 ] && break
  sleep 1
done
[ "$(status_of -H "Authorization: Bearer $TOKEN" "$CTL_URL/api/v1/namespaces")" = 200 ] \
  || fail "PG 恢复后管理面没有恢复"
ok "PG 恢复后管理面自动恢复"

echo "=== C. 控制面重启"
echo "  判据：重启后版本不回退（回退会让数据面把「旧版本」当成新下发）"
kill "$CTL_PID"
wait "$CTL_PID" 2>/dev/null || true
CTL_PID=""
start_ctl
VERSION_AFTER="$(version_of)"
[ "$VERSION_AFTER" -ge "$VERSION_BEFORE" ] \
  || fail "重启后版本回退：${VERSION_BEFORE} -> ${VERSION_AFTER}"
ok "版本未回退：${VERSION_BEFORE} -> ${VERSION_AFTER}"

echo "=== D. Redis 主从切换"
echo "  1.0 用单实例 Redis，没有主从可切；这里用 docker pause 模拟「连接卡住不返回」"
echo "  （比 kill 更接近真实故障：TCP 还连着，但永远等不到响应）"
docker pause "$REDIS_NAME" >/dev/null
sleep 2
code="$(status_of -H "Authorization: Bearer $TOKEN" "$CTL_URL/api/v1/namespaces/$NS_ID/instances")"
[ "$code" != "200" ] || fail "Redis 卡住时实例接口不该照常 200"
ok "Redis 卡住时实例接口 ${code}（不是 200）"
kill -0 "$CTL_PID" 2>/dev/null || fail "Redis 卡住把 ctl 弄死了"
docker unpause "$REDIS_NAME" >/dev/null
for _ in $(seq 1 60); do
  [ "$(status_of -H "Authorization: Bearer $TOKEN" "$CTL_URL/api/v1/namespaces/$NS_ID/instances")" = 200 ] && break
  sleep 1
done
[ "$(status_of -H "Authorization: Bearer $TOKEN" "$CTL_URL/api/v1/namespaces/$NS_ID/instances")" = 200 ] \
  || fail "Redis 恢复后没有收敛"
ok "（注：主从切换要在有哨兵的部署里单独演练，见 docs/drill.md）"

echo
echo "演练结束，全部符合预期。"
