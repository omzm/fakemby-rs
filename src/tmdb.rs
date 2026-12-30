//! TMDB 客户端与 key 加密存储：对标 Node 版 `02-tmdb-store.js` 与
//! `05-tmdb-match.js` 的 `tmdbGet` / `tmdbSeasonYear`。
//!
//! - key 加密：`scrypt(SECRET, 'fakemby-tmdb-key-v1', 32)` 派生 AES-256-GCM 密钥，
//!   存储格式 `base64(iv[12] || tag[16] || 密文)`，与 Node 版完全一致，
//!   已用 Node 原函数生成的向量交叉验证。
//! - `tmdbGet`：key 以 `eyJ` 开头走 `Authorization: Bearer`，否则走
//!   `?api_key=`；429 最多重试 2 次；网络失败报 502。

use crate::db;
use crate::matcher::score::year_of;
use crate::source::build_query;
use aes_gcm::aead::Aead;
use aes_gcm::{Aes256Gcm, Key, KeyInit, Nonce};
use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use rand::RngCore;
use regex::Regex;
use rusqlite::Connection;
use serde::Serialize;
use serde_json::Value;
use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const TMDB_BASE_DEFAULT: &str = "https://api.themoviedb.org/3";
pub const TMDB_TIMEOUT: Duration = Duration::from_millis(20_000);

#[derive(Debug)]
pub enum TmdbError {
    /// 未填写 key（Node 版 status 400）。
    NoKey,
    /// 网络失败（Node 版 status 502）。
    Network(String),
    /// HTTP 状态错误，附状态码与详情。
    Status(u16, String),
}

impl fmt::Display for TmdbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TmdbError::NoKey => write!(f, "请先填写 TMDB API Key"),
            TmdbError::Network(e) => write!(f, "TMDB 请求失败：{}", e),
            TmdbError::Status(code, detail) => {
                if detail.is_empty() {
                    write!(f, "TMDB HTTP {}", code)
                } else {
                    write!(f, "TMDB HTTP {}：{}", code, detail)
                }
            }
        }
    }
}

impl std::error::Error for TmdbError {}

impl From<anyhow::Error> for TmdbError {
    fn from(e: anyhow::Error) -> Self {
        TmdbError::Network(e.to_string())
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `crypto.scryptSync(SECRET, 'fakemby-tmdb-key-v1', 32)`（N=16384, r=8, p=1）。
pub fn crypto_key(secret: &str) -> [u8; 32] {
    let params = scrypt::Params::new(14, 8, 1, 32).expect("scrypt params");
    let mut out = [0u8; 32];
    scrypt::scrypt(secret.as_bytes(), b"fakemby-tmdb-key-v1", &params, &mut out).expect("scrypt");
    out
}

/// AES-256-GCM 加密，返回 `base64(iv || tag || 密文)`。
pub fn encrypt_meta_secret(plain: &str, secret: &str) -> Result<String, TmdbError> {
    let key = crypto_key(secret);
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key));
    let mut iv = [0u8; 12];
    rand::thread_rng().fill_bytes(&mut iv);
    let nonce = Nonce::from_slice(&iv);
    let ct = cipher
        .encrypt(nonce, plain.as_bytes())
        .map_err(|e| TmdbError::Network(e.to_string()))?;
    // aes-gcm 的 encrypt 返回 密文||tag；Node 版存 iv||tag||密文
    let (enc, tag) = ct.split_at(ct.len() - 16);
    let mut buf = Vec::with_capacity(28 + enc.len());
    buf.extend_from_slice(&iv);
    buf.extend_from_slice(tag);
    buf.extend_from_slice(enc);
    Ok(B64.encode(buf))
}

/// 解密 `base64(iv || tag || 密文)`；长度不足 29 字节报“密文损坏”。
pub fn decrypt_meta_secret(value: &str, secret: &str) -> Result<String, TmdbError> {
    let buf = B64
        .decode(value.trim())
        .map_err(|_| TmdbError::Network("密文损坏".to_string()))?;
    if buf.len() < 29 {
        return Err(TmdbError::Network("密文损坏".to_string()));
    }
    let key = crypto_key(secret);
    let cipher = Aes256Gcm::new(Key::<Aes256Gcm>::from_slice(&key));
    let nonce = Nonce::from_slice(&buf[0..12]);
    let mut ct = Vec::with_capacity(buf.len() - 12);
    ct.extend_from_slice(&buf[28..]);
    ct.extend_from_slice(&buf[12..28]);
    let plain = cipher
        .decrypt(nonce, ct.as_slice())
        .map_err(|_| TmdbError::Network("密文损坏".to_string()))?;
    String::from_utf8(plain).map_err(|_| TmdbError::Network("密文损坏".to_string()))
}

