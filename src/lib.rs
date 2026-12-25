//! MyMusicServer library.
//!
//! The binary (`MyMusicServer.exe`) is a thin WebView2 front-end around the
//! modules in this library: an embedded HTML/CSS/JS interface talks to a
//! loopback-only control server (`desktop`), while the background `backend`
//! actor owns the phone-facing HTTP server. Keeping the server logic in a
//! library makes it straightforward to exercise the API, pairing, search and
//! streaming code from automated tests.

pub mod api;
pub mod backend;
pub mod core;
pub mod covers;
pub mod desktop;
pub mod library;
pub mod metrics;
pub mod model;
pub mod net;
pub mod pairing;
pub mod settings;
pub mod tailscale;
pub mod updater;
