//! MyMusicServer desktop window.
//!
//! The window is a WebView2 shell (wry + tao) showing the embedded HTML/CSS/JS
//! interface. All server work happens in the `mymusicserver` library on a
//! background runtime owned by `Backend`; the UI talks to it through a
//! loopback-only control API. Release builds use the Windows GUI subsystem, so
//! no console window appears.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use mymusicserver::backend::Backend;
use mymusicserver::core::Core;
use mymusicserver::desktop;
use mymusicserver::settings::{default_settings_path, migrate_legacy_data};
use std::sync::Arc;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoop};
use tao::window::{Icon, Theme, WindowBuilder};
use wry::WebViewBuilder;

fn main() {
    if let Err(message) = run() {
        let _ = rfd::MessageDialog::new()
            .set_title("MyMusicServer")
            .set_description(format!("MyMusicServer could not start:\n\n{message}"))
            .set_level(rfd::MessageLevel::Error)
            .show();
    }
}

fn run() -> Result<(), String> {
    migrate_legacy_data();
    let core = Core::load(default_settings_path());
    let backend = Arc::new(Backend::new(core, None));
    let control = desktop::start_control_server(Arc::downgrade(&backend))?;

    let event_loop = EventLoop::new();
    let mut builder = WindowBuilder::new()
        .with_title("MyMusicServer")
        .with_inner_size(LogicalSize::new(1120.0, 760.0))
        .with_min_inner_size(LogicalSize::new(900.0, 640.0))
        .with_resizable(true)
        .with_theme(Some(Theme::Dark));
    if let Some(icon) = app_icon() {
        builder = builder.with_window_icon(Some(icon));
    }
    let window = builder
        .build(&event_loop)
        .map_err(|error| format!("Could not create the window: {error}"))?;

    let origin = format!("http://127.0.0.1:{}", control.port);
    let navigation_origin = origin.clone();
    let webview = WebViewBuilder::new()
        .with_url(control.url())
        .with_background_color((11, 11, 13, 255))
        .with_devtools(cfg!(debug_assertions))
        .with_navigation_handler(move |target| target.starts_with(&navigation_origin))
        .with_new_window_req_handler(|_, _| wry::NewWindowResponse::Deny)
        .build(&window)
        .map_err(|error| format!("Could not create the app view: {error}"))?;

    // Once the event loop exits these owned values are dropped: tearing down
    // the view and backend closes the HTTP server and the bundled Tailscale
    // helper. Taking them on close also makes shutdown immediate.
    let mut webview = Some(webview);
    let mut backend = Some(backend);
    let window = Some(window);
    event_loop.run(move |event, _, control_flow| {
        *control_flow = ControlFlow::Wait;
        let _ = &window;
        if let Event::WindowEvent {
            event: WindowEvent::CloseRequested,
            ..
        } = event
        {
            let _ = webview.take();
            let _ = backend.take();
            *control_flow = ControlFlow::Exit;
        }
    });
}

/// Small procedural app icon: dark glass tile with an equalizer in the
/// mint-to-sky gradient used by the interface.
fn app_icon() -> Option<Icon> {
    const SIZE: i32 = 64;
    let mut rgba = vec![0u8; (SIZE * SIZE * 4) as usize];
    let bars: [(f32, f32); 4] = [(19.0, 18.0), (28.0, 30.0), (37.0, 38.0), (46.0, 24.0)];
    let bar_width = 5.0f32;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let px = x as f32 + 0.5;
            let py = y as f32 + 0.5;
            let distance = rounded_rect_sdf(px, py, 32.0, 32.0, 30.0, 30.0, 14.0);
            let alpha = (0.5 - distance).clamp(0.0, 1.0);
            if alpha <= 0.0 {
                continue;
            }

            let t = y as f32 / (SIZE - 1) as f32;
            let mut color = [
                27.0 - 12.0 * t,
                29.0 - 12.0 * t,
                36.0 - 15.0 * t,
            ];

            // Thin glass highlight along the rounded border.
            if distance > -1.7 {
                let edge = ((distance + 1.7) / 1.7).clamp(0.0, 1.0) * 0.16;
                for channel in &mut color {
                    *channel += (255.0 - *channel) * edge;
                }
            }

            // Equalizer bars, mint at the top fading to sky blue below.
            for (bar_x, bar_height) in bars {
                let bar_distance = rounded_rect_sdf(
                    px,
                    py,
                    bar_x,
                    32.0,
                    bar_width * 0.5,
                    bar_height * 0.5,
                    bar_width * 0.5,
                );
                let coverage = (0.5 - bar_distance).clamp(0.0, 1.0);
                if coverage > 0.0 {
                    let bar_t = ((py - (32.0 - bar_height * 0.5)) / bar_height).clamp(0.0, 1.0);
                    let bar = [
                        94.0 + (96.0 - 94.0) * bar_t,
                        234.0 + (165.0 - 234.0) * bar_t,
                        212.0 + (250.0 - 212.0) * bar_t,
                    ];
                    for channel in 0..3 {
                        color[channel] += (bar[channel] - color[channel]) * coverage;
                    }
                }
            }

            let index = ((y * SIZE + x) * 4) as usize;
            rgba[index] = color[0].round().clamp(0.0, 255.0) as u8;
            rgba[index + 1] = color[1].round().clamp(0.0, 255.0) as u8;
            rgba[index + 2] = color[2].round().clamp(0.0, 255.0) as u8;
            rgba[index + 3] = (alpha * 255.0).round() as u8;
        }
    }

    Icon::from_rgba(rgba, SIZE as u32, SIZE as u32).ok()
}

fn rounded_rect_sdf(px: f32, py: f32, cx: f32, cy: f32, hx: f32, hy: f32, radius: f32) -> f32 {
    let qx = (px - cx).abs() - (hx - radius);
    let qy = (py - cy).abs() - (hy - radius);
    let outside = (qx.max(0.0).powi(2) + qy.max(0.0).powi(2)).sqrt();
    outside + qx.max(qy).min(0.0) - radius
}
