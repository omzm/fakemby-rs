//! FAKEMBY（Rust 重写）：MacCMS 源站转 Emby 服务。
//!
//! 模块按职责拆分，对标 Node 版 `src/server/00-14`，但不再打包成单文件：
//! - `config` 环境变量与常量（00）
//! - `db` SQLite 连接、meta 读写；`db::schema` 建表与迁移（01）
//! - `source` 源站客户端与条目类型（04）
//! - `matcher` TMDB 匹配器纯函数（05）：`normalize` / `season` / `score` / `queries`
//! - `sync` 同步：全量/增量、断点续跑（06）
//! - `query` 播放列表查询与画质过滤（07）
//! - `emby` Emby API 仿真（08/09/12）
//! - `playback` 播放解析与缓存（09/11）
//! - `quality` 画质探测：`sps` 分片 SPS 解析、`width` 等效宽度、`probe` HLS 探测与后台循环（11）
//! - `panel` 面板 API（13）；前端静态资源在 `panel/` 目录（沿用 Node 版原样）
//! - `http` 路由与 HTTP 服务（10/14）；`updater` 在线更新器
//! - `state` 共享状态与后台任务驱动
//!
//! 移植进度见 `ROADMAP.md`。已移植的模块以 Node 版单测为规约，
//! 用例先用 Node 原函数跑出期望值（oracle），再写成 Rust 测试。

mod config;
mod db;
mod emby;
mod http;
mod matcher;
mod panel;
mod playback;
mod quality;
mod query;
mod source;
mod state;
mod sync;
mod tmdb;
mod updater;
mod users;

use crate::config::Config;
use crate::matcher::engine::Matcher;
use crate::quality::probe::{ProbeState, QualityProbe};
use crate::query::CountCache;
use crate::state::{build_panel_html, AppState, Logs, SyncSnapshot};
use crate::users::UserStore;
use std::net::SocketAddr;
use std::sync::Arc;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cfg = Config::from_env();
    let db = match db::open(&cfg.data_dir) {
        Ok(conn) => {
            let items: i64 = conn
                .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
                .unwrap_or(0);
            println!("[db] opened {} ({} items)", cfg.data_dir.display(), items);
            crate::db::Db::new(conn)
        }
        Err(e) => {
            eprintln!("[db] open failed ({}), running live-only mode", e);
            crate::db::Db::open_memory()
        }
    };
    let source_cfg = source::SourceConfig::load(&cfg.data_dir, &cfg.source_api());
    let source = source::SourceClient::new(cfg.source_api(), source_cfg.referer.clone());
    let http_client = reqwest::Client::builder().user_agent(source::UA).build()?;
    let secret = cfg.secret();
    let matcher = Matcher::new(&db, source_cfg.clone(), secret);
    let users = UserStore::new();
    users.load(&db);
    // 种子账号（EMBY_USERNAME / EMBY_PASSWORD，未设不建）
    if !cfg.seed_username.is_empty() && !cfg.seed_password.is_empty() {
        if users::find_user(&db, &cfg.seed_username).is_none() {
            match users::create_user(&db, &cfg.seed_username, &cfg.seed_password) {
                Ok(_) => println!("[users] seed user {} created", cfg.seed_username),
                Err(e) => eprintln!("[users] seed user failed: {}", e),
            }
        }
    }
    let server_name = crate::db::meta_get(&db, "server_name")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| cfg.server_name.clone());
    let user_count = users::list_users(&db).len();
    let state = Arc::new(AppState {
        db: db.clone(),
        cfg: Config::from_env(),
        source_cfg: source_cfg.clone(),
        source,
        http: http_client,
        matcher: tokio::sync::Mutex::new(matcher),
        users,
        sessions: crate::playback::PlaySessions::new(),
        probe_state: Arc::new(ProbeState::new(source_cfg.referer.clone())),
        quality_probe: tokio::sync::Mutex::new(QualityProbe::from_db(&db)),
        sync_state: tokio::sync::Mutex::new(sync::SyncState::default()),
        sync_snapshot: SyncSnapshot::new(),
        count_cache: CountCache::default(),
        logs: Logs::new(),
        poster_cache: tokio::sync::Mutex::new(std::collections::HashMap::new()),
        panel_html: build_panel_html(),
        server_name: tokio::sync::RwLock::new(server_name),
        tmdb_incremental_at: tokio::sync::Mutex::new(None),
        update: tokio::sync::Mutex::new(updater::load_state(&cfg.data_dir)),
    });

    if cfg.panel_password.len() < 12 && !cfg.panel_password.is_empty() {
        eprintln!("[security] PANEL_PASSWORD 过短，建议至少 12 位");
    }
    if cfg.token_secret.is_empty() {
        eprintln!("[security] 未设置 TOKEN_SECRET，当前使用面板密码派生密钥；公网部署请设置随机 TOKEN_SECRET");
    }

    // 后台任务
    tokio::spawn(state::matcher_driver(state.clone()));
    tokio::spawn(state::sync_driver(state.clone()));
    tokio::spawn(state::quality_driver(state.clone()));

    // 写 pid，更新自检
    let _ = std::fs::create_dir_all(&cfg.data_dir);
    let _ = std::fs::write(
        cfg.data_dir.join("server.pid"),
        std::process::id().to_string(),
    );
    updater::on_server_ready(&cfg.data_dir, &cfg.version);

    let app = http::router(state.clone()).layer(tower_http::compression::CompressionLayer::new());
    let app = app.layer(axum::middleware::from_fn(normalize_path));
    let addr = SocketAddr::new(cfg.host.parse()?, cfg.port);
    println!(
        "FAKEMBY listening on {} version={} panel={} users={} db={}",
        addr,
        cfg.version,
        if cfg.panel_password.is_empty() {
            "OFF (set PANEL_PASSWORD)"
        } else {
            "on"
        },
        user_count,
        cfg.data_dir.display(),
    );
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}

/// 路径归一化（Node 版 14-router.js）：去末尾斜杠、`/emby/` 前缀去掉。
async fn normalize_path(
    mut req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let uri = req.uri().clone();
    let mut path = uri.path().to_string();
    if path.len() > 1 && path.ends_with('/') {
        path.truncate(path.len() - 1);
    }
    let lower = path.to_lowercase();
    if lower.starts_with("/emby/") {
        path = path[5..].to_string();
        if path.is_empty() {
            path = "/".to_string();
        }
    } else if lower == "/emby" {
        path = "/".to_string();
    }
    if path != uri.path() {
        let mut parts = uri.into_parts();
        let query = parts
            .path_and_query
            .as_ref()
            .and_then(|pq| pq.query().map(|q| q.to_string()));
        let new_pq = match query {
            Some(q) => format!("{}?{}", path, q),
            None => path,
        };
        if let Ok(pq) = new_pq.parse() {
            parts.path_and_query = Some(pq);
            if let Ok(new_uri) = axum::http::Uri::from_parts(parts) {
                *req.uri_mut() = new_uri;
            }
        }
    }
    next.run(req).await
}
