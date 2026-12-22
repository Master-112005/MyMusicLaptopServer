//! HomeTunes desktop window.
//!
//! This binary is a thin egui/eframe front-end. All server work happens in the
//! library (`hometunes_server`) on a background runtime owned by `Backend`, so
//! scanning and streaming never block the window.
//!
//! Release builds use the Windows GUI subsystem, so no console window appears.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use eframe::egui::{self, Align2, Color32, FontId, RichText, Stroke};
use hometunes_server::backend::{whole_seconds_remaining, Backend, Phase, ServerStatus};
use hometunes_server::core::Core;
use hometunes_server::net::{self, AccessMode};
use hometunes_server::settings::default_settings_path;
use hometunes_server::tailscale::TailscaleStatus;
use qrcode::QrCode;
use std::time::Duration;

// Palette -------------------------------------------------------------------

const BG: Color32 = Color32::from_rgb(9, 13, 22);
const CARD: Color32 = Color32::from_rgb(17, 24, 39);
const CARD_SOFT: Color32 = Color32::from_rgb(23, 32, 50);
const BORDER: Color32 = Color32::from_rgb(35, 46, 66);
const TEXT_PRIMARY: Color32 = Color32::from_rgb(241, 245, 249);
const TEXT_MUTED: Color32 = Color32::from_rgb(160, 174, 194);
const TEXT_FAINT: Color32 = Color32::from_rgb(108, 123, 145);
const ACCENT: Color32 = Color32::from_rgb(45, 212, 191);
const ACCENT_DARK: Color32 = Color32::from_rgb(3, 32, 29);
const BLUE: Color32 = Color32::from_rgb(125, 180, 255);
const GREEN: Color32 = Color32::from_rgb(110, 231, 160);
const AMBER: Color32 = Color32::from_rgb(252, 200, 90);
const RED: Color32 = Color32::from_rgb(252, 129, 129);
const VIOLET: Color32 = Color32::from_rgb(180, 160, 255);

const QR_SIDE: f32 = 150.0;
const QR_QUIET_MODULES: usize = 4;

fn main() -> eframe::Result {
    let core = Core::load(default_settings_path());

    let native_options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("HomeTunes")
            .with_inner_size([900.0, 760.0])
            .with_min_inner_size([720.0, 560.0])
            .with_resizable(true),
        centered: true,
        ..Default::default()
    };

    eframe::run_native(
        "HomeTunes",
        native_options,
        Box::new(move |creation| Ok(Box::new(HomeTunesApp::new(creation, core)))),
    )
}

/// Cached QR modules for the current pairing URI.
struct QrCache {
    uri: String,
    width: usize,
    dark: Vec<bool>,
}

struct HomeTunesApp {
    backend: Backend,
    port_input: u16,
    last_sent_port: u16,
    qr_cache: Option<QrCache>,
    /// Set when the user starts the server so the pairing card is scrolled into
    /// view; cleared once the scroll request has been issued.
    scroll_to_pairing: bool,
}

impl HomeTunesApp {
    fn new(creation: &eframe::CreationContext<'_>, core: std::sync::Arc<Core>) -> Self {
        configure_style(&creation.egui_ctx);
        let port = core.port();
        let repaint_ctx = creation.egui_ctx.clone();
        let backend = Backend::new(
            core,
            Some(std::sync::Arc::new(move || repaint_ctx.request_repaint())),
        );
        Self {
            backend,
            port_input: port,
            last_sent_port: port,
            qr_cache: None,
            scroll_to_pairing: false,
        }
    }

    fn commit_port_if_needed(&mut self) {
        if self.port_input != self.last_sent_port {
            self.last_sent_port = self.port_input;
            self.backend.set_port(self.port_input);
        }
    }
}

