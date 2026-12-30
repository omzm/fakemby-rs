//! TMDB 匹配器编排：对标 Node 版 `05-tmdb-match.js` 的网络/循环部分。
//!
//! 纯函数（归一化/季号/打分/查询）在 `super::{normalize, season, score, queries}`，
//! 客户端与 key 存储在 `crate::tmdb`，失败记录也在那里。
//!
//! 关键算法（1.0.5–1.0.10 六版调对，移植时逐条对照 Node 版）：
//! - 候选按分、年份、热度排，取前 12；标题分低于 0.65 直接滤掉。
//! - 季存在性检查：第 N 季（N>=1）在条目里 404 就跳过该候选；
//!   第 1 季候选若是空壳（1 季 1 集且无任何播出年）也跳过。
//! - 季年份对不上时看源站年份落不落在整部剧的播出跨度里；
//!   该季没有播出年时同样用跨度兜底，而不是直接放行。
//! - 二段阈值：[0.65, 0.72) 的边缘候选仅在唯一可用时放行；多个边缘候选时
//!   年份明显更近的（diff 严格更小）也可以放行。
//! - 年份弱候选：标题分 1.0、仅年份不合、且只有一个时放行。
//! - 跨类型兜底：另一端要比分高出 0.1 才抢走。
//! - 全量只对真正调了 TMDB 的行 sleep；失败表只记“确实没匹配上”，
//!   限流/网络异常不写进去。
//!
//! 注意：`start_full` 只做前置检查与状态初始化，真正跑循环的是 `run_full`，
//! 由调用方（以后是 HTTP/面板层）在后台任务里驱动——Node 版的
//! `startTmdbFull` 是 fire-and-forget，Rust 里后台任务需要共享的
//! `Arc<Mutex<Matcher>>`，那一步留给接线时做。

use super::normalize::{base_title, clean, norm_title, series_title};
use super::queries::search_queries;
use super::score::{title_score, year_of};
use super::season::{has_season_marker, season_of, title_season};
use crate::db::{self, Db};
use crate::source::{is_movie, MediaType, SourceConfig, Vod};
use crate::tmdb::{self, TmdbClient, TmdbError};
use chrono::{Local, NaiveDate};
use regex::Regex;
use rusqlite::Connection;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, LazyLock};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::Notify;

/// 标题分阈值：低于此的候选直接滤掉。
pub const SCORE_THRESHOLD: f64 = 0.72;
/// 二段阈值下限：[0.65, 0.72) 的候选仅在唯一可用时放行。
pub const SCORE_EDGE_LOW: f64 = 0.65;
/// 跨类型兜底：另一端要比分高出这么多才抢走。
pub const CROSS_TYPE_MARGIN: f64 = 0.1;
/// 季号上限（手动指定仍校验 0-100）。
pub const SEASON_MAX: i64 = 100;
/// 季集列表缓存 TTL（6 小时，在播综艺每天有新集）。
pub const AIRDATE_TTL_MS: i64 = 6 * 3600 * 1000;
pub const AIRDATE_CACHE_MAX: usize = 200;
pub const SEARCH_CACHE_MAX: usize = 300;
pub const SERIES_CACHE_MAX: usize = 200;

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn now_iso() -> String {
    Local::now().to_rfc3339()
}

fn today_start_ms() -> i64 {
    use chrono::TimeZone;
    let naive = Local::now().date_naive().and_hms_opt(0, 0, 0).unwrap();
    Local
        .from_local_datetime(&naive)
        .single()
        .map(|d| d.timestamp_millis())
        .unwrap_or(0)
}

fn status_err(status: u16, msg: &str) -> TmdbError {
    TmdbError::Status(status, msg.to_string())
}

/// 一条已保存的匹配记录（`tmdb_matches` 行 + 内存映射值）。
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MatchRecord {
    pub tmdb_id: i64,
    pub media_type: String,
    pub season: i64,
    pub source: String,
    pub title: String,
    pub year: i64,
    pub matched_at: i64,
}

/// 一次自动/手动匹配的结果（未落库）。
#[derive(Debug, Clone)]
pub struct Match {
    pub tmdb_id: i64,
    pub media_type: String,
    pub season: i64,
    pub title: String,
    pub year: i64,
    pub score: f64,
}

