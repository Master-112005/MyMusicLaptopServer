//! In-app updates for the Windows desktop app.
//!
//! The release workflow publishes `update.json`, the portable
//! `MyMusicServer.exe` and the NSIS installer to GitHub Releases. The app
//! checks `releases/latest/download/update.json`, downloads the new portable
//! exe into `%LOCALAPPDATA%\MyMusicServer\updates`, verifies its SHA-256 and
//! swaps it into place after the current process exits. The same idea mirrors
//! MyPlayer's auto updater: an automatic check a few seconds after startup,
//! manual checks from Settings, a download progress bar and a restart prompt.

use crate::settings::local_data_dir;
use futures_util::StreamExt;
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::io::AsyncWriteExt;

pub const UPDATE_URL: &str =
    "https://github.com/Master-112005/MyMusicLaptopServer/releases/latest/download/update.json";

#[derive(Clone, Debug)]
struct PendingUpdate {
    version: String,
    url: String,
    sha256: String,
    file: Option<PathBuf>,
}

#[derive(Clone, Debug)]
struct Status {
    state: &'static str,
    current_version: String,
    version: Option<String>,
    percent: f32,
    message: Option<String>,
}

impl Status {
    fn new(current_version: &str) -> Self {
        Self {
            state: "idle",
            current_version: current_version.to_owned(),
            version: None,
            percent: 0.0,
            message: None,
        }
    }

    fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "state": self.state,
            "currentVersion": self.current_version,
            "version": self.version,
            "percent": self.percent.round() as i64,
            "message": self.message,
        })
    }
}

struct RuntimeState {
    status: Status,
    pending: Option<PendingUpdate>,
}

struct UpdaterInner {
    client: reqwest::Client,
    update_url: String,
    enabled: bool,
    allow_insecure_http: bool,
    current_version: String,
    runtime: Mutex<RuntimeState>,
}

/// Shared handle used by the control server to report and drive updates.
#[derive(Clone)]
pub struct Updater {
    inner: Arc<UpdaterInner>,
}

impl Updater {
    pub fn new() -> Self {
        Self::build(UPDATE_URL, env!("CARGO_PKG_VERSION"), !cfg!(debug_assertions), false)
    }

    #[cfg(test)]
    fn for_test(update_url: &str, current_version: &str) -> Self {
        Self::build(update_url, current_version, true, true)
    }

