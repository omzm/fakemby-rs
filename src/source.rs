//! 源站客户端与条目类型：对标 Node 版 `04-source.js` + `00-config.js` 的源站配置部分。
//!
//! - `SourceConfig::load` 实现 Node 版 `loadSourceConfig`：默认配置 →
//!   `DATA_DIR/source-config.json` → `SOURCE_CONFIG_JSON` →
//!   `SOURCE_REFERER` / `SOURCE_PLAY_DOMAINS` / `SOURCE_PLAY_REWRITE_JSON`。
//! - `czzy` 带缓存（TTL 300 秒、上限 500 条）与重试（3 次，退避 600ms 起）。
//! - `parse_groups` / `episodes_of` / `parent_type_of` / `is_movie` / `ep_count`
//!   均为纯函数，行为与 Node 版一一对应。

use crate::matcher::normalize::clean;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;
use std::sync::Mutex;
use std::time::{Duration, Instant};

pub const UA: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 Chrome/131.0.0.0 Safari/537.36";
pub const DEFAULT_API: &str = "https://api.changzhang.tv/api.php/provide/vod/";
pub const DEFAULT_TTL: Duration = Duration::from_millis(300_000);
pub const DEFAULT_TIMEOUT: Duration = Duration::from_millis(20_000);
pub const DEFAULT_ATTEMPTS: usize = 3;
const CACHE_MAX: usize = 500;

/// 媒体类型：电影按 TMDB `movie` 查，连续剧/综艺/动漫按 `tv` 查。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaType {
    Movie,
    Tv,
}

