//! 同步：对标 Node 版 `06-sync.js`。
//!
//! - `upsert_page`：粤语跳过入库、first_seen 按模式取源站 `vod_time_add` 或当前时间、
//!   变了才更新（同时失效 `detail_cache`）、`full_seen` 记录本轮见过的条目。
//! - `sync_lib_full`：分页全量扫描，断点续跑（`full_next_page_*`），空页 3 次
//!   才跳过，扫完对账删除源站已下架的条目。
//! - `sync_lib_incremental`：按 `watermark_*` 只拉新页，超 `SYNC_MAX_PAGES`
//!   时保存续跑页码下一轮继续。
//! - `run_sync`：按库编排（未完成全量的库走全量，其余走增量），失败的库不影响
//!   其他库；收尾清 `detail_cache`（只留 1 天）与过期会话。
//! - 日期一律用服务器本地时间（与 Node 版 `new Date()` 一致）。

use crate::db::{self, Db};
use crate::matcher::normalize::clean;
use crate::source::{
    parent_type_of, SourceClient, SourceConfig, Vod, DEFAULT_ATTEMPTS, DEFAULT_TIMEOUT,
};
use chrono::{Local, NaiveDateTime, TimeZone};
use rusqlite::OptionalExtension;
use serde::Serialize;
use serde_json::Value;
use sha1::Digest;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

/// `detail_cache` 只留最近 1 天（Node 1.0.25 由 7 天改成 1 天）。
pub const DETAIL_CACHE_KEEP_MS: i64 = 86_400_000;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

/// 同步选项：环境变量与 Node 版 `00-config.js` 同名同默认值。
#[derive(Debug, Clone)]
pub struct SyncOptions {
    /// 并发拉页数（`SYNC_CONCURRENCY`，默认 4，1–16）。
    pub concurrency: usize,
    /// 增量回溯重叠分钟（`SYNC_OVERLAP_MIN`，默认 60）。
    pub overlap_min: i64,
    /// 每库每轮增量最多拉的页数（`SYNC_MAX_PAGES`，默认 50）。
    pub max_pages: usize,
    /// 全量重扫间隔小时（`SYNC_FULL_INTERVAL_HOURS`，默认 168；0 = 永不重扫）。
    pub full_interval_hours: i64,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            concurrency: 4,
            overlap_min: 60,
            max_pages: 50,
            full_interval_hours: 168,
        }
    }
}

impl SyncOptions {
    pub fn from_env() -> Self {
        let d = Self::default();
        let env_i64 = |name: &str| std::env::var(name).ok().and_then(|v| v.parse().ok());
        Self {
            concurrency: env_i64("SYNC_CONCURRENCY")
                .map(|v: i64| v.clamp(1, 16) as usize)
                .unwrap_or(d.concurrency),
            overlap_min: env_i64("SYNC_OVERLAP_MIN")
                .map(|v| v.max(0))
                .unwrap_or(d.overlap_min),
            max_pages: env_i64("SYNC_MAX_PAGES")
                .map(|v| v.max(1) as usize)
                .unwrap_or(d.max_pages),
            full_interval_hours: env_i64("SYNC_FULL_INTERVAL_HOURS")
                .map(|v| v.max(0))
                .unwrap_or(d.full_interval_hours),
        }
    }
}

