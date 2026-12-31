//! HLS 探测与后台画质探测循环：对标 Node 版 `11-media.js` 的后半部分。
//!
//! - `fetch_hls_text`：带上限的播放列表抓取（512KB、4.5 秒）。
//! - `probe_segment_resolution`：取首个分片前 256KB 读 SPS 真实分辨率。
//! - `probe_hls`：变体/字幕解析 + 分片 SPS 兜底，30 分钟缓存、同一地址
//!   在途去重（Node 版 `hlsProbeCache` / `hlsProbeInFlight`）。
//! - `media_sources`：Emby MediaSources（未探测默认 1080P，免得 Rex 归到「其他」）。
//! - `QualityProbe`：后台探测状态机；`probe_step` 一次只探一行，
//!   由调用方在放锁后 sleep（`QUALITY_PROBE_DELAY_MS`），面板/Emby 不会被卡住。

use crate::config::QUALITY_MIN_WIDTH_DEFAULT;
use crate::db::{self, Db};
use crate::quality::sps;
use crate::quality::width::eff_width;
use crate::quality::{block_enabled, min_width, quality_get, quality_upsert};
use crate::source::UA;
use crate::source::{Episode, RewriteRule, Vod};
use futures::StreamExt;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

pub const QUALITY_PROBE_DELAY_MS: u64 = 1500;
const HLS_CACHE_TTL_MS: i64 = 30 * 60_000;
const HLS_CACHE_MAX: usize = 400;

/// 带上限的播放列表抓取：返回（文本，是否被截断）。
pub async fn fetch_hls_text(
    client: &reqwest::Client,
    url: &str,
    max_bytes: usize,
    timeout_ms: u64,
    referer: &str,
) -> Option<(String, bool)> {
    let res = client
        .get(url)
        .header("User-Agent", UA)
        .header("Referer", referer)
        .timeout(Duration::from_millis(timeout_ms))
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let mut chunks: Vec<u8> = Vec::new();
    let mut truncated = false;
    let mut stream = res.bytes_stream();
    while let Some(item) = stream.next().await {
        let bytes = item.ok()?;
        if chunks.len() + bytes.len() > max_bytes {
            let take = max_bytes - chunks.len();
            chunks.extend_from_slice(&bytes[..take]);
            truncated = true;
            break;
        }
        chunks.extend_from_slice(&bytes);
    }
    Some((String::from_utf8_lossy(&chunks).into_owned(), truncated))
}

fn parse_hls_attrs(line: &str) -> HashMap<String, String> {
    let mut attrs = HashMap::new();
    let body = match line.find(':') {
        Some(i) => &line[i + 1..],
        None => line,
    };
    static RE: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r#"([A-Z0-9-]+)=("[^"]*"|[^,]*)"#).unwrap());
    for cap in RE.captures_iter(body) {
        let mut value = cap[2].trim().to_string();
        if value.starts_with('"') && value.ends_with('"') && value.len() >= 2 {
            value = value[1..value.len() - 1].to_string();
        }
        attrs.insert(cap[1].to_string(), value);
    }
    attrs
}

fn subtitle_codec_of(url: &str) -> String {
    let ext = url
        .split('?')
        .next()
        .unwrap_or("")
        .rsplit('.')
        .next()
        .unwrap_or("")
        .to_lowercase();
    match ext.as_str() {
        "srt" | "vtt" | "ass" => ext,
        "ssa" => "ass".to_string(),
        _ => "vtt".to_string(),
    }
}

fn normalize_codec(raw: &str) -> String {
    let c = raw.to_lowercase();
    if c.is_empty() {
        return String::new();
    }
    if c.starts_with("avc1") || c == "avc" {
        return "h264".to_string();
    }
    if c.starts_with("hvc1") || c.starts_with("hev1") || c.starts_with("hevc") {
        return "hevc".to_string();
    }
    if c.starts_with("mp4a") {
        return "aac".to_string();
    }
    if c.starts_with("ac-3") || c == "ac3" {
        return "ac3".to_string();
    }
    if c.starts_with("ec-3") || c == "eac3" {
        return "eac3".to_string();
    }
    c.split('.').next().unwrap_or("").to_string()
}

