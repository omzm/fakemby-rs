//! Emby 条目映射与列表接口：对标 Node 版 `09-playback.js`（条目映射部分）
//! 与 `12-items-api.js`。
//!
//! - 条目：`base_item` / `vod_item` / `season_item` / `episode_item` /
//!   `library_item`，与 Node 版同字段口径。
//! - 季聚合：同库同 TMDB 多季只出一条（代表季 = 季号最小的正片季，
//!   只有特别季时才用特别季；第 0 季保留，不折进第 1 季，1.0.20）。
//! - 综艺集号日期映射（1.0.12）：集标签里的播出日期按 TMDB 该季播出日期
//!   取唯一对应的集号，对不上保持顺序号；任何一步失败静默回落原列表。
//! - 继续观看 / 历史 / 下一集：从 userdata 算（09-playback.js）。

use crate::db::Db;
use crate::matcher::engine::{date_of_label, Matcher};
use crate::matcher::normalize::clean;
use crate::quality::probe::{media_sources, ProbeData, ProbeState};
use crate::source::{
    ep_count, episodes_of, is_movie, parent_type_of, Episode, RewriteRule, SourceClient,
    SourceConfig, Vod,
};
use crate::users::{md5_hex, UserStore};
use serde_json::{json, Value};
use std::collections::HashMap;

fn s(v: &Option<String>) -> String {
    clean(v.as_deref())
}

fn year_of(v: &Vod) -> i64 {
    v.year_num()
}

fn premiere_date(v: &Vod) -> Option<String> {
    let p = v.vod_pubdate.as_deref().unwrap_or("");
    if p.len() >= 10 && p.as_bytes()[4] == b'-' && p.as_bytes()[7] == b'-' {
        Some(format!("{}T00:00:00.0000000Z", &p[..10]))
    } else {
        None
    }
}

fn date_created(v: &Vod) -> String {
    if v.first_seen_at > 0 {
        return chrono::DateTime::from_timestamp_millis(v.first_seen_at)
            .map(|d| d.to_rfc3339_opts(chrono::SecondsFormat::Millis, true))
            .unwrap_or_else(|| "1970-01-01T00:00:00.000Z".to_string());
    }
    let t = v.vod_time.as_deref().unwrap_or("");
    if t.len() >= 19 {
        format!("{}T{}.0000000Z", &t[..10], &t[11..19])
    } else if t.len() >= 10 {
        format!("{}T00:00:00.0000000Z", &t[..10])
    } else {
        "1970-01-01T00:00:00.000Z".to_string()
    }
}

fn people_of(v: &Vod) -> Vec<Value> {
    let mut out = Vec::new();
    let actors: Vec<&str> = v
        .vod_actor
        .as_deref()
        .unwrap_or("")
        .split(|c| c == ',' || c == '，' || c == '/' || c == '、')
        .map(|x| x.trim())
        .filter(|x| !x.is_empty())
        .take(20)
        .collect();
    for a in actors {
        out.push(json!({
            "Name": a, "Type": "Actor",
            "Id": format!("czzy-person-{}", &md5_hex(a)[..12]),
        }));
    }
    let d = v.vod_director.as_deref().unwrap_or("").trim();
    if !d.is_empty() {
        out.push(json!({
            "Name": d, "Type": "Director",
            "Id": format!("czzy-person-{}", &md5_hex(d)[..12]),
        }));
    }
    out
}

fn image_tags(v: &Vod) -> Value {
    let mut tags = json!({});
    if let Some(pic) = v.vod_pic.as_deref().filter(|s| !s.is_empty()) {
        tags["Primary"] = Value::from(md5_hex(pic));
    }
    tags
}

pub fn base_item(v: &Vod, server_id: &str) -> Value {
    let mut item = json!({
        "Name": s(&v.vod_name),
        "OriginalTitle": s(&v.vod_sub),
        "Overview": if !s(&v.vod_content).is_empty() { s(&v.vod_content) } else { s(&v.vod_blurb) },
        "ServerId": server_id,
        "DateCreated": date_created(v),
        "ImageTags": image_tags(v),
        "BackdropImageTags": v.vod_pic_slide.as_deref().filter(|x| !x.is_empty()).map(|x| vec![md5_hex(x)]).unwrap_or_default(),
        "ProviderIds": {},
        "IsFolder": false,
        "LocationType": "FileSystem",
    });
    let genres: Vec<&str> = v
        .vod_class
        .as_deref()
        .unwrap_or("")
        .split(|c| c == ',' || c == '，' || c == '/')
        .map(|x| x.trim())
        .filter(|x| !x.is_empty())
        .collect();
    if !genres.is_empty() {
        item["Genres"] = json!(genres);
    }
    let people = people_of(v);
    if !people.is_empty() {
        item["People"] = json!(people);
    }
    let y = year_of(v);
    if y > 0 {
        item["ProductionYear"] = json!(y);
    }
    if let Some(pd) = premiere_date(v) {
        item["PremiereDate"] = json!(pd);
    }
    let score = v.vod_score.unwrap_or(0.0);
    if score > 0.0 {
        item["CommunityRating"] = json!(score);
    }
    let area = v.vod_area.as_deref().unwrap_or("").trim();
    if !area.is_empty() {
        item["Studios"] = json!([{ "Name": area }]);
    }
    if let Some(d) = v.vod_douban_id.filter(|d| *d > 0) {
        item["ProviderIds"] = json!({ "Douban": d.to_string() });
    }
    item
}

