//! 在线更新器：对标 Node 版 `updater.js`，但 Rust 版更新的是静态二进制。
//!
//! - `check_for_update`：读远端 `main` 分支提交 → 该提交的 `Cargo.toml`
//!   版本号 → 与当前版本比较；有更新时取 `CHANGELOG.md` 前 16KB。
//! - `start_update`：下载 GitHub Release 的 `fakemby-x86_64-unknown-linux-gnu`
//!   二进制到 staging，校验后原子替换当前可执行文件，再按部署模式重启
//!   （systemd 服务 → `systemctl restart`；direct → 新进程 detached 拉起后退出）。
//! - 状态文件 `DATA_DIR/update-state.json`（原子写，0600）；新进程启动时
//!   `on_server_ready` 自检：版本已到目标 → 标记 done，否则 error。
//! - Node 版的四文件清单（server.js/updater.js/package.json/VERSION）
//!   在 Rust 版不存在，更新流程按单二进制重新设计；健康检查口径不变：
//!   `GET /System/Info/Public` 连续 3 次通过且版本等于目标版本。

use anyhow::{anyhow, bail};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const REPO_DEFAULT: &str = "omzm/fakemby-rs";
pub const BRANCH_DEFAULT: &str = "main";
pub const BINARY_NAME: &str = "fakemby-x86_64-unknown-linux-gnu";

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdateState {
    #[serde(default)]
    pub latest: Option<String>,
    #[serde(default)]
    pub target_version: Option<String>,
    #[serde(default)]
    pub changelog: String,
    #[serde(default)]
    pub checking: bool,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub done: bool,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub checked_at: Option<String>,
    #[serde(default)]
    pub txid: Option<String>,
}

impl UpdateState {
    pub fn public_snapshot(&self, current: &str) -> Value {
        let latest = self.latest.clone().unwrap_or_else(|| current.to_string());
        let update_available = compare_versions(&latest, current) > 0;
        // 前端 `renderUpdateCard()` 只认 `available`/`checkError`/`ok`/`message`/
        // `percent`/`log` 这组键（Node 版快照的键名）；`updateAvailable`/`done`/
        // `error` 是 Rust 内部名，面板读不到就会一直不显示“立即更新”按钮。
        let ok = if self.done {
            Value::Bool(true)
        } else if !self.error.is_empty() {
            Value::Bool(false)
        } else {
            Value::Null
        };
        json!({
            "current": current,
            "latest": latest,
            "updateAvailable": update_available,
            "available": update_available,
            "checkError": self.error,
            "ok": ok,
            "message": "",
            "percent": 0,
            "log": [],
            "checking": self.checking,
            "running": self.running,
            "done": self.done,
            "error": self.error,
            "targetVersion": self.target_version,
            "changelog": self.changelog,
            "checkedAt": self.checked_at,
        })
    }
}

/// 版本比较：去 `v` 前缀、按非数字切、至少比 3 段（与 Node 版 `compareVersions` 一致）。
pub fn compare_versions(a: &str, b: &str) -> i64 {
    let parse = |v: &str| -> Vec<i64> {
        v.trim_start_matches('v')
            .split(|c: char| !c.is_ascii_digit())
            .filter(|s| !s.is_empty())
            .map(|s| s.parse::<i64>().unwrap_or(0))
            .collect::<Vec<_>>()
    };
    let mut a = parse(a);
    let mut b = parse(b);
    while a.len() < 3 {
        a.push(0);
    }
    while b.len() < 3 {
        b.push(0);
    }
    for i in 0..3 {
        if a[i] != b[i] {
            return a[i] - b[i];
        }
    }
    0
}

fn state_path(data_dir: &Path) -> PathBuf {
    data_dir.join("update-state.json")
}

