//! JSON models shared by the HTTP API, the library and the desktop UI.

use serde::{Deserialize, Serialize};

/// Name reported by `GET /api/v1/status` and in the window title.
pub const SERVER_NAME: &str = "MyMusicServer";
/// Version reported by `GET /api/v1/status`.
pub const SERVER_VERSION: &str = env!("CARGO_PKG_VERSION");
/// Base path of the JSON API.
pub const API_BASE: &str = "/api/v1";

/// The public representation of a song. Internal fields (file path, search
/// index strings) never cross the API boundary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Song {
    pub id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub album_artist: String,
    pub track: Option<u32>,
    pub disc: Option<u32>,
    pub year: Option<u32>,
    pub genre: String,
    pub duration_ms: u64,
    pub mime: String,
    pub size: u64,
    pub has_cover: bool,
}

/// Response shape for both `GET /songs` and `GET /search`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SongListResponse {
    pub total: usize,
    pub library_version: u64,
    pub songs: Vec<Song>,
}

/// Response for `GET /status` (no API key required).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusResponse {
    pub name: String,
    pub version: String,
    pub paired: bool,
}

/// Request body for `POST /pair`.
#[derive(Debug, Clone, Deserialize)]
pub struct PairRequest {
    pub code: String,
    pub device_name: String,
}

/// Response body for a successful `POST /pair`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PairResponse {
    pub key: String,
}

/// Generic success response (used by `DELETE /pair`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OkResponse {
    pub ok: bool,
}

/// Every API error has this shape.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorResponse {
    pub error: String,
    pub message: String,
}
