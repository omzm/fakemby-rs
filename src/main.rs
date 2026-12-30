//! FAKEMBY（Rust 重写）：MacCMS 源站转 Emby 服务。
//!
//! 模块按职责拆分，对标 Node 版 `src/server/00-14`，但不再打包成单文件：
//! - `config` 环境变量与常量（00）
//! - `db` SQLite 连接、meta 读写；`db::schema` 建表与迁移（01）
//! - `source` 源站客户端与条目类型（04）
//! - `matcher` TMDB 匹配器纯函数（05）：`normalize` / `season` / `score` / `queries`
//! - `sync` 同步：全量/增量、断点续跑（06）
//! - `query` 播放列表查询与画质过滤（07）
//! - `emby` Emby API 仿真（08）
//! - `playback` 播放解析与缓存（09）
//! - `quality` 画质探测：`sps` 分片 SPS 解析、`width` 等效宽度（11）
//! - `panel` 面板 API（13）；前端静态资源在 `panel/` 目录（沿用 Node 版原样）
//! - `http` 路由与 HTTP 服务（10/14）；`updater` 在线更新器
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
mod sync;
mod tmdb;
mod updater;

use std::net::SocketAddr;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let cfg = config::Config::from_env();
    match db::open(&cfg.data_dir) {
        Ok(conn) => {
            let items: i64 = conn
                .query_row("SELECT COUNT(*) FROM items", [], |r| r.get(0))
                .unwrap_or(0);
            println!("[db] opened {} ({} items)", cfg.data_dir.display(), items);
        }
        Err(e) => eprintln!("[db] open failed ({}), running live-only mode", e),
    }
    let app = http::router(cfg.version.clone());
    let addr = SocketAddr::new(cfg.host.parse()?, cfg.port);
    println!(
        "FAKEMBY listening on {} version={} panel=on",
        addr, cfg.version
    );
    let listener = tokio::net::TcpListener::bind(addr).await?;
    axum::serve(listener, app).await?;
    Ok(())
}