/// 运行期同步状态（内存态，重启后从 meta 恢复检查点）。
#[derive(Debug, Default)]
pub struct SyncState {
    pub running: bool,
    pub started_at: Option<String>,
    pub last_finished_at: Option<String>,
    pub last_stats: Option<Value>,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct SyncStats {
    pub added: i64,
    pub updated: i64,
    pub unchanged: i64,
    pub skipped: i64,
    pub pages: i64,
    pub deleted: i64,
}

impl SyncStats {
    pub fn add(&mut self, b: &SyncStats) {
        self.added += b.added;
        self.updated += b.updated;
        self.unchanged += b.unchanged;
        self.skipped += b.skipped;
        self.pages += b.pages;
    }
}

/// 要同步的库：`SYNC_ONLY_TYPES` 指定时只同步这些，否则全部。
pub fn sync_libs(cfg: &SourceConfig) -> Vec<crate::source::Library> {
    let only: Vec<i32> = std::env::var("SYNC_ONLY_TYPES")
        .unwrap_or_default()
        .split(',')
        .filter_map(|s| s.trim().parse().ok())
        .collect();
    if only.is_empty() {
        cfg.libraries.clone()
    } else {
        cfg.libraries
            .iter()
            .filter(|l| only.contains(&l.type_id))
            .cloned()
            .collect()
    }
}

pub fn lib_complete(db: &Db, type_id: i32) -> bool {
    db::meta_get(db, &format!("full_done_{}", type_id)).as_deref() == Some("1")
}

pub fn lib_count(db: &Db, type_id: i32) -> i64 {
    let conn = db.lock();
    conn.query_row(
        "SELECT COUNT(*) FROM items WHERE type_id_1=?1",
        [type_id],
        |r| r.get(0),
    )
    .unwrap_or(0)
}

/// 删除 `detail_cache` 里超过 1 天的条目，返回删除行数。
pub fn prune_detail_cache(db: &Db, now: i64) -> i64 {
    db.lock()
        .execute(
            "DELETE FROM detail_cache WHERE fetched_at<?1",
            [now - DETAIL_CACHE_KEEP_MS],
        )
        .unwrap_or(0) as i64
}

/// 本地日期 `YYYY-MM-DD`，`days_ago` 天前。
pub fn today_key(days_ago: i64) -> String {
    (Local::now().date_naive() - chrono::Duration::days(days_ago))
        .format("%Y-%m-%d")
        .to_string()
}

fn today_start_ms() -> i64 {
    let naive = Local::now().date_naive().and_hms_opt(0, 0, 0).unwrap();
    Local
        .from_local_datetime(&naive)
        .single()
        .map(|d| d.timestamp_millis())
        .unwrap_or(0)
}

fn local_datetime_str() -> String {
    Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

/// 解析 `YYYY-MM-DD HH:mm:ss`（本地时间）为毫秒时间戳。
pub fn parse_local_datetime_ms(s: &str) -> Option<i64> {
    NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M:%S")
        .ok()
        .and_then(|n| Local.from_local_datetime(&n).single())
        .map(|d| d.timestamp_millis())
}

#[derive(Debug, Clone, Serialize)]
pub struct TodayStats {
    pub date: String,
    pub added: i64,
    pub updated: i64,
}

impl TodayStats {
    pub fn synced(&self) -> i64 {
        self.added + self.updated
    }
}

/// 今日同步统计：优先读 meta 累计（`sync_day_YYYY-MM-DD`），没有时回退查
/// `first_seen_at` 落在今天的条数。
pub fn today_sync_stats(db: &Db) -> TodayStats {
    let date = today_key(0);
    if let Some(raw) = db::meta_get(db, &format!("sync_day_{}", date)) {
        if let Ok(s) = serde_json::from_str::<Value>(&raw) {
            return TodayStats {
                date,
                added: s["added"].as_i64().unwrap_or(0),
                updated: s["updated"].as_i64().unwrap_or(0),
            };
        }
    }
    let added = db
        .lock()
        .query_row(
            "SELECT COUNT(*) FROM items WHERE first_seen_at>=?1",
            [today_start_ms()],
            |r| r.get::<_, i64>(0),
        )
        .unwrap_or(0);
    TodayStats {
        date,
        added,
        updated: 0,
    }
}

/// 把本轮新增/更新数累计进今天的 meta（只留最近 7 天）。
pub fn record_today_sync(db: &Db, total: &SyncStats) {
    let key = format!("sync_day_{}", today_key(0));
    let mut added = 0i64;
    let mut updated = 0i64;
    let mut runs = 0i64;
    let mut existed = false;
    if let Some(raw) = db::meta_get(db, &key) {
        if let Ok(s) = serde_json::from_str::<Value>(&raw) {
            added = s["added"].as_i64().unwrap_or(0);
            updated = s["updated"].as_i64().unwrap_or(0);
            runs = s["runs"].as_i64().unwrap_or(0);
            existed = true;
        }
    }
    if !existed {
        // 当天第一次记录：先用库里 first_seen_at 落在今天的条数打底
        // （覆盖本版上线前今天已同步的），再只加更新数，避免新增重复算
        added = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM items WHERE first_seen_at>=?1",
                [today_start_ms()],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(0);
        updated += total.updated;
    } else {
        added += total.added;
        updated += total.updated;
    }
    runs += 1;
    let _ = db::meta_set(
        db,
        &key,
        &serde_json::json!({ "added": added, "updated": updated, "runs": runs }).to_string(),
    );
    for i in 7..=30 {
        let _ = db::meta_del(db, &format!("sync_day_{}", today_key(i)));
    }
}

/// 存进 `items.json` 的字段白名单（Node 版 `03-users.js` 的 `KEEP`），
/// 按白名单顺序输出；不含 `vod_play_from` / `vod_play_url`（播放地址
/// 另外走详情接口现取，不进库）。
pub const KEEP: &[&str] = &[
    "vod_id",
    "vod_name",
    "vod_sub",
    "vod_en",
    "type_id",
    "type_id_1",
    "type_name",
    "vod_time",
    "vod_time_add",
    "vod_year",
    "vod_pubdate",
    "vod_score",
    "vod_class",
    "vod_actor",
    "vod_director",
    "vod_area",
    "vod_lang",
    "vod_pic",
    "vod_pic_slide",
    "vod_douban_id",
    "vod_isend",
    "vod_remarks",
    "vod_total",
    "vod_serial",
    "vod_blurb",
];

pub fn trim_vod(v: &Value) -> Value {
    let mut map = serde_json::Map::new();
    if let Some(obj) = v.as_object() {
        for k in KEEP {
            if let Some(val) = obj.get(*k) {
                map.insert((*k).to_string(), val.clone());
            }
        }
    }
    Value::Object(map)
}

/// 播放地址的 SHA-1（用于判断播放源是否变了）。
pub fn play_hash_of(v: &Value) -> String {
    let url = v.get("vod_play_url").and_then(|x| x.as_str()).unwrap_or("");
    let mut h = sha1::Sha1::new();
    sha1::Digest::update(&mut h, url.as_bytes());
    hex(&h.finalize())
}

/// `Number(x)`：数字或数字字符串 → 值；空/缺失/非数字 → None（0 也算 None，
/// 对应 Node 版 `Number(...) || null`）。
fn num_or_null(v: &Value) -> Option<i64> {
    match v {
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Value::String(s) => s.trim().parse::<i64>().ok(),
        _ => None,
    }
    .filter(|n| *n != 0)
}

fn num_f64_or_null(v: &Value) -> Option<f64> {
    let n = match v {
        Value::Number(n) => n.as_f64(),
        Value::String(s) => s.trim().parse::<f64>().ok(),
        _ => None,
    }?;
    if n == 0.0 || !n.is_finite() {
        None
    } else {
        Some(n)
    }
}

fn str_of(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        Value::Number(n) => n.to_string(),
        Value::Bool(b) => b.to_string(),
        _ => String::new(),
    }
}

/// 年份：取 `vod_year` 前 4 个字符转数字，0 或转不出 → None。
fn year_of_vod(v: &Value) -> Option<i64> {
    let s = str_of(&v["vod_year"]);
    let first4: String = s.chars().take(4).collect();
    first4.trim().parse::<i64>().ok().filter(|n| *n != 0)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FirstSeenMode {
    /// 全量：first_seen 取源站 `vod_time_add`（秒→毫秒），没有时取当前时间。
    Source,
    /// 增量：新入库的 first_seen 取当前时间。
    Now,
}

/// 把一页源站条目写进库（一个事务）。`scan_lib_type` 给定时，见过的条目
/// 记进 `full_seen`（供全量扫完对账删除用）。
pub fn upsert_page(
    db: &Db,
    list: &[Value],
    mode: FirstSeenMode,
    scan_lib_type: Option<i32>,
    cfg: &SourceConfig,
) -> anyhow::Result<SyncStats> {
    let mut conn = db.lock();
    let mut stats = SyncStats::default();
    let tx = conn.transaction()?;
    let r: anyhow::Result<()> = (|| {
        let mut sel = tx.prepare("SELECT vod_time, json, play_hash FROM items WHERE vod_id=?1")?;
        let mut ins = tx.prepare(
            "INSERT INTO items(vod_id,type_id,type_id_1,name,sub,year,vod_time,vod_time_add,first_seen_at,json,score,play_hash) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11,?12)",
        )?;
        let mut upd = tx.prepare(
            "UPDATE items SET type_id=?1,type_id_1=?2,name=?3,sub=?4,year=?5,vod_time=?6,vod_time_add=?7,json=?8,score=?9,play_hash=?10 WHERE vod_id=?11",
        )?;
        let mut seen_ins = if scan_lib_type.is_some() {
            Some(tx.prepare("INSERT OR IGNORE INTO full_seen(lib_type,vod_id) VALUES(?1,?2)")?)
        } else {
            None
        };
        let mut del_detail = tx.prepare("DELETE FROM detail_cache WHERE vod_id=?1")?;
        for v in list {
            let Some(id) = num_or_null(&v["vod_id"]) else {
                continue;
            };
            // 2026-12-26 用户决定屏蔽粤语：同步时跳过，不入库
            if v.get("vod_lang")
                .and_then(|x| x.as_str())
                .unwrap_or("")
                .contains("粤语")
            {
                stats.skipped += 1;
                continue;
            }
            let vod: Vod = serde_json::from_value(v.clone()).unwrap_or_default();
            let parent = parent_type_of(&vod, cfg);
            let year = year_of_vod(v);
            let score = num_f64_or_null(&v["vod_score"]);
            let json = serde_json::to_string(&trim_vod(v))?;
            let play_hash = play_hash_of(v);
            if let Some(seen) = seen_ins.as_mut() {
                seen.execute(rusqlite::params![scan_lib_type.unwrap(), id])?;
            }
            let old = sel
                .query_row([id], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, Option<String>>(2)?,
                    ))
                })
                .optional()?;
            match old {
                None => {
                    let first_seen = match mode {
                        FirstSeenMode::Source => {
                            let add = num_or_null(&v["vod_time_add"]).unwrap_or(0);
                            if add > 0 {
                                add * 1000
                            } else {
                                now_ms()
                            }
                        }
                        FirstSeenMode::Now => now_ms(),
                    };
                    ins.execute(rusqlite::params![
                        id,
                        num_or_null(&v["type_id"]),
                        parent,
                        clean(vod.vod_name.as_deref()),
                        clean(vod.vod_sub.as_deref()),
                        year,
                        str_of(&v["vod_time"]),
                        num_or_null(&v["vod_time_add"]),
                        first_seen,
                        json,
                        score,
                        play_hash,
                    ])?;
                    stats.added += 1;
                }
                Some((old_time, old_json, old_hash)) => {
                    if old_time != str_of(&v["vod_time"])
                        || old_json != json
                        || old_hash.unwrap_or_default() != play_hash
                    {
                        upd.execute(rusqlite::params![
                            num_or_null(&v["type_id"]),
                            parent,
                            clean(vod.vod_name.as_deref()),
                            clean(vod.vod_sub.as_deref()),
                            year,
                            str_of(&v["vod_time"]),
                            num_or_null(&v["vod_time_add"]),
                            json,
                            score,
                            play_hash,
                            id,
                        ])?;
                        // 元数据或播放地址可能变化，失效缓存
                        del_detail.execute([id])?;
                        stats.updated += 1;
                    } else {
                        stats.unchanged += 1;
                    }
                }
            }
        }
        Ok(())
    })();
    match r {
        Ok(()) => {
            tx.commit()?;
            Ok(stats)
        }
        Err(e) => Err(e),
    }
}

