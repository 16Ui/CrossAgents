//! Remote Hub self-update: fetch & Minisign-verify `hub-latest.json` (+ `.sig`), stream-download
//! the standalone Hub binary with SHA-256 verification and `--version` preflight, install atomically
//! under `<home>/bin/<version>/`, and hand off via a detached `crossagents hub handoff` process so
//! running agents in runtime hosts survive uninterrupted and any startup failure auto-rolls back.

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail, ensure};
use chrono::{DateTime, Utc};
use crossagents_api_types::{HubUpdatePhase, HubUpdateStatus};
use crossagents_core::{CoreError, EventBus, EventKind};
use reqwest::Url;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;

use crate::paths::{HOME_ENV, HUB_HOME_ENV};
use crate::vendor_source::{
    OFFICIAL_VENDOR_PUBKEY, build_http_client_with_timeout, normalize_sha256, verify_minisign,
};

pub const OFFICIAL_HUB_MANIFEST_URL: &str =
    "https://github.com/L1nkkkk/CrossAgents-releases/releases/latest/download/hub-latest.json";

/// Written by `crossagents hub handoff` when the newly upgraded Hub fails to start and the
/// handoff process rolls back to the previous Hub binary.
pub const ROLLBACK_MARKER_FILE: &str = "hub-update-rollback.json";

const MANIFEST_TIMEOUT: Duration = Duration::from_secs(25);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(300);
const PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_MANIFEST_BYTES: usize = 512 * 1024;
const MAX_BINARY_BYTES: u64 = 128 * 1024 * 1024;
const KEEP_LOCAL_VERSIONS: usize = 3;

/// Multi-platform signed Hub manifest (`hub-latest.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubReleaseManifest {
    #[serde(default = "default_schema")]
    pub schema: u32,
    pub version: String,
    #[serde(default)]
    pub pub_date: Option<DateTime<Utc>>,
    #[serde(default)]
    pub notes: Option<String>,
    #[serde(default)]
    pub platforms: BTreeMap<String, HubPlatformAsset>,
}

fn default_schema() -> u32 {
    1
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubPlatformAsset {
    pub url: String,
    pub sha256: String,
    #[serde(default)]
    pub size: Option<u64>,
}

/// Persisted by `crossagents hub handoff` if the upgraded binary fails health checks and the
/// previous Hub binary is restarted in its place.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RollbackRecord {
    pub attempted_version: String,
    pub error: String,
    pub at: DateTime<Utc>,
}

#[derive(Debug, Clone)]
struct Candidate {
    version: String,
    asset: Option<HubPlatformAsset>,
}

#[derive(Debug, Clone)]
struct InnerState {
    phase: HubUpdatePhase,
    available_version: Option<String>,
    notes: Option<String>,
    published_at: Option<DateTime<Utc>>,
    checked_at: Option<DateTime<Utc>>,
    downloaded_bytes: u64,
    total_bytes: Option<u64>,
    percent: Option<u8>,
    error: Option<String>,
    platform_supported: bool,
    candidate: Option<Candidate>,
}

impl Default for InnerState {
    fn default() -> Self {
        Self {
            phase: HubUpdatePhase::Idle,
            available_version: None,
            notes: None,
            published_at: None,
            checked_at: None,
            downloaded_bytes: 0,
            total_bytes: None,
            percent: None,
            error: None,
            platform_supported: false,
            candidate: None,
        }
    }
}

type HandoffHook = Arc<dyn Fn(&Path, &str) -> Result<(), String> + Send + Sync>;

/// Manages remote Hub update checks, verified binary downloads, and zero-downtime handoff.
pub struct HubUpdater {
    home: PathBuf,
    bus: Arc<EventBus>,
    shutdown: CancellationToken,
    stop_agents: Arc<AtomicBool>,
    manifest_url: String,
    pubkey: String,
    current_version: String,
    platform: String,
    allow_loopback_http: bool,
    state: Mutex<InnerState>,
    op_lock: AsyncMutex<()>,
    handoff_hook: Option<HandoffHook>,
    skip_preflight: bool,
}

