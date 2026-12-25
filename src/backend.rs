//! Background coordination between the egui window and the HTTP server.
//!
//! A small actor task owns the lifecycle (start, scan, serve, rescan, stop).
//! All long operations run in child tasks or `spawn_blocking`, so the actor
//! always stays responsive to Stop and to window updates. The UI only ever
//! takes a short-lived mutex to read the latest `ViewState` snapshot.

use crate::api;
use crate::core::Core;
use crate::library::ScanResult;
use crate::net::{
    bind_error_message, detect_network, with_builtin_tailscale, AccessMode, NetworkInfo,
};
use crate::settings::{data_dir, local_data_dir, AppSettings};
use crate::tailscale::{
    builtin_tailscale_ip, is_tailscale_login_url, open_auth_url, TailscaleControl,
    TailscaleService, TailscaleStatus,
};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio::task::{JoinHandle, JoinSet};
use tokio_util::sync::CancellationToken;

/// Coarse lifecycle phase. The visible status also depends on scanning, the
/// pairing state and active streams (see `Backend::status`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Stopped,
    Running,
    Error,
}

/// The complete window status required by the specification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ServerStatus {
    Stopped,
    Scanning,
    WaitingForPhone,
    Paired,
    Streaming,
    Error,
}

impl ServerStatus {
    pub fn label(self) -> &'static str {
        match self {
            Self::Stopped => "Stopped",
            Self::Scanning => "Scanning",
            Self::WaitingForPhone => "Waiting for phone",
            Self::Paired => "Paired",
            Self::Streaming => "Streaming",
            Self::Error => "Error",
        }
    }
}

/// Snapshot shared with the UI thread.
#[derive(Debug, Clone)]
pub struct ViewState {
    pub phase: Phase,
    /// True during the initial scan and during a Rescan.
    pub scanning: bool,
    pub folder: Option<PathBuf>,
    pub port: u16,
    /// Last clear error message (startup failure, port in use, folder missing...).
    pub error: Option<String>,
    pub network: NetworkInfo,
    pub access_mode: AccessMode,
    /// True after the user explicitly clicked a network mode, so refreshes do
    /// not override their choice with the "Anywhere when Tailscale is present"
    /// default.
    pub mode_explicit: bool,
    /// Addresses to which the current server instance is bound (plus the
    /// built-in Tailscale address, which is served through the helper).
    pub bound_addrs: Vec<Ipv4Addr>,
    /// Whether the built-in Tailscale node is switched on.
    pub tailscale_enabled: bool,
    /// Latest built-in Tailscale node status.
    pub tailscale: TailscaleStatus,
    /// Error from the loopback forwarder used by built-in Tailscale.
    pub tailscale_bridge_error: Option<String>,
    /// Error opening the Tailscale sign-in page in the browser.
    pub tailscale_open_error: Option<String>,
}

impl ViewState {
    /// Whether a mode can currently be selected (its address exists, and while
    /// running it is one of the bound interfaces).
    pub fn mode_available(&self, mode: AccessMode) -> bool {
        let Some(ip) = self.network.ip_for(mode) else {
            return false;
        };
        self.bound_addrs.is_empty() || self.bound_addrs.contains(&ip)
    }

    /// Address advertised in the window and encoded in the QR code.
    pub fn advertised_ip(&self) -> Option<Ipv4Addr> {
        self.network.ip_for(self.access_mode)
    }
}

/// Commands sent from the window to the actor.
#[derive(Debug)]
enum Command {
    SetFolder(PathBuf),
    SetPort(u16),
    RefreshNetwork,
    Start,
    Stop,
    Rescan,
    RemovePhone,
    RemoveDevice(u64),
    ClearError,
    SetBuiltinTailscale(bool),
    TailscaleSignIn,
    TailscaleSignOut,
    Shutdown,
}

/// Events sent from worker tasks back to the actor.
enum Event {
    ScanDone {
        generation: u64,
        result: Result<ScanResult, String>,
        listeners: Vec<TcpListener>,
    },
    ServerEnded {
        generation: u64,
        error: String,
    },
    RescanDone {
        generation: u64,
        result: Result<ScanResult, String>,
    },
    TailscaleChanged,
    TailnetBridgeEnded {
        id: u64,
        error: String,
    },
    AddedListenerEnded {
        generation: u64,
        ip: Ipv4Addr,
    },
}

/// How often a running server checks whether a new network address appeared.
const NETWORK_CHECK: Duration = Duration::from_secs(10);

fn choose_mode(current: AccessMode, explicit: bool, network: &NetworkInfo) -> AccessMode {
    if explicit && network.ip_for(current).is_some() {
        current
    } else {
        network.default_mode()
    }
}

/// Callback used to wake the UI thread when background state changes. The
/// window passes a closure around `egui::Context::request_repaint`; keeping it
/// as a plain closure means the server library does not depend on egui.
pub type RepaintFn = Arc<dyn Fn() + Send + Sync>;

