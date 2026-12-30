//! Emby 用户与播放状态：对标 Node 版 `03-users.js` + `08-emby-items.js`。
//!
//! - 用户：scrypt 密码（与 Node `crypto.scryptSync(pw, salt, 64)` 同参数，
//!   salt 存 hex 串、做 scrypt 时取该串的 UTF-8 字节）；会话 `sess_` + SHA-256
//!   存库，过期 180 天；无数据库时退回 HMAC token。
//! - `UserStore`：内存 `userdata`（`uid|itemId` → JSON），启动时从库里读入，
//!   写操作直写库；收藏/已看/可续看过滤、继续观看、历史都从这里算。
//! - 登录限流：面板 5 次 / Emby 8 次后锁 10 分钟，窗口 15 分钟。

use crate::db::Db;
use crate::source::Vod;
use anyhow::anyhow;
use rand::RngCore;
use scrypt::{scrypt, Params as ScryptParams};
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::sync::{Mutex, RwLock};

pub const TOKEN_TTL_DAYS: i64 = 180;

/// 面板里可改显示名后，SERVER_ID / SECRET 仍用启动时的基准名（见 config）。
/// Node 版：`md5('fakemby:' + BASE_SERVER_NAME)`。
pub fn server_id(base_server_name: &str) -> String {
    use md5::{Digest, Md5};
    let mut h = Md5::new();
    h.update(format!("fakemby:{}", base_server_name));
    hex(&h.finalize())
}

/// 图片标签：`md5(vod_pic)`（Node 版 `imageTags`）。
pub fn md5_hex(s: &str) -> String {
    use md5::{Digest, Md5};
    let mut h = Md5::new();
    h.update(s.as_bytes());
    hex(&h.finalize())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{:02x}", b)).collect()
}

fn hmac_sha256_hex(secret: &str, msg: &str) -> String {
    use hmac::{Hmac, Mac};
    let mut m = Hmac::<Sha256>::new_from_slice(secret.as_bytes()).expect("hmac key");
    m.update(msg.as_bytes());
    hex(&m.finalize().into_bytes())
}

/// scrypt 密码哈希：Node `crypto.scryptSync(password, salt, 64)`，默认 N=16384/r=8/p=1。
/// salt 是 16 字节随机数的 hex 串，哈希时取该串的 UTF-8 字节（与 Node 一致）。
pub fn hash_password(password: &str, salt: &str) -> String {
    let params = ScryptParams::new(14, 8, 1, 64).expect("scrypt params");
    let mut out = [0u8; 64];
    scrypt(password.as_bytes(), salt.as_bytes(), &params, &mut out).expect("scrypt");
    hex(&out)
}

fn timing_equal(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter()
        .zip(b.iter())
        .fold(0u8, |acc, (x, y)| acc | (x ^ y))
        == 0
}

#[derive(Debug, Clone)]
pub struct User {
    pub id: String,
    pub username: String,
    pub salt: String,
    pub pass_hash: String,
    pub created_at: i64,
    pub legacy_revoked: i64,
}

pub fn list_users(db: &Db) -> Vec<User> {
    let conn = db.lock();
    let mut stmt = match conn.prepare(
        "SELECT id, username, salt, pass_hash, created_at, legacy_revoked FROM users ORDER BY created_at",
    ) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let rows = match stmt.query_map([], |r| {
        Ok(User {
            id: r.get(0)?,
            username: r.get(1)?,
            salt: r.get(2)?,
            pass_hash: r.get(3)?,
            created_at: r.get(4)?,
            legacy_revoked: r.get(5)?,
        })
    }) {
        Ok(rows) => rows,
        Err(_) => return Vec::new(),
    };
    rows.filter_map(|r| r.ok()).collect()
}

pub fn find_user(db: &Db, username: &str) -> Option<User> {
    let conn = db.lock();
    conn.query_row(
        "SELECT id, username, salt, pass_hash, created_at, legacy_revoked FROM users WHERE username=?1",
        [username],
        |r| {
            Ok(User {
                id: r.get(0)?,
                username: r.get(1)?,
                salt: r.get(2)?,
                pass_hash: r.get(3)?,
                created_at: r.get(4)?,
                legacy_revoked: r.get(5)?,
            })
        },
    )
    .ok()
}

