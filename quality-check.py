#!/usr/bin/env python3
"""画质屏蔽检查：开关、统计、列表过滤、放出（keep=1）、探测状态、详情弹窗画质行。
用法：python3 fakemby-quality-check.py /opt/fakemby-rs/.env [--toggle]
--toggle 只在 1 号机用：开关关→开各测一次列表过滤，结束必恢复成开。
密码只从本机 .env 读，绝不打印。"""
import json, sys, sqlite3, urllib.request, urllib.error, http.cookiejar
from urllib.parse import quote

ENV_PATH = sys.argv[1]
TOGGLE = '--toggle' in sys.argv
BASE = 'http://127.0.0.1:8096'

env = {}
for line in open(ENV_PATH):
    if '=' in line:
        k, v = line.strip().split('=', 1)
        env[k.strip()] = v.strip().strip('"').strip("'")
pw = env['PANEL_PASSWORD']
DATA_DIR = env.get('DATA_DIR', '/opt/fakemby-rs/data')

cj = http.cookiejar.CookieJar()
op = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(cj))
results = []


def req(method, path, body=None):
    data = json.dumps(body).encode() if body is not None else None
    r = urllib.request.Request(BASE + path, data=data,
                               headers={'Content-Type': 'application/json'},
                               method=method)
    try:
        with op.open(r, timeout=20) as resp:
            raw = resp.read()
            return resp.status, json.loads(raw.decode()) if raw else None
    except urllib.error.HTTPError as e:
        raw = e.read()
        try:
            return e.code, json.loads(raw.decode())
        except Exception:
            return e.code, None


def check(name, fn):
    try:
        ok, detail = fn()
        results.append({'name': name, 'ok': bool(ok), 'detail': detail})
    except Exception as e:
        results.append({'name': name, 'ok': False, 'detail': '异常: %s' % e})


# --- 登录 ---
s, _ = req('POST', '/panel/api/login', {'password': pw})
assert s == 200, '登录失败 %s' % s


def status_quality():
    s, d = req('GET', '/panel/api/status')
    return d.get('quality', {})


# --- DB 抽样 ---
con = sqlite3.connect('file:%s/czzy.db?mode=ro' % DATA_DIR, uri=True)


def one(sql):
    row = con.execute(sql).fetchone()
    return row


def counts():
    p = one('SELECT COUNT(*) FROM quality')[0]
    b = one("SELECT COUNT(*) FROM quality WHERE width>0 AND eff_width<1920 AND keep=0")[0]
    k = one('SELECT COUNT(*) FROM quality WHERE keep=1')[0]
    u = one('SELECT COUNT(*) FROM items i LEFT JOIN quality q ON i.vod_id=q.vod_id WHERE q.vod_id IS NULL')[0]
    return p, b, k, u


BLOCKED = one("SELECT i.vod_id, i.name FROM items i JOIN quality q ON i.vod_id=q.vod_id "
              "WHERE i.type_id_1=1 AND q.width>0 AND q.eff_width<1920 AND q.keep=0 "
              "ORDER BY i.vod_id LIMIT 1")
HD = one("SELECT i.vod_id, i.name FROM items i JOIN quality q ON i.vod_id=q.vod_id "
         "WHERE i.type_id_1=1 AND q.width>0 AND q.eff_width>=1920 "
         "ORDER BY i.vod_id LIMIT 1")
KEPT = one("SELECT i.vod_id, i.name, i.type_id_1 FROM items i JOIN quality q ON i.vod_id=q.vod_id "
           "WHERE q.width>0 AND q.eff_width<1920 AND q.keep=1 "
           "ORDER BY i.vod_id LIMIT 1")


def search_present(vod_id, name, parent_lib='czzy-lib-1'):
    s, d = req('GET', '/Users/panel/Items?SearchTerm=%s&ParentId=%s&Limit=10'
               % (quote(name), parent_lib))
    items = (d or {}).get('Items') or []
    return any(it.get('Id') == 'czzy-vod-%d' % vod_id for it in items), \
        'status=%s total=%s 命中=%s' % (s, (d or {}).get('TotalRecordCount'),
                                        [it.get('Name') for it in items][:3])


def c_switch_on():
    q = status_quality()
    return q.get('enabled') is True and q.get('minWidth') == 1920, \
        'enabled=%s minWidth=%s probed=%s blocked=%s running=%s done=%s' % (
            q.get('enabled'), q.get('minWidth'), q.get('probed'), q.get('blocked'),
            q.get('running'), q.get('done'))


def c_counts():
    p, b, k, u = counts()
    q = status_quality()
    ok = (p == q.get('probed') and b == q.get('blocked'))
    return ok, '已探=%s 已屏蔽=%s 已放出(keep=1)=%s 未探测=%s（面板：已探=%s 已屏蔽=%s）' % (
        p, b, k, u, q.get('probed'), q.get('blocked'))