/// Handle to the background actor. Cheap to keep in the eframe app struct.
pub struct Backend {
    core: Arc<Core>,
    view: Arc<Mutex<ViewState>>,
    commands: mpsc::UnboundedSender<Command>,
    runtime: Option<Runtime>,
    repaint: Option<RepaintFn>,
    tailscale: Arc<dyn TailscaleControl>,
}

impl Backend {
    pub fn new(core: Arc<Core>, repaint: Option<RepaintFn>) -> Self {
        let tailscale: Arc<dyn TailscaleControl> = Arc::new(TailscaleService::new_in(
            &data_dir(),
            &local_data_dir(),
        ));
        Self::create(core, repaint, None, tailscale, true)
    }

    /// Construct a backend with a fixed set of network addresses instead of
    /// detecting them from the operating system. Used by integration tests to
    /// exercise the real listener lifecycle deterministically.
    pub fn new_with_network(
        core: Arc<Core>,
        repaint: Option<RepaintFn>,
        network: NetworkInfo,
    ) -> Self {
        let tailscale: Arc<dyn TailscaleControl> = Arc::new(TailscaleService::new_in(
            &data_dir(),
            &local_data_dir(),
        ));
        Self::create(core, repaint, Some(network), tailscale, false)
    }

    /// Test hook: use a fixed network and a fake built-in Tailscale service so
    /// the address switching and loopback forwarder can be tested without a
    /// real Tailscale account.
    #[doc(hidden)]
    pub fn new_with_network_and_tailscale(
        core: Arc<Core>,
        repaint: Option<RepaintFn>,
        network: NetworkInfo,
        tailscale: Arc<dyn TailscaleControl>,
    ) -> Self {
        Self::create(core, repaint, Some(network), tailscale, false)
    }

    fn create(
        core: Arc<Core>,
        repaint: Option<RepaintFn>,
        pinned_network: Option<NetworkInfo>,
        tailscale: Arc<dyn TailscaleControl>,
        allow_open_browser: bool,
    ) -> Self {
        let settings: AppSettings = core.settings_snapshot();
        let network = pinned_network
            .clone()
            .unwrap_or_else(detect_network);
        let access_mode = network.default_mode();
        let view = Arc::new(Mutex::new(ViewState {
            phase: Phase::Stopped,
            scanning: false,
            folder: settings.folder.clone(),
            port: settings.port,
            error: None,
            network,
            access_mode,
            mode_explicit: false,
            bound_addrs: Vec::new(),
            tailscale_enabled: settings.builtin_tailscale,
            tailscale: tailscale.snapshot(),
            tailscale_bridge_error: None,
            tailscale_open_error: None,
        }));

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            // Tag reading, cover decoding and Tailscale helper calls all use
            // blocking threads; a burst must not stall scans or requests.
            .max_blocking_threads(32)
            .thread_name("hometunes-net")
            .enable_all()
            .build()
            .expect("failed to start the HomeTunes network runtime");

        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let actor_core = core.clone();
        let actor_view = view.clone();
        let actor_repaint = repaint.clone();
        let initial_network = pinned_network
            .clone()
            .unwrap_or_else(detect_network);
        let actor_tailscale = tailscale.clone();
        runtime.spawn(async move {
            run_actor(
                command_rx,
                actor_core,
                actor_view,
                actor_repaint,
                initial_network,
                pinned_network,
                actor_tailscale,
                allow_open_browser,
            )
            .await;
        });

        Self {
            core,
            view,
            commands: command_tx,
            runtime: Some(runtime),
            repaint,
            tailscale,
        }
    }

    pub fn core(&self) -> &Arc<Core> {
        &self.core
    }

    fn notify(&self) {
        if let Some(repaint) = &self.repaint {
            repaint();
        }
    }

    fn send(&self, command: Command) {
        let _ = self.commands.send(command);
        self.notify();
    }