pub fn create_user(db: &Db, username: &str, password: &str) -> anyhow::Result<User> {
    let username = username.trim();
    if username.is_empty() || username.len() > 64 {
        return Err(anyhow!("用户名不能为空且不超过 64 字"));
    }
    if password.is_empty() {
        return Err(anyhow!("密码不能为空"));
    }
    if find_user(db, username).is_some() {
        return Err(anyhow!("用户名已存在"));
    }
    let mut salt_bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt_bytes);
    let salt = hex(&salt_bytes);
    let mut uuid = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut uuid);
    let user = User {
        id: format!("czzy-user-{}", hex(&uuid[..4])),
        username: username.to_string(),
        salt: salt.clone(),
        pass_hash: hash_password(password, &salt),
        created_at: now_ms(),
        legacy_revoked: 0,
    };
    db.lock().execute(
        "INSERT INTO users(id,username,salt,pass_hash,created_at) VALUES(?1,?2,?3,?4,?5)",
        rusqlite::params![
            user.id,
            user.username,
            user.salt,
            user.pass_hash,
            user.created_at
        ],
    )?;
    Ok(user)
}

pub fn delete_user(db: &Db, id: &str, store: &UserStore) {
    {
        let conn = db.lock();
        let _ = conn.execute("DELETE FROM sessions WHERE user_id=?1", [id]);
        let _ = conn.execute("DELETE FROM users WHERE id=?1", [id]);
        let _ = conn.execute("DELETE FROM userdata WHERE user_id=?1", [id]);
    }
    store.remove_user(id);
}

pub fn reset_user_password(db: &Db, id: &str, password: &str) -> anyhow::Result<()> {
    if password.is_empty() {
        return Err(anyhow!("密码不能为空"));
    }
    let mut salt_bytes = [0u8; 16];
    rand::thread_rng().fill_bytes(&mut salt_bytes);
    let salt = hex(&salt_bytes);
    let pass_hash = hash_password(password, &salt);
    {
        let conn = db.lock();
        conn.execute(
            "UPDATE users SET salt=?1, pass_hash=?2, legacy_revoked=1 WHERE id=?3",
            rusqlite::params![salt, pass_hash, id],
        )?;
        let _ = conn.execute("DELETE FROM sessions WHERE user_id=?1", [id]);
    }
    Ok(())
}

pub fn verify_user(db: &Db, username: &str, password: &str) -> Option<User> {
    let u = find_user(db, username)?;
    let got = hash_password(password, &u.salt);
    let got_b = hex_decode(&got);
    let want_b = hex_decode(&u.pass_hash);
    match (got_b, want_b) {
        (Some(g), Some(w)) if timing_equal(&g, &w) => Some(u),
        _ => None,
    }
}

fn hex_decode(s: &str) -> Option<Vec<u8>> {
    if s.len() % 2 != 0 {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).ok())
        .collect()
}

fn token_for(u: &User, secret: &str) -> String {
    hmac_sha256_hex(secret, &format!("{}:{}:{}", u.id, u.username, u.pass_hash))
}

fn hash_token(t: &str) -> String {
    let mut h = Sha256::new();
    h.update(t.as_bytes());
    hex(&h.finalize())
}

#[derive(Debug, Clone)]
pub struct SessionInfo {
    pub client: String,
    pub device_id: String,
    pub device_name: String,
    pub ip: String,
}

