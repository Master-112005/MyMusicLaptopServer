//! Built-in Tailscale for the Windows server.
//!
//! A small Go helper (`sidecar/`) embeds a userspace Tailscale node with
//! `tsnet`: no Tailscale app, Windows service, admin rights or VPN adapter is
//! needed. The helper accepts connections on the tailnet port and forwards
//! them byte-for-byte to the random loopback port where the Rust server serves
//! the HTTP API. The Rust side talks to the helper over line-delimited JSON on
//! stdin/stdout.
//!
//! Just like the phone app, the node is started with an empty auth key so
//! Tailscale produces a browser login URL, and the node identity lives in a
//! state directory that survives restarts until the user signs out.

use crate::net::is_tailscale_ipv4;
#[cfg(test)]
use crate::net::{with_builtin_tailscale, NetworkInfo};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

#[cfg(windows)]
use std::os::windows::process::CommandExt;

/// The helper is built from `sidecar/` and embedded so `HomeTunes.exe` stays a
/// single self-contained file.
const HELPER_BYTES: &[u8] = include_bytes!("../sidecar/bin/hometunes-tailscale.exe");
const HELPER_HOSTNAME: &str = "mymusic-windows";
const HELPER_DIR_NAME: &str = "bin";
const TAILSCALE_STATE_DIR_NAME: &str = "tailscale";

/// Snapshot shared between the helper reader thread and the window.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TailscaleStatus {
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub state: String,
    #[serde(default)]
    pub running: bool,
    #[serde(default)]
    pub connected: bool,
    #[serde(default)]
    pub signed_in: bool,
    #[serde(default)]
    pub auth_url: String,
    #[serde(default)]
    pub error: String,
    #[serde(default)]
    pub ips: Vec<String>,
    #[serde(default)]
    pub listener_ready: bool,
    #[serde(default)]
    pub listener_port: u16,
    #[serde(default)]
    pub listener_error: String,
    #[serde(default)]
    pub upstream_port: u16,
}

impl Default for TailscaleStatus {
    fn default() -> Self {
        Self {
            revision: 0,
            state: "Stopped".to_owned(),
            running: false,
            connected: false,
            signed_in: false,
            auth_url: String::new(),
            error: String::new(),
            ips: Vec::new(),
            listener_ready: false,
            listener_port: 0,
            listener_error: String::new(),
            upstream_port: 0,
        }
    }
}

impl TailscaleStatus {
    pub fn normalized(mut self) -> Self {
        if self.state.trim().is_empty() {
            self.state = "Stopped".to_owned();
        }
        if self.state == "Running" {
            self.connected = true;
        }
        if self.connected {
            self.auth_url.clear();
            self.error.clear();
        }
        self
    }

    pub fn is_connected(&self) -> bool {
        self.connected || self.state == "Running"
    }

    /// The node's Tailscale IPv4 address, only while it is connected and only
    /// from the CGNAT range 100.64.0.0/10.
    pub fn primary_tailscale_ip(&self) -> Option<Ipv4Addr> {
        if !self.is_connected() {
            return None;
        }
        self.ips
            .iter()
            .filter_map(|ip| ip.trim().parse::<Ipv4Addr>().ok())
            .find(|ip| is_tailscale_ipv4(*ip))
    }
}

/// Address to advertise for the built-in node, if it is connected.
pub fn builtin_tailscale_ip(status: &TailscaleStatus) -> Option<Ipv4Addr> {
    status.primary_tailscale_ip()
}

/// Only Tailscale's own HTTPS login pages may be handed to the browser. The
/// helper reports the URL; this check keeps a malformed or unexpected value
/// from being treated as something else by the shell.
pub fn is_tailscale_login_url(url: &str) -> bool {
    let url = url.trim();
    if url.len() > 2048 || url.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return false;
    }
    url.starts_with("https://login.tailscale.com/a/")
}

/// Open the Tailscale login URL in the user's default browser.
pub fn open_auth_url(url: &str) -> Result<(), String> {
    if !is_tailscale_login_url(url) {
        return Err("Tailscale did not provide a valid sign-in link.".to_owned());
    }
    #[cfg(windows)]
    {
        let mut command = Command::new("rundll32.exe");
        command
            .arg("url.dll,FileProtocolHandler")
            .arg(url.trim())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        command
            .spawn()
            .map(|_| ())
            .map_err(|error| format!("Could not open the Tailscale sign-in page: {error}"))
    }
    #[cfg(not(windows))]
    {
        let _ = url;
        Err("Opening the browser is only supported on Windows.".to_owned())
    }
}