impl eframe::App for HomeTunesApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        // Keep the status pill (Streaming / Paired / lockout countdown) fresh
        // even when no input events arrive.
        ui.ctx().request_repaint_after(Duration::from_millis(250));

        let view = self.backend.snapshot();
        let status = self.backend.status();
        let core = self.backend.core().clone();
        let running = view.phase == Phase::Running;

        egui::CentralPanel::default()
            .frame(
                egui::Frame::new()
                    .fill(BG)
                    .inner_margin(egui::Margin::symmetric(22, 18)),
            )
            .show(ui, |ui| {
                // The header (and its status pill) stays pinned while the cards
                // scroll underneath.
                header(ui, status);
                ui.add_space(8.0);

                egui::ScrollArea::vertical()
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if let Some(error) = &view.error {
                            error_banner(ui, error);
                            ui.add_space(10.0);
                        }

                        self.folder_card(ui, &view, running);

                        ui.add_space(10.0);
                        self.connection_card(ui, &view, running);

                        ui.add_space(10.0);
                        self.tailscale_card(ui, &view);

                        ui.add_space(10.0);
                        let pairing_rect = self.pairing_card(ui, &view, running, &core);
                        if std::mem::take(&mut self.scroll_to_pairing) {
                            // Bring the pairing code and QR into view right
                            // after Start.
                            ui.scroll_to_rect_animation(
                                pairing_rect,
                                Some(egui::Align::Min),
                                egui::style::ScrollAnimation::none(),
                            );
                        }

                        ui.add_space(10.0);
                        self.library_card(ui, &view, &core);

                        ui.add_space(12.0);
                        ui.label(
                            RichText::new(
                                "Settings and pairing are kept in %APPDATA%\\HomeTunes. Built-in Tailscale keeps its node sign-in in %APPDATA%\\HomeTunes\\tailscale and unpacks its helper in %LOCALAPPDATA%\\HomeTunes\\bin. Your music files are only ever read, never changed.",
                            )
                            .size(11.5)
                            .color(TEXT_FAINT),
                        );
                    });
            });
    }
}

impl HomeTunesApp {
    fn folder_card(
        &mut self,
        ui: &mut egui::Ui,
        view: &hometunes_server::backend::ViewState,
        running: bool,
    ) {
        card(ui, |ui| {
            section_label(ui, "MUSIC FOLDER");

            match &view.folder {
                Some(folder) => {
                    ui.add(
                        egui::Label::new(
                            RichText::new(folder.display().to_string())
                                .monospace()
                                .size(14.0)
                                .color(TEXT_PRIMARY),
                        )
                        .wrap(),
                    );
                }
                None => {
                    ui.label(
                        RichText::new("No folder chosen yet")
                            .size(14.0)
                            .color(TEXT_MUTED),
                    );
                }
            }
            ui.add_space(3.0);
            ui.label(
                RichText::new(
                    "Scans .mp3 and .m4a files in every subfolder. Music is never moved, edited, or deleted.",
                )
                .size(12.0)
                .color(TEXT_FAINT),
            );

            ui.add_space(11.0);
            ui.horizontal(|ui| {
                let choose_color = if running { TEXT_FAINT } else { TEXT_PRIMARY };
                let choose = ui.add_enabled(
                    !running,
                    egui::Button::new(
                        RichText::new("Choose Folder").strong().color(choose_color),
                    )
                    .fill(CARD_SOFT)
                    .stroke(Stroke::new(1.0, BORDER))
                    .corner_radius(10)
                    .min_size(egui::vec2(140.0, 36.0)),
                );
                if choose.clicked() {
                    if let Some(folder) = rfd::FileDialog::new()
                        .set_title("Choose your music folder")
                        .pick_folder()
                    {
                        self.backend.set_folder(folder);
                    }
                }

                ui.add_space(4.0);
                let rescan_enabled = running && !view.scanning;
                let rescan_color = if rescan_enabled { TEXT_PRIMARY } else { TEXT_FAINT };
                let rescan = ui.add_enabled(
                    rescan_enabled,
                    egui::Button::new(
                        RichText::new("Rescan").strong().color(rescan_color),
                    )
                    .fill(CARD_SOFT)
                    .stroke(Stroke::new(1.0, BORDER))
                    .corner_radius(10)
                    .min_size(egui::vec2(96.0, 36.0)),
                );
                if rescan.clicked() {
                    self.backend.rescan();
                }

                if view.scanning {
                    ui.add_space(6.0);
                    ui.spinner();
                    ui.label(RichText::new("Scanning...").size(13.0).color(TEXT_MUTED));
                } else if running {
                    ui.add_space(6.0);
                    ui.label(
                        RichText::new("Rescan picks up songs added or removed since the last scan.")
                            .size(12.0)
                            .color(TEXT_FAINT),
                    );
                }
            });
        });
    }