fn tmdb_match_of(db: &Db, vod_id: i64) -> Option<(i64, String, Option<i64>)> {
    db.lock()
        .query_row(
            "SELECT tmdb_id, media_type, season FROM tmdb_matches WHERE vod_id=?1",
            [vod_id],
            |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                ))
            },
        )
        .ok()
}

/// 该条目的季号：匹配到的季号优先（含 0 季）；没有匹配时从标题解析；
/// 都没有回落到 1（季号缺失才回落，匹配到的 0 季保留）。
pub fn vod_season(db: &Db, v: &Vod) -> i64 {
    if let Some((_, _, Some(s))) = tmdb_match_of(db, v.vod_id.unwrap_or(0)) {
        return s;
    }
    let t = crate::matcher::season::season_of(v.vod_name.as_deref()) as i64;
    if t > 0 {
        t
    } else {
        1
    }
}

pub fn vod_item(
    db: &Db,
    store: &UserStore,
    cfg: &SourceConfig,
    server_id: &str,
    v: &Vod,
    uid: &str,
) -> Value {
    let mut item = base_item(v, server_id);
    let id = format!("czzy-vod-{}", v.vod_id.unwrap_or(0));
    // Node 版 `{...baseItem(vod), Id: id, ...}`：Id 是 Emby 客户端（Rex）点开
    // 详情/季/集/起播的唯一凭据，漏了它列表里的条目就点不开。
    item["Id"] = json!(id);
    let movie = is_movie(v, cfg);
    item["Type"] = Value::from(if movie { "Movie" } else { "Series" });
    item["MediaType"] = Value::from("Video");
    item["IsFolder"] = Value::from(!movie);
    item["ParentId"] = Value::from(format!("czzy-lib-{}", parent_type_of(v, cfg)));
    if !movie {
        let n = ep_count(v, &cfg.rewrite_rules).unwrap_or(0) as i64;
        item["ChildCount"] = json!(n);
        item["RecursiveItemCount"] = json!(n);
        item["Status"] = Value::from(if v.vod_isend.unwrap_or(0) == 1 {
            "Ended"
        } else {
            "Continuing"
        });
    }
    item["UserData"] = store.ud(&id, uid);
    if let Some(rt) = store.stored_runtime(uid, &id) {
        item["RunTimeTicks"] = json!(rt);
    }
    if let Some((tmdb_id, _, _)) = tmdb_match_of(db, v.vod_id.unwrap_or(0)) {
        item["ProviderIds"]["Tmdb"] = json!(tmdb_id.to_string());
    }
    item
}

pub fn season_item(
    db: &Db,
    store: &UserStore,
    cfg: &SourceConfig,
    server_id: &str,
    series_id: &str,
    series_name: &str,
    v: &Vod,
    season: i64,
    uid: &str,
) -> Value {
    let id = format!("czzy-season-{}", v.vod_id.unwrap_or(0));
    let n = ep_count(v, &cfg.rewrite_rules).unwrap_or(0);
    let mut item = base_item(v, server_id);
    item["Id"] = json!(id);
    item["Name"] = json!(format!("第 {} 季", season));
    item["Type"] = Value::from("Season");
    item["MediaType"] = Value::from("Video");
    item["IsFolder"] = Value::from(true);
    item["IndexNumber"] = json!(season);
    item["ParentId"] = json!(series_id);
    item["SeriesId"] = json!(series_id);
    item["SeriesName"] = json!(series_name);
    item["ChildCount"] = json!(n);
    item["RecursiveItemCount"] = json!(n);
    item["UserData"] = store.ud(&id, uid);
    if let Some((tmdb_id, _, _)) = tmdb_match_of(db, v.vod_id.unwrap_or(0)) {
        item["ProviderIds"]["Tmdb"] = json!(tmdb_id.to_string());
    }
    item
}

pub fn episode_item(
    db: &Db,
    store: &UserStore,
    probe_state: &ProbeState,
    server_id: &str,
    v: &Vod,
    ep: &Episode,
    series_id: &str,
    series_name: &str,
    season_id: &str,
    season: i64,
    uid: &str,
    probes: &[Option<ProbeData>],
) -> Value {
    let id = format!("czzy-ep-{}-{}", v.vod_id.unwrap_or(0), ep.index);
    let sources = media_sources(probe_state, &id, ep, probes);
    let first = sources.first().cloned().unwrap_or(Value::Null);
    let mut item = base_item(v, server_id);
    item["Id"] = json!(id);
    item["Name"] = json!(ep.label);
    item["Type"] = Value::from("Episode");
    item["MediaType"] = Value::from("Video");
    item["IndexNumber"] = json!(ep.number);
    item["ParentIndexNumber"] = json!(season);
    item["ParentId"] = json!(season_id);
    item["SeasonId"] = json!(season_id);
    item["SeasonName"] = json!(format!("第 {} 季", season));
    item["SeriesId"] = json!(series_id);
    item["SeriesName"] = json!(series_name);
    item["SeriesPrimaryImageTag"] = image_tags(v)["Primary"].clone();
    item["Container"] = Value::from("m3u8");
    item["UserData"] = store.ud(&id, uid);
    item["MediaSources"] = json!(sources);
    if let Some(path) = first["Path"].as_str() {
        item["Path"] = json!(path);
    }
    if let Some(ms) = first["MediaStreams"].as_array() {
        item["MediaStreams"] = json!(ms);
    }
    if let Some(rt) = first["RunTimeTicks"].as_i64().filter(|n| *n > 0) {
        item["RunTimeTicks"] = json!(rt);
    } else if let Some(rt) = store.stored_runtime(uid, &id) {
        item["RunTimeTicks"] = json!(rt);
    }
    if let Some((tmdb_id, _, _)) = tmdb_match_of(db, v.vod_id.unwrap_or(0)) {
        item["ProviderIds"] = json!({ "Tmdb": tmdb_id.to_string() });
    }
    item
}