/// 删除本轮全量扫描没见过的条目（源站已下架），级联清详情缓存、匹配、
/// 失败记录与用户数据；`on_delete` 供调用方清理内存态（tmdb 映射等）。
/// 扫描期间刚更新的条目会跳到第 1 页而没被 seen，用本轮开始时间守住。
pub fn delete_missing_for_lib(
    db: &Db,
    lib_type: i32,
    on_delete: &mut (dyn FnMut(i64) + Send),
) -> anyhow::Result<i64> {
    // 先读 meta（会加锁），再拿连接锁做查询与事务——顺序反了会自死锁。
    let started_at =
        db::meta_get(db, &format!("full_scan_started_{}", lib_type)).unwrap_or_default();
    let mut conn = db.lock();
    let gone: Vec<i64> = {
        let mut stmt = conn.prepare(
            "SELECT vod_id FROM items WHERE type_id_1=?1 \
             AND (?2 = '' OR vod_time IS NULL OR vod_time < ?3) \
             AND NOT EXISTS (SELECT 1 FROM full_seen s WHERE s.lib_type=?4 AND s.vod_id=items.vod_id)",
        )?;
        let rows = stmt.query_map(
            rusqlite::params![lib_type, started_at, started_at, lib_type],
            |r| r.get(0),
        )?;
        rows.filter_map(|r| r.ok()).collect()
    };
    if gone.is_empty() {
        return Ok(0);
    }
    let tx = conn.transaction()?;
    let r: anyhow::Result<()> = (|| {
        let mut del_item = tx.prepare("DELETE FROM items WHERE vod_id=?1")?;
        let mut del_detail = tx.prepare("DELETE FROM detail_cache WHERE vod_id=?1")?;
        let mut del_match = tx.prepare("DELETE FROM tmdb_matches WHERE vod_id=?1")?;
        let mut del_failed = tx.prepare("DELETE FROM tmdb_failed WHERE vod_id=?1")?;
        let mut del_ud =
            tx.prepare("DELETE FROM userdata WHERE item_id=?1 OR item_id=?2 OR item_id LIKE ?3")?;
        for id in &gone {
            del_item.execute([id])?;
            del_detail.execute([id])?;
            del_match.execute([id])?;
            del_failed.execute([id])?;
            del_ud.execute(rusqlite::params![
                format!("czzy-vod-{}", id),
                format!("czzy-season-{}", id),
                format!("czzy-ep-{}-%", id),
            ])?;
            on_delete(*id);
        }
        Ok(())
    })();
    match r {
        Ok(()) => {
            tx.commit()?;
            Ok(gone.len() as i64)
        }
        Err(e) => Err(e),
    }
}