pub fn create_session(db: &Db, u: &User, info: &SessionInfo) -> String {
    let mut raw_bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut raw_bytes);
    let raw = format!("sess_{}", hex(&raw_bytes));
    let now = now_ms();
    let _ = db.lock().execute(
        "INSERT INTO sessions(token_hash,user_id,client,device_id,device_name,ip,created_at,last_seen_at,expires_at) VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9)",
        rusqlite::params![
            hash_token(&raw),
            u.id,
            info.client.chars().take(80).collect::<String>(),
            info.device_id.chars().take(120).collect::<String>(),
            info.device_name.chars().take(120).collect::<String>(),
            info.ip.chars().take(64).collect::<String>(),
            now,
            now,
            now + TOKEN_TTL_DAYS * 86_400_000,
        ],
    );
    raw
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SessionRow {
    pub id: String,
    #[serde(rename = "tokenHash")]
    pub token_hash: String,
    #[serde(rename = "userId")]
    pub user_id: String,
    pub username: String,
    pub client: String,
    #[serde(rename = "deviceId")]
    pub device_id: String,
    #[serde(rename = "deviceName")]
    pub device_name: String,
    pub ip: String,
    #[serde(rename = "createdAt")]
    pub created_at: i64,
    #[serde(rename = "lastSeenAt")]
    pub last_seen_at: i64,
    #[serde(rename = "expiresAt")]
    pub expires_at: i64,
}

pub fn list_sessions(db: &Db, user_id: Option<&str>) -> Vec<SessionRow> {
    let conn = db.lock();
    let sql = if user_id.is_some() {
        "SELECT s.token_hash,s.user_id,u.username,s.client,s.device_id,s.device_name,s.ip,s.created_at,s.last_seen_at,s.expires_at FROM sessions s JOIN users u ON u.id=s.user_id WHERE s.user_id=?1 ORDER BY s.last_seen_at DESC"
    } else {
        "SELECT s.token_hash,s.user_id,u.username,s.client,s.device_id,s.device_name,s.ip,s.created_at,s.last_seen_at,s.expires_at FROM sessions s JOIN users u ON u.id=s.user_id ORDER BY s.last_seen_at DESC"
    };
    let mut stmt = match conn.prepare(sql) {
        Ok(s) => s,
        Err(_) => return Vec::new(),
    };
    let owned_params: Vec<crate::query::SqlParam> = match user_id {
        Some(id) => vec![crate::query::SqlParam::Str(id.to_string())],
        None => vec![],
    };
    let params = crate::query::sql_refs(&owned_params);
    let rows = match stmt.query_map(&params[..], |r| {
        let th: String = r.get(0)?;
        Ok(SessionRow {
            id: th.chars().take(12).collect(),
            token_hash: th,
            user_id: r.get(1)?,
            username: r.get(2)?,
            client: r.get(3).unwrap_or_default(),
            device_id: r.get(4).unwrap_or_default(),
            device_name: r.get(5).unwrap_or_default(),
            ip: r.get(6).unwrap_or_default(),
            created_at: r.get(7)?,
            last_seen_at: r.get(8)?,
            expires_at: r.get(9)?,
        })
    }) {
        Ok(rows) => rows,
        Err(_) => return Vec::new(),
    };
    rows.filter_map(|r| r.ok()).collect()
}

pub fn revoke_session(db: &Db, id_or_hash: &str) -> bool {
    let raw = id_or_hash;
    let conn = db.lock();
    if raw.len() == 64 {
        return conn
            .execute("DELETE FROM sessions WHERE token_hash=?1", [raw])
            .map(|n| n > 0)
            .unwrap_or(false);
    }
    let rows: Vec<String> = match conn
        .prepare("SELECT token_hash FROM sessions WHERE token_hash LIKE ?1")
        .and_then(|mut s| {
            s.query_map([format!("{}%", raw)], |r| r.get(0))?
                .collect::<Result<Vec<_>, _>>()
        }) {
        Ok(v) => v,
        Err(_) => return false,
    };
    if rows.len() != 1 {
        return false;
    }
    conn.execute("DELETE FROM sessions WHERE token_hash=?1", [&rows[0]])
        .map(|n| n > 0)
        .unwrap_or(false)
}

pub fn revoke_user_sessions(db: &Db, id: &str, store: &UserStore) -> i64 {
    let n = {
        let conn = db.lock();
        let n = conn
            .execute("DELETE FROM sessions WHERE user_id=?1", [id])
            .unwrap_or(0) as i64;
        let _ = conn.execute("UPDATE users SET legacy_revoked=1 WHERE id=?1", [id]);
        n
    };
    store.clear_session_touch_for(id);
    n
}