    fn connection_card(
        &mut self,
        ui: &mut egui::Ui,
        view: &hometunes_server::backend::ViewState,
        running: bool,
    ) {
        card(ui, |ui| {
            section_label(ui, "CONNECTION");

            // Port row -----------------------------------------------------
            ui.horizontal(|ui| {
                ui.label(RichText::new("Port").size(13.0).color(TEXT_MUTED));
                ui.add_space(4.0);
                let port_response = ui.add_enabled(
                    !running,
                    egui::DragValue::new(&mut self.port_input)
                        .range(1..=65535)
                        .speed(1),
                );
                if port_response.drag_stopped() || port_response.lost_focus() {
                    self.commit_port_if_needed();
                }
                ui.label(
                    RichText::new("Default 8080. Change it only while the server is stopped.")
                        .size(12.0)
                        .color(TEXT_FAINT),
                );
            });

            ui.add_space(10.0);

            // Access mode --------------------------------------------------
            ui.label(
                RichText::new("How will your phone connect?")
                    .size(13.0)
                    .color(TEXT_MUTED),
            );
            ui.add_space(5.0);
            ui.horizontal(|ui| {
                let lan_available = view.mode_available(AccessMode::HomeWifi);
                let ts_available = view.mode_available(AccessMode::Anywhere);

                if mode_button(
                    ui,
                    "Home Wi-Fi",
                    view.access_mode == AccessMode::HomeWifi,
                    lan_available,
                ) {
                    self.backend.set_access_mode(AccessMode::HomeWifi);
                }
                ui.add_space(6.0);
                if mode_button(
                    ui,
                    "Anywhere (Tailscale)",
                    view.access_mode == AccessMode::Anywhere,
                    ts_available,
                ) {
                    self.backend.set_access_mode(AccessMode::Anywhere);
                }
            });

            ui.add_space(8.0);
            if view.network.tailscale_ip.is_none() {
                if view.tailscale_enabled {
                    hint_box(
                        ui,
                        "Built-in Tailscale is on but not connected yet. Use Sign in in the Built-in Tailscale section below, then start (or keep using) the server. Until then, use Home Wi-Fi.",
                        AMBER,
                    );
                } else {
                    hint_box(
                        ui,
                        "Tailscale not detected. To reach this laptop from anywhere, turn on Built-in Tailscale below and sign in with the same account as the phone, or install Tailscale on this laptop and sign in. Then stop the server if it is running, press Refresh network, and start it again. Until then, use Home Wi-Fi.",
                        AMBER,
                    );
                }
                ui.add_space(8.0);
            }

            // Address ------------------------------------------------------
            let advertised = view.advertised_ip();
            match advertised {
                Some(ip) => {
                    let url = net::server_url(ip, view.port);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new("Server address").size(13.0).color(TEXT_MUTED));
                        ui.add_space(4.0);
                        let color = if running { ACCENT } else { TEXT_PRIMARY };
                        ui.label(
                            RichText::new(url)
                                .monospace()
                                .size(17.0)
                                .strong()
                                .color(color),
                        );
                    });
                }
                None => {
                    let message = if view.network.tailscale_ip.is_none()
                        && view.access_mode == AccessMode::Anywhere
                    {
                        "The Tailscale address is not available right now. Reconnect Tailscale, press Stop, then Refresh network."
                    } else {
                        "No address is available for this connection mode. Connect to Wi-Fi or Tailscale, stop the server if it is running, press Refresh network, then start it again."
                    };
                    hint_box(ui, message, AMBER);
                }
            }

            ui.add_space(3.0);
            if running {
                let listening: Vec<String> = view
                    .bound_addrs
                    .iter()
                    .map(|ip| format!("{ip}:{}", view.port))
                    .collect();
                ui.label(
                    RichText::new(format!("Listening on {}", listening.join("  and  ")))
                        .size(12.0)
                        .color(TEXT_FAINT),
                );
            } else if view.network.has_any() {
                let predicted: Vec<String> = view
                    .network
                    .listen_addrs()
                    .iter()
                    .map(|ip| format!("{ip}:{}", view.port))
                    .collect();
                ui.label(
                    RichText::new(format!(
                        "Will listen on {} once started. Both the private Wi-Fi and Tailscale addresses are served when available.",
                        predicted.join("  and  ")
                    ))
                    .size(12.0)
                    .color(TEXT_FAINT),
                );
            } else {
                hint_box(
                    ui,
                    "No private network address found. Connect to Wi-Fi, or install and start Tailscale, then press Refresh network and start the server again.",
                    AMBER,
                );
            }