    fn build(
        update_url: &str,
        current_version: &str,
        enabled: bool,
        allow_insecure_http: bool,
    ) -> Self {
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(15))
            .timeout(Duration::from_secs(300))
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            inner: Arc::new(UpdaterInner {
                client,
                update_url: update_url.to_owned(),
                enabled,
                allow_insecure_http,
                current_version: current_version.to_owned(),
                runtime: Mutex::new(RuntimeState {
                    status: Status::new(current_version),
                    pending: None,
                }),
            }),
        }
    }

    pub fn enabled(&self) -> bool {
        self.inner.enabled
    }

    pub fn status_json(&self) -> serde_json::Value {
        self.lock().status.to_json()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, RuntimeState> {
        self.inner.runtime.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Check the latest GitHub release. Manual checks surface errors in the
    /// Settings card; automatic startup checks stay quiet when offline.
    pub async fn check(&self, manual: bool) -> Result<(), String> {
        if !self.inner.enabled {
            if manual {
                let mut runtime = self.lock();
                runtime.status.state = "dev";
                runtime.status.version = Some(self.inner.current_version.clone());
                runtime.status.percent = 0.0;
                runtime.status.message =
                    Some("Updates are only available in the release build.".to_owned());
            }
            return Ok(());
        }

        {
            let mut runtime = self.lock();
            match runtime.status.state {
                "checking" | "downloading" | "ready" | "installing" => return Ok(()),
                _ => {}
            }
            runtime.status.state = "checking";
            runtime.status.version = None;
            runtime.status.percent = 0.0;
            runtime.status.message = None;
            runtime.pending = None;
        }

        let fetched = self.fetch_manifest().await;
        match fetched {
            Ok(manifest) => {
                let newer = is_newer(&manifest.version, &self.inner.current_version);
                let mut runtime = self.lock();
                runtime.status.percent = 0.0;
                runtime.status.message = None;
                if newer {
                    runtime.status.state = "available";
                    runtime.status.version = Some(manifest.version.clone());
                    runtime.pending = Some(PendingUpdate {
                        version: manifest.version,
                        url: manifest.exe_url,
                        sha256: manifest.sha256,
                        file: None,
                    });
                } else {
                    runtime.status.state = "current";
                    runtime.status.version = Some(self.inner.current_version.clone());
                    runtime.pending = None;
                }
                Ok(())
            }
            Err(error) => {
                let mut runtime = self.lock();
                runtime.status.percent = 0.0;
                if manual {
                    runtime.status.state = "error";
                    runtime.status.message = Some(
                        "Couldn't check for updates. Check your connection and try again."
                            .to_owned(),
                    );
                } else {
                    runtime.status.state = "idle";
                    runtime.status.message = None;
                }
                Err(error)
            }
        }
    }

    async fn fetch_manifest(&self) -> Result<Manifest, String> {
        let response = self
            .inner
            .client
            .get(&self.inner.update_url)
            .header(reqwest::header::USER_AGENT, format!("MyMusicServer/{}", self.inner.current_version))
            .header(reqwest::header::CACHE_CONTROL, "no-cache")
            .header(reqwest::header::ACCEPT, "application/json")
            .send()
            .await
            .map_err(|error| format!("Could not check for updates: {error}"))?;
        if !response.status().is_success() {
            return Err(format!("Update server returned HTTP {}.", response.status().as_u16()));
        }
        let manifest: Manifest = response
            .json()
            .await
            .map_err(|error| format!("Could not read the update manifest: {error}"))?;
        validate_manifest(manifest, self.inner.allow_insecure_http)
    }

    /// Start downloading the available update in the background. Progress is
    /// reported through [`Self::status_json`] and polled by the window.
    pub async fn start_download(&self) -> Result<(), String> {
        if !self.inner.enabled {
            return Err("Updates are only available in the release build.".to_owned());
        }
        let (version, url, sha256) = {
            let mut runtime = self.lock();
            match runtime.status.state {
                "downloading" | "ready" | "installing" => return Ok(()),
                "available" => {}
                _ => return Err("No update is available to download.".to_owned()),
            }
            let Some(pending) = runtime.pending.clone() else {
                return Err("No update is available to download.".to_owned());
            };
            runtime.status.state = "downloading";
            runtime.status.percent = 0.0;
            runtime.status.message = None;
            (pending.version, pending.url, pending.sha256)
        };

        let inner = self.inner.clone();
        tokio::spawn(async move {
            download_update(inner, version, url, sha256).await;
        });
        Ok(())
    }

    /// Spawn a helper that replaces this executable after the window closes.
    pub fn prepare_install(&self) -> Result<(), String> {
        let (source, version) = {
            let mut runtime = self.lock();
            if runtime.status.state != "ready" {
                return Err("No downloaded update is ready to install.".to_owned());
            }
            let Some(pending) = runtime.pending.clone() else {
                return Err("No downloaded update is ready to install.".to_owned());
            };
            let Some(file) = pending.file else {
                return Err("The downloaded update file is missing.".to_owned());
            };
            runtime.status.state = "installing";
            runtime.status.percent = 100.0;
            runtime.status.message = None;
            (file, pending.version)
        };

        if !source.is_file() {
            let mut runtime = self.lock();
            runtime.status.state = "error";
            runtime.status.message = Some("The downloaded update file is missing. Try again.".to_owned());
            return Err("The downloaded update file is missing.".to_owned());
        }
        let target = std::env::current_exe()
            .map_err(|error| format!("Could not find this executable: {error}"))?;
        let script_dir = local_data_dir().join("updates");
        let result = spawn_replace_script(&script_dir, &source, &target, &version);
        if let Err(error) = result {
            let mut runtime = self.lock();
            runtime.status.state = "ready";
            runtime.status.message = Some("Could not start the update helper. Try again.".to_owned());
            return Err(error);
        }
        Ok(())
    }
}

impl Default for Updater {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Clone, Deserialize)]
struct Manifest {
    version: String,
    #[serde(default, alias = "exeUrl")]
    exe_url: String,
    #[serde(default)]
    sha256: String,
}

