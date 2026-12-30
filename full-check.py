#!/usr/bin/env python3
"""FAKEMBY 全面检查：登录面板后扫面板 + Emby 全接口，输出 JSON。
用法：python3 fakemby-full-check.py /opt/fakemby-rs/.env
密码只从本机 .env 读，绝不打印。"""
import json, sys, time, urllib.request, urllib.error, http.cookiejar, http.client
from datetime import datetime, timezone

ENV_PATH = sys.argv[1]
BASE = 'http://127.0.0.1:8096'

pw = None
for line in open(ENV_PATH):
    if line.startswith('PANEL_PASSWORD='):
        pw = line.strip().split('=', 1)[1].strip().strip('"').strip("'")
        break
assert pw, 'no PANEL_PASSWORD in env'

cj = http.cookiejar.CookieJar()
op = urllib.request.build_opener(urllib.request.HTTPCookieProcessor(cj))
results = []


def req(method, path, body=None, headers=None, follow=True):
    url = BASE + path
    data = json.dumps(body).encode() if body is not None else None
    h = {'Content-Type': 'application/json'}
    if headers:
        h.update(headers)
    r = urllib.request.Request(url, data=data, headers=h, method=method)
    if not follow:
        # 不跟随跳转：用 http.client 直取状态码
        from urllib.parse import urlparse
        u = urlparse(url)
        conn = http.client.HTTPConnection(u.hostname, u.port, timeout=10)
        conn.request(method, u.path + ('?' + u.query if u.query else ''),
                     body=data, headers=h)
        resp = conn.getresponse()
        raw = resp.read()
        conn.close()
        return resp.status, dict(resp.getheaders()), raw
    try:
        with op.open(r, timeout=15) as resp:
            raw = resp.read()
            return resp.status, dict(resp.headers), raw
    except urllib.error.HTTPError as e:
        return e.code, dict(e.headers), e.read()


def js(raw):
    try:
        return json.loads(raw.decode())
    except Exception:
        return None


def check(name, fn):
    try:
        ok, detail = fn()
        results.append({'name': name, 'ok': bool(ok), 'detail': detail})
    except Exception as e:
        results.append({'name': name, 'ok': False, 'detail': '异常: %s' % e})


def jget(path):
    s, _, raw = req('GET', path)
    return s, js(raw), raw


# --- 公开接口 ---
def c_ping():
    s, _, raw = req('GET', '/System/Ping')
    return s == 200 and raw == b'Emby Server', 'status=%s body=%s' % (s, raw[:20])


def c_public():
    s, d, _ = jget('/System/Info/Public')
    return s == 200 and d, 'version=%s name=%s' % (d.get('FakembyVersion'), d.get('ServerName')) if d else 'status=%s' % s


def c_users_public():
    s, d, _ = jget('/Users/Public')
    return s == 200, 'status=%s users=%s' % (s, len(d) if isinstance(d, list) else d)


def c_panel_page():
    s, _, raw = req('GET', '/panel')
    return s == 200 and b'FAKEMBY' in raw, 'status=%s bytes=%d' % (s, len(raw))


# --- 面板登录 ---
def c_login():
    s, _, _ = req('POST', '/panel/api/login', {'password': pw})
    return s == 200, 'status=%s' % s


check('公开 Ping', c_ping)
check('公开 Info', c_public)
check('公开 Users', c_users_public)
check('面板页', c_panel_page)
check('面板登录', c_login)

STATUS = {}