/// token → 用户：`sess_` 查会话表（过期删、5 分钟内只 touch 一次、续期）；
/// 无数据库时退回 HMAC token。
pub fn user_by_token(db: &Db, token: &str, store: &UserStore, secret: &str) -> Option<User> {
    if token.is_empty() {
        return None;
    }
    if token.starts_with("sess_") {
        let th = hash_token(token);
        let row = {
            let conn = db.lock();
            conn.query_row(
                "SELECT s.user_id,s.expires_at,s.last_seen_at,u.id,u.username,u.salt,u.pass_hash,u.created_at,u.legacy_revoked FROM sessions s JOIN users u ON u.id=s.user_id WHERE s.token_hash=?1",
                [&th],
                |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, i64>(1)?,
                        r.get::<_, i64>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, i64>(7)?,
                        r.get::<_, i64>(8)?,
                    ))
                },
            )
            .ok()
        }?;
        let (
            user_id,
            expires_at,
            _last_seen,
            id,
            username,
            salt,
            pass_hash,
            created_at,
            legacy_revoked,
        ) = row;
        let now = now_ms();
        if expires_at <= now {
            let _ = db
                .lock()
                .execute("DELETE FROM sessions WHERE token_hash=?1", [&th]);
            return None;
        }
        let key = format!("{}:{}", user_id, th);
        if store.touch_session(&key, now) {
            let exp = now + TOKEN_TTL_DAYS * 86_400_000;
            let _ = db.lock().execute(
                "UPDATE sessions SET last_seen_at=?1, expires_at=?2 WHERE token_hash=?3",
                rusqlite::params![now, exp, th],
            );
        }
        return Some(User {
            id,
            username,
            salt,
            pass_hash,
            created_at,
            legacy_revoked,
        });
    }
    // 无数据库时没有会话表，用 HMAC token
    for u in list_users(db) {
        if u.legacy_revoked != 0 {
            continue;
        }
        let want = token_for(&u, secret);
        if token.len() == want.len() && timing_equal(token.as_bytes(), want.as_bytes()) {
            return Some(u);
        }
    }
    None
}

/// 登录失败限流：按来源 IP / 账号计数。
#[derive(Debug, Clone, Default)]
struct LoginFailure {
    count: i64,
    first: i64,
    blocked_until: i64,
}

/// 播放状态与登录限流的内存态。
pub struct UserStore {
    /// `uid|itemId` → userdata JSON
    map: RwLock<HashMap<String, Value>>,
    session_touch: Mutex<HashMap<String, i64>>,
    login_failures: Mutex<HashMap<String, LoginFailure>>,
    library_cover_cache: Mutex<HashMap<i32, (Option<String>, Option<String>)>>,
}

impl UserStore {
    pub fn new() -> Self {
        Self {
            map: RwLock::new(HashMap::new()),
            session_touch: Mutex::new(HashMap::new()),
            login_failures: Mutex::new(HashMap::new()),
            library_cover_cache: Mutex::new(HashMap::new()),
        }
    }

    pub fn load(&self, db: &Db) {
        let rows: Vec<(String, String, String)> = {
            let conn = db.lock();
            let mut stmt = match conn.prepare("SELECT user_id, item_id, json FROM userdata") {
                Ok(s) => s,
                Err(_) => return,
            };
            match stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
            {
                Ok(v) => v,
                Err(_) => return,
            }
        };
        let mut map = self.map.write().unwrap();
        for (uid, item_id, json) in rows {
            if let Ok(v) = serde_json::from_str::<Value>(&json) {
                map.insert(format!("{}|{}", uid, item_id), v);
            }
        }
    }

    /// 整个 userdata 的快照（继续观看/历史/下一集遍历用）。
    pub fn map_snapshot(&self) -> HashMap<String, Value> {
        self.map.read().unwrap().clone()
    }

