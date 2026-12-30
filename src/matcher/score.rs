//! 标题打分：对标 Node 版 `05-tmdb-match.js` 的 `tmdbTitleScore` / `tmdbYearOf`。

use regex::Regex;
use std::collections::HashSet;
use std::sync::LazyLock;

/// 子串分支基础分（Node `TMDB_SUBSTRING_BASE`）。
pub const SUBSTRING_BASE: f64 = 0.6;
/// 子串分支长度比权重（Node `TMDB_SUBSTRING_LEN`）。
pub const SUBSTRING_LEN: f64 = 0.35;

static SPECIAL_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new("特别节目|特别篇|花絮|番外|特典").unwrap());

fn bigrams(text: &str) -> HashSet<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = HashSet::new();
    if chars.len() == 1 {
        out.insert(text.to_string());
        return out;
    }
    for w in chars.windows(2) {
        out.insert(w.iter().collect());
    }
    out
}

/// 标题相似度 0–1：完全相等 1；一方包含另一方时 `0.6 + 0.35 * 长度比`；
/// 否则二元组 Jaccard。一方是特别节目/花絮/番外/特典而另一方不是时 -0.3。
/// 长度按字符数（JS 的 UTF-16 长度，BMP 字符与字符数一致）。
pub fn title_score(a: &str, b: &str) -> f64 {
    if a.is_empty() || b.is_empty() {
        return 0.0;
    }
    if a == b {
        return 1.0;
    }
    let mut s = if a.contains(b) || b.contains(a) {
        let ratio = (a.chars().count().min(b.chars().count()) as f64)
            / (a.chars().count().max(b.chars().count()) as f64);
        SUBSTRING_BASE + SUBSTRING_LEN * ratio
    } else {
        let ga = bigrams(a);
        let gb = bigrams(b);
        let shared = ga.intersection(&gb).count();
        if ga.is_empty() || gb.is_empty() {
            0.0
        } else {
            shared as f64 / (ga.len() + gb.len() - shared) as f64
        }
    };
    if SPECIAL_RE.is_match(a) != SPECIAL_RE.is_match(b) {
        s -= 0.3;
    }
    s.max(0.0)
}

/// 取值前 4 个字符当年份，解析不出返回 0。
pub fn year_of(value: Option<&str>) -> i32 {
    let s: String = value.unwrap_or("").chars().take(4).collect();
    s.trim().parse::<i32>().unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn title_score_cases() {
        assert_eq!(title_score("海贼王", "海贼王"), 1.0);
        assert_eq!(title_score("a", "b"), 0.0);
        assert_eq!(title_score("", "x"), 0.0);
        // 子串分支：3/9 → 0.6 + 0.35/3
        let s = title_score("宝可梦", "精灵宝可梦超级愿望");
        assert!((s - 0.7166666666666667).abs() < 1e-12, "got {}", s);
        // 子串分支 0.81，特别节目惩罚 -0.3 → 0.51
        let s = title_score("海贼王第二季特别节目", "海贼王第二季");
        assert!((s - 0.51).abs() < 1e-12, "got {}", s);
    }

    #[test]
    fn year_of_cases() {
        assert_eq!(year_of(Some("2026-12-30")), 2026);
        assert_eq!(year_of(Some("")), 0);
        assert_eq!(year_of(None), 0);
    }
}
