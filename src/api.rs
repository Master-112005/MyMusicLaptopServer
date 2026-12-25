//! HTTP API (`/api/v1`) built with axum.
//!
//! Public endpoints: `GET /status`, `POST /pair`. Every other endpoint requires
//! `Authorization: Bearer <key>`. Up to two phones can be paired at once; each
//! phone has its own key and `DELETE /pair` removes only the calling phone.
//! The media endpoints (`/stream` and `/cover`) also accept `?key=<key>` because
//! `<audio>` and `<img>` elements cannot set request headers; they send CORS
//! headers so a webview can use them directly. Audio is served by tower-http's
//! `ServeFile` (Range support, 64 KiB chunked reads); a thin body wrapper aborts
//! an in-flight stream as soon as the phone that opened it is removed.

use crate::core::{Core, UnpairError};
use crate::covers::CoverKey;
use crate::library::{read_cover, CoverData, SongEntry};
use crate::model::{
    ErrorResponse, OkResponse, PairRequest, PairResponse, SongListResponse, StatusResponse,
    SERVER_NAME, SERVER_VERSION,
};
use crate::net::is_allowed_peer;
use crate::pairing::{PairError, MAX_PAIRED_DEVICES};
use axum::body::Body;
use axum::extract::rejection::{JsonRejection, QueryRejection};
use axum::extract::{ConnectInfo, Path as AxumPath, Query, Request, State};
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use bytes::Bytes;
use http_body::{Body as HttpBody, Frame, SizeHint};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use tower::ServiceExt;
use tower_http::compression::predicate::{Predicate, SizeAbove};
use tower_http::compression::{CompressionLayer, CompressionLevel};
use tower_http::services::ServeFile;

pub const DEFAULT_PAGE_LIMIT: usize = 100;
pub const MAX_PAGE_LIMIT: usize = 1000;
pub const MAX_DEVICE_NAME_CHARS: usize = 80;
/// Read size for audio streaming. Larger reads mean fewer disk round trips.
const STREAM_CHUNK_BYTES: usize = 128 * 1024;

/// Build the complete axum router. Peer filtering is applied to every route.
pub fn router(core: Arc<Core>) -> Router {
    Router::new()
        .route("/api/v1/status", get(status))
        .route("/api/v1/pair", post(pair).delete(unpair))
        .route("/api/v1/songs", get(list_songs))
        .route("/api/v1/search", get(search_songs))
        .route(
            "/api/v1/songs/{id}/stream",
            get(stream_song).options(media_preflight),
        )
        .route(
            "/api/v1/songs/{id}/cover",
            get(cover_song).options(media_preflight),
        )
        .fallback(not_found)
        .method_not_allowed_fallback(method_not_allowed)
        .layer(middleware::map_response(utf8_json_charset))
        // Library pages shrink a lot with gzip, which Android asks for by
        // itself. Audio and images are already compressed and left alone.
        .layer(
            CompressionLayer::new()
                .quality(CompressionLevel::Fastest)
                .compress_when(SizeAbove::new(1024).and(is_json)),
        )
        .layer(middleware::from_fn(restrict_peer))
        .with_state(core)
}

fn is_json(
    _: StatusCode,
    _: axum::http::Version,
    headers: &HeaderMap,
    _: &axum::http::Extensions,
) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().starts_with(b"application/json"))
}

/// Every JSON response (success or error) gets an explicit `charset=utf-8`.
/// JSON is UTF-8 by default, but a few older clients (notably Windows
/// PowerShell 5.1) only decode it correctly when the header says so.
async fn utf8_json_charset(mut response: Response) -> Response {
    let is_plain_json = response
        .headers()
        .get(header::CONTENT_TYPE)
        .is_some_and(|value| value.as_bytes().eq_ignore_ascii_case(b"application/json"));
    if is_plain_json {
        response.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json; charset=utf-8"),
        );
    }
    response
}

/// Only private LAN, Tailscale, IPv6 private/link-local and loopback peers are
/// served. This is defence in depth on top of binding only to those interfaces.
async fn restrict_peer(request: Request, next: Next) -> Response {
    let peer_ip = request
        .extensions()
        .get::<ConnectInfo<SocketAddr>>()
        .map(|info| info.0.ip());
    match peer_ip {
        Some(ip) if is_allowed_peer(ip) => next.run(request).await,
        _ => ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden",
            "Connections are only accepted from private LAN, Tailscale, or localhost addresses.",
        )
        .into_response(),
    }
}

