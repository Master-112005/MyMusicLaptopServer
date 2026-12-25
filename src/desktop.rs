//! Loopback-only desktop control API and embedded HTML/CSS/JS interface.
//!
//! The WebView window loads the UI from a random `127.0.0.1` port. The same
//! server exposes a small JSON API used by the interface to read the current
//! `ViewState` and forward button presses to `Backend`. A random per-launch
//! token protects every data/control request, so other local programs cannot
//! drive the server through this port. The phone-facing API stays on its own
//! port and is never exposed here.

use crate::backend::{whole_seconds_remaining, Backend, Phase, ServerStatus, ViewState};
use crate::metrics::{ResourceUsage, UsageSampler};
use crate::net::{self, AccessMode};
use crate::tailscale::{open_auth_url, TailscaleStatus};
use crate::updater::Updater;
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{Html, IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use qrcode::QrCode;
use rand::RngCore;
use serde::Deserialize;
use serde_json::{json, Value};
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex, PoisonError, Weak};
use std::time::Duration;

const INDEX_HTML: &str = include_str!("../ui/index.html");
const STYLES_CSS: &str = include_str!("../ui/styles.css");
const APP_JS: &str = include_str!("../ui/app.js");
const FAVICON_SVG: &str = include_str!("../ui/favicon.svg");

const TOKEN_HEADER: &str = "x-mymusicserver-token";

/// Connection details for the in-app control server.
pub struct ControlServer {
    pub port: u16,
    pub token: String,
}

impl ControlServer {
    /// URL the desktop window should open.
    pub fn url(&self) -> String {
        format!("http://127.0.0.1:{}/?token={}", self.port, self.token)
    }
}

#[derive(Clone)]
struct DesktopState {
    backend: Weak<Backend>,
    token: String,
    updater: Arc<Updater>,
    /// Samples the process CPU/memory each time the UI polls the snapshot.
    usage: Arc<Mutex<UsageSampler>>,
}

#[derive(Deserialize)]
struct TokenQuery {
    #[serde(default)]
    token: Option<String>,
}

#[derive(Deserialize)]
struct ActionRequest {
    action: String,
    #[serde(default)]
    port: Option<u16>,
    #[serde(default)]
    mode: Option<String>,
    #[serde(default)]
    enabled: Option<bool>,
    #[serde(default)]
    id: Option<u64>,
}

/// Bind a random loopback port and serve the embedded UI + control API on a
/// small dedicated runtime thread. The server holds only a `Weak<Backend>` so
/// closing the window drops the backend, stops the server and shuts down the
/// built-in Tailscale helper.
pub fn start_control_server(backend: Weak<Backend>) -> Result<ControlServer, String> {
    let std_listener = std::net::TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .map_err(|error| format!("Could not open the local interface port: {error}"))?;
    let port = std_listener
        .local_addr()
        .map_err(|error| format!("Could not read the local interface port: {error}"))?
        .port();
    std_listener
        .set_nonblocking(true)
        .map_err(|error| format!("Could not prepare the local interface: {error}"))?;

    let mut token_bytes = [0u8; 16];
    rand::rng().fill_bytes(&mut token_bytes);
    let token = hex::encode(token_bytes);
    let updater = Arc::new(Updater::new());
    let state = DesktopState {
        backend,
        token: token.clone(),
        updater: updater.clone(),
        usage: Arc::new(Mutex::new(UsageSampler::new())),
    };

    std::thread::Builder::new()
        .name("mymusicserver-ui".to_owned())
        .spawn(move || {
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(_) => return,
            };
            runtime.block_on(async move {
                let Ok(listener) = tokio::net::TcpListener::from_std(std_listener) else {
                    return;
                };
                if updater.enabled() {
                    let auto = updater.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(4)).await;
                        let _ = auto.check(false).await;
                    });
                }
                let _ = axum::serve(listener, router(state)).await;
            });
        })
        .map_err(|error| format!("Could not start the local interface thread: {error}"))?;

    Ok(ControlServer { port, token })
}

