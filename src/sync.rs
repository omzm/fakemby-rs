//! 同步：对标 Node 版 `06-sync.js`。
//!
//! 待移植：全量/增量同步、断点续跑（`full_next_page_*` / `watermark_*`）、
//! 每日统计（`sync_day_*`）、`detail_cache` 清理（`pruneDetailCache`，
//! 1.0.25：只留 1 天）、同步状态上报。
