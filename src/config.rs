//! 配置与常量：对标 Node 版 `00-config.js`。
//!
//! 环境变量与 Node 版同名，默认值一致，方便沿用现有部署（`.env` 不用改）。

use std::env;
use std::path::PathBuf;

/// 起播详情缓存有效期（分钟），Node `PLAY_CACHE_MIN`，默认 10。
pub const PLAY_CACHE_MIN_DEFAULT: u64 = 10;
/// 详情缓存有效期（分钟），Node `DETAIL_CACHE_MIN`，默认 60。
pub const DETAIL_CACHE_MIN_DEFAULT: u64 = 60;
/// 同步间隔（分钟），Node `SYNC_INTERVAL_MIN`，默认 30。
pub const SYNC_INTERVAL_MIN_DEFAULT: u64 = 30;
/// 画质屏蔽默认阈值（等效宽度），Node `QUALITY_MIN_WIDTH_DEFAULT`，默认 1920。
pub const QUALITY_MIN_WIDTH_DEFAULT: i64 = 1920;

fn env_u64(name: &str, default: u64) -> u64 {
    env::var(name)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

pub struct Config {
    pub version: String,
    pub port: u16,
    pub host: String,
    pub data_dir: PathBuf,
    pub panel_password: String,
    pub token_secret: String,
    pub server_name: String,
    pub sync_interval_min: u64,
    pub play_cache_min: u64,
    pub detail_cache_min: u64,
    /// 启动时自动建的播放账号（`EMBY_USERNAME` / `EMBY_PASSWORD`，未设不建）。
    pub seed_username: String,
    pub seed_password: String,
}

impl Config {
    /// TMDB key 加密口令：`TOKEN_SECRET`，未设时用 `fakemby:<面板密码>:<服务器名>`。
    pub fn secret(&self) -> String {
        if !self.token_secret.is_empty() {
            self.token_secret.clone()
        } else {
            format!("fakemby:{}:{}", self.panel_password, self.server_name)
        }
    }

    /// 源站 API 地址：`SOURCE_API` / `CZZY_API`，默认 changzhang。
    pub fn source_api(&self) -> String {
        env::var("SOURCE_API")
            .or_else(|_| env::var("CZZY_API"))
            .ok()
            .filter(|s| !s.trim().is_empty())
            .map(|s| s.trim_end_matches('?').to_string())
            .unwrap_or_else(|| crate::source::DEFAULT_API.to_string())
    }
}

impl Config {
    pub fn from_env() -> Self {
        let data_dir = env::var("DATA_DIR").unwrap_or_else(|_| "/opt/fakemby/data".to_string());
        Self {
            version: env!("CARGO_PKG_VERSION").to_string(),
            port: env_u64("PORT", 8096) as u16,
            host: env::var("HOST").unwrap_or_else(|_| "0.0.0.0".to_string()),
            data_dir: PathBuf::from(data_dir),
            panel_password: env::var("PANEL_PASSWORD").unwrap_or_default(),
            token_secret: env::var("TOKEN_SECRET").unwrap_or_default(),
            server_name: env::var("SERVER_NAME").unwrap_or_else(|_| "czzy".to_string()),
            sync_interval_min: env_u64("SYNC_INTERVAL_MIN", SYNC_INTERVAL_MIN_DEFAULT).max(1),
            play_cache_min: env_u64("PLAY_CACHE_MIN", PLAY_CACHE_MIN_DEFAULT),
            detail_cache_min: env_u64("DETAIL_CACHE_MIN", DETAIL_CACHE_MIN_DEFAULT),
            seed_username: env::var("EMBY_USERNAME").unwrap_or_default(),
            seed_password: env::var("EMBY_PASSWORD").unwrap_or_default(),
        }
    }
}
