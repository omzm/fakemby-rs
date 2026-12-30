//! 播放列表查询与画质过滤：对标 Node 版 `07-query.js`。
//!
//! 待移植：Emby 列表查询（按库/分类/时间排序）、画质过滤谓词
//! （`NOT IN (SELECT ... WHERE width > 0 AND eff_width < ? AND keep=0)`）、
//! 搜索（FTS5 trigram，失败回退 LIKE）。