def c_status():
    s, d, _ = jget('/panel/api/status')
    if s != 200 or not d:
        return False, 'status=%s' % s
    STATUS.update(d)
    sync = d.get('sync', {})
    tmdb = d.get('tmdb', {})
    q = d.get('quality', {})
    last = sync.get('lastSyncAt', '')
    age = ''
    try:
        # Rust 时间戳带 9 位小数（纳秒），fromisoformat 只认 6 位，先截断
        import re as _re
        last6 = _re.sub(r'\.(\d{6})\d+', r'.\1', last)
        t = datetime.fromisoformat(last6.replace('Z', '+00:00'))
        age = '%d 分钟前' % ((datetime.now(timezone.utc) - t).total_seconds() // 60)
    except Exception:
        pass
    return True, 'v%s items=%s today+%s/%s tmdb=%s/%s 今日匹配=%s 失败=%s 画质开=%s 已探=%s 已屏蔽=%s 上次同步=%s(%s)' % (
        d.get('version'), sync.get('totalItems'), sync.get('today', {}).get('added'),
        sync.get('today', {}).get('updated'), tmdb.get('matched'), tmdb.get('eligible'),
        tmdb.get('matchedToday'), tmdb.get('failedCount'), q.get('enabled'),
        q.get('probed'), q.get('blocked'), last, age)


def c_today():
    s, d, _ = jget('/panel/api/today')
    return s == 200 and d, 'total=%s' % d.get('total') if d else 'status=%s' % s


def c_today_matched():
    s, d, _ = jget('/panel/api/today?matched=1')
    return s == 200 and d, 'total=%s' % d.get('total') if d else 'status=%s' % s


def c_search():
    s, d, _ = jget('/panel/api/matched/search?q=%E8%B6%85%E7%BA%A7%E9%A3%9E%E4%BE%A0')
    return s == 200 and d, 'total=%s' % d.get('total') if d else 'status=%s' % s


def c_logs():
    s, d, _ = jget('/panel/api/logs')
    items = (d or {}).get('items', [])
    good = items and isinstance(items[0], dict) and isinstance(items[0].get('at'), int)
    return s == 200 and good, 'items=%d 首条=%s' % (
        len(items), json.dumps(items[0], ensure_ascii=False)[:120] if items else '-')


def c_version():
    s, d, _ = jget('/panel/api/version')
    return s == 200 and d, '当前=%s 最新=%s 可更新=%s' % (
        d.get('current'), d.get('latest'), d.get('available')) if d else 'status=%s' % s


def c_sessions():
    s, d, _ = jget('/panel/api/sessions')
    items = (d or {}).get('items')
    return s == 200 and isinstance(items, list), 'status=%s 会话=%s' % (s, len(items) if isinstance(items, list) else d)


check('面板状态', c_status)
check('今日入库', c_today)
check('今日匹配入库', c_today_matched)
check('今日入库搜索', c_search)
check('运行日志', c_logs)
check('在线更新', c_version)
check('会话列表', c_sessions)

# --- Emby：先取一个剧集系列与一部电影的真实 id ---
SERIES_ID = MOVIE_ID = SEASON_ID = EP_ID = None


def c_pick_ids():
    global SERIES_ID, MOVIE_ID
    s, d, _ = jget('/Users/panel/Items?IncludeItemTypes=Series&ParentId=czzy-lib-2&Limit=5')
    if s == 200 and d and d.get('Items'):
        SERIES_ID = d['Items'][0]['Id']
    s, d, _ = jget('/Users/panel/Items?IncludeItemTypes=Movie&ParentId=czzy-lib-1&Limit=5')
    if s == 200 and d and d.get('Items'):
        MOVIE_ID = d['Items'][0]['Id']
    return SERIES_ID and MOVIE_ID, 'series=%s movie=%s' % (SERIES_ID, MOVIE_ID)


check('取测试用 id', c_pick_ids)


def c_views():
    s, d, _ = jget('/Users/panel/Views')
    names = [i.get('Name') for i in (d or {}).get('Items', [])]
    return s == 200 and len(names) >= 4, '库=%s' % names


def c_seasons():
    s, d, _ = jget('/Shows/%s/Seasons' % SERIES_ID)
    global SEASON_ID
    if s == 200 and d and d.get('Items'):
        SEASON_ID = d['Items'][0]['Id']
    return s == 200 and d, '季数=%s' % d.get('TotalRecordCount') if d else 'status=%s' % s


def c_episodes():
    s, d, _ = jget('/Shows/%s/Episodes?SeasonId=%s' % (SERIES_ID, SEASON_ID))
    global EP_ID
    if s == 200 and d and d.get('Items'):
        EP_ID = d['Items'][0]['Id']
    return s == 200 and d, '集数=%s 首集=%s' % (
        d.get('TotalRecordCount'), d['Items'][0].get('Name') if d.get('Items') else '-') if d else 'status=%s' % s


def c_series_detail():
    s, d, _ = jget('/Users/panel/Items/%s' % SERIES_ID)
    return s == 200 and d, 'Name=%s ChildCount=%s' % (d.get('Name'), d.get('ChildCount')) if d else 'status=%s' % s


def c_movie_detail():
    s, d, _ = jget('/Users/panel/Items/%s' % MOVIE_ID)
    ms = (d or {}).get('MediaSources') or []
    return s == 200 and d, 'Name=%s MediaSources=%d' % (d.get('Name'), len(ms)) if d else 'status=%s' % s


def c_playbackinfo():
    s, d, _ = jget('/Users/panel/Items/%s' % MOVIE_ID)  # warm
    # PlaybackInfo 路由只有 /Items/<id>/PlaybackInfo（不在 /Users/<id> 下面）
    s, _, raw = req('POST', '/Items/%s/PlaybackInfo' % MOVIE_ID, {})
    d = js(raw)
    ms = (d or {}).get('MediaSources') or []
    return s == 200 and len(ms) > 0, 'status=%s MediaSources=%d' % (s, len(ms))


def c_ep_playbackinfo():
    # PlaybackInfo 路由只有 /Items/<id>/PlaybackInfo（不在 /Users/<id> 下面）
    s, _, raw = req('POST', '/Items/%s/PlaybackInfo' % EP_ID, {})
    d = js(raw)
    ms = (d or {}).get('MediaSources') or []
    return s == 200 and len(ms) > 0, 'status=%s MediaSources=%d' % (s, len(ms))


def c_videos():
    # 不跟随跳转的请求也要带面板 cookie，否则 401
    cookie = '; '.join('%s=%s' % (c.name, c.value) for c in cj)
    s, h, _ = req('GET', '/Videos/%s/master.m3u8' % EP_ID, follow=False,
                 headers={'Cookie': cookie})
    loc = h.get('Location', '') if isinstance(h, dict) else ''
    return s in (301, 302), 'status=%s Location=%s' % (s, loc[:80])


def c_latest():
    s, d, _ = jget('/Users/panel/Items/Latest?ParentId=czzy-lib-2&Limit=5')
    # Node 版 Latest 直接返回裸数组（不是 {Items, TotalRecordCount} 字典）
    good = isinstance(d, list) and len(d) > 0 and d[0].get('Id')
    return s == 200 and good, '条数=%s 首条Id=%s' % (
        len(d) if isinstance(d, list) else d, d[0].get('Id') if isinstance(d, list) and d else '-')


def c_resume():
    s, d, _ = jget('/Users/panel/Items/Resume')
    return s == 200, 'status=%s total=%s' % (s, (d or {}).get('TotalRecordCount'))


def c_nextup():
    s, d, _ = jget('/Shows/NextUp')
    return s == 200, 'status=%s total=%s' % (s, (d or {}).get('TotalRecordCount'))


def c_hints():
    s, d, _ = jget('/Search/Hints?SearchTerm=%E8%B6%85%E7%BA%A7%E9%A3%9E%E4%BE%A0')
    hints = (d or {}).get('SearchHints') or []
    return s == 200 and len(hints) > 0, 'hints=%d 首条=%s' % (
        len(hints), hints[0].get('Name') if hints else '-')


def c_genres():
    s, d, _ = jget('/Genres')
    return s == 200 and d, '分类=%d' % len(d.get('Items', [])) if d else 'status=%s' % s


def c_panel_item():
    vid = MOVIE_ID.replace('czzy-vod-', '') if MOVIE_ID else ''
    s, d, _ = jget('/panel/api/item/%s' % vid)
    q = (d or {}).get('quality')
    return s == 200 and d, 'quality=%s' % (json.dumps(q, ensure_ascii=False) if q is not None else '无') if d else 'status=%s' % s


def c_tmdb_search():
    s, d, _ = jget('/panel/api/tmdb/search?q=%E8%B6%85%E7%BA%A7%E9%A3%9E%E4%BE%A0')
    items = (d or {}).get('items') if isinstance(d, dict) else None
    return s == 200 and isinstance(items, list) and len(items) > 0, 'status=%s 条数=%s' % (
        s, len(items) if isinstance(items, list) else d)


def c_image():
    s, _, raw = req('GET', '/Items/%s/Images/Primary' % MOVIE_ID)
    return s == 200, 'status=%s bytes=%d' % (s, len(raw))


check('媒体库 Views', c_views)
check('剧集季列表', c_seasons)
check('剧集集列表', c_episodes)
check('系列详情', c_series_detail)
check('电影详情', c_movie_detail)
check('电影起播信息', c_playbackinfo)
check('剧集起播信息', c_ep_playbackinfo)
check('视频跳转 302', c_videos)
check('最新列表', c_latest)
check('继续观看', c_resume)
check('接下来播放', c_nextup)
check('搜索提示', c_hints)
check('分类 Genres', c_genres)
check('面板条目画质', c_panel_item)
check('TMDB 本地搜索', c_tmdb_search)
check('海报图', c_image)

passed = sum(1 for r in results if r['ok'])
print(json.dumps({'passed': passed, 'failed': len(results) - passed,
                  'total': len(results), 'checks': results}, ensure_ascii=False, indent=1))