            // Actions ------------------------------------------------------
            ui.add_space(14.0);
            ui.horizontal(|ui| {
                if running {
                    let stop = egui::Button::new(
                        RichText::new("Stop server").strong().size(14.5).color(TEXT_PRIMARY),
                    )
                    .fill(Color32::from_rgb(127, 29, 29))
                    .stroke(Stroke::new(1.0, Color32::from_rgb(185, 28, 28)))
                    .corner_radius(10)
                    .min_size(egui::vec2(140.0, 38.0));
                    if ui.add(stop).clicked() {
                        self.backend.stop();
                    }
                } else {
                    let start = egui::Button::new(
                        RichText::new("Start server")
                            .strong()
                            .size(14.5)
                            .color(ACCENT_DARK),
                    )
                    .fill(ACCENT)
                    .stroke(Stroke::NONE)
                    .corner_radius(10)
                    .min_size(egui::vec2(140.0, 38.0));
                    if ui.add(start).clicked() {
                        self.commit_port_if_needed();
                        self.scroll_to_pairing = true;
                        self.backend.start();
                    }
                }

                ui.add_space(6.0);
                let refresh_color = if running { TEXT_FAINT } else { TEXT_PRIMARY };
                let refresh = egui::Button::new(
                    RichText::new("Refresh network")
                        .strong()
                        .color(refresh_color),
                )
                .fill(CARD_SOFT)
                .stroke(Stroke::new(1.0, BORDER))
                .corner_radius(10)
                .min_size(egui::vec2(140.0, 38.0));
                if ui.add_enabled(!running, refresh).clicked() {
                    self.backend.refresh_network();
                }
            });
        });
    }

    fn tailscale_card(
        &mut self,
        ui: &mut egui::Ui,
        view: &hometunes_server::backend::ViewState,
    ) {
        let status = &view.tailscale;
        card(ui, |ui| {
            section_label(ui, "BUILT-IN TAILSCALE");
            ui.add(
                egui::Label::new(
                    RichText::new(
                        "Reach this laptop through Tailscale without installing the Tailscale app or running it as a Windows service. Turn it on and sign in with the same Tailscale account as your phone. Home Wi-Fi keeps working as before.",
                    )
                    .size(12.5)
                    .color(TEXT_MUTED),
                )
                .wrap(),
            );
            ui.add_space(9.0);

            let (status_text, status_tint) = tailscale_status_text(view.tailscale_enabled, status);
            let (auth_text, auth_tint) = tailscale_auth_text(view.tailscale_enabled, status);
            ui.horizontal(|ui| {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                ui.painter().circle_filled(rect.center(), 4.5, status_tint);
                ui.label(
                    RichText::new(format!("Tailscale: {status_text}"))
                        .strong()
                        .size(13.5)
                        .color(status_tint),
                );
                ui.add_space(8.0);
                let toggle_label = if view.tailscale_enabled {
                    "Turn off"
                } else {
                    "Turn on"
                };
                let toggle_color = if view.tailscale_enabled {
                    TEXT_PRIMARY
                } else {
                    ACCENT_DARK
                };
                let toggle = egui::Button::new(
                    RichText::new(toggle_label).strong().color(toggle_color),
                )
                .fill(if view.tailscale_enabled { CARD_SOFT } else { ACCENT })
                .stroke(if view.tailscale_enabled {
                    Stroke::new(1.0, BORDER)
                } else {
                    Stroke::NONE
                })
                .corner_radius(10)
                .min_size(egui::vec2(104.0, 34.0));
                if ui.add(toggle).clicked() {
                    self.backend.set_builtin_tailscale(!view.tailscale_enabled);
                }
            });
            ui.add_space(2.0);
            ui.label(
                RichText::new(format!("Sign-in: {auth_text}"))
                    .size(12.5)
                    .color(auth_tint),
            );

            if view.tailscale_enabled && !status.connected && !status.auth_url.is_empty() {
                ui.add_space(7.0);
                ui.label(
                    RichText::new(
                        "Finish signing in with Tailscale in your browser. If the page did not open, use Sign in or copy this link:",
                    )
                    .size(12.0)
                    .color(TEXT_MUTED),
                );
                ui.add_space(2.0);
                ui.add(
                    egui::Label::new(
                        RichText::new(status.auth_url.clone())
                            .monospace()
                            .size(11.5)
                            .color(BLUE),
                    )
                    .wrap(),
                );
            }

            ui.add_space(9.0);
            ui.horizontal(|ui| {
                let sign_in_enabled = !(view.tailscale_enabled
                    && status.connected
                    && status.signed_in);
                let sign_in_color = if sign_in_enabled { TEXT_PRIMARY } else { TEXT_FAINT };
                let sign_in = egui::Button::new(
                    RichText::new("Sign in").strong().color(sign_in_color),
                )
                .fill(CARD_SOFT)
                .stroke(Stroke::new(1.0, BORDER))
                .corner_radius(10)
                .min_size(egui::vec2(108.0, 34.0));
                if ui.add_enabled(sign_in_enabled, sign_in).clicked() {
                    self.backend.tailscale_sign_in();
                }

                ui.add_space(4.0);
                let sign_out_enabled = view.tailscale_enabled || status.signed_in;
                let sign_out_color = if sign_out_enabled { TEXT_PRIMARY } else { TEXT_FAINT };
                let sign_out = egui::Button::new(
                    RichText::new("Sign out").strong().color(sign_out_color),
                )
                .fill(CARD_SOFT)
                .stroke(Stroke::new(1.0, BORDER))
                .corner_radius(10)
                .min_size(egui::vec2(108.0, 34.0));
                if ui.add_enabled(sign_out_enabled, sign_out).clicked() {
                    self.backend.tailscale_sign_out();
                }
            });

            let mut errors: Vec<String> = Vec::new();
            if !status.error.trim().is_empty() {
                errors.push(status.error.clone());
            }
            if !status.listener_error.trim().is_empty() {
                errors.push(status.listener_error.clone());
            }
            if let Some(error) = &view.tailscale_bridge_error {
                errors.push(error.clone());
            }
            if let Some(error) = &view.tailscale_open_error {
                errors.push(error.clone());
            }
            if !errors.is_empty() {
                ui.add_space(8.0);
                hint_box(ui, &errors.join("\n"), RED);
            }

            ui.add_space(8.0);
            ui.label(
                RichText::new(
                    "Built-in Tailscale keeps this computer signed in across restarts until you press Sign out. Signing out forgets the node identity on this computer and turns the switch off.",
                )
                .size(11.5)
                .color(TEXT_FAINT),
            );
        });
    }

    fn pairing_card(
        &mut self,
        ui: &mut egui::Ui,
        view: &hometunes_server::backend::ViewState,
        running: bool,
        core: &Core,
    ) -> egui::Rect {
        card(ui, |ui| {
            section_label(ui, "PHONE PAIRING");

            if !running {
                ui.label(
                    RichText::new(
                        "Start the server to get a pairing code and QR code for your phone.",
                    )
                    .size(14.0)
                    .color(TEXT_MUTED),
                );
                return;
            }

            if let Some(device) = core.paired_device() {
                ui.label(RichText::new("Paired").size(12.5).strong().color(GREEN));
                ui.label(
                    RichText::new(device)
                        .size(25.0)
                        .strong()
                        .color(TEXT_PRIMARY),
                );
                ui.add_space(4.0);
                ui.label(
                    RichText::new(
                        "This phone can browse and stream your library. Other phones are refused while it stays paired.",
                    )
                    .size(13.0)
                    .color(TEXT_MUTED),
                );
                ui.add_space(12.0);
                let remove = egui::Button::new(
                    RichText::new("Remove Phone")
                        .strong()
                        .color(Color32::from_rgb(254, 226, 226)),
                )
                .fill(Color32::from_rgb(127, 29, 29))
                .stroke(Stroke::new(1.0, Color32::from_rgb(185, 28, 28)))
                .corner_radius(10)
                .min_size(egui::vec2(150.0, 36.0));
                if ui.add(remove).clicked() {
                    self.backend.remove_phone();
                }
                ui.add_space(6.0);
                ui.label(
                    RichText::new(
                        "Removing the phone signs it out immediately, stops its streams, and creates a new pairing code.",
                    )
                    .size(12.0)
                    .color(TEXT_FAINT),
                );
                return;
            }

            let lock_remaining = core.lockout_remaining();
            let code = core.pairing_code();
            let port = view.port;
            let ip = view.advertised_ip();

            ui.horizontal(|ui| {
                let left_width = (ui.available_width() - QR_SIDE - 28.0).max(260.0);
                ui.vertical(|ui| {
                    ui.set_width(left_width);

                    ui.label(
                        RichText::new("PAIRING CODE")
                            .size(11.5)
                            .strong()
                            .color(TEXT_FAINT),
                    );
                    let pretty_code = if code.len() == 6 {
                        format!("{} {}", &code[..3], &code[3..])
                    } else {
                        code.clone()
                    };
                    let code_color = if lock_remaining.is_some() {
                        TEXT_MUTED
                    } else {
                        ACCENT
                    };
                    ui.label(
                        RichText::new(pretty_code)
                            .monospace()
                            .size(42.0)
                            .strong()
                            .color(code_color),
                    );
                    ui.add_space(2.0);

                    match lock_remaining {
                        Some(remaining) => {
                            let seconds = whole_seconds_remaining(remaining);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(format!(
                                        "Too many wrong codes. Pairing is paused for {seconds} s, and a new code was created for when the pause ends."
                                    ))
                                    .size(13.5)
                                    .color(AMBER),
                                )
                                .wrap(),
                            );
                        }
                        None => {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(
                                        "Enter this code in the HomeTunes app on your phone, or scan the QR code with the app.",
                                    )
                                    .size(13.5)
                                    .color(TEXT_MUTED),
                                )
                                .wrap(),
                            );
                        }
                    }

                    ui.add_space(10.0);
                    match ip {
                        Some(ip) => {
                            let uri = net::pairing_uri(ip, port, &code);
                            ui.label(
                                RichText::new(format!(
                                    "{}  |  {}",
                                    view.access_mode.short_label(),
                                    net::server_url(ip, port)
                                ))
                                .size(12.5)
                                .color(TEXT_MUTED),
                            );
                            ui.add_space(3.0);
                            ui.add(
                                egui::Label::new(
                                    RichText::new(uri)
                                        .monospace()
                                        .size(11.0)
                                        .color(TEXT_FAINT),
                                )
                                .wrap(),
                            );
                        }
                        None => {
                            ui.add(
                                egui::Label::new(
                                    RichText::new(
                                        "There is no address for the selected connection mode, so no QR code can be shown. Reconnect the network, press Stop, then Refresh network.",
                                    )
                                    .size(13.0)
                                    .color(AMBER),
                                )
                                .wrap(),
                            );
                        }
                    }
                });

                ui.add_space(16.0);

                ui.vertical(|ui| match ip {
                    Some(ip) => {
                        let uri = net::pairing_uri(ip, port, &code);
                        if let Some(qr) = qr_for(&uri, &mut self.qr_cache) {
                            draw_qr(ui, qr);
                        }
                        ui.add_space(5.0);
                        ui.label(
                            RichText::new("Scan with the HomeTunes app")
                                .size(11.5)
                                .color(TEXT_FAINT),
                        );
                    }
                    None => {
                        let (rect, _) = ui.allocate_exact_size(
                            egui::vec2(QR_SIDE, QR_SIDE),
                            egui::Sense::hover(),
                        );
                        ui.painter().rect_filled(rect, 12, CARD_SOFT);
                        ui.painter().text(
                            rect.center(),
                            Align2::CENTER_CENTER,
                            "No QR code",
                            FontId::proportional(13.0),
                            TEXT_FAINT,
                        );
                    }
                });
            });
        })
    }

    fn library_card(
        &mut self,
        ui: &mut egui::Ui,
        view: &hometunes_server::backend::ViewState,
        core: &Core,
    ) {
        card(ui, |ui| {
            section_label(ui, "LIBRARY");
            let (songs, skipped, _version) = core.library_counts();
            ui.horizontal(|ui| {
                stat(ui, "Songs found", &songs.to_string(), TEXT_PRIMARY);

                ui.add_space(40.0);
                let skipped_color = if skipped > 0 { AMBER } else { TEXT_PRIMARY };
                stat(ui, "Files skipped", &skipped.to_string(), skipped_color);

                if view.scanning {
                    ui.add_space(32.0);
                    ui.vertical(|ui| {
                        ui.add_space(6.0);
                        ui.horizontal(|ui| {
                            ui.spinner();
                            ui.label(
                                RichText::new("Scanning music folder...")
                                    .size(13.0)
                                    .color(TEXT_MUTED),
                            );
                        });
                    });
                }
            });

            ui.add_space(8.0);
            ui.label(
                RichText::new(
                    "Rescan updates the library while the server keeps running. Files that cannot be read or are not valid audio are skipped and left untouched.",
                )
                .size(12.0)
                .color(TEXT_FAINT),
            );
        });
    }
}