fn pagecount_of(data: &Value, fallback: i64) -> i64 {
    match num_or_null(&data["pagecount"]) {
        Some(p) => p,
        None => fallback,
    }
}

fn list_of(data: &Value) -> Vec<Value> {
    data.get("list")
        .and_then(|l| l.as_array())
        .cloned()
        .unwrap_or_default()
}

/// 一个库的全量扫描：从检查点续跑，`SYNC_CONCURRENCY` 页并发拉取。
pub async fn sync_lib_full(
    client: &SourceClient,
    db: &Db,
    lib: &crate::source::Library,
    cfg: &SourceConfig,
    opts: &SyncOptions,
    on_delete: &mut (dyn FnMut(i64) + Send),
) -> anyhow::Result<SyncStats> {
    let mut stats = SyncStats::default();
    let mut page = db::meta_get(db, &format!("full_next_page_{}", lib.type_id))
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(1)
        .max(1);
    // meta 里 0/缺失 = 无限（Node 版的 Infinity）
    let mut pagecount = db::meta_get(db, &format!("full_pagecount_{}", lib.type_id))
        .and_then(|s| s.parse::<i64>().ok())
        .filter(|p| *p > 0)
        .unwrap_or(i64::MAX);
    let was_active =
        db::meta_get(db, &format!("full_scan_active_{}", lib.type_id)).as_deref() == Some("1");
    if page == 1 {
        let _ = db::meta_del(db, &format!("full_gap_{}", lib.type_id));
    }
    let mut reconcile = (page == 1 || was_active)
        && db::meta_get(db, &format!("full_gap_{}", lib.type_id)).as_deref() != Some("1");
    if page == 1 {
        db.lock()
            .execute("DELETE FROM full_seen WHERE lib_type=?1", [lib.type_id])?;
        db::meta_set(
            db,
            &format!("full_scan_started_{}", lib.type_id),
            &local_datetime_str(),
        )?;
    }
    db::meta_set(db, &format!("full_scan_active_{}", lib.type_id), "1")?;
    let t0 = Instant::now();
    let mut saw_data = false;
    let mut empty_seen = false;
    while page <= pagecount {
        let mut batch: Vec<i64> = Vec::new();
        for i in 0..opts.concurrency as i64 {
            if page + i <= pagecount {
                batch.push(page + i);
            }
        }
        if batch.is_empty() {
            break;
        }
        let field_sets: Vec<Vec<(String, String)>> = batch
            .iter()
            .map(|pg| {
                vec![
                    ("ac".to_string(), "videolist".to_string()),
                    ("t".to_string(), lib.type_id.to_string()),
                    ("pg".to_string(), pg.to_string()),
                ]
            })
            .collect();
        let results = futures::future::join_all(field_sets.iter().map(|fields| {
            client.czzy(
                fields.clone(),
                Duration::ZERO,
                DEFAULT_TIMEOUT,
                DEFAULT_ATTEMPTS,
            )
        }))
        .await;
        let mut datas = Vec::with_capacity(results.len());
        for d in results {
            datas.push(d?);
        }
        // 页数范围内返回空页视为源站异常：不推进检查点，下轮重抓；
        // 连续 3 轮仍为空才跳过，并放弃本轮删除对账
        let gap = datas
            .iter()
            .enumerate()
            .find(|(i, d)| list_of(d).is_empty() && batch[*i] <= pagecount_of(d, pagecount));
        if let Some((gap_i, _)) = gap {
            let tries = db::meta_get(db, &format!("full_empty_tries_{}", lib.type_id))
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0)
                + 1;
            db::meta_set(
                db,
                &format!("full_empty_tries_{}", lib.type_id),
                &tries.to_string(),
            )?;
            if tries < 3 {
                return Err(anyhow::anyhow!(
                    "第 {} 页返回空列表，下轮重试",
                    batch[gap_i]
                ));
            }
            db::meta_set(db, &format!("full_gap_{}", lib.type_id), "1")?;
            reconcile = false;
        }
        let _ = db::meta_del(db, &format!("full_empty_tries_{}", lib.type_id));
        for data in &datas {
            pagecount = pagecount_of(data, pagecount);
            let list = list_of(data);
            if list.is_empty() {
                empty_seen = true;
            } else {
                saw_data = true;
            }
            let st = upsert_page(
                db,
                &list,
                FirstSeenMode::Source,
                if reconcile { Some(lib.type_id) } else { None },
                cfg,
            )?;
            stats.add(&st);
            stats.pages += 1;
        }
        page += batch.len() as i64;
        tokio::task::yield_now().await;
        db::meta_set(
            db,
            &format!("full_next_page_{}", lib.type_id),
            &page.to_string(),
        )?;
        let pagecount_str = if pagecount == i64::MAX {
            "0".to_string()
        } else {
            pagecount.to_string()
        };
        db::meta_set(
            db,
            &format!("full_pagecount_{}", lib.type_id),
            &pagecount_str,
        )?;
        if stats.pages % 100 < opts.concurrency as i64 {
            eprintln!(
                "[sync] full {} page {}/{} added={} updated={} {}s",
                lib.name,
                page.min(pagecount),
                if pagecount == i64::MAX { 0 } else { pagecount },
                stats.added,
                stats.updated,
                t0.elapsed().as_secs()
            );
        }
        if gap.is_none() && datas.iter().any(|d| list_of(d).is_empty()) {
            break;
        }
    }
    let finished = page > pagecount || (empty_seen && pagecount == i64::MAX);
    if finished && reconcile && saw_data {
        stats.deleted = delete_missing_for_lib(db, lib.type_id, on_delete)?;
    }
    if finished {
        db::meta_set(db, &format!("full_done_{}", lib.type_id), "1")?;
        db::meta_set(db, &format!("full_next_page_{}", lib.type_id), "1")?;
        db::meta_set(db, &format!("full_scan_active_{}", lib.type_id), "0")?;
        db.lock()
            .execute("DELETE FROM full_seen WHERE lib_type=?1", [lib.type_id])?;
        let wm: Option<Option<String>> = db
            .lock()
            .query_row(
                "SELECT MAX(vod_time) FROM items WHERE type_id_1=?1",
                [lib.type_id],
                |r| r.get(0),
            )
            .ok();
        if let Some(Some(wm)) = wm {
            db::meta_set(db, &format!("watermark_{}", lib.type_id), &wm)?;
        }
        // 全量扫描结束后清掉旧的增量续跑状态
        for k in ["inc_resume_page_", "inc_resume_cutoff_", "inc_resume_max_"] {
            let _ = db::meta_del(db, &format!("{}{}", k, lib.type_id));
        }
    }
    Ok(stats)
}