// ----------------------------------------------------------------------
// Error type
// ----------------------------------------------------------------------

#[derive(Debug)]
struct ApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
    headers: Vec<(HeaderName, HeaderValue)>,
}

impl ApiError {
    fn new(status: StatusCode, code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            code,
            message: message.into(),
            headers: Vec::new(),
        }
    }

    fn bad_request(message: impl Into<String>) -> Self {
        Self::new(StatusCode::BAD_REQUEST, "bad_request", message)
    }

    fn unauthorized(message: impl Into<String>) -> Self {
        let mut error = Self::new(StatusCode::UNAUTHORIZED, "unauthorized", message);
        error
            .headers
            .push((header::WWW_AUTHENTICATE, HeaderValue::from_static("Bearer")));
        error
    }

    fn not_found(message: impl Into<String>) -> Self {
        Self::new(StatusCode::NOT_FOUND, "not_found", message)
    }

    fn internal(message: impl Into<String>) -> Self {
        Self::new(StatusCode::INTERNAL_SERVER_ERROR, "internal_error", message)
    }

    fn with_header(mut self, name: HeaderName, value: HeaderValue) -> Self {
        self.headers.push((name, value));
        self
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let body = ErrorResponse {
            error: self.code.to_owned(),
            message: self.message,
        };
        let mut response = (self.status, Json(body)).into_response();
        for (name, value) in self.headers {
            response.headers_mut().insert(name, value);
        }
        response
    }
}

async fn not_found() -> ApiError {
    ApiError::not_found("The requested endpoint does not exist.")
}

async fn method_not_allowed() -> ApiError {
    ApiError::new(
        StatusCode::METHOD_NOT_ALLOWED,
        "method_not_allowed",
        "This HTTP method is not allowed for this endpoint.",
    )
}

// ----------------------------------------------------------------------
// Authentication helpers
// ----------------------------------------------------------------------

fn bearer_token(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, token) = value.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = token.trim();
    if token.is_empty() {
        None
    } else {
        Some(token)
    }
}

fn authorize(core: &Core, headers: &HeaderMap) -> Result<u64, ApiError> {
    let Some(token) = bearer_token(headers) else {
        return Err(ApiError::unauthorized(
            "Missing API key. Send an Authorization: Bearer <key> header.",
        ));
    };
    core.authenticate(token).map_err(|_| {
        ApiError::unauthorized("The API key is invalid or this phone has been unpaired.")
    })
}

/// Media requests may carry the key as `?key=<key>` instead of a header.
/// This exists for `<audio>`/`<img>` elements in the phone app, which cannot
/// attach an Authorization header. Only the stream and cover routes use it.
fn media_authorize(
    core: &Core,
    headers: &HeaderMap,
    query: &HashMap<String, String>,
) -> Result<u64, ApiError> {
    if let Some(token) = bearer_token(headers) {
        return core.authenticate(token).map_err(|_| {
            ApiError::unauthorized("The API key is invalid or this phone has been unpaired.")
        });
    }
    let Some(token) = query
        .get("key")
        .map(|value| value.trim())
        .filter(|value| !value.is_empty())
    else {
        return Err(ApiError::unauthorized(
            "Missing API key. Send an Authorization: Bearer <key> header or ?key=<key>.",
        ));
    };
    core.authenticate(token).map_err(|_| {
        ApiError::unauthorized("The API key is invalid or this phone has been unpaired.")
    })
}