// ---------------------------------------------------------------------------
// Style and small drawing helpers
// ---------------------------------------------------------------------------

fn configure_style(ctx: &egui::Context) {
    let mut visuals = egui::Visuals::dark();
    visuals.panel_fill = BG;
    visuals.window_fill = BG;
    visuals.extreme_bg_color = Color32::from_rgb(2, 6, 23);
    visuals.override_text_color = Some(TEXT_PRIMARY);
    visuals.widgets.noninteractive.bg_fill = CARD;
    visuals.widgets.noninteractive.bg_stroke = Stroke::new(1.0, BORDER);
    visuals.widgets.inactive.bg_fill = Color32::from_rgb(30, 41, 59);
    visuals.widgets.inactive.weak_bg_fill = Color32::from_rgb(30, 41, 59);
    visuals.widgets.inactive.bg_stroke = Stroke::new(1.0, BORDER);
    visuals.widgets.inactive.fg_stroke = Stroke::new(1.0, TEXT_PRIMARY);
    visuals.widgets.hovered.bg_fill = Color32::from_rgb(51, 65, 85);
    visuals.widgets.hovered.weak_bg_fill = Color32::from_rgb(51, 65, 85);
    visuals.widgets.hovered.bg_stroke = Stroke::new(1.0, Color32::from_rgb(71, 85, 105));
    visuals.widgets.hovered.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.widgets.active.bg_fill = Color32::from_rgb(51, 65, 85);
    visuals.widgets.active.weak_bg_fill = Color32::from_rgb(51, 65, 85);
    visuals.widgets.active.fg_stroke = Stroke::new(1.0, Color32::WHITE);
    visuals.selection.bg_fill = Color32::from_rgb(15, 118, 110);
    visuals.selection.stroke = Stroke::new(1.0, ACCENT);
    ctx.set_visuals(visuals);

    ctx.all_styles_mut(|style| {
        style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        style.spacing.button_padding = egui::vec2(14.0, 8.0);
        style.spacing.interact_size.y = 34.0;
    });
}