/// 一个库的增量同步：按水位线只拉新页，超 `SYNC_MAX_PAGES` 时保存续跑状态。
pub async fn sync_lib_incremental(
    client: &SourceClient,
    db: &Db,
    lib: &crate::source::Library,
    cfg: &SourceConfig,
    opts: &SyncOptions,
) -> anyhow::Result<SyncStats> {
    let mut stats = SyncStats::default();
    let watermark = db::meta_get(db, &format!("watermark_{}", lib.type_id)).unwrap_or_default();
    let resume_page = db::meta_get(db, &format!("inc_resume_page_{}", lib.type_id))
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(0);
    let base_cutoff = if watermark.is_empty() {
        0
    } else {
        parse_local_datetime_ms(&watermark)
            .map(|ms| ms - opts.overlap_min * 60_000)
            .unwrap_or(0)
    };
    let cutoff_ms = if resume_page > 0 {
        db::meta_get(db, &format!("inc_resume_cutoff_{}", lib.type_id))
            .and_then(|s| s.parse::<i64>().ok())
            .unwrap_or(0)
    } else {
        base_cutoff
    };
    let mut max_seen = db::meta_get(db, &format!("inc_resume_max_{}", lib.type_id))
        .unwrap_or_else(|| watermark.clone());
    let mut pg = if resume_page > 0 { resume_page } else { 1 };
    let mut fetched = 0usize;
    let mut hit_cap = false;
    while fetched < opts.max_pages {
        let data = client
            .czzy(
                vec![
                    ("ac".to_string(), "videolist".to_string()),
                    ("t".to_string(), lib.type_id.to_string()),
                    ("pg".to_string(), pg.to_string()),
                ],
                Duration::ZERO,
                DEFAULT_TIMEOUT,
                DEFAULT_ATTEMPTS,
            )
            .await?;
        let list = list_of(&data);
        if list.is_empty() {
            break;
        }
        let st = upsert_page(db, &list, FirstSeenMode::Now, None, cfg)?;
        stats.add(&st);
        stats.pages += 1;
        fetched += 1;
        for v in &list {
            let t = str_of(&v["vod_time"]);
            if t > max_seen {
                max_seen = t;
            }
        }
        let oldest = str_of(&list[list.len() - 1]["vod_time"]);
        let oldest_ms = parse_local_datetime_ms(&oldest).unwrap_or(0);
        let page_count = num_or_null(&data["pagecount"]).unwrap_or(1).max(1);
        if (cutoff_ms != 0 && oldest_ms <= cutoff_ms) || pg >= page_count {
            break;
        }
        if fetched >= opts.max_pages {
            hit_cap = true;
            break;
        }
        pg += 1;
    }
    if hit_cap {
        db::meta_set(
            db,
            &format!("inc_resume_page_{}", lib.type_id),
            &(pg + 1).to_string(),
        )?;
        db::meta_set(
            db,
            &format!("inc_resume_cutoff_{}", lib.type_id),
            &cutoff_ms.to_string(),
        )?;
        db::meta_set(
            db,
            &format!("inc_resume_max_{}", lib.type_id),
            if max_seen.is_empty() {
                &watermark
            } else {
                &max_seen
            },
        )?;
    } else {
        if !max_seen.is_empty() {
            db::meta_set(db, &format!("watermark_{}", lib.type_id), &max_seen)?;
        }
        for k in ["inc_resume_page_", "inc_resume_cutoff_", "inc_resume_max_"] {
            let _ = db::meta_del(db, &format!("{}{}", k, lib.type_id));
        }
    }
    Ok(stats)
}

/// 一轮同步：未完成全量的库走全量，其余走增量；失败的库只记错误，不影响其他库。
/// `after` 在收尾清理前调用（Node 版的 `scheduleTmdbIncremental` 位置）。
pub async fn run_sync(
    client: &SourceClient,
    db: &Db,
    cfg: &SourceConfig,
    state: &mut SyncState,
    reason: &str,
    opts: &SyncOptions,
    on_delete: &mut (dyn FnMut(i64) + Send),
    after: impl FnOnce(),
) -> Value {
    if state.running {
        return state.last_stats.clone().unwrap_or(Value::Null);
    }
    state.running = true;
    state.started_at = Some(Local::now().to_rfc3339());
    let t0 = Instant::now();
    let libs = sync_libs(cfg);
    let mut total = SyncStats::default();
    let mut libraries = serde_json::Map::new();
    let mut errors: Vec<String> = Vec::new();
    let full_due = opts.full_interval_hours > 0
        && now_ms()
            - db::meta_get(db, "last_full_at")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0)
            > opts.full_interval_hours * 3_600_000;
    for lib in &libs {
        let complete = lib_complete(db, lib.type_id);
        let active =
            db::meta_get(db, &format!("full_scan_active_{}", lib.type_id)).as_deref() == Some("1");
        let result = if !complete || full_due || active {
            sync_lib_full(client, db, lib, cfg, opts, on_delete).await
        } else {
            sync_lib_incremental(client, db, lib, cfg, opts).await
        };
        match result {
            Ok(s) => {
                total.add(&s);
                libraries.insert(
                    lib.name.clone(),
                    serde_json::to_value(&s).unwrap_or(Value::Null),
                );
            }
            Err(e) => {
                eprintln!("[sync] {} failed: {} (checkpoints kept)", lib.name, e);
                errors.push(format!("{}：{}", lib.name, e));
            }
        }
    }
    let mut out = serde_json::json!({
        "reason": reason,
        "added": total.added,
        "updated": total.updated,
        "unchanged": total.unchanged,
        "pages": total.pages,
        "libraries": libraries,
    });
    if !errors.is_empty() {
        out["error"] = Value::String(errors.join("；"));
    }
    if full_due
        || (libs.iter().all(|l| lib_complete(db, l.type_id))
            && db::meta_get(db, "last_full_at").is_none())
    {
        let _ = db::meta_set(db, "last_full_at", &now_ms().to_string());
    }
    out["durationSec"] = Value::from(t0.elapsed().as_secs() as i64);
    if errors.len() < libs.len() {
        let _ = db::meta_set(db, "last_sync_at", &Local::now().to_rfc3339());
    }
    let _ = db::meta_set(db, "last_sync_stats", &out.to_string());
    record_today_sync(db, &total);
    state.last_stats = Some(out.clone());
    state.last_finished_at = Some(Local::now().to_rfc3339());
    state.running = false;
    after();
    let pruned = prune_detail_cache(db, now_ms());
    let _ = db
        .lock()
        .execute("DELETE FROM sessions WHERE expires_at<=?1", [now_ms()]);
    let _ = pruned;
    out
}