/// 游标：`{first_seen_at, vod_id}`，全量从新向旧、增量从旧向新。
#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize)]
pub struct Cursor {
    pub first_seen: i64,
    pub vod_id: i64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct FullState {
    pub running: bool,
    pub stop_requested: bool,
    pub started: bool,
    pub done: bool,
    pub has_cursor: bool,
    pub processed: i64,
    pub matched: i64,
    pub failed: i64,
    pub skipped: i64,
    pub total: i64,
    pub current: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub error: String,
    /// 本页缓冲（单步驱动用，不序列化）。
    #[serde(skip)]
    pub page: Vec<(i64, i64, String)>,
    #[serde(skip)]
    pub page_pos: usize,
}

/// 单步驱动的返回值：调用方（后台任务）在每次 `step_*` 后放锁，
/// `DidApi` 时 sleep `delay_ms` 再继续，`Skipped` 直接继续。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopStep {
    /// 本轮跑完（游标走到头 / 列表为空）
    Done,
    /// 被要求停止
    Stopped,
    /// 处理了一行，且调了 TMDB
    DidApi,
    /// 处理了一行，未调 API（已匹配）
    Skipped,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct IncState {
    pub running: bool,
    pub stop_requested: bool,
    pub since: i64,
    pub processed: i64,
    pub matched: i64,
    pub failed: i64,
    pub last_run_at: Option<String>,
    pub error: String,
    #[serde(skip)]
    pub page: Vec<(i64, i64, String)>,
    #[serde(skip)]
    pub page_pos: usize,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct RetryState {
    pub running: bool,
    pub stop_requested: bool,
    pub processed: i64,
    pub matched: i64,
    pub failed: i64,
    pub total: i64,
    pub current: String,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
    pub error: String,
    /// 开始时快照的失败 id 列表（只跑一遍）。
    #[serde(skip)]
    pub ids: Vec<i64>,
    #[serde(skip)]
    pub pos: usize,
}

/// `match_vod` 的选项。
#[derive(Debug, Clone, Default)]
pub struct MatchOpts {
    /// 强制重匹配（覆盖已有记录；面板重匹配不再静默覆盖人工指定——
    /// 调用方在 force 前检查 `source == "manual"`，见面板层）。
    pub force: bool,
    /// 手动指定的 TMDB ID。
    pub manual_id: Option<String>,
    /// 手动指定的类型（movie/tv），不给时自动判断。
    pub manual_type: Option<String>,
    /// 手动指定的季号。
    pub season: Option<i64>,
    /// 预先算好的匹配结果（跳过自动匹配）。
    pub precomputed: Option<Match>,
}

pub struct Matcher {
    pub enabled: bool,
    pub key_from_env: bool,
    pub base: String,
    pub delay_ms: u64,
    pub cfg: SourceConfig,
    pub secret: String,
    pub client: Option<TmdbClient>,
    pub map: HashMap<i64, MatchRecord>,
    pub tv_index: HashMap<i64, HashSet<i64>>,
    pub search_cache: HashMap<String, Value>,
    pub series_cache: HashMap<i64, Option<Value>>,
    pub airdate_cache: HashMap<(i64, u32), (i64, HashMap<String, Option<i64>>)>,
    pub in_flight: tokio::sync::Mutex<HashMap<i64, Arc<Notify>>>,
    pub full: FullState,
    pub full_cursor: Option<Cursor>,
    pub inc: IncState,
    pub inc_cursor: Option<Cursor>,
    pub retry: RetryState,
}

impl Matcher {
    /// 从环境变量与 meta 恢复状态；`tmdb_matches` 全量读进内存映射。
    pub fn new(db: &Db, cfg: SourceConfig, secret: String) -> Self {
        let key_env = std::env::var("TMDB_API_KEY")
            .unwrap_or_default()
            .trim()
            .to_string();
        let base =
            std::env::var("TMDB_BASE").unwrap_or_else(|_| tmdb::TMDB_BASE_DEFAULT.to_string());
        let delay_ms = std::env::var("TMDB_DELAY_MS")
            .ok()
            .and_then(|v| v.parse::<u64>().ok())
            .map(|v| v.max(120))
            .unwrap_or(320);
        let stored = if key_env.is_empty() {
            tmdb::load_stored_tmdb_key(db, &secret)
        } else {
            key_env.clone()
        };
        let client = if stored.is_empty() {
            None
        } else {
            TmdbClient::new(base.clone(), stored).ok()
        };
        let mut m = Self {
            enabled: db::meta_get(db, "tmdb_enabled").as_deref() == Some("1"),
            key_from_env: !key_env.is_empty(),
            base,
            delay_ms,
            cfg,
            secret,
            client,
            map: HashMap::new(),
            tv_index: HashMap::new(),
            search_cache: HashMap::new(),
            series_cache: HashMap::new(),
            airdate_cache: HashMap::new(),
            in_flight: tokio::sync::Mutex::new(HashMap::new()),
            full: FullState {
                started: db::meta_get(db, "tmdb_full_started").as_deref() == Some("1"),
                done: db::meta_get(db, "tmdb_full_done").as_deref() == Some("1"),
                ..Default::default()
            },
            full_cursor: None,
            inc: IncState::default(),
            inc_cursor: None,
            retry: RetryState::default(),
        };
        m.full_cursor = db::meta_get(db, "tmdb_full_cursor")
            .and_then(|s| serde_json::from_str::<Cursor>(&s).ok())
            .filter(|c| c.first_seen >= 0 && c.vod_id > 0);
        m.full.has_cursor = m.full_cursor.is_some();
        m.inc_cursor = read_inc_cursor(db);
        m.inc.since = m.inc_cursor.map(|c| c.first_seen).unwrap_or(0);
        {
            let conn = db.lock();
            m.load_map(&conn);
        }
        m
    }

    /// 启动时把 `tmdb_matches` 全量读进内存映射与 TV 索引。
    pub fn load_map(&mut self, conn: &Connection) {
        let mut stmt = match conn.prepare(
            "SELECT vod_id,tmdb_id,media_type,season,source,title,year,matched_at FROM tmdb_matches",
        ) {
            Ok(s) => s,
            Err(_) => return,
        };
        let rows = match stmt.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                MatchRecord {
                    tmdb_id: r.get(1)?,
                    media_type: r.get(2)?,
                    season: r.get(3)?,
                    source: r.get(4)?,
                    title: r.get(5)?,
                    year: r.get(6)?,
                    matched_at: r.get(7)?,
                },
            ))
        }) {
            Ok(rows) => rows,
            Err(_) => return,
        };
        for row in rows.flatten() {
            self.set_map_entry(row.0, row.1);
        }
    }

    pub fn set_map_entry(&mut self, vod_id: i64, rec: MatchRecord) {
        if let Some(old) = self.map.get(&vod_id) {
            if old.media_type == "tv" && old.tmdb_id != 0 {
                if let Some(set) = self.tv_index.get_mut(&old.tmdb_id) {
                    set.remove(&vod_id);
                    if set.is_empty() {
                        self.tv_index.remove(&old.tmdb_id);
                    }
                }
            }
        }
        if rec.media_type == "tv" && rec.tmdb_id != 0 {
            self.tv_index.entry(rec.tmdb_id).or_default().insert(vod_id);
        }
        self.map.insert(vod_id, rec);
    }

    pub fn delete_map_entry(&mut self, vod_id: i64) {
        if let Some(old) = self.map.remove(&vod_id) {
            if old.media_type == "tv" && old.tmdb_id != 0 {
                if let Some(set) = self.tv_index.get_mut(&old.tmdb_id) {
                    set.remove(&vod_id);
                    if set.is_empty() {
                        self.tv_index.remove(&old.tmdb_id);
                    }
                }
            }
        }
    }

    fn tmdb(&self) -> Result<&TmdbClient, TmdbError> {
        self.client
            .as_ref()
            .ok_or_else(|| status_err(400, "请先填写 TMDB API Key"))
    }

    /// 面板海报等直接调用 TMDB 的地方用（不经过匹配器状态）。
    pub fn tmdb_client(&self) -> Option<&TmdbClient> {
        self.client.as_ref()
    }

    /// 参与匹配的库类型（`tmdb !== false` 的库）。
    pub fn eligible_types(&self) -> Vec<i32> {
        let types: Vec<i32> = self
            .cfg
            .libraries
            .iter()
            .filter(|l| l.tmdb)
            .map(|l| l.type_id)
            .collect();
        if types.is_empty() {
            vec![1, 2, 3, 4]
        } else {
            types
        }
    }

    fn type_sql(&self) -> String {
        let types = self.eligible_types();
        format!(
            "IN ({})",
            types
                .iter()
                .map(|t| t.to_string())
                .collect::<Vec<_>>()
                .join(",")
        )
    }

    pub fn eligible_count(&self, db: &Db) -> i64 {
        let conn = db.lock();
        conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM items WHERE type_id_1 {}",
                self.type_sql()
            ),
            [],
            |r| r.get(0),
        )
        .unwrap_or(0)
    }

    pub fn matched_count(&self, db: &Db) -> i64 {
        let conn = db.lock();
        conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM tmdb_matches m JOIN items i ON i.vod_id=m.vod_id WHERE i.type_id_1 {}",
                self.type_sql()
            ),
            [],
            |r| r.get(0),
        )
        .unwrap_or(0)
    }

    pub fn matched_today_count(&self, db: &Db) -> i64 {
        let conn = db.lock();
        conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM tmdb_matches m JOIN items i ON i.vod_id=m.vod_id WHERE i.type_id_1 {} AND m.matched_at >= ?1",
                self.type_sql()
            ),
            [today_start_ms()],
            |r| r.get(0),
        )
        .unwrap_or(0)
    }

    /// 面板用的匹配状态。
    pub fn status(&self, db: &Db) -> Value {
        serde_json::json!({
            "enabled": self.enabled,
            "keySet": self.client.is_some(),
            "keyFromEnv": self.key_from_env,
            "eligible": self.eligible_count(db),
            "matched": self.matched_count(db),
            "matchedToday": self.matched_today_count(db),
            "failedCount": tmdb::failed_count(db),
            "failedItems": tmdb::failed_items(db, 20),
            "retry": self.retry,
            "full": {
                "running": self.full.running, "stopRequested": self.full.stop_requested,
                "started": self.full.started, "done": self.full.done,
                "cursor": self.full_cursor.is_some(),
                "processed": self.full.processed, "matched": self.full.matched,
                "failed": self.full.failed, "skipped": self.full.skipped,
                "total": self.full.total, "current": self.full.current,
                "startedAt": self.full.started_at, "finishedAt": self.full.finished_at,
                "error": self.full.error,
            },
            "incremental": {
                "running": self.inc.running,
                "since": self.inc_cursor.map(|c| c.first_seen).unwrap_or(0),
                "processed": self.inc.processed, "matched": self.inc.matched,
                "failed": self.inc.failed, "lastRunAt": self.inc.last_run_at,
                "error": self.inc.error,
            },
        })
    }

    /// 校验 key：调一次 `/configuration`；401 说明 key 无效。
    pub async fn validate_key(&self, key: &str) -> Result<bool, TmdbError> {
        let client = TmdbClient::new(self.base.clone(), key.to_string())?;
        match client.get("/configuration", &[]).await {
            Ok(_) => Ok(true),
            Err(TmdbError::Status(401, _)) => Err(status_err(400, "TMDB API Key 无效或无权限")),
            Err(e) => Err(e),
        }
    }

    /// 校验后加密保存 key（旧版明文一并删除），并装上客户端；空 key 返回 false。
    pub async fn save_key(&mut self, db: &Db, key: &str) -> Result<bool, TmdbError> {
        let k = match tmdb::tmdb_key_of(Some(key)) {
            Ok(k) => k,
            Err(_) => return Ok(false),
        };
        self.validate_key(&k).await?;
        let enc = tmdb::encrypt_meta_secret(&k, &self.secret)?;
        db::meta_set(db, "tmdb_api_key_enc", &enc)?;
        let _ = db
            .lock()
            .execute("DELETE FROM meta WHERE key='tmdb_api_key'", []);
        self.client = TmdbClient::new(self.base.clone(), k).ok();
        Ok(true)
    }

    /// 开关匹配：开时校验 key、初始化增量游标、标记全量待跑（调用方驱动 `step_full`）；
    /// 关时只停循环。
    pub async fn set_enabled(
        &mut self,
        db: &Db,
        enabled: bool,
        key: Option<&str>,
    ) -> Result<Value, TmdbError> {
        if enabled {
            if let Some(k) = key {
                if !k.trim().is_empty() {
                    self.save_key(db, k).await?;
                }
            }
            if self.client.is_none() {
                return Err(status_err(400, "请先填写 TMDB API Key"));
            }
            let k = self
                .client
                .as_ref()
                .map(|c| c.key().to_string())
                .unwrap_or_default();
            self.validate_key(&k).await?;
            self.enabled = true;
            db::meta_set(db, "tmdb_enabled", "1")?;
            if self.inc_cursor.is_none() {
                let cursor = Cursor {
                    first_seen: now_ms(),
                    vod_id: 0,
                };
                self.set_inc_cursor(db, cursor);
            }
            if !self.full.started && !self.full.done {
                self.start_full(db, false)?;
            }
        } else {
            self.enabled = false;
            db::meta_set(db, "tmdb_enabled", "0")?;
            self.full.stop_requested = true;
            self.inc.stop_requested = true;
        }
        Ok(self.status(db))
    }

    /// 全量前置检查与状态初始化；返回 false 表示已在跑或已跑完（无需 reset）。
    /// 真正跑循环的是 `step_full`，由调用方在后台任务里逐行驱动。
    pub fn start_full(&mut self, db: &Db, reset: bool) -> Result<bool, TmdbError> {
        if !self.enabled {
            return Err(status_err(400, "TMDB 聚合匹配未开启"));
        }
        if self.client.is_none() {
            return Err(status_err(400, "请先填写 TMDB API Key"));
        }
        if self.full.running {
            return Ok(false);
        }
        if self.full.done && !reset {
            return Ok(false);
        }
        if reset {
            self.full_cursor = None;
            self.full.done = false;
            self.full.error = String::new();
            db::meta_set(db, "tmdb_full_done", "0")?;
            db::meta_set(db, "tmdb_full_cursor", "")?;
        }
        self.full.started = true;
        db::meta_set(db, "tmdb_full_started", "1")?;
        self.full.running = true;
        self.full.stop_requested = false;
        self.full.started_at = Some(now_iso());
        self.full.finished_at = None;
        self.full.processed = 0;
        self.full.matched = 0;
        self.full.failed = 0;
        self.full.skipped = 0;
        self.full.error = String::new();
        self.full.total = self.eligible_count(db);
        self.full.page.clear();
        self.full.page_pos = 0;
        Ok(true)
    }

    fn finish_full(&mut self, db: &Db) {
        if !self.full.stop_requested && self.enabled {
            self.full.done = true;
            let _ = db::meta_set(db, "tmdb_full_done", "1");
        }
        self.full.running = false;
        self.full.stop_requested = false;
        self.full.current = String::new();
        self.full.finished_at = Some(now_iso());
    }

    /// 增量开始：初始化游标与计数；返回 false 表示未开启/无 key/已在跑。
    pub fn begin_incremental(&mut self, db: &Db) -> bool {
        if !self.enabled || self.client.is_none() || self.inc.running {
            return false;
        }
        self.inc.running = true;
        self.inc.stop_requested = false;
        self.inc.processed = 0;
        self.inc.matched = 0;
        self.inc.failed = 0;
        self.inc.error = String::new();
        self.inc.last_run_at = Some(now_iso());
        self.inc.page.clear();
        self.inc.page_pos = 0;
        if self.inc_cursor.is_none() {
            let c = Cursor {
                first_seen: now_ms(),
                vod_id: 0,
            };
            self.set_inc_cursor(db, c);
        }
        true
    }

    pub fn stop_incremental(&mut self) {
        self.inc.stop_requested = true;
    }

    /// 失败重试开始：先把失败列表快照下来，只跑一遍；返回 false 表示未开启/无 key/已在跑。
    pub fn begin_retry_failed(&mut self, db: &Db) -> bool {
        if !self.enabled || self.client.is_none() || self.retry.running {
            return false;
        }
        self.retry.running = true;
        self.retry.stop_requested = false;
        self.retry.processed = 0;
        self.retry.matched = 0;
        self.retry.failed = 0;
        self.retry.error = String::new();
        self.retry.started_at = Some(now_iso());
        self.retry.finished_at = None;
        let ids: Vec<i64> = {
            let conn = db.lock();
            let mut stmt = match conn.prepare(
                "SELECT f.vod_id FROM tmdb_failed f JOIN items i ON i.vod_id=f.vod_id ORDER BY f.updated_at ASC",
            ) {
                Ok(s) => s,
                Err(e) => {
                    self.retry.error = e.to_string();
                    self.retry.running = false;
                    return false;
                }
            };
            let out = match stmt.query_map([], |r| r.get::<_, i64>(0)) {
                Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
                Err(e) => {
                    self.retry.error = e.to_string();
                    self.retry.running = false;
                    return false;
                }
            };
            out
        };
        self.retry.total = ids.len() as i64;
        self.retry.ids = ids;
        self.retry.pos = 0;
        true
    }

    pub fn stop_retry_failed(&mut self) {
        self.retry.stop_requested = true;
    }

    pub fn stop_full(&mut self) {
        self.full.stop_requested = true;
    }

    fn set_inc_cursor(&mut self, db: &Db, cursor: Cursor) {
        self.inc_cursor = Some(cursor);
        self.inc.since = cursor.first_seen;
        let _ = db::meta_set(
            db,
            "tmdb_incremental_cursor",
            &serde_json::to_string(&cursor).unwrap_or_default(),
        );
        let _ = db::meta_set(db, "tmdb_incremental_since", &cursor.first_seen.to_string());
    }

    /// `/tv/{id}` 详情（带各季列表），缓存 200 条；不存在返回 None。
    pub async fn series_details(&mut self, tv_id: i64) -> Result<Option<Value>, TmdbError> {
        if let Some(d) = self.series_cache.get(&tv_id) {
            return Ok(d.clone());
        }
        let d = match self
            .tmdb()?
            .get(&format!("/tv/{}", tv_id), &[("language", "zh-CN")])
            .await
        {
            Ok(d) => Some(d),
            Err(TmdbError::Status(404, _)) => None,
            Err(e) => return Err(e),
        };
        if self.series_cache.len() > SERIES_CACHE_MAX {
            self.series_cache.clear();
        }
        self.series_cache.insert(tv_id, d.clone());
        Ok(d)
    }

    /// 整部剧的播出跨度 `{min, max}`（年）：各季（不含第 0 季）播出年与首播年
    /// 的最小/最大值；没有任何年份信息时返回 None。
    pub async fn series_span(&mut self, tv_id: i64) -> Result<Option<(i32, i32)>, TmdbError> {
        let d = match self.series_details(tv_id).await? {
            Some(d) => d,
            None => return Ok(None),
        };
        let mut years: Vec<i32> = d
            .get("seasons")
            .and_then(|s| s.as_array())
            .map(|seasons| {
                seasons
                    .iter()
                    .filter(|s| {
                        s.get("season_number")
                            .and_then(|n| n.as_i64())
                            .unwrap_or(-1)
                            != 0
                    })
                    .map(|s| year_of(s.get("air_date").and_then(|a| a.as_str())))
                    .filter(|y| *y > 0)
                    .collect()
            })
            .unwrap_or_default();
        let first = year_of(d.get("first_air_date").and_then(|a| a.as_str()));
        if first > 0 {
            years.push(first);
        }
        if years.is_empty() {
            Ok(None)
        } else {
            Ok(Some((
                *years.iter().min().unwrap(),
                *years.iter().max().unwrap(),
            )))
        }
    }

    /// 季集列表：播出日期 → 集号表；同一天多集时该日期记 None。
    pub async fn season_air_map(
        &mut self,
        tv_id: i64,
        season: u32,
    ) -> Result<HashMap<String, Option<i64>>, TmdbError> {
        let key = (tv_id, season);
        if let Some((at, map)) = self.airdate_cache.get(&key) {
            if now_ms() - *at < AIRDATE_TTL_MS {
                return Ok(map.clone());
            }
        }
        let mut map = HashMap::new();
        match self
            .tmdb()?
            .get(
                &format!("/tv/{}/season/{}", tv_id, season),
                &[("language", "zh-CN")],
            )
            .await
        {
            Ok(sea) => map = air_map_of_season(&sea),
            Err(TmdbError::Status(404, _)) => {}
            Err(e) => return Err(e),
        }
        if self.airdate_cache.len() > AIRDATE_CACHE_MAX {
            self.airdate_cache.clear();
        }
        self.airdate_cache.insert(key, (now_ms(), map.clone()));
        Ok(map)
    }

    /// 按播出日期取 TMDB 集号：唯一对应时返回集号，否则 None。
    pub async fn episode_by_air_date(
        &mut self,
        tv_id: i64,
        season: u32,
        date: &str,
    ) -> Result<Option<i64>, TmdbError> {
        static DATE_RE: LazyLock<Regex> =
            LazyLock::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}$").unwrap());
        if tv_id == 0 || season == 0 || !DATE_RE.is_match(date) {
            return Ok(None);
        }
        let map = self.season_air_map(tv_id, season).await?;
        Ok(map.get(date).copied().flatten().filter(|n| *n > 0))
    }

    /// 搜索候选：跑完所有查询后再截断；首路查询结果满 20 且总数更多时翻第 2 页。
    pub async fn search_candidates(
        &mut self,
        vod: &Vod,
        media_type: MediaType,
    ) -> Result<Vec<Candidate>, TmdbError> {
        let queries = search_queries(
            vod.vod_name.as_deref().unwrap_or(""),
            vod.vod_sub.as_deref(),
            media_type,
        );
        let endpoint = match media_type {
            MediaType::Movie => "/search/movie",
            MediaType::Tv => "/search/tv",
        };
        let mut out: HashMap<i64, Candidate> = HashMap::new();
        let collect = |data: &Value, base: &str, out: &mut HashMap<i64, Candidate>| {
            for item in data
                .get("results")
                .and_then(|r| r.as_array())
                .cloned()
                .unwrap_or_default()
            {
                let names: Vec<String> = ["title", "name", "original_title", "original_name"]
                    .iter()
                    .filter_map(|k| item.get(*k).and_then(|v| v.as_str()).map(|s| s.to_string()))
                    .collect();
                let mut score = 0.0f64;
                for n in &names {
                    score = score.max(title_score(base, &base_title(Some(n))));
                }
                if score < SCORE_EDGE_LOW {
                    continue;
                }
                let id = item.get("id").and_then(|v| v.as_i64()).unwrap_or(0);
                let edge = score < SCORE_THRESHOLD;
                match out.get(&id) {
                    Some(old) if old.score >= score => {}
                    _ => {
                        out.insert(id, Candidate { item, score, edge });
                    }
                }
            }
        };
        for (i, q) in queries.iter().enumerate() {
            let first = i == 0;
            let cache_key = format!(
                "{}|{}",
                match media_type {
                    MediaType::Movie => "movie",
                    MediaType::Tv => "tv",
                },
                q.q
            );
            let data = if let Some(d) = self.search_cache.get(&cache_key) {
                d.clone()
            } else {
                let params: Vec<(&str, &str)> = vec![
                    ("query", q.q.as_str()),
                    ("language", "zh-CN"),
                    ("include_adult", "false"),
                ];
                let d = self.tmdb()?.get(endpoint, &params).await?;
                if self.search_cache.len() > SEARCH_CACHE_MAX {
                    self.search_cache.clear();
                }
                self.search_cache.insert(cache_key.clone(), d.clone());
                d
            };
            collect(&data, &q.base, &mut out);
            let total = data
                .get("total_results")
                .and_then(|v| v.as_i64())
                .unwrap_or(0);
            let n_results = data
                .get("results")
                .and_then(|r| r.as_array())
                .map(|a| a.len())
                .unwrap_or(0);
            if first && total > 20 && n_results >= 20 {
                let cache_key2 = format!("{}|p2", cache_key);
                let data2 = if let Some(d) = self.search_cache.get(&cache_key2) {
                    d.clone()
                } else {
                    let params: Vec<(&str, &str)> = vec![
                        ("query", q.q.as_str()),
                        ("language", "zh-CN"),
                        ("include_adult", "false"),
                        ("page", "2"),
                    ];
                    let d = self.tmdb()?.get(endpoint, &params).await?;
                    if self.search_cache.len() > SEARCH_CACHE_MAX {
                        self.search_cache.clear();
                    }
                    self.search_cache.insert(cache_key2, d.clone());
                    d
                };
                collect(&data2, &q.base, &mut out);
            }
        }
        let name = vod.vod_name.as_deref().unwrap_or("");
        if out.is_empty() {
            // 全标题 0 结果时按冒号/间隔号截断重试
            let short = clean(Some(name))
                .split([':', '：', '·', '・'])
                .next()
                .unwrap_or("")
                .trim()
                .to_string();
            if short.chars().count() >= 2 && norm_title(Some(&short)) != base_title(Some(name)) {
                let data = self
                    .tmdb()?
                    .get(
                        endpoint,
                        &[
                            ("query", short.as_str()),
                            ("language", "zh-CN"),
                            ("include_adult", "false"),
                        ],
                    )
                    .await?;
                let base = base_title(Some(&short));
                collect(&data, &base, &mut out);
            }
        }
        if out.is_empty() {
            // 完结篇/最终章是分部标记：去掉它再试（只去一个后缀）
            let series = series_title(Some(name));
            let mut s2 = series.clone();
            for suf in ["完结篇", "最终章", "最终话"] {
                if let Some(stripped) = s2.strip_suffix(suf) {
                    s2 = stripped.trim_end().to_string();
                    break;
                }
            }
            if !s2.is_empty() && s2 != series && s2.chars().count() >= 2 {
                let data = self
                    .tmdb()?
                    .get(
                        endpoint,
                        &[
                            ("query", s2.as_str()),
                            ("language", "zh-CN"),
                            ("include_adult", "false"),
                        ],
                    )
                    .await?;
                let base = base_title(Some(&s2));
                collect(&data, &base, &mut out);
            }
        }
        if out.is_empty() {
            // 尾部“在+地点”是副标题的一部分：去掉它再试
            static ZAI_RE: LazyLock<Regex> =
                LazyLock::new(|| Regex::new(r"在[^：·]{2,6}\s*$").unwrap());
            let s3 = ZAI_RE.replace(&clean(Some(name)), "").to_string();
            if !s3.is_empty() && s3 != clean(Some(name)) && s3.chars().count() >= 2 {
                let data = self
                    .tmdb()?
                    .get(
                        endpoint,
                        &[
                            ("query", s3.as_str()),
                            ("language", "zh-CN"),
                            ("include_adult", "false"),
                        ],
                    )
                    .await?;
                let base = base_title(Some(&s3));
                collect(&data, &base, &mut out);
            }
        }
        let year = source_year(vod);
        let cand_year = |item: &Value| {
            year_of(
                item.get("release_date")
                    .or_else(|| item.get("first_air_date"))
                    .and_then(|v| v.as_str()),
            )
        };
        let cand_diff = |item: &Value| {
            let y = cand_year(item);
            if year != 0 && y != 0 {
                (year - y).abs()
            } else {
                999
            }
        };
        let mut cands: Vec<Candidate> = out.into_values().collect();
        cands.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| cand_diff(&a.item).cmp(&cand_diff(&b.item)))
                .then_with(|| {
                    let pa = a
                        .item
                        .get("popularity")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    let pb = b
                        .item
                        .get("popularity")
                        .and_then(|v| v.as_f64())
                        .unwrap_or(0.0);
                    pb.partial_cmp(&pa).unwrap_or(std::cmp::Ordering::Equal)
                })
        });
        cands.truncate(12);
        Ok(cands)
    }

    /// 自动匹配：先查源站类型；分不是满分时试另一端，另一端要高出 0.1 才抢走。
    pub async fn auto_match(&mut self, vod: &Vod) -> Result<Option<Match>, TmdbError> {
        let media_type = source_type(vod, &self.cfg);
        let result = self.auto_match_type(vod, media_type).await?;
        if let Some(r) = &result {
            if r.score >= 1.0 {
                return Ok(result);
            }
        }
        let other = match media_type {
            MediaType::Movie => MediaType::Tv,
            MediaType::Tv => MediaType::Movie,
        };
        let alt = self.auto_match_type(vod, other).await?;
        match (result, alt) {
            (None, alt) => Ok(alt),
            (Some(r), None) => Ok(Some(r)),
            (Some(r), Some(a)) => {
                if a.score > r.score + CROSS_TYPE_MARGIN {
                    Ok(Some(a))
                } else {
                    Ok(Some(r))
                }
            }
            (None, None) => Ok(None),
        }
    }

    /// 单个类型的自动匹配：季存在性检查 + 跨度兜底 + 二段阈值 + 年份弱候选。
    pub async fn auto_match_type(
        &mut self,
        vod: &Vod,
        media_type: MediaType,
    ) -> Result<Option<Match>, TmdbError> {
        let season = match media_type {
            MediaType::Tv => season_of(vod.vod_name.as_deref()),
            MediaType::Movie => 0,
        };
        let year = source_year(vod);
        let candidates = self.search_candidates(vod, media_type).await?;
        let mut viable: Vec<Viable> = Vec::new();
        let mut year_weak: Option<Viable> = None;
        let mut year_weak_count = 0usize;
        for cand in &candidates {
            let item = &cand.item;
            let score = cand.score;
            let first_year = year_of(
                item.get(match media_type {
                    MediaType::Movie => "release_date",
                    MediaType::Tv => "first_air_date",
                })
                .and_then(|v| v.as_str()),
            );
            let mut expected_year = first_year;
            let mut check_season = season;
            if media_type == MediaType::Tv {
                let cand_season = title_season(
                    item.get("name")
                        .or_else(|| item.get("title"))
                        .and_then(|v| v.as_str()),
                );
                if let Some(cs) = cand_season {
                    check_season = cs;
                }
                if check_season > 0 {
                    // 季存在性检查：404 = 该季不存在，直接跳过
                    let sy = self
                        .tmdb()?
                        .season_year(
                            item.get("id").and_then(|v| v.as_i64()).unwrap_or(0),
                            check_season,
                        )
                        .await?;
                    match sy {
                        None => continue,
                        Some(y) => expected_year = y,
                    }
                }
                // 空壳拦截：第 1 季候选只有 1 季 1 集且无任何播出年时跳过
                if check_season == 1 {
                    let d = self
                        .series_details(item.get("id").and_then(|v| v.as_i64()).unwrap_or(0))
                        .await?;
                    if let Some(d) = d {
                        if is_stub_details(&d) {
                            continue;
                        }
                    }
                }
                if year != 0 && expected_year != 0 && (year - expected_year).abs() > 1 {
                    let span = self
                        .series_span(item.get("id").and_then(|v| v.as_i64()).unwrap_or(0))
                        .await?;
                    match span {
                        Some((min, max)) if year >= min && year <= max => {}
                        _ => {
                            if score == 1.0 {
                                year_weak_count += 1;
                                if year_weak_count == 1 {
                                    year_weak = Some(Viable {
                                        item: item.clone(),
                                        score,
                                        edge: cand.edge,
                                        diff: 999,
                                        season: check_season,
                                        has_date: first_year > 0 || expected_year > 0,
                                    });
                                }
                            }
                            continue;
                        }
                    }
                } else if year != 0 && expected_year == 0 {
                    let span = self
                        .series_span(item.get("id").and_then(|v| v.as_i64()).unwrap_or(0))
                        .await?;
                    match span {
                        Some((min, max)) if year < min || year > max => {
                            if score == 1.0 {
                                year_weak_count += 1;
                                if year_weak_count == 1 {
                                    year_weak = Some(Viable {
                                        item: item.clone(),
                                        score,
                                        edge: cand.edge,
                                        diff: 999,
                                        season: check_season,
                                        has_date: first_year > 0 || expected_year > 0,
                                    });
                                }
                            }
                            continue;
                        }
                        None => {
                            if first_year != 0 && year < first_year - 1 {
                                continue;
                            }
                        }
                        _ => {}
                    }
                }
            } else if first_year != 0 && year != 0 && (year - first_year).abs() > 1 {
                // 电影年份放宽：标题分 1.0 且唯一时才放行
                if score == 1.0 {
                    year_weak_count += 1;
                    if year_weak_count == 1 {
                        year_weak = Some(Viable {
                            item: item.clone(),
                            score,
                            edge: cand.edge,
                            diff: 999,
                            season: 0,
                            has_date: first_year > 0 || expected_year > 0,
                        });
                    }
                }
                continue;
            }
            let diff = if year != 0 && expected_year != 0 {
                (year - expected_year).abs() as i64
            } else {
                999
            };
            viable.push(Viable {
                item: item.clone(),
                score,
                edge: cand.edge,
                diff,
                season: check_season,
                has_date: first_year > 0 || expected_year > 0,
            });
        }
        let sort_pool = |arr: &mut Vec<Viable>| {
            arr.sort_by(|a, b| {
                if (a.score - b.score).abs() > 0.05 {
                    b.score
                        .partial_cmp(&a.score)
                        .unwrap_or(std::cmp::Ordering::Equal)
                } else {
                    a.diff.cmp(&b.diff)
                }
            });
        };
        let to_result = |best: &Viable, media_type: MediaType| Match {
            tmdb_id: best.item.get("id").and_then(|v| v.as_i64()).unwrap_or(0),
            media_type: match media_type {
                MediaType::Movie => "movie".to_string(),
                MediaType::Tv => "tv".to_string(),
            },
            season: best.season as i64,
            title: clean(
                best.item
                    .get("title")
                    .or_else(|| best.item.get("name"))
                    .or_else(|| best.item.get("original_title"))
                    .or_else(|| best.item.get("original_name"))
                    .and_then(|v| v.as_str()),
            ),
            year: year_of(
                best.item
                    .get(match media_type {
                        MediaType::Movie => "release_date",
                        MediaType::Tv => "first_air_date",
                    })
                    .and_then(|v| v.as_str()),
            ) as i64,
            score: best.score,
        };
        let solid: Vec<Viable> = viable.iter().filter(|v| !v.edge).cloned().collect();
        let mut pool: Vec<Viable> = Vec::new();
        if !solid.is_empty() {
            pool = solid;
        } else if viable.len() == 1 {
            pool = viable.clone();
        } else if viable.len() > 1 {
            let mut ranked = viable.clone();
            sort_pool(&mut ranked);
            if ranked[0].diff < ranked[1].diff {
                pool = vec![ranked[0].clone()];
            } else if has_season_marker(vod.vod_name.as_deref()) {
                let src_season = season_of(vod.vod_name.as_deref());
                let part_match: Vec<Viable> = ranked
                    .iter()
                    .filter(|v| {
                        title_season(
                            v.item
                                .get("title")
                                .or_else(|| v.item.get("name"))
                                .and_then(|x| x.as_str()),
                        ) == Some(src_season)
                    })
                    .cloned()
                    .collect();
                if part_match.len() == 1 {
                    pool = part_match;
                }
            }
        }
        if !pool.is_empty() {
            sort_pool(&mut pool);
            let best = &pool[0];
            if !best.has_date {
                if let Some(w) = &year_weak {
                    if year_weak_count == 1 {
                        return Ok(Some(to_result(w, media_type)));
                    }
                }
            }
            return Ok(Some(to_result(best, media_type)));
        }
        if let Some(w) = &year_weak {
            if year_weak_count == 1 {
                return Ok(Some(to_result(w, media_type)));
            }
        }
        Ok(None)
    }

    /// 手动匹配：TMDB ID 必须是正整数；季号指定时校验该季真实存在。
    pub async fn manual_match(
        &mut self,
        vod: &Vod,
        id: &str,
        media_type: Option<&str>,
        season_override: Option<i64>,
    ) -> Result<Match, TmdbError> {
        let n: i64 = id
            .chars()
            .filter(|c| c.is_ascii_digit())
            .collect::<String>()
            .parse()
            .unwrap_or(0);
        if n == 0 {
            return Err(status_err(400, "TMDB ID 必须是正整数"));
        }
        let preferred = match media_type {
            Some("movie") => "movie",
            Some("tv") => "tv",
            _ => match source_type(vod, &self.cfg) {
                MediaType::Movie => "movie",
                MediaType::Tv => "tv",
            },
        };
        let types: Vec<&str> = if media_type.is_some() {
            vec![preferred]
        } else {
            vec![preferred, if preferred == "movie" { "tv" } else { "movie" }]
        };
        let mut chosen: Option<&str> = None;
        let mut details: Option<Value> = None;
        for t in &types {
            match self
                .tmdb()?
                .get(&format!("/{}/{}", t, n), &[("language", "zh-CN")])
                .await
            {
                Ok(d) => {
                    chosen = Some(t);
                    details = Some(d);
                    break;
                }
                Err(TmdbError::Status(404, _)) => continue,
                Err(e) => return Err(e),
            }
        }
        let chosen = match chosen {
            Some(c) => c,
            None => return Err(status_err(404, "TMDB ID 不存在，或类型不匹配")),
        };
        let details = details.unwrap();
        let mut season = if chosen == "tv" {
            source_season(vod, &self.cfg)
        } else {
            0
        };
        if let Some(so) = season_override {
            if so < 0 || so > SEASON_MAX {
                return Err(status_err(400, "季号须为 0-100 的整数"));
            }
            season = so;
            if chosen == "tv" {
                let has = details
                    .get("seasons")
                    .and_then(|s| s.as_array())
                    .map(|seasons| {
                        seasons.iter().any(|s| {
                            s.get("season_number")
                                .and_then(|v| v.as_i64())
                                .unwrap_or(-1)
                                == so
                        })
                    })
                    .unwrap_or(false);
                if !has {
                    return Err(status_err(400, &format!("该 TMDB 条目没有第 {} 季", so)));
                }
            }
        }
        if chosen == "movie" {
            season = 0;
        }
        Ok(Match {
            tmdb_id: n,
            media_type: chosen.to_string(),
            season,
            title: clean(
                details
                    .get("title")
                    .or_else(|| details.get("name"))
                    .or_else(|| details.get("original_title"))
                    .or_else(|| details.get("original_name"))
                    .and_then(|v| v.as_str()),
            ),
            year: year_of(
                details
                    .get(if chosen == "movie" {
                        "release_date"
                    } else {
                        "first_air_date"
                    })
                    .and_then(|v| v.as_str()),
            ) as i64,
            score: 1.0,
        })
    }

    /// 保存匹配记录（写库 + 内存映射），返回记录。
    pub fn save_match(&mut self, db: &Db, vod: &Vod, m: &Match, source: &str) -> MatchRecord {
        let id = vod.vod_id.unwrap_or(0);
        let rec = MatchRecord {
            tmdb_id: m.tmdb_id,
            media_type: m.media_type.clone(),
            season: m.season,
            source: source.to_string(),
            title: clean(Some(&m.title)),
            year: m.year,
            matched_at: now_ms(),
        };
        let _ = db.lock().execute(
            "INSERT INTO tmdb_matches(vod_id,tmdb_id,media_type,season,source,title,year,matched_at) \
             VALUES(?1,?2,?3,?4,?5,?6,?7,?8) ON CONFLICT(vod_id) DO UPDATE SET tmdb_id=excluded.tmdb_id, \
             media_type=excluded.media_type, season=excluded.season, source=excluded.source, \
             title=excluded.title, year=excluded.year, matched_at=excluded.matched_at",
            rusqlite::params![
                id, rec.tmdb_id, rec.media_type, rec.season, rec.source, rec.title, rec.year,
                rec.matched_at,
            ],
        );
        self.set_map_entry(id, rec.clone());
        rec
    }

    /// 匹配一部片：已有记录且非 force 时直接返回；同一作品正在后台匹配时等它结束。
    pub async fn match_vod(
        &mut self,
        db: &Db,
        vod: &Vod,
        opts: MatchOpts,
    ) -> Result<Option<MatchRecord>, TmdbError> {
        if !self.enabled {
            return Err(status_err(400, "TMDB 聚合匹配未开启"));
        }
        if self.client.is_none() {
            return Err(status_err(400, "请先填写 TMDB API Key"));
        }
        let id = vod.vod_id.unwrap_or(0);
        if let Some(existing) = self.map.get(&id) {
            if !opts.force {
                return Ok(Some(existing.clone()));
            }
        }
        loop {
            let notify = {
                let g = self.in_flight.lock().await;
                g.get(&id).cloned()
            };
            match notify {
                Some(n) => {
                    n.notified().await;
                    if !opts.force {
                        return Ok(self.map.get(&id).cloned());
                    }
                }
                None => break,
            }
        }
        let notify = Arc::new(Notify::new());
        {
            let mut g = self.in_flight.lock().await;
            g.insert(id, notify.clone());
        }
        let result = self.match_vod_job(db, vod, &opts).await;
        {
            let mut g = self.in_flight.lock().await;
            g.remove(&id);
        }
        notify.notify_waiters();
        result
    }

    async fn match_vod_job(
        &mut self,
        db: &Db,
        vod: &Vod,
        opts: &MatchOpts,
    ) -> Result<Option<MatchRecord>, TmdbError> {
        let id = vod.vod_id.unwrap_or(0);
        let m = if let Some(manual_id) = &opts.manual_id {
            Some(
                self.manual_match(vod, manual_id, opts.manual_type.as_deref(), opts.season)
                    .await?,
            )
        } else if let Some(pre) = &opts.precomputed {
            Some(pre.clone())
        } else {
            self.auto_match(vod).await?
        };
        match m {
            None => {
                if opts.manual_id.is_none() {
                    tmdb::mark_failed(db, id, "未匹配到可靠的 TMDB 条目");
                }
                Ok(None)
            }
            Some(m) => {
                tmdb::clear_failed(db, id);
                let source = if opts.manual_id.is_some() {
                    "manual"
                } else {
                    "auto"
                };
                Ok(Some(self.save_match(db, vod, &m, source)))
            }
        }
    }

    /// 全量扫描单步：按 first_seen_at DESC 从新入库向旧库走，一次只处理一行；
    /// 已匹配的行跳过不调 API、不 sleep。调用方（后台任务）在每次调用后放锁，
    /// `DidApi` 时 sleep `delay_ms` 再继续。
    pub async fn step_full(&mut self, db: &Db) -> LoopStep {
        if !self.enabled || self.full.stop_requested {
            self.finish_full(db);
            return LoopStep::Stopped;
        }
        if self.full.page_pos >= self.full.page.len() {
            let rows = match fetch_page(db, &self.type_sql(), self.full_cursor, false) {
                Ok(r) => r,
                Err(e) => {
                    self.full.error = e;
                    self.finish_full(db);
                    return LoopStep::Done;
                }
            };
            if rows.is_empty() {
                self.finish_full(db);
                return LoopStep::Done;
            }
            self.full.page = rows;
            self.full.page_pos = 0;
        }
        let (vod_id, first_seen, json) = self.full.page[self.full.page_pos].clone();
        self.full.page_pos += 1;
        let vod = vod_from_json(&json);
        self.full.current = clean(vod.vod_name.as_deref());
        self.full.processed += 1;
        let mut did_api = false;
        match self.match_one_row(db, &vod, vod_id).await {
            RowOutcome::Skipped => {
                self.full.skipped += 1;
                tmdb::clear_failed(db, vod_id);
            }
            RowOutcome::Matched => {
                self.full.matched += 1;
                tmdb::clear_failed(db, vod_id);
                did_api = true;
            }
            RowOutcome::Failed => {
                self.full.failed += 1;
                did_api = true;
            }
            RowOutcome::Error(e) => {
                self.full.failed += 1;
                self.full.error = e.to_string();
                if matches!(e, TmdbError::Status(401, _)) {
                    self.full.stop_requested = true;
                }
                did_api = true;
            }
        }
        let cursor = Cursor { first_seen, vod_id };
        self.full_cursor = Some(cursor);
        self.full.has_cursor = true;
        let _ = db::meta_set(
            db,
            "tmdb_full_cursor",
            &serde_json::to_string(&cursor).unwrap_or_default(),
        );
        if did_api {
            LoopStep::DidApi
        } else {
            LoopStep::Skipped
        }
    }

    /// 全量循环里的一行：已匹配跳过，否则调 `match_vod`。
    async fn match_one_row(&mut self, db: &Db, vod: &Vod, vod_id: i64) -> RowOutcome {
        if self.map.contains_key(&vod_id) {
            return RowOutcome::Skipped;
        }
        match self.match_vod(db, vod, MatchOpts::default()).await {
            Ok(Some(_)) => RowOutcome::Matched,
            Ok(None) => RowOutcome::Failed,
            Err(e) => RowOutcome::Error(e),
        }
    }

    /// 增量匹配单步：从独立游标向新走，一次只处理一行；已匹配的行不调 API。
    pub async fn step_incremental(&mut self, db: &Db) -> LoopStep {
        if !self.enabled || self.inc.stop_requested {
            self.inc.running = false;
            self.inc.stop_requested = false;
            return LoopStep::Stopped;
        }
        if self.inc.page_pos >= self.inc.page.len() {
            if self.inc_cursor.is_none() {
                let c = Cursor {
                    first_seen: now_ms(),
                    vod_id: 0,
                };
                self.set_inc_cursor(db, c);
            }
            let cursor = self.inc_cursor.unwrap();
            let rows = match fetch_page(db, &self.type_sql(), Some(cursor), true) {
                Ok(r) => r,
                Err(e) => {
                    self.inc.error = e;
                    self.inc.running = false;
                    return LoopStep::Done;
                }
            };
            if rows.is_empty() {
                self.inc.running = false;
                self.inc.stop_requested = false;
                return LoopStep::Done;
            }
            self.inc.page = rows;
            self.inc.page_pos = 0;
        }
        let (vod_id, first_seen, json) = self.inc.page[self.inc.page_pos].clone();
        self.inc.page_pos += 1;
        let vod = vod_from_json(&json);
        let did_api = !self.map.contains_key(&vod_id);
        match self.match_vod(db, &vod, MatchOpts::default()).await {
            Ok(Some(_)) => {
                self.inc.matched += 1;
                self.inc.processed += 1;
                tmdb::clear_failed(db, vod_id);
            }
            Ok(None) => {
                self.inc.failed += 1;
                self.inc.processed += 1;
            }
            Err(e) => {
                self.inc.failed += 1;
                self.inc.processed += 1;
                self.inc.error = e.to_string();
                if matches!(e, TmdbError::Status(401, _)) {
                    self.inc.stop_requested = true;
                }
            }
        }
        let cursor = Cursor { first_seen, vod_id };
        self.set_inc_cursor(db, cursor);
        if did_api {
            LoopStep::DidApi
        } else {
            LoopStep::Skipped
        }
    }

    /// 失败重试单步：按开始时的快照逐条跑，一次只处理一条；已匹配的清失败记录。
    pub async fn step_retry_failed(&mut self, db: &Db) -> LoopStep {
        if !self.enabled || self.retry.stop_requested {
            self.retry.running = false;
            self.retry.stop_requested = false;
            self.retry.current = String::new();
            self.retry.finished_at = Some(now_iso());
            return LoopStep::Stopped;
        }
        if self.retry.pos >= self.retry.ids.len() {
            self.retry.running = false;
            self.retry.stop_requested = false;
            self.retry.current = String::new();
            self.retry.finished_at = Some(now_iso());
            return LoopStep::Done;
        }
        let vod_id = self.retry.ids[self.retry.pos];
        self.retry.pos += 1;
        let row = db.lock().query_row(
            "SELECT json, first_seen_at FROM items WHERE vod_id=?1",
            [vod_id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
        );
        let (json, _first_seen) = match row {
            Ok(v) => v,
            Err(_) => {
                tmdb::clear_failed(db, vod_id);
                return LoopStep::Skipped;
            }
        };
        let vod = vod_from_json(&json);
        self.retry.current = clean(vod.vod_name.as_deref());
        self.retry.processed += 1;
        if self.map.contains_key(&vod_id) {
            tmdb::clear_failed(db, vod_id);
            return LoopStep::Skipped;
        }
        match self.match_vod(db, &vod, MatchOpts::default()).await {
            Ok(Some(_)) => {
                self.retry.matched += 1;
                tmdb::clear_failed(db, vod_id);
            }
            Ok(None) => {
                self.retry.failed += 1;
            }
            Err(e) => {
                self.retry.failed += 1;
                self.retry.error = e.to_string();
                if matches!(e, TmdbError::Status(401, _)) {
                    self.retry.stop_requested = true;
                }
            }
        }
        LoopStep::DidApi
    }
}