fn router(state: DesktopState) -> Router {
    Router::new()
        .route("/", get(index))
        .route("/styles.css", get(styles_css))
        .route("/app.js", get(app_js))
        .route("/favicon.svg", get(favicon))
        .route("/api/state", get(state_handler))
        .route("/api/pairing.svg", get(pairing_svg))
        .route("/api/action", post(action_handler))
        .fallback(not_found)
        .with_state(state)
}

fn ok_json(body: Value) -> Response {
    Json(body).into_response()
}

fn error_json(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "ok": false, "error": message.into() }))).into_response()
}

fn forbidden() -> Response {
    error_json(StatusCode::FORBIDDEN, "Invalid or missing desktop token.")
}

fn header_token<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|value| value.to_str().ok())
}

fn authorized(state: &DesktopState, headers: &HeaderMap, query_token: Option<&str>) -> bool {
    let supplied = header_token(headers, TOKEN_HEADER).or(query_token);
    supplied.is_some_and(|value| value == state.token)
}

fn upgrade_backend(state: &DesktopState) -> Result<Arc<Backend>, Response> {
    state.backend.upgrade().ok_or_else(|| {
        error_json(
            StatusCode::SERVICE_UNAVAILABLE,
            "The server process is shutting down.",
        )
    })
}

// ---------------------------------------------------------------------------
// Static assets
// ---------------------------------------------------------------------------

fn text_response(content_type: &'static str, body: &'static str) -> Response {
    (
        [
            (header::CONTENT_TYPE, content_type),
            (header::CACHE_CONTROL, "no-store"),
        ],
        body,
    )
        .into_response()
}

async fn index(State(state): State<DesktopState>, Query(query): Query<TokenQuery>) -> Response {
    if query.token.as_deref() != Some(state.token.as_str()) {
        return forbidden();
    }
    (
        [
            (header::CONTENT_TYPE, "text/html; charset=utf-8"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        Html(INDEX_HTML),
    )
        .into_response()
}

async fn styles_css() -> Response {
    text_response("text/css; charset=utf-8", STYLES_CSS)
}

async fn app_js() -> Response {
    text_response("text/javascript; charset=utf-8", APP_JS)
}

async fn favicon() -> Response {
    (
        [
            (header::CONTENT_TYPE, "image/svg+xml"),
            (header::CACHE_CONTROL, "no-store"),
        ],
        FAVICON_SVG,
    )
        .into_response()
}

async fn not_found() -> Response {
    error_json(StatusCode::NOT_FOUND, "Not found.")
}

// ---------------------------------------------------------------------------
// State snapshot
// ---------------------------------------------------------------------------

async fn state_handler(State(state): State<DesktopState>, headers: HeaderMap) -> Response {
    if !authorized(&state, &headers, None) {
        return forbidden();
    }
    let Ok(backend) = upgrade_backend(&state) else {
        return error_json(StatusCode::SERVICE_UNAVAILABLE, "The server is shutting down.");
    };
    let usage = state
        .usage
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .sample();
    ok_json(state_json(&backend, &state.updater, usage))
}

async fn pairing_svg(
    State(state): State<DesktopState>,
    headers: HeaderMap,
    Query(query): Query<TokenQuery>,
) -> Response {
    if !authorized(&state, &headers, query.token.as_deref()) {
        return forbidden();
    }
    let Ok(backend) = upgrade_backend(&state) else {
        return error_json(StatusCode::SERVICE_UNAVAILABLE, "The server is shutting down.");
    };
    let view = backend.snapshot();
    let Some(ip) = view.advertised_ip() else {
        return error_json(
            StatusCode::NOT_FOUND,
            "No address is available for the selected connection mode.",
        );
    };
    let uri = net::pairing_uri(ip, view.port, &backend.core().pairing_code());
    match qr_svg(&uri) {
        Some(svg) => (
            [
                (header::CONTENT_TYPE, "image/svg+xml; charset=utf-8"),
                (header::CACHE_CONTROL, "no-store"),
            ],
            svg,
        )
            .into_response(),
        None => error_json(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Could not render the pairing QR code.",
        ),
    }
}

fn qr_svg(uri: &str) -> Option<String> {
    let code = QrCode::new(uri.as_bytes()).ok()?;
    let colors = code.to_colors();
    let width = code.width();
    let quiet = 4usize;
    let total = width + quiet * 2;
    let mut path = String::with_capacity(colors.len() * 12);
    for y in 0..width {
        for x in 0..width {
            if colors[y * width + x] == qrcode::Color::Dark {
                path.push_str(&format!("M{},{}h1v1h-1z", x + quiet, y + quiet));
            }
        }
    }
    Some(format!(
        concat!(
            r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 {total} {total}" "##,
            r##"shape-rendering="crispEdges" role="img" aria-label="Pairing QR code">"##,
            r##"<rect width="{total}" height="{total}" rx="1.2" fill="#ffffff"/>"##,
            r##"<path d="{path}" fill="#0c0d10"/></svg>"##
        ),
        total = total,
        path = path
    ))
}

fn status_key(status: ServerStatus) -> &'static str {
    match status {
        ServerStatus::Stopped => "stopped",
        ServerStatus::Scanning => "scanning",
        ServerStatus::WaitingForPhone => "waiting",
        ServerStatus::Paired => "paired",
        ServerStatus::Streaming => "streaming",
        ServerStatus::Error => "error",
    }
}

fn phase_key(phase: Phase) -> &'static str {
    match phase {
        Phase::Stopped => "stopped",
        Phase::Running => "running",
        Phase::Error => "error",
    }
}