impl HubUpdater {
    pub fn new(
        home: PathBuf,
        bus: Arc<EventBus>,
        shutdown: CancellationToken,
        stop_agents: Arc<AtomicBool>,
    ) -> Self {
        let mut initial = InnerState::default();
        if let Some(rollback) = consume_rollback_marker(&home) {
            initial.phase = HubUpdatePhase::Error;
            initial.error = Some(format!(
                "升级到 {} 后启动失败，已自动回滚到当前版本：{}",
                rollback.attempted_version, rollback.error
            ));
            initial.checked_at = Some(rollback.at);
        }
        Self {
            home,
            bus,
            shutdown,
            stop_agents,
            manifest_url: OFFICIAL_HUB_MANIFEST_URL.to_owned(),
            pubkey: OFFICIAL_VENDOR_PUBKEY.to_owned(),
            current_version: crate::VERSION.to_owned(),
            platform: current_platform().to_owned(),
            allow_loopback_http: false,
            state: Mutex::new(initial),
            op_lock: AsyncMutex::new(()),
            handoff_hook: None,
            skip_preflight: false,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_test_config(
        mut self,
        manifest_url: String,
        pubkey: String,
        current_version: String,
        handoff_hook: HandoffHook,
    ) -> Self {
        self.manifest_url = manifest_url;
        self.pubkey = pubkey;
        self.current_version = current_version;
        self.allow_loopback_http = true;
        self.handoff_hook = Some(handoff_hook);
        self.skip_preflight = true;
        self
    }

    pub fn status(&self) -> HubUpdateStatus {
        let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let can_apply = s.candidate.as_ref().is_some_and(|c| c.asset.is_some())
            && matches!(s.phase, HubUpdatePhase::Available | HubUpdatePhase::Error);
        HubUpdateStatus {
            current_version: self.current_version.clone(),
            platform: self.platform.clone(),
            phase: s.phase,
            available_version: s.available_version.clone(),
            notes: s.notes.clone(),
            published_at: s.published_at,
            checked_at: s.checked_at,
            downloaded_bytes: s.downloaded_bytes,
            total_bytes: s.total_bytes,
            percent: s.percent,
            error: s.error.clone(),
            platform_supported: s.platform_supported,
            can_apply,
        }
    }

    async fn publish_changed(&self) {
        let _ = self.bus.publish(EventKind::HubUpdateChanged).await;
    }

    /// Fetches `hub-latest.json` + `.sig`, verifies Minisign Ed25519 signature, and updates state.
    pub async fn check(&self) -> Result<HubUpdateStatus, CoreError> {
        let _guard = self.op_lock.lock().await;
        {
            let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if matches!(
                s.phase,
                HubUpdatePhase::Downloading
                    | HubUpdatePhase::Verifying
                    | HubUpdatePhase::Restarting
            ) {
                return Ok(self.status_from(&s));
            }
            s.phase = HubUpdatePhase::Checking;
            s.error = None;
        }
        self.publish_changed().await;

        let now = Utc::now();
        match self.fetch_signed_manifest().await {
            Ok(manifest) => {
                let newer = is_newer_version(&self.current_version, &manifest.version)?;
                let asset = manifest.platforms.get(&self.platform).cloned();
                let supported = asset.is_some();
                let out = {
                    let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    s.checked_at = Some(now);
                    s.error = None;
                    s.downloaded_bytes = 0;
                    s.total_bytes = asset.as_ref().and_then(|a| a.size);
                    s.percent = None;
                    s.platform_supported = supported;
                    if newer {
                        s.phase = HubUpdatePhase::Available;
                        s.available_version = Some(manifest.version.clone());
                        s.notes = manifest.notes.clone();
                        s.published_at = manifest.pub_date;
                        s.candidate = Some(Candidate {
                            version: manifest.version,
                            asset,
                        });
                    } else {
                        s.phase = HubUpdatePhase::UpToDate;
                        s.available_version = None;
                        s.notes = None;
                        s.published_at = manifest.pub_date;
                        s.candidate = None;
                    }
                    self.status_from(&s)
                };
                self.publish_changed().await;
                Ok(out)
            }
            Err(err) => {
                let message = format!("{err:#}");
                let out = {
                    let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    s.checked_at = Some(now);
                    s.phase = HubUpdatePhase::Error;
                    s.error = Some(message);
                    self.status_from(&s)
                };
                self.publish_changed().await;
                Ok(out)
            }
        }
    }

    /// Starts an asynchronous download, verification, and zero-downtime restart handoff.
    /// Returns immediately with the updated status so remote clients (WebRTC / Relay) never time out.
    pub async fn start_apply(self: &Arc<Self>) -> Result<HubUpdateStatus, CoreError> {
        // If we haven't checked yet (or had no candidate), run a signed manifest check first.
        let need_check = {
            let s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if matches!(
                s.phase,
                HubUpdatePhase::Downloading
                    | HubUpdatePhase::Verifying
                    | HubUpdatePhase::Restarting
            ) {
                return Ok(self.status_from(&s));
            }
            s.candidate.is_none()
        };
        if need_check {
            let checked = self.check().await?;
            if checked.phase == HubUpdatePhase::Error {
                return Err(CoreError::Agent(
                    checked.error.unwrap_or_else(|| "检查 Hub 更新失败".into()),
                ));
            }
        }

        let candidate = {
            let _guard = self.op_lock.lock().await;
            let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if matches!(
                s.phase,
                HubUpdatePhase::Downloading
                    | HubUpdatePhase::Verifying
                    | HubUpdatePhase::Restarting
            ) {
                return Ok(self.status_from(&s));
            }
            let Some(cand) = s.candidate.clone() else {
                return Err(CoreError::Conflict("当前 Hub 已是最新版本".into()));
            };
            if cand.asset.is_none() {
                return Err(CoreError::Unsupported(format!(
                    "最新版本 {} 暂未提供当前平台（{}）的独立 Hub 升级包",
                    cand.version, self.platform
                )));
            }
            s.phase = HubUpdatePhase::Downloading;
            s.error = None;
            s.downloaded_bytes = 0;
            s.total_bytes = cand.asset.as_ref().and_then(|a| a.size);
            s.percent = Some(0);
            cand
        };

        self.publish_changed().await;
        let status = self.status();

        let this = Arc::clone(self);
        tokio::spawn(async move {
            if let Err(err) = this.run_apply(candidate).await {
                tracing::error!(%err, "hub remote self-update failed");
                {
                    let mut s = this.state.lock().unwrap_or_else(|p| p.into_inner());
                    s.phase = HubUpdatePhase::Error;
                    s.error = Some(format!("{err:#}"));
                }
                this.publish_changed().await;
            }
        });

        Ok(status)
    }

    async fn run_apply(&self, candidate: Candidate) -> Result<()> {
        let _guard = self.op_lock.lock().await;
        let asset = candidate
            .asset
            .ok_or_else(|| anyhow!("missing platform asset for {}", self.platform))?;
        let want_hash = normalize_sha256(&asset.sha256).map_err(|e| anyhow!("{e}"))?;
        let download_url = Url::parse(&asset.url).context("invalid hub asset URL")?;
        self.validate_url(&download_url)?;

        let bin_root = self.home.join("bin");
        fs::create_dir_all(&bin_root).context("cannot create <home>/bin directory")?;
        let stage_dir = bin_root.join(format!(
            ".staging-{}-{}",
            candidate.version,
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&stage_dir).context("cannot create staging directory")?;
        let staged_exe = stage_dir.join(hub_exe_name());

        let stage_res = async {
            let client = build_http_client_with_timeout(DOWNLOAD_TIMEOUT);
            let mut resp = request_update(&client, &download_url)
                .await
                .context("下载 Hub 失败")?;
            if !resp.status().is_success() {
                bail!(
                    "下载 Hub 返回 HTTP {}（{}）",
                    resp.status().as_u16(),
                    download_url
                );
            }
            let total = resp.content_length().or(asset.size);
            if let Some(len) = total {
                ensure!(
                    len <= MAX_BINARY_BYTES,
                    "Hub 升级包超过大小上限（{} bytes）",
                    len
                );
            }
            {
                let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
                s.total_bytes = total;
            }

            let mut file = File::create(&staged_exe).context("cannot create staged binary")?;
            let mut hasher = Sha256::new();
            let mut downloaded: u64 = 0;
            let mut last_emit = Instant::now();
            let mut last_pct: u8 = 0;

            while let Some(chunk) = resp
                .chunk()
                .await
                .map_err(reqwest::Error::without_url)
                .context("读取 Hub 下载流失败")?
            {
                downloaded = downloaded.saturating_add(chunk.len() as u64);
                ensure!(
                    downloaded <= MAX_BINARY_BYTES,
                    "Hub 升级包超过 128 MiB 大小上限"
                );
                file.write_all(&chunk).context("写入 Hub 暂存文件失败")?;
                hasher.update(&chunk);

                let pct = total
                    .filter(|t| *t > 0)
                    .map(|t| ((downloaded.saturating_mul(100)) / t).min(100) as u8);
                {
                    let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    s.downloaded_bytes = downloaded;
                    s.percent = pct;
                }
                let pct_val = pct.unwrap_or(0);
                if pct_val >= last_pct.saturating_add(5)
                    || last_emit.elapsed() >= Duration::from_millis(500)
                {
                    last_pct = pct_val;
                    last_emit = Instant::now();
                    self.publish_changed().await;
                }
            }
            file.flush().context("刷新 Hub 暂存文件失败")?;
            drop(file);

            if let Some(expected_size) = asset.size {
                ensure!(
                    downloaded == expected_size,
                    "下载大小不匹配：期望 {} bytes，实际 {} bytes",
                    expected_size,
                    downloaded
                );
            }

            {
                let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
                s.phase = HubUpdatePhase::Verifying;
                s.downloaded_bytes = downloaded;
                s.percent = Some(100);
            }
            self.publish_changed().await;

            let got_hash = format!("{:x}", hasher.finalize());
            ensure!(
                got_hash == want_hash,
                "SHA-256 校验失败：期望 {want_hash}，实际 {got_hash}"
            );

            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mut perms = fs::metadata(&staged_exe)?.permissions();
                perms.set_mode(0o755);
                fs::set_permissions(&staged_exe, perms)?;
            }

            if !self.skip_preflight {
                preflight_version(&staged_exe, &candidate.version).await?;
            }

            Ok::<(), anyhow::Error>(())
        }
        .await;

        if let Err(err) = stage_res {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(err);
        }

        let target_dir = bin_root.join(&candidate.version);
        let target_exe = target_dir.join(hub_exe_name());
        if let Err(err) = promote_staged(&stage_dir, &target_dir) {
            let _ = fs::remove_dir_all(&stage_dir);
            return Err(err);
        }
        prune_old_versions(&bin_root, &candidate.version, &self.current_version);

        {
            let mut s = self.state.lock().unwrap_or_else(|p| p.into_inner());
            s.phase = HubUpdatePhase::Restarting;
            s.error = None;
            s.percent = Some(100);
        }
        self.publish_changed().await;

        // Give HTTP 202 / SSE event a brief moment to flush over WebRTC/Relay before shutting down.
        tokio::time::sleep(Duration::from_millis(350)).await;

        if let Some(hook) = &self.handoff_hook {
            hook(&target_exe, &candidate.version).map_err(|e| anyhow!("{e}"))?;
            return Ok(());
        }

        spawn_handoff(&self.home, &target_exe, &candidate.version)?;
        // Never kill running agents on Hub self-update: the replacement Hub adopts them cleanly.
        self.stop_agents.store(false, Ordering::SeqCst);
        self.shutdown.cancel();
        Ok(())
    }

    async fn fetch_signed_manifest(&self) -> Result<HubReleaseManifest> {
        let url = Url::parse(&self.manifest_url).context("invalid hub manifest URL")?;
        self.validate_url(&url)?;
        let sig_url =
            Url::parse(&format!("{}.sig", self.manifest_url)).context("invalid sig URL")?;
        self.validate_url(&sig_url)?;

        let client = build_http_client_with_timeout(MANIFEST_TIMEOUT);
        let manifest_bytes = download_bounded(&client, &url, MAX_MANIFEST_BYTES)
            .await
            .context("无法拉取 Hub 更新清单 hub-latest.json")?;
        let sig_bytes = download_bounded(&client, &sig_url, 64 * 1024)
            .await
            .context("无法拉取 Hub 更新签名 hub-latest.json.sig")?;
        let sig_text =
            std::str::from_utf8(&sig_bytes).context("hub-latest.json.sig 不是有效 UTF-8")?;

        verify_minisign(&self.pubkey, &manifest_bytes, sig_text)
            .context("Hub 更新清单 Minisign 签名校验失败")?;

        let manifest: HubReleaseManifest =
            serde_json::from_slice(&manifest_bytes).context("hub-latest.json 解析失败")?;
        ensure!(
            manifest.schema == 1,
            "不支持的 hub-latest.json schema 版本：{}",
            manifest.schema
        );
        parse_semver(&manifest.version)
            .ok_or_else(|| anyhow!("hub-latest.json 包含无效版本号：{:?}", manifest.version))?;
        Ok(manifest)
    }

    fn validate_url(&self, url: &Url) -> Result<()> {
        match url.scheme() {
            "https" => Ok(()),
            "http"
                if self.allow_loopback_http
                    && url
                        .host_str()
                        .is_some_and(|h| matches!(h, "127.0.0.1" | "localhost" | "::1")) =>
            {
                Ok(())
            }
            other => bail!("Hub 更新地址必须使用 https://（收到 {other}://）"),
        }
    }

    fn status_from(&self, s: &InnerState) -> HubUpdateStatus {
        let can_apply = s.candidate.as_ref().is_some_and(|c| c.asset.is_some())
            && matches!(s.phase, HubUpdatePhase::Available | HubUpdatePhase::Error);
        HubUpdateStatus {
            current_version: self.current_version.clone(),
            platform: self.platform.clone(),
            phase: s.phase,
            available_version: s.available_version.clone(),
            notes: s.notes.clone(),
            published_at: s.published_at,
            checked_at: s.checked_at,
            downloaded_bytes: s.downloaded_bytes,
            total_bytes: s.total_bytes,
            percent: s.percent,
            error: s.error.clone(),
            platform_supported: s.platform_supported,
            can_apply,
        }
    }
}

pub fn current_platform() -> &'static str {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("windows", "x86_64") => "windows-x86_64",
        ("windows", "aarch64") => "windows-aarch64",
        ("macos", "aarch64") => "macos-aarch64",
        ("macos", "x86_64") => "macos-x86_64",
        ("linux", "x86_64") => "linux-x86_64",
        ("linux", "aarch64") => "linux-aarch64",
        _ => "unknown",
    }
}