/// 取播放列表首个分片的前 256KB，解析 SPS 读真实分辨率。
pub async fn probe_segment_resolution(
    client: &reqwest::Client,
    play_url: &str,
    referer: &str,
) -> Option<(i64, i64)> {
    let (text, _) = fetch_hls_text(client, play_url, 512 * 1024, 4500, referer).await?;
    let lines: Vec<&str> = text.lines().collect();
    let mut seg_uri: Option<&str> = None;
    for (i, l) in lines.iter().enumerate() {
        if l.trim().to_ascii_uppercase().starts_with("#EXTINF:") {
            seg_uri = lines.get(i + 1).map(|s| s.trim());
            break;
        }
    }
    let seg_uri = seg_uri.filter(|s| !s.is_empty())?;
    let seg_url = reqwest::Url::parse(play_url)
        .and_then(|base| base.join(seg_uri))
        .ok()?
        .to_string();
    let res = client
        .get(&seg_url)
        .header("Range", "bytes=0-262143")
        .timeout(Duration::from_millis(15000))
        .send()
        .await
        .ok()?;
    if !(res.status().is_success() || res.status().as_u16() == 206) {
        return None;
    }
    let buf = res.bytes().await.ok()?;
    let mut i = 0usize;
    while i + 4 < buf.len() {
        let sc = if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 1 {
            3
        } else if buf[i] == 0 && buf[i + 1] == 0 && buf[i + 2] == 0 && buf[i + 3] == 1 {
            4
        } else {
            0
        };
        if sc == 0 {
            i += 1;
            continue;
        }
        if buf[i + sc] & 0x1f == 7 {
            let mut end = i + sc + 1;
            while end + 3 < buf.len()
                && !(buf[end] == 0
                    && buf[end + 1] == 0
                    && (buf[end + 2] == 1 || (buf[end + 2] == 0 && buf[end + 3] == 1)))
            {
                end += 1;
            }
            if let Some((w, h)) = sps::parse_sps_resolution(&buf[i + sc..end]) {
                return Some((w as i64, h as i64));
            }
        }
        i += sc;
    }
    None
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct Subtitle {
    pub url: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    pub codec: String,
    #[serde(default)]
    pub default: bool,
    #[serde(default)]
    pub forced: bool,
}

#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct ProbeData {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub width: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub height: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bandwidth: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub audio_codec: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub duration: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub frame_rate: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub video_range: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub subtitles: Option<Vec<Subtitle>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub truncated: Option<bool>,
}

/// HLS 探测缓存（30 分钟）+ 在途去重。
pub struct ProbeState {
    pub referer: String,
    cache: Mutex<HashMap<String, (i64, Option<ProbeData>)>>,
    in_flight: Mutex<HashMap<String, Arc<tokio::sync::Notify>>>,
}

impl ProbeState {
    pub fn new(referer: String) -> Self {
        Self {
            referer,
            cache: Mutex::new(HashMap::new()),
            in_flight: Mutex::new(HashMap::new()),
        }
    }

    /// 缓存命中（30 分钟内），未命中返回 None。
    pub fn cached(&self, url: &str) -> Option<Option<ProbeData>> {
        let map = self.cache.lock().unwrap();
        map.get(url)
            .filter(|(at, _)| crate::users::now_ms() - *at < HLS_CACHE_TTL_MS)
            .map(|(_, d)| d.clone())
    }

    fn store(&self, url: &str, data: Option<ProbeData>) {
        let mut map = self.cache.lock().unwrap();
        if map.len() > HLS_CACHE_MAX {
            map.clear();
        }
        map.insert(url.to_string(), (crate::users::now_ms(), data));
    }
}