fn mode_key(mode: AccessMode) -> &'static str {
    match mode {
        AccessMode::HomeWifi => "home_wifi",
        AccessMode::Anywhere => "anywhere",
    }
}

fn tailscale_status_text(enabled: bool, status: &TailscaleStatus) -> (String, &'static str) {
    if !enabled {
        return ("Off".to_owned(), "muted");
    }
    if status.state == "NeedsLogin" {
        return ("Sign in required".to_owned(), "amber");
    }
    if status.state == "NeedsMachineAuth" {
        return ("Waiting for approval in Tailscale".to_owned(), "amber");
    }
    if !status.error.trim().is_empty() {
        return (status.error.clone(), "red");
    }
    if status.connected || status.state == "Running" {
        return match status.primary_tailscale_ip() {
            Some(ip) => (format!("Connected \u{00b7} {ip}"), "green"),
            None => ("Connected".to_owned(), "green"),
        };
    }
    if status.state == "Stopped" && !status.running && !status.signed_in {
        return ("Not signed in".to_owned(), "muted");
    }
    ("Connecting\u{2026}".to_owned(), "blue")
}

fn tailscale_auth_text(enabled: bool, status: &TailscaleStatus) -> (String, &'static str) {
    if status.state == "NeedsLogin" {
        return ("Sign in required".to_owned(), "amber");
    }
    if status.state == "NeedsMachineAuth" {
        return ("Waiting for Tailscale approval".to_owned(), "amber");
    }
    if status.connected && status.signed_in {
        return match status.primary_tailscale_ip() {
            Some(ip) => (format!("Signed in \u{00b7} {ip}"), "green"),
            None => ("Signed in".to_owned(), "green"),
        };
    }
    if status.signed_in {
        return ("Signed in".to_owned(), "green");
    }
    if enabled && (status.state == "Starting" || status.state == "NoState") {
        return ("Checking\u{2026}".to_owned(), "blue");
    }
    ("Not signed in".to_owned(), "muted")
}