pub fn hub_exe_name() -> &'static str {
    if cfg!(windows) {
        "crossagents.exe"
    } else {
        "crossagents"
    }
}

fn consume_rollback_marker(home: &Path) -> Option<RollbackRecord> {
    let path = home.join(ROLLBACK_MARKER_FILE);
    let bytes = fs::read(&path).ok()?;
    let _ = fs::remove_file(&path);
    serde_json::from_slice(&bytes).ok()
}

pub fn write_rollback_marker(home: &Path, attempted_version: &str, error: &str) {
    let record = RollbackRecord {
        attempted_version: attempted_version.to_owned(),
        error: error.to_owned(),
        at: Utc::now(),
    };
    if let Ok(bytes) = serde_json::to_vec_pretty(&record) {
        let _ = fs::write(home.join(ROLLBACK_MARKER_FILE), bytes);
    }
}

// Retry only before accepting a response body. Never expose signed redirect URLs in
// the status returned to clients, or replay a partially written staging file.
async fn request_update(client: &reqwest::Client, url: &Url) -> Result<reqwest::Response> {
    for attempt in 1..=3 {
        match client.get(url.clone()).send().await {
            Ok(resp) if attempt < 3 && matches!(resp.status().as_u16(), 502..=504) => {}
            Ok(resp) => return Ok(resp),
            Err(err) => {
                if attempt == 3 || !(err.is_connect() || err.is_timeout() || err.is_request()) {
                    let host = err
                        .url()
                        .and_then(Url::host_str)
                        .or_else(|| url.host_str())
                        .unwrap_or("unknown")
                        .to_owned();
                    let reason = if err.is_timeout() {
                        "请求超时"
                    } else if err.is_connect() {
                        "连接失败"
                    } else {
                        "请求失败"
                    };
                    return Err(anyhow::Error::new(err.without_url()))
                        .context(format!("{host} {reason}（已尝试 {attempt} 次）"));
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(500 * attempt)).await;
    }
    unreachable!()
}

async fn download_bounded(client: &reqwest::Client, url: &Url, max_bytes: usize) -> Result<Vec<u8>> {
    let mut resp = request_update(client, url).await?;
    if !resp.status().is_success() {
        bail!("HTTP {}（{url}）", resp.status().as_u16());
    }
    if let Some(len) = resp.content_length() {
        ensure!(
            len as usize <= max_bytes,
            "响应体过大（{len} bytes > {max_bytes}）"
        );
    }
    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(reqwest::Error::without_url)
        .context("读取响应失败")?
    {
        ensure!(
            buf.len().saturating_add(chunk.len()) <= max_bytes,
            "响应体超过大小上限"
        );
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

async fn preflight_version(exe: &Path, expected_version: &str) -> Result<()> {
    let mut cmd = tokio::process::Command::new(exe);
    cmd.arg("--version")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    crossagents_drivers::process::hide_console(&mut cmd);
    let out = tokio::time::timeout(PREFLIGHT_TIMEOUT, cmd.output())
        .await
        .context("新版 Hub --version 预检超时")?
        .context("无法运行新版 Hub 进行预检")?;
    ensure!(
        out.status.success(),
        "新版 Hub --version 预检失败（退出码 {:?}）",
        out.status.code()
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    ensure!(
        stdout.contains(expected_version),
        "新版 Hub 版本号不匹配：期望包含 {expected_version}，实际输出 {:?}",
        stdout.trim()
    );
    Ok(())
}

fn promote_staged(stage_dir: &Path, target_dir: &Path) -> Result<()> {
    let backup = target_dir.with_file_name(format!(
        ".backup-{}-{}",
        target_dir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("hub"),
        uuid::Uuid::new_v4()
    ));
    let had_existing = target_dir.exists();
    if had_existing {
        fs::rename(target_dir, &backup).context("cannot back up existing version dir")?;
    }
    if let Err(err) = fs::rename(stage_dir, target_dir) {
        if had_existing {
            let _ = fs::rename(&backup, target_dir);
        }
        return Err(err).context("cannot move staged Hub binary into place");
    }
    if had_existing {
        let _ = fs::remove_dir_all(&backup);
    }
    Ok(())
}

fn prune_old_versions(bin_root: &Path, keep_new: &str, keep_current: &str) {
    let Ok(entries) = fs::read_dir(bin_root) else {
        return;
    };
    let mut versions: Vec<(SemVer, String, PathBuf)> = Vec::new();
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let Some(name) = path.file_name().and_then(|n| n.to_str()).map(str::to_owned) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        if let Some(sv) = parse_semver(&name) {
            versions.push((sv, name, path));
        }
    }
    versions.sort_by(|a, b| b.0.cmp(&a.0));
    for (_, name, path) in versions.into_iter().skip(KEEP_LOCAL_VERSIONS) {
        if name == keep_new || name == keep_current {
            continue;
        }
        let _ = fs::remove_dir_all(path);
    }
}

fn spawn_handoff(home: &Path, target_exe: &Path, target_version: &str) -> Result<()> {
    let current_exe = std::env::current_exe().ok();
    let mut cmd = std::process::Command::new(target_exe);
    cmd.args(["hub", "handoff", "--wait-pid", &std::process::id().to_string()]);
    cmd.args(["--target-version", target_version]);
    if let Some(fallback) = current_exe {
        cmd.arg("--fallback-exe").arg(fallback);
    }
    cmd.env(HOME_ENV, home)
        .env_remove(HUB_HOME_ENV)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    detach_handoff(&mut cmd);
    cmd.spawn().context("无法启动新版 Hub 切换进程")?;
    Ok(())
}

#[cfg(windows)]
fn detach_handoff(cmd: &mut std::process::Command) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    const DETACHED_PROCESS: u32 = 0x0000_0008;
    cmd.creation_flags(CREATE_NO_WINDOW | CREATE_NEW_PROCESS_GROUP | DETACHED_PROCESS);
}

#[cfg(unix)]
fn detach_handoff(cmd: &mut std::process::Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct SemVer {
    major: u64,
    minor: u64,
    patch: u64,
    /// `true` for final release, `false` for prerelease so `0.3.29` > `0.3.29-rc.1`.
    stable: bool,
    pre: String,
}

fn parse_semver(raw: &str) -> Option<SemVer> {
    let trimmed = raw.trim().strip_prefix('v').unwrap_or(raw.trim());
    let without_build = trimmed.split('+').next()?;
    let (core, pre) = match without_build.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (without_build, None),
    };
    let mut parts = core.split('.');
    let major = parts.next()?.parse().ok()?;
    let minor = parts.next()?.parse().ok()?;
    let patch = parts.next()?.parse().ok()?;
    if parts.next().is_some() {
        return None;
    }
    Some(SemVer {
        major,
        minor,
        patch,
        stable: pre.is_none(),
        pre: pre.unwrap_or_default().to_owned(),
    })
}

pub fn is_newer_version(current: &str, candidate: &str) -> Result<bool, CoreError> {
    let cur = parse_semver(current)
        .ok_or_else(|| CoreError::Conflict(format!("invalid current version {current:?}")))?;
    let next = parse_semver(candidate)
        .ok_or_else(|| CoreError::Conflict(format!("invalid release version {candidate:?}")))?;
    Ok(next > cur)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Router, routing::get};
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use crossagents_store_sqlite::SqliteStore;
    use ed25519_compact::{KeyPair, Seed};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn update_retries_transient_gateway_errors_and_redacts_urls() {
        use std::sync::atomic::{AtomicUsize, Ordering};
        let hits = Arc::new(AtomicUsize::new(0));
        let count = hits.clone();
        let router = Router::new().route(
            "/",
            get(move || {
                let n = count.fetch_add(1, Ordering::SeqCst);
                async move {
                    if n == 0 {
                        axum::http::StatusCode::BAD_GATEWAY
                    } else {
                        axum::http::StatusCode::OK
                    }
                }
            }),
        );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = Url::parse(&format!(
            "http://{}/?token=private",
            listener.local_addr().unwrap()
        ))
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        let client = reqwest::Client::builder().no_proxy().build().unwrap();
        assert!(
            request_update(&client, &url)
                .await
                .unwrap()
                .status()
                .is_success()
        );
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        server.abort();
        let _ = server.await;
        let err = request_update(&client, &url).await.unwrap_err();
        let detail = format!("{err:#}");
        assert!(detail.contains("127.0.0.1") && !detail.contains("private"));
    }

    fn test_keypair() -> (String, [u8; 8], KeyPair) {
        let kp = KeyPair::from_seed(Seed::new([7u8; 32]));
        let key_id = [0x11, 0x22, 0x33, 0x44, 0x55, 0x66, 0x77, 0x88];
        let mut raw_pub = Vec::with_capacity(42);
        raw_pub.extend_from_slice(b"Ed");
        raw_pub.extend_from_slice(&key_id);
        raw_pub.extend_from_slice(kp.pk.as_ref());
        (STANDARD.encode(raw_pub), key_id, kp)
    }

    fn sign_minisign(kp: &KeyPair, key_id: [u8; 8], msg: &[u8]) -> String {
        let digest = blake2b_simd::blake2b(msg);
        let sig = kp.sk.sign(digest.as_bytes(), None);
        let mut blob = Vec::with_capacity(74);
        blob.extend_from_slice(b"ED");
        blob.extend_from_slice(&key_id);
        blob.extend_from_slice(sig.as_ref());
        let trusted = "test";
        let mut global_msg = Vec::new();
        global_msg.extend_from_slice(sig.as_ref());
        global_msg.extend_from_slice(trusted.as_bytes());
        let global_sig = kp.sk.sign(&global_msg, None);
        format!(
            "untrusted comment: test\n{}\ntrusted comment: {}\n{}\n",
            STANDARD.encode(blob),
            trusted,
            STANDARD.encode(global_sig.as_ref()),
        )
    }

    #[test]
    fn semver_ordering_handles_prerelease_and_v_prefix() {
        assert!(is_newer_version("0.3.28", "0.3.29").unwrap());
        assert!(is_newer_version("0.3.28", "v0.4.0").unwrap());
        assert!(is_newer_version("0.3.29-rc.1", "0.3.29").unwrap());
        assert!(!is_newer_version("0.3.29", "0.3.29").unwrap());
        assert!(!is_newer_version("0.3.29", "0.3.28").unwrap());
    }

    #[tokio::test]
    async fn signed_check_and_apply_verifies_hash_stages_binary_and_invokes_handoff() {
        let dir = tempfile::tempdir().unwrap();
        let (pubkey, key_id, kp) = test_keypair();
        let payload = b"fake-crossagents-hub-binary-0.3.29".to_vec();
        let payload_hash = crate::vendor_source::sha256_hex(&payload);
        let payload_len = payload.len() as u64;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let manifest_json = serde_json::to_vec(&serde_json::json!({
            "schema": 1,
            "version": "0.3.29",
            "pub_date": "2026-12-03T00:00:00Z",
            "notes": "Remote hub upgrade test",
            "platforms": {
                current_platform(): {
                    "url": format!("http://{addr}/crossagents-hub-0.3.29"),
                    "sha256": payload_hash,
                    "size": payload_len
                }
            }
        }))
        .unwrap();
        let sig_text = sign_minisign(&kp, key_id, &manifest_json);

        let m = manifest_json.clone();
        let s = sig_text.clone();
        let b = payload.clone();
        let app = Router::new()
            .route("/hub-latest.json", get(move || {
                let m = m.clone();
                async move { m }
            }))
            .route("/hub-latest.json.sig", get(move || {
                let s = s.clone();
                async move { s }
            }))
            .route("/crossagents-hub-0.3.29", get(move || {
                let b = b.clone();
                async move { b }
            }));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let store = Arc::new(SqliteStore::open_in_memory().await.unwrap());
        let bus = Arc::new(EventBus::new(store));
        let handoff_called = Arc::new(Mutex::new(None::<(PathBuf, String)>));
        let hook_slot = Arc::clone(&handoff_called);
        let updater = Arc::new(
            HubUpdater::new(
                dir.path().to_path_buf(),
                bus,
                CancellationToken::new(),
                Arc::new(AtomicBool::new(false)),
            )
            .with_test_config(
                format!("http://{addr}/hub-latest.json"),
                pubkey,
                "0.3.28".into(),
                Arc::new(move |exe, ver| {
                    *hook_slot.lock().unwrap() = Some((exe.to_path_buf(), ver.to_owned()));
                    Ok(())
                }),
            ),
        );

        let checked = updater.check().await.unwrap();
        assert_eq!(checked.phase, HubUpdatePhase::Available);
        assert_eq!(checked.available_version.as_deref(), Some("0.3.29"));
        assert!(checked.platform_supported);
        assert!(checked.can_apply);

        let applying = updater.start_apply().await.unwrap();
        assert_eq!(applying.phase, HubUpdatePhase::Downloading);

        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if updater.status().phase == HubUpdatePhase::Restarting
                && handoff_called.lock().unwrap().is_some()
            {
                break;
            }
            assert!(
                Instant::now() < deadline,
                "timed out waiting for Restarting + handoff: {:?}",
                updater.status()
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        let (staged, ver) = handoff_called
            .lock()
            .unwrap()
            .clone()
            .expect("handoff hook invoked");
        assert_eq!(ver, "0.3.29");
        assert_eq!(fs::read(&staged).unwrap(), payload);
    }

    #[tokio::test]
    async fn tampered_manifest_signature_is_rejected() {
        let dir = tempfile::tempdir().unwrap();
        let (pubkey, key_id, kp) = test_keypair();
        let orig = b"{\"schema\":1,\"version\":\"0.3.29\",\"platforms\":{}}";
        let sig_text = sign_minisign(&kp, key_id, orig);
        let tampered = b"{\"schema\":1,\"version\":\"0.9.99\",\"platforms\":{}}".to_vec();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new()
            .route("/hub-latest.json", get(move || {
                let t = tampered.clone();
                async move { t }
            }))
            .route("/hub-latest.json.sig", get(move || {
                let s = sig_text.clone();
                async move { s }
            }));
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let store = Arc::new(SqliteStore::open_in_memory().await.unwrap());
        let bus = Arc::new(EventBus::new(store));
        let updater = HubUpdater::new(
            dir.path().to_path_buf(),
            bus,
            CancellationToken::new(),
            Arc::new(AtomicBool::new(false)),
        )
        .with_test_config(
            format!("http://{addr}/hub-latest.json"),
            pubkey,
            "0.3.28".into(),
            Arc::new(|_, _| Ok(())),
        );

        let checked = updater.check().await.unwrap();
        assert_eq!(checked.phase, HubUpdatePhase::Error);
        assert!(checked.error.as_deref().unwrap_or("").contains("签名"));
        assert!(!checked.can_apply);
    }
}
