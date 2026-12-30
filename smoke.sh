#!/bin/bash
# Rust 版 FAKEMBY 本地烟雾：空库起服务，核公开端点 + 面板登录/状态。
set -u
BIN="${1:-$HOME/workspace/fakemby-rs/target/release/fakemby}"
DATA_DIR="${2:-/tmp/fakemby-rs-smoke}"
PORT="${3:-18096}"
rm -rf "$DATA_DIR"
mkdir -p "$DATA_DIR"
# FAKEMBY_NO_SYNC=1：不跑启动同步，空库不拉源站
PANEL_PASSWORD=testpassword123 DATA_DIR="$DATA_DIR" PORT="$PORT" HOST=127.0.0.1 \
  SYNC_INTERVAL_MIN=100000 FAKEMBY_NO_SYNC=1 "$BIN" > /tmp/fakemby-rs-smoke.log 2>&1 &
PID=$!
# $! 有时是包了一层 redirect 的 subshell，直接 kill 可能杀不到二进制本身，
# 退出时再按二进制路径补杀一次（方括号写法避免 pkill 匹配到自己的命令行）
trap 'kill $PID 2>/dev/null; sleep 1; kill -9 $PID 2>/dev/null; pkill -f "[.]/target/release/fakemby" 2>/dev/null || true' EXIT
for i in $(seq 1 30); do
  curl -sf "http://127.0.0.1:$PORT/System/Ping" >/dev/null 2>&1 && break
  sleep 0.5
done
ok=0; fail=0
check() {
  local desc="$1"; shift
  if eval "$*" >/tmp/fakemby-rs-smoke.out 2>&1; then ok=$((ok+1)); echo "PASS $desc"; else fail=$((fail+1)); echo "FAIL $desc"; cat /tmp/fakemby-rs-smoke.out; fi
}
BASE="http://127.0.0.1:$PORT"
check "ping" "curl -sf $BASE/System/Ping | grep -q 'Emby Server'"
check "public info" "curl -sf $BASE/System/Info/Public | grep -q '4.8.11.0'"
check "panel html" "curl -sf $BASE/ | grep -q 'FAKEMBY'"
check "unauth status 401" "curl -s -o /dev/null -w '%{http_code}' $BASE/panel/api/status | grep -q 401"
COOKIE_JAR=/tmp/fakemby-rs-smoke-cookies.txt
rm -f "$COOKIE_JAR"
check "panel login" "curl -sf -c $COOKIE_JAR -X POST $BASE/panel/api/login -H 'Content-Type: application/json' -d '{\"password\":\"testpassword123\"}' | grep -q '\"ok\":true'"
check "panel status authed" "curl -sf -b $COOKIE_JAR $BASE/panel/api/status | grep -q '\"version\"'"
check "panel sessions items key" "curl -sf -b $COOKIE_JAR $BASE/panel/api/sessions | grep -q '\"items\"'"
check "panel today empty" "curl -sf -b $COOKIE_JAR '$BASE/panel/api/today' | grep -q '\"total\":0'"
check "emby unauth 401" "curl -s -o /dev/null -w '%{http_code}' $BASE/Users | grep -q 401"
check "emby views with panel cookie" "curl -sf -b $COOKIE_JAR $BASE/Users/panel/Views | grep -q 'CollectionFolder'"
check "emby genres" "curl -sf -b $COOKIE_JAR $BASE/Genres | grep -q 'czzy-genre-101'"
check "sync section in status" "curl -sf -b $COOKIE_JAR $BASE/panel/api/status | grep -q '\"sync\"'"
check "version endpoint" "curl -sf -b $COOKIE_JAR $BASE/panel/api/version | grep -q '\"current\"'"
echo "---- $ok passed, $fail failed ----"
echo "---- server log (tail) ----"
tail -15 /tmp/fakemby-rs-smoke.log
[ "$fail" -eq 0 ]
