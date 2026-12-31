//! 共享状态与后台任务驱动。
//!
//! - `AppState`：axum 的共享状态（`Arc<AppState>`），DB、matcher、
//!   画质探测、同步状态、日志环、面板 HTML 都在这里。
//! - 后台任务：匹配器单步驱动、同步轮询、画质探测单步驱动——每次
//!   `step_*` 后放锁，调了 TMDB 才 sleep，面板/Emby 请求不被卡住。
//! - 面板 HTML：编译时把 `panel/` 的 CSS/JS 内联进 index.html
//!  （与 Node 版 `build.js` 同做法）。

use crate::config::Config;
use crate::db::Db;
use crate::matcher::engine::{LoopStep, Matcher};
use crate::playback::PlaySessions;
use crate::quality::probe::{probe_step, ProbeState, ProbeStep, QualityProbe};
use crate::query::CountCache;
use crate::source::{SourceClient, SourceConfig};
use crate::sync::{run_sync, SyncOptions, SyncState};
use crate::users::UserStore;
use serde::Serialize;
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// 面板 HTML：编译时内联 CSS/JS（与 Node 版 `build.js` 同做法）。
pub fn build_panel_html() -> String {
    const HTML: &str = include_str!("../panel/index.html");
    const CSS: &str = include_str!("../panel/panel.css");
    const JS: &str = include_str!("../panel/panel.js");
    HTML.replacen("/*@CSS@*/", CSS, 1)
        .replacen("/*@JS@*/", JS, 1)
}

/// 面板日志条目：与 Node 版 `LOG_BUF` 同形 `{at, level, text}`，
/// 前端 `panel.js loadLogs()` 只认这个形状（读 `d.items`，`at` 是毫秒时间戳，
/// `level` 为 `log`/`warn`/`error`，`text` 最长 500 字）。
#[derive(Clone, Serialize)]
pub struct LogEntry {
    pub at: i64,
    pub level: &'static str,
    pub text: String,
}

/// 日志环（面板 `/panel/api/logs` 取后 300 条；同时打到 stderr）。
pub struct Logs {
    inner: Mutex<VecDeque<LogEntry>>,
}

impl Logs {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(VecDeque::new()),
        }
    }

    pub fn push(&self, msg: String) {
        self.push_level("log", msg);
    }

    pub fn push_level(&self, level: &'static str, msg: String) {
        eprintln!("{}", msg);
        // 与 Node 版 `text.slice(0, 500)` 一致：只截断入库文本，控制台仍打全文
        let text: String = msg.chars().take(500).collect();
        let entry = LogEntry {
            at: chrono::Local::now().timestamp_millis(),
            level,
            text,
        };
        let mut q = self.inner.lock().unwrap();
        q.push_back(entry);
        while q.len() > 500 {
            q.pop_front();
        }
    }

    pub fn last(&self, n: usize) -> Vec<LogEntry> {
        let q = self.inner.lock().unwrap();
        q.iter()
            .rev()
            .take(n)
            .cloned()
            .collect::<Vec<_>>()
            .into_iter()
            .rev()
            .collect()
    }
}

/// 同步状态快照：同步跑的时候 `sync_state` 的锁被驱动任务占住，面板
/// 状态接口读这份快照，不阻塞。
pub struct SyncSnapshot {
    pub running: AtomicBool,
    pub started_at: Mutex<Option<String>>,
    pub last_finished_at: Mutex<Option<String>>,
    pub last_stats: Mutex<Option<Value>>,
}

impl SyncSnapshot {
    pub fn new() -> Self {
        Self {
            running: AtomicBool::new(false),
            started_at: Mutex::new(None),
            last_finished_at: Mutex::new(None),
            last_stats: Mutex::new(None),
        }
    }
}

pub struct AppState {
    pub db: Db,
    pub cfg: Config,
    pub source_cfg: SourceConfig,
    pub source: SourceClient,
    /// HLS 探测 / 图片抓取共用的 reqwest 客户端。
    pub http: reqwest::Client,
    pub matcher: tokio::sync::Mutex<Matcher>,
    pub users: UserStore,
    pub sessions: PlaySessions,
    pub probe_state: Arc<ProbeState>,
    pub quality_probe: tokio::sync::Mutex<QualityProbe>,
    pub sync_state: tokio::sync::Mutex<SyncState>,
    pub sync_snapshot: SyncSnapshot,
    pub count_cache: CountCache,
    pub logs: Logs,
    /// TMDB 海报缓存（`type/id/season` → poster_path），上限 2000 条。
    pub poster_cache: tokio::sync::Mutex<HashMap<String, Option<String>>>,
    pub panel_html: String,
    /// 面板可改的显示名（`server_name`）；SERVER_ID / SECRET 仍用启动时的基准名。
    pub server_name: tokio::sync::RwLock<String>,
    /// 同步完成后 1.5 秒跑增量匹配（Node 版 `scheduleTmdbIncremental`）。
    pub tmdb_incremental_at: tokio::sync::Mutex<Option<Instant>>,
    /// 更新器状态（`updater` 模块）。
    pub update: tokio::sync::Mutex<crate::updater::UpdateState>,
}