/// Notifier invoked by a service when its status may have changed. The backend
/// uses it to wake its actor without the Tailscale module depending on it.
pub type Notifier = Arc<dyn Fn() + Send + Sync>;

/// Abstract control surface so the backend can be tested with a fake helper.
pub trait TailscaleControl: Send + Sync {
    fn snapshot(&self) -> TailscaleStatus;
    fn start(&self) -> Result<TailscaleStatus, String>;
    fn stop(&self) -> Result<TailscaleStatus, String>;
    fn sign_out(&self) -> Result<TailscaleStatus, String>;
    fn set_listener(&self, public_port: u16, upstream_port: u16) -> Result<TailscaleStatus, String>;
    fn clear_listener(&self) -> Result<TailscaleStatus, String>;
    fn record_error(&self, message: &str);
    fn set_notifier(&self, notifier: Notifier);
    fn shutdown(&self);
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct WireCommand {
    id: u64,
    command: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    public_port: Option<u16>,
    #[serde(skip_serializing_if = "Option::is_none")]
    upstream_port: Option<u16>,
}

#[derive(Deserialize)]
struct WireMessage {
    #[serde(default)]
    id: Option<u64>,
    #[serde(default)]
    ok: bool,
    #[serde(default)]
    error: String,
    #[serde(default)]
    #[allow(dead_code)]
    event: Option<String>,
    #[serde(default)]
    status: Option<TailscaleStatus>,
}

struct Process {
    generation: u64,
    child: Child,
    stdin: ChildStdin,
}

struct Inner {
    process: Option<Process>,
}

struct Pending {
    id: u64,
    result: Option<Result<TailscaleStatus, String>>,
}

struct Shared {
    state_dir: PathBuf,
    helper_dir: PathBuf,
    helper_override: Option<PathBuf>,
    status: Mutex<TailscaleStatus>,
    pending: Mutex<Option<Pending>>,
    pending_cv: Condvar,
    inner: Mutex<Inner>,
    call_lock: Mutex<()>,
    notifier: Mutex<Option<Notifier>>,
    next_id: AtomicU64,
    next_generation: AtomicU64,
    current_generation: AtomicU64,
}

/// Handle to the embedded Tailscale helper process.
#[derive(Clone)]
pub struct TailscaleService {
    shared: Arc<Shared>,
}

impl TailscaleService {
    /// Create a service whose node identity lives in `state_parent\tailscale`
    /// and whose unpacked helper lives in `helper_parent\bin`.
    pub fn new_in(state_parent: &Path, helper_parent: &Path) -> Self {
        Self::new_inner(state_parent, helper_parent, None)
    }

    /// Test hook: use a specific helper executable instead of the embedded one.
    pub fn new_with_helper(state_parent: &Path, helper_parent: &Path, helper: PathBuf) -> Self {
        Self::new_inner(state_parent, helper_parent, Some(helper))
    }

    fn new_inner(
        state_parent: &Path,
        helper_parent: &Path,
        helper_override: Option<PathBuf>,
    ) -> Self {
        let shared = Arc::new(Shared {
            state_dir: state_parent.join(TAILSCALE_STATE_DIR_NAME),
            helper_dir: helper_parent.join(HELPER_DIR_NAME),
            helper_override,
            status: Mutex::new(TailscaleStatus::default()),
            pending: Mutex::new(None),
            pending_cv: Condvar::new(),
            inner: Mutex::new(Inner { process: None }),
            call_lock: Mutex::new(()),
            notifier: Mutex::new(None),
            next_id: AtomicU64::new(0),
            next_generation: AtomicU64::new(0),
            current_generation: AtomicU64::new(0),
        });
        Self { shared }
    }

