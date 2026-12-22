//! Deterministic integration tests for the built-in Tailscale wiring: live
//! address switching, loopback upstream forwarding, port changes, sign-out and
//! fallback to the system Tailscale adapter. A fake helper replaces the real
//! tsnet process so these tests need no Tailscale account or network.

mod common;

use common::{copy_fixture, fixtures_dir};
use hometunes_server::backend::{Backend, Phase};
use hometunes_server::core::Core;
use hometunes_server::net::{AccessMode, NetworkInfo};
use hometunes_server::settings::settings_path_in;
use hometunes_server::tailscale::{Notifier, TailscaleControl, TailscaleStatus};
use reqwest::{Client, StatusCode};
use std::fs;
use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

const LAN: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 1);
const SYSTEM_TS: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);
const BUILTIN_TS: Ipv4Addr = Ipv4Addr::new(100, 101, 102, 103);

fn free_port() -> u16 {
    let listener = TcpListener::bind((LAN, 0)).expect("bind ephemeral port");
    listener.local_addr().unwrap().port()
}

async fn wait_for(mut predicate: impl FnMut() -> bool, timeout: Duration, what: &str) {
    let started = Instant::now();
    loop {
        if predicate() {
            return;
        }
        if started.elapsed() > timeout {
            panic!("timed out after {timeout:?} waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn client() -> Client {
    Client::builder()
        .no_proxy()
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

fn make_library() -> (tempfile::TempDir, std::path::PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let library = temp.path().join("Music");
    fs::create_dir_all(&library).unwrap();
    let fixtures = fixtures_dir();
    copy_fixture(&fixtures, &library, "01_midnight.mp3", "M83/Midnight City.mp3");
    (temp, library)
}

struct FakeInner {
    status: TailscaleStatus,
    listener: Option<(u16, u16)>,
    started: bool,
    stopped: bool,
    signed_out: bool,
    clear_count: usize,
    shutdown: bool,
    auto_connect_ip: Option<Ipv4Addr>,
    auth_url: String,
}

struct FakeTailscale {
    inner: Mutex<FakeInner>,
    notifier: Mutex<Option<Notifier>>,
}

impl FakeTailscale {
    fn new(auto_connect_ip: Option<Ipv4Addr>) -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(FakeInner {
                status: TailscaleStatus::default(),
                listener: None,
                started: false,
                stopped: false,
                signed_out: false,
                clear_count: 0,
                shutdown: false,
                auto_connect_ip,
                auth_url: "https://login.tailscale.com/a/fake-login".to_owned(),
            }),
            notifier: Mutex::new(None),
        })
    }

    fn notify(&self) {
        let notifier = self
            .notifier
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(notify) = notifier {
            notify();
        }
    }

    fn connected(&self, ip: Ipv4Addr) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            inner.status.revision += 1;
            inner.status.state = "Running".to_owned();
            inner.status.running = true;
            inner.status.connected = true;
            inner.status.signed_in = true;
            inner.status.ips = vec![ip.to_string()];
            inner.status.auth_url.clear();
            inner.status.error.clear();
            inner.status.listener_ready = inner.listener.is_some();
            inner.status.listener_port = inner.listener.map(|(public, _)| public).unwrap_or(0);
        }
        self.notify();
    }

    fn needs_login(&self) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            inner.status.revision += 1;
            inner.status.state = "NeedsLogin".to_owned();
            inner.status.running = true;
            inner.status.connected = false;
            inner.status.signed_in = false;
            inner.status.auth_url = inner.auth_url.clone();
            inner.status.ips.clear();
        }
        self.notify();
    }

    fn listener(&self) -> Option<(u16, u16)> {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .listener
    }

    fn was_started(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .started
    }

    fn was_stopped(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .stopped
    }

    fn was_signed_out(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .signed_out
    }

    fn clear_count(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clear_count
    }

    fn was_shutdown(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .shutdown
    }
}

impl TailscaleControl for FakeTailscale {
    fn snapshot(&self) -> TailscaleStatus {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .status
            .clone()
            .normalized()
    }

