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
use mymusicserver::settings::{default_settings_path, local_data_dir, migrate_legacy_data};
use std::sync::Arc;
use tao::dpi::LogicalSize;
use tao::event::{Event, WindowEvent};
use tao::event_loop::{ControlFlow, EventLoopBuilder};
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

    // Keep the WebView2 cache beside the app's other local data instead of
    // creating a "MyMusicServer.exe.WebView2" folder next to the executable.
    let webview_data = local_data_dir().join("WebView2");
    let _ = std::fs::create_dir_all(&webview_data);
    std::env::set_var("WEBVIEW2_USER_DATA_FOLDER", &webview_data);

    let core = Core::load(default_settings_path());
    let backend = Arc::new(Backend::new(core, None));
    let control = desktop::start_control_server(Arc::downgrade(&backend))?;

    let event_loop = EventLoopBuilder::<String>::with_user_event().build();
    let proxy = event_loop.create_proxy();
    let mut builder = WindowBuilder::new()
        .with_title("MyMusicServer")
        .with_inner_size(LogicalSize::new(385.0, 660.0))
        .with_resizable(false)
        .with_decorations(false)
        .with_always_on_top(true)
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
        .with_background_color((33, 33, 33, 255))
        .with_ipc_handler(move |request| {
            let _ = proxy.send_event(request.body().clone());
        })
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
        let mut close = matches!(
            event,
            Event::WindowEvent { event: WindowEvent::CloseRequested, .. }
        );
        if let (Event::UserEvent(command), Some(window)) = (&event, &window) {
            match command.as_str() {
                "drag" => {
                    let _ = window.drag_window();
                }
                "min" => window.set_minimized(true),
                "close" | "update_install" => close = true,
                _ => {}
            }
        }
        if close {
            let _ = webview.take();
            let _ = backend.take();
            *control_flow = ControlFlow::Exit;
        }
    });
}

/// Small procedural app icon: dark glass tile with an equalizer in the
/// white-to-grey gradient used by the interface.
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
                42.0 - 21.0 * t,
                42.0 - 21.0 * t,
                42.0 - 21.0 * t,
            ];

            // Thin glass highlight along the rounded border.
            if distance > -1.7 {
                let edge = ((distance + 1.7) / 1.7).clamp(0.0, 1.0) * 0.16;
                for channel in &mut color {
                    *channel += (255.0 - *channel) * edge;
                }
            }

            // Equalizer bars, white fading to grey.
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
                        249.0 - 100.0 * bar_t,
                        249.0 - 100.0 * bar_t,
                        249.0 - 100.0 * bar_t,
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
