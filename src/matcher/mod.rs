//! TMDB 匹配器纯函数：标题归一化、季号、打分、搜索查询。
//!
//! 对标 Node 版 `05-tmdb-match.js` 的纯函数部分；网络与编排部分
//! （`tmdbGet`、季年份、自动/全量/增量匹配）在 `crate::tmdb` 与 `engine` 里。

pub mod engine;
pub mod normalize;
pub mod queries;
pub mod score;
pub mod season;
