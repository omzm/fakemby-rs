//! TMDB 客户端与 key 加密存储：对标 Node 版 `02-tmdb-store.js` 与
//! `05-tmdb-match.js` 的网络部分（`tmdbGet`、`tmdbSeasonYear`、
//! 自动/全量/增量匹配的编排在 `sync` 里）。
//!
//! 待移植：`tmdbGet`（Bearer / `api_key` 两种鉴权）、key 的 AES-256-GCM
//! 加密存储（`tmdb_api_key_enc`）、季年份缓存（404 → `None` 的三态区分）。