/// CORS allow headers for direct media playback from the Android webview
/// (`https://localhost`) against the server's LAN address.
fn add_media_cors(headers: &mut HeaderMap) {
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_ORIGIN,
        HeaderValue::from_static("*"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static("GET, HEAD, OPTIONS"),
    );
    headers.insert(
        header::ACCESS_CONTROL_ALLOW_HEADERS,
        HeaderValue::from_static("Range, Authorization, If-Range"),
    );
    headers.insert(
        header::ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static("Content-Length, Content-Range, Accept-Ranges, Content-Type"),
    );
    headers.insert(header::ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
}

async fn media_preflight() -> Response {
    let mut response = Response::new(Body::empty());
    *response.status_mut() = StatusCode::NO_CONTENT;
    add_media_cors(response.headers_mut());
    response
}

// ----------------------------------------------------------------------
// Public endpoints
// ----------------------------------------------------------------------

async fn status(State(core): State<Arc<Core>>) -> Json<StatusResponse> {
    Json(StatusResponse {
        name: SERVER_NAME.to_owned(),
        version: SERVER_VERSION.to_owned(),
        paired: core.is_paired(),
    })
}

fn sanitize_device_name(raw: &str) -> Result<String, ApiError> {
    let without_controls: String = raw.chars().filter(|character| !character.is_control()).collect();
    let trimmed = without_controls.trim();
    if trimmed.is_empty() {
        return Err(ApiError::bad_request(
            "device_name must not be empty.",
        ));
    }
    if trimmed.chars().count() > MAX_DEVICE_NAME_CHARS {
        return Err(ApiError::bad_request(format!(
            "device_name must be {MAX_DEVICE_NAME_CHARS} characters or fewer."
        )));
    }
    Ok(trimmed.to_owned())
}

async fn pair(
    State(core): State<Arc<Core>>,
    payload: Result<Json<PairRequest>, JsonRejection>,
) -> Response {
    let Json(request) = match payload {
        Ok(payload) => payload,
        Err(rejection) => {
            return ApiError::new(
                rejection.status(),
                "bad_request",
                format!("Invalid JSON body: {}", rejection.body_text()),
            )
            .into_response();
        }
    };

    let device_name = match sanitize_device_name(&request.device_name) {
        Ok(name) => name,
        Err(error) => return error.into_response(),
    };

    match core.pair(request.code.trim(), &device_name) {
        Ok(key) => Json(PairResponse { key }).into_response(),
        Err(PairError::AlreadyPaired) => ApiError::new(
            StatusCode::CONFLICT,
            "already_paired",
            format!(
                "This server is already paired with {MAX_PAIRED_DEVICES} phones. Remove a phone before pairing another."
            ),
        )
        .into_response(),
        Err(PairError::WrongCode) => ApiError::new(
            StatusCode::UNAUTHORIZED,
            "invalid_code",
            "The pairing code is incorrect.",
        )
        .into_response(),
        Err(PairError::TooManyAttempts { retry_after_secs }) => ApiError::new(
            StatusCode::TOO_MANY_REQUESTS,
            "too_many_attempts",
            format!(
                "Too many wrong codes. A new code was generated; try again in {retry_after_secs} seconds."
            ),
        )
        .with_header(
            header::RETRY_AFTER,
            HeaderValue::from_str(&retry_after_secs.to_string())
                .unwrap_or_else(|_| HeaderValue::from_static("60")),
        )
        .into_response(),
        Err(PairError::Storage(message)) => {
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "storage_error", message).into_response()
        }
    }
}

// ----------------------------------------------------------------------
// Protected endpoints
// ----------------------------------------------------------------------