    fn ensure_helper(&self) -> Result<PathBuf, String> {
        if let Some(path) = &self.shared.helper_override {
            return Ok(path.clone());
        }
        fs::create_dir_all(&self.shared.helper_dir).map_err(|error| {
            format!("Could not create the built-in Tailscale helper folder: {error}")
        })?;
        let digest = Sha256::digest(HELPER_BYTES);
        let hash = hex::encode(&digest[..8]);
        let path = self
            .shared
            .helper_dir
            .join(format!("hometunes-tailscale-{hash}.exe"));
        if let Ok(meta) = fs::metadata(&path) {
            if meta.len() == HELPER_BYTES.len() as u64 {
                return Ok(path);
            }
        }
        let temp_path = self.shared.helper_dir.join(format!(
            ".hometunes-tailscale-{hash}-{}.tmp",
            std::process::id()
        ));
        fs::write(&temp_path, HELPER_BYTES).map_err(|error| {
            let _ = fs::remove_file(&temp_path);
            format!("Could not unpack the built-in Tailscale helper: {error}")
        })?;
        if let Err(error) = fs::rename(&temp_path, &path) {
            // Another copy of HomeTunes may have extracted the same helper.
            if fs::metadata(&path)
                .map(|meta| meta.len() == HELPER_BYTES.len() as u64)
                .unwrap_or(false)
            {
                let _ = fs::remove_file(&temp_path);
                return Ok(path);
            }
            let _ = fs::remove_file(&temp_path);
            return Err(format!("Could not install the built-in Tailscale helper: {error}"));
        }
        Ok(path)
    }

    fn ensure_process_locked(&self, inner: &mut Inner) -> Result<(), String> {
        if let Some(process) = inner.process.as_mut() {
            match process.child.try_wait() {
                Ok(None) => return Ok(()),
                _ => {
                    if let Some(mut old) = inner.process.take() {
                        let _ = old.child.wait();
                    }
                }
            }
        }

        let helper = self.ensure_helper()?;
        fs::create_dir_all(&self.shared.state_dir).map_err(|error| {
            format!("Could not create the Tailscale state folder: {error}")
        })?;
        let mut command = Command::new(&helper);
        command
            .arg("--state-dir")
            .arg(&self.shared.state_dir)
            .arg("--hostname")
            .arg(HELPER_HOSTNAME)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .env_remove("TS_AUTHKEY")
            .env_remove("TS_AUTH_KEY");
        #[cfg(windows)]
        command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW

        let mut child = command.spawn().map_err(|error| {
            format!("Could not start the built-in Tailscale helper: {error}")
        })?;
        let Some(stdin) = child.stdin.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("The built-in Tailscale helper has no input pipe.".to_owned());
        };
        let Some(stdout) = child.stdout.take() else {
            let _ = child.kill();
            let _ = child.wait();
            return Err("The built-in Tailscale helper has no output pipe.".to_owned());
        };

        let generation = self.shared.next_generation.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut status = self
                .shared
                .status
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *status = TailscaleStatus::default();
        }
        self.shared
            .current_generation
            .store(generation, Ordering::SeqCst);
        if let Err(error) = spawn_reader(self.shared.clone(), generation, stdout) {
            let _ = child.kill();
            let _ = child.wait();
            return Err(error);
        }
        inner.process = Some(Process {
            generation,
            child,
            stdin,
        });
        Ok(())
    }

    fn call_command(
        &self,
        command_name: &'static str,
        public_port: Option<u16>,
        upstream_port: Option<u16>,
    ) -> Result<TailscaleStatus, String> {
        let _call_guard = self
            .shared
            .call_lock
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let id = self.shared.next_id.fetch_add(1, Ordering::SeqCst) + 1;
        {
            let mut pending = self
                .shared
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *pending = Some(Pending { id, result: None });
        }

        let line = serde_json::to_string(&WireCommand {
            id,
            command: command_name,
            public_port,
            upstream_port,
        })
        .map_err(|error| format!("Could not encode a Tailscale command: {error}"))?;

        let write_result = (|| -> Result<(), String> {
            let mut inner = self
                .shared
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            self.ensure_process_locked(&mut inner)?;
            let process = inner
                .process
                .as_mut()
                .ok_or_else(|| "The built-in Tailscale helper is not running.".to_owned())?;
            match process
                .stdin
                .write_all(line.as_bytes())
                .and_then(|_| process.stdin.write_all(b"\n"))
                .and_then(|_| process.stdin.flush())
            {
                Ok(()) => Ok(()),
                Err(error) => {
                    if let Some(mut broken) = inner.process.take() {
                        let _ = broken.child.kill();
                        let _ = broken.child.wait();
                    }
                    Err(format!(
                        "Could not send a command to the built-in Tailscale helper: {error}"
                    ))
                }
            }
        })();

        if let Err(error) = write_result {
            let mut pending = self
                .shared
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *pending = None;
            drop(pending);
            self.record_error(&error);
            return Err(error);
        }

        let deadline = Instant::now() + timeout_for(command_name);
        let mut pending = self
            .shared
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        loop {
            if let Some(entry) = pending.as_ref() {
                if entry.id == id {
                    if let Some(result) = entry.result.clone() {
                        *pending = None;
                        return result;
                    }
                }
            }
            let now = Instant::now();
            if now >= deadline {
                *pending = None;
                drop(pending);
                let message = "Built-in Tailscale did not respond in time.".to_owned();
                self.record_error(&message);
                return Err(message);
            }
            let (guard, _) = self
                .shared
                .pending_cv
                .wait_timeout(pending, deadline.saturating_duration_since(now))
                .unwrap_or_else(PoisonError::into_inner);
            pending = guard;
        }
    }

    /// Start the embedded helper (if needed) and ask for its current status
    /// without starting the Tailscale node. Used by tests and diagnostics.
    pub fn query_status(&self) -> Result<TailscaleStatus, String> {
        self.call_command("status", None, None)
    }

    fn process_is_alive(&self) -> bool {
        let mut inner = self
            .shared
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(process) = inner.process.as_mut() {
            match process.child.try_wait() {
                Ok(None) => return true,
                _ => {
                    if let Some(mut old) = inner.process.take() {
                        let _ = old.child.wait();
                    }
                }
            }
        }
        false
    }
}