fn connection_copy(
    view: &ViewState,
) -> (
    Option<String>,
    Option<String>,
    String,
    &'static str,
    Option<String>,
) {
    let running = view.phase == Phase::Running;

    let network_hint = if view.network.tailscale_ip.is_none() {
        Some(if view.tailscale_enabled {
            "Built-in Tailscale is on but not connected yet. Use Sign in in the Built-in Tailscale section below, then start (or keep using) the server. Until then, use Home Wi-Fi.".to_owned()
        } else {
            "Tailscale not detected. Turn on Built-in Tailscale and sign in with the same account as the phone, or install Tailscale on this laptop and sign in. Then stop the server if it is running, press Refresh network, and start it again. Until then, use Home Wi-Fi.".to_owned()
        })
    } else {
        None
    };

    let advertised_ip = view.advertised_ip();
    let server_url = advertised_ip.map(|ip| net::server_url(ip, view.port));
    let address_hint = if advertised_ip.is_none() {
        Some(if view.network.tailscale_ip.is_none() && view.access_mode == AccessMode::Anywhere {
            "The Tailscale address is not available right now. Reconnect Tailscale, press Stop, then Refresh network.".to_owned()
        } else {
            "No address is available for this connection mode. Connect to Wi-Fi or Tailscale, stop the server if it is running, press Refresh network, then start it again.".to_owned()
        })
    } else {
        None
    };

    let (listen_line, listen_tone) = if running {
        let listening: Vec<String> = view
            .bound_addrs
            .iter()
            .map(|ip| format!("{ip}:{}", view.port))
            .collect();
        (
            format!("Listening on {}", listening.join("  and  ")),
            "muted",
        )
    } else if view.network.has_any() {
        let predicted: Vec<String> = view
            .network
            .listen_addrs()
            .iter()
            .map(|ip| format!("{ip}:{}", view.port))
            .collect();
        (
            format!(
                "Will listen on {} once started. Both the private Wi-Fi and Tailscale addresses are served when available.",
                predicted.join("  and  ")
            ),
            "muted",
        )
    } else {
        (
            "No private network address found. Connect to Wi-Fi, or install and start Tailscale, then press Refresh network and start the server again.".to_owned(),
            "amber",
        )
    };

    (
        server_url,
        address_hint,
        listen_line,
        listen_tone,
        network_hint,
    )
}