fn card(ui: &mut egui::Ui, add_contents: impl FnOnce(&mut egui::Ui)) -> egui::Rect {
    egui::Frame::new()
        .fill(CARD)
        .stroke(Stroke::new(1.0, BORDER))
        .corner_radius(16)
        .inner_margin(egui::Margin::symmetric(18, 13))
        .show(ui, |ui| {
            // Stretch every card to the full column width, whatever its
            // contents happen to be.
            ui.set_min_width(ui.available_width());
            add_contents(ui);
        })
        .response
        .rect
}

fn section_label(ui: &mut egui::Ui, text: &str) {
    ui.label(
        RichText::new(text)
            .size(11.0)
            .strong()
            .color(TEXT_FAINT),
    );
    ui.add_space(6.0);
}

fn hint_box(ui: &mut egui::Ui, text: &str, accent: Color32) {
    egui::Frame::new()
        .fill(Color32::from_rgb(24, 30, 44))
        .stroke(Stroke::new(1.0, Color32::from_rgb(48, 58, 78)))
        .corner_radius(10)
        .inner_margin(egui::Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.add(
                egui::Label::new(RichText::new(text).size(12.5).color(accent)).wrap(),
            );
        });
}

fn error_banner(ui: &mut egui::Ui, message: &str) {
    egui::Frame::new()
        .fill(Color32::from_rgb(52, 20, 26))
        .stroke(Stroke::new(1.0, Color32::from_rgb(153, 45, 58)))
        .corner_radius(14)
        .inner_margin(egui::Margin::symmetric(18, 13))
        .show(ui, |ui| {
            ui.label(
                RichText::new("NEEDS ATTENTION")
                    .size(11.0)
                    .strong()
                    .color(RED),
            );
            ui.add_space(2.0);
            ui.add(
                egui::Label::new(
                    RichText::new(message)
                        .size(14.0)
                        .color(Color32::from_rgb(254, 215, 215)),
                )
                .wrap(),
            );
        });
}