/// 库分类：`movies` 认作电影，其余认作剧集。
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Collection {
    Movies,
    Tvshows,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Library {
    #[serde(rename = "type")]
    pub type_id: i32,
    #[serde(default)]
    pub name: String,
    #[serde(default = "default_tvshows")]
    pub collection: Collection,
    #[serde(default = "default_true")]
    pub tmdb: bool,
}

fn default_tvshows() -> Collection {
    Collection::Tvshows
}
fn default_true() -> bool {
    true
}

/// 一条播放地址改写规则：`{ pattern, replace, flags }`，flags 默认 `i`。
#[derive(Debug, Clone)]
pub struct RewriteRule {
    pub re: Regex,
    pub replace: String,
}

/// 源站配置（默认 czzy，可被 `source-config.json` 或环境变量覆盖）。
#[derive(Debug, Clone)]
pub struct SourceConfig {
    pub referer: String,
    pub play_domains: Vec<String>,
    /// 编译后的改写规则（按顺序匹配，第一条命中即用）。
    pub rewrite_rules: Vec<RewriteRule>,
    pub libraries: Vec<Library>,
    /// 子分类 → 父库（如 6 纪录片 → 1 电影库）。
    pub fallback_parent_types: HashMap<i32, i32>,
    /// 电影库的 type 集合。
    pub movie_types: Vec<i32>,
    /// 子分类表：父库 → [(子分类 type, 名字)]（`/Genres` 用）。
    pub subgenres: HashMap<i32, Vec<(i32, String)>>,
}

fn origin_of(url: &str) -> Option<String> {
    let rest = url.split("://").nth(1)?;
    let host = rest.split('/').next()?;
    let scheme = url.split("://").next()?;
    if host.is_empty() {
        None
    } else {
        Some(format!("{}://{}/", scheme, host))
    }
}

fn escape_regex(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if ".*+?^${}()|[\\]".contains(c) {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

fn compile_rule(pattern: &str, replace: &str, flags: &str) -> Option<RewriteRule> {
    let flags = flags.replace('g', "");
    let mut prefix = String::new();
    if flags.contains('i') {
        prefix.push_str("(?i)");
    }
    if flags.contains('m') {
        prefix.push_str("(?m)");
    }
    if flags.contains('s') {
        prefix.push_str("(?s)");
    }
    match Regex::new(&format!("{}{}", prefix, pattern)) {
        Ok(re) => Some(RewriteRule {
            re,
            replace: replace.to_string(),
        }),
        Err(e) => {
            eprintln!("[config] playRewrite 正则无效: {}", e);
            None
        }
    }
}

fn default_config_json(api: &str) -> Value {
    let referer = origin_of(api).unwrap_or_else(|| "https://changzhang.tv/".to_string());
    serde_json::json!({
        "referer": referer,
        "playDomains": ["czzyplay.com"],
        "playRewrite": [],
        "libraries": [
            { "type": 1, "name": "电影", "collection": "movies", "tmdb": true },
            { "type": 2, "name": "连续剧", "collection": "tvshows", "tmdb": true },
            { "type": 4, "name": "动漫", "collection": "tvshows", "tmdb": true },
            { "type": 3, "name": "综艺", "collection": "tvshows", "tmdb": true }
        ],
        "subgenres": {
            "1": [[101,"动作片"],[102,"喜剧片"],[103,"科幻片"],[104,"恐怖片"],[105,"爱情片"],[106,"剧情片"],[107,"战争片"],[6,"纪录片"],[108,"动画片"],[109,"伦理片"]],
            "2": [[201,"国产剧"],[202,"欧美剧"],[203,"香港剧"],[204,"韩国剧"],[205,"台湾剧"],[206,"日本剧"],[207,"海外剧"],[208,"泰国剧"]],
            "4": [[401,"国产动漫"],[402,"日韩动漫"],[403,"欧美动漫"],[404,"港台动漫"],[405,"海外动漫"]],
            "3": [[301,"大陆综艺"],[302,"港台综艺"],[303,"日韩综艺"],[304,"欧美综艺"]]
        }
    })
}

/// Node 版 `merge`：只覆盖给出的字段。
fn merge_config(cfg: &mut Value, raw: &Value) {
    if !raw.is_object() {
        return;
    }
    if let Some(v) = raw.get("referer").and_then(|v| v.as_str()) {
        cfg["referer"] = Value::String(v.to_string());
    }
    if let Some(v) = raw.get("playDomains").and_then(|v| v.as_array()) {
        cfg["playDomains"] = Value::Array(
            v.iter()
                .filter_map(|x| x.as_str())
                .filter(|s| !s.is_empty())
                .map(|s| Value::String(s.to_string()))
                .collect(),
        );
    }
    if let Some(v) = raw.get("playRewrite").and_then(|v| v.as_array()) {
        cfg["playRewrite"] = Value::Array(
            v.iter()
                .filter(|r| {
                    r.get("pattern")
                        .is_some_and(|p| !p.as_str().unwrap_or("").is_empty())
                        && r.get("replace").is_some()
                })
                .map(|r| {
                    serde_json::json!({
                        "pattern": r["pattern"].as_str().unwrap_or(""),
                        "replace": r["replace"].as_str().unwrap_or(""),
                        "flags": r.get("flags").and_then(|f| f.as_str()).unwrap_or("i"),
                    })
                })
                .collect(),
        );
    }
    if let Some(v) = raw.get("libraries").and_then(|v| v.as_array()) {
        if !v.is_empty() {
            cfg["libraries"] = Value::Array(v.clone());
        }
    }
    if let Some(v) = raw.get("subgenres") {
        if v.is_object() {
            cfg["subgenres"] = v.clone();
        }
    }
}

impl SourceConfig {
    pub fn load(data_dir: &Path, api: &str) -> Self {
        let mut cfg = default_config_json(api);
        if let Ok(raw) = std::fs::read_to_string(data_dir.join("source-config.json")) {
            match serde_json::from_str::<Value>(&raw) {
                Ok(v) => merge_config(&mut cfg, &v),
                Err(e) => eprintln!("[config] source-config.json 读取失败: {}", e),
            }
        }
        if let Ok(raw) = std::env::var("SOURCE_CONFIG_JSON") {
            match serde_json::from_str::<Value>(&raw) {
                Ok(v) => merge_config(&mut cfg, &v),
                Err(e) => eprintln!("[config] SOURCE_CONFIG_JSON 解析失败: {}", e),
            }
        }
        if let Ok(v) = std::env::var("SOURCE_REFERER") {
            if !v.is_empty() {
                cfg["referer"] = Value::String(v);
            }
        }
        if let Ok(v) = std::env::var("SOURCE_PLAY_DOMAINS") {
            let list: Vec<Value> = v
                .split(',')
                .map(|x| x.trim())
                .filter(|x| !x.is_empty())
                .map(|x| Value::String(x.to_string()))
                .collect();
            cfg["playDomains"] = Value::Array(list);
        }
        if let Ok(raw) = std::env::var("SOURCE_PLAY_REWRITE_JSON") {
            match serde_json::from_str::<Value>(&raw) {
                Ok(v) => merge_config(&mut cfg, &serde_json::json!({ "playRewrite": v })),
                Err(e) => eprintln!("[config] SOURCE_PLAY_REWRITE_JSON 解析失败: {}", e),
            }
        }
        Self::from_json(&cfg)
    }

    pub(crate) fn from_json(cfg: &Value) -> Self {
        let referer = cfg["referer"].as_str().unwrap_or("").to_string();
        let play_domains: Vec<String> = cfg["playDomains"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|x| x.as_str().map(|s| s.to_string()))
                    .collect()
            })
            .unwrap_or_default();
        let libraries: Vec<Library> =
            serde_json::from_value(cfg["libraries"].clone()).unwrap_or_default();
        // 改写规则：配置里有就用配置的；没有且有 playDomains 时用内置 czzy 规则
        let mut rewrite_rules: Vec<RewriteRule> = Vec::new();
        if let Some(arr) = cfg["playRewrite"].as_array() {
            for r in arr {
                let pattern = r["pattern"].as_str().unwrap_or("");
                let replace = r["replace"].as_str().unwrap_or("");
                let flags = r["flags"].as_str().unwrap_or("i");
                if let Some(rule) = compile_rule(pattern, replace, flags) {
                    rewrite_rules.push(rule);
                }
            }
        }
        if rewrite_rules.is_empty() && !play_domains.is_empty() {
            let host_re = format!(
                "(?:[A-Za-z0-9-]+\\.)*(?:{})",
                play_domains
                    .iter()
                    .map(|d| escape_regex(d))
                    .collect::<Vec<_>>()
                    .join("|")
            );
            let pattern = format!(
                r"^https://({})/(?:share|play)/([1-9][0-9]*)/([A-Za-z0-9_-]{{1,64}})(?:/index\.m3u8)?/?(?:[?#].*)?$",
                host_re
            );
            if let Some(rule) = compile_rule(&pattern, "https://$1/play/$2/$3/index.m3u8", "i") {
                rewrite_rules.push(rule);
            }
        }
        // fallback_parent_types：库本体（type 1–99）→ 自身；子分类 → 父库
        let mut fallback_parent_types: HashMap<i32, i32> = HashMap::new();
        for l in &libraries {
            if l.type_id > 0 && l.type_id < 100 {
                fallback_parent_types.insert(l.type_id, l.type_id);
            }
        }
        let mut subgenres: HashMap<i32, Vec<(i32, String)>> = HashMap::new();
        if let Some(subs) = cfg["subgenres"].as_object() {
            for (parent, entries) in subs {
                let parent: i32 = parent.parse().unwrap_or(0);
                if let Some(arr) = entries.as_array() {
                    for e in arr {
                        let (sub, name) = if let Some(a) = e.as_array() {
                            (
                                a.first().and_then(|v| v.as_i64()).map(|v| v as i32),
                                a.get(1)
                                    .and_then(|v| v.as_str())
                                    .map(|s| s.to_string())
                                    .unwrap_or_default(),
                            )
                        } else {
                            (e.as_i64().map(|v| v as i32), String::new())
                        };
                        if let Some(sub) = sub {
                            if sub > 0 && !fallback_parent_types.contains_key(&sub) {
                                fallback_parent_types.insert(sub, parent);
                            }
                            if sub > 0 {
                                subgenres.entry(parent).or_default().push((sub, name));
                            }
                        }
                    }
                }
            }
        }
        let movie_types: Vec<i32> = libraries
            .iter()
            .filter(|l| l.collection == Collection::Movies)
            .map(|l| l.type_id)
            .collect();
        Self {
            referer,
            play_domains,
            rewrite_rules,
            subgenres,
            libraries,
            fallback_parent_types,
            movie_types,
        }
    }
}

/// 源站条目（MacCMS `videolist` 的一项，也是 `items.json` 的内容）。
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct Vod {
    #[serde(default, deserialize_with = "de_opt_i64")]
    pub vod_id: Option<i64>,
    #[serde(default)]
    pub vod_name: Option<String>,
    #[serde(default)]
    pub vod_sub: Option<String>,
    #[serde(default)]
    pub vod_en: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub vod_year: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub vod_pubdate: Option<String>,
    #[serde(default, deserialize_with = "de_opt_i64")]
    pub type_id: Option<i64>,
    #[serde(default, deserialize_with = "de_opt_i64")]
    pub type_id_1: Option<i64>,
    #[serde(default)]
    pub type_name: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub vod_time: Option<String>,
    #[serde(default, deserialize_with = "de_opt_i64")]
    pub vod_time_add: Option<i64>,
    #[serde(default, deserialize_with = "de_opt_f64")]
    pub vod_score: Option<f64>,
    #[serde(default)]
    pub vod_class: Option<String>,
    #[serde(default)]
    pub vod_actor: Option<String>,
    #[serde(default)]
    pub vod_director: Option<String>,
    #[serde(default)]
    pub vod_area: Option<String>,
    #[serde(default)]
    pub vod_lang: Option<String>,
    #[serde(default)]
    pub vod_pic: Option<String>,
    #[serde(default)]
    pub vod_pic_slide: Option<String>,
    #[serde(default, deserialize_with = "de_opt_i64")]
    pub vod_douban_id: Option<i64>,
    #[serde(default, deserialize_with = "de_opt_i64")]
    pub vod_isend: Option<i64>,
    #[serde(default)]
    pub vod_remarks: Option<String>,
    #[serde(default)]
    pub vod_blurb: Option<String>,
    #[serde(default)]
    pub vod_content: Option<String>,
    #[serde(default)]
    pub vod_play_from: Option<String>,
    #[serde(default)]
    pub vod_play_url: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub vod_serial: Option<String>,
    #[serde(default, deserialize_with = "de_opt_string")]
    pub vod_total: Option<String>,
    /// 入库时间（毫秒），Node 版 `rowToVod` 的 `_first_seen_at`；
    /// 不进存库 JSON（`trim_vod` 白名单里没有它）。
    #[serde(default, rename = "_first_seen_at", skip_serializing)]
    pub first_seen_at: i64,
}

impl Vod {
    /// 年份前 4 位数字。
    pub fn year_num(&self) -> i64 {
        year_of_vod_value(&self.vod_year)
    }
}

/// `vod_year` 前 4 字符转数字（Node 版 `Number(String(vod_year).slice(0,4))`）。
pub fn year_of_vod_value(year: &Option<String>) -> i64 {
    let y = year.as_deref().unwrap_or("");
    y.chars()
        .take(4)
        .collect::<String>()
        .trim()
        .parse::<i64>()
        .unwrap_or(0)
}

fn de_opt_f64<'de, D>(d: D) -> Result<Option<f64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = Option::<Value>::deserialize(d)?;
    Ok(match v {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => n.as_f64(),
        Some(Value::String(s)) => s.trim().parse::<f64>().ok(),
        Some(Value::Bool(b)) => Some(b as i64 as f64),
        _ => None,
    })
}