    pub fn snapshot(&self) -> ViewState {
        self.view
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    /// Current status shown in the window.
    pub fn status(&self) -> ServerStatus {
        let view = self.snapshot();
        if view.phase == Phase::Error {
            return ServerStatus::Error;
        }
        if view.scanning {
            return ServerStatus::Scanning;
        }
        if view.phase == Phase::Stopped {
            return ServerStatus::Stopped;
        }
        if self.core.active_streams() > 0 {
            ServerStatus::Streaming
        } else if self.core.is_paired() {
            ServerStatus::Paired
        } else {
            ServerStatus::WaitingForPhone
        }
    }

    // ------------------------------------------------------------------
    // Window actions. None of these block the UI thread.
    // ------------------------------------------------------------------

    pub fn set_folder(&self, folder: PathBuf) {
        self.send(Command::SetFolder(folder));
    }

    pub fn set_port(&self, port: u16) {
        self.send(Command::SetPort(port));
    }

    pub fn refresh_network(&self) {
        self.send(Command::RefreshNetwork);
    }

    pub fn start(&self) {
        self.send(Command::Start);
    }

    pub fn stop(&self) {
        self.send(Command::Stop);
    }

    pub fn rescan(&self) {
        self.send(Command::Rescan);
    }

    pub fn remove_phone(&self) {
        self.send(Command::RemovePhone);
    }

    /// Remove one paired phone by id, leaving any other paired phone alone.
    pub fn remove_device(&self, id: u64) {
        self.send(Command::RemoveDevice(id));
    }

    /// Dismiss the error banner without disturbing a running server. When the
    /// server is stopped in an error state, this returns it to `Stopped`.
    pub fn clear_error(&self) {
        self.send(Command::ClearError);
    }

    /// Turn the built-in Tailscale node on or off (persisted in settings).
    pub fn set_builtin_tailscale(&self, enabled: bool) {
        self.send(Command::SetBuiltinTailscale(enabled));
    }

    /// Start the built-in node (if needed) and open Tailscale's browser login.
    pub fn tailscale_sign_in(&self) {
        self.send(Command::TailscaleSignIn);
    }

    /// Stop the built-in node, forget its identity, and turn the switch off.
    pub fn tailscale_sign_out(&self) {
        self.send(Command::TailscaleSignOut);
    }

    /// Selecting a mode only changes which address/QR is advertised; the
    /// server listens on both LAN and Tailscale addresses whenever available.
    pub fn set_access_mode(&self, mode: AccessMode) {
        {
            let mut view = self
                .view
                .lock()
                .unwrap_or_else(PoisonError::into_inner);
            if !view.mode_available(mode) {
                return;
            }
            view.access_mode = mode;
            view.mode_explicit = true;
        }
        self.notify();
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        // Close the helper's stdin and make sure it exits with the app.
        self.tailscale.shutdown();
        if let Some(runtime) = self.runtime.take() {
            // Never block window shutdown on a long scan or a sleeping keep-alive.
            runtime.shutdown_background();
        }
    }
}

// ----------------------------------------------------------------------
// Actor
// ----------------------------------------------------------------------

struct TailnetBridge {
    id: u64,
    public_port: u16,
    token: CancellationToken,
    task: JoinHandle<()>,
}

struct Actor {
    core: Arc<Core>,
    view: Arc<Mutex<ViewState>>,
    repaint: Option<RepaintFn>,
    events: mpsc::UnboundedSender<Event>,
    generation: u64,
    token: Option<CancellationToken>,
    running: bool,
    rescanning: bool,
    pinned_network: Option<NetworkInfo>,
    /// Addresses discovered on the operating system (or pinned by a test).
    system_network: NetworkInfo,
    /// Addresses bound directly at Start (system adapters only).
    direct_addrs: Vec<Ipv4Addr>,
    /// True once the library scan finished and the HTTP listeners are serving.
    serving: bool,
    tailscale: Arc<dyn TailscaleControl>,
    allow_open_browser: bool,
    tailscale_enabled: bool,
    tailscale_login_requested: bool,
    last_opened_auth_url: String,
    tailnet_bridge: Option<TailnetBridge>,
    next_bridge_id: u64,
}

#[allow(clippy::too_many_arguments)]
async fn run_actor(
    mut commands: mpsc::UnboundedReceiver<Command>,
    core: Arc<Core>,
    view: Arc<Mutex<ViewState>>,
    repaint: Option<RepaintFn>,
    initial_network: NetworkInfo,
    pinned_network: Option<NetworkInfo>,
    tailscale: Arc<dyn TailscaleControl>,
    allow_open_browser: bool,
) {
    let (events, mut event_rx) = mpsc::unbounded_channel();
    let notifier_events = events.clone();
    tailscale.set_notifier(Arc::new(move || {
        let _ = notifier_events.send(Event::TailscaleChanged);
    }));
    let tailscale_enabled = core.builtin_tailscale_enabled();
    let mut actor = Actor {
        core,
        view,
        repaint,
        events,
        generation: 0,
        token: None,
        running: false,
        rescanning: false,
        pinned_network,
        system_network: initial_network,
        direct_addrs: Vec::new(),
        serving: false,
        tailscale: tailscale.clone(),
        allow_open_browser,
        tailscale_enabled,
        tailscale_login_requested: false,
        last_opened_auth_url: String::new(),
        tailnet_bridge: None,
        next_bridge_id: 0,
    };

    if actor.tailscale_enabled {
        actor.start_tailscale_service();
        actor.refresh_tailscale_view();
    } else {
        actor.refresh_tailscale_view();
    }

    let mut network_check = tokio::time::interval_at(
        tokio::time::Instant::now() + NETWORK_CHECK,
        NETWORK_CHECK,
    );
    // If the laptop slept, check once when it wakes instead of a burst.
    network_check.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            biased;
            command = commands.recv() => {
                match command {
                    Some(Command::Shutdown) | None => {
                        actor.cancel_work();
                        tokio::task::block_in_place(|| actor.tailscale.shutdown());
                        break;
                    }
                    Some(command) => actor.handle_command(command).await,
                }
            }
            event = event_rx.recv() => {
                match event {
                    Some(event) => actor.handle_event(event).await,
                    None => break,
                }
            }
            _ = network_check.tick(), if actor.serving => {
                actor.follow_network().await;
            }
        }
    }
}