async fn unpair(State(core): State<Arc<Core>>, headers: HeaderMap) -> Response {
    let Some(token) = bearer_token(&headers) else {
        return ApiError::unauthorized(
            "Missing API key. Send an Authorization: Bearer <key> header.",
        )
        .into_response();
    };

    match core.unpair_with_key(token) {
        Ok(()) => Json(OkResponse { ok: true }).into_response(),
        Err(UnpairError::Unauthorized) => {
            // Return the same message as all other failed authentications.
            authorize(&core, &headers)
                .err()
                .unwrap_or_else(|| ApiError::unauthorized("The API key is invalid."))
                .into_response()
        }
        Err(UnpairError::Storage(message)) => {
            // The key is invalidated in memory even though saving failed.
            ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "storage_error", message).into_response()
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct Paging {
    offset: usize,
    limit: usize,
}

fn parse_paging(params: &HashMap<String, String>) -> Result<Paging, ApiError> {
    let offset = match params.get("offset") {
        None => 0,
        Some(text) => text
            .trim()
            .parse::<usize>()
            .map_err(|_| ApiError::bad_request("offset must be a non-negative integer."))?,
    };
    let limit = match params.get("limit") {
        None => DEFAULT_PAGE_LIMIT,
        Some(text) => text
            .trim()
            .parse::<usize>()
            .map_err(|_| ApiError::bad_request("limit must be a non-negative integer."))?,
    };
    Ok(Paging {
        offset,
        limit: limit.min(MAX_PAGE_LIMIT),
    })
}

fn parse_query(
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> Result<HashMap<String, String>, ApiError> {
    query
        .map(|Query(params)| params)
        .map_err(|rejection| ApiError::bad_request(format!("Invalid query string: {}", rejection.body_text())))
}

async fn list_songs(
    State(core): State<Arc<Core>>,
    headers: HeaderMap,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> Result<Json<SongListResponse>, ApiError> {
    authorize(&core, &headers)?;
    let params = parse_query(query)?;
    let paging = parse_paging(&params)?;
    let (total, library_version, songs) = core.songs_page(paging.offset, paging.limit);
    Ok(Json(SongListResponse {
        total,
        library_version,
        songs,
    }))
}

async fn search_songs(
    State(core): State<Arc<Core>>,
    headers: HeaderMap,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
) -> Result<Json<SongListResponse>, ApiError> {
    authorize(&core, &headers)?;
    let params = parse_query(query)?;
    let paging = parse_paging(&params)?;
    let text = params.get("q").map(String::as_str).unwrap_or("");
    let (total, library_version, songs) = core.search(text, paging.offset, paging.limit);
    Ok(Json(SongListResponse {
        total,
        library_version,
        songs,
    }))
}

// ----------------------------------------------------------------------
// Streaming with Range support and revocation
// ----------------------------------------------------------------------

struct StreamGuard {
    core: Arc<Core>,
    active: bool,
}

impl StreamGuard {
    fn new(core: Arc<Core>) -> Self {
        core.stream_started();
        Self { core, active: true }
    }

    fn release(&mut self) {
        if self.active {
            self.active = false;
            self.core.stream_finished();
        }
    }
}

impl Drop for StreamGuard {
    fn drop(&mut self) {
        self.release();
    }
}

/// Wraps tower-http's file body. Before every chunk it checks whether the
/// pairing epoch that authorized this stream is still current. Removing the
/// phone changes the epoch, so in-flight downloads end at the next poll and the
/// stream guard is released immediately.
struct GuardedBody<B> {
    inner: B,
    core: Arc<Core>,
    epoch: u64,
    /// `Core::revocation_count` when authorization was last confirmed.
    checked_at: Option<u64>,
    guard: Option<StreamGuard>,
    terminated: bool,
}

impl<B> GuardedBody<B> {
    fn new(inner: B, core: Arc<Core>, epoch: u64, guard: StreamGuard) -> Self {
        Self {
            inner,
            core,
            epoch,
            checked_at: None,
            guard: Some(guard),
            terminated: false,
        }
    }

    fn terminate(&mut self) {
        self.terminated = true;
        if let Some(mut guard) = self.guard.take() {
            guard.release();
        }
    }
}

impl<B> HttpBody for GuardedBody<B>
where
    B: HttpBody<Data = Bytes> + Unpin,
{
    type Data = Bytes;
    type Error = B::Error;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = self.get_mut();
        if this.terminated {
            return Poll::Ready(None);
        }
        let revocations = this.core.revocation_count();
        if this.checked_at != Some(revocations) {
            if !this.core.stream_authorized(this.epoch) {
                this.terminate();
                return Poll::Ready(None);
            }
            this.checked_at = Some(revocations);
        }
        match Pin::new(&mut this.inner).poll_frame(cx) {
            Poll::Ready(Some(Ok(frame))) => Poll::Ready(Some(Ok(frame))),
            Poll::Ready(Some(Err(error))) => {
                this.terminate();
                Poll::Ready(Some(Err(error)))
            }
            Poll::Ready(None) => {
                this.terminate();
                Poll::Ready(None)
            }
            Poll::Pending => Poll::Pending,
        }
    }

    fn is_end_stream(&self) -> bool {
        self.terminated || self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        if self.terminated {
            SizeHint::with_exact(0)
        } else {
            self.inner.size_hint()
        }
    }
}

/// `Core::resolve_song` touches the disk, which may be slow (a sleeping drive,
/// a cloud-synced folder), so it must not run on a network worker thread.
async fn resolve(core: &Arc<Core>, id: String) -> Option<SongEntry> {
    let core = core.clone();
    tokio::task::spawn_blocking(move || core.resolve_song(&id))
        .await
        .ok()
        .flatten()
}

async fn stream_song(
    State(core): State<Arc<Core>>,
    AxumPath(id): AxumPath<String>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
    request: Request,
) -> Response {
    let query = match parse_query(query) {
        Ok(query) => query,
        Err(error) => return error.into_response(),
    };
    let epoch = match media_authorize(&core, request.headers(), &query) {
        Ok(epoch) => epoch,
        Err(error) => return error.into_response(),
    };

    let Some(entry) = resolve(&core, id).await else {
        return ApiError::not_found(
            "Song not found. It may have been removed from the music folder; try Rescan.",
        )
        .into_response();
    };

    let is_head = request.method() == Method::HEAD;

    // ServeFile from tower-http handles Range / If-Range, 200, 206 and 416 and
    // reads the file in chunks through a ReaderStream.
    let serve_file = ServeFile::new(&entry.path).with_buf_chunk_size(STREAM_CHUNK_BYTES);
    let response = match serve_file.oneshot(request).await {
        Ok(response) => response,
        Err(infallible) => match infallible {},
    };

    let status = response.status();
    let (mut parts, body) = response.into_parts();

    if status == StatusCode::RANGE_NOT_SATISFIABLE {
        let content_range = parts.headers.get(header::CONTENT_RANGE).cloned();
        let accept_ranges = parts.headers.get(header::ACCEPT_RANGES).cloned();
        let mut error = ApiError::new(
            StatusCode::RANGE_NOT_SATISFIABLE,
            "range_not_satisfiable",
            "The requested byte range cannot be satisfied for this file.",
        )
        .into_response();
        if let Some(value) = content_range {
            error.headers_mut().insert(header::CONTENT_RANGE, value);
        }
        if let Some(value) = accept_ranges {
            error.headers_mut().insert(header::ACCEPT_RANGES, value);
        }
        add_media_cors(error.headers_mut());
        return error;
    }

    if status == StatusCode::NOT_FOUND {
        return ApiError::not_found("The song file is no longer available on disk.").into_response();
    }

    if status == StatusCode::PRECONDITION_FAILED {
        return ApiError::new(
            status,
            "precondition_failed",
            "A conditional request header could not be satisfied.",
        )
        .into_response();
    }

    if !matches!(
        status,
        StatusCode::OK | StatusCode::PARTIAL_CONTENT | StatusCode::NOT_MODIFIED
    ) {
        return ApiError::new(
            StatusCode::INTERNAL_SERVER_ERROR,
            "serve_error",
            format!("The song file could not be served (HTTP {}).", status.as_u16()),
        )
        .into_response();
    }

    // Make the audio type explicit and advertise Range support even if a
    // particular ServeFile branch omitted it.
    if matches!(status, StatusCode::OK | StatusCode::PARTIAL_CONTENT) {
        if let Ok(value) = HeaderValue::from_str(&entry.song.mime) {
            parts.headers.insert(header::CONTENT_TYPE, value);
        }
        parts
            .headers
            .insert(header::ACCEPT_RANGES, HeaderValue::from_static("bytes"));
    }
    add_media_cors(&mut parts.headers);

    if is_head || status == StatusCode::NOT_MODIFIED {
        return Response::from_parts(parts, Body::empty());
    }

    let guard = StreamGuard::new(core.clone());
    let guarded = GuardedBody::new(body, core.clone(), epoch, guard);
    Response::from_parts(parts, Body::new(guarded))
}

/// Shrinks a large cover. Anything that cannot be decoded, or would not get
/// smaller, is returned unchanged.
fn thumbnail(cover: CoverData, size: u32) -> CoverData {
    let Ok(picture) = image::load_from_memory(&cover.data) else {
        return cover;
    };
    if picture.width() <= size && picture.height() <= size {
        return cover;
    }
    let small = picture.thumbnail(size, size).into_rgb8();
    let mut data = Vec::new();
    let encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(&mut data, 82);
    if small.write_with_encoder(encoder).is_err() || data.len() >= cover.data.len() {
        return cover;
    }
    CoverData {
        mime: "image/jpeg".to_owned(),
        data,
    }
}

/// The cover for a song, from the cache or read and resized now. Also returns
/// the validator that lets a client keep its own copy.
async fn load_cover(
    core: &Arc<Core>,
    path: std::path::PathBuf,
    size: Option<u32>,
) -> Result<Option<(Arc<CoverData>, String)>, tokio::task::JoinError> {
    let stat_path = path.clone();
    let metadata = tokio::task::spawn_blocking(move || std::fs::metadata(stat_path)).await?;
    let Ok(metadata) = metadata else {
        return Ok(None);
    };
    let key = CoverKey {
        file_len: metadata.len(),
        modified: metadata.modified().ok(),
        size: size.unwrap_or(0),
        path,
    };
    let modified = key
        .modified
        .and_then(|time| time.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |age| age.as_nanos());
    let etag = format!("\"{:x}-{modified:x}-{}\"", key.file_len, key.size);

    if let Some(cover) = core.covers().get(&key) {
        return Ok(Some((cover, etag)));
    }
    // The semaphore is never closed, so this cannot fail in practice.
    let permit = core.covers().decoders.clone().acquire_owned().await.ok();
    // Another request may have produced it while this one was waiting.
    if let Some(cover) = core.covers().get(&key) {
        return Ok(Some((cover, etag)));
    }
    let core = core.clone();
    tokio::task::spawn_blocking(move || {
        // Held until the work ends, even if the phone gives up on the request.
        let _permit = permit;
        let cover = read_cover(&key.path)?;
        let cover = Arc::new(match size {
            Some(size) => thumbnail(cover, size),
            None => cover,
        });
        core.covers().insert(key, cover.clone());
        Some((cover, etag))
    })
    .await
}

async fn cover_song(
    State(core): State<Arc<Core>>,
    AxumPath(id): AxumPath<String>,
    query: Result<Query<HashMap<String, String>>, QueryRejection>,
    headers: HeaderMap,
) -> Response {
    let query = match parse_query(query) {
        Ok(query) => query,
        Err(error) => return error.into_response(),
    };
    if let Err(error) = media_authorize(&core, &headers, &query) {
        return error.into_response();
    }

    let Some(entry) = resolve(&core, id).await else {
        return ApiError::not_found(
            "Song not found. It may have been removed from the music folder; try Rescan.",
        )
        .into_response();
    };

    // `?size=N` returns a JPEG thumbnail no larger than N x N pixels.
    let size = query
        .get("size")
        .and_then(|value| value.parse::<u32>().ok())
        .map(|size| size.clamp(64, 1024));
    let cover = match load_cover(&core, entry.path, size).await {
        Ok(cover) => cover,
        Err(_) => {
            return ApiError::internal("Reading the embedded cover failed unexpectedly.")
                .into_response()
        }
    };

    let Some((cover, etag)) = cover else {
        return ApiError::new(
            StatusCode::NOT_FOUND,
            "cover_not_found",
            "This song has no embedded cover image.",
        )
        .into_response();
    };

    let unchanged = headers
        .get(header::IF_NONE_MATCH)
        .is_some_and(|value| value.as_bytes() == etag.as_bytes());
    let mut response = if unchanged {
        let mut response = Response::new(Body::empty());
        *response.status_mut() = StatusCode::NOT_MODIFIED;
        response
    } else {
        let content_type = HeaderValue::from_str(&cover.mime)
            .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"));
        // The body borrows the cached picture instead of copying it.
        let mut response = Response::new(Body::from(Bytes::from_owner(SharedCover(cover))));
        response
            .headers_mut()
            .insert(header::CONTENT_TYPE, content_type);
        response
    };
    let response_headers = response.headers_mut();
    if let Ok(value) = HeaderValue::from_str(&etag) {
        response_headers.insert(header::ETAG, value);
    }
    response_headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("private, max-age=3600"),
    );
    add_media_cors(response_headers);
    response
}

struct SharedCover(Arc<CoverData>);

impl AsRef<[u8]> for SharedCover {
    fn as_ref(&self) -> &[u8] {
        &self.0.data
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn test_cover() -> CoverData {
        let mut picture = image::RgbImage::new(400, 300);
        for (x, y, pixel) in picture.enumerate_pixels_mut() {
            *pixel = image::Rgb([
                ((x * 7) % 256) as u8,
                ((y * 5) % 256) as u8,
                ((x * y) % 256) as u8,
            ]);
        }
        let mut data = Vec::new();
        image::DynamicImage::ImageRgb8(picture)
            .write_to(&mut std::io::Cursor::new(&mut data), image::ImageFormat::Png)
            .unwrap();
        CoverData {
            mime: "image/png".to_owned(),
            data,
        }
    }

    #[test]
    fn cover_thumbnail_shrinks_large_images_and_keeps_unusable_input() {
        let cover = test_cover();
        let small = thumbnail(cover.clone(), 128);
        assert_eq!(small.mime, "image/jpeg");
        assert!(small.data.len() < cover.data.len());
        let decoded = image::load_from_memory(&small.data).unwrap();
        assert!(decoded.width() <= 128 && decoded.height() <= 128);

        let broken = CoverData {
            mime: "image/png".to_owned(),
            data: b"not an image".to_vec(),
        };
        assert_eq!(thumbnail(broken.clone(), 128), broken);
    }
}