fn de_opt_i64<'de, D>(d: D) -> Result<Option<i64>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = Option::<Value>::deserialize(d)?;
    Ok(match v {
        None | Some(Value::Null) => None,
        Some(Value::Number(n)) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        Some(Value::String(s)) => s.trim().parse::<i64>().ok(),
        Some(Value::Bool(b)) => Some(b as i64),
        _ => None,
    })
}

fn de_opt_string<'de, D>(d: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let v = Option::<Value>::deserialize(d)?;
    Ok(match v {
        None | Some(Value::Null) => None,
        Some(Value::String(s)) => Some(s),
        Some(Value::Number(n)) => Some(n.to_string()),
        Some(Value::Bool(b)) => Some(b.to_string()),
        _ => None,
    })
}

/// 播放地址改写：按顺序匹配规则，第一条命中即用；无规则返回原地址。
pub fn share_to_play(url: &str, rules: &[RewriteRule]) -> String {
    let raw = url.trim();
    for rule in rules {
        if rule.re.is_match(raw) {
            return rule.re.replace(raw, rule.replace.as_str()).into_owned();
        }
    }
    raw.to_string()
}

#[derive(Debug, Clone)]
pub struct PlayEntry {
    pub label: String,
    pub url: String,
}

#[derive(Debug, Clone)]
pub struct PlayGroup {
    pub name: String,
    pub entries: Vec<PlayEntry>,
}

