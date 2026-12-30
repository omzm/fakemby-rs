//! 标题归一化：对标 Node 版 `05-tmdb-match.js` 的 `tmdbNormTitle` /
//! `tmdbStripQuality` / `tmdbBaseTitle` / `tmdbSeriesTitle` /
//! `tmdbStripTrailingYear`，以及 `04-source.js` 的 `clean`。
//!
//! 注意 JS 与 Rust 正则的差异已逐一对齐：
//! - JS `\d` 只认 ASCII 数字，Rust `\d` 认 Unicode 数字——这里一律写 `[0-9]`。
//! - Rust `regex` 不支持前瞻 `(?!分)`，`base_title` 里用手写扫描实现。

use regex::Regex;
use std::sync::LazyLock;

/// 繁体 → 简体对照（标题打分前归一化；只覆盖常见异体字，如 櫻/樱）。
/// 每项恰好两个字：[繁体, 简体]。
pub const TRAD_SIMP_PAIRS: &[(char, char)] = &[
    ('櫻', '樱'),
    ('龍', '龙'),
    ('龜', '龟'),
    ('樂', '乐'),
    ('學', '学'),
    ('寶', '宝'),
    ('靈', '灵'),
    ('體', '体'),
    ('頭', '头'),
    ('髮', '发'),
    ('發', '发'),
    ('兒', '儿'),
    ('書', '书'),
    ('畫', '画'),
    ('話', '话'),
    ('說', '说'),
    ('讀', '读'),
    ('寫', '写'),
    ('點', '点'),
    ('麵', '面'),
    ('團', '团'),
    ('員', '员'),
    ('圓', '圆'),
    ('願', '愿'),
    ('還', '还'),
    ('過', '过'),
    ('邊', '边'),
    ('達', '达'),
    ('運', '运'),
    ('遠', '远'),
    ('選', '选'),
    ('關', '关'),
    ('開', '开'),
    ('間', '间'),
    ('問', '问'),
    ('雲', '云'),
    ('電', '电'),
    ('視', '视'),
    ('聽', '听'),
    ('車', '车'),
    ('馬', '马'),
    ('魚', '鱼'),
    ('鳥', '鸟'),
    ('麥', '麦'),
    ('黃', '黄'),
    ('紅', '红'),
    ('綠', '绿'),
    ('藍', '蓝'),
    ('顏', '颜'),
    ('鬱', '郁'),
    ('鑑', '鉴'),
    ('歲', '岁'),
    ('親', '亲'),
    ('歡', '欢'),
    ('難', '难'),
    ('價', '价'),
    ('錢', '钱'),
    ('鐵', '铁'),
    ('銀', '银'),
    ('銅', '铜'),
    ('鋼', '钢'),
    ('錄', '录'),
    ('錶', '表'),
    ('鐘', '钟'),
    ('鏡', '镜'),
    ('長', '长'),
    ('門', '门'),
    ('閒', '闲'),
    ('陽', '阳'),
    ('陰', '阴'),
    ('霧', '雾'),
    ('雞', '鸡'),
    ('豬', '猪'),
    ('貓', '猫'),
    ('讓', '让'),
    ('認', '认'),
    ('識', '识'),
    ('實', '实'),
    ('對', '对'),
    ('萬', '万'),
    ('國', '国'),
    ('圖', '图'),
    ('乾', '干'),
    ('後', '后'),
    ('裡', '里'),
    ('麼', '么'),
];

fn trad_to_simp(c: char) -> char {
    TRAD_SIMP_PAIRS
        .iter()
        .find(|(t, _)| *t == c)
        .map(|(_, s)| *s)
        .unwrap_or(c)
}

/// 小写、只留 `a-z0-9` 与 CJK、繁转简。空值当空串。
pub fn norm_title(value: Option<&str>) -> String {
    value
        .unwrap_or("")
        .to_lowercase()
        .chars()
        .filter(|c| {
            c.is_ascii_lowercase() || c.is_ascii_digit() || ('\u{4e00}'..='\u{9fa5}').contains(c)
        })
        .map(trad_to_simp)
        .collect()
}

static TAG_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"<[^>]*>").unwrap());
static WS_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s+").unwrap());

/// 去 HTML 标签、`&nbsp;`，空白折叠后 trim。空值当空串。
pub fn clean(value: Option<&str>) -> String {
    let no_tags = TAG_RE.replace_all(value.unwrap_or(""), " ");
    let nbsp = no_tags.replace("&nbsp;", " ");
    WS_RE.replace_all(&nbsp, " ").trim().to_string()
}

static STRIP_QUALITY_1: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("普通话版?|国语版?|粤语版?|日语版?|英语版?|中配版?|原声版?|台配版?|港配版?").unwrap()
});
static STRIP_QUALITY_2: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("(?i)未删减版?|修复版?|重映版?|完整版|导演剪辑版|加更版|会员版|抢先版|高清版?|超清版?|蓝光版?|tc版?")
        .unwrap()
});
static STRIP_QUALITY_3: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)剧场版[0-9]*|\bova\b").unwrap());
static STRIP_QUALITY_4: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:hd|bluray|blu-ray|web-?dl|hdtv|4k|2160p|1080p|720p)\b").unwrap()
});