static BEARER_RE: std::sync::LazyLock<Regex> =
    std::sync::LazyLock::new(|| Regex::new(r"(?i)^Bearer\s+").unwrap());

/// 去首尾空白、剥掉开头的 `Bearer `；空 key 报错。
pub fn tmdb_key_of(k: Option<&str>) -> Result<String, TmdbError> {
    let key = BEARER_RE
        .replace(k.unwrap_or("").trim(), "")
        .trim()
        .to_string();
    if key.is_empty() {
        return Err(TmdbError::NoKey);
    }
    Ok(key)
}

/// 从 meta 读已保存的 key（`tmdb_api_key_enc`，解密失败返回空串）；
/// 旧版明文 `tmdb_api_key` 读到后加密迁移并删除明文。
pub fn load_stored_tmdb_key(conn: &Connection, secret: &str) -> String {
    if let Some(enc) = db::meta_get(conn, "tmdb_api_key_enc") {
        match decrypt_meta_secret(&enc, secret) {
            Ok(k) => return k,
            Err(e) => {
                eprintln!(
                    "[tmdb] 已保存的 API Key 无法解密（TOKEN_SECRET 变更？），请重新填写：{}",
                    e
                );
                return String::new();
            }
        }
    }
    let legacy = db::meta_get(conn, "tmdb_api_key").unwrap_or_default();
    if !legacy.is_empty() {
        match encrypt_meta_secret(&legacy, secret) {
            Ok(enc) => {
                let _ = db::meta_set(conn, "tmdb_api_key_enc", &enc);
                let _ = conn.execute("DELETE FROM meta WHERE key='tmdb_api_key'", []);
            }
            Err(e) => eprintln!("[tmdb] API Key 加密迁移失败: {}", e),
        }
    }
    legacy
}

/// TMDB API 客户端。
pub struct TmdbClient {
    base: String,
    key: String,
    http: reqwest::Client,
    season_cache: Mutex<HashMap<(i64, u32), Option<i32>>>,
}

impl TmdbClient {
    pub fn key(&self) -> &str {
        &self.key
    }

    pub fn new(base: String, key: String) -> Result<Self, TmdbError> {
        let key = tmdb_key_of(Some(&key))?;
        let http = reqwest::Client::builder()
            .user_agent(crate::source::UA)
            .build()
            .map_err(|e| TmdbError::Network(e.to_string()))?;
        Ok(Self {
            base,
            key,
            http,
            season_cache: Mutex::new(HashMap::new()),
        })
    }