pub fn library_item(
    db: &Db,
    store: &UserStore,
    server_id: &str,
    lib_type: i32,
    name: &str,
    collection: &str,
    uid: &str,
) -> Value {
    let (pic, slide) = crate::users::library_cover(db, store, lib_type);
    let mut item = json!({
        "Id": format!("czzy-lib-{}", lib_type),
        "Name": name,
        "ServerId": server_id,
        "Type": "CollectionFolder",
        "CollectionType": collection,
        "ChildCount": crate::sync::lib_count(db, lib_type),
        "IsFolder": true,
        "LocationType": "FileSystem",
        "ImageTags": {},
        "BackdropImageTags": [],
        "UserData": store.ud(&format!("czzy-lib-{}", lib_type), uid),
    });
    if let Some(p) = pic {
        item["ImageTags"] = json!({ "Primary": md5_hex(&p) });
    }
    if let Some(s) = slide {
        item["BackdropImageTags"] = json!([md5_hex(&s)]);
    }
    item
}

pub fn query_result(items: Vec<Value>, total: i64, start: i64) -> Value {
    json!({ "Items": items, "TotalRecordCount": total, "StartIndex": start })
}

// ---------------- 季聚合 ----------------

/// 去末尾 `第X季`（X 含中文数字）：系列名用。
pub fn strip_season_suffix(name: &str) -> String {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r"第[一二三四五六七八九十百千零0-9\s]+季\s*$").unwrap()
    });
    let stripped = RE.replace(name, "").trim().to_string();
    if stripped.is_empty() {
        name.to_string()
    } else {
        stripped
    }
}

/// 同系列兄弟季：同 TMDB + 同父库；季号缺失才回落到 1，0 季保留；
/// 同季多条取集数最多的那条；按季号升序。
pub fn sibling_season_vods(db: &Db, cfg: &SourceConfig, v: &Vod) -> Vec<Vod> {
    let vod_id = v.vod_id.unwrap_or(0);
    let Some((tmdb_id, media_type, _)) = tmdb_match_of(db, vod_id) else {
        return vec![v.clone()];
    };
    if media_type != "tv" {
        return vec![v.clone()];
    }
    let parent = parent_type_of(v, cfg);
    let rows: Vec<(i64, String, i64)> = {
        let conn = db.lock();
        let mut stmt = match conn.prepare(
            "SELECT i.vod_id, i.json, i.first_seen_at \
             FROM items i JOIN tmdb_matches m ON m.vod_id=i.vod_id \
             WHERE m.tmdb_id=?1 AND m.media_type='tv' AND i.type_id_1=?2",
        ) {
            Ok(s) => s,
            Err(_) => return vec![v.clone()],
        };
        match stmt
            .query_map(rusqlite::params![tmdb_id, parent], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, i64>(2)?,
                ))
            })
            .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        {
            Ok(rows) => rows,
            Err(_) => return vec![v.clone()],
        }
    };
    // 同季多条：取集数最多的那条
    let mut by_season: HashMap<i64, (Vod, i64)> = HashMap::new();
    for (id, json, first_seen) in rows {
        let mut vod = crate::users::row_to_vod(&json, first_seen);
        vod.vod_id = Some(id);
        let season = vod_season(db, &vod);
        let n = episodes_of(&vod, &cfg.rewrite_rules).len() as i64;
        match by_season.get(&season) {
            Some((_, old_n)) if *old_n >= n => {}
            _ => {
                by_season.insert(season, (vod, n));
            }
        }
    }
    let mut seasons: Vec<(i64, Vod)> = by_season
        .into_iter()
        .map(|(season, (vod, _))| (season, vod))
        .collect();
    seasons.sort_by_key(|(s, _)| *s);
    if seasons.is_empty() {
        return vec![v.clone()];
    }
    seasons.into_iter().map(|(_, vod)| vod).collect()
}

/// 系列代表季：季号最小的正片季；只有特别季时才用特别季。
pub fn series_rep_vod(db: &Db, vods: &[Vod]) -> Vod {
    let mut best: Option<&Vod> = None;
    for v in vods {
        let season = vod_season(db, v);
        if season > 0 {
            match best {
                Some(b) if vod_season(db, b) <= season => {}
                _ => best = Some(v),
            }
        }
    }
    best.cloned()
        .unwrap_or_else(|| vods.first().cloned().unwrap())
}

/// 系列信息：id 用代表季的 vod_id；多季合并时名字去季后缀，否则用代表季原名。
pub fn series_info_for_vod(db: &Db, cfg: &SourceConfig, v: &Vod) -> (String, String, Vod) {
    let siblings = sibling_season_vods(db, cfg, v);
    let rep = series_rep_vod(db, &siblings);
    let merged = siblings.len() > 1;
    let name = s(&rep.vod_name);
    let name = if merged {
        strip_season_suffix(&name)
    } else {
        name
    };
    (format!("czzy-vod-{}", rep.vod_id.unwrap_or(0)), name, rep)
}

