//! 面板 API：对标 Node 版 `13-panel-api.js`。
//!
//! 字段口径以 `panel/panel.js` 的读取为准（today/search 条目、详情弹窗、
//! tmdb 卡片、画质卡片、状态页）；登录是 cookie 会话（`fakemby_panel`，
//! 7 天，`exp.HMAC(SECRET, 'panel:' + PANEL_PASSWORD + ':' + exp)`）。

use crate::db::{self, Db};
use crate::matcher::engine::MatchOpts;
use crate::quality::{block_enabled, min_width, quality_info_for, quality_unblock};
use crate::source::Vod;
use crate::state::{sync_status_for_panel, AppState};
use crate::users;
use axum::{
    extract::{Path, Query, State},
    http::{header, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    Json,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;

pub type ApiResult = Result<Response, (StatusCode, Json<Value>)>;

fn err(status: StatusCode, msg: &str) -> (StatusCode, Json<Value>) {
    (status, Json(json!({ "error": msg })))
}

fn json_ok(v: Value) -> Response {
    Json(v).into_response()
}

/// `TmdbError` → HTTP 状态与消息（Node 版 `tmdbGet` 的状态码口径）。
fn tmdb_err(e: crate::tmdb::TmdbError) -> (StatusCode, Json<Value>) {
    match e {
        crate::tmdb::TmdbError::NoKey => err(StatusCode::BAD_REQUEST, "请先填写 TMDB API Key"),
        crate::tmdb::TmdbError::Network(msg) => err(StatusCode::BAD_GATEWAY, &msg),
        crate::tmdb::TmdbError::Status(code, msg) => err(
            StatusCode::from_u16(code).unwrap_or(StatusCode::BAD_GATEWAY),
            &msg,
        ),
    }
}

pub fn panel_cookie(headers: &HeaderMap) -> Option<String> {
    let cookie = headers.get("cookie")?.to_str().ok()?;
    for part in cookie.split(';') {
        let part = part.trim();
        if let Some(v) = part.strip_prefix("fakemby_panel=") {
            return Some(v.to_string());
        }
    }
    None
}

fn client_ip(headers: &HeaderMap, peer: Option<std::net::SocketAddr>) -> String {
    let trust = std::env::var("TRUST_PROXY").unwrap_or_default() == "1";
    let fwd = headers
        .get("x-forwarded-for")
        .and_then(|v| v.to_str().ok())
        .map(|s| s.to_string());
    let remote = peer.map(|p| p.ip().to_string()).unwrap_or_default();
    users::client_ip(trust, fwd.as_deref(), &remote)
}

/// 面板鉴权中间件（登录接口除外）。
pub async fn panel_auth(
    State(state): State<Arc<AppState>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let ok = panel_cookie(req.headers())
        .map(|c| state.panel_authed(Some(&c)))
        .unwrap_or(false);
    if ok {
        next.run(req).await
    } else {
        err(StatusCode::UNAUTHORIZED, "请先登录面板").into_response()
    }
}

// ---------------- 登录 ----------------

pub async fn login(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> ApiResult {
    if state.cfg.panel_password.is_empty() {
        return Err(err(StatusCode::SERVICE_UNAVAILABLE, "未设置面板密码"));
    }
    let ip = client_ip(&headers, None);
    let key = format!("panel:{}", ip);
    let retry = state.users.login_limit_retry(&key);
    if retry > 0 {
        return Err((
            StatusCode::TOO_MANY_REQUESTS,
            Json(json!({ "error": format!("尝试次数过多，{} 秒后再试", retry) })),
        ));
    }
    let password = body["password"].as_str().unwrap_or("");
    // 恒定时间比对
    let want = state.cfg.panel_password.as_bytes();
    let got = password.as_bytes();
    let same = want.len() == got.len()
        && want
            .iter()
            .zip(got.iter())
            .fold(0u8, |acc, (a, b)| acc | (a ^ b))
            == 0;
    if !same {
        state.users.record_login_failure(&key, 5, 10 * 60_000);
        return Err(err(StatusCode::UNAUTHORIZED, "密码错误"));
    }
    state.users.clear_login_failures(&key);
    let exp = crate::users::now_ms() + 7 * 86_400_000;
    let token = state.panel_session_token(exp);
    let cookie = format!(
        "fakemby_panel={}; Path=/; Max-Age={}; HttpOnly; SameSite=Lax",
        token,
        7 * 86_400
    );
    let mut res = json_ok(json!({ "ok": true }));
    res.headers_mut()
        .insert(header::SET_COOKIE, cookie.parse().unwrap());
    Ok(res)
}

pub async fn logout() -> ApiResult {
    let mut res = json_ok(json!({ "ok": true }));
    res.headers_mut().insert(
        header::SET_COOKIE,
        "fakemby_panel=; Path=/; Max-Age=0; HttpOnly; SameSite=Lax"
            .parse()
            .unwrap(),
    );
    Ok(res)
}

// ---------------- 状态 ----------------

pub async fn status(State(state): State<Arc<AppState>>) -> ApiResult {
    let (tmdb, quality, update) = {
        let m = state.matcher.lock().await;
        let t = m.status(&state.db);
        drop(m);
        let q = state.quality_probe.lock().await;
        let qv = q.status(&state.db);
        drop(q);
        let u = state.update.lock().await;
        let uv = u.public_snapshot(&state.cfg.version);
        (t, qv, uv)
    };
    let users: Vec<Value> = users::list_users(&state.db)
        .iter()
        .map(|u| {
            let sessions = users::list_sessions(&state.db, Some(&u.id));
            json!({
                "id": u.id, "username": u.username, "createdAt": u.created_at,
                "sessionCount": sessions.len(),
            })
        })
        .collect();
    Ok(json_ok(json!({
        "port": state.cfg.port,
        "serverName": *state.server_name.read().await,
        "version": state.cfg.version,
        "sync": sync_status_for_panel(&state),
        "tmdb": tmdb,
        "quality": quality,
        "update": update,
        "users": users,
    })))
}

// ---------------- 今日入库与搜索 ----------------

fn today_start_ms() -> i64 {
    let now = chrono::Local::now();
    let date = now.date_naive();
    let midnight = date.and_hms_opt(0, 0, 0).unwrap();
    midnight
        .and_local_timezone(chrono::Local)
        .unwrap()
        .timestamp_millis()
}

fn vod_list_item(v: &Vod, blocked: bool) -> Value {
    json!({
        "vodId": v.vod_id.unwrap_or(0),
        "name": crate::matcher::normalize::clean(v.vod_name.as_deref()),
        "year": v.year_num(),
        "remarks": crate::matcher::normalize::clean(v.vod_remarks.as_deref()),
        "addedAt": v.first_seen_at,
        "blocked": if blocked { 1 } else { 0 },
    })
}

fn attach_blocked(db: &Db, ids: &[i64]) -> HashMap<i64, bool> {
    let min_w = min_width(db);
    let mut out: HashMap<i64, bool> = HashMap::new();
    if !block_enabled(db) || min_w <= 0 || ids.is_empty() {
        return out;
    }
    let ph = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
    let conn = db.lock();
    let mut stmt = match conn.prepare(&format!(
        "SELECT vod_id FROM quality WHERE width > 0 AND eff_width < ?1 AND keep=0 AND vod_id IN ({})",
        ph
    )) {
        Ok(s) => s,
        Err(_) => return out,
    };
    let params: Vec<crate::query::SqlParam> = std::iter::once(crate::query::SqlParam::I64(min_w))
        .chain(ids.iter().map(|n| crate::query::SqlParam::I64(*n)))
        .collect();
    let refs = crate::query::sql_refs(&params);
    if let Ok(rows) = stmt
        .query_map(&refs[..], |r| r.get::<_, i64>(0))
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
    {
        for id in rows {
            out.insert(id, true);
        }
    }
    out
}

fn lib_counts(
    db: &Db,
    cfg: &crate::source::SourceConfig,
    lib_type: Option<i32>,
    matched: bool,
) -> Vec<Value> {
    let today = today_start_ms();
    let mut out = Vec::new();
    let libs: Vec<(i32, String)> = cfg
        .libraries
        .iter()
        .map(|l| (l.type_id, l.name.clone()))
        .collect();
    for (t, name) in libs {
        if let Some(want) = lib_type {
            if want != 0 && want != t {
                continue;
            }
        }
        let count = {
            let conn = db.lock();
            if matched {
                conn.query_row(
                    "SELECT COUNT(*) FROM items i JOIN tmdb_matches m ON m.vod_id=i.vod_id WHERE i.type_id_1=?1 AND m.matched_at>=?2",
                    rusqlite::params![t, today],
                    |r| r.get::<_, i64>(0),
                )
            } else {
                conn.query_row(
                    "SELECT COUNT(*) FROM items WHERE type_id_1=?1 AND first_seen_at>=?2",
                    rusqlite::params![t, today],
                    |r| r.get::<_, i64>(0),
                )
            }
            .unwrap_or(0)
        };
        out.push(json!({ "type": t, "name": name, "count": count }));
    }
    out
}

pub async fn today(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    let db = &state.db;
    let lib_type: i32 = q.get("type").and_then(|s| s.parse().ok()).unwrap_or(0);
    let start: i64 = q.get("start").and_then(|s| s.parse().ok()).unwrap_or(0);
    let matched = q.get("matched").map(|s| s == "1").unwrap_or(false);
    let today = today_start_ms();
    let rows: Vec<(String, i64)> = {
        let conn = db.lock();
        let (sql, params): (String, Vec<crate::query::SqlParam>) = if matched {
            let mut ps = vec![crate::query::SqlParam::I64(today)];
            let mut s = "SELECT i.json, i.first_seen_at FROM items i JOIN tmdb_matches m ON m.vod_id=i.vod_id WHERE m.matched_at>=?1 AND i.type_id_1 IN (1,2,3,4)".to_string();
            if lib_type != 0 {
                s.push_str(" AND i.type_id_1=?2");
                ps.push(crate::query::SqlParam::I64(lib_type as i64));
            }
            s.push_str(" ORDER BY m.matched_at DESC LIMIT 60 OFFSET ?");
            ps.push(crate::query::SqlParam::I64(start));
            (s, ps)
        } else {
            let mut ps = vec![crate::query::SqlParam::I64(today)];
            let mut s = "SELECT json, first_seen_at FROM items WHERE first_seen_at>=?1".to_string();
            if lib_type != 0 {
                s.push_str(" AND type_id_1=?2");
                ps.push(crate::query::SqlParam::I64(lib_type as i64));
            }
            s.push_str(" ORDER BY first_seen_at DESC, vod_time_add DESC LIMIT 60 OFFSET ?");
            ps.push(crate::query::SqlParam::I64(start));
            (s, ps)
        };
        let mut stmt = match conn.prepare(&sql) {
            Ok(s) => s,
            Err(_) => {
                return Ok(json_ok(
                    json!({ "items": [], "libraries": [], "total": 0, "keySet": false }),
                ))
            }
        };
        let refs = crate::query::sql_refs(&params);
        match stmt
            .query_map(&refs[..], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        {
            Ok(v) => v,
            Err(_) => Vec::new(),
        }
    };
    let total: i64 = {
        let conn = db.lock();
        if matched {
            let mut sql = "SELECT COUNT(*) FROM items i JOIN tmdb_matches m ON m.vod_id=i.vod_id WHERE m.matched_at>=?1 AND i.type_id_1 IN (1,2,3,4)".to_string();
            if lib_type != 0 {
                sql.push_str(" AND i.type_id_1=?2");
            }
            let params: Vec<crate::query::SqlParam> = if lib_type != 0 {
                vec![
                    crate::query::SqlParam::I64(today),
                    crate::query::SqlParam::I64(lib_type as i64),
                ]
            } else {
                vec![crate::query::SqlParam::I64(today)]
            };
            let refs = crate::query::sql_refs(&params);
            conn.query_row(&sql, &refs[..], |r| r.get::<_, i64>(0))
                .unwrap_or(0)
        } else {
            let mut sql = "SELECT COUNT(*) FROM items WHERE first_seen_at>=?1".to_string();
            if lib_type != 0 {
                sql.push_str(" AND type_id_1=?2");
            }
            let params: Vec<crate::query::SqlParam> = if lib_type != 0 {
                vec![
                    crate::query::SqlParam::I64(today),
                    crate::query::SqlParam::I64(lib_type as i64),
                ]
            } else {
                vec![crate::query::SqlParam::I64(today)]
            };
            let refs = crate::query::sql_refs(&params);
            conn.query_row(&sql, &refs[..], |r| r.get::<_, i64>(0))
                .unwrap_or(0)
        }
    };
    let vods: Vec<Vod> = rows
        .iter()
        .map(|(j, f)| crate::users::row_to_vod(j, *f))
        .collect();
    let ids: Vec<i64> = vods.iter().map(|v| v.vod_id.unwrap_or(0)).collect();
    let blocked = attach_blocked(db, &ids);
    let items: Vec<Value> = vods
        .iter()
        .map(|v| {
            vod_list_item(
                v,
                blocked
                    .get(&v.vod_id.unwrap_or(0))
                    .copied()
                    .unwrap_or(false),
            )
        })
        .collect();
    let key_set = {
        let m = state.matcher.lock().await;
        m.tmdb_client().is_some()
    };
    Ok(json_ok(json!({
        "items": items,
        "libraries": lib_counts(db, &state.source_cfg, if lib_type == 0 { None } else { Some(lib_type) }, matched),
        "total": total,
        "keySet": key_set,
    })))
}

fn like_escape(w: &str) -> String {
    let mut out = String::new();
    for c in w.chars() {
        if c == '%' || c == '_' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

pub async fn matched_search(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    let db = &state.db;
    let query = q.get("q").cloned().unwrap_or_default();
    let lib_type: i32 = q.get("type").and_then(|s| s.parse().ok()).unwrap_or(0);
    let start: i64 = q.get("start").and_then(|s| s.parse().ok()).unwrap_or(0);
    let matched = q.get("matched").map(|s| s == "1").unwrap_or(false);
    if query.trim().is_empty() {
        return Ok(json_ok(
            json!({ "items": [], "libraries": [], "total": 0, "keySet": false }),
        ));
    }
    let like = format!("%{}%", like_escape(query.trim()));
    let join = if matched {
        "JOIN tmdb_matches m ON m.vod_id=i.vod_id"
    } else {
        "LEFT JOIN tmdb_matches m ON m.vod_id=i.vod_id"
    };
    let mut where_parts = vec![
        "(i.name LIKE ?1 ESCAPE '\\' OR m.title LIKE ?1 ESCAPE '\\' OR i.json LIKE ?1 ESCAPE '\\')"
            .to_string(),
    ];
    let mut params: Vec<crate::query::SqlParam> = vec![crate::query::SqlParam::Str(like.clone())];
    if lib_type != 0 {
        where_parts.push("i.type_id_1=?2".to_string());
        params.push(crate::query::SqlParam::I64(lib_type as i64));
    }
    let where_sql = format!("WHERE {}", where_parts.join(" AND "));
    let rows: Vec<(String, i64)> = {
        let conn = db.lock();
        let sql = format!(
            "SELECT i.json, i.first_seen_at FROM items i {} {} ORDER BY CASE WHEN i.name LIKE ?1 ESCAPE '\\' THEN 0 ELSE 1 END, i.first_seen_at DESC LIMIT 60 OFFSET ?",
            join, where_sql
        );
        let mut all = params.clone();
        all.push(crate::query::SqlParam::I64(start));
        let refs = crate::query::sql_refs(&all);
        let mut stmt = match conn.prepare(&sql) {
            Ok(s) => s,
            Err(_) => {
                return Ok(json_ok(
                    json!({ "items": [], "libraries": [], "total": 0, "keySet": false }),
                ))
            }
        };
        match stmt
            .query_map(&refs[..], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        {
            Ok(v) => v,
            Err(_) => Vec::new(),
        }
    };
    let total: i64 = {
        let conn = db.lock();
        let sql = format!("SELECT COUNT(*) FROM items i {} {}", join, where_sql);
        let refs = crate::query::sql_refs(&params);
        conn.query_row(&sql, &refs[..], |r| r.get::<_, i64>(0))
            .unwrap_or(0)
    };
    let vods: Vec<Vod> = rows
        .iter()
        .map(|(j, f)| crate::users::row_to_vod(j, *f))
        .collect();
    let ids: Vec<i64> = vods.iter().map(|v| v.vod_id.unwrap_or(0)).collect();
    let blocked = attach_blocked(db, &ids);
    let items: Vec<Value> = vods
        .iter()
        .map(|v| {
            vod_list_item(
                v,
                blocked
                    .get(&v.vod_id.unwrap_or(0))
                    .copied()
                    .unwrap_or(false),
            )
        })
        .collect();
    let key_set = {
        let m = state.matcher.lock().await;
        m.tmdb_client().is_some()
    };
    Ok(json_ok(json!({
        "items": items,
        "libraries": lib_counts(db, &state.source_cfg, if lib_type == 0 { None } else { Some(lib_type) }, matched),
        "total": total,
        "keySet": key_set,
    })))
}

// ---------------- 详情与海报 ----------------

fn match_row(db: &Db, vod_id: i64) -> Option<Value> {
    db.lock()
        .query_row(
            "SELECT tmdb_id, media_type, season, source, title, year, matched_at FROM tmdb_matches WHERE vod_id=?1",
            [vod_id],
            |r| {
                Ok(json!({
                    "tmdbId": r.get::<_, i64>(0)?,
                    "mediaType": r.get::<_, String>(1)?,
                    "season": r.get::<_, Option<i64>>(2)?,
                    "source": r.get::<_, String>(3)?,
                    "title": r.get::<_, String>(4)?,
                    "year": r.get::<_, Option<i64>>(5)?,
                    "matchedAt": r.get::<_, i64>(6)?,
                }))
            },
        )
        .ok()
}

pub async fn item_detail(State(state): State<Arc<AppState>>, Path(vod_id): Path<i64>) -> ApiResult {
    let Some(vod) = users::local_vod(&state.db, vod_id) else {
        return Err(err(StatusCode::NOT_FOUND, "条目不存在"));
    };
    let tmdb = match_row(&state.db, vod_id);
    let quality = quality_info_for(&state.db, vod_id);
    let poster = tmdb_poster_path(&state, &vod).await.is_some();
    let total = crate::source::ep_count(&vod, &state.source_cfg.rewrite_rules).unwrap_or(0);
    let type_name = state
        .source_cfg
        .libraries
        .iter()
        .find(|l| l.type_id == vod.type_id_1.unwrap_or(0) as i32)
        .map(|l| l.name.clone())
        .unwrap_or_default();
    Ok(json_ok(json!({
        "vodId": vod_id,
        "name": crate::matcher::normalize::clean(vod.vod_name.as_deref()),
        "en": crate::matcher::normalize::clean(vod.vod_en.as_deref()),
        "sub": crate::matcher::normalize::clean(vod.vod_sub.as_deref()),
        "remarks": crate::matcher::normalize::clean(vod.vod_remarks.as_deref()),
        "typeName": type_name,
        "year": vod.year_num(),
        "score": vod.vod_score.unwrap_or(0.0),
        "class": crate::matcher::normalize::clean(vod.vod_class.as_deref()),
        "actor": crate::matcher::normalize::clean(vod.vod_actor.as_deref()),
        "director": crate::matcher::normalize::clean(vod.vod_director.as_deref()),
        "area": crate::matcher::normalize::clean(vod.vod_area.as_deref()),
        "lang": crate::matcher::normalize::clean(vod.vod_lang.as_deref()),
        "total": total,
        "serial": vod.vod_serial.as_deref().unwrap_or(""),
        "isend": vod.vod_isend.unwrap_or(0),
        "tmdb": tmdb,
        "quality": quality,
        "poster": poster,
        "addedAt": vod.first_seen_at,
    })))
}

/// TMDB 海报路径：季 >1 时先查季海报，404 回落系列海报；缓存 2000 条。
pub async fn tmdb_poster_path(state: &Arc<AppState>, vod: &Vod) -> Option<String> {
    let m = match_row(&state.db, vod.vod_id.unwrap_or(0))?;
    let tmdb_id = m["tmdbId"].as_i64().unwrap_or(0);
    let media_type = m["mediaType"].as_str().unwrap_or("").to_string();
    let season = m["season"].as_i64().unwrap_or(0);
    if tmdb_id == 0 {
        return None;
    }
    let key = format!("{}/{}/{}", media_type, tmdb_id, season);
    if let Some(hit) = state.poster_cache.lock().await.get(&key) {
        return hit.clone();
    }
    let path = {
        let matcher = state.matcher.lock().await;
        let client = matcher.tmdb_client()?;
        let mut found: Option<String> = None;
        if season > 1 && media_type == "tv" {
            if let Ok(sea) = client
                .get(
                    &format!("/tv/{}/season/{}", tmdb_id, season),
                    &[("language", "zh-CN")],
                )
                .await
            {
                found = sea["poster_path"].as_str().map(|s| s.to_string());
            }
        }
        if found.is_none() {
            let path = if media_type == "movie" {
                format!("/movie/{}", tmdb_id)
            } else {
                format!("/tv/{}", tmdb_id)
            };
            if let Ok(item) = client.get(&path, &[("language", "zh-CN")]).await {
                found = item["poster_path"].as_str().map(|s| s.to_string());
            }
        }
        found
    };
    let mut cache = state.poster_cache.lock().await;
    if cache.len() > 2000 {
        cache.clear();
    }
    cache.insert(key, path.clone());
    path
}

pub async fn poster(State(state): State<Arc<AppState>>, Path(vod_id): Path<i64>) -> ApiResult {
    let Some(vod) = users::local_vod(&state.db, vod_id) else {
        return Err(err(StatusCode::NOT_FOUND, "条目不存在"));
    };
    let Some(path) = tmdb_poster_path(&state, &vod).await else {
        return Err(err(StatusCode::NOT_FOUND, "没有海报"));
    };
    let url = format!("https://image.tmdb.org/t/p/w342{}", path);
    match crate::http::safe_image_fetch(&state.http, &url).await {
        Some((buf, content_type)) => {
            let mut res = Response::new(axum::body::Body::from(buf));
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                content_type
                    .parse()
                    .unwrap_or_else(|_| "image/jpeg".parse().unwrap()),
            );
            res.headers_mut().insert(
                header::CACHE_CONTROL,
                "private, max-age=86400".parse().unwrap(),
            );
            Ok(res)
        }
        None => Err(err(StatusCode::NOT_FOUND, "海报获取失败")),
    }
}

// ---------------- 日志 / 版本 / 更新 ----------------

pub async fn logs(State(state): State<Arc<AppState>>) -> ApiResult {
    // 与 Node 版 `13-panel-api.js` 同形：`{ items: [...] }`，条目为
    // `{at, level, text}`；前端 `loadLogs()` 只读 `d.items`，之前返回
    // `{ logs: [字符串] }`，前端读不到就一直显示“暂无日志”。
    Ok(json_ok(json!({ "items": state.logs.last(300) })))
}

pub async fn version(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    if q.get("check").map(|s| s == "1").unwrap_or(false) {
        match crate::updater::check_for_update(&state.http, &state.cfg.data_dir, &state.cfg.version)
            .await
        {
            Ok((latest, changelog)) => {
                let mut u = state.update.lock().await;
                u.latest = Some(latest);
                u.changelog = changelog;
                u.checked_at = Some(chrono::Utc::now().to_rfc3339());
                return Ok(json_ok(u.public_snapshot(&state.cfg.version)));
            }
            Err(e) => {
                return Err(err(
                    StatusCode::BAD_GATEWAY,
                    &format!("检查更新失败：{}", e),
                ));
            }
        }
    }
    let u = state.update.lock().await;
    Ok(json_ok(u.public_snapshot(&state.cfg.version)))
}

pub async fn update(State(state): State<Arc<AppState>>) -> ApiResult {
    let target = {
        let u = state.update.lock().await;
        u.latest.clone()
    };
    let Some(target) = target else {
        return Err(err(StatusCode::CONFLICT, "请先检查更新"));
    };
    if crate::updater::compare_versions(&target, &state.cfg.version) <= 0 {
        return Err(err(StatusCode::CONFLICT, "已是最新版本"));
    }
    {
        let u = state.update.lock().await;
        if u.running {
            return Err(err(StatusCode::CONFLICT, "更新已在进行"));
        }
    }
    let http = state.http.clone();
    let data_dir = state.cfg.data_dir.clone();
    let current = state.cfg.version.clone();
    let target_for_resp = target.clone();
    tokio::spawn(async move {
        // 后台下载并替换二进制，成功后重启（进程退出）。
        let _ = crate::updater::start_update(&http, &data_dir, &current, &target).await;
    });
    Ok(json_ok(
        json!({ "started": true, "targetVersion": target_for_resp }),
    ))
}

// ---------------- 会话与用户 ----------------

pub async fn sessions(State(state): State<Arc<AppState>>) -> ApiResult {
    // 与 Node 版 `{ items: listSessions() }` 同形；前端 `openDevices()` 只读 `d.items`。
    Ok(json_ok(
        json!({ "items": users::list_sessions(&state.db, None) }),
    ))
}

pub async fn delete_session(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult {
    if users::revoke_session(&state.db, &id) {
        Ok(json_ok(json!({ "ok": true })))
    } else {
        Err(err(StatusCode::NOT_FOUND, "会话不存在"))
    }
}

pub async fn delete_user_sessions(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
) -> ApiResult {
    users::revoke_user_sessions(&state.db, &id, &state.users);
    Ok(json_ok(json!({ "ok": true })))
}

pub async fn create_user(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> ApiResult {
    let username = body["username"].as_str().unwrap_or("");
    let password = body["password"].as_str().unwrap_or("");
    match users::create_user(&state.db, username, password) {
        Ok(u) => Ok((
            StatusCode::CREATED,
            Json(json!({ "id": u.id, "username": u.username, "createdAt": u.created_at })),
        )
            .into_response()),
        Err(e) => Err(err(StatusCode::CONFLICT, &e.to_string())),
    }
}

pub async fn delete_user(State(state): State<Arc<AppState>>, Path(id): Path<String>) -> ApiResult {
    users::delete_user(&state.db, &id, &state.users);
    Ok(json_ok(json!({ "ok": true })))
}

pub async fn reset_user_password(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(body): Json<Value>,
) -> ApiResult {
    let password = body["password"].as_str().unwrap_or("");
    match users::reset_user_password(&state.db, &id, password) {
        Ok(()) => Ok(json_ok(json!({ "ok": true }))),
        Err(e) => Err(err(StatusCode::BAD_REQUEST, &e.to_string())),
    }
}

pub async fn save_server_name(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> ApiResult {
    let name: String = body["name"]
        .as_str()
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control())
        .take(64)
        .collect::<String>()
        .trim()
        .to_string();
    if name.is_empty() {
        return Err(err(StatusCode::BAD_REQUEST, "服务器名称不能为空"));
    }
    let _ = db::meta_set(&state.db, "server_name", &name);
    *state.server_name.write().await = name.clone();
    Ok(json_ok(json!({ "serverName": name })))
}

// ---------------- 同步 ----------------

pub async fn trigger_sync(State(state): State<Arc<AppState>>) -> ApiResult {
    {
        let st = state.sync_state.lock().await;
        if st.running {
            return Err(err(StatusCode::CONFLICT, "同步正在进行"));
        }
    }
    let state2 = state.clone();
    tokio::spawn(async move {
        let opts = crate::sync::SyncOptions::from_env();
        let mut st = state2.sync_state.lock().await;
        state2
            .sync_snapshot
            .running
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let mut deleted: Vec<i64> = Vec::new();
        let _ = crate::sync::run_sync(
            &state2.source,
            &state2.db,
            &state2.source_cfg,
            &mut st,
            "manual",
            &opts,
            &mut |id| deleted.push(id),
            || {},
        )
        .await;
        state2
            .sync_snapshot
            .running
            .store(false, std::sync::atomic::Ordering::SeqCst);
        if !deleted.is_empty() {
            let mut m = state2.matcher.lock().await;
            for id in deleted {
                m.delete_map_entry(id);
            }
        }
        let mut slot = state2.tmdb_incremental_at.lock().await;
        *slot = Some(std::time::Instant::now() + std::time::Duration::from_millis(1500));
    });
    Ok(json_ok(json!({ "started": true })))
}

// ---------------- TMDB ----------------

pub async fn tmdb_config(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> ApiResult {
    let mut m = state.matcher.lock().await;
    let api_key = body["apiKey"].as_str().unwrap_or("").trim().to_string();
    let enabled = body["enabled"].as_bool();
    if !api_key.is_empty() && enabled != Some(false) {
        match m.save_key(&state.db, &api_key).await {
            Ok(true) => {}
            Ok(false) => return Err(err(StatusCode::BAD_REQUEST, "TMDB API Key 无效")),
            Err(e) => return Err(tmdb_err(e)),
        }
    }
    if let Some(e) = enabled {
        match m.set_enabled(&state.db, e, None).await {
            Ok(v) => return Ok(json_ok(v)),
            Err(e) => return Err(tmdb_err(e)),
        }
    }
    Ok(json_ok(m.status(&state.db)))
}

pub async fn tmdb_full_start(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> ApiResult {
    let reset = body["reset"].as_bool().unwrap_or(false);
    let mut m = state.matcher.lock().await;
    match m.start_full(&state.db, reset) {
        Ok(started) => Ok(json_ok(json!({ "started": started }))),
        Err(e) => Err(tmdb_err(e)),
    }
}

pub async fn tmdb_full_stop(State(state): State<Arc<AppState>>) -> ApiResult {
    let mut m = state.matcher.lock().await;
    m.stop_full();
    Ok(json_ok(json!({ "ok": true })))
}

pub async fn tmdb_failed_retry(State(state): State<Arc<AppState>>) -> ApiResult {
    let mut m = state.matcher.lock().await;
    if !m.enabled || m.tmdb_client().is_none() {
        return Err(err(
            StatusCode::BAD_REQUEST,
            "TMDB 聚合匹配未开启或缺少 Key",
        ));
    }
    if m.retry.running {
        return Err(err(StatusCode::CONFLICT, "重试正在进行"));
    }
    m.begin_retry_failed(&state.db);
    Ok(json_ok(json!({ "started": true })))
}

pub async fn tmdb_failed_stop(State(state): State<Arc<AppState>>) -> ApiResult {
    let mut m = state.matcher.lock().await;
    m.stop_retry_failed();
    Ok(json_ok(json!({ "ok": true })))
}

pub async fn tmdb_search(
    State(state): State<Arc<AppState>>,
    Query(q): Query<HashMap<String, String>>,
) -> ApiResult {
    let query = q.get("q").cloned().unwrap_or_default();
    if query.trim().is_empty() {
        return Ok(json_ok(json!({ "items": [] })));
    }
    let like = format!("%{}%", like_escape(query.trim()));
    let rows: Vec<(String, i64)> = {
        let conn = state.db.lock();
        let mut stmt = match conn.prepare(
            "SELECT json, first_seen_at FROM items WHERE name LIKE ?1 ESCAPE '\\' OR sub LIKE ?1 ESCAPE '\\' ORDER BY first_seen_at DESC LIMIT 24",
        ) {
            Ok(s) => s,
            Err(_) => return Ok(json_ok(json!({ "items": [] }))),
        };
        match stmt
            .query_map([like], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        {
            Ok(v) => v,
            Err(_) => Vec::new(),
        }
    };
    let items: Vec<Value> = rows
        .iter()
        .map(|(j, f)| {
            let v = users::row_to_vod(j, *f);
            let current = match_row(&state.db, v.vod_id.unwrap_or(0));
            let type_name = state
                .source_cfg
                .libraries
                .iter()
                .find(|l| l.type_id == v.type_id_1.unwrap_or(0) as i32)
                .map(|l| l.name.clone())
                .unwrap_or_default();
            json!({
                "vodId": v.vod_id.unwrap_or(0),
                "name": crate::matcher::normalize::clean(v.vod_name.as_deref()),
                "type": v.type_id_1.unwrap_or(0),
                "typeName": type_name,
                "year": v.year_num(),
                "current": current,
            })
        })
        .collect();
    Ok(json_ok(json!({ "items": items })))
}

pub async fn tmdb_match(State(state): State<Arc<AppState>>, Json(body): Json<Value>) -> ApiResult {
    let vod_id = body["vodId"].as_i64().unwrap_or(0);
    if vod_id <= 0 {
        return Err(err(StatusCode::BAD_REQUEST, "vodId 无效"));
    }
    let Some(vod) = users::local_vod(&state.db, vod_id) else {
        return Err(err(StatusCode::NOT_FOUND, "条目不存在"));
    };
    let mut m = state.matcher.lock().await;
    if body["clear"].as_bool().unwrap_or(false) {
        {
            let conn = state.db.lock();
            let _ = conn.execute("DELETE FROM tmdb_matches WHERE vod_id=?1", [vod_id]);
        }
        m.delete_map_entry(vod_id);
        crate::tmdb::clear_failed(&state.db, vod_id);
        return Ok(json_ok(json!({ "ok": true })));
    }
    let force = body["force"].as_bool().unwrap_or(true);
    let manual_id = body["tmdbId"].as_str().map(|s| s.to_string());
    let manual_type = body["mediaType"].as_str().map(|s| s.to_string());
    let season = body["season"].as_i64();
    // 纯重新匹配且现有是 manual 时：先走不落库的自动匹配比对，一致才落库，
    // 否则保留人工指定并返回 keptManual: true。
    let existing = match_row(&state.db, vod_id);
    if manual_id.is_none() && !force {
        if let Some(cur) = &existing {
            if cur["source"].as_str() == Some("manual") {
                let auto = match m.auto_match(&vod).await {
                    Ok(a) => a,
                    Err(e) => return Err(tmdb_err(e)),
                };
                let same = match &auto {
                    Some(a) => {
                        a.tmdb_id == cur["tmdbId"].as_i64().unwrap_or(0)
                            && Some(a.media_type.as_str()) == cur["mediaType"].as_str()
                            && a.season as i64 == cur["season"].as_i64().unwrap_or(0)
                    }
                    None => false,
                };
                if same {
                    if let Some(a) = auto {
                        let rec = m.save_match(&state.db, &vod, &a, "auto");
                        crate::tmdb::clear_failed(&state.db, vod_id);
                        return Ok(json_ok(json!({
                            "tmdbId": rec.tmdb_id, "mediaType": rec.media_type, "season": rec.season,
                            "source": rec.source, "title": rec.title, "year": rec.year,
                        })));
                    }
                }
                return Ok(json_ok(json!({ "keptManual": true, "current": cur })));
            }
        }
    }
    let opts = MatchOpts {
        force,
        manual_id,
        manual_type,
        season,
        precomputed: None,
    };
    match m.match_vod(&state.db, &vod, opts).await {
        Ok(Some(rec)) => Ok(json_ok(json!({
            "tmdbId": rec.tmdb_id, "mediaType": rec.media_type, "season": rec.season,
            "source": rec.source, "title": rec.title, "year": rec.year,
        }))),
        Ok(None) => Err(err(StatusCode::NOT_FOUND, "未匹配到可靠的 TMDB 条目")),
        Err(e) => Err(tmdb_err(e)),
    }
}

// ---------------- 画质 ----------------

pub async fn quality_start(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> ApiResult {
    let reset = body["reset"].as_bool().unwrap_or(false);
    let mut probe = state.quality_probe.lock().await;
    match probe.start(&state.db, reset) {
        Ok(started) => {
            if started {
                probe.running = true;
            }
            // Node 版 13-panel-api.js: 启动 202、没启动 409，body 带 quality 快照
            let body = json!({ "started": started, "quality": probe.status(&state.db) });
            if started {
                Ok((StatusCode::ACCEPTED, Json(body)).into_response())
            } else {
                Err((StatusCode::CONFLICT, Json(body)))
            }
        }
        Err(e) => Err(err(StatusCode::BAD_REQUEST, &e)),
    }
}

pub async fn quality_stop(State(state): State<Arc<AppState>>) -> ApiResult {
    let mut probe = state.quality_probe.lock().await;
    probe.stop();
    Ok(json_ok(
        json!({ "ok": true, "quality": probe.status(&state.db) }),
    ))
}

pub async fn quality_min_width(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> ApiResult {
    let width = body["width"]
        .as_i64()
        .or_else(|| body["minWidth"].as_i64())
        .unwrap_or(1920)
        .clamp(0, 3840);
    let _ = db::meta_set(&state.db, "quality_min_width", &width.to_string());
    Ok(json_ok(json!({ "minWidth": width })))
}

pub async fn quality_config(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> ApiResult {
    let enabled = body["enabled"].as_bool().unwrap_or(true);
    let _ = db::meta_set(
        &state.db,
        "quality_block_enabled",
        if enabled { "1" } else { "0" },
    );
    Ok(json_ok(json!({ "enabled": enabled })))
}

pub async fn quality_unblock_handler(
    State(state): State<Arc<AppState>>,
    Json(body): Json<Value>,
) -> ApiResult {
    let vod_id = body["vodId"].as_i64().unwrap_or(0);
    if !quality_unblock(&state.db, vod_id) {
        return Err(err(StatusCode::NOT_FOUND, "没有该条目的探测记录"));
    }
    let probe = state.quality_probe.lock().await;
    let q = probe.status(&state.db);
    Ok(json_ok(json!({ "quality": q })))
}