    /// `tmdbGet`：空值参数跳过；`eyJ` 开头的 key 走 Bearer，否则走 `api_key`；
    /// 429 最多重试 2 次（`Retry-After` 秒数，无效时 `(attempt+1)*3` 秒，上限 10 秒）。
    pub async fn get(&self, path: &str, params: &[(&str, &str)]) -> Result<Value, TmdbError> {
        let mut attempt = 0;
        loop {
            let mut all_params: Vec<(String, String)> = params
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            let mut url = format!("{}{}", self.base, path);
            let mut headers = reqwest::header::HeaderMap::new();
            headers.insert(
                reqwest::header::ACCEPT,
                reqwest::header::HeaderValue::from_static("application/json"),
            );
            if self.key.starts_with("eyJ") {
                headers.insert(
                    reqwest::header::AUTHORIZATION,
                    reqwest::header::HeaderValue::from_str(&format!("Bearer {}", self.key))
                        .map_err(|e| TmdbError::Network(e.to_string()))?,
                );
            } else {
                all_params.push(("api_key".to_string(), self.key.clone()));
            }
            let qs = build_query(&all_params);
            if !qs.is_empty() {
                url = format!("{}?{}", url, qs);
            }
            let res = self
                .http
                .get(&url)
                .headers(headers)
                .timeout(TMDB_TIMEOUT)
                .send()
                .await;
            let res = match res {
                Ok(r) => r,
                Err(e) => return Err(TmdbError::Network(e.to_string())),
            };
            let status = res.status();
            if status.as_u16() == 429 && attempt < 2 {
                let retry_after = res
                    .headers()
                    .get("retry-after")
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.trim().parse::<f64>().ok())
                    .filter(|v| *v > 0.0);
                let wait_s = retry_after.unwrap_or(((attempt + 1) * 3) as f64);
                tokio::time::sleep(Duration::from_millis((wait_s * 1000.0).min(10_000.0) as u64))
                    .await;
                attempt += 1;
                continue;
            }
            if !status.is_success() {
                let detail = res
                    .json::<Value>()
                    .await
                    .ok()
                    .and_then(|d| {
                        d.get("status_message")
                            .or_else(|| d.get("message"))
                            .and_then(|m| m.as_str().map(|s| s.to_string()))
                    })
                    .unwrap_or_default();
                return Err(TmdbError::Status(status.as_u16(), detail));
            }
            let data: Value = res
                .json()
                .await
                .map_err(|e| TmdbError::Network(e.to_string()))?;
            return Ok(data);
        }
    }

    /// 季年份：季存在且有播出年 → 年份；存在但无播出年 → `Some(0)`；
    /// 季不存在（404）→ `None`（缓存后不再请求）；季号 0 不发请求 → `Some(0)`。
    pub async fn season_year(&self, tv_id: i64, season: u32) -> Result<Option<i32>, TmdbError> {
        if season == 0 {
            return Ok(Some(0));
        }
        if let Some(v) = self.season_cache.lock().unwrap().get(&(tv_id, season)) {
            return Ok(*v);
        }
        let path = format!("/tv/{}/season/{}", tv_id, season);
        let result = match self.get(&path, &[("language", "zh-CN")]).await {
            Ok(d) => {
                let y = year_of(d.get("air_date").and_then(|v| v.as_str()));
                Some(y)
            }
            Err(TmdbError::Status(404, _)) => None,
            Err(e) => return Err(e),
        };
        {
            let mut cache = self.season_cache.lock().unwrap();
            if cache.len() > 500 {
                cache.clear();
            }
            cache.insert((tv_id, season), result);
        }
        Ok(result)
    }
}

/// 匹配失败记录：对标 Node 版 `tmdbMarkFailed` / `tmdbClearFailed` / `tmdbFailedCount` / `tmdbFailedItems`。
pub fn mark_failed(conn: &Connection, vod_id: i64, err: &str) {
    let msg: String = if err.is_empty() {
        "未匹配".to_string()
    } else {
        err.chars().take(300).collect()
    };
    let _ = conn.execute(
        "INSERT INTO tmdb_failed(vod_id,error,attempts,updated_at) VALUES(?1,?2,1,?3) \
         ON CONFLICT(vod_id) DO UPDATE SET error=excluded.error, attempts=tmdb_failed.attempts+1, updated_at=excluded.updated_at",
        rusqlite::params![vod_id, msg, now_ms()],
    );
}

pub fn clear_failed(conn: &Connection, vod_id: i64) {
    let _ = conn.execute("DELETE FROM tmdb_failed WHERE vod_id=?1", [vod_id]);
}

pub fn failed_count(conn: &Connection) -> i64 {
    conn.query_row("SELECT COUNT(*) FROM tmdb_failed", [], |r| r.get(0))
        .unwrap_or(0)
}

#[derive(Debug, Clone, Serialize)]
pub struct FailedItem {
    pub vod_id: i64,
    pub name: String,
    pub year: Option<i64>,
    pub error: String,
    pub attempts: i64,
    pub updated_at: i64,
}

