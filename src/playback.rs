//! 播放解析与详情缓存：对标 Node 版 `09-playback.js` 的播放部分与
//! `11-media.js` 的 `resolvePlayable` / `vodDetailForPlay`。
//!
//! - `vod_detail_by_id`：详情先读 `detail_cache`（TTL 由调用方定），
//!   缓存失效才拉源站；源站抖动时退回任意年龄的旧缓存，实在没有才报错。
//! - `vod_detail_for_play`：起播用，缓存 10 分钟（`PLAY_CACHE_MIN`）。
//! - `window_of`：直播源站列表页，每条先看一天内详情缓存（有就用带
//!   播放地址的详情），没有用列表本身的条目。
//! - `resolve_playable`：`czzy-ep-/-vod-/-season-` 解析到（条目，集）。
//! - `record_play_report`：播放上报写 userdata（90% 算看完，剧集同时
//!   镜像到系列）。

use crate::db::Db;
use crate::source::{Episode, RewriteRule, SourceClient, Vod, DEFAULT_ATTEMPTS, DEFAULT_TIMEOUT};
use crate::users::{now_ms, UserStore};
use anyhow::{anyhow, bail};
use serde_json::Value;
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;

/// 详情缓存读：`max_age_min > 0` 时只认新鲜的；`0` 表示任意年龄（抖动兜底）。
fn read_detail_cache(db: &Db, vod_id: i64, max_age_min: u64) -> Option<Vod> {
    let (json, fetched_at) = db
        .lock()
        .query_row(
            "SELECT json, fetched_at FROM detail_cache WHERE vod_id=?1",
            [vod_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        )
        .ok()?;
    if max_age_min > 0 && fetched_at < now_ms() - (max_age_min as i64) * 60_000 {
        return None;
    }
    serde_json::from_str::<Vod>(&json).ok()
}

fn write_detail_cache(db: &Db, vod_id: i64, vod: &Vod) {
    if let Ok(json) = serde_json::to_string(vod) {
        let _ = db.lock().execute(
            "INSERT INTO detail_cache(vod_id,json,fetched_at) VALUES(?1,?2,?3) \
             ON CONFLICT(vod_id) DO UPDATE SET json=excluded.json, fetched_at=excluded.fetched_at",
            rusqlite::params![vod_id, json, now_ms()],
        );
    }
}

async fn fetch_detail(client: &SourceClient, vod_id: i64) -> anyhow::Result<Vod> {
    // Node 版 `vodDetailById`（05-tmdb-match.js:848）用的是 `ac=videolist&ids=`，
    // 不是 `videodetail`：后者只返回 8 个字段、没有 `vod_play_url`，导致
    // 剧集列表 0 集、电影详情无 MediaSources、起播 404“没有播放源”。
    // 超时/重试也与 Node 版一致（10 秒、2 次）。
    let data = client
        .czzy(
            vec![
                ("ac".to_string(), "videolist".to_string()),
                ("ids".to_string(), vod_id.to_string()),
            ],
            Duration::ZERO,
            Duration::from_millis(10_000),
            2,
        )
        .await?;
    let list = data["list"]
        .as_array()
        .ok_or_else(|| anyhow!("源站返回异常"))?;
    // Node 版按 vod_id 匹配（vod_id 可能是数字也可能是字符串）
    let first = list
        .iter()
        .find(|v| {
            v["vod_id"].as_i64() == Some(vod_id)
                || v["vod_id"].as_str().and_then(|s| s.parse::<i64>().ok()) == Some(vod_id)
        })
        .ok_or_else(|| anyhow!("源站无此条目"))?;
    let vod: Vod =
        serde_json::from_value(first.clone()).map_err(|e| anyhow!("详情解析失败：{}", e))?;
    Ok(vod)
}

/// 详情：缓存（`max_age_min` 分钟内）→ 源站 → 任意年龄旧缓存兜底。
pub async fn vod_detail_by_id(
    db: &Db,
    client: &SourceClient,
    vod_id: i64,
    force: bool,
    max_age_min: u64,
) -> anyhow::Result<Vod> {
    if !force && max_age_min > 0 {
        if let Some(v) = read_detail_cache(db, vod_id, max_age_min) {
            return Ok(v);
        }
    }
    match fetch_detail(client, vod_id).await {
        Ok(v) => {
            write_detail_cache(db, vod_id, &v);
            Ok(v)
        }
        Err(e) => match read_detail_cache(db, vod_id, 0) {
            Some(v) => Ok(v),
            None => Err(e),
        },
    }
}

/// 起播详情：缓存 10 分钟（`PLAY_CACHE_MIN`，`force` 时跳过缓存）。
pub async fn vod_detail_for_play(
    db: &Db,
    client: &SourceClient,
    play_cache_min: u64,
    vod_id: i64,
    force: bool,
) -> anyhow::Result<Vod> {
    vod_detail_by_id(db, client, vod_id, force, play_cache_min).await
}

/// 直播源站列表页：每条先看详情缓存（`max_age_min` 分钟内），有就用带播放
/// 地址的详情，没有就用列表本身的条目。
pub async fn window_of(
    db: &Db,
    client: &SourceClient,
    fields: Vec<(String, String)>,
    max_age_min: u64,
) -> anyhow::Result<Vec<Vod>> {
    let data = client
        .czzy(fields, Duration::ZERO, DEFAULT_TIMEOUT, DEFAULT_ATTEMPTS)
        .await?;
    let list = data["list"].as_array().cloned().unwrap_or_default();
    let mut out = Vec::with_capacity(list.len());
    for item in list {
        let vod: Vod = match serde_json::from_value(item.clone()) {
            Ok(v) => v,
            Err(_) => continue,
        };
        let id = vod.vod_id.unwrap_or(0);
        if id > 0 && max_age_min > 0 {
            if let Some(detail) = read_detail_cache(db, id, max_age_min) {
                out.push(detail);
                continue;
            }
        }
        out.push(vod);
    }
    Ok(out)
}

/// `czzy-ep-/-vod-/-season-` 解析到（条目，集）：无源时 404。
/// `force` 时详情跳过缓存（PlaybackInfo 起播用）。
pub async fn resolve_playable(
    db: &Db,
    client: &SourceClient,
    cfg: &crate::source::SourceConfig,
    rules: &[RewriteRule],
    matcher: &mut crate::matcher::engine::Matcher,
    play_cache_min: u64,
    id: &str,
    force: bool,
) -> anyhow::Result<(Vod, Episode)> {
    if let Some(rest) = id.strip_prefix("czzy-ep-") {
        let (vod_s, idx_s) = rest
            .split_once('-')
            .ok_or_else(|| anyhow!("bad episode id"))?;
        let vod_id: i64 = vod_s.parse().map_err(|_| anyhow!("bad episode id"))?;
        let idx: usize = idx_s.parse().map_err(|_| anyhow!("bad episode id"))?;
        let vod = vod_detail_for_play(db, client, play_cache_min, vod_id, force).await?;
        let eps = crate::emby::episodes_with_air_numbers(db, matcher, cfg, rules, &vod).await;
        let ep = eps.get(idx).cloned().ok_or_else(|| anyhow!("集不存在"))?;
        if ep.sources.is_empty() {
            bail!("该集没有播放源");
        }
        return Ok((vod, ep));
    }
    let vod_id_s = id
        .strip_prefix("czzy-vod-")
        .or_else(|| id.strip_prefix("czzy-season-"))
        .ok_or_else(|| anyhow!("bad item id"))?;
    let vod_id: i64 = vod_id_s.parse().map_err(|_| anyhow!("bad item id"))?;
    let vod = vod_detail_for_play(db, client, play_cache_min, vod_id, force).await?;
    let eps = crate::emby::episodes_with_air_numbers(db, matcher, cfg, rules, &vod).await;
    let ep = eps
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("没有播放源"))?;
    if ep.sources.is_empty() {
        bail!("没有播放源");
    }
    Ok((vod, ep))
}

