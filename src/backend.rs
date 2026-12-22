//! Background coordination between the egui window and the HTTP server.
//!
//! A small actor task owns the lifecycle (start, scan, serve, rescan, stop).
//! All long operations run in child tasks or `spawn_blocking`, so the actor
//! always stays responsive to Stop and to window updates. The UI only ever
//! takes a short-lived mutex to read the latest `ViewState` snapshot.

use crate::api;
use crate::core::Core;
use crate::library::{scan_folder, ScanResult};
use crate::net::{
    bind_error_message, detect_network, AccessMode, NetworkInfo,
};
use crate::settings::AppSettings;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;
use tokio::net::TcpListener;
use tokio::runtime::Runtime;
use tokio::sync::mpsc;
use tokio::task::JoinSet;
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
    /// Addresses to which the current server instance is bound.
    pub bound_addrs: Vec<Ipv4Addr>,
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
}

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
}

impl Backend {
    pub fn new(core: Arc<Core>, repaint: Option<RepaintFn>) -> Self {
        Self::create(core, repaint, None)
    }

    /// Construct a backend with a fixed set of network addresses instead of
    /// detecting them from the operating system. Used by integration tests to
    /// exercise the real listener lifecycle deterministically.
    pub fn new_with_network(
        core: Arc<Core>,
        repaint: Option<RepaintFn>,
        network: NetworkInfo,
    ) -> Self {
        Self::create(core, repaint, Some(network))
    }

    fn create(core: Arc<Core>, repaint: Option<RepaintFn>, pinned_network: Option<NetworkInfo>) -> Self {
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
        }));

        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("hometunes-net")
            .enable_all()
            .build()
            .expect("failed to start the HomeTunes network runtime");

        let (command_tx, command_rx) = mpsc::unbounded_channel();
        let actor_core = core.clone();
        let actor_view = view.clone();
        let actor_repaint = repaint.clone();
        runtime.spawn(async move {
            run_actor(
                command_rx,
                actor_core,
                actor_view,
                actor_repaint,
                pinned_network,
            )
            .await;
        });

        Self {
            core,
            view,
            commands: command_tx,
            runtime: Some(runtime),
            repaint,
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
        if let Some(runtime) = self.runtime.take() {
            // Never block window shutdown on a long scan or a sleeping keep-alive.
            runtime.shutdown_background();
        }
    }
}

// ----------------------------------------------------------------------
// Actor
// ----------------------------------------------------------------------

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
}

async fn run_actor(
    mut commands: mpsc::UnboundedReceiver<Command>,
    core: Arc<Core>,
    view: Arc<Mutex<ViewState>>,
    repaint: Option<RepaintFn>,
    pinned_network: Option<NetworkInfo>,
) {
    let (events, mut event_rx) = mpsc::unbounded_channel();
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
    };

    loop {
        tokio::select! {
            biased;
            command = commands.recv() => {
                match command {
                    Some(Command::Shutdown) | None => {
                        actor.cancel_work();
                        break;
                    }
                    Some(command) => actor.handle_command(command).await,
                }
            }
            event = event_rx.recv() => {
                match event {
                    Some(event) => actor.handle_event(event),
                    None => break,
                }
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
            Command::Shutdown => self.cancel_work(),
        }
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
        let network = self.network();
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

        let network = self.network();
        let port = self.core.port();
        let addrs = network.listen_addrs();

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
        if addrs.is_empty() {
            self.cancel_work();
            self.edit_view(|view| {
                view.network = network;
                view.access_mode = mode;
                view.phase = Phase::Error;
                view.scanning = false;
                view.error = Some(
                    "No network connection found. Connect to Wi-Fi, or install and start Tailscale, then press Start again."
                        .to_owned(),
                );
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

        self.edit_view(|view| {
            view.phase = Phase::Running;
            view.scanning = true;
            view.error = None;
            view.network = network;
            view.access_mode = mode;
            view.bound_addrs = addrs;
        });

        let events = self.events.clone();
        let scan_root = folder;
        tokio::spawn(async move {
            let scan_task = tokio::task::spawn_blocking(move || scan_folder(&scan_root));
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
        tokio::spawn(async move {
            let scan_task = tokio::task::spawn_blocking(move || scan_folder(&folder));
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

    fn handle_event(&mut self, event: Event) {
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
                        self.edit_view(|view| {
                            view.phase = Phase::Running;
                            view.scanning = false;
                            view.error = None;
                        });

                        let Some(token) = self.token.clone() else {
                            return;
                        };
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
        }
    }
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

/// Small helper used by UI code that wants to describe a lockout countdown.
pub fn whole_seconds_remaining(remaining: Duration) -> u64 {
    let secs = remaining.as_secs();
    if remaining.subsec_nanos() > 0 {
        secs + 1
    } else {
        secs
    }
}
