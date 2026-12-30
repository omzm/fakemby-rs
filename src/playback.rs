//! 播放解析与缓存：对标 Node 版 `09-playback.js` 与 `11-media.js` 的
//! 播放部分（`resolvePlayable` / `vodDetailForPlay`）。
//!
//! 待移植：播放源解析、详情缓存（`detail_cache`，读 TTL 60 分钟）、
//! 源站抖动时退回旧缓存、长张两组同地址的改写规则。