impl Actor {
    fn network(&self) -> NetworkInfo {
        self.pinned_network
            .clone()
            .unwrap_or_else(detect_network)
    }

    fn builtin_ip(&self) -> Option<Ipv4Addr> {
        if !self.tailscale_enabled {
            return None;
        }
        builtin_tailscale_ip(&self.tailscale.snapshot())
    }

    fn effective_network(&self) -> NetworkInfo {
        with_builtin_tailscale(&self.system_network, self.builtin_ip())
    }

    fn bound_addrs_now(&self) -> Vec<Ipv4Addr> {
        let mut out = self.direct_addrs.clone();
        if let Some(ip) = self.builtin_ip() {
            if !out.contains(&ip) {
                out.push(ip);
            }
        }
        out
    }

    fn edit_view(&self, edit: impl FnOnce(&mut ViewState)) {
        {
            let mut view = self.view.lock().unwrap_or_else(PoisonError::into_inner);
            edit(&mut view);
        }
        if let Some(repaint) = &self.repaint {
            repaint();
        }
    }

    fn refresh_repaint(&self) {
        if let Some(repaint) = &self.repaint {
            repaint();
        }
    }

    fn cancel_work(&mut self) {
        if let Some(token) = self.token.take() {
            token.cancel();
        }
        self.running = false;
        self.rescanning = false;
        self.serving = false;
        self.direct_addrs.clear();
        self.stop_bridge(true);
    }

    fn enter_error(&mut self, message: String) {
        self.cancel_work();
        self.edit_view(|view| {
            view.phase = Phase::Error;
            view.scanning = false;
            view.error = Some(message);
            view.bound_addrs.clear();
        });
    }

    /// Apply the latest built-in Tailscale snapshot to the window state and
    /// recompute which address is advertised (falling back to the system
    /// Tailscale adapter when the built-in node is off or not connected).
    fn refresh_tailscale_view(&mut self) {
        let status = self.tailscale.snapshot();
        let builtin_ip = if self.tailscale_enabled {
            builtin_tailscale_ip(&status)
        } else {
            None
        };
        let effective = with_builtin_tailscale(&self.system_network, builtin_ip);
        let running = self.running;
        let bound = self.bound_addrs_now();
        let enabled = self.tailscale_enabled;
        let listener_ready = status.listener_ready && status.listener_port == self.core.port();
        let listener_error = status.listener_error.trim().to_owned();
        self.edit_view(|view| {
            view.tailscale_enabled = enabled;
            view.tailscale = status;
            let mode = choose_mode(view.access_mode, view.mode_explicit, &effective);
            view.network = effective;
            view.access_mode = mode;
            if listener_ready {
                view.tailscale_bridge_error = None;
            } else if !listener_error.is_empty() {
                view.tailscale_bridge_error = Some(listener_error);
            }
            if running {
                view.bound_addrs = bound;
            }
        });
        self.maybe_open_login();
    }

    /// Open Tailscale's login page once for each new URL, and only after the
    /// user asked to enable or sign in (never spontaneously at launch).
    fn maybe_open_login(&mut self) {
        let status = self.tailscale.snapshot();
        if status.is_connected() {
            self.tailscale_login_requested = false;
            self.last_opened_auth_url.clear();
            return;
        }
        if !self.tailscale_enabled
            || !self.tailscale_login_requested
            || !matches!(status.state.as_str(), "NeedsLogin" | "NeedsMachineAuth")
        {
            return;
        }
        let url = status.auth_url.trim().to_owned();
        if url.is_empty()
            || url == self.last_opened_auth_url
            || !is_tailscale_login_url(&url)
        {
            return;
        }
        self.last_opened_auth_url = url.clone();
        if !self.allow_open_browser {
            return;
        }
        let result = open_auth_url(&url);
        self.edit_view(|view| {
            view.tailscale_open_error = match &result {
                Ok(()) => None,
                Err(message) => Some(message.clone()),
            };
        });
    }

    /// Ask the helper to start the node. Failures from the helper are already
    /// recorded in its status; transport failures are recorded in the snapshot.
    fn start_tailscale_service(&mut self) {
        // Helper calls wait for the Go process; keep them off the async workers.
        let _ = tokio::task::block_in_place(|| self.tailscale.start());
        let status = self.tailscale.snapshot();
        self.edit_view(|view| view.tailscale = status);
    }

    fn stop_bridge(&mut self, clear_listener: bool) {
        if let Some(bridge) = self.tailnet_bridge.take() {
            bridge.token.cancel();
            bridge.task.abort();
            if clear_listener {
                let _ = tokio::task::block_in_place(|| self.tailscale.clear_listener());
            }
        } else if clear_listener && self.tailscale_enabled {
            // A listener may still be desired from before a failed start.
            let _ = tokio::task::block_in_place(|| self.tailscale.clear_listener());
        }
    }