/// 探测一个播放地址：缓存 → 在途等待 → 实测；`vod_id` 给定时把测到的
/// 分辨率写进画质库（与 Node 版 `probeHls` 一致）。
pub async fn probe_hls(
    state: &ProbeState,
    db: &Db,
    client: &reqwest::Client,
    url: &str,
    vod_id: i64,
) -> Option<ProbeData> {
    if !url.starts_with("http://") && !url.starts_with("https://") {
        return None;
    }
    if let Some(hit) = state.cached(url) {
        if vod_id > 0 {
            if let Some(d) = &hit {
                if let (Some(w), Some(h)) = (d.width, d.height) {
                    if w > 0 {
                        quality_upsert(db, vod_id, w, h);
                    }
                }
            }
        }
        return hit;
    }
    let (notify, is_creator) = {
        let mut inflight = state.in_flight.lock().unwrap();
        match inflight.get(url) {
            Some(n) => (n.clone(), false),
            None => {
                let n = Arc::new(tokio::sync::Notify::new());
                inflight.insert(url.to_string(), n.clone());
                (n, true)
            }
        }
    };
    if !is_creator {
        // 先注册等待再读缓存（`Notify::notified` + `enable` 的标准用法），
        // 否则创建者刚好在此时完成并通知，等待会永远挂住。
        let fut = notify.notified();
        tokio::pin!(fut);
        fut.as_mut().enable();
        if let Some(hit) = state.cached(url) {
            return hit;
        }
        fut.await;
        return state.cached(url).flatten();
    }
    let data = probe_hls_once(state, db, client, url, vod_id).await;
    state.store(url, data.clone());
    {
        let mut inflight = state.in_flight.lock().unwrap();
        inflight.remove(url);
    }
    notify.notify_waiters();
    data
}