    pub fn get(&self, uid: &str, item_id: &str) -> Value {
        self.map
            .read()
            .unwrap()
            .get(&format!("{}|{}", uid, item_id))
            .cloned()
            .unwrap_or(Value::Object(Default::default()))
    }

    pub fn set(&self, db: &Db, uid: &str, item_id: &str, v: Value) {
        {
            let mut map = self.map.write().unwrap();
            map.insert(format!("{}|{}", uid, item_id), v.clone());
        }
        let _ = db.lock().execute(
            "INSERT INTO userdata(user_id,item_id,json) VALUES(?1,?2,?3) ON CONFLICT(user_id,item_id) DO UPDATE SET json=excluded.json",
            rusqlite::params![uid, item_id, v.to_string()],
        );
    }

    pub fn remove_user(&self, uid: &str) {
        let prefix = format!("{}|", uid);
        let mut map = self.map.write().unwrap();
        map.retain(|k, _| !k.starts_with(&prefix));
    }

    fn touch_session(&self, key: &str, now: i64) -> bool {
        let mut m = self.session_touch.lock().unwrap();
        let last = m.get(key).copied().unwrap_or(0);
        if now - last > 300_000 {
            m.insert(key.to_string(), now);
            true
        } else {
            false
        }
    }

    fn clear_session_touch_for(&self, uid: &str) {
        let prefix = format!("{}:", uid);
        let mut m = self.session_touch.lock().unwrap();
        m.retain(|k, _| !k.starts_with(&prefix));
    }

    /// 限流：距上次失败 15 分钟外清零；被锁时返回剩余秒数。
    pub fn login_limit_retry(&self, key: &str) -> i64 {
        let mut m = self.login_failures.lock().unwrap();
        let now = now_ms();
        let Some(e) = m.get(key) else {
            return 0;
        };
        if e.blocked_until > now {
            return (e.blocked_until - now + 999) / 1000;
        }
        if now - e.first > 15 * 60_000 {
            m.remove(key);
            return 0;
        }
        0
    }

    pub fn record_login_failure(&self, key: &str, max_fails: i64, block_ms: i64) {
        let now = now_ms();
        let mut m = self.login_failures.lock().unwrap();
        let mut e = m.get(key).cloned().unwrap_or_default();
        if e.first == 0 || now - e.first > 15 * 60_000 {
            e = LoginFailure {
                count: 0,
                first: now,
                blocked_until: 0,
            };
        }
        e.count += 1;
        if e.count >= max_fails {
            e.blocked_until = now + block_ms;
        }
        m.insert(key.to_string(), e);
        if m.len() > 2000 {
            m.retain(|_, v| v.blocked_until >= now || now - v.first <= 900_000);
        }
    }

    pub fn clear_login_failures(&self, key: &str) {
        self.login_failures.lock().unwrap().remove(key);
    }

    /// 某用户带指定标记的 vod_id 集合（`IsFavorite` / `Played` / `IsResumable`）。
    /// 集/季的标记折到所属 vod 上（与 Node 版 `userFlagVodIds` 一致）。
    pub fn flag_vod_ids(&self, uid: &str, flag: &str) -> HashSet<i64> {
        let mut out = HashSet::new();
        if uid.is_empty() {
            return out;
        }
        let prefix = format!("{}|", uid);
        let map = self.map.read().unwrap();
        for (key, d) in map.iter() {
            if !key.starts_with(&prefix) || !d.is_object() {
                continue;
            }
            let hit = if flag == "IsResumable" {
                d["PlaybackPositionTicks"].as_i64().unwrap_or(0) > 0
                    && !d["Played"].as_bool().unwrap_or(false)
            } else {
                d[flag].as_bool().unwrap_or(false)
            };
            if !hit {
                continue;
            }
            let id = &key[prefix.len()..];
            if let Some(n) = id
                .strip_prefix("czzy-vod-")
                .and_then(|s| s.parse::<i64>().ok())
            {
                out.insert(n);
                continue;
            }
            if let Some(cap) = id
                .strip_prefix("czzy-ep-")
                .and_then(|s| s.split('-').next())
                .and_then(|s| s.parse::<i64>().ok())
            {
                out.insert(cap);
                continue;
            }
            if let Some(n) = id
                .strip_prefix("czzy-season-")
                .and_then(|s| s.parse::<i64>().ok())
            {
                out.insert(n);
            }
        }
        out
    }