impl AppState {
    pub fn server_id(&self) -> String {
        crate::users::server_id(&self.cfg.server_name)
    }

    pub fn secret(&self) -> String {
        self.cfg.secret()
    }

    /// 面板登录会话 token：`exp.HMAC(SECRET, 'panel:' + PANEL_PASSWORD + ':' + exp)`。
    pub fn panel_session_token(&self, exp: i64) -> String {
        use hmac::{Hmac, Mac};
        use sha2::Sha256;
        let msg = format!("panel:{}:{}", self.cfg.panel_password, exp);
        let mut m = Hmac::<Sha256>::new_from_slice(self.secret().as_bytes()).expect("hmac key");
        m.update(msg.as_bytes());
        let sig = m.finalize().into_bytes();
        format!(
            "{}.{}",
            exp,
            sig.iter().map(|b| format!("{:02x}", b)).collect::<String>()
        )
    }

    pub fn panel_authed(&self, cookie: Option<&str>) -> bool {
        let Some(token) = cookie else {
            return false;
        };
        let Some((exp_s, sig)) = token.split_once('.') else {
            return false;
        };
        let Ok(exp) = exp_s.parse::<i64>() else {
            return false;
        };
        if exp <= crate::users::now_ms() {
            return false;
        }
        self.panel_session_token(exp) == token && !sig.is_empty()
    }
}

// ---------------- 后台任务 ----------------

/// 匹配器驱动：全量 → 增量 → 失败重试，单步跑、放锁、调了 TMDB 才 sleep。
/// 同步完成后 1.5 秒自动跑增量（Node 版 `scheduleTmdbIncremental`）。
pub async fn matcher_driver(state: Arc<AppState>) {
    loop {
        tokio::time::sleep(Duration::from_millis(200)).await;
        // 同步完成后的增量触发
        {
            let mut slot = state.tmdb_incremental_at.lock().await;
            if let Some(at) = *slot {
                if Instant::now() >= at {
                    *slot = None;
                    let mut m = state.matcher.lock().await;
                    if m.enabled {
                        m.begin_incremental(&state.db);
                    }
                }
            }
        }
        let mut m = state.matcher.lock().await;
        let step = if m.full.running {
            Some((m.step_full(&state.db).await, m.delay_ms))
        } else if m.inc.running {
            Some((m.step_incremental(&state.db).await, m.delay_ms))
        } else if m.retry.running {
            Some((m.step_retry_failed(&state.db).await, m.delay_ms))
        } else {
            None
        };
        let delay = match step {
            Some((LoopStep::DidApi, d)) => Some(d),
            _ => None,
        };
        drop(m);
        if let Some(d) = delay {
            tokio::time::sleep(Duration::from_millis(d)).await;
        }
    }
}