/// 剥掉语言/版本/画质后缀（如“国语版”“蓝光版”“1080p”“剧场版9”）。
pub fn strip_quality(value: Option<&str>) -> String {
    let s = value.unwrap_or("");
    let s = STRIP_QUALITY_1.replace_all(s, "");
    let s = STRIP_QUALITY_2.replace_all(&s, "");
    let s = STRIP_QUALITY_3.replace_all(&s, "");
    STRIP_QUALITY_4.replace_all(&s, "").into_owned()
}

static SEASON_MARKER_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"第\s*(?:[0-9]+|[一二三四五六七八九十]+)\s*[季部篇期章]").unwrap()
});
static TRAILING_SEQUEL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(续篇|前篇|后篇)\s*$").unwrap());

/// 剥季/部/篇/期/章标记与续篇/前篇/后篇；“第一部分”不剥——
/// 标记后紧跟“分”时守住（否则“亨利六世：第一部分”会被切成“亨利六世分”）。
fn strip_season_marker(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut last = 0;
    for m in SEASON_MARKER_RE.find_iter(s) {
        if s[m.end()..].chars().next() == Some('分') {
            continue;
        }
        out.push_str(&s[last..m.start()]);
        last = m.end();
    }
    out.push_str(&s[last..]);
    out
}

/// 归一化后的标题本体（剥季标记与续篇标记后归一化）。
pub fn base_title(value: Option<&str>) -> String {
    let stripped = strip_quality(value);
    let no_season = strip_season_marker(&stripped);
    let no_suffix = TRAILING_SEQUEL_RE.replace(&no_season, "");
    norm_title(Some(&no_suffix))
}

static SERIES_RE1: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^(.*?)\s*第\s*(?:[0-9]+|[一二三四五六七八九十]+)\s*[季期部篇章]").unwrap()
});
static SERIES_RE2: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"^(.*?)之").unwrap());
static TRAILING_DIGITS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*[0-9]+\s*$").unwrap());

/// 连续剧“剧名第X季/部/篇/期/章：副标题”只取标记之前的剧名作兜底查询；
/// “X之Y”形取“之”之前的剧名，并剥掉其尾部数字。取不到返回空串。
pub fn series_title(value: Option<&str>) -> String {
    let v = value.unwrap_or("");
    if let Some(caps) = SERIES_RE1.captures(v) {
        let s = norm_title(Some(&strip_quality(Some(caps.get(1).unwrap().as_str()))));
        if !s.is_empty() {
            return s;
        }
    }
    if let Some(caps) = SERIES_RE2.captures(v) {
        let inner = strip_quality(Some(caps.get(1).unwrap().as_str()));
        let inner = TRAILING_DIGITS_RE.replace(&inner, "");
        let s = norm_title(Some(&inner));
        if !s.is_empty() {
            return s;
        }
    }
    String::new()
}

static TRAILING_YEAR_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*(?:19|20)[0-9]{2}\s*$").unwrap());

/// 剥掉标题尾部粘着的年份（如“惩戒2025”→“惩戒”）；没剥掉或剥完为空返回空串。
pub fn strip_trailing_year(value: Option<&str>) -> String {
    let raw = clean(value);
    let s = TRAILING_YEAR_RE.replace(&raw, "");
    if !s.is_empty() && s != raw {
        s.into_owned()
    } else {
        String::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn norm_title_trad_and_case() {
        assert_eq!(norm_title(Some("櫻花")), "樱花");
        assert_eq!(norm_title(Some("ONE PIECE")), "onepiece");
        assert_eq!(norm_title(None), "");
        assert_eq!(norm_title(Some("宝可梦")), "宝可梦");
    }

    #[test]
    fn clean_html_and_spaces() {
        assert_eq!(clean(Some("<b>海贼王</b>  第二季")), "海贼王 第二季");
        assert_eq!(clean(Some("a&nbsp;&nbsp;b")), "a b");
        assert_eq!(clean(None), "");
    }

    #[test]
    fn base_title_season_and_suffix() {
        assert_eq!(
            base_title(Some("超级飞侠第十七季：史前大救援")),
            "超级飞侠史前大救援"
        );
        // “第一部分”不剥
        assert_eq!(base_title(Some("亨利六世：第一部分")), "亨利六世第一部分");
        assert_eq!(
            base_title(Some("变形金刚5：最后的骑士")),
            "变形金刚5最后的骑士"
        );
        assert_eq!(base_title(Some("海贼王剧场版9")), "海贼王");
        assert_eq!(base_title(Some("宝可梦")), "宝可梦");
    }

    #[test]
    fn series_title_from_season_and_zhi() {
        assert_eq!(
            series_title(Some("超级飞侠第十七季：史前大救援")),
            "超级飞侠"
        );
        assert_eq!(series_title(Some("超级飞侠19之星核危机上")), "超级飞侠");
        assert_eq!(series_title(Some("超级飞侠")), "");
    }

    #[test]
    fn strip_trailing_year_cases() {
        assert_eq!(strip_trailing_year(Some("惩戒2025")), "惩戒");
        assert_eq!(strip_trailing_year(Some("艺术学院1994")), "艺术学院");
        assert_eq!(strip_trailing_year(Some("惩戒")), "");
    }
}