/// 多季合并后的系列元数据：只有 >1 季时才改名/季数/总集数。
pub fn apply_merged_series_meta(item: &mut Value, siblings: &[Vod], cfg: &SourceConfig) {
    if siblings.len() <= 1 {
        return;
    }
    if let Some(name) = item["Name"].as_str().map(|s| s.to_string()) {
        item["Name"] = json!(strip_season_suffix(&name));
    }
    item["ChildCount"] = json!(siblings.len());
    let total: usize = siblings
        .iter()
        .map(|v| ep_count(v, &cfg.rewrite_rules).unwrap_or(0))
        .sum();
    if total > 0 {
        item["RecursiveItemCount"] = json!(total);
    } else {
        item["RecursiveItemCount"] = Value::Null;
    }
}

/// 列表/搜索里同库同 TMDB 多季只出一条（queryLocal 已在分页前分组，这里补齐
/// 系列名/季数/总集数；非本地列表仍按当前条目去重，且保留查询命中的那个条目，
/// 避免年份/库筛选被第一季覆盖）。
pub fn merged_vod_items(
    db: &Db,
    store: &UserStore,
    cfg: &SourceConfig,
    server_id: &str,
    list: Vec<Vod>,
    uid: &str,
    canonical: bool,
) -> Vec<Value> {
    let mut seen: HashMap<String, ()> = HashMap::new();
    let mut out = Vec::new();
    for vod in list {
        let siblings = match tmdb_match_of(db, vod.vod_id.unwrap_or(0)) {
            Some((_, mt, _)) if mt == "tv" => sibling_season_vods(db, cfg, &vod),
            _ => vec![vod.clone()],
        };
        let multi = siblings.len() > 1;
        if multi {
            let key = match tmdb_match_of(db, vod.vod_id.unwrap_or(0)) {
                Some((tmdb_id, _, _)) => format!("{}:{}", parent_type_of(&vod, cfg), tmdb_id),
                None => continue,
            };
            if seen.contains_key(&key) {
                continue;
            }
            seen.insert(key, ());
        }
        let rep = if canonical {
            series_rep_vod(db, &siblings)
        } else {
            vod.clone()
        };
        let mut item = vod_item(db, store, cfg, server_id, &rep, uid);
        apply_merged_series_meta(&mut item, &siblings, cfg);
        out.push(item);
    }
    out
}