/// 单步驱动的取页：全量从新向旧（游标 `<`）、增量从旧向新（游标 `>`）。
/// 返回 Err 时调用方收尾——这里不碰 `self`，避免取页时还拿着锁就去调
/// 会再加锁的收尾函数（那会死锁）。
fn fetch_page(
    db: &Db,
    type_sql: &str,
    cursor: Option<Cursor>,
    ascending: bool,
) -> Result<Vec<(i64, i64, String)>, String> {
    let mut sql = format!(
        "SELECT vod_id, first_seen_at, json FROM items WHERE type_id_1 {}",
        type_sql
    );
    let mut args: Vec<i64> = Vec::new();
    if let Some(c) = cursor {
        if ascending {
            sql.push_str(" AND (first_seen_at > ?1 OR (first_seen_at = ?1 AND vod_id > ?2))");
        } else {
            sql.push_str(" AND (first_seen_at < ?1 OR (first_seen_at = ?1 AND vod_id < ?2))");
        }
        args.push(c.first_seen);
        args.push(c.vod_id);
    }
    if ascending {
        sql.push_str(" ORDER BY first_seen_at ASC, vod_id ASC LIMIT 50");
    } else {
        sql.push_str(" ORDER BY first_seen_at DESC, vod_id DESC LIMIT 20");
    }
    let conn = db.lock();
    let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
    let param_refs: Vec<&dyn rusqlite::types::ToSql> = args
        .iter()
        .map(|a| a as &dyn rusqlite::types::ToSql)
        .collect();
    let mapped = stmt.query_map(&param_refs[..], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, String>(2)?,
        ))
    });
    match mapped {
        Ok(rows) => rows
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string()),
        Err(e) => Err(e.to_string()),
    }
}

