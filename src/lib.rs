//! HomeTunes server library.
//!
//! The binary (`HomeTunes.exe`) is a thin egui front-end around the modules in
//! this library. Keeping the server logic in a library makes it straightforward
//! to exercise the API, pairing, search and streaming code from automated tests.

pub mod api;
pub mod backend;
pub mod core;
pub mod library;
pub mod model;
pub mod net;
pub mod pairing;
pub mod settings;
pub mod tailscale;