/// `tmdb.N` 的 ProviderId → 条目（TV 聚合去重，types 过滤）。
pub fn items_by_provider_ids(
    db: &Db,
    store: &UserStore,
    cfg: &SourceConfig,
    server_id: &str,
    ids: &[String],
    types: &[String],
    uid: &str,
) -> Vec<Value> {
    let mut tmdb_ids: Vec<i64> = Vec::new();
    for id in ids {
        if let Some(n) = id.strip_prefix("tmdb.") {
            if let Ok(n) = n.parse::<i64>() {
                tmdb_ids.push(n);
            }
        }
    }
    if tmdb_ids.is_empty() {
        return Vec::new();
    }
    let ph = tmdb_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let rows: Vec<Vod> = {
        let conn = db.lock();
        let mut stmt = match conn.prepare(&format!(
            "SELECT i.json, i.first_seen_at FROM items i JOIN tmdb_matches m ON m.vod_id=i.vod_id \
             WHERE m.tmdb_id IN ({})",
            ph
        )) {
            Ok(s) => s,
            Err(_) => return Vec::new(),
        };
        let params: Vec<crate::query::SqlParam> = tmdb_ids
            .iter()
            .map(|n| crate::query::SqlParam::I64(*n))
            .collect();
        let refs = crate::query::sql_refs(&params);
        match stmt
            .query_map(&refs[..], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        {
            Ok(rows) => rows
                .into_iter()
                .map(|(j, f)| crate::users::row_to_vod(&j, f))
                .collect(),
            Err(_) => Vec::new(),
        }
    };
    let mut items = merged_vod_items(db, store, cfg, server_id, rows, uid, false);
    if !types.is_empty() {
        items.retain(|it| types.iter().any(|t| it["Type"].as_str().unwrap_or("") == t));
    }
    items
}

// ---------------- 综艺集号日期映射（1.0.12） ----------------

/// 综艺集列表：集标签里的播出日期按 TMDB 该季播出日期取唯一对应的集号，
/// 对不上保持顺序号；任何一步失败静默回落原列表（集 Id 仍按播放列表顺序编，
/// 只改 Rex 看到的集号）。
pub async fn episodes_with_air_numbers(
    db: &Db,
    matcher: &mut Matcher,
    cfg: &SourceConfig,
    rules: &[RewriteRule],
    vod: &Vod,
) -> Vec<Episode> {
    let eps = episodes_of(vod, rules);
    if eps.is_empty() {
        return eps;
    }
    // 只对综艺（父库 3）做日期映射
    let parent = parent_type_of(vod, cfg);
    if parent != 3 {
        return eps;
    }
    let Some((tmdb_id, _, season)) = tmdb_match_of(db, vod.vod_id.unwrap_or(0)) else {
        return eps;
    };
    let season = if let Some(s) = season.filter(|s| *s > 0) {
        s as u32
    } else {
        crate::matcher::season::season_of(vod.vod_name.as_deref())
    };
    let mut out = eps.clone();
    for ep in &mut out {
        let Some(date) = date_of_label(&ep.label) else {
            continue;
        };
        if let Ok(Some(n)) = matcher.episode_by_air_date(tmdb_id, season, &date).await {
            if n > 0 {
                ep.number = n;
            }
        }
    }
    out
}

/// `resolveWindow`：按 id 列表取条目（4 并发、50 一批），返回分页后的条目
/// 与总数（总数是 id 列表长度，不是分页后的长度）。
pub async fn resolve_window_ids(
    db: &Db,
    client: &SourceClient,
    cfg: &SourceConfig,
    store: &UserStore,
    matcher: &mut Matcher,
    probe_state: &ProbeState,
    server_id: &str,
    ids: &[String],
    start: i64,
    limit: i64,
    uid: &str,
    detail_cache_min: u64,
) -> (Vec<Value>, i64) {
    let total = ids.len() as i64;
    let start = start.max(0) as usize;
    let want = (start as i64 + limit.max(1)) as usize;
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < ids.len() && out.len() < want {
        let chunk = &ids[i..(i + 50).min(ids.len())];
        i += chunk.len();
        // item_by_id 要 &mut Matcher，不能把借用逃进多个 future；串行取。
        for id in chunk {
            if let Some(v) = item_by_id(
                db,
                client,
                cfg,
                store,
                matcher,
                probe_state,
                server_id,
                id,
                uid,
                detail_cache_min,
            )
            .await
            {
                out.push(v);
            }
        }
    }
    let page: Vec<Value> = out
        .into_iter()
        .skip(start)
        .take(limit.max(1) as usize)
        .collect();
    (page, total)
}

/// 继续观看：未看完且有位置的——电影直接列、剧集按 vod 取最新一集、系列级
/// 位置只在没有剧集级时保留；合并后按时间倒序。
pub async fn resume_entries(
    db: &Db,
    client: &SourceClient,
    cfg: &SourceConfig,
    store: &UserStore,
    matcher: &mut Matcher,
    probe_state: &ProbeState,
    server_id: &str,
    uid: &str,
    start: i64,
    limit: i64,
) -> (Vec<Value>, i64) {
    let prefix = format!("{}|", uid);
    let map = store.map_snapshot();
    let mut episodes: HashMap<i64, (String, i64)> = HashMap::new(); // vod_id -> (ep_id, at)
    let mut series: Vec<(String, i64, i64)> = Vec::new(); // (id, at, vod_id)
    let mut movies: Vec<(String, i64)> = Vec::new();
    for (key, d) in map.iter() {
        if !key.starts_with(&prefix) || d["Played"].as_bool().unwrap_or(false) {
            continue;
        }
        if d["PlaybackPositionTicks"].as_i64().unwrap_or(0) <= 0 {
            continue;
        }
        let id = &key[prefix.len()..];
        let at = d["LastPlayedAt"].as_i64().unwrap_or(0);
        if let Some(rest) = id.strip_prefix("czzy-ep-") {
            let v = rest
                .split('-')
                .next()
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            if v > 0 {
                match episodes.get(&v) {
                    Some((_, old_at)) if *old_at >= at => {}
                    _ => {
                        episodes.insert(v, (id.to_string(), at));
                    }
                }
            }
            continue;
        }
        if let Some(rest) = id.strip_prefix("czzy-vod-") {
            let v = rest.parse::<i64>().unwrap_or(0);
            if v > 0 {
                if let Some(vod) = crate::users::local_vod(db, v) {
                    if is_movie(&vod, cfg) {
                        movies.push((id.to_string(), at));
                    } else {
                        series.push((id.to_string(), at, v));
                    }
                }
            }
        }
    }
    let mut merged: Vec<(String, i64)> = movies;
    for (v, (id, at)) in &episodes {
        merged.push((id.clone(), *at));
        let _ = v;
    }
    let series_only: Vec<(String, i64)> = series
        .into_iter()
        .filter(|(_, _, v)| !episodes.contains_key(v))
        .map(|(id, at, _)| (id, at))
        .collect();
    merged.extend(series_only);
    merged.sort_by(|a, b| b.1.cmp(&a.1));
    let ids: Vec<String> = merged.into_iter().map(|(id, _)| id).collect();
    resolve_window_ids(
        db,
        client,
        cfg,
        store,
        matcher,
        probe_state,
        server_id,
        &ids,
        start,
        limit,
        uid,
        60,
    )
    .await
}

/// 历史：已看的电影与单集，按时间倒序。
pub async fn history_items(
    db: &Db,
    client: &SourceClient,
    cfg: &SourceConfig,
    store: &UserStore,
    matcher: &mut Matcher,
    probe_state: &ProbeState,
    server_id: &str,
    uid: &str,
    want_episodes: bool,
    want_movies: bool,
    start: i64,
    limit: i64,
) -> (Vec<Value>, i64) {
    let prefix = format!("{}|", uid);
    let map = store.map_snapshot();
    let mut picked: Vec<(String, i64)> = Vec::new();
    for (key, d) in map.iter() {
        if !key.starts_with(&prefix) || !d["Played"].as_bool().unwrap_or(false) {
            continue;
        }
        let id = &key[prefix.len()..];
        let at = d["LastPlayedAt"].as_i64().unwrap_or(0);
        if want_episodes && id.starts_with("czzy-ep-") {
            picked.push((id.to_string(), at));
        } else if want_movies {
            if let Some(rest) = id.strip_prefix("czzy-vod-") {
                let v = rest.parse::<i64>().unwrap_or(0);
                if v > 0 {
                    if let Some(vod) = crate::users::local_vod(db, v) {
                        if is_movie(&vod, cfg) {
                            picked.push((id.to_string(), at));
                        }
                    }
                }
            }
        }
    }
    picked.sort_by(|a, b| b.1.cmp(&a.1));
    let ids: Vec<String> = picked.into_iter().map(|(id, _)| id).collect();
    resolve_window_ids(
        db,
        client,
        cfg,
        store,
        matcher,
        probe_state,
        server_id,
        &ids,
        start,
        limit,
        uid,
        60,
    )
    .await
}

/// 下一集：按 vod 分组，playedIndex / resumeIndex 取最大，下一集 =
/// `eps[max(playedIndex+1, resumeIndex)]`；按最近播放时间倒序，4 并发。
pub async fn next_up_items(
    db: &Db,
    client: &SourceClient,
    cfg: &SourceConfig,
    store: &UserStore,
    matcher: &mut Matcher,
    probe_state: &ProbeState,
    server_id: &str,
    uid: &str,
    limit: i64,
) -> Vec<Value> {
    let prefix = format!("{}|", uid);
    let map = store.map_snapshot();
    let mut by_vod: HashMap<i64, (i64, i64, i64)> = HashMap::new(); // vod -> (played, resume, at)
    for (key, d) in map.iter() {
        if !key.starts_with(&prefix) {
            continue;
        }
        let id = &key[prefix.len()..];
        let Some(rest) = id.strip_prefix("czzy-ep-") else {
            continue;
        };
        let mut parts = rest.split('-');
        let v = parts
            .next()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        let idx = parts
            .next()
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0);
        if v <= 0 {
            continue;
        }
        if d["PlaybackPositionTicks"].as_i64().unwrap_or(0) <= 0
            && !d["Played"].as_bool().unwrap_or(false)
        {
            continue;
        }
        let at = d["LastPlayedAt"].as_i64().unwrap_or(0);
        let e = by_vod.entry(v).or_insert((-1, -1, 0));
        if d["Played"].as_bool().unwrap_or(false) {
            e.0 = e.0.max(idx);
        } else if d["PlaybackPositionTicks"].as_i64().unwrap_or(0) > 0 {
            e.1 = e.1.max(idx);
        }
        e.2 = e.2.max(at);
    }
    let mut queue: Vec<(i64, (i64, i64, i64))> = by_vod.into_iter().collect();
    queue.sort_by(|a, b| b.1 .2.cmp(&a.1 .2));
    let mut out = Vec::new();
    for chunk in queue.chunks(4) {
        if out.len() as i64 >= limit {
            break;
        }
        // 详情先并发拉（不碰 matcher），再按顺序做集号映射。
        let futs: Vec<_> = chunk
            .iter()
            .map(|(vod_id, (played, resume, _))| {
                let next = (*played + 1).max(*resume) as usize;
                let vod_id = *vod_id;
                async move {
                    let detail = crate::playback::vod_detail_by_id(db, client, vod_id, false, 60)
                        .await
                        .ok()?;
                    Some((detail, next))
                }
            })
            .collect();
        let results = futures::future::join_all(futs).await;
        for r in results {
            if let Some((detail, next)) = r {
                let eps =
                    episodes_with_air_numbers(db, matcher, cfg, &cfg.rewrite_rules, &detail).await;
                if let Some(ep) = eps.get(next) {
                    let (series_id, series_name, _) = series_info_for_vod(db, cfg, &detail);
                    let season = vod_season(db, &detail);
                    let season_id = format!("czzy-season-{}", detail.vod_id.unwrap_or(0));
                    out.push(episode_item(
                        db,
                        store,
                        probe_state,
                        server_id,
                        &detail,
                        ep,
                        &series_id,
                        &series_name,
                        &season_id,
                        season,
                        uid,
                        &[],
                    ));
                    if out.len() as i64 >= limit {
                        return out;
                    }
                }
            }
        }
    }
    out
}

