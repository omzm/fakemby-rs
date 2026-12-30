//! 路由与 HTTP 服务：对标 Node 版 `10-http.js` 与 `14-router.js`。
//!
//! - `safe_image_fetch`：SSRF 防护的图片抓取（只许 http/https、无认证信息、
//!   端口只许 80/443、禁内网域名与 IP、DNS 解析结果含内网地址就拒绝、
//!   最多 3 次重定向、只认 200 与 `image/*`、大小上限）。
//! - 路由：面板（`/`、`/panel*`、`/web*`）与 Emby API；路径归一化
//!   （去末尾斜杠、`/emby/` 前缀去掉）；日志行里 `api_key` 打码。
//! - 鉴权：Emby token（`X-Emby-Authorization` / `api_key` /
//!   `X-Emby-Token` / `X-MediaBrowser-Token`）或面板 cookie。

use crate::emby;
use crate::state::AppState;
use crate::users;
use axum::{
    body::Body,
    extract::{Path, Query, State},
    http::{header, HeaderMap, Method, StatusCode},
    response::{IntoResponse, Response},
    routing::{any, get, post},
    Json,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;

fn err_json(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "ErrorMessage": msg }))).into_response()
}

fn json_ok(v: Value) -> Response {
    Json(v).into_response()
}

/// 内网/保留地址（与 Node 版 `isPrivateIp` 同口径；非法 IP 视为私有）。
pub fn is_private_ip(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            o[0] == 0
                || o[0] == 10
                || o[0] == 127
                || (o[0] == 169 && o[1] == 254)
                || (o[0] == 172 && (16..=31).contains(&o[1]))
                || (o[0] == 192 && o[1] == 168)
                || (o[0] == 100 && (64..=127).contains(&o[1]))
                || (o[0] == 198 && (o[1] == 18 || o[1] == 19))
                || o[0] >= 224
        }
        IpAddr::V6(v6) => {
            if v6.is_unspecified() || v6.is_loopback() {
                return true;
            }
            if let Some(v4) = v6.to_ipv4_mapped() {
                return is_private_ip(&IpAddr::V4(v4));
            }
            let seg = v6.segments();
            (seg[0] & 0xfe00) == 0xfc00
                || (seg[0] & 0xffc0) == 0xfe80
                || (seg[0] & 0xff00) == 0xff00
        }
    }
}

fn url_looks_public(url: &str) -> bool {
    let Ok(u) = reqwest::Url::parse(url) else {
        return false;
    };
    if u.scheme() != "http" && u.scheme() != "https" {
        return false;
    }
    if !u.username().is_empty() || u.password().is_some() {
        return false;
    }
    if let Some(port) = u.port() {
        if port != 80 && port != 443 {
            return false;
        }
    }
    let host = u.host_str().unwrap_or("");
    let h = host.to_lowercase();
    if h == "localhost"
        || h.ends_with(".localhost")
        || h.ends_with(".local")
        || h.ends_with(".internal")
    {
        return false;
    }
    if let Ok(ip) = h.parse::<IpAddr>() {
        if is_private_ip(&ip) {
            return false;
        }
    }
    true
}

/// SSRF 防护的图片抓取：DNS 4 秒超时、解析结果含内网地址就拒绝、最多 3 次
/// 重定向、非 200 或非 `image/*` 拒绝、超过上限拒绝。
pub async fn safe_image_fetch(client: &reqwest::Client, url: &str) -> Option<(Vec<u8>, String)> {
    if !url_looks_public(url) {
        return None;
    }
    let max_bytes = {
        let v = std::env::var("IMAGE_MAX_BYTES")
            .ok()
            .and_then(|s| s.parse::<usize>().ok())
            .unwrap_or(10 * 1024 * 1024);
        v.clamp(1024 * 1024, 30 * 1024 * 1024)
    };
    // DNS 预检
    let host = reqwest::Url::parse(url).ok()?.host_str()?.to_string();
    let port = reqwest::Url::parse(url).ok()?.port_or_known_default()?;
    let lookup = tokio::time::timeout(
        std::time::Duration::from_secs(4),
        tokio::net::lookup_host((host.as_str(), port)),
    )
    .await
    .ok()?
    .ok()?;
    for addr in lookup {
        if is_private_ip(&addr.ip()) {
            return None;
        }
    }
    let mut current = url.to_string();
    for _ in 0..=3 {
        let res = client
            .get(&current)
            .header("User-Agent", crate::source::UA)
            .timeout(std::time::Duration::from_millis(
                std::env::var("IMAGE_TIMEOUT_MS")
                    .ok()
                    .and_then(|s| s.parse().ok())
                    .unwrap_or(15000)
                    .max(2000),
            ))
            .send()
            .await
            .ok()?;
        if res.status().is_redirection() {
            if let Some(loc) = res.headers().get(header::LOCATION) {
                if let Ok(loc) = loc.to_str() {
                    let next = reqwest::Url::parse(&current)
                        .ok()?
                        .join(loc)
                        .ok()?
                        .to_string();
                    if !url_looks_public(&next) {
                        return None;
                    }
                    current = next;
                    continue;
                }
            }
            return None;
        }
        if !res.status().is_success() {
            return None;
        }
        let content_type = res
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_string();
        if !content_type.starts_with("image/") {
            return None;
        }
        let bytes = res.bytes().await.ok()?;
        if bytes.len() > max_bytes {
            return None;
        }
        return Some((bytes.to_vec(), content_type));
    }
    None
}

// ---------------- 鉴权 ----------------