async fn download_update(inner: Arc<UpdaterInner>, version: String, url: String, sha256: String) {
    let result = download_update_inner(&inner, &version, &url, &sha256).await;
    let mut runtime = inner.runtime.lock().unwrap_or_else(PoisonError::into_inner);
    match result {
        Ok(file) => {
            if let Some(pending) = runtime.pending.as_mut() {
                pending.file = Some(file);
            }
            runtime.status.state = "ready";
            runtime.status.version = Some(version);
            runtime.status.percent = 100.0;
            runtime.status.message = None;
        }
        Err(error) => {
            let has_pending = runtime.pending.is_some();
            runtime.status.state = if has_pending { "available" } else { "error" };
            runtime.status.percent = 0.0;
            runtime.status.message = Some(
                "Could not download the update. Check your connection and try again.".to_owned(),
            );
            let _ = error;
        }
    }
}

async fn download_update_inner(
    inner: &UpdaterInner,
    version: &str,
    url: &str,
    sha256: &str,
) -> Result<PathBuf, String> {
    let updates = local_data_dir().join("updates");
    tokio::fs::create_dir_all(&updates)
        .await
        .map_err(|error| format!("Could not create the updates folder: {error}"))?;
    let file_name = format!("MyMusicServer-{version}.exe");
    let destination = updates.join(&file_name);
    let part = updates.join(format!("{file_name}.part"));
    let _ = tokio::fs::remove_file(&part).await;
    let _ = tokio::fs::remove_file(&destination).await;

    let response = inner
        .client
        .get(url)
        .header(reqwest::header::USER_AGENT, format!("MyMusicServer/{}", inner.current_version))
        .send()
        .await
        .map_err(|error| format!("Could not download the update: {error}"))?;
    if !response.status().is_success() {
        return Err(format!("Update download returned HTTP {}.", response.status().as_u16()));
    }
    let total = response.content_length().unwrap_or(0);
    let mut file = tokio::fs::File::create(&part)
        .await
        .map_err(|error| format!("Could not create the update file: {error}"))?;
    let mut hasher = Sha256::new();
    let mut downloaded = 0u64;
    let mut last_percent = -1i64;
    let mut stream = response.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = chunk.map_err(|error| format!("Update download failed: {error}"))?;
        file.write_all(&chunk)
            .await
            .map_err(|error| format!("Could not write the update file: {error}"))?;
        hasher.update(&chunk);
        downloaded += chunk.len() as u64;
        let percent = if total > 0 {
            ((downloaded as f64 / total as f64) * 100.0).clamp(0.0, 100.0)
        } else {
            0.0
        };
        let rounded = percent.round() as i64;
        if rounded != last_percent {
            last_percent = rounded;
            let mut runtime = inner.runtime.lock().unwrap_or_else(PoisonError::into_inner);
            if runtime.status.state == "downloading" {
                runtime.status.percent = percent as f32;
            }
        }
    }
    file.flush()
        .await
        .map_err(|error| format!("Could not finish writing the update file: {error}"))?;
    drop(file);

    let digest = hex::encode(hasher.finalize());
    if !digest.eq_ignore_ascii_case(sha256) {
        let _ = tokio::fs::remove_file(&part).await;
        return Err("Downloaded update failed SHA-256 verification.".to_owned());
    }
    tokio::fs::rename(&part, &destination)
        .await
        .map_err(|error| format!("Could not save the update file: {error}"))?;
    Ok(destination)
}