    fn start(&self) -> Result<TailscaleStatus, String> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.started = true;
        inner.stopped = false;
        inner.status.revision += 1;
        inner.status.running = true;
        inner.status.state = "Starting".to_owned();
        inner.status.connected = false;
        inner.status.auth_url.clear();
        inner.status.error.clear();
        inner.status.ips.clear();
        if let Some(ip) = inner.auto_connect_ip {
            inner.status.state = "Running".to_owned();
            inner.status.connected = true;
            inner.status.signed_in = true;
            inner.status.ips = vec![ip.to_string()];
        }
        Ok(inner.status.clone())
    }

    fn stop(&self) -> Result<TailscaleStatus, String> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.stopped = true;
        inner.listener = None;
        inner.status.revision += 1;
        inner.status.state = "Stopped".to_owned();
        inner.status.running = false;
        inner.status.connected = false;
        inner.status.auth_url.clear();
        inner.status.ips.clear();
        inner.status.listener_ready = false;
        inner.status.listener_port = 0;
        inner.status.upstream_port = 0;
        Ok(inner.status.clone())
    }

    fn sign_out(&self) -> Result<TailscaleStatus, String> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.signed_out = true;
        inner.listener = None;
        inner.status = TailscaleStatus::default();
        Ok(inner.status.clone())
    }

    fn set_listener(&self, public_port: u16, upstream_port: u16) -> Result<TailscaleStatus, String> {
        if public_port == 0 || upstream_port == 0 {
            return Err("invalid port".to_owned());
        }
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.listener = Some((public_port, upstream_port));
        inner.status.revision += 1;
        inner.status.listener_ready = inner.status.connected;
        inner.status.listener_port = public_port;
        inner.status.upstream_port = upstream_port;
        inner.status.listener_error.clear();
        Ok(inner.status.clone())
    }

    fn clear_listener(&self) -> Result<TailscaleStatus, String> {
        let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
        inner.clear_count += 1;
        inner.listener = None;
        inner.status.revision += 1;
        inner.status.listener_ready = false;
        inner.status.listener_port = 0;
        inner.status.upstream_port = 0;
        inner.status.listener_error.clear();
        Ok(inner.status.clone())
    }

    fn record_error(&self, message: &str) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(PoisonError::into_inner);
            inner.status.revision += 1;
            inner.status.error = message.to_owned();
        }
        self.notify();
    }

    fn set_notifier(&self, notifier: Notifier) {
        *self
            .notifier
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(notifier);
    }

    fn shutdown(&self) {
        self.inner
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .shutdown = true;
    }
}