/// `vod_play_from` / `vod_play_url` 按 `$$$` 分线路、`#` 分集、`$` 分标题与地址。
pub fn parse_groups(vod: &Vod, rules: &[RewriteRule]) -> Vec<PlayGroup> {
    let names: Vec<&str> = vod
        .vod_play_from
        .as_deref()
        .unwrap_or("")
        .split("$$$")
        .collect();
    let blocks: Vec<&str> = vod
        .vod_play_url
        .as_deref()
        .unwrap_or("")
        .split("$$$")
        .collect();
    let mut groups = Vec::new();
    for (i, block) in blocks.iter().enumerate() {
        let mut entries = Vec::new();
        for raw in block.split('#') {
            let text = raw.trim();
            if text.is_empty() {
                continue;
            }
            let cut = text.find('$');
            let label = match cut {
                Some(c) => clean(Some(&text[..c])),
                None => "正片".to_string(),
            };
            let label = if label.is_empty() {
                format!("第{}集", entries.len() + 1)
            } else {
                label
            };
            let url_raw = match cut {
                Some(c) => &text[c + 1..],
                None => text,
            };
            let url = share_to_play(&clean(Some(url_raw)), rules);
            if url.starts_with("http://") || url.starts_with("https://") {
                entries.push(PlayEntry { label, url });
            }
        }
        if !entries.is_empty() {
            let name = clean(Some(names.get(i).copied().unwrap_or("")));
            let name = if name.is_empty() {
                format!("线路{}", groups.len() + 1)
            } else {
                name
            };
            groups.push(PlayGroup { name, entries });
        }
    }
    groups
}

