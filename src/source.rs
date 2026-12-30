//! 源站客户端与条目类型：对标 Node 版 `04-source.js`。
//!
//! 待移植：MacCMS `videolist` 抓取（`czzy`）、`episodesOf` / `isMovie` /
//! `shareToPlay`、源站抖动重试。`MediaType` 先行定义，供 `matcher` 使用。

/// 媒体类型：电影按 TMDB `movie` 查，连续剧/综艺/动漫按 `tv` 查。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaType {
    Movie,
    Tv,
}

/// 源站条目（`items` 表 `json` 列的反序列化目标，后续切片补全）。
#[derive(Debug, Clone, Default)]
pub struct Vod {
    pub vod_id: i64,
    pub vod_name: String,
    pub vod_sub: Option<String>,
    pub vod_year: Option<String>,
    pub vod_pubdate: Option<String>,
}