/// 面板用的同步状态。
pub fn sync_status(db: &Db, cfg: &SourceConfig, state: &SyncState, opts: &SyncOptions) -> Value {
    let mut libraries = serde_json::Map::new();
    for lib in &cfg.libraries {
        libraries.insert(
            lib.name.clone(),
            serde_json::json!({
                "type": lib.type_id,
                "count": lib_count(db, lib.type_id),
                "fullSyncDone": lib_complete(db, lib.type_id),
                "nextPage": db::meta_get(db, &format!("full_next_page_{}", lib.type_id))
                    .and_then(|s| s.parse::<i64>().ok()).unwrap_or(1),
                "pagecount": db::meta_get(db, &format!("full_pagecount_{}", lib.type_id))
                    .and_then(|s| s.parse::<i64>().ok()).filter(|p| *p > 0),
                "watermark": db::meta_get(db, &format!("watermark_{}", lib.type_id)),
            }),
        );
    }
    let mut last_stats = state.last_stats.clone();
    if last_stats.is_none() {
        if let Some(raw) = db::meta_get(db, "last_sync_stats") {
            last_stats = serde_json::from_str(&raw).ok();
        }
    }
    let today = today_sync_stats(db);
    let interval_min: u64 = std::env::var("SYNC_INTERVAL_MIN")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(30);
    serde_json::json!({
        "dbEnabled": true,
        "running": state.running,
        "startedAt": state.started_at,
        "lastSyncAt": db::meta_get(db, "last_sync_at"),
        "lastFinishedAt": state.last_finished_at,
        "intervalMin": interval_min,
        "overlapMin": opts.overlap_min,
        "maxPagesPerLibrary": opts.max_pages,
        "totalItems": db.lock().query_row("SELECT COUNT(*) FROM items", [], |r| r.get::<_, i64>(0)).unwrap_or(0),
        "today": { "date": today.date, "added": today.added, "updated": today.updated, "synced": today.synced() },
        "libraries": libraries,
        "lastStats": last_stats,
    })
}

/// 内存态共享数据：tmdb 映射与用户数据（`deleteMissingForLib` 的回调目标）。
#[derive(Default)]
pub struct SharedState {
    pub tmdb_deleted: Vec<i64>,
}