async fn probe_hls_once(
    state: &ProbeState,
    db: &Db,
    client: &reqwest::Client,
    url: &str,
    vod_id: i64,
) -> Option<ProbeData> {
    let referer = state.referer.clone();
    let (first_text, first_truncated) =
        fetch_hls_text(client, url, 512 * 1024, 4500, &referer).await?;
    let lines: Vec<&str> = first_text.lines().collect();
    let mut variants: Vec<(HashMap<String, String>, String)> = Vec::new();
    let mut subtitles: Vec<Subtitle> = Vec::new();
    let mut pending: Option<HashMap<String, String>> = None;
    for raw in &lines {
        let line = raw.trim();
        if line.starts_with("#EXT-X-STREAM-INF:") {
            pending = Some(parse_hls_attrs(line));
            continue;
        }
        if line.starts_with("#EXT-X-MEDIA:") {
            let attrs = parse_hls_attrs(line);
            if attrs.get("TYPE").map(|t| t.to_uppercase()).as_deref() == Some("SUBTITLES") {
                if let Some(uri) = attrs.get("URI") {
                    if let Ok(sub_url) = reqwest::Url::parse(url).and_then(|b| b.join(uri)) {
                        let sub_url = sub_url.to_string();
                        if !subtitles.iter().any(|s| s.url == sub_url) {
                            subtitles.push(Subtitle {
                                url: sub_url.clone(),
                                name: attrs
                                    .get("NAME")
                                    .cloned()
                                    .or_else(|| attrs.get("LANGUAGE").cloned())
                                    .unwrap_or_else(|| format!("字幕 {}", subtitles.len() + 1)),
                                language: attrs.get("LANGUAGE").cloned(),
                                codec: subtitle_codec_of(&sub_url),
                                default: attrs
                                    .get("DEFAULT")
                                    .map(|v| v.eq_ignore_ascii_case("yes"))
                                    .unwrap_or(false),
                                forced: attrs
                                    .get("FORCED")
                                    .map(|v| v.eq_ignore_ascii_case("yes"))
                                    .unwrap_or(false),
                            });
                        }
                    }
                }
            }
            continue;
        }
        if !line.is_empty() && !line.starts_with('#') {
            if let Some(p) = pending.take() {
                variants.push((p, line.to_string()));
            }
        }
    }
    let mut width = 0i64;
    let mut height = 0i64;
    let mut bandwidth = 0i64;
    let mut codecs = String::new();
    let mut frame_rate = 0f64;
    let mut video_range = String::new();
    let mut best: Option<&(HashMap<String, String>, String)> = None;
    if !variants.is_empty() {
        best = Some(&variants[0]);
        for v in &variants {
            let bw =
                v.0.get("BANDWIDTH")
                    .and_then(|s| s.parse::<i64>().ok())
                    .unwrap_or(0);
            let best_bw = best
                .unwrap()
                .0
                .get("BANDWIDTH")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
            if bw >= best_bw {
                best = Some(v);
            }
        }
        let b = best.unwrap();
        bandwidth =
            b.0.get("BANDWIDTH")
                .and_then(|s| s.parse::<i64>().ok())
                .unwrap_or(0);
        if let Some(res) = b.0.get("RESOLUTION") {
            if let Some((w, h)) = res.split_once('x') {
                width = w.parse().unwrap_or(0);
                height = h.parse().unwrap_or(0);
            }
        }
        codecs = b.0.get("CODECS").cloned().unwrap_or_default();
        frame_rate =
            b.0.get("FRAME-RATE")
                .and_then(|s| s.parse::<f64>().ok())
                .unwrap_or(0.0);
        video_range = b.0.get("VIDEO-RANGE").cloned().unwrap_or_default();
    }
    let codec_list: Vec<String> = codecs
        .split(',')
        .map(|x| x.trim().to_string())
        .filter(|x| !x.is_empty())
        .collect();
    let video_codec = normalize_codec(
        codec_list
            .iter()
            .find(|c| {
                let l = c.to_lowercase();
                l.starts_with("avc")
                    || l.starts_with("hvc")
                    || l.starts_with("hev")
                    || l.starts_with("vp9")
                    || l.starts_with("vp09")
                    || l.starts_with("av01")
            })
            .map(|s| s.as_str())
            .unwrap_or(""),
    );
    let audio_codec = normalize_codec(
        codec_list
            .iter()
            .find(|c| {
                let l = c.to_lowercase();
                l.starts_with("mp4a")
                    || l.starts_with("ac-3")
                    || l.starts_with("ec-3")
                    || l.starts_with("opus")
                    || l.starts_with("mp3")
            })
            .map(|s| s.as_str())
            .unwrap_or(""),
    );
    // 单路媒体列表没有变体、RESOLUTION 为空时，用分片 SPS 读真实分辨率。
    if width == 0 && variants.is_empty() {
        if let Some((w, h)) = probe_segment_resolution(client, url, &referer).await {
            width = w;
            height = h;
        }
    }
    let mut playlist_text = first_text.clone();
    let mut playlist_truncated = first_truncated;
    if !variants.is_empty() {
        if let Some(b) = best {
            if let Ok(variant_url) = reqwest::Url::parse(url).and_then(|base| base.join(&b.1)) {
                match fetch_hls_text(client, variant_url.as_str(), 512 * 1024, 4500, &referer).await
                {
                    Some((t, trunc)) => {
                        playlist_text = t;
                        playlist_truncated = trunc;
                    }
                    None => playlist_text = String::new(),
                }
            }
        }
    }
    let mut duration = 0f64;
    let mut saw_end = false;
    for raw in playlist_text.lines() {
        let line = raw.trim();
        if line == "#EXT-X-ENDLIST" {
            saw_end = true;
            continue;
        }
        if let Some(cap) = line.strip_prefix("#EXTINF:") {
            let num: String = cap
                .chars()
                .take_while(|c| c.is_ascii_digit() || *c == '.')
                .collect();
            duration += num.parse::<f64>().unwrap_or(0.0);
        }
    }
    if !saw_end || duration <= 0.0 {
        duration = 0.0;
    } else {
        duration = (duration * 1000.0).round() / 1000.0;
    }
    let data = if width != 0
        || height != 0
        || bandwidth != 0
        || !video_codec.is_empty()
        || !audio_codec.is_empty()
        || duration != 0.0
        || !subtitles.is_empty()
    {
        Some(ProbeData {
            width: if width != 0 { Some(width) } else { None },
            height: if height != 0 { Some(height) } else { None },
            bandwidth: if bandwidth != 0 {
                Some(bandwidth)
            } else {
                None
            },
            video_codec: if video_codec.is_empty() {
                None
            } else {
                Some(video_codec)
            },
            audio_codec: if audio_codec.is_empty() {
                None
            } else {
                Some(audio_codec)
            },
            duration: if duration != 0.0 {
                Some(duration)
            } else {
                None
            },
            frame_rate: if frame_rate != 0.0 {
                Some(frame_rate)
            } else {
                None
            },
            video_range: if video_range.is_empty() {
                None
            } else {
                Some(video_range)
            },
            subtitles: if subtitles.is_empty() {
                None
            } else {
                Some(subtitles)
            },
            truncated: if playlist_truncated { Some(true) } else { None },
        })
    } else {
        None
    };
    if vod_id > 0 && width > 0 && height > 0 {
        quality_upsert(db, vod_id, width, height);
    }
    let _ = state;
    data
}