/// 同步驱动：启动 1 秒后跑一次，之后每 `SYNC_INTERVAL_MIN` 分钟跑一次。
/// `FAKEMBY_NO_SYNC=1` 时不启动（烟雾测试用，默认关闭不影响生产行为）。
pub async fn sync_driver(state: Arc<AppState>) {
    if std::env::var("FAKEMBY_NO_SYNC")
        .map(|v| v == "1")
        .unwrap_or(false)
    {
        return;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    let opts = SyncOptions::from_env();
    let mut first = true;
    loop {
        let reason = if first { "startup" } else { "interval" };
        first = false;
        let mut st = state.sync_state.lock().await;
        state.sync_snapshot.running.store(true, Ordering::SeqCst);
        *state.sync_snapshot.started_at.lock().unwrap() = Some(chrono::Local::now().to_rfc3339());
        let mut deleted: Vec<i64> = Vec::new();
        let out = run_sync(
            &state.source,
            &state.db,
            &state.source_cfg,
            &mut st,
            reason,
            &opts,
            &mut |id| deleted.push(id),
            || {},
        )
        .await;
        state.sync_snapshot.running.store(false, Ordering::SeqCst);
        *state.sync_snapshot.last_finished_at.lock().unwrap() =
            Some(chrono::Local::now().to_rfc3339());
        *state.sync_snapshot.last_stats.lock().unwrap() = st.last_stats.clone();
        drop(st);
        // 删掉的条目清掉内存里的 TMDB 映射
        if !deleted.is_empty() {
            let mut m = state.matcher.lock().await;
            for id in deleted {
                m.delete_map_entry(id);
            }
        }
        // 同步完成后 1.5 秒跑增量匹配
        {
            let mut slot = state.tmdb_incremental_at.lock().await;
            *slot = Some(Instant::now() + Duration::from_millis(1500));
        }
        state.logs.push(format!("[sync] {}", out.to_string()));
        let interval = state.cfg.sync_interval_min.max(1);
        tokio::time::sleep(Duration::from_secs(interval * 60)).await;
    }
}

/// 画质探测驱动：单步跑、放锁，实测/失败一行后 sleep 1.5 秒，
/// 已探测的行直接跳过不睡（与 Node 版同款；之前每步都睡 200ms，
/// 整库一轮要 ~5 小时，Node 是几分钟）。
pub async fn quality_driver(state: Arc<AppState>) {
    loop {
        let mut probe = state.quality_probe.lock().await;
        if !probe.running {
            drop(probe);
            tokio::time::sleep(Duration::from_millis(200)).await;
            continue;
        }
        let outcome = probe_step(
            &state.db,
            &state.source,
            &state.http,
            &state.source_cfg.rewrite_rules,
            &mut probe,
            &state.probe_state,
            &state.logs,
        )
        .await;
        let slow = matches!(outcome, Ok(ProbeStep::Probed) | Ok(ProbeStep::Failed));
        if matches!(outcome, Ok(ProbeStep::Done) | Ok(ProbeStep::Stopped)) {
            probe.running = false;
        }
        drop(probe);
        if slow {
            tokio::time::sleep(Duration::from_millis(
                crate::quality::probe::QUALITY_PROBE_DELAY_MS,
            ))
            .await;
        } else if !matches!(outcome, Ok(ProbeStep::Skipped)) {
            // 跑完/停止/出错：睡 200ms 再看，避免空转
            tokio::time::sleep(Duration::from_millis(200)).await;
        }
    }
}

/// 面板状态用的同步段：从快照 + 库信息拼（不锁 `sync_state`）。
pub fn sync_status_for_panel(state: &AppState) -> Value {
    let cfg = &state.source_cfg;
    let opts = SyncOptions::from_env();
    let mut libraries = serde_json::Map::new();
    for lib in &cfg.libraries {
        libraries.insert(
            lib.name.clone(),
            json!({
                "type": lib.type_id,
                "count": crate::sync::lib_count(&state.db, lib.type_id),
                "fullSyncDone": crate::sync::lib_complete(&state.db, lib.type_id),
                "nextPage": crate::db::meta_get(&state.db, &format!("full_next_page_{}", lib.type_id))
                    .and_then(|s| s.parse::<i64>().ok()).unwrap_or(1),
                "pagecount": crate::db::meta_get(&state.db, &format!("full_pagecount_{}", lib.type_id))
                    .and_then(|s| s.parse::<i64>().ok()).filter(|p| *p > 0),
                "watermark": crate::db::meta_get(&state.db, &format!("watermark_{}", lib.type_id)),
            }),
        );
    }
    let today = crate::sync::today_sync_stats(&state.db);
    json!({
        "dbEnabled": true,
        "running": state.sync_snapshot.running.load(Ordering::SeqCst),
        "startedAt": *state.sync_snapshot.started_at.lock().unwrap(),
        "lastSyncAt": crate::db::meta_get(&state.db, "last_sync_at"),
        "lastFinishedAt": *state.sync_snapshot.last_finished_at.lock().unwrap(),
        "intervalMin": state.cfg.sync_interval_min,
        "overlapMin": opts.overlap_min,
        "maxPagesPerLibrary": opts.max_pages,
        "totalItems": crate::query::total_count(&state.db),
        "today": { "date": today.date, "added": today.added, "updated": today.updated, "synced": today.synced() },
        "libraries": libraries,
        "lastStats": *state.sync_snapshot.last_stats.lock().unwrap(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_keep_node_shape() {
        // 回归：面板日志必须是 Node 同款 `{at, level, text}` 条目，
        // 否则前端 `loadLogs()` 读不到 `d.items`，一直显示“暂无日志”。
        let logs = Logs::new();
        logs.push("[sync] {\"reason\":\"startup\"}".to_string());
        logs.push_level("error", "[sync] 电影 failed: boom".to_string());
        let items = logs.last(300);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].level, "log");
        assert_eq!(items[1].level, "error");
        assert!(items[0].at > 0);
        assert!(items[0].text.contains("[sync]"));
        let v = serde_json::to_value(&items).unwrap();
        assert!(v[0]["at"].is_i64());
        assert_eq!(v[0]["level"], "log");
        assert!(v[0]["text"].as_str().unwrap().contains("[sync]"));
        assert_eq!(v[1]["level"], "error");
        // 文本超 500 字截断（与 Node 版 text.slice(0, 500) 一致）
        logs.push("x".repeat(600));
        assert_eq!(logs.last(300).last().unwrap().text.chars().count(), 500);
        // 环形缓冲只留最近 500 条（之前已有 3 条 + 600 条 = 603 条，丢最老的 103 条）
        for i in 0..600 {
            logs.push(format!("line {}", i));
        }
        let kept = logs.last(500);
        assert_eq!(kept.len(), 500);
        assert!(kept[0].text.contains("line 100"));
    }
}
