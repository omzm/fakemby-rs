#!/bin/bash
# Rust 版 FAKEMBY 带数据烟雾：种子库 → 核 Emby 列表/季聚合/详情。
set -u
BIN="${1:-$HOME/workspace/fakemby-rs/target/release/fakemby}"
DATA_DIR="${2:-/tmp/fakemby-rs-smoke2}"
PORT="${3:-18097}"
rm -rf "$DATA_DIR"
mkdir -p "$DATA_DIR"
# 先起一次建库（FAKEMBY_NO_SYNC=1：不跑启动同步，不拉源站）
PANEL_PASSWORD=testpassword123 DATA_DIR="$DATA_DIR" PORT="$PORT" HOST=127.0.0.1 \
  SYNC_INTERVAL_MIN=100000 FAKEMBY_NO_SYNC=1 "$BIN" > /tmp/fakemby-rs-smoke2.log 2>&1 &
PID=$!
for i in $(seq 1 30); do curl -sf "http://127.0.0.1:$PORT/System/Ping" >/dev/null 2>&1 && break; sleep 0.5; done
kill $PID 2>/dev/null; wait $PID 2>/dev/null
# 同上：$! 未必是二进制本身，补杀一次，确认端口已释放再继续
pkill -f "[.]/target/release/fakemby" 2>/dev/null || true
for i in $(seq 1 20); do curl -sf "http://127.0.0.1:$PORT/System/Ping" >/dev/null 2>&1 || break; sleep 0.5; done
python3 - "$DATA_DIR/czzy.db" <<'EOF'
import sqlite3, json, sys, time
con = sqlite3.connect(sys.argv[1])
# first_seen_at 用当前时间：今日入库/最新列表按当天过滤，种子就是今天入库的
now_ms = int(time.time() * 1000)
items = [
 (1, 1, 1, '速度与激情', '', 2023, '2026-12-30 10:00:00', 1700000000, now_ms),
 (2, 2, 2, '超级飞侠', '第十七季', 2024, '2026-12-30 11:00:00', 1700000000, now_ms),
 (3, 2, 2, '超级飞侠', '第十八季', 2025, '2026-12-30 12:00:00', 1700000000, now_ms),
]
for (vid, t, t1, name, sub, year, time, tadd, fs) in items:
    j = json.dumps({"vod_id": vid, "vod_name": name, "vod_sub": sub, "type_id": t, "type_id_1": t1,
        "vod_year": str(year), "vod_time": time, "vod_time_add": tadd, "vod_serial": "30", "vod_total": "30"},
        ensure_ascii=False)
    con.execute("INSERT INTO items(vod_id,type_id,type_id_1,name,sub,year,vod_time,vod_time_add,first_seen_at,json,score,play_hash) VALUES(?,?,?,?,?,?,?,?,?,?,NULL,'')",
      (vid, t, t1, name, sub, year, time, tadd, fs, j))
con.execute("INSERT INTO tmdb_matches VALUES(2,71026,'tv',17,'auto','超级飞侠',2024,1700000000000)")
con.execute("INSERT INTO tmdb_matches VALUES(3,71026,'tv',18,'auto','超级飞侠',2025,1700000000000)")
con.execute("INSERT INTO meta(key,value) VALUES('full_done_1','1'),('full_done_2','1')")
con.commit()
print("seeded")
EOF
PANEL_PASSWORD=testpassword123 DATA_DIR="$DATA_DIR" PORT="$PORT" HOST=127.0.0.1 \
  SYNC_INTERVAL_MIN=100000 FAKEMBY_NO_SYNC=1 "$BIN" > /tmp/fakemby-rs-smoke2.log 2>&1 &
PID=$!
# $! 有时是包了一层 redirect 的 subshell，直接 kill 可能杀不到二进制本身，
# 退出时再按二进制路径补杀一次（方括号写法避免 pkill 匹配到自己的命令行）
trap 'kill $PID 2>/dev/null; sleep 1; kill -9 $PID 2>/dev/null; pkill -f "[.]/target/release/fakemby" 2>/dev/null || true' EXIT
for i in $(seq 1 30); do curl -sf "http://127.0.0.1:$PORT/System/Ping" >/dev/null 2>&1 && break; sleep 0.5; done
ok=0; fail=0
check() {
  local desc="$1"; shift
  if eval "$*" >/tmp/fakemby-rs-smoke2.out 2>&1; then ok=$((ok+1)); echo "PASS $desc"; else fail=$((fail+1)); echo "FAIL $desc"; cat /tmp/fakemby-rs-smoke2.out; fi
}
BASE="http://127.0.0.1:$PORT"
COOKIE_JAR=/tmp/fakemby-rs-smoke2-cookies.txt
rm -f "$COOKIE_JAR"
curl -sf -c "$COOKIE_JAR" -X POST "$BASE/panel/api/login" -H 'Content-Type: application/json' -d '{"password":"testpassword123"}' >/dev/null
check "items total 2 (seasons merged)" "curl -sf -b $COOKIE_JAR '$BASE/Users/panel/Items?IncludeItemTypes=Series&ParentId=czzy-lib-2' | grep -q '\"TotalRecordCount\":1'"
check "items have Id (vod_item)" "curl -sf -b $COOKIE_JAR '$BASE/Users/panel/Items?IncludeItemTypes=Series&ParentId=czzy-lib-2' | grep -q '\"Id\":\"czzy-vod-2\"'"
check "latest is bare list" "curl -sf -b $COOKIE_JAR '$BASE/Users/panel/Items/Latest?ParentId=czzy-lib-2&Limit=10' | head -c 1 | grep -q '^\['"
check "items search" "curl -sf -b $COOKIE_JAR '$BASE/Users/panel/Items?SearchTerm=%E9%80%9F%E5%BA%A6' | grep -q '速度与激情'"
check "series detail merged name" "curl -sf -b $COOKIE_JAR $BASE/Users/panel/Items/czzy-vod-2 | grep -q '\"Name\":\"超级飞侠\"'"
check "series detail childcount 2" "curl -sf -b $COOKIE_JAR $BASE/Users/panel/Items/czzy-vod-2 | grep -q '\"ChildCount\":2'"
check "seasons list 2" "curl -sf -b $COOKIE_JAR $BASE/Shows/czzy-vod-2/Seasons | grep -q '\"TotalRecordCount\":2'"
check "season 17 name" "curl -sf -b $COOKIE_JAR $BASE/Shows/czzy-vod-2/Seasons | grep -q '第 17 季'"
# 最新列表按库合并：S17+S18 是同一系列，只出一条；Node 版 Latest 是裸数组
check "latest 1 (seasons merged)" "curl -sf -b $COOKIE_JAR '$BASE/Users/panel/Items/Latest?ParentId=czzy-lib-2&Limit=10' | python3 -c \"import json,sys; d=json.load(sys.stdin); assert isinstance(d, list) and len(d)==1 and d[0]['Name']=='超级飞侠', d\""
check "panel today 3" "curl -sf -b $COOKIE_JAR '$BASE/panel/api/today' | grep -q '\"total\":3'"
check "panel tmdb status matched 2" "curl -sf -b $COOKIE_JAR $BASE/panel/api/status | grep -q '\"matched\":2'"
check "panel item detail" "curl -sf -b $COOKIE_JAR $BASE/panel/api/item/2 | grep -q '\"vodId\":2'"
echo "---- $ok passed, $fail failed ----"
tail -5 /tmp/fakemby-rs-smoke2.log
[ "$fail" -eq 0 ]