/// 后台探测用：取某条目第一集的全部播放源，逐个解析分片 SPS，取等效宽度
/// 最大的一组；全部读不到返回 (0, 0)（记为已探测，不再重复探）。
pub async fn probe_item_quality(
    vod: &Vod,
    rules: &[RewriteRule],
    client: &reqwest::Client,
    referer: &str,
) -> (i64, i64) {
    let eps = crate::source::episodes_of(vod, rules);
    if eps.is_empty() || eps[0].sources.is_empty() {
        return (0, 0);
    }
    let mut best: Option<(i64, i64)> = None;
    for s in &eps[0].sources {
        if let Some(r) = probe_segment_resolution(client, &s.url, referer).await {
            let better = match best {
                None => true,
                Some(b) => eff_width(r.0, r.1) > eff_width(b.0, b.1),
            };
            if better {
                best = Some(r);
            }
        }
    }
    best.unwrap_or((0, 0))
}

/// Emby MediaSources：`probes[i]` 是 PlaybackInfo 里已等到的探测结果，
/// 没传时读探测缓存；没探测到时默认报 1080P，免得 Rex 把源归到「其他」。
pub fn media_sources(
    state: &ProbeState,
    item_id: &str,
    ep: &Episode,
    probes: &[Option<ProbeData>],
) -> Vec<Value> {
    ep.sources
        .iter()
        .enumerate()
        .map(|(i, s)| {
            let p = probes
                .get(i)
                .cloned()
                .flatten()
                .or_else(|| state.cached(&s.url).flatten());
            let w = p.as_ref().and_then(|x| x.width).unwrap_or(1920);
            let h = p.as_ref().and_then(|x| x.height).unwrap_or(1080);
            let mut streams = vec![
                json!({
                    "Index": 0, "Type": "Video",
                    "Codec": p.as_ref().and_then(|x| x.video_codec.clone()).unwrap_or_else(|| "h264".to_string()),
                    "IsDefault": true, "IsExternal": false,
                    "AverageFrameRate": p.as_ref().and_then(|x| x.frame_rate).unwrap_or(25.0),
                    "RealFrameRate": p.as_ref().and_then(|x| x.frame_rate).unwrap_or(25.0),
                    "VideoRange": p.as_ref().and_then(|x| x.video_range.clone()).unwrap_or_else(|| "SDR".to_string()),
                    "VideoRangeType": p.as_ref().and_then(|x| x.video_range.clone()).unwrap_or_else(|| "SDR".to_string()),
                    "ColorPrimaries": "bt709", "ColorSpace": "bt709", "ColorTransfer": "bt709", "BitDepth": 8,
                    "Width": w, "Height": h,
                    "BitRate": p.as_ref().and_then(|x| x.bandwidth),
                    "DisplayTitle": format!("{}x{}", w, h),
                }),
                json!({
                    "Index": 1, "Type": "Audio",
                    "Codec": p.as_ref().and_then(|x| x.audio_codec.clone()).unwrap_or_else(|| "aac".to_string()),
                    "IsDefault": true, "IsExternal": false, "DisplayTitle": "音频",
                    "Channels": 2, "ChannelLayout": "stereo", "SampleRate": 48000,
                }),
            ];
            let subs: Vec<Subtitle> = p
                .as_ref()
                .and_then(|x| x.subtitles.clone())
                .unwrap_or_default();
            let mut default_subtitle_index: i64 = -1;
            for (si, sub) in subs.iter().enumerate() {
                let index = 2 + si as i64;
                if default_subtitle_index < 0 && sub.default {
                    default_subtitle_index = index;
                }
                streams.push(json!({
                    "Index": index, "Type": "Subtitle", "Codec": sub.codec,
                    "Language": sub.language,
                    "DisplayTitle": if sub.name.is_empty() { sub.language.clone().unwrap_or_else(|| format!("字幕 {}", si + 1)) } else { sub.name.clone() },
                    "IsExternal": true, "IsDefault": sub.default, "IsForced": sub.forced,
                    "IsTextSubtitleStream": true, "DeliveryMethod": "External", "DeliveryUrl": sub.url,
                }));
            }
            if default_subtitle_index < 0 && !subs.is_empty() {
                default_subtitle_index = 2;
            }
            let runtime_ticks = p
                .as_ref()
                .and_then(|x| x.duration)
                .map(|d| (d * 10_000_000.0).round() as i64);
            json!({
                "Id": format!("{}-src-{}", item_id, i),
                "Name": s.name, "ItemId": item_id,
                "Protocol": "Http", "Type": "Default", "Container": "m3u8", "IsRemote": true,
                "Path": s.url, "DirectStreamUrl": s.url, "AddApiKeyToDirectStreamUrl": false,
                "SupportsDirectPlay": true, "SupportsDirectStream": true, "SupportsTranscoding": false,
                "IsInfiniteStream": false, "RequiresOpening": false, "RequiresClosing": false,
                "RequiresLooping": false, "SupportsProbing": true, "SupportsExternalStreams": !subs.is_empty(),
                "VideoType": "VideoFile",
                "Bitrate": p.as_ref().and_then(|x| x.bandwidth),
                "RunTimeTicks": runtime_ticks,
                "MediaStreams": streams,
                "DefaultAudioStreamIndex": 1,
                "DefaultSubtitleStreamIndex": if default_subtitle_index >= 0 { Value::from(default_subtitle_index) } else { Value::Null },
                "Formats": [],
            })
        })
        .collect()
}