/// 单条目详情（`/Users/<id>/Items/<id>` 与 `/Items/<id>`）。
/// 电影额外取详情带 MediaSources（Rex 看详情的 MediaSources 判断有没有资源）；
/// 剧集条目套用多季合并元数据（季数/总集数）。
pub async fn item_by_id(
    db: &Db,
    client: &SourceClient,
    cfg: &SourceConfig,
    store: &UserStore,
    matcher: &mut Matcher,
    probe_state: &ProbeState,
    server_id: &str,
    id: &str,
    uid: &str,
    detail_cache_min: u64,
) -> Option<Value> {
    if let Some(rest) = id.strip_prefix("czzy-lib-") {
        let t: i32 = rest.parse().ok()?;
        let (name, collection) = cfg
            .libraries
            .iter()
            .find(|l| l.type_id == t)
            .map(|l| (l.name.clone(), l.collection))?;
        return Some(library_item(
            db,
            store,
            server_id,
            t,
            &name,
            match collection {
                crate::source::Collection::Movies => "movies",
                crate::source::Collection::Tvshows => "tvshows",
            },
            uid,
        ));
    }
    if let Some(rest) = id.strip_prefix("czzy-season-") {
        let vod_id: i64 = rest.parse().ok()?;
        let vod = crate::users::local_vod(db, vod_id)?;
        let (series_id, series_name, _) = series_info_for_vod(db, cfg, &vod);
        let season = vod_season(db, &vod);
        return Some(season_item(
            db,
            store,
            cfg,
            server_id,
            &series_id,
            &series_name,
            &vod,
            season,
            uid,
        ));
    }
    if let Some(rest) = id.strip_prefix("czzy-ep-") {
        let mut parts = rest.split('-');
        let vod_id: i64 = parts.next()?.parse().ok()?;
        let idx: usize = parts.next()?.parse().ok()?;
        let detail = crate::playback::vod_detail_by_id(db, client, vod_id, false, detail_cache_min)
            .await
            .ok()?;
        let eps = episodes_with_air_numbers(db, matcher, cfg, &cfg.rewrite_rules, &detail).await;
        let ep = eps.get(idx)?;
        let (series_id, series_name, _) = series_info_for_vod(db, cfg, &detail);
        let season = vod_season(db, &detail);
        let season_id = format!("czzy-season-{}", detail.vod_id.unwrap_or(0));
        return Some(episode_item(
            db,
            store,
            probe_state,
            server_id,
            &detail,
            ep,
            &series_id,
            &series_name,
            &season_id,
            season,
            uid,
            &[],
        ));
    }
    if let Some(rest) = id.strip_prefix("czzy-vod-") {
        let vod_id: i64 = rest.parse().ok()?;
        let vod = crate::users::local_vod(db, vod_id)?;
        let movie = is_movie(&vod, cfg);
        let siblings = if movie {
            vec![]
        } else {
            sibling_season_vods(db, cfg, &vod)
        };
        let mut item = vod_item(db, store, cfg, server_id, &vod, uid);
        apply_merged_series_meta(&mut item, &siblings, cfg);
        if movie {
            if let Ok(detail) =
                crate::playback::vod_detail_by_id(db, client, vod_id, false, detail_cache_min).await
            {
                let eps =
                    episodes_with_air_numbers(db, matcher, cfg, &cfg.rewrite_rules, &detail).await;
                if let Some(ep) = eps.first() {
                    let sources = media_sources(probe_state, id, ep, &[]);
                    item["Container"] = Value::from("m3u8");
                    if let Some(first) = sources.first() {
                        item["Path"] = first["Path"].clone();
                        item["MediaStreams"] = first["MediaStreams"].clone();
                        if item["RunTimeTicks"].as_i64().unwrap_or(0) <= 0 {
                            if let Some(rt) = first["RunTimeTicks"].as_i64().filter(|n| *n > 0) {
                                item["RunTimeTicks"] = json!(rt);
                            }
                        }
                    }
                    item["MediaSources"] = json!(sources);
                }
            }
        }
        return Some(item);
    }
    None
}