impl SharedState {
    pub fn on_delete(&mut self, vod_id: i64) {
        self.tmdb_deleted.push(vod_id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn mem_db() -> Db {
        Db::open_memory()
    }

    fn test_cfg() -> SourceConfig {
        SourceConfig::from_json(&serde_json::json!({
            "referer": "https://api.changzhang.tv/",
            "playDomains": ["czzyplay.com"],
            "playRewrite": [],
            "libraries": [
                { "type": 1, "name": "电影", "collection": "movies", "tmdb": true },
                { "type": 2, "name": "连续剧", "collection": "tvshows", "tmdb": true }
            ],
            "subgenres": {}
        }))
    }

    fn item(id: i64, name: &str, vod_time: &str) -> Value {
        serde_json::json!({
            "vod_id": id, "vod_name": name, "type_id": 1, "type_id_1": 1,
            "vod_time": vod_time, "vod_time_add": 1700000000,
            "vod_year": "2024", "vod_lang": "国语", "vod_play_url": format!("https://a.com/{}.m3u8", id),
            "vod_score": 8.5
        })
    }

    #[test]
    fn trim_vod_keeps_only_keep_keys_in_order() {
        let v = serde_json::json!({
            "vod_play_url": "https://a.com/1.m3u8", "vod_name": "片名", "vod_id": 7,
            "vod_content": "简介", "vod_lang": "国语", "extra": 1
        });
        let t = trim_vod(&v);
        assert_eq!(
            t.as_object().unwrap().keys().collect::<Vec<_>>(),
            vec!["vod_id", "vod_name", "vod_lang"]
        );
        assert_eq!(t["vod_name"], "片名");
        // null 值保留（Node 版只跳过 undefined）
        let v2 = serde_json::json!({ "vod_id": 1, "vod_sub": null });
        assert!(trim_vod(&v2).get("vod_sub").is_some());
    }

    #[test]
    fn play_hash_is_sha1_of_play_url() {
        let v = serde_json::json!({ "vod_play_url": "https://svip11.czzyplay.com/play/2385/main/index.m3u8" });
        assert_eq!(play_hash_of(&v), "87d36afcacdb1e9eba037581483e3004d7e16890");
        assert_eq!(
            play_hash_of(&serde_json::json!({})),
            "da39a3ee5e6b4b0d3255bfef95601890afd80709"
        );
    }

    #[test]
    fn prune_detail_cache_keeps_one_day() {
        let db = mem_db();
        let now = now_ms();
        db.lock()
            .execute(
                "INSERT INTO detail_cache(vod_id, json, fetched_at) VALUES(1, '{}', ?1)",
                [now - 25 * 3600 * 1000],
            )
            .unwrap();
        db.lock()
            .execute(
                "INSERT INTO detail_cache(vod_id, json, fetched_at) VALUES(2, '{}', ?1)",
                [now - 23 * 3600 * 1000],
            )
            .unwrap();
        assert_eq!(prune_detail_cache(&db, now), 1);
        let n: i64 = db
            .lock()
            .query_row("SELECT COUNT(*) FROM detail_cache", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn upsert_page_insert_update_unchanged_and_cantonese_skip() {
        let db = mem_db();
        let cfg = test_cfg();
        // 插入两条
        let st = upsert_page(
            &db,
            &[
                item(1, "片A", "2026-12-30 10:00:00"),
                item(2, "片B", "2026-12-30 10:00:00"),
            ],
            FirstSeenMode::Source,
            None,
            &cfg,
        )
        .unwrap();
        assert_eq!((st.added, st.updated, st.unchanged), (2, 0, 0));
        // first_seen 取源站 vod_time_add（秒→毫秒）
        let fs: i64 = db
            .lock()
            .query_row("SELECT first_seen_at FROM items WHERE vod_id=1", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(fs, 1700000000 * 1000);
        // 原样再跑一次 → unchanged
        let st2 = upsert_page(
            &db,
            &[item(1, "片A", "2026-12-30 10:00:00")],
            FirstSeenMode::Source,
            None,
            &cfg,
        )
        .unwrap();
        assert_eq!((st2.added, st2.updated, st2.unchanged), (0, 0, 1));
        // 改 vod_time → updated，且 detail_cache 失效
        db.lock()
            .execute(
                "INSERT INTO detail_cache(vod_id, json, fetched_at) VALUES(1, '{}', ?1)",
                [now_ms()],
            )
            .unwrap();
        let st3 = upsert_page(
            &db,
            &[item(1, "片A", "2026-12-30 11:00:00")],
            FirstSeenMode::Source,
            None,
            &cfg,
        )
        .unwrap();
        assert_eq!((st3.added, st3.updated), (0, 1));
        let n: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM detail_cache WHERE vod_id=1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 0);
        // 粤语跳过
        let mut cant = item(3, "粤语片", "2026-12-30 10:00:00");
        cant["vod_lang"] = Value::String("粤语".to_string());
        let st4 = upsert_page(&db, &[cant], FirstSeenMode::Source, None, &cfg).unwrap();
        assert_eq!((st4.added, st4.skipped), (0, 1));
        // 增量模式新入库 first_seen 取当前时间（与源站时间无关）
        let st5 = upsert_page(
            &db,
            &[item(4, "片D", "2026-12-30 10:00:00")],
            FirstSeenMode::Now,
            None,
            &cfg,
        )
        .unwrap();
        assert_eq!(st5.added, 1);
        let fs4: i64 = db
            .lock()
            .query_row("SELECT first_seen_at FROM items WHERE vod_id=4", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert!(fs4 > 1700000000 * 1000);
        // full_seen 记录
        let st6 = upsert_page(
            &db,
            &[item(5, "片E", "2026-12-30 10:00:00")],
            FirstSeenMode::Source,
            Some(1),
            &cfg,
        )
        .unwrap();
        assert_eq!(st6.added, 1);
        let seen: i64 = db
            .lock()
            .query_row(
                "SELECT COUNT(*) FROM full_seen WHERE lib_type=1 AND vod_id=5",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(seen, 1);
    }

    #[test]
    fn delete_missing_removes_gone_items_and_cascades() {
        let db = mem_db();
        let cfg = test_cfg();
        upsert_page(
            &db,
            &[
                item(1, "留", "2026-12-30 10:00:00"),
                item(2, "删", "2026-12-30 10:00:00"),
            ],
            FirstSeenMode::Source,
            Some(1),
            &cfg,
        )
        .unwrap();
        // 只把 1 记进 full_seen；2 没被见过 → 删
        db.lock()
            .execute("DELETE FROM full_seen WHERE vod_id=2", [])
            .unwrap();
        db.lock().execute(
            "INSERT INTO tmdb_matches(vod_id,tmdb_id,media_type,season,source,title,year,matched_at) VALUES(2,1,'movie',0,'auto','',2024,0)",
            [],
        )
        .unwrap();
        db.lock()
            .execute(
                "INSERT INTO detail_cache(vod_id, json, fetched_at) VALUES(2, '{}', 0)",
                [],
            )
            .unwrap();
        db.lock()
            .execute(
                "INSERT INTO userdata(user_id, item_id, json) VALUES(1, 'czzy-vod-2', 'x')",
                [],
            )
            .unwrap();
        let mut deleted = Vec::new();
        let n = delete_missing_for_lib(&db, 1, &mut |id| deleted.push(id)).unwrap();
        assert_eq!(n, 1);
        assert_eq!(deleted, vec![2]);
        let left: i64 = db
            .lock()
            .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 1);
        let m: i64 = db
            .lock()
            .query_row("SELECT COUNT(*) FROM tmdb_matches", [], |r| r.get(0))
            .unwrap();
        assert_eq!(m, 0);
        let u: i64 = db
            .lock()
            .query_row("SELECT COUNT(*) FROM userdata", [], |r| r.get(0))
            .unwrap();
        assert_eq!(u, 0);
    }

    #[test]
    fn record_today_sync_accumulates_and_prunes_old_days() {
        let db = mem_db();
        let cfg = test_cfg();
        upsert_page(
            &db,
            &[item(1, "片A", "2026-12-30 10:00:00")],
            FirstSeenMode::Now,
            None,
            &cfg,
        )
        .unwrap();
        // 7 天前的旧累计应被清掉
        db::meta_set(
            &db,
            &format!("sync_day_{}", today_key(7)),
            r#"{"added":9,"updated":0,"runs":1}"#,
        )
        .unwrap();
        let st = SyncStats {
            added: 2,
            updated: 3,
            ..Default::default()
        };
        record_today_sync(&db, &st);
        let today = today_sync_stats(&db);
        // 第一次记录：added 用库里今天入库数打底（1）+ 本轮不重复加；updated 只加本轮 3
        assert_eq!(today.added, 1);
        assert_eq!(today.updated, 3);
        // 第二次：正常累计
        record_today_sync(
            &db,
            &SyncStats {
                added: 5,
                updated: 1,
                ..Default::default()
            },
        );
        let today2 = today_sync_stats(&db);
        assert_eq!((today2.added, today2.updated), (6, 4));
        assert!(db::meta_get(&db, &format!("sync_day_{}", today_key(7))).is_none());
    }

    /// 本地 mock 源站：按 pg 返回固定页，pagecount=2。
    async fn mock_source(pages: HashMap<i64, Vec<Value>>) -> SourceClient {
        use axum::routing::get;
        let pages = std::sync::Arc::new(pages);
        let app = axum::Router::new().route(
            "/api.php/provide/vod/",
            get(move |req: axum::http::Request<axum::body::Body>| {
                let pages = pages.clone();
                async move {
                    let qs = req.uri().query().unwrap_or("").to_string();
                    let pg: i64 = qs
                        .split('&')
                        .find(|p| p.starts_with("pg="))
                        .and_then(|p| p[3..].parse().ok())
                        .unwrap_or(1);
                    let list = pages.get(&pg).cloned().unwrap_or_default();
                    (
                        axum::http::StatusCode::OK,
                        [("content-type", "application/json")],
                        serde_json::json!({ "code": 1, "pagecount": 2, "list": list }).to_string(),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        SourceClient::new(
            format!("http://127.0.0.1:{}/api.php/provide/vod/", port),
            "http://127.0.0.1/".to_string(),
        )
    }

    #[tokio::test]
    async fn full_sync_scans_pages_and_reconciles() {
        let db = mem_db();
        let cfg = test_cfg();
        let lib = cfg.libraries[0].clone();
        let mut pages = HashMap::new();
        pages.insert(
            1,
            vec![
                item(1, "片A", "2026-12-30 10:00:00"),
                item(2, "片B", "2026-12-30 10:00:00"),
            ],
        );
        pages.insert(2, vec![item(3, "片C", "2026-12-30 11:00:00")]);
        let client = mock_source(pages).await;
        let opts = SyncOptions {
            concurrency: 1,
            ..Default::default()
        };
        let mut deleted = Vec::new();
        let st = sync_lib_full(&client, &db, &lib, &cfg, &opts, &mut |id| deleted.push(id))
            .await
            .unwrap();
        assert_eq!((st.added, st.pages), (3, 2));
        assert_eq!(lib_count(&db, 1), 3);
        assert!(lib_complete(&db, 1));
        assert_eq!(
            db::meta_get(&db, "watermark_1").unwrap(),
            "2026-12-30 11:00:00"
        );
        // 第二轮全量：源站下架了片B → 对账删除（第 2 页给一条新片，避免空页触发 gap）
        let mut pages2 = HashMap::new();
        pages2.insert(
            1,
            vec![
                item(1, "片A", "2026-12-30 10:00:00"),
                item(3, "片C", "2026-12-30 11:00:00"),
            ],
        );
        pages2.insert(2, vec![item(4, "片D", "2026-12-30 12:00:00")]);
        let client2 = mock_source(pages2).await;
        // 强制重扫：清 full_done
        db::meta_del(&db, "full_done_1").unwrap();
        let st2 = sync_lib_full(&client2, &db, &lib, &cfg, &opts, &mut |id| deleted.push(id))
            .await
            .unwrap();
        assert_eq!(st2.deleted, 1);
        assert_eq!(deleted, vec![2]);
        assert_eq!(lib_count(&db, 1), 3);
    }

    #[tokio::test]
    async fn incremental_sync_stops_at_watermark_and_caps() {
        let db = mem_db();
        let cfg = test_cfg();
        let lib = cfg.libraries[0].clone();
        // 水位线 2026-12-30 10:30:00，回溯 60 分钟 → 截止 09:30
        db::meta_set(&db, "watermark_1", "2026-12-30 10:30:00").unwrap();
        let mut pages = HashMap::new();
        pages.insert(
            1,
            vec![
                item(1, "新片", "2026-12-30 11:00:00"),
                item(2, "旧片", "2026-12-30 09:00:00"),
            ],
        );
        pages.insert(2, vec![item(3, "更旧", "2026-12-29 10:00:00")]);
        let client = mock_source(pages).await;
        let opts = SyncOptions::default();
        let st = sync_lib_incremental(&client, &db, &lib, &cfg, &opts)
            .await
            .unwrap();
        // 第 1 页最老一条 09:00 ≤ 截止 09:30 → 停，不拉第 2 页
        assert_eq!(st.pages, 1);
        assert_eq!(st.added, 2);
        assert_eq!(
            db::meta_get(&db, "watermark_1").unwrap(),
            "2026-12-30 11:00:00"
        );
        // 超页数上限：max_pages=1 时保存续跑状态
        let mut pages2 = HashMap::new();
        pages2.insert(1, vec![item(4, "P1", "2026-12-30 12:00:00")]);
        pages2.insert(2, vec![item(5, "P2", "2026-12-30 12:00:00")]);
        let client2 = mock_source(pages2).await;
        let opts2 = SyncOptions {
            max_pages: 1,
            ..Default::default()
        };
        let st2 = sync_lib_incremental(&client2, &db, &lib, &cfg, &opts2)
            .await
            .unwrap();
        assert_eq!(st2.pages, 1);
        assert_eq!(db::meta_get(&db, "inc_resume_page_1").unwrap(), "2");
        // 续跑：从第 2 页继续，拉完后清掉续跑状态
        let st3 = sync_lib_incremental(&client2, &db, &lib, &cfg, &opts2)
            .await
            .unwrap();
        assert_eq!(st3.added, 1);
        assert!(db::meta_get(&db, "inc_resume_page_1").is_none());
    }
}