/// 搜索候选（去重后）。
#[derive(Debug, Clone)]
pub struct Candidate {
    pub item: Value,
    pub score: f64,
    pub edge: bool,
}

/// 通过全部检查的候选（参与二段阈值挑选）。
#[derive(Debug, Clone)]
struct Viable {
    item: Value,
    score: f64,
    edge: bool,
    diff: i64,
    season: u32,
    has_date: bool,
}

enum RowOutcome {
    Skipped,
    Matched,
    Failed,
    Error(TmdbError),
}

/// `rowToVod`：库里存的 trimmed JSON + first_seen_at。
pub fn vod_from_json(json: &str) -> Vod {
    serde_json::from_str::<Vod>(json).unwrap_or_default()
}

/// 源站年份：`vod_year` 优先，其次 `vod_pubdate`。
pub fn source_year(vod: &Vod) -> i32 {
    let y = year_of(vod.vod_year.as_deref());
    if y != 0 {
        y
    } else {
        year_of(vod.vod_pubdate.as_deref())
    }
}

/// 源站类型：电影库 → movie，其余 → tv。
pub fn source_type(vod: &Vod, cfg: &SourceConfig) -> MediaType {
    if is_movie(vod, cfg) {
        MediaType::Movie
    } else {
        MediaType::Tv
    }
}

