//! 本地列表查询：对标 Node 版 `07-query.js`。
//!
//! - 搜索：空格/标点分词后逐词 AND；单字长 ≥3 走 FTS5 trigram，否则 LIKE。
//! - 同库同 TMDB 多季在分页前合并成一组，`TotalRecordCount` 按组数计。
//! - 画质屏蔽：已探测且等效宽度低于阈值的条目不进列表；未探测 / width=0 /
//! keep=1 的保留；总开关关闭时不过滤。
//! - Emby `Filters`（收藏/已看/可续看）按当前用户 userdata 下推到 SQL。

use crate::db::Db;
use crate::quality;
use crate::source::{Collection, SourceConfig, Vod};
use crate::sync::{lib_complete, lib_count};
use crate::users::{row_to_vod, UserStore};
use rusqlite::types::ToSql;
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::sync::Mutex;

/// 排序：只认白名单分支，其余默认 `vod_time DESC, vod_id DESC`。
pub fn order_clause(sort_by: &str, sort_order: &str) -> String {
    let raw: String = sort_by
        .split(',')
        .next()
        .unwrap_or("")
        .trim()
        .to_lowercase()
        .chars()
        .filter(|c| c.is_ascii_lowercase())
        .collect();
    let order = if sort_order.to_lowercase().starts_with("asc") {
        "ASC"
    } else {
        "DESC"
    };
    match raw.as_str() {
        "sortname" | "name" => format!("name COLLATE NOCASE {}, vod_id {}", order, order),
        "datecreated" => format!("first_seen_at {}, vod_id {}", order, order),
        "communityrating" | "score" => format!("COALESCE(score, 0) {}, vod_id DESC", order),
        "productionyear" | "year" => format!("COALESCE(year, 0) {}, vod_id DESC", order),
        "premieredate" | "datemodified" => format!("vod_time {}, vod_id DESC", order),
        "random" => "RANDOM()".to_string(),
        _ => "vod_time DESC, vod_id DESC".to_string(),
    }
}

/// `localCount` 的缓存（Node 版 `countCache`，上限 500 条）。
#[derive(Default)]
pub struct CountCache {
    inner: Mutex<HashMap<String, i64>>,
}

impl CountCache {
    pub fn get(&self, key: &str) -> Option<i64> {
        self.inner.lock().unwrap().get(key).copied()
    }
    pub fn put(&self, key: String, total: i64) {
        let mut m = self.inner.lock().unwrap();
        if m.len() > 500 {
            m.clear();
        }
        m.insert(key, total);
    }
}

/// rusqlite 参数的 owned 包装（`&dyn ToSql` 需要借用，跨调用须先物化）。
#[derive(Clone)]
pub enum SqlParam {
    I64(i64),
    Str(String),
}

impl SqlParam {
    pub fn from_value(v: &Value) -> Self {
        match v {
            Value::Number(n) => SqlParam::I64(n.as_i64().unwrap_or(0)),
            Value::String(s) => SqlParam::Str(s.clone()),
            Value::Bool(b) => SqlParam::I64(*b as i64),
            _ => SqlParam::I64(0),
        }
    }
    pub fn int(n: i64) -> Self {
        SqlParam::I64(n)
    }
}

impl ToSql for SqlParam {
    fn to_sql(&self) -> rusqlite::Result<rusqlite::types::ToSqlOutput<'_>> {
        match self {
            SqlParam::I64(n) => n.to_sql(),
            SqlParam::Str(s) => s.to_sql(),
        }
    }
}

/// 正确用法：先 `let owned = to_sql_params(&args);` 再 `let refs = sql_refs(&owned);`。
pub fn to_sql_params(args: &[Value]) -> Vec<SqlParam> {
    args.iter().map(SqlParam::from_value).collect()
}

pub fn sql_refs(owned: &[SqlParam]) -> Vec<&dyn ToSql> {
    owned.iter().map(|p| p as &dyn ToSql).collect()
}

pub struct QueryParams {
    pub lib_type: Option<i32>,
    pub genre_type: Option<i32>,
    pub search: String,
    pub year: String,
    pub types: Vec<String>,
    pub filters: Vec<String>,
    pub uid: String,
    pub start: i64,
    pub limit: i64,
    pub sort_by: String,
    pub sort_order: String,
}

