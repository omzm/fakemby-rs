//! 季号解析：对标 Node 版 `05-tmdb-match.js` 的 `tmdbSeasonNum` /
//! `tmdbSeasonOf` / `tmdbTitleSeason` / `tmdbHasSeasonMarker`。

use super::normalize::{clean, strip_quality};
use regex::Regex;
use std::sync::LazyLock;

/// 中文数字 → 阿拉伯数字（不含“十”，“十”另行处理）。
const CN_DIGITS: &[(char, u32)] = &[
    ('一', 1),
    ('二', 2),
    ('三', 3),
    ('四', 4),
    ('五', 5),
    ('六', 6),
    ('七', 7),
    ('八', 8),
    ('九', 9),
];

fn cn_digit(c: char) -> u32 {
    CN_DIGITS
        .iter()
        .find(|(d, _)| *d == c)
        .map(|(_, n)| *n)
        .unwrap_or(0)
}

/// “二”→2、“十”→10、“二十”→20、“十二”→12、“二十五”→25；非法返回 1。
pub fn season_num(s: &str) -> u32 {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_digit()) {
        return s.parse().unwrap_or(1);
    }
    if s == "十" {
        return 10;
    }
    let chars: Vec<char> = s.chars().collect();
    if chars.len() == 1 {
        return cn_digit(chars[0]).max(1);
    }
    if chars[0] == '十' {
        return 10 + chars.get(1).map(|c| cn_digit(*c)).unwrap_or(0);
    }
    if chars.get(1) == Some(&'十') {
        return cn_digit(chars[0]) * 10 + chars.get(2).map(|c| cn_digit(*c)).unwrap_or(0);
    }
    1
}

static SEASON_MARK_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"第\s*([0-9]+|[一二三四五六七八九十]+)\s*[季部篇期章]").unwrap()
});
static ZHI_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"([0-9]+|[一二三四五六七八九十]+)\s*之").unwrap()
});
static SEQUEL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(续篇|后篇|前篇)\s*$").unwrap());
static BARE_TAIL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)([^0-9].*?)([0-9]+)\s*(?:ova)?\s*$").unwrap());

/// 末尾裸数字认作季号的上限（再大就是年份或编号，如 X战警97）。
pub const BARE_SEASON_MAX: u32 = 30;

/// 从标题推断季号。规则与 Node 版一一对应：
/// 1) 第X季/部/篇/期/章；1b) 特别集/特别篇/特别节目且无显式季号 → 0；
/// 2) N之；3) 续篇/后篇=2、前篇=1；4) 末尾裸数字（1–30）；无标记默认 1。
pub fn season_of(value: Option<&str>) -> u32 {
    let v = value.unwrap_or("");
    if let Some(caps) = SEASON_MARK_RE.captures(v) {
        return season_num(caps.get(1).unwrap().as_str());
    }
    if v.contains("特别集") || v.contains("特别篇") || v.contains("特别节目") {
        return 0;
    }
    if let Some(caps) = ZHI_RE.captures(v) {
        return season_num(caps.get(1).unwrap().as_str());
    }
    if let Some(caps) = SEQUEL_RE.captures(v) {
        return if caps.get(1).unwrap().as_str() == "前篇" {
            1
        } else {
            2
        };
    }
    let tail = strip_quality(Some(v));
    let tail = tail.trim();
    if let Some(caps) = BARE_TAIL_RE.captures(tail) {
        let n: u32 = caps.get(2).unwrap().as_str().parse().unwrap_or(0);
        if (1..=BARE_SEASON_MAX).contains(&n) {
            return n;
        }
    }
    1
}

/// 候选标题自带的季号（如“中国新声代 第六季”→6），无标记返回 None。
pub fn title_season(value: Option<&str>) -> Option<u32> {
    SEASON_MARK_RE
        .captures(value.unwrap_or(""))
        .map(|caps| season_num(caps.get(1).unwrap().as_str()))
}

/// 源站标题是否带显式季标记（第X季/部/篇/期/章、N之、续篇/前篇/后篇）。
pub fn has_season_marker(value: Option<&str>) -> bool {
    let v = clean(value);
    SEASON_MARK_RE.is_match(&v) || ZHI_RE.is_match(&v) || SEQUEL_RE.is_match(&v)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn season_num_cn_digits() {
        assert_eq!(season_num("1"), 1);
        assert_eq!(season_num("0"), 0);
        assert_eq!(season_num("17"), 17);
        assert_eq!(season_num("十"), 10);
        assert_eq!(season_num("二"), 2);
        assert_eq!(season_num("二十"), 20);
        assert_eq!(season_num("十二"), 12);
        assert_eq!(season_num("二十五"), 25);
    }

    #[test]
    fn season_of_rules() {
        assert_eq!(season_of(Some("第二季")), 2);
        assert_eq!(season_of(Some("第十季")), 10);
        assert_eq!(season_of(Some("第二十季")), 20);
        assert_eq!(season_of(Some("第十二季")), 12);
        // 特别集默认第 0 季；显式季号优先
        assert_eq!(season_of(Some("谜探路德维希：2026圣诞特别集")), 0);
        assert_eq!(season_of(Some("第二季特别节目")), 2);
        assert_eq!(season_of(Some("超级飞侠19之星核危机上")), 19);
        assert_eq!(season_of(Some("警视厅麻药取缔课 续篇")), 2);
        assert_eq!(season_of(Some("奇芯宝藏2")), 2);
        assert_eq!(season_of(Some("X战警97")), 1);
        assert_eq!(season_of(Some("超级飞侠")), 1);
    }

    #[test]
    fn title_season_and_marker() {
        assert_eq!(title_season(Some("中国新声代 第六季")), Some(6));
        assert_eq!(title_season(Some("超级飞侠")), None);
        assert!(has_season_marker(Some("玉响完结篇第一部")));
        assert!(!has_season_marker(Some("超级飞侠")));
    }
}