fn header(ui: &mut egui::Ui, status: ServerStatus) {
    ui.horizontal(|ui| {
        ui.vertical(|ui| {
            ui.label(
                RichText::new("HomeTunes")
                    .size(30.0)
                    .strong()
                    .color(TEXT_PRIMARY),
            );
            ui.label(
                RichText::new("Your music, streamed privately to one phone.")
                    .size(13.5)
                    .color(TEXT_MUTED),
            );
        });
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            status_pill(ui, status);
        });
    });
}

fn status_color(status: ServerStatus) -> Color32 {
    match status {
        ServerStatus::Stopped => TEXT_MUTED,
        ServerStatus::Scanning => AMBER,
        ServerStatus::WaitingForPhone => BLUE,
        ServerStatus::Paired => GREEN,
        ServerStatus::Streaming => VIOLET,
        ServerStatus::Error => RED,
    }
}

fn status_pill(ui: &mut egui::Ui, status: ServerStatus) {
    let color = status_color(status);
    let fill = Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), 26);
    egui::Frame::new()
        .fill(fill)
        .stroke(Stroke::new(1.0, color.gamma_multiply(0.55)))
        .corner_radius(18)
        .inner_margin(egui::Margin::symmetric(13, 7))
        .show(ui, |ui| {
            ui.horizontal(|ui| {
                let (rect, _) =
                    ui.allocate_exact_size(egui::vec2(10.0, 10.0), egui::Sense::hover());
                ui.painter()
                    .circle_filled(rect.center(), 4.5, color);
                ui.add_space(1.0);
                ui.label(
                    RichText::new(status.label())
                        .size(13.0)
                        .strong()
                        .color(color),
                );
            });
        });
}

fn tailscale_status_text(enabled: bool, status: &TailscaleStatus) -> (String, Color32) {
    if !enabled {
        return ("Off".to_owned(), TEXT_MUTED);
    }
    if status.state == "NeedsLogin" {
        return ("Sign in required".to_owned(), AMBER);
    }
    if status.state == "NeedsMachineAuth" {
        return ("Waiting for approval in Tailscale".to_owned(), AMBER);
    }
    if !status.error.trim().is_empty() {
        return (status.error.clone(), RED);
    }
    if status.connected || status.state == "Running" {
        return match status.primary_tailscale_ip() {
            Some(ip) => (format!("Connected \u{00b7} {ip}"), GREEN),
            None => ("Connected".to_owned(), GREEN),
        };
    }
    if status.state == "Stopped" && !status.running && !status.signed_in {
        return ("Not signed in".to_owned(), TEXT_MUTED);
    }
    ("Connecting\u{2026}".to_owned(), BLUE)
}

