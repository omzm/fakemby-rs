//! 搜索查询生成：对标 Node 版 `05-tmdb-match.js` 的 `tmdbSearchQueries`。
//!
//! 查询用原文（带空格，如 ONE PIECE），打分才用归一化——
//! 归一化会把空格去掉，TMDB 搜“onepiece”搜不到“ONE PIECE”。

use super::normalize::{base_title, clean, norm_title, series_title, strip_trailing_year};
use crate::source::MediaType;
use regex::Regex;
use std::sync::LazyLock;

pub struct SearchQuery {
    /// 查询原文。
    pub q: String,
    /// 归一化后的本体（打分与去重口径用）。
    pub base: String,
}

struct Alias {
    /// 全部包含才命中。
    needs: &'static [&'static str],
    alt: &'static str,
}

/// 别名桥（译名鸿沟）：对标 Node 版 `TMDB_TITLE_ALIASES`。
const TITLE_ALIASES: &[Alias] = &[
    Alias {
        needs: &["海贼王", "真人版"],
        alt: "ONE PIECE",
    },
    Alias {
        needs: &["海贼王"],
        alt: "航海王",
    },
    Alias {
        needs: &["航海王"],
        alt: "海贼王",
    },
    Alias {
        needs: &["恐龙战队"],
        alt: "超凡战队",
    },
    Alias {
        needs: &["恐龙战队"],
        alt: "Power Rangers",
    },
];

static ZHI_TAIL_DIGITS_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\s*[0-9]+\s*(?:ova)?\s*$").unwrap());
static SUB_SPLIT_RE: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"\s*/\s*").unwrap());

/// 为一次 TMDB 搜索生成候选查询（按优先级排序、按原文去重）。
pub fn search_queries(name: &str, sub: Option<&str>, media_type: MediaType) -> Vec<SearchQuery> {
    let mut out: Vec<SearchQuery> = Vec::new();
    let mut push = |q: String, base: String| {
        if !q.is_empty() && !out.iter().any(|x| x.q == q) {
            out.push(SearchQuery { q, base });
        }
    };
    let base = base_title(Some(name));
    if !base.is_empty() {
        push(base.clone(), base.clone());
    }
    let full = clean(Some(name));
    if !full.is_empty() && full != base {
        push(full, base.clone());
    }
    // 尾部年份剥离（原查询保留在前：1994 是“艺术学院1994”片名本身，剥离不能替代原查询）
    let stripped = strip_trailing_year(Some(name));
    if !stripped.is_empty() {
        let sb = base_title(Some(&stripped));
        if !sb.is_empty() && sb != base {
            push(sb.clone(), sb);
        }
    }
    if media_type == MediaType::Tv {
        let series = series_title(Some(name));
        if !series.is_empty() && series != base {
            push(series.clone(), series);
        }
    }
    // 别名桥
    for a in TITLE_ALIASES {
        if a.needs.iter().all(|n| name.contains(n)) {
            let ab = norm_title(Some(a.alt));
            if !ab.is_empty() {
                push(clean(Some(a.alt)), ab);
            }
        }
    }
    // sub 桥：源站 sub 字段常带真英文名（如 Super Wings），中文搜不到时用它。
    // sub 常是多段并列（用“ / ”分隔），每段各是一路查询。
    if let Some(sub) = sub {
        let sub = clean(Some(sub));
        if !sub.is_empty() {
            for part in SUB_SPLIT_RE.split(&sub) {
                let p = clean(Some(part));
                if p.is_empty() {
                    continue;
                }
                let pb = norm_title(Some(&p));
                if !pb.is_empty() && pb != base {
                    push(p, pb);
                }
            }
        }
    }
    // “X之Y2”形：去掉尾部数字后整段也是一个查询
    let cleaned_name = clean(Some(name));
    if cleaned_name.contains('之') {
        let zp = ZHI_TAIL_DIGITS_RE.replace(&cleaned_name, "");
        if !zp.is_empty() && zp != cleaned_name {
            let zb = base_title(Some(&zp));
            if !zb.is_empty() && zb != base {
                push(zp.into_owned(), zb);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn qs(name: &str, media_type: MediaType) -> Vec<String> {
        search_queries(name, None, media_type)
            .into_iter()
            .map(|x| x.q)
            .collect()
    }

    #[test]
    fn queries_tv_super_wings() {
        assert_eq!(
            qs("超级飞侠第十七季：史前大救援", MediaType::Tv),
            vec![
                "超级飞侠史前大救援",
                "超级飞侠第十七季：史前大救援",
                "超级飞侠"
            ]
        );
        assert_eq!(
            qs("超级飞侠第十五季", MediaType::Tv),
            vec!["超级飞侠", "超级飞侠第十五季"]
        );
    }

    #[test]
    fn queries_movie_no_series_fallback() {
        let q = qs("变形金刚5：最后的骑士", MediaType::Movie);
        assert!(
            !q.contains(&"变形金刚".to_string()),
            "电影不应切掉部数：{:?}",
            q
        );
        assert_eq!(q, vec!["变形金刚5最后的骑士", "变形金刚5：最后的骑士"]);
    }

    #[test]
    fn queries_alias_bridge() {
        assert_eq!(
            qs("海贼王真人版第二季", MediaType::Tv),
            vec!["海贼王真人版", "海贼王真人版第二季", "ONE PIECE", "航海王"]
        );
    }

    #[test]
    fn queries_sub_bridge() {
        let q = search_queries("超级飞侠", Some("Super Wings / 超级飞侠"), MediaType::Tv);
        let qs: Vec<String> = q.into_iter().map(|x| x.q).collect();
        assert!(qs.contains(&"Super Wings".to_string()), "{:?}", qs);
    }
}