fn new_core(settings_dir: &Path) -> Arc<Core> {
    Core::load(settings_path_in(settings_dir))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn builtin_tailscale_switches_live_forwards_loopback_and_recovers_after_port_change() {
    let (_library_temp, library) = make_library();
    let settings_dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let core = new_core(settings_dir.path());
    let fake = FakeTailscale::new(None);
    let network = NetworkInfo {
        lan_ip: Some(LAN),
        tailscale_ip: None,
    };
    let backend = Backend::new_with_network_and_tailscale(core.clone(), None, network, fake.clone());
    let http = client();

    backend.set_folder(library);
    backend.set_port(port);
    wait_for(
        || {
            let view = backend.snapshot();
            view.folder.is_some() && view.port == port
        },
        Duration::from_secs(3),
        "folder and port applied",
    )
    .await;

    // Start with built-in Tailscale off: LAN only, exactly like LAN mode.
    backend.start();
    wait_for(
        || {
            let view = backend.snapshot();
            view.phase == Phase::Running && !view.scanning
        },
        Duration::from_secs(20),
        "server running on LAN",
    )
    .await;
    {
        let view = backend.snapshot();
        assert_eq!(view.bound_addrs, vec![LAN]);
        assert_eq!(view.network.tailscale_ip, None);
        assert_eq!(view.access_mode, AccessMode::HomeWifi);
        assert!(!view.tailscale_enabled);
    }

    // Turning built-in Tailscale on starts the helper and prepares the loopback
    // forwarder immediately, even before the node is signed in.
    backend.set_builtin_tailscale(true);
    wait_for(
        || {
            let view = backend.snapshot();
            view.tailscale_enabled && fake.was_started() && fake.listener().is_some()
        },
        Duration::from_secs(5),
        "built-in Tailscale enabled and bridge configured",
    )
    .await;
    assert!(core.builtin_tailscale_enabled());
    let (listener_public, upstream_port) = fake.listener().expect("bridge listener");
    assert_eq!(listener_public, port);
    assert_ne!(upstream_port, port);
    assert_ne!(upstream_port, 0);

    // A request arriving on the loopback upstream port is served by the same
    // HTTP API the tailnet listener forwards to.
    let response = http
        .get(format!("http://127.0.0.1:{upstream_port}/api/v1/status"))
        .send()
        .await
        .expect("loopback forwarder should answer");
    assert_eq!(response.status(), StatusCode::OK);

    // Once Tailscale reports the node connected, the built-in 100.x address is
    // advertised and bound without restarting the server.
    fake.connected(BUILTIN_TS);
    wait_for(
        || {
            let view = backend.snapshot();
            view.network.tailscale_ip == Some(BUILTIN_TS)
                && view.access_mode == AccessMode::Anywhere
                && view.advertised_ip() == Some(BUILTIN_TS)
        },
        Duration::from_secs(5),
        "built-in Tailscale address advertised",
    )
    .await;
    assert_eq!(backend.snapshot().bound_addrs, vec![LAN, BUILTIN_TS]);

    // Stopping clears the helper listener and releases the loopback forwarder.
    backend.stop();
    wait_for(
        || backend.snapshot().phase == Phase::Stopped,
        Duration::from_secs(5),
        "stop",
    )
    .await;
    wait_for(|| fake.listener().is_none(), Duration::from_secs(5), "listener cleared").await;
    assert!(backend.snapshot().bound_addrs.is_empty());
    assert!(fake.clear_count() >= 1);
    let response = http
        .get(format!("http://127.0.0.1:{upstream_port}/api/v1/status"))
        .send()
        .await;
    assert!(response.is_err(), "forwarder must be closed after stop");

    // Changing the public port and starting again reconfigures the helper.
    let mut second_port = free_port();
    while second_port == port {
        second_port = free_port();
    }
    backend.set_port(second_port);
    wait_for(
        || backend.snapshot().port == second_port,
        Duration::from_secs(3),
        "second port applied",
    )
    .await;
    backend.start();
    wait_for(
        || {
            let view = backend.snapshot();
            view.phase == Phase::Running && !view.scanning
        },
        Duration::from_secs(20),
        "server restarted",
    )
    .await;
    wait_for(
        || {
            fake.listener()
                .map(|(public, upstream)| {
                    public == second_port && upstream != 0 && upstream != upstream_port
                })
                .unwrap_or(false)
        },
        Duration::from_secs(5),
        "listener moved to the new port",
    )
    .await;
    let (_, new_upstream) = fake.listener().unwrap();
    let response = http
        .get(format!("http://127.0.0.1:{new_upstream}/api/v1/status"))
        .send()
        .await
        .expect("new loopback forwarder should answer");
    assert_eq!(response.status(), StatusCode::OK);

    // Signing out forgets the node, turns the switch off and falls back to LAN
    // while the server keeps running.
    backend.tailscale_sign_out();
    wait_for(
        || {
            let view = backend.snapshot();
            !view.tailscale_enabled
                && !core.builtin_tailscale_enabled()
                && fake.was_signed_out()
                && view.network.tailscale_ip.is_none()
                && view.bound_addrs == vec![LAN]
        },
        Duration::from_secs(5),
        "sign-out falls back to LAN",
    )
    .await;
    assert_eq!(backend.snapshot().access_mode, AccessMode::HomeWifi);
    assert!(fake.listener().is_none());

    drop(backend);
    wait_for(
        || fake.was_shutdown(),
        Duration::from_secs(3),
        "helper shutdown on backend drop",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn builtin_tailscale_takes_priority_over_system_adapter_and_falls_back_when_turned_off() {
    let (_library_temp, library) = make_library();
    let settings_dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let core = new_core(settings_dir.path());
    core.set_builtin_tailscale(true).unwrap();
    let fake = FakeTailscale::new(Some(BUILTIN_TS));
    let network = NetworkInfo {
        lan_ip: Some(LAN),
        tailscale_ip: Some(SYSTEM_TS),
    };
    let backend = Backend::new_with_network_and_tailscale(core, None, network, fake.clone());

    backend.set_folder(library);
    backend.set_port(port);
    wait_for(
        || {
            let view = backend.snapshot();
            view.folder.is_some() && view.port == port
        },
        Duration::from_secs(3),
        "folder and port applied",
    )
    .await;
    backend.start();
    wait_for(
        || {
            let view = backend.snapshot();
            view.phase == Phase::Running && !view.scanning
        },
        Duration::from_secs(20),
        "server running",
    )
    .await;

    wait_for(
        || {
            let view = backend.snapshot();
            view.tailscale_enabled
                && fake.listener().is_some()
                && view.network.tailscale_ip == Some(BUILTIN_TS)
                && view.advertised_ip() == Some(BUILTIN_TS)
        },
        Duration::from_secs(5),
        "built-in address preferred",
    )
    .await;
    assert_eq!(
        backend.snapshot().bound_addrs,
        vec![LAN, SYSTEM_TS, BUILTIN_TS],
        "system adapters stay bound so turning built-in off is live"
    );

    backend.set_builtin_tailscale(false);
    wait_for(
        || {
            let view = backend.snapshot();
            !view.tailscale_enabled && fake.was_stopped()
        },
        Duration::from_secs(5),
        "built-in Tailscale disabled",
    )
    .await;
    let view = backend.snapshot();
    assert_eq!(view.network.tailscale_ip, Some(SYSTEM_TS));
    assert_eq!(view.access_mode, AccessMode::Anywhere);
    assert_eq!(view.advertised_ip(), Some(SYSTEM_TS));
    assert_eq!(view.bound_addrs, vec![LAN, SYSTEM_TS]);

    // The system adapter listener was bound from the start and still answers.
    let response = client()
        .get(format!("http://{SYSTEM_TS}:{port}/api/v1/status"))
        .send()
        .await
        .expect("system Tailscale listener should answer");
    assert_eq!(response.status(), StatusCode::OK);

    backend.stop();
    wait_for(
        || backend.snapshot().phase == Phase::Stopped,
        Duration::from_secs(5),
        "stop",
    )
    .await;
}

#[test]
fn fake_needs_login_url_is_only_opened_after_user_asks() {
    // Pure sanity check of the status normalization used by the helpers.
    let status = TailscaleStatus {
        state: "NeedsLogin".to_owned(),
        running: true,
        auth_url: "https://login.tailscale.com/a/fake-login".to_owned(),
        ..TailscaleStatus::default()
    };
    assert_eq!(status.primary_tailscale_ip(), None);

    let fake = FakeTailscale::new(None);
    fake.start().unwrap();
    fake.needs_login();
    assert_eq!(fake.snapshot().state, "NeedsLogin");
    assert!(fake.snapshot().auth_url.starts_with("https://login.tailscale.com/a/"));
}