/// Write a tiny PowerShell helper and start it hidden. It waits for this
/// process to exit, swaps the new exe into place (keeping a backup until the
/// copy succeeds) and starts the updated app.
fn spawn_replace_script(
    directory: &Path,
    source: &Path,
    target: &Path,
    version: &str,
) -> Result<(), String> {
    std::fs::create_dir_all(directory)
        .map_err(|error| format!("Could not prepare the update helper: {error}"))?;
    let script_path = directory.join("install-update.ps1");
    let pid = std::process::id();
    let script = format!(
        r#"$ErrorActionPreference = 'SilentlyContinue'
try {{ Wait-Process -Id {pid} -Timeout 30 }} catch {{}}
Start-Sleep -Milliseconds 500
$target = '{target}'
$source = '{source}'
$backup = "$target.old"
Remove-Item -LiteralPath $backup -Force
$done = $false
for ($i = 0; $i -lt 30; $i++) {{
  try {{
    if (Test-Path -LiteralPath $target) {{
      try {{ Move-Item -LiteralPath $target -Destination $backup -Force -ErrorAction Stop }} catch {{}}
    }}
    Copy-Item -LiteralPath $source -Destination $target -Force -ErrorAction Stop
    $done = $true
    break
  }} catch {{
    Start-Sleep -Milliseconds 400
  }}
}}
if ($done) {{
  Remove-Item -LiteralPath $backup -Force
  Start-Process -FilePath $target -WorkingDirectory (Split-Path -Parent $target)
}} else {{
  if (Test-Path -LiteralPath $backup) {{
    try {{ Move-Item -LiteralPath $backup -Destination $target -Force -ErrorAction Stop }} catch {{}}
  }}
  if (Test-Path -LiteralPath $target) {{
    Start-Process -FilePath $target -WorkingDirectory (Split-Path -Parent $target)
  }}
}}
"#,
        pid = pid,
        target = ps_quote(target),
        source = ps_quote(source),
    );
    let script_body = format!("$updateVersion = '{version}'\n{script}");
    let mut bytes = Vec::with_capacity(script_body.len() + 3);
    bytes.extend_from_slice(&[0xEF, 0xBB, 0xBF]);
    bytes.extend_from_slice(script_body.as_bytes());
    std::fs::write(&script_path, bytes)
        .map_err(|error| format!("Could not write the update helper: {error}"))?;

    let mut command = Command::new("powershell.exe");
    command
        .arg("-NoProfile")
        .arg("-NonInteractive")
        .arg("-ExecutionPolicy")
        .arg("Bypass")
        .arg("-WindowStyle")
        .arg("Hidden")
        .arg("-File")
        .arg(&script_path);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
        .spawn()
        .map_err(|error| format!("Could not start the update helper: {error}"))?;
    Ok(())
}

fn ps_quote(path: &Path) -> String {
    path.to_string_lossy().replace('\'', "''")
}

fn validate_manifest(mut manifest: Manifest, allow_insecure_http: bool) -> Result<Manifest, String> {
    manifest.version = manifest.version.trim().trim_start_matches(['v', 'V']).to_owned();
    manifest.exe_url = manifest.exe_url.trim().to_owned();
    manifest.sha256 = manifest.sha256.trim().to_ascii_lowercase();
    if manifest.version.is_empty() || parse_version(&manifest.version).is_none() {
        return Err("The update manifest has no valid version.".to_owned());
    }
    let secure_url = manifest.exe_url.starts_with("https://");
    if manifest.exe_url.is_empty()
        || !(secure_url || (allow_insecure_http && manifest.exe_url.starts_with("http://")))
    {
        return Err("The update manifest has no secure download URL.".to_owned());
    }
    if manifest.sha256.len() != 64
        || !manifest
            .sha256
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit())
    {
        return Err("The update manifest has no valid SHA-256 checksum.".to_owned());
    }
    Ok(manifest)
}

fn parse_version(text: &str) -> Option<Vec<u64>> {
    let trimmed = text.trim().trim_start_matches(['v', 'V']);
    let core = trimmed.split(['-', '+']).next()?;
    if core.is_empty() {
        return None;
    }
    let parts: Vec<u64> = core
        .split('.')
        .map(|part| part.parse::<u64>().ok())
        .collect::<Option<Vec<_>>>()?;
    if parts.is_empty() {
        None
    } else {
        Some(parts)
    }
}