#[derive(Default)]
pub struct ItemsQuery {
    pub parent_id: Option<String>,
    pub search: Option<String>,
    pub lib_type: Option<i32>,
    pub genre_type: Option<i32>,
    pub year: Option<String>,
    pub types: Vec<String>,
    pub filters: Vec<String>,
    pub sort_by: String,
    pub sort_order: String,
    pub start: i64,
    pub limit: i64,
    pub recursive: bool,
    pub provider_ids: Vec<String>,
    pub include_types: Vec<String>,
    pub ids: Vec<String>,
}

/// `/Users/<id>/Items` 与 `/Items` 的分发（12-items-api.js）。
pub async fn handle_items(
    db: &Db,
    client: &SourceClient,
    cfg: &SourceConfig,
    store: &UserStore,
    matcher: &mut Matcher,
    probe_state: &ProbeState,
    server_id: &str,
    detail_cache_min: u64,
    q: &ItemsQuery,
    uid: &str,
) -> Value {
    let start = q.start.max(0);
    let limit = q.limit.clamp(1, 500);
    // Ids 优先：按 id 取条目
    if !q.ids.is_empty() {
        let ids: Vec<String> = q
            .ids
            .iter()
            .skip(start as usize)
            .take(100)
            .cloned()
            .collect();
        let mut items = Vec::new();
        for id in &ids {
            if let Some(v) = item_by_id(
                db,
                client,
                cfg,
                store,
                matcher,
                probe_state,
                server_id,
                id,
                uid,
                detail_cache_min,
            )
            .await
            {
                items.push(v);
            }
        }
        let total = items.len() as i64;
        return query_result(items, total, start);
    }
    // ParentId 是季或 vod+Episode 类型 → 该 vod 的全部集
    if let Some(pid) = &q.parent_id {
        let is_ep_list = q
            .include_types
            .iter()
            .any(|t| t.eq_ignore_ascii_case("Episode"));
        if pid.starts_with("czzy-season-") || (pid.starts_with("czzy-vod-") && is_ep_list) {
            let vod_id: i64 = pid
                .rsplit('-')
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if vod_id > 0 {
                if let Ok(detail) =
                    crate::playback::vod_detail_by_id(db, client, vod_id, false, detail_cache_min)
                        .await
                {
                    let eps =
                        episodes_with_air_numbers(db, matcher, cfg, &cfg.rewrite_rules, &detail)
                            .await;
                    let (series_id, series_name, _) = series_info_for_vod(db, cfg, &detail);
                    let season = vod_season(db, &detail);
                    let season_id = format!("czzy-season-{}", detail.vod_id.unwrap_or(0));
                    let total = eps.len() as i64;
                    let items: Vec<Value> = eps
                        .iter()
                        .skip(start as usize)
                        .take(limit as usize)
                        .map(|ep| {
                            episode_item(
                                db,
                                store,
                                probe_state,
                                server_id,
                                &detail,
                                ep,
                                &series_id,
                                &series_name,
                                &season_id,
                                season,
                                uid,
                                &[],
                            )
                        })
                        .collect();
                    return query_result(items, total, start);
                }
            }
            return query_result(vec![], 0, start);
        }
        // ParentId 是 vod → 该系列全部季
        if pid.starts_with("czzy-vod-") {
            let vod_id: i64 = pid
                .rsplit('-')
                .next()
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            if vod_id > 0 {
                if let Some(vod) = crate::users::local_vod(db, vod_id) {
                    if is_movie(&vod, cfg) {
                        return query_result(vec![], 0, start);
                    }
                    let siblings = sibling_season_vods(db, cfg, &vod);
                    let (series_id, series_name, _) = series_info_for_vod(db, cfg, &vod);
                    let total = siblings.len() as i64;
                    let items: Vec<Value> = siblings
                        .iter()
                        .skip(start as usize)
                        .take(limit as usize)
                        .map(|sv| {
                            season_item(
                                db,
                                store,
                                cfg,
                                server_id,
                                &series_id,
                                &series_name,
                                sv,
                                vod_season(db, sv),
                                uid,
                            )
                        })
                        .collect();
                    return query_result(items, total, start);
                }
            }
            return query_result(vec![], 0, start);
        }
    }
    // AnyProviderIdEquals（tmdb.N）
    if !q.provider_ids.is_empty() {
        let items =
            items_by_provider_ids(db, store, cfg, server_id, &q.provider_ids, &q.types, uid);
        let total = items.len() as i64;
        let page: Vec<Value> = items
            .into_iter()
            .skip(start as usize)
            .take(limit as usize)
            .collect();
        return query_result(page, total, start);
    }
    // 无 search/genre/lib 且要 CollectionFolder，或 Recursive=false 且无 ParentId → 全部库
    let no_scope = q.search.is_none() && q.lib_type.is_none() && q.genre_type.is_none();
    let wants_folders = q
        .include_types
        .iter()
        .any(|t| t.eq_ignore_ascii_case("CollectionFolder"));
    if (no_scope && wants_folders) || (no_scope && !q.recursive && q.parent_id.is_none()) {
        let items: Vec<Value> = cfg
            .libraries
            .iter()
            .map(|l| {
                library_item(
                    db,
                    store,
                    server_id,
                    l.type_id,
                    &l.name,
                    match l.collection {
                        crate::source::Collection::Movies => "movies",
                        crate::source::Collection::Tvshows => "tvshows",
                    },
                    uid,
                )
            })
            .collect();
        let total = items.len() as i64;
        return query_result(items, total, start);
    }
    // Filters 含 IsPlayed 且无 search/ParentId 且类型含 Episode/Movie → 历史
    if q.filters.iter().any(|f| f == "IsPlayed")
        && q.search.is_none()
        && q.parent_id.is_none()
        && q.types.iter().any(|t| t == "Episode" || t == "Movie")
    {
        let (items, total) = history_items(
            db,
            client,
            cfg,
            store,
            matcher,
            probe_state,
            server_id,
            uid,
            q.types.iter().any(|t| t == "Episode"),
            q.types.iter().any(|t| t == "Movie"),
            start,
            limit,
        )
        .await;
        return query_result(items, total, start);
    }
    // 本地库已可服务 → queryLocal + 合并；否则直播源站
    let ready = crate::query::local_ready_for(db, cfg, q.lib_type, q.genre_type);
    if ready {
        let params = crate::query::QueryParams {
            lib_type: q.lib_type,
            genre_type: q.genre_type,
            search: q.search.clone().unwrap_or_default(),
            year: q.year.clone().unwrap_or_default(),
            types: q.types.clone(),
            filters: q.filters.clone(),
            uid: uid.to_string(),
            start,
            limit,
            sort_by: q.sort_by.clone(),
            sort_order: q.sort_order.clone(),
        };
        let cache = crate::query::CountCache::default();
        let (list, total) = crate::query::query_local(db, store, cfg, &cache, &params);
        let items = merged_vod_items(db, store, cfg, server_id, list, uid, false);
        return query_result(items, total, start);
    }
    let mut fields: Vec<(String, String)> = vec![("ac".to_string(), "videolist".to_string())];
    if let Some(wd) = &q.search {
        fields.push(("wd".to_string(), wd.clone()));
    } else if let Some(g) = q.genre_type {
        fields.push(("t".to_string(), g.to_string()));
    } else if let Some(t) = q.lib_type {
        fields.push(("t".to_string(), t.to_string()));
    }
    if let Some(y) = &q.year {
        fields.push(("y".to_string(), y.clone()));
    }
    let list_cache_min = if detail_cache_min > 0 {
        detail_cache_min.max(1440)
    } else {
        0
    };
    let list = crate::playback::window_of(db, client, fields, list_cache_min)
        .await
        .unwrap_or_default();
    let mut items = merged_vod_items(db, store, cfg, server_id, list, uid, false);
    if !q.types.is_empty() {
        items.retain(|it| {
            q.types
                .iter()
                .any(|t| it["Type"].as_str().unwrap_or("") == t)
        });
    }
    let total = items.len() as i64;
    let page: Vec<Value> = items
        .into_iter()
        .skip(start as usize)
        .take(limit as usize)
        .collect();
    query_result(page, total, start)
}