impl Default for QueryParams {
    fn default() -> Self {
        Self {
            lib_type: None,
            genre_type: None,
            search: String::new(),
            year: String::new(),
            types: Vec::new(),
            filters: Vec::new(),
            uid: String::new(),
            start: 0,
            limit: 100,
            sort_by: String::new(),
            sort_order: String::new(),
        }
    }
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

fn split_words(term: &str) -> Vec<String> {
    static RE: std::sync::LazyLock<regex::Regex> = std::sync::LazyLock::new(|| {
        regex::Regex::new(r#"[\s:：·・\-—_/\\|，。,.!?！？'"'""''()（）\[\]]+"#).unwrap()
    });
    RE.split(term)
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

fn fts_enabled(db: &Db) -> bool {
    db.lock()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='items_fts'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map(|c| c > 0)
        .unwrap_or(false)
}

fn has_tv_matches(db: &Db) -> bool {
    db.lock()
        .query_row(
            "SELECT COUNT(*) FROM tmdb_matches WHERE media_type='tv'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .map(|c| c > 0)
        .unwrap_or(false)
}

/// `localCount`：`SELECT COUNT(*) FROM items {clause}`，带缓存（上限 500）。
fn local_count(db: &Db, cache: &CountCache, clause: &str, args: &[Value]) -> i64 {
    let key = format!(
        "count:{}:{}",
        clause,
        serde_json::to_string(args).unwrap_or_default()
    );
    if let Some(t) = cache.get(&key) {
        return t;
    }
    let owned = to_sql_params(args);
    let refs = sql_refs(&owned);
    let t = db
        .lock()
        .query_row(
            &format!("SELECT COUNT(*) FROM items {}", clause),
            &refs[..],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0);
    cache.put(key, t);
    t
}

pub fn query_local(
    db: &Db,
    store: &UserStore,
    cfg: &SourceConfig,
    cache: &CountCache,
    p: &QueryParams,
) -> (Vec<Vod>, i64) {
    let limit = p.limit.clamp(1, 500);
    let start = p.start.max(0);
    let mut where_parts: Vec<String> = Vec::new();
    let mut args: Vec<Value> = Vec::new();
    if let Some(t) = p.lib_type {
        where_parts.push("i.type_id_1=?".to_string());
        args.push(json!(t));
    }
    if let Some(t) = p.genre_type {
        where_parts.push("i.type_id=?".to_string());
        args.push(json!(t));
    }
    if !p.search.trim().is_empty() {
        let term = p.search.trim().to_string();
        let tokens = split_words(&term);
        let words = if tokens.is_empty() {
            vec![term.clone()]
        } else {
            tokens
        };
        if fts_enabled(db) && words.len() == 1 && words[0].chars().count() >= 3 {
            where_parts.push(
                "i.vod_id IN (SELECT rowid FROM items_fts WHERE items_fts MATCH?)".to_string(),
            );
            args.push(json!(format!("\"{}\"", words[0].replace('"', "\"\""))));
        } else {
            for w in &words {
                where_parts
                    .push("(i.name LIKE? ESCAPE '\\' OR i.sub LIKE? ESCAPE '\\')".to_string());
                let like = format!("%{}%", like_escape(w));
                args.push(json!(like.clone()));
                args.push(json!(like));
            }
        }
    }
    if !p.year.is_empty() {
        where_parts.push("i.year=?".to_string());
        args.push(json!(p.year.parse::<i64>().unwrap_or(0)));
    }
    let movie_types: Vec<i32> = cfg
        .libraries
        .iter()
        .filter(|l| l.collection == Collection::Movies)
        .map(|l| l.type_id)
        .collect();
    let want_movie = p.types.len() == 1 && p.types[0] == "Movie";
    let want_series = p.types.len() == 1 && p.types[0] == "Series";
    if want_movie {
        if !movie_types.is_empty() {
            let ph = movie_types
                .iter()
                .map(|_| "?")
                .collect::<Vec<_>>()
                .join(",");
            where_parts.push(format!("i.type_id_1 IN ({})", ph));
            for t in &movie_types {
                args.push(json!(t));
            }
        } else {
            where_parts.push("i.type_id_1=1".to_string());
        }
    }
    if want_series {
        if !movie_types.is_empty() {
            let ph = movie_types
                .iter()
                .map(|_| "?")
                .collect::<Vec<_>>()
                .join(",");
            where_parts.push(format!("i.type_id_1 NOT IN ({})", ph));
            for t in &movie_types {
                args.push(json!(t));
            }
        } else {
            where_parts.push("i.type_id_1<>1".to_string());
        }
    }
    // Filters：先按当前用户 userdata 建 vod_id 集合，再下推到 SQL。
    let wanted: HashSet<&str> = p.filters.iter().map(|s| s.as_str()).collect();
    let mut include: Option<HashSet<i64>> = None;
    let mut add_include = |set: HashSet<i64>| {
        include = Some(match include.take() {
            None => set,
            Some(cur) => cur.intersection(&set).copied().collect(),
        });
    };
    if wanted.contains("IsFavorite") {
        add_include(store.flag_vod_ids(&p.uid, "IsFavorite"));
    }
    if wanted.contains("IsPlayed") {
        add_include(store.flag_vod_ids(&p.uid, "Played"));
    }
    if wanted.contains("IsResumable") {
        add_include(store.flag_vod_ids(&p.uid, "IsResumable"));
    }
    if wanted.contains("IsPlayed") && wanted.contains("IsUnplayed") {
        return (Vec::new(), 0);
    }
    if let Some(inc) = &include {
        if inc.is_empty() {
            return (Vec::new(), 0);
        }
        let ids: Vec<i64> = inc.iter().copied().collect();
        let ph = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        where_parts.push(format!("i.vod_id IN ({})", ph));
        for id in ids {
            args.push(json!(id));
        }
    }
    if wanted.contains("IsUnplayed") {
        let played = store.flag_vod_ids(&p.uid, "Played");
        if !played.is_empty() {
            let ids: Vec<i64> = played.into_iter().collect();
            let ph = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
            where_parts.push(format!("i.vod_id NOT IN ({})", ph));
            for id in ids {
                args.push(json!(id));
            }
        }
    }
    // 画质屏蔽
    let min_w = quality::min_width(db);
    if quality::block_enabled(db) && min_w > 0 {
        where_parts.push(
"i.vod_id NOT IN (SELECT vod_id FROM quality WHERE width > 0 AND eff_width <? AND keep=0)"
.to_string(),
);
        args.push(json!(min_w));
    }
    let clause = if where_parts.is_empty() {
        String::new()
    } else {
        format!("WHERE {}", where_parts.join(" AND "))
    };
    let order = order_clause(&p.sort_by, &p.sort_order);

    if !has_tv_matches(db) {
        let plain = clause.replace("i.", "");
        let owned = to_sql_params(&args);
        let mut refs = sql_refs(&owned);
        let limit_p = SqlParam::I64(limit);
        let start_p = SqlParam::I64(start);
        refs.push(&limit_p);
        refs.push(&start_p);
        let list = {
            let conn = db.lock();
            let mut stmt = match conn.prepare(&format!(
                "SELECT json, first_seen_at FROM items {} ORDER BY {} LIMIT? OFFSET?",
                plain, order
            )) {
                Ok(s) => s,
                Err(_) => return (Vec::new(), 0),
            };
            match stmt
                .query_map(&refs[..], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
                })
                .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
            {
                Ok(rows) => rows.into_iter().map(|(j, f)| row_to_vod(&j, f)).collect(),
                Err(_) => Vec::new(),
            }
        };
        let total = local_count(db, cache, &plain, &args);
        return (list, total);
    }
    // 合并路径：先按查询命中的候选集合并同库同 TMDB 的多季，再分页。
    let filtered = format!(
        "SELECT i.vod_id,
CASE WHEN m.media_type='tv' AND m.tmdb_id IS NOT NULL
THEN 'tv:' || COALESCE(i.type_id_1, 0) || ':' || m.tmdb_id
ELSE 'vod:' || i.vod_id END AS merge_key,
CASE WHEN m.media_type='tv' AND m.tmdb_id IS NOT NULL
THEN CASE WHEN COALESCE(m.season, 0) > 0 THEN m.season ELSE 1 END
ELSE 0 END AS merge_season
FROM items i LEFT JOIN tmdb_matches m ON m.vod_id=i.vod_id {}",
        clause
    );
    let total_key = format!(
        "merged:{}:{}",
        clause,
        serde_json::to_string(&args).unwrap_or_default()
    );
    let total = match cache.get(&total_key) {
        Some(t) => t,
        None => {
            let owned = to_sql_params(&args);
            let refs = sql_refs(&owned);
            let t = {
                let conn = db.lock();
                conn.query_row(
                    &format!(
                        "WITH filtered AS ({}) SELECT COUNT(DISTINCT merge_key) c FROM filtered",
                        filtered
                    ),
                    &refs[..],
                    |r| r.get::<_, i64>(0),
                )
                .unwrap_or(0)
            };
            cache.put(total_key, t);
            t
        }
    };
    let list = {
        let owned = to_sql_params(&args);
        let mut refs = sql_refs(&owned);
        let limit_p = SqlParam::I64(limit);
        let start_p = SqlParam::I64(start);
        refs.push(&limit_p);
        refs.push(&start_p);
        let conn = db.lock();
        let mut stmt = match conn.prepare(&format!(
            "WITH filtered AS ({}),
ranked AS (
SELECT vod_id, ROW_NUMBER() OVER (PARTITION BY merge_key ORDER BY merge_season ASC, vod_id ASC) rn
FROM filtered
)
SELECT json, first_seen_at FROM items
WHERE vod_id IN (SELECT vod_id FROM ranked WHERE rn=1)
ORDER BY {} LIMIT? OFFSET?",
            filtered, order
        )) {
            Ok(s) => s,
            Err(_) => return (Vec::new(), 0),
        };
        let qres = stmt
            .query_map(&refs[..], |r| {
                Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
            })
            .and_then(|rows| rows.collect::<Result<Vec<_>, _>>());
        match qres {
            Ok(rows) => rows.into_iter().map(|(j, f)| row_to_vod(&j, f)).collect(),
            Err(_) => Vec::new(),
        }
    };
    (list, total)
}

pub fn latest_local(db: &Db, lib_type: Option<i32>, limit: i64) -> Vec<Vod> {
    let min_w = quality::min_width(db);
    let blocking = quality::block_enabled(db) && min_w > 0;
    let qf = if blocking {
        " AND vod_id NOT IN (SELECT vod_id FROM quality WHERE width > 0 AND eff_width <? AND keep=0)"
    } else {
        ""
    };
    let conn = db.lock();
    let (sql, params): (String, Vec<SqlParam>) = match lib_type {
        Some(t) => {
            let mut ps = vec![SqlParam::I64(t as i64)];
            if blocking {
                ps.push(SqlParam::I64(min_w));
            }
            ps.push(SqlParam::I64(limit));
            (
format!(
"SELECT json, first_seen_at FROM items WHERE type_id_1=?{} ORDER BY first_seen_at DESC, vod_time_add DESC LIMIT?",
qf
),
ps,
)
        }
        None => {
            let mut ps = Vec::new();
            if blocking {
                ps.push(SqlParam::I64(min_w));
            }
            ps.push(SqlParam::I64(limit));
            (
format!(
"SELECT json, first_seen_at FROM items WHERE 1=1{} ORDER BY first_seen_at DESC, vod_time_add DESC LIMIT?",
qf
),
ps,
)
        }
    };
    let mut stmt = match conn.prepare(&sql) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let refs = sql_refs(&params);
    match stmt
        .query_map(&refs[..], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })
        .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
    {
        Ok(rows) => rows.into_iter().map(|(j, f)| row_to_vod(&j, f)).collect(),
        Err(_) => Vec::new(),
    }
}

pub fn total_count(db: &Db) -> i64 {
    db.lock()
        .query_row("SELECT COUNT(*) FROM items", [], |r| r.get::<_, i64>(0))
        .unwrap_or(0)
}

pub fn genre_count(db: &Db, type_id: i32) -> i64 {
    db.lock()
        .query_row(
            "SELECT COUNT(*) FROM items WHERE type_id=?1",
            [type_id],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0)
}

pub fn all_libs_complete(db: &Db, cfg: &SourceConfig) -> bool {
    cfg.libraries.iter().all(|l| lib_complete(db, l.type_id))
}

/// 本地库是否已可服务该范围（哪怕全量同步还在跑）：有行就用本地，
/// 什么都没有时才回退直播源站。
pub fn local_ready_for(
    db: &Db,
    cfg: &SourceConfig,
    lib_type: Option<i32>,
    genre_type: Option<i32>,
) -> bool {
    if let Some(g) = genre_type {
        let parent = cfg.fallback_parent_types.get(&g).copied();
        if let Some(p) = parent {
            if lib_complete(db, p) {
                return true;
            }
        }
        return genre_count(db, g) > 0;
    }
    if let Some(t) = lib_type {
        return lib_complete(db, t) || lib_count(db, t) > 0;
    }
    all_libs_complete(db, cfg) || total_count(db) > 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::source::SourceConfig;

    fn test_cfg() -> SourceConfig {
        SourceConfig::from_json(&serde_json::json!({
        "libraries": [
        { "type": 1, "name": "电影", "collection": "movies", "tmdb": true},
        { "type": 2, "name": "连续剧", "collection": "tvshows", "tmdb": true}
        ],
        "subgenres": {}
        }))
    }

    fn seed(db: &Db) {
        let conn = db.lock();
        for (id, t1, name, sub, year, time) in [
            (1i64, 1i64, "速度与激情", "", 2023i64, "2026-12-30 10:00:00"),
            (2, 2, "超级飞侠", "第十七季", 2024, "2026-12-30 11:00:00"),
            (3, 2, "超级飞侠", "第十八季", 2025, "2026-12-30 12:00:00"),
            (
                4,
                1,
                "碟形世界：魔法的色彩",
                "",
                2024,
                "2026-12-29 09:00:00",
            ),
        ] {
            let json = serde_json::json!({
            "vod_id": id, "vod_name": name, "vod_sub": sub, "type_id": t1, "type_id_1": t1,
            "vod_year": year.to_string(), "vod_time": time, "vod_time_add": 1700000000
            })
            .to_string();
            conn.execute(
"INSERT INTO items(vod_id,type_id,type_id_1,name,sub,year,vod_time,vod_time_add,first_seen_at,json,score,play_hash) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,NULL,'')",
rusqlite::params![id, t1, t1, name, sub, year, time, 1700000000i64, 1700000000000i64, json],
)
.unwrap();
        }
        // 超级飞侠两季同属 TMDB 71026
        conn.execute(
"INSERT INTO tmdb_matches(vod_id,tmdb_id,media_type,season,source,title,year,matched_at) VALUES(2,71026,'tv',17,'auto','超级飞侠',2024,1700000000000)",
[],
)
.unwrap();
        conn.execute(
"INSERT INTO tmdb_matches(vod_id,tmdb_id,media_type,season,source,title,year,matched_at) VALUES(3,71026,'tv',18,'auto','超级飞侠',2025,1700000000000)",
[],
)
.unwrap();
    }

    #[test]
    fn order_clause_whitelist() {
        assert!(order_clause("SortName", "Ascending").starts_with("name COLLATE NOCASE ASC"));
        assert_eq!(order_clause("bogus", ""), "vod_time DESC, vod_id DESC");
        assert_eq!(order_clause("Random", ""), "RANDOM()");
        assert!(order_clause("ProductionYear", "Descending").starts_with("COALESCE(year, 0) DESC"));
    }

    #[test]
    fn search_tokenizes_and_merges_seasons() {
        let db = Db::open_memory();
        seed(&db);
        let store = UserStore::new();
        let cfg = test_cfg();
        let cache = CountCache::default();
        // “速度 与激情”分词 AND
        let (list, total) = query_local(
            &db,
            &store,
            &cfg,
            &cache,
            &QueryParams {
                search: "速度 与激情".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(total, 1);
        assert_eq!(list[0].vod_id, Some(1));
        // 连续剧库：两季合并成一组，总数 1，代表是季号小的那季（S17）
        let (list, total) = query_local(
            &db,
            &store,
            &cfg,
            &cache,
            &QueryParams {
                lib_type: Some(2),
                ..Default::default()
            },
        );
        assert_eq!(total, 1);
        assert_eq!(list.len(), 1);
        assert_eq!(list[0].vod_id, Some(2));
        // 按年过滤
        let (_, total) = query_local(
            &db,
            &store,
            &cfg,
            &cache,
            &QueryParams {
                year: "2024".to_string(),
                ..Default::default()
            },
        );
        assert_eq!(total, 2);
    }

    #[test]
    fn quality_block_filters_list() {
        let db = Db::open_memory();
        seed(&db);
        let store = UserStore::new();
        let cfg = test_cfg();
        let cache = CountCache::default();
        db.lock()
.execute(
"INSERT INTO quality(vod_id,width,height,eff_width,probed_at,keep) VALUES(1,1280,720,1280,1700000000000,0)",
[],
)
.unwrap();
        let (list, total) = query_local(
            &db,
            &store,
            &cfg,
            &cache,
            &QueryParams {
                lib_type: Some(1),
                ..Default::default()
            },
        );
        assert_eq!(total, 1);
        assert_eq!(list[0].vod_id, Some(4));
        // 关掉开关后又回来
        crate::db::meta_set(&db, "quality_block_enabled", "0").unwrap();
        let (_, total) = query_local(
            &db,
            &store,
            &cfg,
            &cache,
            &QueryParams {
                lib_type: Some(1),
                ..Default::default()
            },
        );
        assert_eq!(total, 2);
    }

    #[test]
    fn latest_local_orders_by_first_seen() {
        let db = Db::open_memory();
        seed(&db);
        let v = latest_local(&db, Some(2), 10);
        assert_eq!(v.len(), 2);
        assert_eq!(v[0].vod_id, Some(3));
    }
}