fn tailscale_auth_text(enabled: bool, status: &TailscaleStatus) -> (String, Color32) {
    if status.state == "NeedsLogin" {
        return ("Sign in required".to_owned(), AMBER);
    }
    if status.state == "NeedsMachineAuth" {
        return ("Waiting for Tailscale approval".to_owned(), AMBER);
    }
    if status.connected && status.signed_in {
        return match status.primary_tailscale_ip() {
            Some(ip) => (format!("Signed in \u{00b7} {ip}"), GREEN),
            None => ("Signed in".to_owned(), GREEN),
        };
    }
    if status.signed_in {
        return ("Signed in".to_owned(), GREEN);
    }
    if enabled && (status.state == "Starting" || status.state == "NoState") {
        return ("Checking\u{2026}".to_owned(), BLUE);
    }
    ("Not signed in".to_owned(), TEXT_MUTED)
}

fn mode_button(ui: &mut egui::Ui, label: &str, selected: bool, enabled: bool) -> bool {
    let (fill, text_color, stroke) = if selected {
        (
            Color32::from_rgb(15, 78, 73),
            Color32::from_rgb(204, 251, 241),
            Stroke::new(1.5, ACCENT),
        )
    } else if enabled {
        (
            CARD_SOFT,
            TEXT_MUTED,
            Stroke::new(1.0, BORDER),
        )
    } else {
        (
            Color32::from_rgb(20, 28, 44),
            TEXT_FAINT,
            Stroke::new(1.0, Color32::from_rgb(30, 41, 59)),
        )
    };

    let width = if label.len() > 12 { 190.0 } else { 128.0 };
    let button = egui::Button::new(RichText::new(label).strong().size(13.5).color(text_color))
        .fill(fill)
        .stroke(stroke)
        .corner_radius(10)
        .min_size(egui::vec2(width, 36.0));

    if enabled {
        ui.add(button).clicked()
    } else {
        ui.add_enabled(false, button).clicked()
    }
}

fn stat(ui: &mut egui::Ui, label: &str, value: &str, value_color: Color32) {
    ui.vertical(|ui| {
        ui.label(
            RichText::new(value)
                .size(27.0)
                .strong()
                .color(value_color),
        );
        ui.label(RichText::new(label).size(12.0).color(TEXT_MUTED));
    });
}

// ---------------------------------------------------------------------------
// QR code rendering
// ---------------------------------------------------------------------------

fn qr_for<'a>(uri: &str, cache: &'a mut Option<QrCache>) -> Option<&'a QrCache> {
    let needs_update = cache
        .as_ref()
        .map(|cached| cached.uri != uri)
        .unwrap_or(true);
    if needs_update {
        let code = QrCode::new(uri.as_bytes()).ok()?;
        let width = code.width();
        let dark = code
            .to_colors()
            .into_iter()
            .map(|color| color == qrcode::Color::Dark)
            .collect();
        *cache = Some(QrCache {
            uri: uri.to_owned(),
            width,
            dark,
        });
    }
    cache.as_ref()
}

fn draw_qr(ui: &mut egui::Ui, qr: &QrCache) {
    let (rect, _) = ui.allocate_exact_size(egui::vec2(QR_SIDE, QR_SIDE), egui::Sense::hover());
    let painter = ui.painter();

    // White card behind the code, including the mandatory 4-module quiet zone.
    painter.rect_filled(rect, 12, Color32::WHITE);

    let total_modules = qr.width + QR_QUIET_MODULES * 2;
    let cell = QR_SIDE / total_modules as f32;
    let origin = rect.min
        + egui::vec2(
            QR_QUIET_MODULES as f32 * cell,
            QR_QUIET_MODULES as f32 * cell,
        );
    let dark = Color32::from_rgb(9, 13, 22);

    for y in 0..qr.width {
        for x in 0..qr.width {
            if qr.dark[y * qr.width + x] {
                let min = origin + egui::vec2(x as f32 * cell, y as f32 * cell);
                // A tiny overlap avoids hairline seams between modules at
                // fractional pixel sizes; it does not change the QR geometry.
                let max = min + egui::vec2(cell + 0.04, cell + 0.04);
                painter.rect_filled(egui::Rect::from_min_max(min, max), 0, dark);
            }
        }
    }
}