#[derive(Debug, Clone)]
pub struct SourceRef {
    pub name: String,
    pub url: String,
}

#[derive(Debug, Clone)]
pub struct Episode {
    pub label: String,
    pub index: usize,
    pub number: i64,
    pub sources: Vec<SourceRef>,
}

fn episode_number(label: &str) -> Option<i64> {
    static RE: std::sync::LazyLock<Regex> = std::sync::LazyLock::new(|| {
        Regex::new(r"(?:第\s*)?([0-9]+)\s*(?:集|话|話|回|期)").unwrap()
    });
    static PLAIN: std::sync::LazyLock<Regex> =
        std::sync::LazyLock::new(|| Regex::new(r"^([0-9]+)$").unwrap());
    if let Some(c) = RE.captures(label) {
        return c.get(1).unwrap().as_str().parse().ok();
    }
    if let Some(c) = PLAIN.captures(label) {
        return c.get(1).unwrap().as_str().parse().ok();
    }
    None
}

/// 取集列表：以集数最多的线路为基准，各线路按下标/标题对齐；
/// 集号从标题里解析（综艺日期类大集号改用顺序号），无源的集过滤掉。
pub fn episodes_of(vod: &Vod, rules: &[RewriteRule]) -> Vec<Episode> {
    let groups = parse_groups(vod, rules);
    if groups.is_empty() {
        return Vec::new();
    }
    let mut base_idx = 0;
    for (i, g) in groups.iter().enumerate() {
        if g.entries.len() > groups[base_idx].entries.len() {
            base_idx = i;
        }
    }
    let base = &groups[base_idx];
    let mut out = Vec::new();
    for (index, entry) in base.entries.iter().enumerate() {
        let mut sources = Vec::new();
        for g in &groups {
            let pos = g.entries.get(index);
            let cand = match pos {
                Some(p) if p.label == entry.label => Some(p),
                _ => {
                    if g.entries.len() == base.entries.len() {
                        pos
                    } else {
                        g.entries.iter().find(|e| e.label == entry.label)
                    }
                }
            };
            if let Some(c) = cand {
                sources.push(SourceRef {
                    name: g.name.clone(),
                    url: c.url.clone(),
                });
            }
        }
        let parsed = episode_number(&entry.label).unwrap_or(0);
        let number = if parsed > 0 && parsed < 10000 {
            parsed
        } else {
            (index + 1) as i64
        };
        let ep = Episode {
            label: entry.label.clone(),
            index,
            number,
            sources,
        };
        if !ep.sources.is_empty() {
            out.push(ep);
        }
    }
    out
}

/// 父类优先取源站 `type_id_1`；缺失/为 0 时按配置还原（库本体归自身，
/// 子分类归回所属库；旧的 `type_id>=100` 约定仍按 `floor(type_id/100)`）。
pub fn parent_type_of(vod: &Vod, cfg: &SourceConfig) -> i64 {
    let t = vod.type_id.unwrap_or(0);
    let p = vod.type_id_1.unwrap_or(0);
    if p > 0 {
        return p;
    }
    if let Some(&parent) = cfg.fallback_parent_types.get(&(t as i32)) {
        return parent as i64;
    }
    if t >= 100 {
        t / 100
    } else {
        t
    }
}