    /// Keep the random loopback upstream listener and the helper's tailnet
    /// listener in sync with the public port while the server is serving.
    async fn ensure_bridge(&mut self) {
        if !self.serving || !self.tailscale_enabled {
            self.stop_bridge(true);
            return;
        }
        let public_port = self.core.port();
        if let Some(existing) = self.tailnet_bridge.as_ref() {
            if existing.public_port == public_port {
                return;
            }
        }
        self.stop_bridge(true);

        let listener = match TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).await {
            Ok(listener) => listener,
            Err(error) => {
                self.edit_view(|view| {
                    view.tailscale_bridge_error = Some(format!(
                        "Could not open the built-in Tailscale forwarder: {error}"
                    ));
                });
                return;
            }
        };
        let upstream_port = match listener.local_addr() {
            Ok(address) => address.port(),
            Err(error) => {
                self.edit_view(|view| {
                    view.tailscale_bridge_error = Some(format!(
                        "Could not read the built-in Tailscale forwarder port: {error}"
                    ));
                });
                return;
            }
        };

        self.next_bridge_id = self.next_bridge_id.wrapping_add(1);
        let id = self.next_bridge_id;
        let token = CancellationToken::new();
        let serve_token = token.clone();
        let events = self.events.clone();
        let app = api::router(self.core.clone());
        let task = tokio::spawn(async move {
            let result = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(serve_token.clone().cancelled_owned())
            .await;
            if !serve_token.is_cancelled() {
                let error = match result {
                    Ok(()) => "Built-in Tailscale forwarder stopped unexpectedly.".to_owned(),
                    Err(error) => format!("Built-in Tailscale forwarder stopped: {error}"),
                };
                let _ = events.send(Event::TailnetBridgeEnded { id, error });
            }
        });
        self.tailnet_bridge = Some(TailnetBridge {
            id,
            public_port,
            token,
            task,
        });