fn state_json(backend: &Backend, updater: &Updater, usage: ResourceUsage) -> Value {
    let view = backend.snapshot();
    let status = backend.status();
    let core = backend.core();
    let running = view.phase == Phase::Running;
    let (songs, skipped, _version) = core.library_counts();

    let (server_url, address_hint, listen_line, listen_tone, network_hint) = connection_copy(&view);

    let (code, paired_devices) = core.pairing_snapshot();
    let paired_device = paired_devices
        .first()
        .map(|device| device.device_name.clone());
    let paired_devices_json: Vec<Value> = paired_devices
        .iter()
        .map(|device| json!({ "id": device.id, "deviceName": device.device_name }))
        .collect();
    let pretty_code = if code.len() == 6 {
        format!("{} {}", &code[..3], &code[3..])
    } else {
        code.clone()
    };
    let contact_uri = view
        .advertised_ip()
        .map(|ip| net::pairing_uri(ip, view.port, &code));
    let lockout = core.lockout_remaining();

    let ts = &view.tailscale;
    let (ts_status_text, ts_status_tone) = tailscale_status_text(view.tailscale_enabled, ts);
    let (ts_auth_text, ts_auth_tone) = tailscale_auth_text(view.tailscale_enabled, ts);
    let mut ts_errors: Vec<String> = Vec::new();
    for candidate in [
        ts.error.as_str(),
        ts.listener_error.as_str(),
        view.tailscale_bridge_error.as_deref().unwrap_or(""),
        view.tailscale_open_error.as_deref().unwrap_or(""),
    ] {
        let trimmed = candidate.trim();
        if !trimmed.is_empty() && !ts_errors.iter().any(|existing| existing == trimmed) {
            ts_errors.push(trimmed.to_owned());
        }
    }
    let show_auth_url =
        view.tailscale_enabled && !ts.connected && !ts.auth_url.trim().is_empty();

    json!({
        "appName": "MyMusicServer",
        "version": env!("CARGO_PKG_VERSION"),
        "phase": phase_key(view.phase),
        "running": running,
        "status": status_key(status),
        "statusLabel": status.label(),
        "running": running,
        "activeStreams": core.active_streams(),
        "metrics": {
            "cpuPercent": usage.cpu_percent,
            "memoryBytes": usage.memory_bytes,
            "memoryTotalBytes": usage.memory_total_bytes,
            "memoryPercent": usage.memory_percent(),
            "activeStreams": core.active_streams(),
            "running": running,
        },
        "scanning": view.scanning,
        "error": view.error,
        "folder": view.folder.as_ref().map(|path| path.display().to_string()),
        "port": view.port,
        "library": {
            "songs": songs,
            "skipped": skipped,
        },
        "pairing": {
            "code": code,
            "prettyCode": pretty_code,
            "uri": contact_uri,
            "pairedDevice": paired_device,
            "pairedDevices": paired_devices_json,
            "lockoutRemainingMs": lockout.map(|remaining| remaining.as_millis() as u64),
            "lockoutSeconds": lockout.map(whole_seconds_remaining),
            "canRemove": !paired_devices.is_empty(),
        },
        "modes": {
            "selected": mode_key(view.access_mode),
            "selectedShort": view.access_mode.short_label(),
            "home": {
                "label": AccessMode::HomeWifi.label(),
                "available": view.mode_available(AccessMode::HomeWifi),
            },
            "anywhere": {
                "label": AccessMode::Anywhere.label(),
                "available": view.mode_available(AccessMode::Anywhere),
            },
        },
        "network": {
            "lanIp": view.network.lan_ip.map(|ip| ip.to_string()),
            "tailscaleIp": view.network.tailscale_ip.map(|ip| ip.to_string()),
            "hasAny": view.network.has_any(),
        },
        "connection": {
            "advertisedIp": view.advertised_ip().map(|ip| ip.to_string()),
            "serverUrl": server_url,
            "addressHint": address_hint,
            "networkHint": network_hint,
            "listenLine": listen_line,
            "listenTone": listen_tone,
        },
        "tailscale": {
            "enabled": view.tailscale_enabled,
            "state": ts.state,
            "connected": ts.connected,
            "signedIn": ts.signed_in,
            "ip": ts.primary_tailscale_ip().map(|ip| ip.to_string()),
            "statusText": ts_status_text,
            "statusTone": ts_status_tone,
            "authText": ts_auth_text,
            "authTone": ts_auth_tone,
            "authUrl": ts.auth_url,
            "showAuthUrl": show_auth_url,
            "errors": ts_errors,
            "canSignIn": !(view.tailscale_enabled && ts.connected && ts.signed_in),
            "canSignOut": view.tailscale_enabled || ts.signed_in,
        },
        "storage": {
            "appDataDir": crate::settings::data_dir().display().to_string(),
            "localDataDir": crate::settings::local_data_dir().display().to_string(),
            "helperDir": crate::settings::local_data_dir().join("bin").display().to_string(),
        },
        "update": updater.status_json(),
    })
}

// ---------------------------------------------------------------------------
// Actions
// ---------------------------------------------------------------------------