pub fn is_movie(vod: &Vod, cfg: &SourceConfig) -> bool {
    let parent = parent_type_of(vod, cfg);
    if !cfg.movie_types.is_empty() {
        cfg.movie_types.contains(&(parent as i32))
    } else {
        parent == 1
    }
}

pub fn ep_count(vod: &Vod, rules: &[RewriteRule]) -> Option<usize> {
    if vod
        .vod_play_url
        .as_deref()
        .map(|s| !s.is_empty())
        .unwrap_or(false)
    {
        return Some(episodes_of(vod, rules).len());
    }
    let num = |s: &Option<String>| -> f64 {
        s.as_deref()
            .unwrap_or("")
            .trim()
            .parse::<f64>()
            .unwrap_or(0.0)
    };
    let n = num(&vod.vod_serial);
    let n = if n != 0.0 { n } else { num(&vod.vod_total) };
    if n != 0.0 {
        Some(n as usize)
    } else {
        None
    }
}

/// `encodeURIComponent`：只留 `A-Z a-z 0-9 - _ . ! ~ * ' ( )`，其余百分号编码。
pub fn encode_uri_component(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.as_bytes() {
        let c = *b as char;
        if c.is_ascii_alphanumeric() || "-_.!~*'()".contains(c) {
            out.push(c);
        } else {
            out.push_str(&format!("%{:02X}", b));
        }
    }
    out
}

/// 按 `encodeURIComponent(k)=encodeURIComponent(v)` 拼查询串，空值跳过。
pub fn build_query(fields: &[(String, String)]) -> String {
    fields
        .iter()
        .filter(|(_, v)| !v.is_empty())
        .map(|(k, v)| format!("{}={}", encode_uri_component(k), encode_uri_component(v)))
        .collect::<Vec<_>>()
        .join("&")
}

/// 源站 HTTP 客户端：对标 Node 版 `czzy`（缓存 + 重试 + 载荷校验）。
pub struct SourceClient {
    api: String,
    referer: String,
    http: reqwest::Client,
    cache: Mutex<HashMap<String, (Instant, Value)>>,
}

impl SourceClient {
    pub fn new(api: String, referer: String) -> Self {
        let http = reqwest::Client::builder()
            .user_agent(UA)
            .build()
            .expect("reqwest client");
        Self {
            api,
            referer,
            http,
            cache: Mutex::new(HashMap::new()),
        }
    }

    /// 拉取一页 `videolist`。`fields` 按给定顺序拼查询串；
    /// `ttl` 为 0 不缓存；返回的 JSON 须 `code==1` 且 `list` 是数组。
    pub async fn czzy(
        &self,
        fields: Vec<(String, String)>,
        ttl: Duration,
        timeout: Duration,
        attempts: usize,
    ) -> anyhow::Result<Value> {
        let qs = build_query(&fields);
        let key = qs.clone();
        if !ttl.is_zero() {
            if let Some((at, data)) = self.cache.lock().unwrap().get(&key) {
                if at.elapsed() < ttl {
                    return Ok(data.clone());
                }
            }
        }
        let url = format!("{}?{}", self.api, qs);
        let mut last_err: Option<anyhow::Error> = None;
        for attempt in 0..attempts.max(1) {
            match self.fetch_once(&url, timeout).await {
                Ok(data) => {
                    if !ttl.is_zero() {
                        let mut cache = self.cache.lock().unwrap();
                        if cache.len() > CACHE_MAX {
                            cache.clear();
                        }
                        cache.insert(key, (Instant::now(), data.clone()));
                    }
                    return Ok(data);
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempt + 1 < attempts.max(1) {
                        tokio::time::sleep(Duration::from_millis(600 * (attempt as u64 + 1))).await;
                    }
                }
            }
        }
        Err(last_err.unwrap_or_else(|| anyhow::anyhow!("czzy 请求失败")))
    }