// ---------------- 后台探测循环 ----------------

/// 游标：`{firstSeen, vodId}`，与匹配器游标同形。
#[derive(Debug, Clone, Default, serde::Serialize, serde::Deserialize)]
pub struct QualityCursor {
    #[serde(rename = "firstSeen")]
    pub first_seen: i64,
    #[serde(rename = "vodId")]
    pub vod_id: i64,
}

fn read_quality_cursor(db: &Db) -> Option<QualityCursor> {
    db::meta_get(db, "quality_probe_cursor")
        .and_then(|s| serde_json::from_str::<QualityCursor>(&s).ok())
        .filter(|c| c.first_seen >= 0 && c.vod_id > 0)
}

/// 后台探测状态（Node 版 `qualityProbe`）。
#[derive(Debug, Clone)]
pub struct QualityProbe {
    pub running: bool,
    pub stop_requested: bool,
    pub started: bool,
    pub done: bool,
    pub cursor: Option<QualityCursor>,
    pub processed: i64,
    pub low: i64,
    pub current: String,
    pub started_at: String,
    pub finished_at: String,
    pub error: String,
}

fn now_iso() -> String {
    // Node 版 `new Date().toISOString()` 同形（UTC、毫秒、Z 结尾）
    chrono::Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
}

impl QualityProbe {
    pub fn from_db(db: &Db) -> Self {
        Self {
            running: false,
            stop_requested: false,
            started: db::meta_get(db, "quality_probe_started").as_deref() == Some("1"),
            done: db::meta_get(db, "quality_probe_done").as_deref() == Some("1"),
            cursor: read_quality_cursor(db),
            processed: 0,
            low: 0,
            current: String::new(),
            started_at: String::new(),
            finished_at: String::new(),
            error: String::new(),
        }
    }

    /// 启动：返回 false 表示已在跑 / 开关关 / 已跑完且没要求 reset。
    /// 真正跑循环的是 `probe_step`，由调用方在后台任务里逐行驱动。
    pub fn start(&mut self, db: &Db, reset: bool) -> Result<bool, String> {
        if self.running {
            return Ok(false);
        }
        if !block_enabled(db) {
            return Ok(false);
        }
        if self.done && !reset {
            return Ok(false);
        }
        if reset {
            self.cursor = None;
            self.done = false;
            self.error = String::new();
            let _ = db::meta_set(db, "quality_probe_done", "0");
            let _ = db::meta_set(db, "quality_probe_cursor", "");
        }
        self.started = true;
        self.started_at = now_iso();
        self.finished_at = String::new();
        let _ = db::meta_set(db, "quality_probe_started", "1");
        Ok(true)
    }

