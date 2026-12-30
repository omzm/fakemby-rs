//! TMDB 匹配器纯函数：标题归一化、季号、打分、搜索查询。
//!
//! 对标 Node 版 `05-tmdb-match.js` 的纯函数部分；网络部分（`tmdbGet`、
//! `tmdbSeasonYear`、自动/全量/增量匹配）在 `crate::tmdb` 与 `crate::sync` 里。

pub mod normalize;
pub mod queries;
pub mod score;
pub mod season;