    /// Emby `UserData`：播放位置、次数、收藏、已看、百分比。
    pub fn ud(&self, item_id: &str, uid: &str) -> Value {
        let d = self.get(uid, item_id);
        let runtime = d["RunTimeTicks"].as_i64().unwrap_or(0);
        let pos = d["PlaybackPositionTicks"].as_i64().unwrap_or(0);
        let played = d["Played"].as_bool().unwrap_or(false);
        let mut result = json!({
            "PlaybackPositionTicks": pos,
            "PlayCount": d["PlayCount"].as_i64().unwrap_or(0),
            "IsFavorite": d["IsFavorite"].as_bool().unwrap_or(false),
            "Played": played,
            "LastPlayedDate": d["LastPlayedDate"].as_str().unwrap_or(""),
        });
        if result["LastPlayedDate"].as_str() == Some("") {
            result["LastPlayedDate"] = Value::Null;
        }
        if runtime > 0 && pos > 0 && !played {
            let pct = ((pos as f64 * 1000.0 / runtime as f64).round() / 10.0).min(99.9);
            result["PlayedPercentage"] = json!(pct);
        }
        result
    }

    pub fn stored_runtime(&self, uid: &str, item_id: &str) -> Option<i64> {
        let n = self.get(uid, item_id)["RunTimeTicks"].as_i64().unwrap_or(0);
        if n > 0 {
            Some(n)
        } else {
            None
        }
    }
}

/// 仅在反代后设置 TRUST_PROXY=1；取反代追加的最后一段。
pub fn client_ip(trust_proxy: bool, x_forwarded_for: Option<&str>, remote_addr: &str) -> String {
    if trust_proxy {
        if let Some(fwd) = x_forwarded_for {
            if let Some(last) = fwd.split(',').last().map(|s| s.trim()) {
                if !last.is_empty() {
                    return last.to_string();
                }
            }
        }
    }
    remote_addr
        .strip_prefix("::ffff:")
        .unwrap_or(remote_addr)
        .to_string()
}

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// `rowToVod`：解析 `items.json`，挂上入库时间。
pub fn row_to_vod(json: &str, first_seen_at: i64) -> Vod {
    let mut v: Vod = serde_json::from_str(json).unwrap_or_default();
    v.first_seen_at = first_seen_at;
    v
}

pub fn local_vod(db: &Db, id: i64) -> Option<Vod> {
    let conn = db.lock();
    conn.query_row(
        "SELECT json, first_seen_at FROM items WHERE vod_id=?1",
        [id],
        |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?)),
    )
    .ok()
    .map(|(json, first_seen)| row_to_vod(&json, first_seen))
}