    pub fn stop(&mut self) {
        self.stop_requested = true;
    }

    pub fn status(&self, db: &Db) -> Value {
        let (probed, blocked) = crate::quality::quality_stats(db);
        json!({
            "enabled": block_enabled(db),
            "minWidth": min_width(db),
            "probed": probed, "blocked": blocked,
            "running": self.running, "stopRequested": self.stop_requested,
            "started": self.started, "done": self.done, "cursor": self.cursor.is_some(),
            "processed": self.processed, "low": self.low, "current": self.current,
            "startedAt": self.started_at, "finishedAt": self.finished_at, "error": self.error,
        })
    }
}

pub enum ProbeStep {
    /// 本轮跑完（游标走到头）
    Done,
    /// 被要求停止
    Stopped,
    /// 处理了一行（已探测过，直接跳过，不用 sleep）
    Skipped,
    /// 处理了一行（实测了，调用方 sleep `QUALITY_PROBE_DELAY_MS` 后继续）
    Probed,
    /// 处理了一行但详情拉取失败：只记一条 warn 日志、不写库，
    /// 游标照常推进（与 Node 版 runQualityProbe 的 try/catch 一致）。
    /// 之前这里直接 `?` 抛错、游标不推进，驱动每 200ms 重试同一行，
    /// 源站已下架的条目（详情接口返回空 list）会把整轮探测卡死。
    Failed,
}