impl TailscaleControl for TailscaleService {
    fn snapshot(&self) -> TailscaleStatus {
        self.shared
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
            .normalized()
    }

    fn start(&self) -> Result<TailscaleStatus, String> {
        self.call_command("start", None, None)
    }

    fn stop(&self) -> Result<TailscaleStatus, String> {
        if !self.process_is_alive() {
            let mut status = self
                .shared
                .status
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let signed_in = status.signed_in;
            *status = TailscaleStatus::default();
            status.signed_in = signed_in;
            return Ok(status.clone());
        }
        self.call_command("stop", None, None)
    }

    fn sign_out(&self) -> Result<TailscaleStatus, String> {
        if !self.process_is_alive() {
            let _ = fs::remove_dir_all(&self.shared.state_dir);
            {
                let mut status = self
                    .shared
                    .status
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner);
                *status = TailscaleStatus::default();
            }
            notify(&self.shared);
            return Ok(self.snapshot());
        }
        self.call_command("signOut", None, None)
    }

    fn set_listener(&self, public_port: u16, upstream_port: u16) -> Result<TailscaleStatus, String> {
        if public_port == 0 || upstream_port == 0 {
            return Err("Tailscale listener ports must be between 1 and 65535.".to_owned());
        }
        self.call_command("setListener", Some(public_port), Some(upstream_port))
    }

    fn clear_listener(&self) -> Result<TailscaleStatus, String> {
        if !self.process_is_alive() {
            return Ok(self.snapshot());
        }
        self.call_command("clearListener", None, None)
    }

    fn record_error(&self, message: &str) {
        {
            let mut status = self
                .shared
                .status
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            let signed_in = status.signed_in;
            *status = TailscaleStatus {
                error: message.to_owned(),
                signed_in,
                ..TailscaleStatus::default()
            };
        }
        notify(&self.shared);
    }

    fn set_notifier(&self, notifier: Notifier) {
        *self
            .shared
            .notifier
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(notifier);
    }

    fn shutdown(&self) {
        // Bump the generation first so the old reader's EOF does not report an
        // error while the app is closing.
        self.shared.current_generation.fetch_add(1, Ordering::SeqCst);
        let process = {
            let mut inner = self
                .shared
                .inner
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            inner.process.take()
        };
        if let Some(Process {
            mut child, stdin, ..
        }) = process
        {
            // Closing stdin asks the helper to stop its node cleanly and exit.
            drop(stdin);
            let deadline = Instant::now() + Duration::from_millis(750);
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => break,
                    Ok(None) if Instant::now() < deadline => {
                        thread::sleep(Duration::from_millis(20))
                    }
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        break;
                    }
                }
            }
        }
        {
            let mut pending = self
                .shared
                .pending
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if let Some(entry) = pending.as_mut() {
                if entry.result.is_none() {
                    entry.result = Some(Err("Built-in Tailscale is shutting down.".to_owned()));
                    self.shared.pending_cv.notify_all();
                }
            }
        }
        {
            let mut status = self
                .shared
                .status
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            *status = TailscaleStatus::default();
        }
    }
}