pub fn load_state(data_dir: &Path) -> UpdateState {
    std::fs::read_to_string(state_path(data_dir))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn save_state(data_dir: &Path, st: &UpdateState) {
    let tmp = data_dir.join("update-state.json.tmp");
    if let Ok(s) = serde_json::to_string_pretty(st) {
        if std::fs::write(&tmp, s).is_ok() {
            let _ = std::fs::rename(&tmp, state_path(data_dir));
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ =
            std::fs::set_permissions(state_path(data_dir), std::fs::Permissions::from_mode(0o600));
    }
}

fn repo() -> String {
    std::env::var("FAKEMBY_REPO").unwrap_or_else(|_| REPO_DEFAULT.to_string())
}

fn branch() -> String {
    std::env::var("FAKEMBY_BRANCH").unwrap_or_else(|_| BRANCH_DEFAULT.to_string())
}

async fn fetch_text(http: &reqwest::Client, url: &str) -> anyhow::Result<String> {
    let res = http
        .get(url)
        .header("User-Agent", "fakemby-updater")
        .timeout(Duration::from_secs(20))
        .send()
        .await?;
    if !res.status().is_success() {
        bail!("HTTP {}", res.status());
    }
    Ok(res.text().await?)
}

/// 查远端：`main` 分支最新提交 → 该提交的 `Cargo.toml` 版本号。
/// 返回（最新版本，CHANGELOG 前 16KB）。
pub async fn check_for_update(
    http: &reqwest::Client,
    data_dir: &Path,
    current: &str,
) -> anyhow::Result<(String, String)> {
    let refs_url = format!(
        "https://github.com/{}.git/info/refs?service=git-upload-pack",
        repo()
    );
    let refs = fetch_text(http, &refs_url).await?;
    let mut commit = String::new();
    for line in refs.lines() {
        if line.contains(&format!("refs/heads/{}", branch())) {
            if let Some(hash) = line.split_whitespace().nth(1) {
                // git-upload-pack 行形如 `XXXX <hash> refs/heads/main`
                let parts: Vec<&str> = line.split_whitespace().collect();
                for p in &parts {
                    if p.len() == 40 && p.chars().all(|c| c.is_ascii_hexdigit()) {
                        commit = p.to_string();
                        break;
                    }
                }
                let _ = hash;
            }
            break;
        }
    }
    if commit.is_empty() {
        bail!("读不到远端分支提交");
    }
    let raw_base = format!(
        "https://raw.githubusercontent.com/{}/{}/{}",
        repo(),
        commit,
        ""
    );
    let cargo = fetch_text(http, &format!("{}Cargo.toml", raw_base)).await?;
    let mut latest = String::new();
    for line in cargo.lines() {
        let t = line.trim();
        if let Some(v) = t.strip_prefix("version") {
            let v = v.trim().trim_start_matches('=').trim().trim_matches('"');
            if !v.is_empty() {
                latest = v.to_string();
                break;
            }
        }
    }
    if latest.is_empty() {
        bail!("读不到远端版本号");
    }
    let changelog = fetch_text(http, &format!("{}CHANGELOG.md", raw_base))
        .await
        .unwrap_or_default();
    let changelog: String = changelog.chars().take(16000).collect();
    let mut st = load_state(data_dir);
    st.latest = Some(latest.clone());
    st.changelog = changelog.clone();
    st.checked_at = Some(chrono::Utc::now().to_rfc3339());
    st.checking = false;
    save_state(data_dir, &st);
    let _ = current;
    Ok((latest, changelog))
}

/// 开始更新：下载 release 二进制 → 原子替换 → 按模式重启。
/// 返回 Ok(true) 表示已启动（重启由新进程接管），Ok(false) 表示已是最新。
pub async fn start_update(
    http: &reqwest::Client,
    data_dir: &Path,
    current: &str,
    target: &str,
) -> anyhow::Result<bool> {
    if compare_versions(target, current) <= 0 {
        return Ok(false);
    }
    let mut st = load_state(data_dir);
    if st.running {
        return Ok(false);
    }
    st.running = true;
    st.target_version = Some(target.to_string());
    st.error = String::new();
    st.txid = Some(format!(
        "{:x}",
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis())
            .unwrap_or(0)
    ));
    save_state(data_dir, &st);
    let url = format!(
        "https://github.com/{}/releases/download/v{}/{}",
        repo(),
        target,
        BINARY_NAME
    );
    let res = http
        .get(&url)
        .header("User-Agent", "fakemby-updater")
        .timeout(Duration::from_secs(300))
        .send()
        .await?;
    if !res.status().is_success() {
        let mut st = load_state(data_dir);
        st.running = false;
        st.error = format!("下载失败：HTTP {}", res.status());
        save_state(data_dir, &st);
        return Err(anyhow!("下载失败：HTTP {}", res.status()));
    }
    let bytes = res.bytes().await?;
    if bytes.len() < 1024 * 100 {
        let mut st = load_state(data_dir);
        st.running = false;
        st.error = "下载的二进制过小，可能不是有效文件".to_string();
        save_state(data_dir, &st);
        return Err(anyhow!("下载的二进制过小"));
    }
    let staging = data_dir.join(format!("fakemby-update-{}", target));
    std::fs::write(&staging, &bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o755));
    }
    // 原子替换当前可执行文件
    let exe = std::env::current_exe()?;
    let backup = data_dir.join("fakemby.bak");
    let _ = std::fs::remove_file(&backup);
    std::fs::copy(&exe, &backup)?;
    std::fs::rename(&staging, &exe)?;
    // 重启：systemd 服务模式 → systemctl restart；否则新进程 detached 拉起后退出
    if let Ok(service) = std::env::var("FAKEMBY_SERVICE") {
        let _ = std::process::Command::new("systemctl")
            .args(["restart", &service])
            .status();
        std::process::exit(0);
    }
    let args: Vec<String> = std::env::args().skip(1).collect();
    let mut cmd = std::process::Command::new(&exe);
    cmd.args(&args);
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
    }
    let _ = cmd.spawn();
    std::process::exit(0);
}

/// 新进程启动自检：更新状态是 starting 且版本已到目标 → 标记 done，否则 error。
pub fn on_server_ready(data_dir: &Path, current: &str) {
    let mut st = load_state(data_dir);
    if st.running {
        if let Some(t) = &st.target_version {
            if compare_versions(current, t) >= 0 {
                st.running = false;
                st.done = true;
                st.error = String::new();
            } else {
                st.running = false;
                st.error = format!("更新后版本 {} 未达到目标 {}", current, t);
            }
            save_state(data_dir, &st);
        }
    }
}