// ---------------- 播放上报 ----------------

/// `PlaySessionId` →（条目 id，登记时间），上限 200 条、超 6 小时清。
pub struct PlaySessions {
    inner: Mutex<HashMap<String, (String, i64)>>,
}

impl PlaySessions {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(HashMap::new()),
        }
    }

    pub fn get(&self, sid: &str) -> Option<(String, i64)> {
        self.inner.lock().unwrap().get(sid).cloned()
    }

    pub fn insert(&self, sid: &str, item_id: String, now: i64) {
        let mut m = self.inner.lock().unwrap();
        if m.len() > 200 {
            m.retain(|_, (_, at)| now - *at <= 6 * 3600_000);
        }
        m.insert(sid.to_string(), (item_id, now));
    }
}

/// 播放上报：位置、看完（≥90% 运行时长）、次数、剧集镜像到系列。
/// `kind`：`start` / `progress` / `stop`。
pub fn record_play_report(
    db: &Db,
    store: &UserStore,
    sessions: &PlaySessions,
    uid: &str,
    body: &Value,
    kind: &str,
) {
    let now = now_ms();
    let sid = body["PlaySessionId"].as_str().unwrap_or("");
    let mut item_id = body["ItemId"].as_str().unwrap_or("").to_string();
    if item_id.is_empty() {
        if let Some((id, _)) = sessions.get(sid) {
            item_id = id;
        }
    }
    if kind == "start" && !sid.is_empty() && !item_id.is_empty() {
        sessions.insert(sid, item_id.clone(), now);
    }
    let pos = body["PositionTicks"]
        .as_i64()
        .or_else(|| body["PlayState"]["PositionTicks"].as_i64())
        .unwrap_or(0);
    let runtime = body["NowPlayingItem"]["RunTimeTicks"].as_i64().unwrap_or(0);
    let (vod_id, is_ep): (i64, bool) = if let Some(rest) = item_id.strip_prefix("czzy-ep-") {
        let mut parts = rest.split('-');
        let v = parts
            .next()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        (v, true)
    } else if let Some(rest) = item_id
        .strip_prefix("czzy-vod-")
        .or_else(|| item_id.strip_prefix("czzy-season-"))
    {
        (rest.parse::<i64>().unwrap_or(0), false)
    } else {
        return;
    };
    if vod_id <= 0 {
        return;
    }
    let done = runtime > 0 && pos * 10 >= runtime * 9;
    let iso = chrono::Utc::now().to_rfc3339();
    // 本条：stop 时看完则 Played、位置清 0、次数 +1；否则只写位置。
    let mut d = store.get(uid, &item_id);
    if kind == "stop" {
        if done {
            d["Played"] = Value::from(true);
            d["PlaybackPositionTicks"] = Value::from(0);
            let n = d["PlayCount"].as_i64().unwrap_or(0);
            d["PlayCount"] = Value::from(n + 1);
        } else {
            d["Played"] = Value::from(false);
            d["PlaybackPositionTicks"] = Value::from(pos);
        }
    } else if pos > 0 {
        d["PlaybackPositionTicks"] = Value::from(pos);
    }
    if runtime > 0 {
        d["RunTimeTicks"] = Value::from(runtime);
    }
    d["LastPlayedDate"] = Value::from(iso.clone());
    d["LastPlayedAt"] = Value::from(now);
    store.set(db, uid, &item_id, d);
    // 剧集同时镜像到系列：Played 恒 false，位置同步。
    if is_ep {
        let series_id = format!("czzy-vod-{}", vod_id);
        let mut s = store.get(uid, &series_id);
        s["Played"] = Value::from(false);
        s["PlaybackPositionTicks"] = Value::from(if done { 0 } else { pos });
        if runtime > 0 {
            s["RunTimeTicks"] = Value::from(runtime);
        }
        s["LastPlayedDate"] = Value::from(iso);
        s["LastPlayedAt"] = Value::from(now);
        store.set(db, uid, &series_id, s);
    }
    eprintln!(
        "[play] {} {} pos={} runtime={} done={}",
        uid, item_id, pos, runtime, done
    );
}