fn timeout_for(command: &str) -> Duration {
    match command {
        "start" | "signOut" => Duration::from_secs(25),
        "stop" => Duration::from_secs(12),
        _ => Duration::from_secs(8),
    }
}

fn notify(shared: &Shared) {
    let notifier = shared
        .notifier
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .clone();
    if let Some(notify) = notifier {
        notify();
    }
}

fn spawn_reader(shared: Arc<Shared>, generation: u64, stdout: ChildStdout) -> Result<(), String> {
    thread::Builder::new()
        .name(format!("hometunes-tailscale-{generation}"))
        .spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = String::new();
            loop {
                line.clear();
                match reader.read_line(&mut line) {
                    Ok(0) => break,
                    Ok(_) => {
                        let trimmed = line.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if let Ok(message) = serde_json::from_str::<WireMessage>(trimmed) {
                            handle_message(&shared, generation, message);
                        }
                    }
                    Err(_) => break,
                }
            }
            handle_helper_exit(&shared, generation);
        })
        .map(|_| ())
        .map_err(|error| format!("Could not start the Tailscale status reader: {error}"))
}

fn handle_message(shared: &Arc<Shared>, generation: u64, message: WireMessage) {
    let mut changed = false;
    if let Some(status) = message.status.as_ref() {
        let normalized = status.clone().normalized();
        let mut current = shared
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if generation == shared.current_generation.load(Ordering::SeqCst)
            && normalized.revision >= current.revision
            && normalized != *current
        {
            *current = normalized;
            changed = true;
        }
    }

    if let Some(id) = message.id {
        let result = if message.ok {
            let offered = message.status.map(TailscaleStatus::normalized);
            Ok(offered.unwrap_or_else(|| {
                shared
                    .status
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone()
            }))
        } else if message.error.trim().is_empty() {
            Err("Tailscale request failed.".to_owned())
        } else {
            Err(message.error)
        };
        let mut pending = shared
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = pending.as_mut() {
            if entry.id == id && entry.result.is_none() {
                entry.result = Some(result);
                shared.pending_cv.notify_all();
            }
        }
    }

    if changed {
        notify(shared);
    }
}