def c_blocked_hidden():
    if not BLOCKED:
        return False, '库里找不到被屏蔽的电影样例'
    present, detail = search_present(BLOCKED[0], BLOCKED[1])
    return (not present), '被屏蔽片《%s》(%s) 开关开时搜%s：%s' % (
        BLOCKED[1], BLOCKED[0], '不到' if not present else '得到', detail)


def c_hd_visible():
    if not HD:
        return False, '库里找不到高清电影样例'
    present, detail = search_present(HD[0], HD[1])
    return present, '高清片《%s》(%s) 开关开时搜%s：%s' % (
        HD[1], HD[0], '得到' if present else '不到', detail)


def c_kept_visible():
    if not KEPT:
        return None, '库里没有 keep=1（已放出）的条目，无从验证放出路径'
    present, detail = search_present(KEPT[0], KEPT[1], 'czzy-lib-%d' % KEPT[2])
    return present, '已放出片《%s》(%s) 开关开时搜%s：%s' % (
        KEPT[1], KEPT[0], '得到' if present else '不到', detail)


def c_panel_item_blocked():
    if not BLOCKED:
        return False, '无被屏蔽样例'
    s, d = req('GET', '/panel/api/item/%d' % BLOCKED[0])
    q = (d or {}).get('quality') or {}
    # quality.blocked 是 1/0 数字（Node 与 Rust 同形），不是布尔
    return s == 200 and q.get('blocked') in (1, True), \
        '弹窗画质：%s' % json.dumps(q, ensure_ascii=False)


def c_panel_item_hd():
    if not HD:
        return False, '无高清样例'
    s, d = req('GET', '/panel/api/item/%d' % HD[0])
    q = (d or {}).get('quality') or {}
    return s == 200 and q.get('blocked') in (0, False), \
        '弹窗画质：%s' % json.dumps(q, ensure_ascii=False)


def c_probe_done():
    q = status_quality()
    if not q.get('done'):
        return None, '探测未完成：running=%s done=%s' % (q.get('running'), q.get('done'))
    return True, '探测已完成 done=true，跑完时间=%s' % q.get('finishedAt')


def c_restart_rejected():
    q = status_quality()
    if not q.get('done'):
        return None, '探测未完成，跳过 409 断言'
    s, d = req('POST', '/panel/api/quality/start', {'reset': False})
    return s == 409, 'done 时不带 reset 点重新探测：status=%s（409=拒绝启动，符合设计）' % s


check('开关开 + 阈值 1920', c_switch_on)
check('统计与面板一致', c_counts)
check('被屏蔽片不进列表', c_blocked_hidden)
check('高清片正常进列表', c_hd_visible)
kept = c_kept_visible()
results.append({'name': '已放出片正常进列表', 'ok': kept[0] if kept[0] is not None else True,
                'detail': kept[1], 'skipped': kept[0] is None})
check('详情弹窗标已屏蔽', c_panel_item_blocked)
check('详情弹窗标未屏蔽', c_panel_item_hd)
check('探测已完成', c_probe_done)
check('探测跑完不再自启', c_restart_rejected)

if TOGGLE and BLOCKED:
    restored = None
    try:
        s, d = req('POST', '/panel/api/quality/config', {'enabled': False})
        q = status_quality()
        check('开关关后统计归零', lambda: (
            q.get('enabled') is False and q.get('blocked') == 0,
            'enabled=%s blocked=%s' % (q.get('enabled'), q.get('blocked'))))
        present, detail = search_present(BLOCKED[0], BLOCKED[1])
        check('开关关后被屏蔽片出现', lambda: (
            present, '《%s》开关关时搜%s：%s' % (
                BLOCKED[1], '得到' if present else '不到', detail)))
    finally:
        s, d = req('POST', '/panel/api/quality/config', {'enabled': True})
        q = status_quality()
        restored = q.get('enabled') is True
        check('开关已恢复开启', lambda: (
            restored, 'enabled=%s blocked=%s' % (q.get('enabled'), q.get('blocked'))))
        present, detail = search_present(BLOCKED[0], BLOCKED[1])
        check('恢复后被屏蔽片再次消失', lambda: (
            not present, '《%s》恢复后搜%s' % (BLOCKED[1], '不到' if not present else '得到')))

passed = sum(1 for r in results if r['ok'] and not r.get('skipped'))
failed = [r for r in results if not r['ok'] and not r.get('skipped')]
print(json.dumps({'passed': passed, 'failed': len(failed), 'total': len(results),
                  'samples': {'blocked': BLOCKED, 'hd': HD, 'kept': KEPT},
                  'checks': results}, ensure_ascii=False, indent=1))