/// 源站季号：电影 0，剧集取标题里的季号。
pub fn source_season(vod: &Vod, cfg: &SourceConfig) -> i64 {
    if is_movie(vod, cfg) {
        0
    } else {
        season_of(vod.vod_name.as_deref()) as i64
    }
}

/// 增量游标：读 meta（`tmdb_incremental_cursor`，旧版 `tmdb_incremental_since`）。
fn read_inc_cursor(db: &Db) -> Option<Cursor> {
    if let Some(raw) = db::meta_get(db, "tmdb_incremental_cursor") {
        if let Ok(c) = serde_json::from_str::<Cursor>(&raw) {
            if c.first_seen >= 0 && c.vod_id >= 0 {
                return Some(c);
            }
        }
    }
    let since: i64 = db::meta_get(db, "tmdb_incremental_since")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    if since > 0 {
        Some(Cursor {
            first_seen: since,
            vod_id: 0,
        })
    } else {
        None
    }
}

static AIRDATE_EXTRA_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"发布会|抢鲜|速看版|预告|花絮|番外|特辑|先导片|加更|采访|幕后|彩排").unwrap()
});
static AIRDATE_DATE_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(19|20)(\d{2})(0[1-9]|1[0-2])(0[1-9]|[12]\d|3[01])").unwrap());