        let result = tokio::task::block_in_place(|| self.tailscale.set_listener(public_port, upstream_port));
        let status = self.tailscale.snapshot();
        let error = match result {
            Ok(settled) => {
                let listener_error = settled.listener_error.clone();
                self.edit_view(|view| {
                    view.tailscale = status;
                    view.tailscale_bridge_error =
                        (!listener_error.trim().is_empty()).then_some(listener_error);
                });
                return;
            }
            Err(message) => Some(message),
        };
        self.edit_view(|view| {
            view.tailscale = status;
            view.tailscale_bridge_error = error;
        });
    }

    async fn handle_command(&mut self, command: Command) {
        match command {
            Command::SetFolder(folder) => self.command_set_folder(folder),
            Command::SetPort(port) => self.command_set_port(port),
            Command::RefreshNetwork => self.command_refresh_network(),
            Command::Start => self.command_start().await,
            Command::Stop => {
                // Also clears an Error state.
                self.cancel_work();
                self.edit_view(|view| {
                    view.phase = Phase::Stopped;
                    view.scanning = false;
                    view.error = None;
                    view.bound_addrs.clear();
                });
            }
            Command::Rescan => self.command_rescan(),
            Command::RemovePhone => match self.core.remove_phone() {
                Ok(()) => self.refresh_repaint(),
                Err(message) => self.edit_view(|view| view.error = Some(message)),
            },
            Command::RemoveDevice(id) => match self.core.remove_device(id) {
                Ok(()) => self.refresh_repaint(),
                Err(message) => self.edit_view(|view| view.error = Some(message)),
            },
            Command::ClearError => self.clear_error(),
            Command::SetBuiltinTailscale(enabled) => {
                self.command_set_builtin_tailscale(enabled).await
            }
            Command::TailscaleSignIn => self.command_tailscale_sign_in().await,
            Command::TailscaleSignOut => self.command_tailscale_sign_out().await,
            Command::Shutdown => self.cancel_work(),
        }
    }

    fn clear_error(&mut self) {
        if self.running {
            self.edit_view(|view| view.error = None);
            return;
        }
        self.edit_view(|view| {
            if view.phase == Phase::Error {
                view.phase = Phase::Stopped;
            }
            view.scanning = false;
            view.error = None;
            view.bound_addrs.clear();
        });
    }

    async fn command_set_builtin_tailscale(&mut self, enabled: bool) {
        if enabled == self.tailscale_enabled {
            return;
        }
        if let Err(message) = self.core.set_builtin_tailscale(enabled) {
            self.edit_view(|view| view.error = Some(message));
            return;
        }
        self.tailscale_enabled = enabled;
        if enabled {
            self.tailscale_login_requested = true;
            self.last_opened_auth_url.clear();
            self.edit_view(|view| {
                view.tailscale_open_error = None;
                view.tailscale_bridge_error = None;
            });
            self.start_tailscale_service();
            self.refresh_tailscale_view();
            self.ensure_bridge().await;
        } else {
            self.tailscale_login_requested = false;
            self.last_opened_auth_url.clear();
            self.stop_bridge(true);
            let _ = tokio::task::block_in_place(|| self.tailscale.stop());
            self.edit_view(|view| {
                view.tailscale_open_error = None;
                view.tailscale_bridge_error = None;
            });
            self.refresh_tailscale_view();
        }
    }

    async fn command_tailscale_sign_in(&mut self) {
        if !self.tailscale_enabled {
            if let Err(message) = self.core.set_builtin_tailscale(true) {
                self.edit_view(|view| view.error = Some(message));
                return;
            }
            self.tailscale_enabled = true;
            self.edit_view(|view| {
                view.tailscale_open_error = None;
                view.tailscale_bridge_error = None;
            });
        }
        self.tailscale_login_requested = true;
        self.last_opened_auth_url.clear();
        // Always ask the helper for a fresh snapshot. If it is already running
        // this is a no-op on the Go side and immediately returns the current
        // `NeedsLogin` status and login URL, so Sign in never relies on a
        // status event that may have been missed.
        self.start_tailscale_service();
        self.refresh_tailscale_view();
        self.ensure_bridge().await;
    }

    async fn command_tailscale_sign_out(&mut self) {
        self.tailscale_enabled = false;
        if let Err(message) = self.core.set_builtin_tailscale(false) {
            self.edit_view(|view| view.error = Some(message));
        }
        self.tailscale_login_requested = false;
        self.last_opened_auth_url.clear();
        self.stop_bridge(true);
        let _ = tokio::task::block_in_place(|| self.tailscale.sign_out());
        self.edit_view(|view| {
            view.tailscale_open_error = None;
            view.tailscale_bridge_error = None;
        });
        self.refresh_tailscale_view();
    }

    fn command_set_folder(&mut self, folder: PathBuf) {
        if self.running {
            return;
        }
        let changed = self.core.folder().as_deref() != Some(folder.as_path());
        match self.core.set_folder(Some(folder.clone())) {
            Ok(()) => {
                if changed {
                    self.core.reset_library();
                }
                self.edit_view(|view| {
                    view.folder = Some(folder);
                    view.phase = Phase::Stopped;
                    view.error = None;
                    view.bound_addrs.clear();
                });
            }
            Err(message) => self.edit_view(|view| view.error = Some(message)),
        }
    }

    fn command_set_port(&mut self, port: u16) {
        if self.running {
            return;
        }
        match self.core.set_port(port) {
            Ok(()) => self.edit_view(|view| {
                view.port = port;
                if view.phase == Phase::Error && view.bound_addrs.is_empty() {
                    view.phase = Phase::Stopped;
                    view.error = None;
                }
            }),
            Err(message) => self.edit_view(|view| view.error = Some(message)),
        }
    }

    fn command_refresh_network(&mut self) {
        if self.running {
            return;
        }
        self.system_network = self.network();
        let network = self.effective_network();
        self.edit_view(|view| {
            let mode = choose_mode(view.access_mode, view.mode_explicit, &network);
            view.network = network;
            view.access_mode = mode;
            view.bound_addrs.clear();
            if view.phase == Phase::Error {
                view.phase = Phase::Stopped;
                view.error = None;
            }
        });
    }

    async fn command_start(&mut self) {
        if self.running {
            return;
        }

        let Some(folder) = self.core.folder() else {
            self.enter_error("Choose a music folder first.".to_owned());
            return;
        };
        if !folder.is_dir() {
            self.enter_error(format!(
                "Music folder not found: {}. Choose the folder again.",
                folder.display()
            ));
            return;
        }

        self.system_network = self.network();
        let builtin_ip = self.builtin_ip();
        let network = with_builtin_tailscale(&self.system_network, builtin_ip);
        let port = self.core.port();
        // Only real OS interfaces are bound directly. The built-in Tailscale
        // address is served through the helper's tailnet listener.
        let addrs = self.system_network.listen_addrs();

        // Show freshly detected network info and choose the advertised mode.
        let mode = {
            let current = {
                let view = self.view.lock().unwrap_or_else(PoisonError::into_inner);
                (view.access_mode, view.mode_explicit)
            };
            choose_mode(current.0, current.1, &network)
        };

        if port == 0 {
            self.enter_error("Port must be between 1 and 65535.".to_owned());
            return;
        }
        if addrs.is_empty() && builtin_ip.is_none() {
            let message = if self.tailscale_enabled {
                "No network connection found. Connect to Wi-Fi, sign in to built-in Tailscale, then press Start again."
            } else {
                "No network connection found. Connect to Wi-Fi, or install and start Tailscale, then press Start again."
            };
            self.cancel_work();
            self.edit_view(|view| {
                view.network = network;
                view.access_mode = mode;
                view.phase = Phase::Error;
                view.scanning = false;
                view.error = Some(message.to_owned());
                view.bound_addrs.clear();
            });
            return;
        }

        let mut listeners = Vec::with_capacity(addrs.len());
        for addr in &addrs {
            match TcpListener::bind(SocketAddr::from((*addr, port))).await {
                Ok(listener) => listeners.push(listener),
                Err(error) => {
                    let message = bind_error_message(*addr, port, &error);
                    self.cancel_work();
                    self.edit_view(|view| {
                        view.network = network;
                        view.access_mode = mode;
                        view.phase = Phase::Error;
                        view.scanning = false;
                        view.error = Some(message);
                        view.bound_addrs.clear();
                    });
                    return;
                }
            }
        }

        // Stop any previous token even though `running` was false.
        if let Some(token) = self.token.take() {
            token.cancel();
        }
        self.generation = self.generation.wrapping_add(1);
        let generation = self.generation;
        let token = CancellationToken::new();
        self.token = Some(token.clone());
        self.running = true;
        self.rescanning = false;
        self.serving = false;
        self.direct_addrs = addrs;
        let bound_addrs = self.bound_addrs_now();

        self.edit_view(|view| {
            view.phase = Phase::Running;
            view.scanning = true;
            view.error = None;
            view.network = network;
            view.access_mode = mode;
            view.bound_addrs = bound_addrs;
        });

        let events = self.events.clone();
        let scan_root = folder;
        let core = self.core.clone();
        tokio::spawn(async move {
            let scan_core = core.clone();
            let scan_task = tokio::task::spawn_blocking(move || scan_core.scan(&scan_root));
            let result = tokio::select! {
                _ = token.cancelled() => {
                    // Dropping `listeners` here releases the bound port at once.
                    return;
                }
                joined = scan_task => match joined {
                    Ok(result) => result,
                    Err(error) => Err(format!("Scanning failed unexpectedly: {error}")),
                },
            };
            if token.is_cancelled() {
                return;
            }
            let _ = events.send(Event::ScanDone {
                generation,
                result,
                listeners,
            });
        });
    }

    fn command_rescan(&mut self) {
        if !self.running || self.rescanning {
            return;
        }
        {
            let view = self.view.lock().unwrap_or_else(PoisonError::into_inner);
            if view.scanning {
                return;
            }
        }
        let Some(folder) = self.core.folder() else {
            self.edit_view(|view| view.error = Some("Choose a music folder first.".to_owned()));
            return;
        };
        if !folder.is_dir() {
            self.edit_view(|view| {
                view.error = Some(format!(
                    "Music folder not found: {}. Choose the folder again.",
                    folder.display()
                ));
            });
            return;
        }
        let Some(token) = self.token.clone() else {
            return;
        };

        let generation = self.generation;
        self.rescanning = true;
        self.edit_view(|view| {
            view.scanning = true;
            view.error = None;
        });

        let events = self.events.clone();
        let core = self.core.clone();
        tokio::spawn(async move {
            let scan_task = tokio::task::spawn_blocking(move || core.scan(&folder));
            let result = tokio::select! {
                _ = token.cancelled() => return,
                joined = scan_task => match joined {
                    Ok(result) => result,
                    Err(error) => Err(format!("Scanning failed unexpectedly: {error}")),
                },
            };
            if token.is_cancelled() {
                return;
            }
            let _ = events.send(Event::RescanDone { generation, result });
        });
    }

    async fn handle_event(&mut self, event: Event) {
        match event {
            Event::ScanDone {
                generation,
                result,
                listeners,
            } => {
                if generation != self.generation || !self.running {
                    // Stale scan: dropping the event drops the listeners.
                    return;
                }
                match result {
                    Ok(scan) => {
                        self.core.replace_library(scan);
                        self.serving = true;
                        self.edit_view(|view| {
                            view.phase = Phase::Running;
                            view.scanning = false;
                            view.error = None;
                            view.bound_addrs = self.bound_addrs_now();
                        });

                        let Some(token) = self.token.clone() else {
                            return;
                        };
                        if !listeners.is_empty() {
                            let core = self.core.clone();
                            let events = self.events.clone();
                            tokio::spawn(async move {
                                let result = serve_listeners(listeners, core, token.clone()).await;
                                if !token.is_cancelled() {
                                    let error = result.err().unwrap_or_else(|| {
                                        "The server stopped unexpectedly.".to_owned()
                                    });
                                    let _ = events.send(Event::ServerEnded { generation, error });
                                }
                            });
                        }
                        // With built-in Tailscale on, also serve the HTTP API on
                        // the random loopback port the helper forwards tailnet
                        // connections to (even when the node is still connecting).
                        self.ensure_bridge().await;
                    }
                    Err(message) => self.enter_error(message),
                }
            }
            Event::ServerEnded { generation, error } => {
                if generation == self.generation && self.running {
                    self.enter_error(error);
                }
            }
            Event::RescanDone { generation, result } => {
                if generation != self.generation || !self.running || !self.rescanning {
                    return;
                }
                self.rescanning = false;
                match result {
                    Ok(scan) => {
                        self.core.replace_library(scan);
                        self.edit_view(|view| {
                            view.scanning = false;
                            view.error = None;
                        });
                    }
                    Err(message) => self.edit_view(|view| {
                        view.scanning = false;
                        view.error = Some(message);
                    }),
                }
            }
            Event::TailscaleChanged => {
                self.refresh_tailscale_view();
                self.ensure_bridge().await;
            }
            Event::TailnetBridgeEnded { id, error } => {
                if self.tailnet_bridge.as_ref().map(|bridge| bridge.id) == Some(id) {
                    self.tailnet_bridge = None;
                    let _ = tokio::task::block_in_place(|| self.tailscale.clear_listener());
                    self.edit_view(|view| {
                        view.tailscale_bridge_error = Some(error);
                    });
                }
            }
            Event::AddedListenerEnded { generation, ip } => {
                if generation == self.generation && self.running {
                    self.direct_addrs.retain(|addr| *addr != ip);
                    let bound = self.bound_addrs_now();
                    self.edit_view(|view| view.bound_addrs = bound);
                }
            }
        }
    }

    /// Pick up a LAN address that appeared after Start (for example Wi-Fi
    /// reconnecting) and bind only addresses that are not already listening.
    async fn follow_network(&mut self) {
        if self.pinned_network.is_some() || !self.running || !self.serving {
            return;
        }
        let network = detect_network();
        if network == self.system_network {
            return;
        }
        self.system_network = network;
        let builtin_ip = self.builtin_ip();
        let effective = with_builtin_tailscale(&self.system_network, builtin_ip);
        let bound = self.bound_addrs_now();
        self.edit_view(|view| {
            let mode = choose_mode(view.access_mode, view.mode_explicit, &effective);
            view.network = effective;
            view.access_mode = mode;
            view.bound_addrs = bound;
        });

        let Some(token) = self.token.clone() else {
            return;
        };
        let generation = self.generation;
        let port = self.core.port();
        for ip in new_addrs(&self.direct_addrs, &self.system_network) {
            let Ok(listener) = TcpListener::bind(SocketAddr::from((ip, port))).await else {
                // The address may be going away again; the next check retries.
                continue;
            };
            self.direct_addrs.push(ip);
            let core = self.core.clone();
            let events = self.events.clone();
            let shutdown = token.clone();
            tokio::spawn(async move {
                let app = api::router(core);
                let result = axum::serve(
                    listener,
                    app.into_make_service_with_connect_info::<SocketAddr>(),
                )
                .with_graceful_shutdown(shutdown.clone().cancelled_owned())
                .await;
                if !shutdown.is_cancelled() {
                    let _ = result;
                    let _ = events.send(Event::AddedListenerEnded { generation, ip });
                }
            });
        }
        let bound = self.bound_addrs_now();
        self.edit_view(|view| view.bound_addrs = bound);
    }
}