/// 后台探测单步：按游标取下一行（从新到旧），探完推进游标写库。
/// 单条详情拉取失败时只记日志、不写库，游标照常推进，本轮能跑完
/// （与 Node 版 runQualityProbe 的 per-item try/catch 一致）。
pub async fn probe_step(
    db: &Db,
    source: &crate::source::SourceClient,
    http: &reqwest::Client,
    rules: &[RewriteRule],
    probe: &mut QualityProbe,
    probe_state: &ProbeState,
    logs: &crate::state::Logs,
) -> Result<ProbeStep, String> {
    if probe.stop_requested {
        return Ok(ProbeStep::Stopped);
    }
    let row: Option<(i64, i64, String)> = {
        let conn = db.lock();
        let mut sql = "SELECT vod_id, first_seen_at, name FROM items WHERE type_id_1 IN (1,2,3,4)"
            .to_string();
        let params: Vec<i64> = match &probe.cursor {
            Some(c) => {
                sql.push_str(" AND (first_seen_at < ?1 OR (first_seen_at = ?1 AND vod_id < ?2))");
                vec![c.first_seen, c.vod_id]
            }
            None => vec![],
        };
        sql.push_str(" ORDER BY first_seen_at DESC, vod_id DESC LIMIT 1");
        let refs: Vec<&dyn rusqlite::types::ToSql> = params
            .iter()
            .map(|p| p as &dyn rusqlite::types::ToSql)
            .collect();
        let mut stmt = conn.prepare(&sql).map_err(|e| e.to_string())?;
        stmt.query_row(&refs[..], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, i64>(1)?,
                r.get::<_, String>(2)?,
            ))
        })
        .ok()
    };
    let Some((vod_id, first_seen, name)) = row else {
        probe.done = true;
        probe.finished_at = now_iso();
        let _ = db::meta_set(db, "quality_probe_done", "1");
        return Ok(ProbeStep::Done);
    };
    probe.current = name;
    probe.processed += 1;
    let outcome = if quality_get(db, vod_id).is_some() {
        ProbeStep::Skipped
    } else {
        match crate::playback::vod_detail_by_id(db, source, vod_id, false, 0).await {
            Ok(vod) => {
                let (w, h) = probe_item_quality(&vod, rules, http, &probe_state.referer).await;
                quality_upsert(db, vod_id, w, h);
                if w > 0 && eff_width(w, h) < min_width(db) {
                    probe.low += 1;
                }
                ProbeStep::Probed
            }
            Err(e) => {
                logs.push_level("warn", format!("[quality] probe failed #{}: {}", vod_id, e));
                ProbeStep::Failed
            }
        }
    };
    let cursor = QualityCursor { first_seen, vod_id };
    probe.cursor = Some(cursor.clone());
    let _ = db::meta_set(
        db,
        "quality_probe_cursor",
        &serde_json::to_string(&cursor).unwrap_or_default(),
    );
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::Db;
    use crate::source::SourceClient;
    use crate::state::Logs;

    fn insert_item(db: &Db, vod_id: i64, name: &str, first_seen: i64) {
        let json = serde_json::json!({
            "vod_id": vod_id, "vod_name": name, "type_id": 1, "type_id_1": 1,
            "vod_time": "2026-12-30 10:00:00", "vod_time_add": 1700000000,
            "vod_year": "2022", "vod_lang": "国语"
        })
        .to_string();
        db.lock()
            .execute(
                "INSERT INTO items(vod_id,type_id,type_id_1,name,sub,year,vod_time,vod_time_add,first_seen_at,json,score,play_hash) \
                 VALUES(?1,1,1,?2,'',2022,'2026-12-30 10:00:00',1700000000,?3,?4,NULL,'')",
                rusqlite::params![vod_id, name, first_seen, json],
            )
            .unwrap();
    }

    /// 源站已下架的条目（详情接口返回空 list）不能把探测卡死：
    /// 单条失败只记日志、游标照常推进，本轮能跑完（Node 版同款行为）。
    /// 回归：2026-12-31 1 号机探测卡在 151305「猫侍：开端特别篇」，
    /// 详情取不到、游标不推进，驱动每 200ms 重试同一行，done 永远 false。
    #[tokio::test]
    async fn probe_step_skips_failed_detail_and_advances_cursor() {
        // 本地源站：详情永远返回空 list（条目已被下架）
        let app = axum::Router::new().route(
            "/api.php/provide/vod/",
            axum::routing::get(|| async {
                (axum::http::StatusCode::OK, r#"{"code":1,"list":[]}"#)
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = SourceClient::new(
            format!("http://127.0.0.1:{}/api.php/provide/vod/", port),
            "http://127.0.0.1/".to_string(),
        );
        let http = reqwest::Client::new();
        let db = Db::open_memory();
        insert_item(&db, 100, "新片", 2000);
        insert_item(&db, 99, "旧片", 1000);
        let mut probe = QualityProbe::from_db(&db);
        let probe_state = ProbeState::new("http://127.0.0.1/".to_string());
        let logs = Logs::new();

        // 第一行（新片）详情失败 → Failed，但游标推进到它
        let out = probe_step(&db, &client, &http, &[], &mut probe, &probe_state, &logs)
            .await
            .unwrap();
        assert!(matches!(out, ProbeStep::Failed));
        assert_eq!(probe.cursor.as_ref().unwrap().vod_id, 100);
        // 第二行（旧片）同样失败 → Failed，游标继续推进
        let out = probe_step(&db, &client, &http, &[], &mut probe, &probe_state, &logs)
            .await
            .unwrap();
        assert!(matches!(out, ProbeStep::Failed));
        assert_eq!(probe.cursor.as_ref().unwrap().vod_id, 99);
        // 再无行 → Done，本轮跑完
        let out = probe_step(&db, &client, &http, &[], &mut probe, &probe_state, &logs)
            .await
            .unwrap();
        assert!(matches!(out, ProbeStep::Done));
        assert!(probe.done);
        assert!(!probe.finished_at.is_empty());
        // 两次失败都进了日志（面板系统页可见）
        let entries = logs.last(10);
        assert_eq!(entries.len(), 2);
        assert!(entries.iter().all(|e| e.text.contains("probe failed")));
    }

    /// start() 会写 startedAt（Node 版同款），跑完会写 finishedAt。
    #[test]
    fn probe_start_sets_started_at() {
        let db = Db::open_memory();
        let mut probe = QualityProbe::from_db(&db);
        assert!(probe.started_at.is_empty());
        assert!(probe.start(&db, true).unwrap());
        assert!(!probe.started_at.is_empty());
        assert!(probe.started_at.ends_with('Z'));
    }
}