fn handle_helper_exit(shared: &Arc<Shared>, generation: u64) {
    {
        let mut pending = shared
            .pending
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(entry) = pending.as_mut() {
            if entry.result.is_none() {
                entry.result = Some(Err(
                    "The built-in Tailscale helper exited unexpectedly.".to_owned()
                ));
                shared.pending_cv.notify_all();
            }
        }
    }

    let mut removed = false;
    {
        let mut inner = shared
            .inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let matches = inner
            .process
            .as_ref()
            .map(|process| process.generation == generation)
            .unwrap_or(false);
        if matches {
            if let Some(mut old) = inner.process.take() {
                let _ = old.child.wait();
            }
            removed = true;
        }
    }

    let mut status_changed = false;
    if generation == shared.current_generation.load(Ordering::SeqCst) {
        let mut current = shared
            .status
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        let signed_in = current.signed_in;
        let next = TailscaleStatus {
            signed_in,
            error: "The built-in Tailscale helper exited unexpectedly.".to_owned(),
            ..TailscaleStatus::default()
        };
        if *current != next {
            *current = next;
            status_changed = true;
        }
    }
    if removed || status_changed {
        notify(shared);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_normalizes_and_only_advertises_tailscale_ipv4_while_connected() {
        let mut status = TailscaleStatus {
            state: "Running".to_owned(),
            ips: vec![
                "fd7a:115c:a1e0::1".to_owned(),
                "192.168.1.5".to_owned(),
                "100.101.102.103".to_owned(),
            ],
            ..TailscaleStatus::default()
        };
        status = status.normalized();
        assert!(status.connected, "Running implies connected");
        assert_eq!(
            builtin_tailscale_ip(&status),
            Some(Ipv4Addr::new(100, 101, 102, 103))
        );

        // Not connected -> no advertised address, even with stale IPs.
        let offline = TailscaleStatus {
            state: "NeedsLogin".to_owned(),
            connected: false,
            ips: vec!["100.101.102.103".to_owned()],
            auth_url: "https://login.tailscale.com/a/example".to_owned(),
            ..TailscaleStatus::default()
        }
        .normalized();
        assert_eq!(builtin_tailscale_ip(&offline), None);

        // Out-of-range addresses are never used.
        let bogus = TailscaleStatus {
            state: "Running".to_owned(),
            ips: vec!["100.128.0.1".to_owned(), "8.8.8.8".to_owned()],
            ..TailscaleStatus::default()
        }
        .normalized();
        assert_eq!(builtin_tailscale_ip(&bogus), None);
    }

    #[test]
    fn wire_status_parses_the_helper_contract() {
        let json = r#"{
            "revision": 7,
            "state": "NeedsLogin",
            "running": true,
            "connected": false,
            "signedIn": false,
            "authUrl": "https://login.tailscale.com/a/abc",
            "error": "",
            "ips": [],
            "listenerReady": false,
            "listenerPort": 0,
            "listenerError": "",
            "upstreamPort": 45123
        }"#;
        let status: TailscaleStatus = serde_json::from_str(json).unwrap();
        assert_eq!(status.revision, 7);
        assert_eq!(status.state, "NeedsLogin");
        assert_eq!(status.auth_url, "https://login.tailscale.com/a/abc");
        assert_eq!(status.upstream_port, 45123);
        assert!(status.running);
        assert!(!status.connected);

        // Defaults make an old/partial status safe.
        let partial: TailscaleStatus = serde_json::from_str(r#"{"state":"Running","ips":["100.64.0.9"]}"#).unwrap();
        assert_eq!(partial.primary_tailscale_ip(), Some(Ipv4Addr::new(100, 64, 0, 9)));
    }

    #[test]
    fn only_tailscale_login_urls_are_opened() {
        assert!(is_tailscale_login_url(
            "https://login.tailscale.com/a/0123456789abcdef"
        ));
        for bad in [
            "",
            "http://login.tailscale.com/a/abc",
            "https://login.tailscale.com.evil.example/a/abc",
            "https://example.com/a/abc",
            "https://login.tailscale.com/a/abc def",
            "javascript:alert(1)",
            "file:///C:/Windows/System32/calc.exe",
        ] {
            assert!(!is_tailscale_login_url(bad), "expected {bad:?} to be rejected");
        }
    }

    #[cfg(windows)]
    #[test]
    fn embedded_helper_unpacks_and_answers_the_status_handshake() {
        let state = tempfile::tempdir().unwrap();
        let helper_dir = tempfile::tempdir().unwrap();
        let service = TailscaleService::new_in(state.path(), helper_dir.path());
        let status = service.query_status().expect("helper handshake");
        assert_eq!(status.state, "Stopped");
        assert!(!status.running);
        assert!(!status.connected);
        assert!(!status.signed_in);

        // The unpacked helper uses a content-hashed file name and only one
        // copy is needed across calls.
        let helper_folder = helper_dir.path().join(HELPER_DIR_NAME);
        let entries: Vec<_> = fs::read_dir(&helper_folder)
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert_eq!(entries.len(), 1);
        let name = entries[0].file_name().to_string_lossy().into_owned();
        assert!(name.starts_with("hometunes-tailscale-") && name.ends_with(".exe"));

        // Invalid listener ports are rejected without disturbing the helper.
        assert!(service.set_listener(0, 1234).is_err());
        assert!(service.set_listener(1234, 0).is_err());
        assert_eq!(
            service.query_status().expect("helper still answers").state,
            "Stopped"
        );

        service.shutdown();
        assert_eq!(service.snapshot(), TailscaleStatus::default());
    }

    #[test]
    fn builtin_network_switching_helper_is_consistent() {
        let system = NetworkInfo {
            lan_ip: Some(Ipv4Addr::new(10, 0, 0, 8)),
            tailscale_ip: None,
        };
        let builtin = Some(Ipv4Addr::new(100, 70, 80, 90));
        let effective = with_builtin_tailscale(&system, builtin);
        assert_eq!(effective.lan_ip, system.lan_ip);
        assert_eq!(effective.tailscale_ip, builtin);
        assert_eq!(with_builtin_tailscale(&system, None), system);
    }
}