pub fn failed_items(conn: &Connection, limit: i64) -> Vec<FailedItem> {
    let limit = limit.clamp(1, 100);
    let mut stmt = match conn.prepare(
        "SELECT f.vod_id, f.error, f.attempts, f.updated_at, i.name, i.year \
         FROM tmdb_failed f LEFT JOIN items i ON i.vod_id=f.vod_id \
         ORDER BY f.updated_at DESC LIMIT ?1",
    ) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let rows = match stmt.query_map([limit], |r| {
        Ok(FailedItem {
            vod_id: r.get(0)?,
            error: r.get(1)?,
            attempts: r.get(2)?,
            updated_at: r.get(3)?,
            name: r.get::<_, Option<String>>(4)?.unwrap_or_default(),
            year: r.get(5)?,
        })
    }) {
        Ok(rows) => rows,
        Err(_) => return Vec::new(),
    };
    rows.filter_map(|r| r.ok())
        .map(|mut it| {
            if it.name.is_empty() {
                it.name = format!("#{}", it.vod_id);
            }
            if it.error.is_empty() {
                it.error = "未匹配".to_string();
            }
            it
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    // Node 原函数生成的向量：SECRET='test-secret'，明文 'hello-tmdb-key'，IV 固定
    const ORACLE_KEY_HEX: &str = "12f616158e975b71b63417c0a7bdf34875c7dda8712516c4d9886cebde0a9d9c";
    const ORACLE_ENC: &str = "ABEiM0RVZneImaq7JLDHvi4a+ogMZSbZCbsf2KRrfbEpXka5RDsn7GFP";

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{:02x}", b)).collect()
    }

    #[test]
    fn scrypt_matches_node_vector() {
        assert_eq!(hex(&crypto_key("test-secret")), ORACLE_KEY_HEX);
    }

    #[test]
    fn decrypt_node_oracle_vector() {
        assert_eq!(
            decrypt_meta_secret(ORACLE_ENC, "test-secret").unwrap(),
            "hello-tmdb-key"
        );
    }

    #[test]
    fn encrypt_decrypt_roundtrip() {
        let enc = encrypt_meta_secret("my-tmdb-api-key-123", "test-secret").unwrap();
        assert_eq!(
            decrypt_meta_secret(&enc, "test-secret").unwrap(),
            "my-tmdb-api-key-123"
        );
        // 换 SECRET 解不开
        assert!(decrypt_meta_secret(&enc, "other-secret").is_err());
        // 太短报损坏
        assert!(decrypt_meta_secret("AAAA", "test-secret").is_err());
        assert!(decrypt_meta_secret("", "test-secret").is_err());
    }

    #[test]
    fn key_of_strips_bearer_and_rejects_empty() {
        assert_eq!(tmdb_key_of(Some("  Bearer eyJabc  ")).unwrap(), "eyJabc");
        assert_eq!(tmdb_key_of(Some("abc123")).unwrap(), "abc123");
        assert!(tmdb_key_of(Some("")).is_err());
        assert!(tmdb_key_of(None).is_err());
    }

    #[test]
    fn stored_key_roundtrip_and_legacy_migration() {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::schema::migrate(&conn).unwrap();
        // 加密存储路径
        let enc = encrypt_meta_secret("k1", "s3cr3t").unwrap();
        crate::db::meta_set(&conn, "tmdb_api_key_enc", &enc).unwrap();
        assert_eq!(load_stored_tmdb_key(&conn, "s3cr3t"), "k1");
        assert_eq!(load_stored_tmdb_key(&conn, "wrong"), "");
        // 旧版明文迁移：读到后加密并删除明文
        let conn2 = Connection::open_in_memory().unwrap();
        crate::db::schema::migrate(&conn2).unwrap();
        crate::db::meta_set(&conn2, "tmdb_api_key", "legacy-key").unwrap();
        assert_eq!(load_stored_tmdb_key(&conn2, "s3cr3t"), "legacy-key");
        assert!(crate::db::meta_get(&conn2, "tmdb_api_key").is_none());
        let enc2 = crate::db::meta_get(&conn2, "tmdb_api_key_enc").unwrap();
        assert_eq!(decrypt_meta_secret(&enc2, "s3cr3t").unwrap(), "legacy-key");
    }

    #[test]
    fn failed_helpers() {
        let conn = Connection::open_in_memory().unwrap();
        crate::db::schema::migrate(&conn).unwrap();
        mark_failed(&conn, 7, "未匹配");
        mark_failed(&conn, 7, "还是没匹配");
        mark_failed(&conn, 8, "超时");
        assert_eq!(failed_count(&conn), 2);
        let items = failed_items(&conn, 20);
        assert_eq!(items.len(), 2);
        let seven = items.iter().find(|i| i.vod_id == 7).unwrap();
        assert_eq!(seven.attempts, 2);
        assert_eq!(seven.error, "还是没匹配");
        assert_eq!(seven.name, "#7");
        clear_failed(&conn, 7);
        assert_eq!(failed_count(&conn), 1);
    }

    /// 本地 mock TMDB：按路径返回固定 JSON，并计数请求。
    async fn mock_server() -> (String, std::sync::Arc<std::sync::atomic::AtomicUsize>) {
        use axum::routing::get;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::sync::Arc;
        let hits = Arc::new(AtomicUsize::new(0));
        let hits2 = hits.clone();
        let app = axum::Router::new().route(
            "/3/{*path}",
            get(move |req: axum::http::Request<axum::body::Body>| {
                let hits2 = hits2.clone();
                async move {
                    hits2.fetch_add(1, Ordering::SeqCst);
                    let uri = req.uri().to_string();
                    let auth = req
                        .headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("")
                        .to_string();
                    let (status, body) = if uri.contains("/tv/1/season/2") {
                        (200, r#"{"air_date":"2024-11-28"}"#.to_string())
                    } else if uri.contains("/tv/1/season/3") {
                        (200, r#"{"air_date":null}"#.to_string())
                    } else if uri.contains("/tv/2/season/5") {
                        (404, r#"{"status_message":"Not Found"}"#.to_string())
                    } else if uri.contains("/tv/3/season/2") {
                        (500, r#"{"status_message":"Server Error"}"#.to_string())
                    } else if uri.contains("/tv/9/season/1") {
                        (429, r#"{"status_message":"Too Many Requests"}"#.to_string())
                    } else if auth == "Bearer eyJtest" {
                        (200, r#"{"ok":true,"auth":"bearer"}"#.to_string())
                    } else if uri.contains("api_key=abc123") {
                        (200, r#"{"ok":true,"auth":"apikey"}"#.to_string())
                    } else {
                        (401, r#"{"status_message":"Unauthorized"}"#.to_string())
                    };
                    (
                        axum::http::StatusCode::from_u16(status).unwrap(),
                        [("content-type", "application/json")],
                        body,
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        (format!("http://127.0.0.1:{}/3", port), hits)
    }

    #[tokio::test]
    async fn get_bearer_vs_apikey_and_429_retry() {
        let (base, hits) = mock_server().await;
        // eyJ 开头走 Bearer
        let c = TmdbClient::new(base.clone(), "eyJtest".to_string()).unwrap();
        let d = c.get("/search/movie", &[("query", "test")]).await.unwrap();
        assert_eq!(d["auth"], "bearer");
        // 普通 key 走 api_key 参数
        let c2 = TmdbClient::new(base.clone(), "abc123".to_string()).unwrap();
        let d2 = c2.get("/search/movie", &[("query", "test")]).await.unwrap();
        assert_eq!(d2["auth"], "apikey");
        // 429：Retry-After 缺失时退避 (attempt+1)*3 秒——这里用 0.1 秒的 mock 测不到，
        // 直接断言 429 后重试 2 次最终报 429（mock 永远返回 429）
        use std::sync::atomic::Ordering;
        let before = hits.load(Ordering::SeqCst);
        let err = c.get("/tv/9/season/1", &[]).await.unwrap_err();
        assert!(matches!(err, TmdbError::Status(429, _)), "{}", err);
        assert_eq!(
            hits.load(Ordering::SeqCst) - before,
            3,
            "429 应重试 2 次，共 3 次请求"
        );
    }

    #[tokio::test]
    async fn season_year_tristate_and_cache() {
        use std::sync::atomic::Ordering;
        let (base, hits) = mock_server().await;
        let c = TmdbClient::new(base, "abc123".to_string()).unwrap();
        assert_eq!(c.season_year(1, 2).await.unwrap(), Some(2024));
        assert_eq!(c.season_year(1, 3).await.unwrap(), Some(0));
        // 404 → None，且缓存后不再请求
        let before = hits.load(Ordering::SeqCst);
        assert_eq!(c.season_year(2, 5).await.unwrap(), None);
        assert_eq!(c.season_year(2, 5).await.unwrap(), None);
        assert_eq!(hits.load(Ordering::SeqCst), before + 1, "第二次应走缓存");
        // 季号 0 不发请求
        let before = hits.load(Ordering::SeqCst);
        assert_eq!(c.season_year(1, 0).await.unwrap(), Some(0));
        assert_eq!(hits.load(Ordering::SeqCst), before, "季号 0 不应请求");
        // 非 404 报错透传
        let err = c.season_year(3, 2).await.unwrap_err();
        assert!(matches!(err, TmdbError::Status(500, _)), "{}", err);
    }
}