/// Addresses in `network` that are not already listening in `known`.
fn new_addrs(known: &[Ipv4Addr], network: &NetworkInfo) -> Vec<Ipv4Addr> {
    network
        .listen_addrs()
        .into_iter()
        .filter(|ip| !known.contains(ip))
        .collect()
}

/// Serve the same router on every bound listener until the token is cancelled
/// or an unexpected server error occurs.
async fn serve_listeners(
    listeners: Vec<TcpListener>,
    core: Arc<Core>,
    token: CancellationToken,
) -> Result<(), String> {
    let mut tasks = JoinSet::new();
    for listener in listeners {
        let local = listener
            .local_addr()
            .map(|address| address.to_string())
            .unwrap_or_else(|_| "unknown address".to_owned());
        let app = api::router(core.clone());
        let shutdown = token.clone();
        tasks.spawn(async move {
            axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(shutdown.cancelled_owned())
            .await
            .map_err(|error| format!("The server on {local} stopped: {error}"))
        });
    }

    if tasks.is_empty() {
        return Err("No listening addresses were available.".to_owned());
    }

    let outcome = tokio::select! {
        _ = token.cancelled() => Ok(()),
        joined = tasks.join_next() => {
            token.cancel();
            match joined {
                Some(Ok(Ok(()))) => Err("The server stopped unexpectedly.".to_owned()),
                Some(Ok(Err(error))) => Err(error),
                Some(Err(error)) => Err(format!("A server task failed: {error}")),
                None => Err("The server stopped unexpectedly.".to_owned()),
            }
        }
    };

    // Do not wait for keep-alive connections or slow downloads to finish when
    // the user presses Stop: abort listener tasks immediately.
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_new_addresses_are_bound() {
        let lan = Ipv4Addr::new(192, 168, 1, 5);
        let tailscale = Ipv4Addr::new(100, 64, 0, 2);
        let network = NetworkInfo {
            lan_ip: Some(lan),
            tailscale_ip: Some(tailscale),
        };
        // The address we started on is not bound a second time.
        assert_eq!(new_addrs(&[lan], &network), vec![tailscale]);
        assert!(new_addrs(&[lan, tailscale], &network).is_empty());
        assert_eq!(new_addrs(&[], &network), vec![lan, tailscale]);
    }
}

/// Small helper used by UI code that wants to describe a lockout countdown.
pub fn whole_seconds_remaining(remaining: Duration) -> u64 {
    let secs = remaining.as_secs();
    if remaining.subsec_nanos() > 0 {
        secs + 1
    } else {
        secs
    }
}