fn is_newer(remote: &str, current: &str) -> bool {
    let (Some(remote), Some(current)) = (parse_version(remote), parse_version(current)) else {
        return false;
    };
    let length = remote.len().max(current.len());
    for index in 0..length {
        let remote_part = remote.get(index).copied().unwrap_or(0);
        let current_part = current.get(index).copied().unwrap_or(0);
        if remote_part != current_part {
            return remote_part > current_part;
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compares_versions_numerically() {
        assert!(is_newer("0.3.0", "0.2.0"));
        assert!(is_newer("v0.10.0", "0.9.9"));
        assert!(is_newer("1.0", "0.9.9"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("0.1.9", "0.2.0"));
        assert!(!is_newer("not-a-version", "0.2.0"));
    }

    #[test]
    fn parses_release_manifest() {
        let manifest: Manifest = serde_json::from_str(
            r#"{
                "version": "v0.3.0",
                "exeUrl": "https://example.test/MyMusicServer.exe",
                "sha256": "ABC123"
            }"#,
        )
        .unwrap();
        assert_eq!(manifest.version.trim_start_matches('v'), "0.3.0");
        assert_eq!(manifest.exe_url, "https://example.test/MyMusicServer.exe");
        assert_eq!(manifest.sha256, "ABC123");
    }

    #[test]
    fn debug_builds_report_dev_updates() {
        let updater = Updater::for_test(UPDATE_URL, "0.2.0");
        assert!(updater.enabled());
        let json = updater.status_json();
        assert_eq!(json["currentVersion"], "0.2.0");
        assert_eq!(json["state"], "idle");
    }

    #[test]
    fn update_manifest_validation_requires_version_https_and_checksum() {
        const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let valid: Manifest = serde_json::from_str(&format!(
            r#"{{"version":"v0.3.0","exeUrl":"https://example.test/app.exe","sha256":"{DIGEST}"}}"#
        ))
        .unwrap();
        let validated = validate_manifest(valid, false).unwrap();
        assert_eq!(validated.version, "0.3.0");
        assert_eq!(validated.sha256, DIGEST);

        let missing_fields: Manifest = serde_json::from_str(r#"{"version":""}"#).unwrap();
        assert!(validate_manifest(missing_fields, false).is_err());

        let insecure: Manifest = serde_json::from_str(&format!(
            r#"{{"version":"0.3.0","exeUrl":"http://example.test/app.exe","sha256":"{DIGEST}"}}"#
        ))
        .unwrap();
        assert!(validate_manifest(insecure.clone(), false).is_err());
        assert!(validate_manifest(insecure, true).is_ok());

        let no_checksum: Manifest =
            serde_json::from_str(r#"{"version":"0.3.0","exeUrl":"https://example.test/app.exe"}"#)
                .unwrap();
        assert!(validate_manifest(no_checksum, false).is_err());

        let bad_checksum: Manifest = serde_json::from_str(
            r#"{"version":"0.3.0","exeUrl":"https://example.test/app.exe","sha256":"abc123"}"#,
        )
        .unwrap();
        assert!(validate_manifest(bad_checksum, false).is_err());
    }

    #[tokio::test]
    async fn check_reads_release_manifest_and_updates_state() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        const DIGEST: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (mut socket, _) = listener.accept().await.unwrap();
                let mut request = [0u8; 2048];
                let _ = socket.read(&mut request).await;
                let body = format!(
                    r#"{{"version":"v0.3.0","exeUrl":"https://example.test/MyMusicServer-0.3.0.exe","sha256":"{DIGEST}"}}"#
                );
                let response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                    body.len(),
                    body
                );
                socket.write_all(response.as_bytes()).await.unwrap();
            }
        });

        let url = format!("http://{address}/update.json");
        let older = Updater::for_test(&url, "0.2.0");
        older.check(true).await.unwrap();
        let available = older.status_json();
        assert_eq!(available["state"], "available");
        assert_eq!(available["version"], "0.3.0");
        assert_eq!(available["currentVersion"], "0.2.0");

        let current = Updater::for_test(&url, "0.3.0");
        current.check(true).await.unwrap();
        let up_to_date = current.status_json();
        assert_eq!(up_to_date["state"], "current");
        assert_eq!(up_to_date["currentVersion"], "0.3.0");

        server.await.unwrap();
    }
}