/// 集标签里的播出日期 → `YYYY-MM-DD`；花絮类标签或非法日期返回 None。
pub fn date_of_label(label: &str) -> Option<String> {
    if label.is_empty() || AIRDATE_EXTRA_RE.is_match(label) {
        return None;
    }
    let m = AIRDATE_DATE_RE.find(label)?;
    let s = m.as_str();
    let y: i32 = s[0..4].parse().ok()?;
    let mo: u32 = s[4..6].parse().ok()?;
    let d: u32 = s[6..8].parse().ok()?;
    let dt = NaiveDate::from_ymd_opt(y, mo, d)?;
    Some(dt.format("%Y-%m-%d").to_string())
}

/// 季详情 → 播出日期 → 集号表；同一天多集时该日期记 None。
pub fn air_map_of_season(sea: &Value) -> HashMap<String, Option<i64>> {
    let mut map = HashMap::new();
    let eps = sea
        .get("episodes")
        .and_then(|e| e.as_array())
        .cloned()
        .unwrap_or_default();
    let mut counts: HashMap<String, i64> = HashMap::new();
    for ep in &eps {
        if let Some(ad) = ep.get("air_date").and_then(|a| a.as_str()) {
            *counts.entry(ad.to_string()).or_insert(0) += 1;
        }
    }
    for ep in &eps {
        let Some(ad) = ep.get("air_date").and_then(|a| a.as_str()) else {
            continue;
        };
        let n = ep.get("episode_number").and_then(|v| v.as_i64());
        map.insert(
            ad.to_string(),
            if counts.get(ad).copied().unwrap_or(0) == 1 {
                n
            } else {
                None
            },
        );
    }
    map
}