async fn action_handler(
    State(state): State<DesktopState>,
    headers: HeaderMap,
    Json(request): Json<ActionRequest>,
) -> Response {
    if !authorized(&state, &headers, None) {
        return forbidden();
    }
    let Ok(backend) = upgrade_backend(&state) else {
        return error_json(StatusCode::SERVICE_UNAVAILABLE, "The server is shutting down.");
    };

    match request.action.as_str() {
        "choose_folder" => {
            let chosen = tokio::task::spawn_blocking(move || {
                rfd::FileDialog::new()
                    .set_title("Choose your music folder")
                    .pick_folder()
            })
            .await;
            match chosen {
                Ok(Some(folder)) => {
                    backend.set_folder(folder);
                    ok_json(json!({ "ok": true, "changed": true }))
                }
                Ok(None) => ok_json(json!({ "ok": true, "changed": false })),
                Err(error) => error_json(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    format!("Could not open the folder picker: {error}"),
                ),
            }
        }
        "start" => {
            backend.start();
            ok_json(json!({ "ok": true }))
        }
        "stop" => {
            backend.stop();
            ok_json(json!({ "ok": true }))
        }
        "rescan" => {
            backend.rescan();
            ok_json(json!({ "ok": true }))
        }
        "refresh_network" => {
            backend.refresh_network();
            ok_json(json!({ "ok": true }))
        }
        "remove_phone" => {
            backend.remove_phone();
            ok_json(json!({ "ok": true }))
        }
        "remove_device" => match request.id {
            Some(id) => {
                backend.remove_device(id);
                ok_json(json!({ "ok": true }))
            }
            None => error_json(StatusCode::BAD_REQUEST, "A device id is required."),
        },
        "clear_error" => {
            backend.clear_error();
            ok_json(json!({ "ok": true }))
        }
        "set_port" => match request.port {
            Some(port) if (1..=65535).contains(&port) => {
                backend.set_port(port);
                ok_json(json!({ "ok": true }))
            }
            _ => error_json(
                StatusCode::BAD_REQUEST,
                "Port must be a number between 1 and 65535.",
            ),
        },
        "set_mode" => match request.mode.as_deref() {
            Some("home_wifi") => {
                backend.set_access_mode(AccessMode::HomeWifi);
                ok_json(json!({ "ok": true }))
            }
            Some("anywhere") => {
                backend.set_access_mode(AccessMode::Anywhere);
                ok_json(json!({ "ok": true }))
            }
            _ => error_json(StatusCode::BAD_REQUEST, "Unknown connection mode."),
        },
        "tailscale_toggle" => {
            let enabled = request
                .enabled
                .unwrap_or_else(|| !backend.snapshot().tailscale_enabled);
            backend.set_builtin_tailscale(enabled);
            ok_json(json!({ "ok": true }))
        }
        "tailscale_sign_in" => {
            backend.tailscale_sign_in();
            ok_json(json!({ "ok": true }))
        }
        "tailscale_sign_out" => {
            backend.tailscale_sign_out();
            ok_json(json!({ "ok": true }))
        }
        "open_tailscale_url" => {
            let view = backend.snapshot();
            if view.tailscale.auth_url.trim().is_empty() {
                return error_json(
                    StatusCode::BAD_REQUEST,
                    "No Tailscale sign-in link is available yet.",
                );
            }
            match open_auth_url(&view.tailscale.auth_url) {
                Ok(()) => ok_json(json!({ "ok": true })),
                Err(message) => error_json(StatusCode::BAD_REQUEST, message),
            }
        }
        "check_update" => match state.updater.check(true).await {
            Ok(()) => ok_json(json!({ "ok": true })),
            Err(message) => error_json(StatusCode::BAD_GATEWAY, message),
        },
        "download_update" => match state.updater.start_download().await {
            Ok(()) => ok_json(json!({ "ok": true })),
            Err(message) => error_json(StatusCode::BAD_REQUEST, message),
        },
        "install_update" => match state.updater.prepare_install() {
            Ok(()) => ok_json(json!({ "ok": true })),
            Err(message) => error_json(StatusCode::BAD_REQUEST, message),
        },
        other => error_json(
            StatusCode::BAD_REQUEST,
            format!("Unknown action: {other}"),
        ),
    }
}