fn emby_token_from(headers: &HeaderMap, query: &HashMap<String, String>) -> Option<String> {
    if let Some(auth) = headers
        .get("x-emby-authorization")
        .and_then(|v| v.to_str().ok())
    {
        for part in auth.split(',') {
            let part = part.trim();
            if let Some(v) = part.strip_prefix("Token=\"") {
                return Some(v.trim_end_matches('"').to_string());
            }
        }
    }
    if let Some(k) = query.get("api_key") {
        return Some(k.clone());
    }
    if let Some(t) = headers
        .get("x-emby-token")
        .or_else(|| headers.get("x-mediabrowser-token"))
        .and_then(|v| v.to_str().ok())
    {
        return Some(t.to_string());
    }
    None
}

/// 返回（uid，是否面板登录）。Emby token 优先，面板 cookie 其次。
async fn authed_uid(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> Option<(String, bool)> {
    if let Some(token) = emby_token_from(headers, query) {
        if let Some(u) = users::user_by_token(&state.db, &token, &state.users, &state.secret()) {
            return Some((u.id, false));
        }
    }
    let cookie = crate::panel::panel_cookie(headers);
    if state.panel_authed(cookie.as_deref()) {
        return Some(("panel".to_string(), true));
    }
    None
}

fn user_obj(state: &AppState, u: &users::User) -> Value {
    let configuration = json!({
        "PlayDefaultAudioTrack": true, "DisplayMissingEpisodes": false,
        "GroupedFolders": [], "SubtitleMode": "Default", "DisplayCollections": false,
        "EnableLocalPassword": false, "OrderedViews": [], "LatestItemsExcludes": [],
        "MyMediaExcludes": [], "HidePlayedInLatest": true, "RememberAudioSelections": true,
        "RememberSubtitleSelections": true, "RememberEncoding": false,
        "EnableNextEpisodeAutoPlay": true, "ResumeRewindSeconds": 0,
        "SubtitleLanguagePreference": "", "AudioLanguagePreference": "",
        "GroupedViews": [], "PlainVideoItems": false,
    });
    let policy = json!({
        "IsAdministrator": false, "IsHidden": false, "IsDisabled": false,
        "BlockedTags": [], "AllowedTags": [], "EnableUserPreferenceAccess": true,
        "AccessSchedules": [], "BlockUnratedItems": [], "EnableRemoteControlOfOtherUsers": false,
        "EnableSharedDeviceControl": false, "EnableRemoteAccess": true,
        "EnableLiveTvManagement": false, "EnableLiveTvAccess": true,
        "EnableMediaPlayback": true, "EnableAudioPlaybackTranscoding": true,
        "EnableVideoPlaybackTranscoding": true, "EnablePlaybackRemuxing": true,
        "EnableForcedSubtitles": true, "EnableContentDownloading": false,
        "EnableSyncTranscoding": false, "EnableMediaConversion": false,
        "EnableAllDevices": true, "EnabledDevices": [], "EnabledChannels": [],
        "EnableAllFolders": true, "EnabledFolders": [], "InvalidLoginAttemptCount": 0,
        "LoginAttemptsBeforeLockout": -1, "MaxParentalRating": null,
        "EnablePublicSharing": false, "BlockedMediaFolders": [], "BlockedChannels": [],
        "RemoteClientBitrateLimit": 0,
        "AuthenticationProviderId": "Emby.Server.Implementations.Users.DefaultAuthenticationProvider",
        "PasswordResetProviderId": "Emby.Server.Implementations.Users.DefaultPasswordResetProvider",
        "SyncPlayAccess": "CreateAndJoinGroups",
    });
    json!({
        "Name": u.username, "ServerId": state.server_id(), "Id": u.id,
        "HasPassword": true, "HasConfiguredPassword": true,
        "HasConfiguredEasyPassword": false, "EnableAutoLogin": false,
        "LastLoginDate": null, "LastActivityDate": null,
        "Configuration": configuration,
        "Policy": policy,
        "PrimaryImageTag": null,
    })
}

async fn system_info(state: &AppState) -> Value {
    json!({
        "LocalAddress": "", "ServerName": *state.server_name.read().await,
        "Version": "4.8.11.0", "ProductName": "Emby Server",
        "OperatingSystem": "Linux", "Id": state.server_id(),
        "FakembyVersion": state.cfg.version,
    })
}

fn parse_auth_header(auth: &str) -> (String, String, String) {
    let pick = |re: &str| -> String {
        let Ok(r) = regex::Regex::new(re) else {
            return String::new();
        };
        r.captures(auth)
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
            .unwrap_or_default()
    };
    (
        pick(r#"Client="([^"]*)""#),
        pick(r#"Device="([^"]*)""#),
        pick(r#"DeviceId="([^"]*)""#),
    )
}

// ---------------- 路由 ----------------

pub fn router(state: Arc<AppState>) -> axum::Router {
    build_router(state)
}

fn build_router(state: Arc<AppState>) -> axum::Router {
    let public_panel = axum::Router::new()
        .route("/panel/api/login", post(crate::panel::login))
        .route("/panel/api/logout", post(crate::panel::logout));
    let authed_panel = axum::Router::new()
        .route("/panel/api/status", get(crate::panel::status))
        .route("/panel/api/today", get(crate::panel::today))
        .route(
            "/panel/api/matched/search",
            get(crate::panel::matched_search),
        )
        .route("/panel/api/poster/{vod_id}", get(crate::panel::poster))
        .route("/panel/api/item/{vod_id}", get(crate::panel::item_detail))
        .route("/panel/api/logs", get(crate::panel::logs))
        .route("/panel/api/version", get(crate::panel::version))
        .route("/panel/api/update", post(crate::panel::update))
        .route("/panel/api/sessions", get(crate::panel::sessions))
        .route(
            "/panel/api/sessions/{id}",
            axum::routing::delete(crate::panel::delete_session),
        )
        .route(
            "/panel/api/users/{id}/sessions",
            axum::routing::delete(crate::panel::delete_user_sessions),
        )
        .route("/panel/api/users", post(crate::panel::create_user))
        .route(
            "/panel/api/users/{id}",
            axum::routing::delete(crate::panel::delete_user),
        )
        .route(
            "/panel/api/users/{id}/password",
            post(crate::panel::reset_user_password),
        )
        .route(
            "/panel/api/server-name",
            post(crate::panel::save_server_name),
        )
        .route("/panel/api/sync", post(crate::panel::trigger_sync))
        .route("/panel/api/tmdb/config", post(crate::panel::tmdb_config))
        .route(
            "/panel/api/tmdb/full/start",
            post(crate::panel::tmdb_full_start),
        )
        .route(
            "/panel/api/tmdb/full/stop",
            post(crate::panel::tmdb_full_stop),
        )
        .route(
            "/panel/api/tmdb/failed/retry",
            post(crate::panel::tmdb_failed_retry),
        )
        .route(
            "/panel/api/tmdb/failed/stop",
            post(crate::panel::tmdb_failed_stop),
        )
        .route("/panel/api/tmdb/search", get(crate::panel::tmdb_search))
        .route("/panel/api/tmdb/match", post(crate::panel::tmdb_match))
        .route(
            "/panel/api/quality/start",
            post(crate::panel::quality_start),
        )
        .route("/panel/api/quality/stop", post(crate::panel::quality_stop))
        .route(
            "/panel/api/quality/min-width",
            post(crate::panel::quality_min_width),
        )
        .route(
            "/panel/api/quality/config",
            post(crate::panel::quality_config),
        )
        .route(
            "/panel/api/quality/unblock",
            post(crate::panel::quality_unblock_handler),
        )
        .layer(axum::middleware::from_fn_with_state(
            state.clone(),
            crate::panel::panel_auth,
        ));

    axum::Router::new()
        .merge(public_panel)
        .merge(authed_panel)
        .route("/", get(panel_page))
        .route("/panel", get(panel_page))
        .route("/panel/{*path}", get(panel_page))
        .route("/web", get(panel_page))
        .route("/web/{*path}", get(panel_page))
        .route("/System/Ping", get(|| async { "Emby Server" }))
        .route("/System/Info/Public", get(public_info))
        .route("/Users/Public", get(public_users))
        .route("/Users/AuthenticateByName", post(authenticate_by_name))
        .route("/System/Info", get(sys_info))
        .route("/System/Configuration", get(empty_config))
        .route("/Branding/Configuration", get(empty_config))
        .route("/Users", get(list_users))
        .route("/Users/{id}", get(get_user))
        .route("/Users/{id}/Views", get(views))
        .route("/Users/{id}/Items/Latest", get(latest))
        .route("/Users/{id}/Items/Resume", get(resume))
        .route("/Shows/NextUp", get(next_up))
        .route("/Users/{id}/Suggestions", get(empty_result))
        .route("/Users/{id}/Items", any(items))
        .route("/Items", any(items))
        .route("/Users/{user_id}/Items/{id}", any(item_detail))
        .route("/Items/{id}", any(item_detail))
        .route("/Shows/{id}/Seasons", get(seasons))
        .route("/Shows/{id}/Episodes", get(episodes))
        .route("/Studios", get(empty_result))
        .route("/Users/{id}/Studios", get(empty_result))
        .route("/Genres", get(genres))
        .route("/Users/{id}/Genres", get(genres))
        .route("/Search/Hints", get(search_hints))
        .route("/Items/{id}/Similar", get(empty_result))
        .route(
            "/Items/{id}/Images",
            get(
                |s: State<Arc<AppState>>,
                 h: HeaderMap,
                 q: Query<HashMap<String, String>>,
                 p: Path<String>| item_image_kind(s, h, q, p, None),
            ),
        )
        .route(
            "/Items/{id}/Images/{kind}",
            get(
                |s: State<Arc<AppState>>,
                 h: HeaderMap,
                 q: Query<HashMap<String, String>>,
                 Path((id, kind)): Path<(String, String)>| {
                    item_image_kind(s, h, q, Path(id), Some(kind))
                },
            ),
        )
        .route(
            "/Items/{id}/Images/{kind}/{n}",
            get(
                |s: State<Arc<AppState>>,
                 h: HeaderMap,
                 q: Query<HashMap<String, String>>,
                 Path((id, kind, _n)): Path<(String, String, String)>| {
                    item_image_kind(s, h, q, Path(id), Some(kind))
                },
            ),
        )
        .route("/Items/{id}/PlaybackInfo", any(playback_info))
        .route("/Videos/{id}/stream", get(video_stream))
        .route("/Videos/{id}/master.m3u8", get(video_stream))
        .route("/Videos/{id}/original.m3u8", get(video_stream))
        .route("/Sessions/Playing", any(playing))
        .route("/Sessions/Playing/Progress", any(playing))
        .route("/Sessions/Playing/Stopped", any(playing))
        .route(
            "/Users/{user_id}/FavoriteItems/{item}",
            any(favorite_or_played),
        )
        .route(
            "/Users/{user_id}/PlayedItems/{item}",
            any(favorite_or_played),
        )
        .route("/Users/{user_id}/Items/{item}/UserData", any(user_data))
        .route(
            "/Sessions",
            get(|_: State<Arc<AppState>>| async { Json(json!([])) }),
        )
        .route("/Devices", get(empty_result_obj))
        .route("/Devices/Options", get(empty_result_obj))
        .route("/Library/VirtualFolders", get(virtual_folders))
        .route("/Library/MediaFolders", get(media_folders))
        .route("/LiveTv/Channels", get(empty_result))
        .route("/LiveTv/Programs", get(empty_result))
        .route("/Sync/Status", get(sync_status))
        .route("/Sync/Run", post(sync_run))
        .fallback(fallback_404)
        .with_state(state)
}

async fn panel_page(State(state): State<Arc<AppState>>) -> Response {
    (
        [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
        state.panel_html.clone(),
    )
        .into_response()
}

async fn public_info(State(state): State<Arc<AppState>>) -> Response {
    json_ok(system_info(&state).await)
}

async fn public_users(State(state): State<Arc<AppState>>) -> Response {
    let allow = std::env::var("ALLOW_PUBLIC_USERS").unwrap_or_default() == "1";
    if !allow {
        return json_ok(json!([]));
    }
    let list: Vec<Value> = users::list_users(&state.db)
        .iter()
        .map(|u| {
            json!({ "Name": u.username, "Id": u.id, "HasPassword": true, "HasConfiguredPassword": true })
        })
        .collect();
    json_ok(json!(list))
}

async fn authenticate_by_name(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Json(body): Json<Value>,
) -> Response {
    let username = body["Username"].as_str().unwrap_or("").to_string();
    let password = body["Pw"]
        .as_str()
        .or_else(|| body["Password"].as_str())
        .unwrap_or("")
        .to_string();
    let ip = crate::users::client_ip(
        std::env::var("TRUST_PROXY").unwrap_or_default() == "1",
        headers.get("x-forwarded-for").and_then(|v| v.to_str().ok()),
        "",
    );
    let limit_key = format!("emby:{}:{}", ip, username.to_lowercase());
    let retry = state.users.login_limit_retry(&limit_key);
    if retry > 0 {
        let mut res = err_json(
            StatusCode::TOO_MANY_REQUESTS,
            "Too many failed login attempts",
        );
        res.headers_mut()
            .insert(header::RETRY_AFTER, retry.to_string().parse().unwrap());
        return res;
    }
    let Some(user) = users::verify_user(&state.db, &username, &password) else {
        state.users.record_login_failure(&limit_key, 8, 10 * 60_000);
        return err_json(StatusCode::UNAUTHORIZED, "Invalid user or password");
    };
    state.users.clear_login_failures(&limit_key);
    let auth = headers
        .get("x-emby-authorization")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_string();
    let (client, device_name, device_id) = parse_auth_header(&auth);
    let client = if client.is_empty() {
        body["Client"].as_str().unwrap_or("Emby").to_string()
    } else {
        client
    };
    let device_name = if device_name.is_empty() {
        body["DeviceName"]
            .as_str()
            .or_else(|| body["Device"].as_str())
            .unwrap_or("Emby Client")
            .to_string()
    } else {
        device_name
    };
    let device_id = if device_id.is_empty() {
        body["DeviceId"].as_str().unwrap_or("").to_string()
    } else {
        device_id
    };
    let token = users::create_session(
        &state.db,
        &user,
        &users::SessionInfo {
            client: client.clone(),
            device_id: device_id.clone(),
            device_name: device_name.clone(),
            ip: ip.clone(),
        },
    );
    let mut uuid = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut uuid);
    let session_id = uuid
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect::<String>();
    json_ok(json!({
        "User": user_obj(&state, &user),
        "SessionInfo": {
            "Id": session_id, "UserId": user.id, "UserName": user.username,
            "Client": client, "DeviceName": device_name, "DeviceId": device_id,
            "ApplicationVersion": "1.0.0", "IsActive": true,
            "SupportsMediaControl": true, "SupportsRemoteControl": true,
            "NowPlayingItem": null,
            "PlayState": { "CanSeek": true, "IsPaused": false, "IsMuted": false, "RepeatMode": "RepeatNone", "PositionTicks": 0 },
            "AdditionalUsers": [], "ServerId": state.server_id(),
        },
        "AccessToken": token, "ServerId": state.server_id(),
    }))
}

async fn require_auth(
    state: &Arc<AppState>,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> Result<(String, bool), Response> {
    match authed_uid(state, headers, query).await {
        Some((uid, is_panel)) => Ok((uid, is_panel)),
        None => Err(err_json(StatusCode::UNAUTHORIZED, "Unauthorized")),
    }
}

async fn sys_info(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = require_auth(&state, &headers, &q).await {
        return e;
    }
    json_ok(system_info(&state).await)
}

async fn empty_config(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = require_auth(&state, &headers, &q).await {
        return e;
    }
    json_ok(json!({ "LoginDisclaimer": "", "CustomCss": "" }))
}

async fn list_users(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Ok((uid, is_panel)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let out: Vec<Value> = if is_panel {
        users::list_users(&state.db)
            .iter()
            .map(|u| user_obj(&state, u))
            .collect()
    } else {
        match users::list_users(&state.db)
            .into_iter()
            .find(|u| u.id == uid)
        {
            Some(u) => vec![user_obj(&state, &u)],
            None => vec![],
        }
    };
    json_ok(json!(out))
}

async fn get_user(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Ok((uid, _)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let u = users::list_users(&state.db)
        .into_iter()
        .find(|u| u.id == uid)
        .or_else(|| users::list_users(&state.db).into_iter().next());
    match u {
        Some(u) => json_ok(user_obj(&state, &u)),
        None => err_json(StatusCode::NOT_FOUND, "not found"),
    }
}

async fn views(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Ok((uid, _)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let server_id = state.server_id();
    let items: Vec<Value> = state
        .source_cfg
        .libraries
        .iter()
        .map(|l| {
            emby::library_item(
                &state.db,
                &state.users,
                &server_id,
                l.type_id,
                &l.name,
                match l.collection {
                    crate::source::Collection::Movies => "movies",
                    crate::source::Collection::Tvshows => "tvshows",
                },
                &uid,
            )
        })
        .collect();
    let total = items.len() as i64;
    json_ok(emby::query_result(items, total, 0))
}

async fn latest(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Ok((uid, _)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let parent_id = q.get("ParentId").cloned().unwrap_or_default();
    let limit = q
        .get("Limit")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(16)
        .clamp(1, 100);
    let lib_type = parent_id
        .strip_prefix("czzy-lib-")
        .and_then(|s| s.parse::<i32>().ok());
    let server_id = state.server_id();
    if crate::query::local_ready_for(&state.db, &state.source_cfg, lib_type, None) {
        let list = crate::query::latest_local(&state.db, lib_type, limit);
        let items = emby::merged_vod_items(
            &state.db,
            &state.users,
            &state.source_cfg,
            &server_id,
            list,
            &uid,
            true,
        );
        // 与 Node 版一致：Latest 直接返回裸数组，不是 query_result 字典。
        return json_ok(Value::Array(items));
    }
    let mut fields: Vec<(String, String)> = vec![("ac".to_string(), "videolist".to_string())];
    if let Some(t) = lib_type {
        fields.push(("t".to_string(), t.to_string()));
    }
    let list = crate::playback::window_of(&state.db, &state.source, fields, 0)
        .await
        .unwrap_or_default();
    let items: Vec<Value> = list
        .iter()
        .take(limit as usize)
        .map(|v| {
            emby::vod_item(
                &state.db,
                &state.users,
                &state.source_cfg,
                &server_id,
                v,
                &uid,
            )
        })
        .collect();
    // 与 Node 版一致：Latest 直接返回裸数组，不是 query_result 字典。
    json_ok(Value::Array(items))
}

async fn resume(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Ok((uid, _)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let start = q
        .get("StartIndex")
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let limit = q
        .get("Limit")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(20)
        .clamp(1, 100);
    let server_id = state.server_id();
    let mut matcher = state.matcher.lock().await;
    let (items, total) = emby::resume_entries(
        &state.db,
        &state.source,
        &state.source_cfg,
        &state.users,
        &mut matcher,
        &state.probe_state,
        &server_id,
        &uid,
        start,
        limit,
    )
    .await;
    json_ok(emby::query_result(items, total, start))
}

async fn next_up(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Ok((uid, _)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let limit = q
        .get("Limit")
        .and_then(|s| s.parse::<i64>().ok())
        .unwrap_or(20)
        .clamp(1, 50);
    let server_id = state.server_id();
    let mut matcher = state.matcher.lock().await;
    let items = emby::next_up_items(
        &state.db,
        &state.source,
        &state.source_cfg,
        &state.users,
        &mut matcher,
        &state.probe_state,
        &server_id,
        &uid,
        limit,
    )
    .await;
    let total = items.len() as i64;
    json_ok(emby::query_result(items, total, 0))
}

async fn empty_result(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = require_auth(&state, &headers, &q).await {
        return e;
    }
    json_ok(emby::query_result(vec![], 0, 0))
}

async fn empty_result_obj(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = require_auth(&state, &headers, &q).await {
        return e;
    }
    json_ok(json!({ "Items": [], "TotalRecordCount": 0 }))
}

async fn items(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Ok((uid, _)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let parent_id = q.get("ParentId").cloned();
    let lib_type = parent_id
        .as_deref()
        .and_then(|p| p.strip_prefix("czzy-lib-"))
        .and_then(|s| s.parse::<i32>().ok());
    let genre_type = q
        .get("GenreIds")
        .and_then(|g| g.split(',').next())
        .and_then(|g| g.strip_prefix("czzy-genre-"))
        .and_then(|s| s.parse::<i32>().ok());
    let iq = emby::ItemsQuery {
        parent_id,
        search: q.get("SearchTerm").cloned().filter(|s| !s.is_empty()),
        lib_type,
        genre_type,
        year: q
            .get("Years")
            .and_then(|y| y.split(',').next().map(|s| s.to_string())),
        types: split_csv(q.get("IncludeItemTypes")),
        filters: split_csv(q.get("Filters")),
        sort_by: q.get("SortBy").cloned().unwrap_or_default(),
        sort_order: q.get("SortOrder").cloned().unwrap_or_default(),
        start: q
            .get("StartIndex")
            .and_then(|s| s.parse().ok())
            .unwrap_or(0),
        limit: q.get("Limit").and_then(|s| s.parse().ok()).unwrap_or(100),
        recursive: q.get("Recursive").map(|s| s != "false").unwrap_or(true),
        provider_ids: split_csv(q.get("AnyProviderIdEquals")),
        include_types: split_csv(q.get("IncludeItemTypes")),
        ids: split_csv(q.get("Ids")),
    };
    let server_id = state.server_id();
    let mut matcher = state.matcher.lock().await;
    let result = emby::handle_items(
        &state.db,
        &state.source,
        &state.source_cfg,
        &state.users,
        &mut matcher,
        &state.probe_state,
        &server_id,
        state.cfg.detail_cache_min,
        &iq,
        &uid,
    )
    .await;
    json_ok(result)
}

fn split_csv(v: Option<&String>) -> Vec<String> {
    v.map(|s| {
        s.split(',')
            .map(|x| x.trim().to_string())
            .filter(|x| !x.is_empty())
            .collect()
    })
    .unwrap_or_default()
}

async fn item_detail(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Path(params): Path<HashMap<String, String>>,
) -> Response {
    // 本 handler 同时挂在 `/Users/{user_id}/Items/{id}`（两个参数）与
    // `/Items/{id}`（一个参数）上，`Path<String>` 在两参路由会直接 500，
    // 故用 HashMap 取 id。
    let id = params.get("id").cloned().unwrap_or_default();
    let Ok((uid, _)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let server_id = state.server_id();
    let mut matcher = state.matcher.lock().await;
    let item = emby::item_by_id(
        &state.db,
        &state.source,
        &state.source_cfg,
        &state.users,
        &mut matcher,
        &state.probe_state,
        &server_id,
        &id,
        &uid,
        state.cfg.detail_cache_min,
    )
    .await;
    let Some(item) = item else {
        return err_json(StatusCode::NOT_FOUND, "not found");
    };
    // 进详情页即预热探测，不等待
    if let Some(sources) = item["MediaSources"].as_array() {
        let vid: i64 = id
            .split('-')
            .nth(2)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        for s in sources {
            if let Some(path) = s["Path"].as_str() {
                let url = path.to_string();
                let ps = state.probe_state.clone();
                let db = state.db.clone();
                let http = state.http.clone();
                tokio::spawn(async move {
                    let _ = crate::quality::probe::probe_hls(&ps, &db, &http, &url, vid).await;
                });
            }
        }
    }
    json_ok(item)
}

async fn seasons(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Path(id): Path<String>,
) -> Response {
    let Ok((uid, _)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let Some(vod_id) = id
        .strip_prefix("czzy-vod-")
        .and_then(|s| s.parse::<i64>().ok())
    else {
        return json_ok(emby::query_result(vec![], 0, 0));
    };
    let Some(base) = users::local_vod(&state.db, vod_id) else {
        return json_ok(emby::query_result(vec![], 0, 0));
    };
    let server_id = state.server_id();
    let siblings = emby::sibling_season_vods(&state.db, &state.source_cfg, &base);
    let (series_id, series_name, _) =
        emby::series_info_for_vod(&state.db, &state.source_cfg, &base);
    let items: Vec<Value> = siblings
        .iter()
        .map(|v| {
            emby::season_item(
                &state.db,
                &state.users,
                &state.source_cfg,
                &server_id,
                &series_id,
                &series_name,
                v,
                emby::vod_season(&state.db, v),
                &uid,
            )
        })
        .collect();
    let total = items.len() as i64;
    json_ok(emby::query_result(items, total, 0))
}

async fn episodes(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Path(id): Path<String>,
) -> Response {
    let Ok((uid, _)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let Some(vod_id) = id
        .strip_prefix("czzy-vod-")
        .and_then(|s| s.parse::<i64>().ok())
    else {
        return json_ok(emby::query_result(vec![], 0, 0));
    };
    let season_id = q
        .get("SeasonId")
        .and_then(|s| s.strip_prefix("czzy-season-"))
        .and_then(|s| s.parse::<i64>().ok());
    let target = season_id.unwrap_or(vod_id);
    let Ok(detail) = crate::playback::vod_detail_by_id(
        &state.db,
        &state.source,
        target,
        false,
        state.cfg.detail_cache_min,
    )
    .await
    else {
        return json_ok(emby::query_result(vec![], 0, 0));
    };
    let server_id = state.server_id();
    let mut matcher = state.matcher.lock().await;
    let eps = emby::episodes_with_air_numbers(
        &state.db,
        &mut matcher,
        &state.source_cfg,
        &state.source_cfg.rewrite_rules,
        &detail,
    )
    .await;
    let (series_id, series_name, _) =
        emby::series_info_for_vod(&state.db, &state.source_cfg, &detail);
    let season = emby::vod_season(&state.db, &detail);
    let season_id_s = format!("czzy-season-{}", detail.vod_id.unwrap_or(0));
    let start = q
        .get("StartIndex")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(0);
    let limit = q
        .get("Limit")
        .and_then(|s| s.parse::<usize>().ok())
        .unwrap_or(eps.len());
    let total = eps.len() as i64;
    let items: Vec<Value> = eps
        .iter()
        .skip(start)
        .take(limit)
        .map(|ep| {
            emby::episode_item(
                &state.db,
                &state.users,
                &state.probe_state,
                &server_id,
                &detail,
                ep,
                &series_id,
                &series_name,
                &season_id_s,
                season,
                &uid,
                &[],
            )
        })
        .collect();
    json_ok(emby::query_result(items, total, start as i64))
}

async fn genres(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Ok((_uid, _)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let parent_id = q.get("ParentId").cloned().unwrap_or_default();
    let lib = parent_id
        .strip_prefix("czzy-lib-")
        .and_then(|s| s.parse::<i32>().ok());
    let server_id = state.server_id();
    let mut subs: Vec<(i32, String)> = Vec::new();
    match lib {
        Some(t) => {
            if let Some(v) = state.source_cfg.subgenres.get(&t) {
                subs = v.clone();
            }
        }
        None => {
            for v in state.source_cfg.subgenres.values() {
                subs.extend(v.iter().cloned());
            }
        }
    }
    let items: Vec<Value> = subs
        .iter()
        .map(|(t, n)| {
            json!({
                "Name": n, "ServerId": server_id, "Id": format!("czzy-genre-{}", t),
                "Type": "Genre", "IsFolder": true, "ImageTags": {}, "BackdropImageTags": [],
            })
        })
        .collect();
    let total = items.len() as i64;
    json_ok(emby::query_result(items, total, 0))
}

async fn search_hints(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Ok((uid, _)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let term = q.get("SearchTerm").cloned().unwrap_or_default();
    if term.is_empty() {
        return json_ok(json!({ "SearchHints": [], "TotalRecordCount": 0 }));
    }
    let server_id = state.server_id();
    let (items, total) = if crate::query::local_ready_for(&state.db, &state.source_cfg, None, None)
    {
        let params = crate::query::QueryParams {
            search: term.clone(),
            start: 0,
            limit: 20,
            uid: uid.clone(),
            ..Default::default()
        };
        let cache = crate::query::CountCache::default();
        let (list, total) =
            crate::query::query_local(&state.db, &state.users, &state.source_cfg, &cache, &params);
        let items = emby::merged_vod_items(
            &state.db,
            &state.users,
            &state.source_cfg,
            &server_id,
            list,
            &uid,
            false,
        );
        (items, total)
    } else {
        let fields = vec![
            ("ac".to_string(), "videolist".to_string()),
            ("wd".to_string(), term.clone()),
        ];
        let list = crate::playback::window_of(&state.db, &state.source, fields, 0)
            .await
            .unwrap_or_default();
        let total = list.len() as i64;
        let items: Vec<Value> = list
            .iter()
            .take(20)
            .map(|v| {
                emby::vod_item(
                    &state.db,
                    &state.users,
                    &state.source_cfg,
                    &server_id,
                    v,
                    &uid,
                )
            })
            .collect();
        (items, total)
    };
    let hints: Vec<Value> = items
        .iter()
        .map(|it| {
            json!({
                "ItemId": it["Id"], "Id": it["Id"], "Name": it["Name"], "Type": it["Type"],
                "MediaType": "Video", "ProductionYear": it["ProductionYear"],
                "PrimaryImageTag": it["ImageTags"]["Primary"],
            })
        })
        .collect();
    json_ok(json!({ "SearchHints": hints, "TotalRecordCount": total }))
}

async fn item_image_kind(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Path(id): Path<String>,
    kind: Option<String>,
) -> Response {
    let Ok((_uid, _)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let kind = kind.unwrap_or_default();
    let img: Option<String> = if let Some(lib_id) = id.strip_prefix("czzy-lib-") {
        let t: i32 = lib_id.parse().unwrap_or(0);
        let (pic, slide) = users::library_cover(&state.db, &state.users, t);
        if kind == "Backdrop" {
            slide.or(pic)
        } else {
            pic
        }
    } else {
        let vod_id: Option<i64> = id
            .split('-')
            .nth(2)
            .and_then(|s| s.parse().ok())
            .or_else(|| id.strip_prefix("czzy-vod-").and_then(|s| s.parse().ok()));
        match vod_id.and_then(|n| users::local_vod(&state.db, n)) {
            Some(vod) => {
                if kind == "Backdrop" {
                    vod.vod_pic_slide.filter(|s| !s.is_empty()).or(vod.vod_pic)
                } else {
                    vod.vod_pic.filter(|s| !s.is_empty())
                }
            }
            None => None,
        }
    };
    let Some(url) = img else {
        return err_json(StatusCode::NOT_FOUND, "not found");
    };
    match safe_image_fetch(&state.http, &url).await {
        Some((buf, content_type)) => {
            let mut res = Response::new(Body::from(buf));
            res.headers_mut().insert(
                header::CONTENT_TYPE,
                content_type
                    .parse()
                    .unwrap_or_else(|_| "image/jpeg".parse().unwrap()),
            );
            res.headers_mut().insert(
                header::CACHE_CONTROL,
                "public, max-age=86400".parse().unwrap(),
            );
            res.headers_mut().insert(
                header::HeaderName::from_static("x-content-type-options"),
                "nosniff".parse().unwrap(),
            );
            res
        }
        None => err_json(StatusCode::NOT_FOUND, "not found"),
    }
}

async fn playback_info(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Path(id): Path<String>,
    method: Method,
    body: Option<Json<Value>>,
) -> Response {
    let Ok((uid, _)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let _ = body;
    let _ = method;
    let t0 = std::time::Instant::now();
    let server_id = state.server_id();
    let mut matcher = state.matcher.lock().await;
    let resolved = crate::playback::resolve_playable(
        &state.db,
        &state.source,
        &state.source_cfg,
        &state.source_cfg.rewrite_rules,
        &mut matcher,
        state.cfg.play_cache_min,
        &id,
        true,
    )
    .await;
    let Ok((vod, ep)) = resolved else {
        return err_json(StatusCode::NOT_FOUND, "没有播放源");
    };
    let t1 = std::time::Instant::now();
    // 探测不阻塞起播：每源最多等 800ms，超时放后台跑完进缓存，本次先用默认媒体信息
    let probe_state = state.probe_state.clone();
    let db = state.db.clone();
    let http = state.http.clone();
    let vod_id = vod.vod_id.unwrap_or(0);
    let futs: Vec<_> = ep
        .sources
        .iter()
        .map(|s| {
            let url = s.url.clone();
            let ps = probe_state.clone();
            let db = db.clone();
            let http = http.clone();
            async move {
                tokio::select! {
                    r = crate::quality::probe::probe_hls(&ps, &db, &http, &url, vod_id) => r,
                    _ = tokio::time::sleep(std::time::Duration::from_millis(800)) => None,
                }
            }
        })
        .collect();
    let probes = futures::future::join_all(futs).await;
    let _ = server_id;
    let _ = uid;
    let detail_ms = t1.duration_since(t0).as_millis();
    let probe_ms = t1.elapsed().as_millis();
    state.logs.push(format!(
        "[playinfo] {} detail={}ms probe={}ms",
        id, detail_ms, probe_ms
    ));
    let mut uuid = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut uuid);
    let session_id = uuid
        .iter()
        .map(|b| format!("{:02x}", b))
        .collect::<String>();
    json_ok(json!({
        "MediaSources": crate::quality::probe::media_sources(&state.probe_state, &id, &ep, &probes),
        "PlaySessionId": session_id,
    }))
}

async fn video_stream(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Path(id): Path<String>,
) -> Response {
    let Ok((_uid, _)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let mut matcher = state.matcher.lock().await;
    let resolved = crate::playback::resolve_playable(
        &state.db,
        &state.source,
        &state.source_cfg,
        &state.source_cfg.rewrite_rules,
        &mut matcher,
        state.cfg.play_cache_min,
        &id,
        false,
    )
    .await;
    let Ok((_vod, ep)) = resolved else {
        return err_json(StatusCode::NOT_FOUND, "没有播放源");
    };
    let src_idx = q
        .get("MediaSourceId")
        .and_then(|s| {
            let re = regex::Regex::new(r"-src-(\d+)$").ok()?;
            re.captures(s)
                .and_then(|c| c.get(1))
                .and_then(|m| m.as_str().parse::<usize>().ok())
        })
        .unwrap_or(0);
    let target = ep
        .sources
        .get(src_idx)
        .or_else(|| ep.sources.first())
        .map(|s| s.url.clone());
    match target {
        Some(url) => (StatusCode::FOUND, [(header::LOCATION, url)], Body::empty()).into_response(),
        None => err_json(StatusCode::NOT_FOUND, "没有播放源"),
    }
}

async fn playing(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    matched: axum::extract::MatchedPath,
    body: Option<Json<Value>>,
) -> Response {
    let Ok((uid, _)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let path = matched.as_str();
    let kind = if path.ends_with("/Stopped") {
        "stop"
    } else if path.ends_with("/Progress") {
        "progress"
    } else {
        "start"
    };
    let body = body.map(|b| b.0).unwrap_or(Value::Null);
    crate::playback::record_play_report(
        &state.db,
        &state.users,
        &state.sessions,
        &uid,
        &body,
        kind,
    );
    StatusCode::NO_CONTENT.into_response()
}

async fn favorite_or_played(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Path((_uid_path, item)): Path<(String, String)>,
    matched: axum::extract::MatchedPath,
    method: Method,
) -> Response {
    let Ok((uid, _)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let kind = if matched.as_str().contains("FavoriteItems") {
        "FavoriteItems"
    } else {
        "PlayedItems"
    };
    let mut d = state.users.get(&uid, &item);
    let now = crate::users::now_ms();
    if kind == "FavoriteItems" {
        d["IsFavorite"] = Value::from(method != Method::DELETE);
    } else {
        d["LastPlayedDate"] = Value::from(chrono::Utc::now().to_rfc3339());
        d["LastPlayedAt"] = Value::from(now);
        if method == Method::DELETE {
            d["Played"] = Value::from(false);
            d["PlaybackPositionTicks"] = Value::from(0);
        } else {
            d["Played"] = Value::from(true);
            d["PlaybackPositionTicks"] = Value::from(0);
            let n = d["PlayCount"].as_i64().unwrap_or(0);
            d["PlayCount"] = Value::from(n + 1);
        }
    }
    state.users.set(&state.db, &uid, &item, d);
    json_ok(state.users.ud(&item, &uid))
}

async fn user_data(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
    Path((uid_path, item)): Path<(String, String)>,
    method: Method,
    body: Option<Json<Value>>,
) -> Response {
    let Ok((uid, _)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let _ = uid_path;
    if method == Method::GET {
        return json_ok(state.users.ud(&item, &uid));
    }
    let mut d = state.users.get(&uid, &item);
    if let Some(b) = body {
        if let Value::Object(map) = b.0 {
            let mut obj = d.as_object().cloned().unwrap_or_default();
            for (k, v) in map {
                obj.insert(k, v);
            }
            d = Value::Object(obj);
        }
    }
    state.users.set(&state.db, &uid, &item, d);
    json_ok(state.users.ud(&item, &uid))
}

async fn virtual_folders(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = require_auth(&state, &headers, &q).await {
        return e;
    }
    let list: Vec<Value> = state
        .source_cfg
        .libraries
        .iter()
        .map(|l| {
            json!({
                "Name": l.name, "Locations": [],
                "CollectionType": match l.collection {
                    crate::source::Collection::Movies => "movies",
                    crate::source::Collection::Tvshows => "tvshows",
                },
                "LibraryOptions": {},
            })
        })
        .collect();
    json_ok(json!(list))
}

async fn media_folders(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Ok((uid, _)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    let server_id = state.server_id();
    let items: Vec<Value> = state
        .source_cfg
        .libraries
        .iter()
        .map(|l| {
            emby::library_item(
                &state.db,
                &state.users,
                &server_id,
                l.type_id,
                &l.name,
                match l.collection {
                    crate::source::Collection::Movies => "movies",
                    crate::source::Collection::Tvshows => "tvshows",
                },
                &uid,
            )
        })
        .collect();
    let total = items.len() as i64;
    json_ok(emby::query_result(items, total, 0))
}

async fn sync_status(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    if let Err(e) = require_auth(&state, &headers, &q).await {
        return e;
    }
    json_ok(crate::state::sync_status_for_panel(&state))
}

async fn sync_run(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let Ok((_uid, is_panel)) = require_auth(&state, &headers, &q).await else {
        return err_json(StatusCode::UNAUTHORIZED, "Unauthorized");
    };
    if !is_panel {
        return err_json(StatusCode::FORBIDDEN, "Panel login required");
    }
    match crate::panel::trigger_sync(State(state.clone())).await {
        Ok(r) => r,
        Err((status, body)) => (status, body).into_response(),
    }
}

async fn fallback_404(
    State(state): State<Arc<AppState>>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> Response {
    let _ = (state, headers, q);
    err_json(StatusCode::NOT_FOUND, "Not found")
}