/// 空壳条目：只有 1 季、1 集、且没有任何播出年。
pub fn is_stub_details(d: &Value) -> bool {
    let seasons: Vec<&Value> = d
        .get("seasons")
        .and_then(|s| s.as_array())
        .map(|arr| {
            arr.iter()
                .filter(|s| {
                    s.get("season_number")
                        .and_then(|n| n.as_i64())
                        .unwrap_or(-1)
                        != 0
                })
                .collect()
        })
        .unwrap_or_default();
    if seasons.len() != 1 {
        return false;
    }
    if seasons[0]
        .get("episode_count")
        .and_then(|v| v.as_i64())
        .unwrap_or(-1)
        != 1
    {
        return false;
    }
    if year_of(d.get("first_air_date").and_then(|a| a.as_str())) > 0 {
        return false;
    }
    if year_of(seasons[0].get("air_date").and_then(|a| a.as_str())) > 0 {
        return false;
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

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
                { "type": 2, "name": "连续剧", "collection": "tvshows", "tmdb": true },
                { "type": 4, "name": "动漫", "collection": "tvshows", "tmdb": true },
                { "type": 3, "name": "综艺", "collection": "tvshows", "tmdb": true }
            ],
            "subgenres": {}
        }))
    }

    fn insert_item(db: &Db, vod_id: i64, type_id_1: i64, name: &str, first_seen: i64) {
        let json = serde_json::json!({
            "vod_id": vod_id, "vod_name": name, "type_id": type_id_1, "type_id_1": type_id_1,
            "vod_time": "2026-12-30 10:00:00", "vod_time_add": 1700000000,
            "vod_year": "2022", "vod_lang": "国语"
        })
        .to_string();
        db.lock().execute(
            "INSERT INTO items(vod_id,type_id,type_id_1,name,sub,year,vod_time,vod_time_add,first_seen_at,json,score,play_hash) \
             VALUES(?1,?2,?3,?4,'',2022,'2026-12-30 10:00:00',1700000000,?5,?6,NULL,'')",
            rusqlite::params![vod_id, type_id_1, type_id_1, name, first_seen, json],
        )
        .unwrap();
    }

    fn vod(name: &str, type_id_1: i64, year: &str) -> Vod {
        Vod {
            vod_id: Some(1),
            vod_name: Some(name.to_string()),
            vod_sub: None,
            vod_year: Some(year.to_string()),
            vod_pubdate: None,
            type_id: Some(type_id_1),
            type_id_1: Some(type_id_1),
            vod_play_from: None,
            vod_play_url: None,
            vod_serial: None,
            vod_total: None,
            ..Default::default()
        }
    }

    /// 本地 mock TMDB：路由表 key 形如 `search/tv:超级飞侠:1`、`tv/71026`、
    /// `tv/71026/season/2`、`movie/44731`、`configuration`；未注册的搜索
    /// 返回空结果（TMDB 搜不到是 200 空列表，不是 404），未注册的详情返回 404。
    struct MockTmdb {
        routes: Arc<std::sync::Mutex<HashMap<String, (u16, Value)>>>,
        hits: Arc<AtomicUsize>,
    }

    impl MockTmdb {
        async fn new(routes: HashMap<String, (u16, Value)>) -> (Self, String) {
            let mock = Self {
                routes: Arc::new(std::sync::Mutex::new(routes)),
                hits: Arc::new(AtomicUsize::new(0)),
            };
            let routes2 = mock.routes.clone();
            let hits2 = mock.hits.clone();
            let app = axum::Router::new().route(
                "/3/{*path}",
                axum::routing::get(move |req: axum::http::Request<axum::body::Body>| {
                    let routes2 = routes2.clone();
                    let hits2 = hits2.clone();
                    async move {
                        hits2.fetch_add(1, Ordering::SeqCst);
                        let uri = req.uri().clone();
                        let path = uri.path().trim_start_matches("/3/").to_string();
                        let params: HashMap<String, String> =
                            axum::extract::Query::<HashMap<String, String>>::try_from_uri(&uri)
                                .map(|q| q.0)
                                .unwrap_or_default();
                        let key = if path.starts_with("search/") {
                            let q = params.get("query").cloned().unwrap_or_default();
                            let page = params
                                .get("page")
                                .cloned()
                                .unwrap_or_else(|| "1".to_string());
                            format!("{}:{}:{}", path, q, page)
                        } else {
                            path.clone()
                        };
                        let routes = routes2.lock().unwrap();
                        let (status, body) = match routes.get(&key) {
                            Some((s, b)) => (*s, b.clone()),
                            None => {
                                if path.starts_with("search/") {
                                    (
                                        200,
                                        serde_json::json!({ "results": [], "total_results": 0 }),
                                    )
                                } else {
                                    (404, serde_json::json!({ "status_message": "Not Found" }))
                                }
                            }
                        };
                        (
                            axum::http::StatusCode::from_u16(status).unwrap(),
                            [("content-type", "application/json")],
                            body.to_string(),
                        )
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let port = listener.local_addr().unwrap().port();
            tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (mock, format!("http://127.0.0.1:{}/3", port))
        }

        fn hits(&self) -> usize {
            self.hits.load(Ordering::SeqCst)
        }
    }

    fn matcher_with_mock(db: &Db, base: String) -> Matcher {
        let mut m = Matcher::new(db, test_cfg(), "test-secret".to_string());
        m.client = Some(TmdbClient::new(base, "abc123".to_string()).unwrap());
        m.enabled = true;
        m.delay_ms = 0;
        m
    }

    fn search_result(items: Vec<Value>) -> (u16, Value) {
        (
            200,
            serde_json::json!({ "results": items, "total_results": items.len() }),
        )
    }

    #[test]
    fn date_of_label_cases() {
        assert_eq!(date_of_label("20261226期"), Some("2026-12-26".to_string()));
        assert_eq!(
            date_of_label("第20261226期"),
            Some("2026-12-26".to_string())
        );
        assert_eq!(
            date_of_label("20261226第3期中"),
            Some("2026-12-26".to_string())
        );
        assert_eq!(date_of_label("20260230"), None); // 非法日期
        assert_eq!(date_of_label("20261301"), None); // 13 月
        assert_eq!(date_of_label("20261226花絮"), None); // 花絮类
        assert_eq!(date_of_label("发布会20261226"), None);
        assert_eq!(date_of_label(""), None);
    }

    #[test]
    fn air_map_of_season_unique_and_dup() {
        let sea = serde_json::json!({
            "episodes": [
                { "episode_number": 1, "air_date": "2026-12-16" },
                { "episode_number": 2, "air_date": "2026-12-23" },
                { "episode_number": 3, "air_date": "2026-12-23" },
                { "episode_number": 4 }
            ]
        });
        let map = air_map_of_season(&sea);
        assert_eq!(map.get("2026-12-16"), Some(&Some(1)));
        assert_eq!(map.get("2026-12-23"), Some(&None)); // 同一天两集 → 定不了
        assert_eq!(map.len(), 2);
    }

    #[test]
    fn stub_details_cases() {
        // 空壳：1 季 1 集、无播出年
        let stub = serde_json::json!({
            "first_air_date": null,
            "seasons": [{ "season_number": 1, "episode_count": 1, "air_date": null }]
        });
        assert!(is_stub_details(&stub));
        // 有首播年 → 不是空壳
        let real = serde_json::json!({
            "first_air_date": "2017-09-01",
            "seasons": [{ "season_number": 1, "episode_count": 1, "air_date": null }]
        });
        assert!(!is_stub_details(&real));
        // 两季 → 不是空壳
        let two = serde_json::json!({
            "first_air_date": null,
            "seasons": [
                { "season_number": 1, "episode_count": 1, "air_date": null },
                { "season_number": 2, "episode_count": 1, "air_date": null }
            ]
        });
        assert!(!is_stub_details(&two));
        // 第 0 季不算
        let with_specials = serde_json::json!({
            "first_air_date": null,
            "seasons": [
                { "season_number": 0, "episode_count": 5, "air_date": null },
                { "season_number": 1, "episode_count": 1, "air_date": null }
            ]
        });
        assert!(is_stub_details(&with_specials));
    }

    #[tokio::test]
    async fn series_span_uses_seasons_and_first_air_date() {
        let mut routes = HashMap::new();
        routes.insert(
            "tv/71026".to_string(),
            (
                200,
                serde_json::json!({
                    "first_air_date": "2017-09-01",
                    "seasons": [
                        { "season_number": 0, "air_date": "2026-12-25" },
                        { "season_number": 1, "air_date": "2017-09-01" },
                        { "season_number": 2, "air_date": "2017-10-01" },
                        { "season_number": 10, "air_date": "2026-01-01" },
                        { "season_number": 17, "air_date": null }
                    ]
                }),
            ),
        );
        routes.insert("tv/999".to_string(), (404, serde_json::json!({})));
        let (mock, base) = MockTmdb::new(routes).await;
        let db = mem_db();
        let mut m = matcher_with_mock(&db, base);
        assert_eq!(m.series_span(71026).await.unwrap(), Some((2017, 2026)));
        assert_eq!(m.series_span(999).await.unwrap(), None);
        let _ = mock;
    }

    #[tokio::test]
    async fn super_wings_s2_span_fallback() {
        // 超飞 S2：源站年 2022，季年 2017，跨度 2017–2026 兜住 → 71026 S2
        let mut routes = HashMap::new();
        routes.insert(
            "search/tv:超级飞侠:1".to_string(),
            search_result(vec![serde_json::json!({
                "id": 71026, "name": "超级飞侠", "first_air_date": "2017-09-01", "popularity": 10
            })]),
        );
        routes.insert(
            "tv/71026/season/2".to_string(),
            (200, serde_json::json!({ "air_date": "2017-10-01" })),
        );
        routes.insert(
            "tv/71026".to_string(),
            (
                200,
                serde_json::json!({
                    "first_air_date": "2017-09-01",
                    "seasons": [
                        { "season_number": 1, "air_date": "2017-09-01" },
                        { "season_number": 2, "air_date": "2017-10-01" },
                        { "season_number": 10, "air_date": "2026-01-01" }
                    ]
                }),
            ),
        );
        let (_mock, base) = MockTmdb::new(routes).await;
        let db = mem_db();
        let mut m = matcher_with_mock(&db, base);
        let v = vod("超级飞侠第二季", 2, "2022");
        let r = m.auto_match(&v).await.unwrap().expect("应匹配到");
        assert_eq!(r.tmdb_id, 71026);
        assert_eq!(r.media_type, "tv");
        assert_eq!(r.season, 2);
        assert_eq!(r.score, 1.0);
    }

    #[tokio::test]
    async fn season_404_and_stub_candidates_are_skipped() {
        // 候选 A：标题无季号，源站季号 2，查季 404 → 跳过
        // 候选 B：标题带“第一季”，是空壳 → 跳过；剩下无候选 → None
        let mut routes = HashMap::new();
        routes.insert(
            "search/tv:超级飞侠:1".to_string(),
            search_result(vec![
                serde_json::json!({ "id": 279960, "name": "超级飞侠", "first_air_date": null, "popularity": 9 }),
                serde_json::json!({ "id": 232317, "name": "超级飞侠 第一季", "first_air_date": null, "popularity": 8 }),
            ]),
        );
        routes.insert(
            "tv/232317/season/1".to_string(),
            (200, serde_json::json!({ "air_date": null })),
        );
        routes.insert(
            "tv/232317".to_string(),
            (
                200,
                serde_json::json!({
                    "first_air_date": null,
                    "seasons": [{ "season_number": 1, "episode_count": 1, "air_date": null }]
                }),
            ),
        );
        // 279960 的 S2 查季 404（路由表里没有 → 默认 404）
        let (_mock, base) = MockTmdb::new(routes).await;
        let db = mem_db();
        let mut m = matcher_with_mock(&db, base);
        let v = vod("超级飞侠第二季", 2, "2022");
        assert!(m.auto_match(&v).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn movie_year_weak_single_candidate_matches() {
        // 火烧岛：源站年 2022（重映年），实为 1991 年版；标题分 1.0 且唯一 → 放行
        let mut routes = HashMap::new();
        routes.insert(
            "search/movie:火烧岛:1".to_string(),
            search_result(vec![serde_json::json!({
                "id": 12345, "title": "火烧岛", "release_date": "1991-01-01", "popularity": 5
            })]),
        );
        let (_mock, base) = MockTmdb::new(routes).await;
        let db = mem_db();
        let mut m = matcher_with_mock(&db, base);
        let v = vod("火烧岛", 1, "2022");
        let r = m.auto_match(&v).await.unwrap().expect("弱候选应放行");
        assert_eq!(r.tmdb_id, 12345);
        assert_eq!(r.media_type, "movie");
        assert_eq!(r.season, 0);
    }

    #[tokio::test]
    async fn edge_candidates_pick_closer_year() {
        // 两个 0.7166 分的边缘候选：年份更近的赢
        let mut routes = HashMap::new();
        routes.insert(
            "search/tv:宝可梦:1".to_string(),
            search_result(vec![
                serde_json::json!({ "id": 1001, "name": "精灵宝可梦超级愿望", "first_air_date": "2010-09-23", "popularity": 5 }),
                serde_json::json!({ "id": 1002, "name": "精灵宝可梦超级愿望", "first_air_date": "2015-09-23", "popularity": 9 }),
            ]),
        );
        for (id, date) in [(1001, "2010-09-23"), (1002, "2015-09-23")] {
            routes.insert(
                format!("tv/{}/season/1", id),
                (200, serde_json::json!({ "air_date": date })),
            );
            routes.insert(
                format!("tv/{}", id),
                (
                    200,
                    serde_json::json!({
                        "first_air_date": date,
                        "seasons": [{ "season_number": 1, "episode_count": 50, "air_date": date }]
                    }),
                ),
            );
        }
        let (_mock, base) = MockTmdb::new(routes).await;
        let db = mem_db();
        let mut m = matcher_with_mock(&db, base);
        let v = vod("宝可梦", 2, "2010");
        let r = m.auto_match(&v).await.unwrap().expect("应匹配到年份近的");
        assert_eq!(r.tmdb_id, 1001);
    }

    #[tokio::test]
    async fn cross_type_margin_keeps_movie() {
        // 电影 0.775 vs 系列 0.8625：差 0.0875 < 0.1，电影不被抢走
        let mut routes = HashMap::new();
        routes.insert(
            "search/movie:海贼王:1".to_string(),
            search_result(vec![serde_json::json!({
                "id": 100, "title": "海贼王大电影", "release_date": "2022-01-01", "popularity": 1
            })]),
        );
        routes.insert(
            "search/tv:海贼王:1".to_string(),
            search_result(vec![serde_json::json!({
                "id": 200, "name": "海贼王女", "first_air_date": "2022-01-01", "popularity": 1
            })]),
        );
        routes.insert(
            "tv/200/season/1".to_string(),
            (200, serde_json::json!({ "air_date": "2022-01-01" })),
        );
        routes.insert(
            "tv/200".to_string(),
            (
                200,
                serde_json::json!({
                    "first_air_date": "2022-01-01",
                    "seasons": [{ "season_number": 1, "episode_count": 24, "air_date": "2022-01-01" }]
                }),
            ),
        );
        let (_mock, base) = MockTmdb::new(routes).await;
        let db = mem_db();
        let mut m = matcher_with_mock(&db, base);
        let v = vod("海贼王", 1, "2022");
        let r = m.auto_match(&v).await.unwrap().expect("应匹配到电影");
        assert_eq!(r.tmdb_id, 100);
        assert_eq!(r.media_type, "movie");
    }

    #[tokio::test]
    async fn cross_type_margin_lets_better_tv_win() {
        // 电影 0.775 vs 系列 1.0：差 0.225 > 0.1，系列抢走
        let mut routes = HashMap::new();
        routes.insert(
            "search/movie:海贼王:1".to_string(),
            search_result(vec![serde_json::json!({
                "id": 100, "title": "海贼王大电影", "release_date": "2022-01-01", "popularity": 1
            })]),
        );
        routes.insert(
            "search/tv:海贼王:1".to_string(),
            search_result(vec![serde_json::json!({
                "id": 200, "name": "海贼王", "first_air_date": "2022-01-01", "popularity": 1
            })]),
        );
        routes.insert(
            "tv/200/season/1".to_string(),
            (200, serde_json::json!({ "air_date": "2022-01-01" })),
        );
        routes.insert(
            "tv/200".to_string(),
            (
                200,
                serde_json::json!({
                    "first_air_date": "2022-01-01",
                    "seasons": [{ "season_number": 1, "episode_count": 24, "air_date": "2022-01-01" }]
                }),
            ),
        );
        let (_mock, base) = MockTmdb::new(routes).await;
        let db = mem_db();
        let mut m = matcher_with_mock(&db, base);
        let v = vod("海贼王", 1, "2022");
        let r = m.auto_match(&v).await.unwrap().expect("应匹配到系列");
        assert_eq!(r.tmdb_id, 200);
        assert_eq!(r.media_type, "tv");
    }

    #[tokio::test]
    async fn manual_match_validates_season() {
        let mut routes = HashMap::new();
        routes.insert(
            "tv/71026".to_string(),
            (
                200,
                serde_json::json!({
                    "name": "超级飞侠",
                    "first_air_date": "2017-09-01",
                    "seasons": [
                        { "season_number": 1 }, { "season_number": 2 }, { "season_number": 10 }
                    ]
                }),
            ),
        );
        routes.insert(
            "movie/44731".to_string(),
            (
                200,
                serde_json::json!({ "title": "海贼王剧场版9", "release_date": "2009-01-01" }),
            ),
        );
        let (_mock, base) = MockTmdb::new(routes).await;
        let db = mem_db();
        let mut m = matcher_with_mock(&db, base);
        let v = vod("超级飞侠第二季", 2, "2022");
        // 季号 2 存在 → 通过
        let r = m
            .manual_match(&v, "71026", Some("tv"), Some(2))
            .await
            .unwrap();
        assert_eq!((r.tmdb_id, r.season), (71026, 2));
        // 季号 99 不存在 → 400
        let e = m
            .manual_match(&v, "71026", Some("tv"), Some(99))
            .await
            .unwrap_err();
        assert!(matches!(e, TmdbError::Status(400, _)), "{}", e);
        // 电影不存季号
        let r2 = m
            .manual_match(&v, "44731", Some("movie"), Some(5))
            .await
            .unwrap();
        assert_eq!(r2.season, 0);
        // 坏 ID → 400；不存在的 ID → 404
        assert!(m.manual_match(&v, "abc", None, None).await.is_err());
        let e2 = m
            .manual_match(&v, "123456789", None, None)
            .await
            .unwrap_err();
        assert!(matches!(e2, TmdbError::Status(404, _)), "{}", e2);
    }

    #[tokio::test]
    async fn match_vod_persists_and_skips_second_call() {
        let mut routes = HashMap::new();
        routes.insert(
            "search/tv:超级飞侠:1".to_string(),
            search_result(vec![serde_json::json!({
                "id": 71026, "name": "超级飞侠", "first_air_date": "2017-09-01", "popularity": 10
            })]),
        );
        routes.insert(
            "tv/71026/season/2".to_string(),
            (200, serde_json::json!({ "air_date": "2017-10-01" })),
        );
        routes.insert(
            "tv/71026".to_string(),
            (
                200,
                serde_json::json!({
                    "first_air_date": "2017-09-01",
                    "seasons": [
                        { "season_number": 1, "air_date": "2017-09-01" },
                        { "season_number": 2, "air_date": "2017-10-01" },
                        { "season_number": 10, "air_date": "2026-01-01" }
                    ]
                }),
            ),
        );
        let (mock, base) = MockTmdb::new(routes).await;
        let db = mem_db();
        let mut m = matcher_with_mock(&db, base);
        let mut v = vod("超级飞侠第二季", 2, "2022");
        v.vod_id = Some(7);
        let rec = m
            .match_vod(&db, &v, MatchOpts::default())
            .await
            .unwrap()
            .expect("应匹配到");
        assert_eq!(rec.tmdb_id, 71026);
        assert_eq!(rec.source, "auto");
        assert!(m.map.contains_key(&7));
        // 第二次不调 API
        let hits_before = mock.hits();
        let rec2 = m
            .match_vod(&db, &v, MatchOpts::default())
            .await
            .unwrap()
            .expect("应直接返回已有记录");
        assert_eq!(rec2.tmdb_id, 71026);
        assert_eq!(mock.hits(), hits_before, "第二次不应再调 TMDB");
        // force 重新匹配：走完整流程（清掉搜索缓存后应重新调 TMDB）
        m.search_cache.clear();
        let rec3 = m
            .match_vod(
                &db,
                &v,
                MatchOpts {
                    force: true,
                    ..Default::default()
                },
            )
            .await
            .unwrap()
            .expect("force 应重新匹配");
        assert_eq!(rec3.tmdb_id, 71026);
        assert!(mock.hits() > hits_before);
    }

    #[tokio::test]
    async fn match_vod_no_match_records_failure() {
        let (_mock, base) = MockTmdb::new(HashMap::new()).await;
        let db = mem_db();
        let mut m = matcher_with_mock(&db, base);
        let mut v = vod("根本不存在的片名xyz", 2, "2022");
        v.vod_id = Some(9);
        let r = m.match_vod(&db, &v, MatchOpts::default()).await.unwrap();
        assert!(r.is_none());
        assert_eq!(tmdb::failed_count(&db), 1);
    }

    #[tokio::test]
    async fn run_full_processes_and_skips_matched() {
        let mut routes = HashMap::new();
        routes.insert(
            "search/tv:超级飞侠:1".to_string(),
            search_result(vec![serde_json::json!({
                "id": 71026, "name": "超级飞侠", "first_air_date": "2017-09-01", "popularity": 10
            })]),
        );
        routes.insert(
            "tv/71026/season/2".to_string(),
            (200, serde_json::json!({ "air_date": "2017-10-01" })),
        );
        routes.insert(
            "tv/71026".to_string(),
            (
                200,
                serde_json::json!({
                    "first_air_date": "2017-09-01",
                    "seasons": [
                        { "season_number": 1, "air_date": "2017-09-01" },
                        { "season_number": 2, "air_date": "2017-10-01" }
                    ]
                }),
            ),
        );
        let (mock, base) = MockTmdb::new(routes).await;
        let db = mem_db();
        // 3 条：最新的一条已匹配（应跳过不调 API），其余两条待匹配
        insert_item(&db, 1, 2, "超级飞侠第二季", 3000);
        insert_item(&db, 2, 2, "根本不存在的片名xyz", 2000);
        insert_item(&db, 3, 2, "超级飞侠第二季", 1000);
        // 预置第 1 条的匹配
        db.lock().execute(
            "INSERT INTO tmdb_matches(vod_id,tmdb_id,media_type,season,source,title,year,matched_at) \
             VALUES(1,71026,'tv',2,'manual','超级飞侠',2017,0)",
            [],
        )
        .unwrap();
        let mut m = matcher_with_mock(&db, base);
        assert!(m.start_full(&db, true).unwrap());
        loop {
            match m.step_full(&db).await {
                LoopStep::Done | LoopStep::Stopped => break,
                _ => {}
            }
        }
        assert_eq!(m.full.processed, 3);
        assert_eq!(m.full.matched, 1); // 只有第 3 条新匹配
        assert_eq!(m.full.skipped, 1);
        assert_eq!(m.full.failed, 1); // 第 2 条匹配不上
        assert!(m.full.done);
        assert_eq!(m.matched_count(&db), 2);
        assert!(mock.hits() > 0);
        // 游标落到最老一条
        let cursor = db::meta_get(&db, "tmdb_full_cursor").unwrap();
        assert!(cursor.contains("\"vod_id\":3"), "{}", cursor);
    }

    #[tokio::test]
    async fn run_incremental_advances_cursor() {
        let mut routes = HashMap::new();
        routes.insert(
            "search/tv:超级飞侠:1".to_string(),
            search_result(vec![serde_json::json!({
                "id": 71026, "name": "超级飞侠", "first_air_date": "2017-09-01", "popularity": 10
            })]),
        );
        routes.insert(
            "tv/71026/season/2".to_string(),
            (200, serde_json::json!({ "air_date": "2017-10-01" })),
        );
        routes.insert(
            "tv/71026".to_string(),
            (
                200,
                serde_json::json!({
                    "first_air_date": "2017-09-01",
                    "seasons": [
                        { "season_number": 1, "air_date": "2017-09-01" },
                        { "season_number": 2, "air_date": "2017-10-01" }
                    ]
                }),
            ),
        );
        let (_mock, base) = MockTmdb::new(routes).await;
        let db = mem_db();
        insert_item(&db, 1, 2, "超级飞侠第二季", 1000);
        insert_item(&db, 2, 2, "超级飞侠第二季", 2000);
        // 游标从 0 开始
        db::meta_set(
            &db,
            "tmdb_incremental_cursor",
            r#"{"first_seen":0,"vod_id":0}"#,
        )
        .unwrap();
        let mut m = matcher_with_mock(&db, base);
        assert!(m.begin_incremental(&db));
        loop {
            match m.step_incremental(&db).await {
                LoopStep::Done | LoopStep::Stopped => break,
                _ => {}
            }
        }
        assert_eq!(m.inc.processed, 2);
        assert_eq!(m.inc.matched, 2);
        assert_eq!(m.inc_cursor.unwrap().vod_id, 2);
        // 第二轮无新条目
        assert!(m.begin_incremental(&db));
        loop {
            match m.step_incremental(&db).await {
                LoopStep::Done | LoopStep::Stopped => break,
                _ => {}
            }
        }
        assert_eq!(m.inc.processed, 0);
    }

    #[tokio::test]
    async fn run_retry_failed_snapshots_once() {
        let mut routes = HashMap::new();
        routes.insert(
            "search/tv:超级飞侠:1".to_string(),
            search_result(vec![serde_json::json!({
                "id": 71026, "name": "超级飞侠", "first_air_date": "2017-09-01", "popularity": 10
            })]),
        );
        routes.insert(
            "tv/71026/season/2".to_string(),
            (200, serde_json::json!({ "air_date": "2017-10-01" })),
        );
        routes.insert(
            "tv/71026".to_string(),
            (
                200,
                serde_json::json!({
                    "first_air_date": "2017-09-01",
                    "seasons": [
                        { "season_number": 1, "air_date": "2017-09-01" },
                        { "season_number": 2, "air_date": "2017-10-01" }
                    ]
                }),
            ),
        );
        let (_mock, base) = MockTmdb::new(routes).await;
        let db = mem_db();
        insert_item(&db, 1, 2, "超级飞侠第二季", 1000);
        insert_item(&db, 2, 2, "根本不存在的片名xyz", 2000);
        tmdb::mark_failed(&db, 1, "未匹配");
        tmdb::mark_failed(&db, 2, "未匹配");
        let mut m = matcher_with_mock(&db, base);
        assert!(m.begin_retry_failed(&db));
        loop {
            match m.step_retry_failed(&db).await {
                LoopStep::Done | LoopStep::Stopped => break,
                _ => {}
            }
        }
        assert_eq!(m.retry.processed, 2);
        assert_eq!(m.retry.matched, 1);
        assert_eq!(m.retry.failed, 1);
        // 匹配上的清掉失败记录，匹配不上的还留在表里
        assert_eq!(tmdb::failed_count(&db), 1);
    }
}