    async fn fetch_once(&self, url: &str, timeout: Duration) -> anyhow::Result<Value> {
        let res = self
            .http
            .get(url)
            .header("Referer", &self.referer)
            .timeout(timeout)
            .send()
            .await?;
        if !res.status().is_success() {
            anyhow::bail!("czzy HTTP {}", res.status().as_u16());
        }
        let data: Value = res.json().await?;
        let code_ok = data.get("code").and_then(|c| {
            c.as_i64()
                .or_else(|| c.as_str().and_then(|s| s.parse().ok()))
        }) == Some(1);
        if !code_ok || !data.get("list").is_some_and(|l| l.is_array()) {
            anyhow::bail!("czzy bad payload");
        }
        Ok(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cfg() -> SourceConfig {
        SourceConfig::from_json(&default_config_json(DEFAULT_API))
    }

    fn test_rules() -> Vec<RewriteRule> {
        test_cfg().rewrite_rules
    }

    #[test]
    fn share_to_play_rewrites_changzhang_share_url() {
        let rules = test_rules();
        assert_eq!(rules.len(), 1);
        // 长张两组其实是同一个地址：/share/ 网页地址改写成直接 m3u8
        assert_eq!(
            share_to_play("https://svip11.czzyplay.com/share/2385/abc123", &rules),
            "https://svip11.czzyplay.com/play/2385/abc123/index.m3u8"
        );
        assert_eq!(
            share_to_play(
                "https://svip11.czzyplay.com/play/2385/abc123/index.m3u8",
                &rules
            ),
            "https://svip11.czzyplay.com/play/2385/abc123/index.m3u8"
        );
        assert_eq!(
            share_to_play("https://example.com/play/1/x.m3u8", &rules),
            "https://example.com/play/1/x.m3u8"
        );
    }

    #[test]
    fn parse_groups_splits_lines_and_episodes() {
        let vod = Vod {
            vod_play_from: Some("changzhang$$$changzhangm3u8".to_string()),
            vod_play_url: Some(
                "第1集$https://a.com/1.m3u8#第2集$https://a.com/2.m3u8$$$第1集$https://b.com/1.m3u8".to_string(),
            ),
            ..Default::default()
        };
        let groups = parse_groups(&vod, &[]);
        assert_eq!(groups.len(), 2);
        assert_eq!(groups[0].name, "changzhang");
        assert_eq!(groups[0].entries.len(), 2);
        assert_eq!(groups[0].entries[0].label, "第1集");
        assert_eq!(groups[1].entries.len(), 1);
        // 无标题时默认“正片”，标题为空时按“第N集”
        let vod2 = Vod {
            vod_play_from: Some("".to_string()),
            vod_play_url: Some("https://a.com/1.m3u8#第2集$https://a.com/2.m3u8".to_string()),
            ..Default::default()
        };
        let g2 = parse_groups(&vod2, &[]);
        assert_eq!(g2.len(), 1);
        assert_eq!(g2[0].name, "线路1");
        assert_eq!(g2[0].entries[0].label, "正片");
        assert_eq!(g2[0].entries[1].label, "第2集");
        // 非 http 地址过滤掉
        let vod3 = Vod {
            vod_play_url: Some("第1集$ftp://a.com/1".to_string()),
            ..Default::default()
        };
        assert!(parse_groups(&vod3, &[]).is_empty());
    }

    #[test]
    fn episodes_of_aligns_sources_and_numbers() {
        let vod = Vod {
            vod_play_from: Some("A$$$B".to_string()),
            vod_play_url: Some(
                "第1集$https://a.com/1#第2集$https://a.com/2$$$第1集$https://b.com/1#第2集$https://b.com/2"
                    .to_string(),
            ),
            ..Default::default()
        };
        let eps = episodes_of(&vod, &[]);
        assert_eq!(eps.len(), 2);
        assert_eq!(eps[0].number, 1);
        assert_eq!(eps[0].sources.len(), 2);
        assert_eq!(eps[1].number, 2);
        // 综艺日期集号是大数字，改用顺序号
        let vod2 = Vod {
            vod_play_url: Some("20261226期$https://a.com/1#20261223期$https://a.com/2".to_string()),
            ..Default::default()
        };
        let eps2 = episodes_of(&vod2, &[]);
        assert_eq!(eps2[0].number, 1);
        assert_eq!(eps2[1].number, 2);
        // 裸数字标题
        let vod3 = Vod {
            vod_play_url: Some("1$https://a.com/1#2$https://a.com/2".to_string()),
            ..Default::default()
        };
        assert_eq!(episodes_of(&vod3, &[])[1].number, 2);
    }

    #[test]
    fn parent_type_and_is_movie() {
        let cfg = test_cfg();
        let movie = Vod {
            type_id: Some(1),
            type_id_1: Some(1),
            ..Default::default()
        };
        assert_eq!(parent_type_of(&movie, &cfg), 1);
        assert!(is_movie(&movie, &cfg));
        // 子分类 6 纪录片归回电影库
        let doc = Vod {
            type_id: Some(6),
            ..Default::default()
        };
        assert_eq!(parent_type_of(&doc, &cfg), 1);
        assert!(is_movie(&doc, &cfg));
        // type_id_1 优先
        let tv = Vod {
            type_id: Some(6),
            type_id_1: Some(2),
            ..Default::default()
        };
        assert_eq!(parent_type_of(&tv, &cfg), 2);
        assert!(!is_movie(&tv, &cfg));
        // 旧约定：type_id>=100 且不在映射里，按 floor(/100)
        let old = Vod {
            type_id: Some(501),
            ..Default::default()
        };
        assert_eq!(parent_type_of(&old, &cfg), 5);
    }

    #[test]
    fn ep_count_uses_play_url_or_serial() {
        let vod = Vod {
            vod_play_url: Some("第1集$https://a.com/1#第2集$https://a.com/2".to_string()),
            ..Default::default()
        };
        assert_eq!(ep_count(&vod, &[]), Some(2));
        let vod2 = Vod {
            vod_serial: Some("12".to_string()),
            ..Default::default()
        };
        assert_eq!(ep_count(&vod2, &[]), Some(12));
        assert_eq!(ep_count(&Vod::default(), &[]), None);
    }

    #[test]
    fn encode_uri_component_matches_js() {
        assert_eq!(encode_uri_component("a b&c=d"), "a%20b%26c%3Dd");
        assert_eq!(
            encode_uri_component("超级飞侠"),
            "%E8%B6%85%E7%BA%A7%E9%A3%9E%E4%BE%A0"
        );
        assert_eq!(encode_uri_component("abc-_.!~*'()"), "abc-_.!~*'()");
    }

    #[tokio::test]
    async fn czzy_retries_and_caches() {
        use axum::routing::get;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = hits.clone();
        let app = axum::Router::new().route(
            "/api.php/provide/vod/",
            get(move || {
                let hits2 = hits2.clone();
                async move {
                    let n = hits2.fetch_add(1, Ordering::SeqCst);
                    if n == 0 {
                        (axum::http::StatusCode::INTERNAL_SERVER_ERROR, "boom")
                    } else {
                        (
                            axum::http::StatusCode::OK,
                            r#"{"code":1,"list":[{"vod_id":1,"vod_name":"超级飞侠"}]}"#,
                        )
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = SourceClient::new(
            format!("http://127.0.0.1:{}/api.php/provide/vod/", port),
            "http://127.0.0.1/".to_string(),
        );
        // 第一次 500、第二次成功：重试生效
        let data = client
            .czzy(
                vec![
                    ("ac".to_string(), "videolist".to_string()),
                    ("pg".to_string(), "1".to_string()),
                ],
                Duration::from_secs(300),
                Duration::from_secs(5),
                3,
            )
            .await
            .unwrap();
        assert_eq!(data["list"][0]["vod_name"], "超级飞侠");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        // 第二次走缓存，不再发请求
        let data2 = client
            .czzy(
                vec![
                    ("ac".to_string(), "videolist".to_string()),
                    ("pg".to_string(), "1".to_string()),
                ],
                Duration::from_secs(300),
                Duration::from_secs(5),
                3,
            )
            .await
            .unwrap();
        assert_eq!(data2["list"][0]["vod_name"], "超级飞侠");
        assert_eq!(hits.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn czzy_rejects_bad_payload() {
        use axum::routing::get;
        let app = axum::Router::new().route(
            "/api.php/provide/vod/",
            get(|| async { (axum::http::StatusCode::OK, r#"{"code":0,"list":[]}"#) }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = SourceClient::new(
            format!("http://127.0.0.1:{}/api.php/provide/vod/", port),
            "http://127.0.0.1/".to_string(),
        );
        let err = client
            .czzy(
                vec![("ac".to_string(), "videolist".to_string())],
                Duration::ZERO,
                Duration::from_secs(5),
                1,
            )
            .await
            .unwrap_err();
        assert!(err.to_string().contains("bad payload"), "{}", err);
    }
}