/// Library 封面：取该库最新、且确实有海报的条目。
pub fn library_cover(db: &Db, store: &UserStore, type_id: i32) -> (Option<String>, Option<String>) {
    if let Some(v) = store.library_cover_cache.lock().unwrap().get(&type_id) {
        return v.clone();
    }
    let rows: Vec<String> = {
        let conn = db.lock();
        let mut stmt = match conn
            .prepare("SELECT json FROM items WHERE type_id_1=?1 ORDER BY vod_time DESC LIMIT 60")
        {
            Ok(s) => s,
            Err(_) => return (None, None),
        };
        match stmt
            .query_map([type_id], |r| r.get::<_, String>(0))
            .and_then(|rows| rows.collect::<Result<Vec<_>, _>>())
        {
            Ok(v) => v,
            Err(_) => return (None, None),
        }
    };
    let mut cover = (None, None);
    for json in rows {
        if let Ok(v) = serde_json::from_str::<Value>(&json) {
            if let Some(pic) = v["vod_pic"].as_str().filter(|s| !s.is_empty()) {
                cover = (
                    Some(pic.to_string()),
                    v["vod_pic_slide"].as_str().map(|s| s.to_string()),
                );
                break;
            }
        }
    }
    store
        .library_cover_cache
        .lock()
        .unwrap()
        .insert(type_id, cover.clone());
    cover
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::schema::migrate;

    #[test]
    fn hash_password_matches_node_params() {
        // 与 Node 版同参数（N=16384/r=8/p=1/keylen=64）；同一 salt 下两次一致，
        // 且 salt 取 hex 串的 UTF-8 字节（不是解码后的字节）。
        let h1 = hash_password("secret123", "0123456789abcdef0123456789abcdef");
        let h2 = hash_password("secret123", "0123456789abcdef0123456789abcdef");
        assert_eq!(h1, h2);
        assert_eq!(h1.len(), 128);
        assert_ne!(
            h1,
            hash_password("secret124", "0123456789abcdef0123456789abcdef")
        );
        assert_ne!(
            h1,
            hash_password("secret123", "fedcba9876543210fedcba9876543210")
        );
    }

    #[test]
    fn users_crud_and_verify() {
        let db = Db::open_memory();
        let u = create_user(&db, "anchen", "pw123456").unwrap();
        assert!(u.id.starts_with("czzy-user-"));
        assert!(create_user(&db, "anchen", "other").is_err());
        assert!(verify_user(&db, "anchen", "pw123456").is_some());
        assert!(verify_user(&db, "anchen", "wrong").is_none());
        assert_eq!(list_users(&db).len(), 1);
        reset_user_password(&db, &u.id, "newpass").unwrap();
        assert!(verify_user(&db, "anchen", "pw123456").is_none());
        assert!(verify_user(&db, "anchen", "newpass").is_some());
    }

    #[test]
    fn userdata_flags_and_ud() {
        let db = Db::open_memory();
        let store = UserStore::new();
        store.set(&db, "u1", "czzy-vod-10", json!({"IsFavorite": true}));
        store.set(&db, "u1", "czzy-ep-20-3", json!({"Played": true}));
        store.set(
            &db,
            "u1",
            "czzy-vod-30",
            json!({"PlaybackPositionTicks": 1000, "RunTimeTicks": 5000}),
        );
        assert_eq!(store.flag_vod_ids("u1", "IsFavorite"), HashSet::from([10]));
        assert_eq!(store.flag_vod_ids("u1", "Played"), HashSet::from([20]));
        assert_eq!(store.flag_vod_ids("u1", "IsResumable"), HashSet::from([30]));
        let ud = store.ud("czzy-vod-30", "u1");
        assert_eq!(ud["PlayedPercentage"].as_f64().unwrap(), 20.0);
        // 重载后仍在
        let store2 = UserStore::new();
        store2.load(&db);
        assert_eq!(store2.flag_vod_ids("u1", "IsFavorite"), HashSet::from([10]));
    }

    #[test]
    fn login_limit_blocks_after_max() {
        let store = UserStore::new();
        for _ in 0..4 {
            store.record_login_failure("k", 5, 600_000);
        }
        assert_eq!(store.login_limit_retry("k"), 0);
        store.record_login_failure("k", 5, 600_000);
        assert!(store.login_limit_retry("k") > 0);
        store.clear_login_failures("k");
        assert_eq!(store.login_limit_retry("k"), 0);
    }

    #[test]
    fn local_vod_and_row_to_vod() {
        let db = Db::open_memory();
        let _ = migrate;
        db.lock()
            .execute(
                "INSERT INTO items(vod_id,type_id,type_id_1,name,sub,year,vod_time,vod_time_add,first_seen_at,json,score,play_hash) VALUES(1,2,2,'超级飞侠','','', '2026-01-01',1700000000,1700000000000,'{\"vod_id\":1,\"vod_name\":\"超级飞侠\",\"type_id_1\":2}',NULL,'')",
                [],
            )
            .unwrap();
        let v = local_vod(&db, 1).unwrap();
        assert_eq!(v.vod_name.as_deref(), Some("超级飞侠"));
        assert_eq!(v.first_seen_at, 1_700_000_000_000);
    }
}
