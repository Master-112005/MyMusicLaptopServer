//! End-to-end HTTP API tests against a real axum server on an ephemeral
//! loopback port, using the pre-built fixtures copied into temp folders.

mod common;

use common::{build_sample_library, copy_fixture, fixtures_dir};
use mymusicserver::api;
use mymusicserver::core::Core;
use mymusicserver::library::{read_cover, scan_folder, stable_id, UNKNOWN_ALBUM, UNKNOWN_ARTIST};
use mymusicserver::model::{
    OkResponse, PairResponse, Song, SongListResponse, StatusResponse, SERVER_NAME, SERVER_VERSION,
};
use mymusicserver::settings::{settings_path_in, AppSettings};
use http::Request;
use reqwest::{header, Client, StatusCode};
use serde_json::{json, Value};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tempfile::TempDir;
use tokio::sync::Barrier;
use tower::ServiceExt;

struct TestServer {
    settings_dir: TempDir,
    library: Option<(TempDir, PathBuf)>,
    core: Arc<Core>,
    base: String,
    client: Client,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    join: Option<tokio::task::JoinHandle<()>>,
}

impl TestServer {
    async fn spawn(
        settings_dir: TempDir,
        core: Arc<Core>,
        library: Option<(TempDir, PathBuf)>,
    ) -> Self {
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let app = api::router(core.clone());
        let (tx, rx) = tokio::sync::oneshot::channel::<()>();
        let join = tokio::spawn(async move {
            let _ = axum::serve(
                listener,
                app.into_make_service_with_connect_info::<SocketAddr>(),
            )
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
        });

        let client = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap();

        Self {
            settings_dir,
            library,
            core,
            base: format!("http://{addr}"),
            client,
            shutdown: Some(tx),
            join: Some(join),
        }
    }

    async fn fresh() -> Self {
        let settings_dir = tempfile::tempdir().unwrap();
        let core = Core::load(settings_path_in(settings_dir.path()));
        Self::spawn(settings_dir, core, None).await
    }

    async fn with_sample_library() -> Self {
        let (library_temp, library_path) = build_sample_library();
        let settings_dir = tempfile::tempdir().unwrap();
        let core = Core::load(settings_path_in(settings_dir.path()));
        core.replace_library(scan_folder(&library_path).unwrap());
        Self::spawn(settings_dir, core, Some((library_temp, library_path))).await
    }

    async fn with_big_library() -> Self {
        let library_temp = tempfile::tempdir().unwrap();
        let library_path = library_temp.path().join("Music");
        std::fs::create_dir_all(&library_path).unwrap();
        let fixtures = fixtures_dir();
        copy_fixture(&fixtures, &library_path, "03_sunrise.mp3", "Sunrise.mp3");
        copy_fixture(&fixtures, &library_path, "big.mp3", "Long Silence.mp3");
        let settings_dir = tempfile::tempdir().unwrap();
        let core = Core::load(settings_path_in(settings_dir.path()));
        core.replace_library(scan_folder(&library_path).unwrap());
        Self::spawn(settings_dir, core, Some((library_temp, library_path))).await
    }

    fn library_path(&self) -> &Path {
        &self.library.as_ref().expect("test server has a library").1
    }

    fn settings_path(&self) -> PathBuf {
        settings_path_in(self.settings_dir.path())
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    async fn post_pair(&self, code: &str, device_name: &str) -> reqwest::Response {
        self.client
            .post(self.url("/api/v1/pair"))
            .json(&json!({ "code": code, "device_name": device_name }))
            .send()
            .await
            .unwrap()
    }

    async fn pair(&self, device_name: &str) -> String {
        let code = self.core.pairing_code();
        let response = self.post_pair(&code, device_name).await;
        assert_eq!(response.status(), StatusCode::OK);
        let body: PairResponse = response.json().await.unwrap();
        body.key
    }

    async fn songs_with_key(&self, key: &str) -> SongListResponse {
        let response = self
            .client
            .get(self.url("/api/v1/songs?limit=1000"))
            .bearer_auth(key)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.json().await.unwrap()
    }

    async fn stop(&mut self) {
        if let Some(tx) = self.shutdown.take() {
            let _ = tx.send(());
        }
        if let Some(join) = self.join.take() {
            let _ = tokio::time::timeout(Duration::from_secs(5), join).await;
        }
    }
}

fn wrong_code_for(code: &str) -> String {
    if code == "000000" {
        "000001".to_owned()
    } else {
        "000000".to_owned()
    }
}

fn assert_exact_keys(value: &Value, expected: &[&str]) {
    let mut keys: Vec<&str> = value
        .as_object()
        .unwrap_or_else(|| panic!("expected a JSON object, got {value}"))
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    let mut expected_sorted = expected.to_vec();
    expected_sorted.sort_unstable();
    assert_eq!(keys, expected_sorted, "unexpected JSON object shape: {value}");
}

async fn assert_error(response: reqwest::Response, status: StatusCode, code: &str) -> Value {
    assert_eq!(response.status(), status);
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("")
        .to_owned();
    assert!(
        content_type.starts_with("application/json"),
        "error responses must be JSON, got {content_type:?}"
    );
    let body: Value = response.json().await.unwrap();
    assert_exact_keys(&body, &["error", "message"]);
    assert_eq!(body["error"], code, "unexpected error body: {body}");
    assert!(
        !body["message"].as_str().unwrap().is_empty(),
        "error message must not be empty"
    );
    body
}

async fn wait_until(mut predicate: impl FnMut() -> bool, timeout: Duration) -> bool {
    let started = Instant::now();
    loop {
        if predicate() {
            return true;
        }
        if started.elapsed() >= timeout {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

fn find_song<'a>(songs: &'a [Song], title: &str) -> &'a Song {
    songs
        .iter()
        .find(|song| song.title == title)
        .unwrap_or_else(|| panic!("song {title:?} not found"))
}

// ---------------------------------------------------------------------------
// Status and authentication
// ---------------------------------------------------------------------------

#[tokio::test]
async fn status_is_public_and_matches_the_contract() {
    let server = TestServer::fresh().await;

    let response = server
        .client
        .get(server.url("/api/v1/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(response
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("application/json"));
    let value: Value = response.json().await.unwrap();
    assert_exact_keys(&value, &["name", "version", "paired"]);
    let status: StatusResponse = serde_json::from_value(value).unwrap();
    assert_eq!(status.name, SERVER_NAME);
    assert_eq!(status.version, SERVER_VERSION);
    assert!(!status.paired);

    let key = server.pair("Pixel 9").await;
    let response = server
        .client
        .get(server.url("/api/v1/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let status: StatusResponse = response.json().await.unwrap();
    assert!(status.paired);

    // The key is still required for everything else.
    let response = server
        .client
        .get(server.url("/api/v1/songs"))
        .send()
        .await
        .unwrap();
    let error = assert_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;
    assert!(error["message"].as_str().unwrap().contains("API key"));

    let response = server
        .client
        .get(server.url("/api/v1/songs"))
        .header(header::AUTHORIZATION, format!("Bearer {key}"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn media_endpoints_accept_query_key_and_cors() {
    let server = TestServer::with_sample_library().await;
    let key = server.pair("Media Phone").await;
    let songs = server.core.songs_page(0, 100).2;
    let midnight = find_song(&songs, "Midnight City");
    let stream_path = format!("/api/v1/songs/{}/stream", midnight.id);
    let cover_path = format!("/api/v1/songs/{}/cover", midnight.id);

    // CORS preflight is answered for both media routes without a key.
    for path in [&stream_path, &cover_path] {
        let response = server
            .client
            .request(reqwest::Method::OPTIONS, server.url(path))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(
            response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
            "*"
        );
        let methods = response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_METHODS)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(methods.contains("GET") && methods.contains("HEAD") && methods.contains("OPTIONS"));
        let allowed_headers = response
            .headers()
            .get(header::ACCESS_CONTROL_ALLOW_HEADERS)
            .unwrap()
            .to_str()
            .unwrap();
        assert!(allowed_headers.contains("Range"));
    }

    // A plain media element cannot send Authorization; ?key= carries it instead.
    let response = server
        .client
        .get(server.url(&stream_path))
        .query(&[("key", key.as_str())])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "audio/mpeg"
    );
    assert_eq!(
        response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
        "*"
    );
    assert!(response
        .headers()
        .get(header::ACCESS_CONTROL_EXPOSE_HEADERS)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("Content-Range"));
    assert!(!response.bytes().await.unwrap().is_empty());

    // HEAD and byte ranges work with the query key too, so seeking stays fast.
    let response = server
        .client
        .head(server.url(&stream_path))
        .query(&[("key", key.as_str())])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::ACCEPT_RANGES).unwrap(),
        "bytes"
    );
    assert_eq!(
        response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
        "*"
    );
    assert!(response.bytes().await.unwrap().is_empty());

    let response = server
        .client
        .get(server.url(&stream_path))
        .query(&[("key", key.as_str())])
        .header(header::RANGE, "bytes=0-15")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert!(response
        .headers()
        .get(header::CONTENT_RANGE)
        .unwrap()
        .to_str()
        .unwrap()
        .starts_with("bytes 0-15/"));
    assert_eq!(
        response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
        "*"
    );
    assert_eq!(response.bytes().await.unwrap().len(), 16);

    // Cover art uses the same media auth and CORS headers.
    let response = server
        .client
        .get(server.url(&cover_path))
        .query(&[("key", key.as_str())])
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_eq!(
        response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
        "*"
    );
    assert!(!response.bytes().await.unwrap().is_empty());

    // Header auth still works on media and gets the same CORS headers.
    let response = server
        .client
        .get(server.url(&stream_path))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).unwrap(),
        "*"
    );

    // Missing, empty, or wrong query keys are rejected. A bad Authorization
    // header is not rescued by a valid query key.
    for query in [None, Some(""), Some("not-a-real-key")] {
        for path in [&stream_path, &cover_path] {
            let mut request = server.client.get(server.url(path));
            if let Some(value) = query {
                request = request.query(&[("key", value)]);
            }
            let response = request.send().await.unwrap();
            assert_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;
        }
    }
    let response = server
        .client
        .get(server.url(&stream_path))
        .query(&[("key", key.as_str())])
        .bearer_auth("not-a-real-key")
        .send()
        .await
        .unwrap();
    assert_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;

    // Only media routes accept the query key. JSON endpoints still require
    // the Authorization header.
    for (method, path) in [
        ("GET", "/api/v1/songs".to_owned()),
        ("GET", "/api/v1/search?q=midnight".to_owned()),
        ("DELETE", "/api/v1/pair".to_owned()),
    ] {
        let mut request = match method {
            "GET" => server.client.get(server.url(&path)),
            "DELETE" => server.client.delete(server.url(&path)),
            other => panic!("unexpected method {other}"),
        };
        request = request.query(&[("key", key.as_str())]);
        let response = request.send().await.unwrap();
        assert_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;
    }

    // Unpairing revokes the query key immediately.
    let response = server
        .client
        .delete(server.url("/api/v1/pair"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let response = server
        .client
        .get(server.url(&stream_path))
        .query(&[("key", key.as_str())])
        .send()
        .await
        .unwrap();
    assert_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;
}

#[tokio::test]
async fn protected_endpoints_require_a_valid_bearer_key() {
    let server = TestServer::with_sample_library().await;
    let songs = server.core.songs_page(0, 100).2;
    let midnight = find_song(&songs, "Midnight City").id.clone();
    let sunrise = find_song(&songs, "Sunrise").id.clone();

    let protected = [
        ("GET", "/api/v1/songs".to_owned()),
        ("GET", "/api/v1/search?q=midnight".to_owned()),
        ("GET", format!("/api/v1/songs/{sunrise}/stream")),
        ("GET", format!("/api/v1/songs/{midnight}/cover")),
        ("DELETE", "/api/v1/pair".to_owned()),
    ];

    for (method, path) in &protected {
        for authorization in [
            None,
            Some("Bearer not-a-real-key".to_owned()),
            Some("Bearer ".to_owned()),
            Some("Basic dXNlcjpwYXNz".to_owned()),
            Some("".to_owned()),
        ] {
            let mut request = match *method {
                "GET" => server.client.get(server.url(path)),
                "DELETE" => server.client.delete(server.url(path)),
                other => panic!("unexpected method {other}"),
            };
            if let Some(value) = authorization.as_deref() {
                request = request.header(header::AUTHORIZATION, value);
            }
            let response = request.send().await.unwrap();
            assert_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;
        }
    }
    assert!(!server.core.is_paired(), "failed auth must never pair the server");

    // With a valid key every protected endpoint works.
    let key = server.pair("Test Phone").await;

    let response = server
        .client
        .get(server.url("/api/v1/songs"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let response = server
        .client
        .get(server.url("/api/v1/search"))
        .query(&[("q", "midnight")])
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let response = server
        .client
        .get(server.url(&format!("/api/v1/songs/{sunrise}/stream")))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.bytes().await.unwrap().is_empty());

    let response = server
        .client
        .get(server.url(&format!("/api/v1/songs/{midnight}/cover")))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let response = server
        .client
        .delete(server.url("/api/v1/pair"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let ok: OkResponse = response.json().await.unwrap();
    assert!(ok.ok);
}

// ---------------------------------------------------------------------------
// Pairing
// ---------------------------------------------------------------------------

#[tokio::test]
async fn pairing_flow_stores_hashes_for_two_phones_and_rejects_a_third() {
    let server = TestServer::fresh().await;
    let code = server.core.pairing_code();
    assert_eq!(code.len(), 6);
    assert!(code.bytes().all(|b| b.is_ascii_digit()));
    assert!(!server.core.is_paired());

    // Wrong code -> 401 invalid_code, code stays the same for attempts 1..4.
    let wrong = wrong_code_for(&code);
    let response = server.post_pair(&wrong, "Intruder").await;
    assert_error(response, StatusCode::UNAUTHORIZED, "invalid_code").await;
    assert_eq!(server.core.pairing_code(), code);
    assert!(!server.core.is_paired());

    // Malformed bodies return JSON errors and never pair.
    let response = server
        .client
        .post(server.url("/api/v1/pair"))
        .header(header::CONTENT_TYPE, "application/json")
        .body("{ not valid json")
        .send()
        .await
        .unwrap();
    assert!(response.status().is_client_error());
    let body: Value = response.json().await.unwrap();
    assert_exact_keys(&body, &["error", "message"]);

    let response = server
        .client
        .post(server.url("/api/v1/pair"))
        .json(&json!({ "code": 123456, "device_name": "Phone" }))
        .send()
        .await
        .unwrap();
    assert!(response.status().is_client_error());
    let body: Value = response.json().await.unwrap();
    assert_exact_keys(&body, &["error", "message"]);

    let response = server.post_pair(&code, "   ").await;
    assert_error(response, StatusCode::BAD_REQUEST, "bad_request").await;

    let response = server.post_pair(&code, &"x".repeat(81)).await;
    assert_error(response, StatusCode::BAD_REQUEST, "bad_request").await;
    assert!(!server.core.is_paired());

    // Correct code pairs the phone. Only the key is returned.
    let response = server.post_pair(&code, "  Pixel 9  ").await;
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_exact_keys(&body, &["key"]);
    let pair: PairResponse = serde_json::from_value(body).unwrap();
    let key = pair.key;
    assert_eq!(key.len(), 64);
    assert!(key.bytes().all(|b| b.is_ascii_hexdigit()));
    assert!(server.core.is_paired());
    assert_eq!(server.core.paired_device().as_deref(), Some("Pixel 9"));

    // The key works, and wrong keys do not.
    let response = server
        .client
        .get(server.url("/api/v1/songs"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Only hashes of the keys are written to disk.
    let saved_text = std::fs::read_to_string(server.settings_path()).unwrap();
    assert!(!saved_text.contains(&key), "the raw key must never be on disk");
    let saved: AppSettings = serde_json::from_str(&saved_text).unwrap();
    assert_eq!(saved.pairing.devices.len(), 1);
    assert_eq!(saved.pairing.devices[0].device_name, "Pixel 9");
    let stored_hash = saved.pairing.devices[0].key_hash.clone();
    assert_eq!(stored_hash.len(), 64);
    assert_eq!(
        stored_hash,
        hex::encode(<sha2::Sha256 as sha2::Digest>::digest(key.as_bytes()))
    );
    assert!(saved.pairing.device_name.is_none());
    assert!(saved.pairing.key_hash.is_none());
    let saved_value: Value = serde_json::from_str(&saved_text).unwrap();
    assert_exact_keys(&saved_value["pairing"], &["devices"]);
    assert_exact_keys(
        &saved_value["pairing"]["devices"][0],
        &["device_name", "key_hash"],
    );

    // Pairing rotates the code, so the old code is no longer accepted.
    let rotated_code = server.core.pairing_code();
    assert_ne!(rotated_code, code);
    let response = server.post_pair(&code, "Second Phone").await;
    assert_error(response, StatusCode::UNAUTHORIZED, "invalid_code").await;

    // A second phone can pair with the fresh code and gets its own key.
    let response = server.post_pair(&rotated_code, "Second Phone").await;
    assert_eq!(response.status(), StatusCode::OK);
    let second: PairResponse = response.json().await.unwrap();
    let second_key = second.key;
    assert_eq!(second_key.len(), 64);
    assert_ne!(second_key, key);
    assert_eq!(
        server
            .core
            .paired_devices()
            .iter()
            .map(|device| device.device_name.as_str())
            .collect::<Vec<_>>(),
        vec!["Pixel 9", "Second Phone"]
    );

    // Both keys work independently.
    for device_key in [&key, &second_key] {
        let response = server
            .client
            .get(server.url("/api/v1/songs"))
            .bearer_auth(device_key)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }

    // Both slots are now full: every further attempt is refused with or
    // without the current code.
    let full_code = server.core.pairing_code();
    let response = server.post_pair(&full_code, "Third Phone").await;
    assert_error(response, StatusCode::CONFLICT, "already_paired").await;
    let response = server.post_pair(&wrong, "Third Phone").await;
    assert_error(response, StatusCode::CONFLICT, "already_paired").await;
    assert_eq!(server.core.paired_devices().len(), 2);

    let saved_text = std::fs::read_to_string(server.settings_path()).unwrap();
    assert!(!saved_text.contains(&key));
    assert!(!saved_text.contains(&second_key));
    let saved: AppSettings = serde_json::from_str(&saved_text).unwrap();
    assert_eq!(saved.pairing.devices.len(), 2);

    // A fresh load from the same settings folder restores both pairings and
    // accepts both stored keys.
    let restored = Core::load(settings_path_in(server.settings_dir.path()));
    assert_eq!(restored.paired_devices().len(), 2);
    assert_eq!(restored.paired_device().as_deref(), Some("Pixel 9"));
    assert!(restored.authenticate(&key).is_ok());
    assert!(restored.authenticate(&second_key).is_ok());
}

#[tokio::test]
async fn delete_pair_removes_only_the_calling_phone_and_remove_device_removes_one() {
    let server = TestServer::fresh().await;

    let first_code = server.core.pairing_code();
    let first_key = server.pair("First Phone").await;
    assert_ne!(server.core.pairing_code(), first_code);
    let second_code = server.core.pairing_code();
    let second_key = server.pair("Second Phone").await;
    assert_ne!(server.core.pairing_code(), second_code);
    let devices = server.core.paired_devices();
    assert_eq!(devices.len(), 2);
    let first_id = server.core.authenticate(&first_key).unwrap();
    let second_id = server.core.authenticate(&second_key).unwrap();
    assert_ne!(first_id, second_id);

    // The first phone unpairs itself: only its key stops working.
    let response = server
        .client
        .delete(server.url("/api/v1/pair"))
        .bearer_auth(&first_key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(server.core.paired_devices().len(), 1);
    assert_eq!(server.core.paired_device().as_deref(), Some("Second Phone"));
    let response = server
        .client
        .get(server.url("/api/v1/songs"))
        .bearer_auth(&first_key)
        .send()
        .await
        .unwrap();
    assert_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;
    let response = server
        .client
        .get(server.url("/api/v1/songs"))
        .bearer_auth(&second_key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // The freed slot accepts a new phone; removing it by id leaves the other
    // phone paired and revokes only the removed phone's key.
    let third_code = server.core.pairing_code();
    let third_key = server.pair("Third Phone").await;
    assert_ne!(server.core.pairing_code(), third_code);
    let third_id = server.core.authenticate(&third_key).unwrap();
    server.core.remove_device(third_id).unwrap();
    assert!(server.core.remove_device(third_id).is_err());
    assert_eq!(server.core.paired_devices().len(), 1);
    assert_eq!(server.core.paired_device().as_deref(), Some("Second Phone"));
    let response = server
        .client
        .get(server.url("/api/v1/songs"))
        .bearer_auth(&third_key)
        .send()
        .await
        .unwrap();
    assert_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;
    let response = server
        .client
        .get(server.url("/api/v1/songs"))
        .bearer_auth(&second_key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // The removal must be persisted: a restart keeps only the surviving phone.
    let restored = Core::load(settings_path_in(server.settings_dir.path()));
    assert_eq!(restored.paired_devices().len(), 1);
    assert_eq!(restored.paired_device().as_deref(), Some("Second Phone"));
    assert!(restored.authenticate(&second_key).is_ok());
    assert!(restored.authenticate(&third_key).is_err());
    assert!(restored.authenticate(&first_key).is_err());
}

#[tokio::test]
async fn pairing_survives_a_restart() {
    let settings_dir = tempfile::tempdir().unwrap();
    let settings_path = settings_path_in(settings_dir.path());
    let core = Core::load(&settings_path);
    let mut server = TestServer::spawn(settings_dir, core, None).await;
    let key = server.pair("Restart Phone").await;
    let settings_dir = server.settings_dir.path().to_path_buf();
    let saved = std::fs::read_to_string(server.settings_path()).unwrap();
    assert!(!saved.contains(&key));
    server.stop().await;

    // New process would run this: load settings from the same folder.
    let restored_core = Core::load(settings_path_in(&settings_dir));
    assert!(restored_core.is_paired());
    assert_eq!(
        restored_core.paired_device().as_deref(),
        Some("Restart Phone")
    );

    // Put the settings back into a fresh temp dir wrapper by loading the core
    // from the same path (the temp dir is still alive in `settings_dir`).
    let holder = tempfile::tempdir().unwrap();
    // `TestServer` owns its TempDir, so move the saved file into a new holder.
    std::fs::copy(settings_path_in(&settings_dir), settings_path_in(holder.path())).unwrap();
    let restored_core = Core::load(settings_path_in(holder.path()));
    assert!(restored_core.authenticate(&key).is_ok());
    let server = TestServer::spawn(holder, restored_core, None).await;

    let response = server
        .client
        .get(server.url("/api/v1/status"))
        .send()
        .await
        .unwrap();
    let status: StatusResponse = response.json().await.unwrap();
    assert!(status.paired);

    let response = server
        .client
        .get(server.url("/api/v1/songs"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // The restored phone does not fill both slots: one more phone can pair.
    let code = server.core.pairing_code();
    let response = server.post_pair(&code, "Another Phone").await;
    assert_eq!(response.status(), StatusCode::OK);
    let second: PairResponse = response.json().await.unwrap();
    let second_key = second.key;
    assert_ne!(second_key, key);
    let response = server.post_pair(&code, "Third Phone").await;
    assert_error(response, StatusCode::CONFLICT, "already_paired").await;

    // The old key can still unpair itself after the restart; the second
    // phone stays paired.
    let response = server
        .client
        .delete(server.url("/api/v1/pair"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let response = server
        .client
        .get(server.url("/api/v1/songs"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;
    let response = server
        .client
        .get(server.url("/api/v1/songs"))
        .bearer_auth(&second_key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

#[tokio::test]
async fn five_wrong_codes_lock_out_pairing_and_rotate_the_code() {
    let server = TestServer::fresh().await;
    let old_code = server.core.pairing_code();
    let wrong = wrong_code_for(&old_code);

    for attempt in 1..=5 {
        let response = server.post_pair(&wrong, "Attacker").await;
        // The fifth wrong attempt itself is still 401 and starts the lockout.
        assert_error(response, StatusCode::UNAUTHORIZED, "invalid_code").await;
        if attempt < 5 {
            assert_eq!(server.core.pairing_code(), old_code);
            assert!(server.core.lockout_remaining().is_none());
        }
    }

    let new_code = server.core.pairing_code();
    assert_eq!(new_code.len(), 6);
    assert!(new_code.bytes().all(|b| b.is_ascii_digit()));
    assert_ne!(new_code, old_code, "a new code must be generated");
    let remaining = server
        .core
        .lockout_remaining()
        .expect("pairing must be locked out after five wrong codes");
    assert!(remaining <= Duration::from_secs(60));
    assert!(remaining > Duration::from_secs(50));
    assert!(!server.core.is_paired());

    // Even the freshly generated code is refused during the lockout, with 429.
    let response = server.post_pair(&new_code, "Owner").await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let retry_after = response
        .headers()
        .get(header::RETRY_AFTER)
        .expect("429 must include Retry-After")
        .to_str()
        .unwrap()
        .to_owned();
    let retry_secs: u64 = retry_after.parse().expect("Retry-After must be seconds");
    assert!((1..=60).contains(&retry_secs), "Retry-After was {retry_secs}");
    let body = assert_error(response, StatusCode::TOO_MANY_REQUESTS, "too_many_attempts").await;
    assert!(body["message"].as_str().unwrap().contains("seconds"));
    assert!(
        server.core.lockout_remaining().is_some(),
        "a 429 attempt must not clear the lockout"
    );

    // The incorrect code is also 429, and nothing was persisted.
    let response = server.post_pair(&wrong, "Owner").await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    let response = server.post_pair("", "Owner").await;
    assert_eq!(response.status(), StatusCode::TOO_MANY_REQUESTS);
    assert!(server.core.settings_snapshot().pairing.devices.is_empty());
    assert!(!server.core.is_paired());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn simultaneous_pair_attempts_with_the_same_code_pair_exactly_one_phone() {
    let server = TestServer::fresh().await;
    let code = server.core.pairing_code();
    let contenders = 10usize;
    let barrier = Arc::new(Barrier::new(contenders));

    let mut tasks = tokio::task::JoinSet::new();
    for index in 0..contenders {
        let client = server.client.clone();
        let url = server.url("/api/v1/pair");
        let code = code.clone();
        let barrier = barrier.clone();
        tasks.spawn(async move {
            barrier.wait().await;
            let response = client
                .post(url)
                .json(&json!({ "code": code, "device_name": format!("Phone {index}") }))
                .send()
                .await
                .unwrap();
            let status = response.status();
            let body: Value = response.json().await.unwrap();
            (index, status, body)
        });
    }

    let mut winners: Vec<(usize, String)> = Vec::new();
    let mut invalid = 0usize;
    let mut locked_out = 0usize;
    while let Some(joined) = tasks.join_next().await {
        let (index, status, body) = joined.unwrap();
        match status {
            StatusCode::OK => {
                assert_exact_keys(&body, &["key"]);
                winners.push((index, body["key"].as_str().unwrap().to_owned()));
            }
            StatusCode::UNAUTHORIZED => {
                assert_eq!(
                    body["error"], "invalid_code",
                    "contender {index} has unexpected 401 body: {body}"
                );
                invalid += 1;
            }
            StatusCode::TOO_MANY_REQUESTS => {
                assert_eq!(
                    body["error"], "too_many_attempts",
                    "contender {index} has unexpected 429 body: {body}"
                );
                locked_out += 1;
            }
            other => panic!("unexpected status {other} for contender {index}: {body}"),
        }
    }

    // The code rotates on the first successful pair, so the single captured
    // code can never pair a second phone: exactly one contender wins. The
    // remaining stale attempts are counted as wrong codes and eventually
    // trip the lockout.
    assert_eq!(winners.len(), 1, "exactly one phone may pair per code");
    assert_eq!(invalid + locked_out, contenders - 1);
    assert_eq!(invalid, 5, "five stale attempts count as wrong codes");
    assert_eq!(locked_out, contenders - 6);

    let (winner_index, winner_key) = &winners[0];
    assert_eq!(
        server.core.paired_device().as_deref(),
        Some(format!("Phone {winner_index}").as_str())
    );
    assert!(server.core.authenticate(winner_key).is_ok());
    assert_eq!(server.core.paired_devices().len(), 1);

    // Immediately after the race the winner can use its key; a fresh code
    // remains available for the second phone slot.
    let response = server
        .client
        .get(server.url("/api/v1/songs"))
        .bearer_auth(winner_key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    let status: StatusResponse = server
        .client
        .get(server.url("/api/v1/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(status.paired);
}

#[tokio::test]
async fn delete_pair_unpairs_rotates_code_and_invalidates_key() {
    let server = TestServer::with_sample_library().await;
    let songs = server.core.songs_page(0, 100).2;
    let sunrise = find_song(&songs, "Sunrise").id.clone();
    let midnight = find_song(&songs, "Midnight City").id.clone();

    let old_code = server.core.pairing_code();
    let key = server.pair("Leaving Phone").await;

    // Wrong key cannot unpair.
    let response = server
        .client
        .delete(server.url("/api/v1/pair"))
        .bearer_auth("0".repeat(64))
        .send()
        .await
        .unwrap();
    assert_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;
    assert!(server.core.is_paired());

    // Right key unpairs and returns {ok: true}.
    let response = server
        .client
        .delete(server.url("/api/v1/pair"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body: Value = response.json().await.unwrap();
    assert_exact_keys(&body, &["ok"]);
    assert_eq!(body["ok"], true);

    // Immediately unpaired, key invalid, new code.
    assert!(!server.core.is_paired());
    let new_code = server.core.pairing_code();
    assert_eq!(new_code.len(), 6);
    assert_ne!(new_code, old_code);

    for (method, path) in [
        ("GET", "/api/v1/songs".to_owned()),
        ("GET", "/api/v1/search?q=a".to_owned()),
        ("GET", format!("/api/v1/songs/{sunrise}/stream")),
        ("GET", format!("/api/v1/songs/{midnight}/cover")),
        ("DELETE", "/api/v1/pair".to_owned()),
    ] {
        let request = match method {
            "GET" => server.client.get(server.url(&path)),
            "DELETE" => server.client.delete(server.url(&path)),
            _ => unreachable!(),
        };
        let response = request
            .bearer_auth(&key)
            .send()
            .await
            .unwrap_or_else(|error| panic!("{method} {path} failed: {error}"));
        assert_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;
    }

    // The old code no longer pairs; the new one does.
    if new_code != old_code {
        let response = server.post_pair(&old_code, "Old Code Phone").await;
        assert_error(response, StatusCode::UNAUTHORIZED, "invalid_code").await;
    }
    let new_key = server.pair("New Phone").await;
    assert_ne!(new_key, key);
    assert_eq!(server.core.paired_device().as_deref(), Some("New Phone"));

    let response = server
        .client
        .get(server.url("/api/v1/songs"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;

    let response = server
        .client
        .get(server.url("/api/v1/songs"))
        .bearer_auth(&new_key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
}

// ---------------------------------------------------------------------------
// Library listing and search over HTTP
// ---------------------------------------------------------------------------

#[tokio::test]
async fn songs_listing_returns_full_metadata_and_pagination_errors() {
    let server = TestServer::with_sample_library().await;
    let key = server.pair("Library Phone").await;

    let response = server
        .client
        .get(server.url("/api/v1/songs"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let value: Value = response.json().await.unwrap();
    assert_exact_keys(&value, &["total", "library_version", "songs"]);
    let listing: SongListResponse = serde_json::from_value(value).unwrap();
    assert_eq!(listing.total, 7);
    assert_eq!(listing.library_version, 1);
    assert_eq!(listing.songs.len(), 7);

    let song_value = serde_json::to_value(&listing.songs[0]).unwrap();
    assert_exact_keys(
        &song_value,
        &[
            "id",
            "title",
            "artist",
            "album",
            "album_artist",
            "track",
            "disc",
            "year",
            "genre",
            "duration_ms",
            "mime",
            "size",
            "has_cover",
        ],
    );

    // Exact metadata for the tagged MP3.
    let midnight = find_song(&listing.songs, "Midnight City");
    let relative = "M83/Hurry Up, We're Dreaming/01 - Midnight City.mp3";
    let file_size = std::fs::metadata(server.library_path().join(relative))
        .unwrap()
        .len();
    assert!((450..=800).contains(&midnight.duration_ms));
    assert_eq!(
        midnight,
        &Song {
            id: stable_id(relative),
            title: "Midnight City".to_owned(),
            artist: "M83".to_owned(),
            album: "Hurry Up, We're Dreaming".to_owned(),
            album_artist: "M83".to_owned(),
            track: Some(1),
            disc: Some(1),
            year: Some(2011),
            genre: "Synthwave".to_owned(),
            duration_ms: midnight.duration_ms,
            mime: "audio/mpeg".to_owned(),
            size: file_size,
            has_cover: true,
        }
    );

    // Exact metadata for the tagged M4A.
    let cafe = find_song(&listing.songs, "Café del Mar");
    assert_eq!(cafe.id, stable_id("Energy 52/Greatest Hits/02 - Café del Mar.m4a"));
    assert_eq!(cafe.artist, "Energy 52");
    assert_eq!(cafe.album, "Greatest Hits");
    assert_eq!(cafe.album_artist, "Various Artists");
    assert_eq!(cafe.track, Some(2));
    assert_eq!(cafe.disc, Some(1));
    assert_eq!(cafe.year, Some(1993));
    assert_eq!(cafe.genre, "Trance");
    assert_eq!(cafe.mime, "audio/mp4");
    assert!(cafe.has_cover);
    assert!((450..=800).contains(&cafe.duration_ms));

    // Fallback metadata.
    let untagged = find_song(&listing.songs, "untagged track");
    assert_eq!(untagged.artist, UNKNOWN_ARTIST);
    assert_eq!(untagged.album, UNKNOWN_ALBUM);
    assert_eq!(untagged.album_artist, "");
    assert_eq!(untagged.track, None);
    assert_eq!(untagged.disc, None);
    assert_eq!(untagged.year, None);
    assert_eq!(untagged.genre, "");
    assert_eq!(untagged.mime, "audio/mpeg");
    assert!(!untagged.has_cover);

    // Non-Latin metadata survives the API unchanged.
    let nochnaya = find_song(&listing.songs, "Ночная прогулка");
    assert_eq!(nochnaya.artist, "Кино");
    assert_eq!(nochnaya.album, "Группа крови");
    let yoru = find_song(&listing.songs, "夜の散歩");
    assert_eq!(yoru.artist, "宇多田ヒカル");
    assert_eq!(yoru.album, "Distance");
    assert_eq!(yoru.mime, "audio/mp4");

    // Paging.
    let response = server
        .client
        .get(server.url("/api/v1/songs?offset=2&limit=3"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    let page: SongListResponse = response.json().await.unwrap();
    assert_eq!(page.total, 7);
    assert_eq!(page.library_version, 1);
    assert_eq!(
        page.songs.iter().map(|s| &s.id).collect::<Vec<_>>(),
        listing.songs[2..5].iter().map(|s| &s.id).collect::<Vec<_>>()
    );

    let response = server
        .client
        .get(server.url("/api/v1/songs?offset=50&limit=10"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    let page: SongListResponse = response.json().await.unwrap();
    assert_eq!(page.total, 7);
    assert!(page.songs.is_empty());

    let response = server
        .client
        .get(server.url("/api/v1/songs?limit=0"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    let page: SongListResponse = response.json().await.unwrap();
    assert_eq!(page.total, 7);
    assert!(page.songs.is_empty());

    // Very large limits are clamped, not rejected.
    let response = server
        .client
        .get(server.url("/api/v1/songs?limit=999999"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let page: SongListResponse = response.json().await.unwrap();
    assert_eq!(page.songs.len(), 7);

    // Invalid pagination values -> 400 JSON.
    for query in [
        "offset=abc",
        "offset=-1",
        "limit=abc",
        "limit=-5",
        "offset=1.5",
    ] {
        let response = server
            .client
            .get(server.url(&format!("/api/v1/songs?{query}")))
            .bearer_auth(&key)
            .send()
            .await
            .unwrap();
        assert_error(response, StatusCode::BAD_REQUEST, "bad_request").await;
    }
}

#[tokio::test]
async fn search_endpoint_supports_unicode_ranking_and_paging() {
    let server = TestServer::with_sample_library().await;
    let key = server.pair("Search Phone").await;

    let search = |query: &str, extra: &'static str| {
        let client = server.client.clone();
        let url = format!("{}/api/v1/search?q={}&limit=100{}", server.base, query, extra);
        let key = key.clone();
        async move {
            let response = client.get(url).bearer_auth(key).send().await.unwrap();
            assert_eq!(response.status(), StatusCode::OK);
            response.json::<SongListResponse>().await.unwrap()
        }
    };

    // Basic title search.
    let result = search("midnight", "").await;
    assert_eq!(result.total, 1);
    assert_eq!(result.library_version, 1);
    assert_eq!(result.songs[0].title, "Midnight City");

    // Case- and accent-insensitive.
    for query in ["cafe", "CAF%C3%89", "Caf%C3%A9%20del%20Mar", "DEL%20MAR"] {
        let result = search(query, "").await;
        assert_eq!(result.total, 1, "query {query}");
        assert_eq!(result.songs[0].title, "Café del Mar", "query {query}");
    }

    // Artist, album and album artist searches.
    assert_eq!(search("m83", "").await.songs[0].title, "Midnight City");
    assert_eq!(search("hurry", "").await.songs[0].title, "Midnight City");
    assert_eq!(search("daybreak", "").await.songs[0].title, "Sunrise");
    assert_eq!(search("various", "").await.songs[0].title, "Café del Mar");

    // Ranking: title match, then artist match, then album match.
    let result = search("night", "").await;
    assert_eq!(result.total, 3);
    let titles: Vec<&str> = result.songs.iter().map(|s| s.title.as_str()).collect();
    assert_eq!(titles, vec!["Midnight City", "Wishmaster", "Sunrise"]);

    // Every query word must match somewhere.
    assert_eq!(search("midnight%20m83", "").await.total, 1);
    assert_eq!(search("night%20song", "").await.total, 1);
    assert_eq!(search("midnight%20nightwish", "").await.total, 0);
    assert_eq!(search("synthwave", "").await.total, 0);

    // Cyrillic and Japanese.
    assert_eq!(search("%D0%BD%D0%BE%D1%87%D0%BD%D0%B0%D1%8F", "").await.songs[0].title, "Ночная прогулка");
    assert_eq!(search("%D0%9A%D0%98%D0%9D%D0%9E", "").await.songs[0].title, "Ночная прогулка");
    assert_eq!(search("%E5%A4%9C", "").await.songs[0].title, "夜の散歩");
    assert_eq!(search("%E5%AE%87%E5%A4%9A%E7%94%B0", "").await.songs[0].title, "夜の散歩");

    // No match.
    let result = search("zzzzzz", "").await;
    assert_eq!(result.total, 0);
    assert!(result.songs.is_empty());

    // Missing or empty q behaves like an empty search (whole library).
    let response = server
        .client
        .get(server.url("/api/v1/search"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    let all: SongListResponse = response.json().await.unwrap();
    assert_eq!(all.total, 7);
    assert_eq!(all.songs.len(), 7);

    let result = search("", "").await;
    assert_eq!(result.total, 7);
    assert_eq!(
        result.songs.iter().map(|s| s.id.clone()).collect::<Vec<_>>(),
        all.songs.iter().map(|s| s.id.clone()).collect::<Vec<_>>()
    );

    // Search paging.
    let result = search("night", "&offset=1&limit=1").await;
    assert_eq!(result.total, 3);
    assert_eq!(result.songs.len(), 1);
    assert_eq!(result.songs[0].title, "Wishmaster");

    let result = search("night", "&offset=99&limit=10").await;
    assert_eq!(result.total, 3);
    assert!(result.songs.is_empty());

    // Invalid paging on /search is a JSON 400.
    for query in ["/api/v1/search?q=night&offset=abc", "/api/v1/search?q=night&limit=xyz"] {
        let response = server
            .client
            .get(server.url(query))
            .bearer_auth(&key)
            .send()
            .await
            .unwrap();
        assert_error(response, StatusCode::BAD_REQUEST, "bad_request").await;
    }

    // reqwest's proper query encoder handles non-ASCII queries too.
    let response = server
        .client
        .get(server.url("/api/v1/search"))
        .query(&[("q", "ночная прогулка")])
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let result: SongListResponse = response.json().await.unwrap();
    assert_eq!(result.total, 1);
    assert_eq!(result.songs[0].title, "Ночная прогулка");
}

#[tokio::test]
async fn rescan_updates_running_library_and_version() {
    let library_temp = tempfile::tempdir().unwrap();
    let library_path = library_temp.path().join("Music");
    std::fs::create_dir_all(&library_path).unwrap();
    let fixtures = fixtures_dir();
    let sunrise_file = copy_fixture(&fixtures, &library_path, "03_sunrise.mp3", "Sunrise.mp3");

    let settings_dir = tempfile::tempdir().unwrap();
    let core = Core::load(settings_path_in(settings_dir.path()));
    core.replace_library(scan_folder(&library_path).unwrap());
    let server = TestServer::spawn(settings_dir, core, Some((library_temp, library_path.clone()))).await;
    let key = server.pair("Rescan Phone").await;

    let listing = server.songs_with_key(&key).await;
    assert_eq!(listing.total, 1);
    assert_eq!(listing.library_version, 1);
    let sunrise_id = listing.songs[0].id.clone();
    assert_eq!(sunrise_id, stable_id("Sunrise.mp3"));

    // While the server keeps running, add a new song and a corrupt file.
    copy_fixture(&fixtures, &library_path, "01_midnight.mp3", "Midnight City.mp3");
    copy_fixture(&fixtures, &library_path, "corrupt.mp3", "Broken.mp3");
    assert!(server.core.replace_library(scan_folder(&library_path).unwrap()));

    let listing = server.songs_with_key(&key).await;
    assert_eq!(listing.total, 2);
    assert_eq!(listing.library_version, 2);
    assert_eq!(find_song(&listing.songs, "Sunrise").id, sunrise_id);
    let midnight_id = find_song(&listing.songs, "Midnight City").id.clone();
    assert_eq!(midnight_id, stable_id("Midnight City.mp3"));
    assert_eq!(server.core.library_counts(), (2, 1, 2));

    // A rescan with no filesystem changes keeps the version.
    assert!(!server.core.replace_library(scan_folder(&library_path).unwrap()));
    assert_eq!(server.core.library_counts(), (2, 1, 2));

    // Remove one song: the version bumps and its endpoints return 404 JSON.
    std::fs::remove_file(&sunrise_file).unwrap();
    assert!(server.core.replace_library(scan_folder(&library_path).unwrap()));
    let listing = server.songs_with_key(&key).await;
    assert_eq!(listing.total, 1);
    assert_eq!(listing.library_version, 3);
    assert_eq!(listing.songs[0].id, midnight_id);

    for path in [
        format!("/api/v1/songs/{sunrise_id}/stream"),
        format!("/api/v1/songs/{sunrise_id}/cover"),
    ] {
        let response = server
            .client
            .get(server.url(&path))
            .bearer_auth(&key)
            .send()
            .await
            .unwrap();
        assert_error(response, StatusCode::NOT_FOUND, "not_found").await;
    }

    // The remaining song still streams.
    let response = server
        .client
        .get(server.url(&format!("/api/v1/songs/{midnight_id}/stream")))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert!(!response.bytes().await.unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// Streaming
// ---------------------------------------------------------------------------

#[tokio::test]
async fn streaming_serves_full_files_with_correct_headers() {
    let server = TestServer::with_sample_library().await;
    let key = server.pair("Stream Phone").await;

    let songs = server.core.songs_page(0, 100).2;
    let midnight = find_song(&songs, "Midnight City");
    let cafe = find_song(&songs, "Café del Mar");

    let midnight_bytes = std::fs::read(
        server
            .library_path()
            .join("M83/Hurry Up, We're Dreaming/01 - Midnight City.mp3"),
    )
    .unwrap();
    let cafe_bytes = std::fs::read(
        server
            .library_path()
            .join("Energy 52/Greatest Hits/02 - Café del Mar.m4a"),
    )
    .unwrap();

    // Full MP3.
    let url = server.url(&format!("/api/v1/songs/{}/stream", midnight.id));
    let response = server
        .client
        .get(&url)
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "audio/mpeg"
    );
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_LENGTH)
            .unwrap()
            .to_str()
            .unwrap(),
        midnight_bytes.len().to_string()
    );
    assert_eq!(
        response.headers().get(header::ACCEPT_RANGES).unwrap(),
        "bytes"
    );
    let body = response.bytes().await.unwrap();
    assert_eq!(body.as_ref(), midnight_bytes.as_slice());

    // Full M4A.
    let url = server.url(&format!("/api/v1/songs/{}/stream", cafe.id));
    let response = server
        .client
        .get(&url)
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "audio/mp4"
    );
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_LENGTH)
            .unwrap()
            .to_str()
            .unwrap(),
        cafe_bytes.len().to_string()
    );
    assert_eq!(
        response.headers().get(header::ACCEPT_RANGES).unwrap(),
        "bytes"
    );
    let body = response.bytes().await.unwrap();
    assert_eq!(body.as_ref(), cafe_bytes.as_slice());

    // HEAD returns headers without a body.
    let url = server.url(&format!("/api/v1/songs/{}/stream", midnight.id));
    let response = server
        .client
        .head(&url)
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "audio/mpeg"
    );
    assert_eq!(
        response
            .headers()
            .get(header::CONTENT_LENGTH)
            .unwrap()
            .to_str()
            .unwrap(),
        midnight_bytes.len().to_string()
    );
    assert_eq!(
        response.headers().get(header::ACCEPT_RANGES).unwrap(),
        "bytes"
    );
    assert!(response.bytes().await.unwrap().is_empty());

    // Unknown and malicious song ids never resolve to files.
    for id in [
        "0".repeat(64),
        "midnight".to_owned(),
        "%2E%2E%2Fsettings.json".to_owned(),
        "..%5C..%5CCargo.toml".to_owned(),
    ] {
        let response = server
            .client
            .get(server.url(&format!("/api/v1/songs/{id}/stream")))
            .bearer_auth(&key)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::NOT_FOUND, "id {id}");
        let body: Value = response.json().await.unwrap();
        assert_exact_keys(&body, &["error", "message"]);
    }

    // Streams are fully released once read.
    assert!(
        wait_until(|| server.core.active_streams() == 0, Duration::from_secs(2)).await,
        "active stream count did not return to zero"
    );
}

#[tokio::test]
async fn streaming_supports_range_requests_and_416() {
    let server = TestServer::with_sample_library().await;
    let key = server.pair("Range Phone").await;

    let songs = server.core.songs_page(0, 100).2;
    let midnight = find_song(&songs, "Midnight City");
    let bytes = std::fs::read(
        server
            .library_path()
            .join("M83/Hurry Up, We're Dreaming/01 - Midnight City.mp3"),
    )
    .unwrap();
    let size = bytes.len();
    let url = server.url(&format!("/api/v1/songs/{}/stream", midnight.id));

    // bytes=0-99
    let response = server
        .client
        .get(&url)
        .bearer_auth(&key)
        .header(header::RANGE, "bytes=0-99")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "audio/mpeg"
    );
    assert_eq!(response.headers().get(header::ACCEPT_RANGES).unwrap(), "bytes");
    assert_eq!(
        response.headers().get(header::CONTENT_RANGE).unwrap().to_str().unwrap(),
        format!("bytes 0-99/{size}")
    );
    assert_eq!(
        response.headers().get(header::CONTENT_LENGTH).unwrap().to_str().unwrap(),
        "100"
    );
    assert_eq!(response.bytes().await.unwrap().as_ref(), &bytes[0..100]);

    // Open-ended range: bytes=100-
    let response = server
        .client
        .get(&url)
        .bearer_auth(&key)
        .header(header::RANGE, "bytes=100-")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers().get(header::CONTENT_RANGE).unwrap().to_str().unwrap(),
        format!("bytes 100-{}/{size}", size - 1)
    );
    assert_eq!(
        response.headers().get(header::CONTENT_LENGTH).unwrap().to_str().unwrap(),
        (size - 100).to_string()
    );
    assert_eq!(response.bytes().await.unwrap().as_ref(), &bytes[100..]);

    // Suffix range: bytes=-50
    let response = server
        .client
        .get(&url)
        .bearer_auth(&key)
        .header(header::RANGE, "bytes=-50")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers().get(header::CONTENT_RANGE).unwrap().to_str().unwrap(),
        format!("bytes {}-{}/{size}", size - 50, size - 1)
    );
    assert_eq!(
        response.headers().get(header::CONTENT_LENGTH).unwrap().to_str().unwrap(),
        "50"
    );
    assert_eq!(response.bytes().await.unwrap().as_ref(), &bytes[size - 50..]);

    // Single byte: bytes=0-0
    let response = server
        .client
        .get(&url)
        .bearer_auth(&key)
        .header(header::RANGE, "bytes=0-0")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers().get(header::CONTENT_RANGE).unwrap().to_str().unwrap(),
        format!("bytes 0-0/{size}")
    );
    assert_eq!(response.bytes().await.unwrap().as_ref(), &bytes[0..1]);

    // A last-byte position beyond the end is clamped by the HTTP Range spec.
    let response = server
        .client
        .get(&url)
        .bearer_auth(&key)
        .header(header::RANGE, &format!("bytes={}-{}", size - 10, size + 500))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers().get(header::CONTENT_RANGE).unwrap().to_str().unwrap(),
        format!("bytes {}-{}/{size}", size - 10, size - 1)
    );
    assert_eq!(response.bytes().await.unwrap().as_ref(), &bytes[size - 10..]);

    // Unsatisfiable range -> 416 with JSON error and Content-Range: bytes */size
    let response = server
        .client
        .get(&url)
        .bearer_auth(&key)
        .header(header::RANGE, &format!("bytes={}-", size + 1000))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::RANGE_NOT_SATISFIABLE);
    assert_eq!(
        response.headers().get(header::CONTENT_RANGE).unwrap().to_str().unwrap(),
        format!("bytes */{size}")
    );
    let content_type = response
        .headers()
        .get(header::CONTENT_TYPE)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    assert!(content_type.starts_with("application/json"));
    let body: Value = response.json().await.unwrap();
    assert_exact_keys(&body, &["error", "message"]);
    assert_eq!(body["error"], "range_not_satisfiable");

    // M4A ranges use the MP4 content type.
    let cafe = find_song(&songs, "Café del Mar");
    let response = server
        .client
        .get(server.url(&format!("/api/v1/songs/{}/stream", cafe.id)))
        .bearer_auth(&key)
        .header(header::RANGE, "bytes=0-15")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "audio/mp4"
    );
    assert_eq!(response.bytes().await.unwrap().len(), 16);

    assert!(wait_until(|| server.core.active_streams() == 0, Duration::from_secs(2)).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_streams_and_early_first_bytes() {
    let server = TestServer::with_big_library().await;
    let key = server.pair("Big File Phone").await;

    let songs = server.core.songs_page(0, 100).2;
    let big = find_song(&songs, "Long Silence");
    let size = big.size;
    assert!(size > 10_000_000, "big fixture should be several megabytes");
    let expected = std::fs::read(server.library_path().join("Long Silence.mp3")).unwrap();
    assert_eq!(expected.len() as u64, size);

    let url = server.url(&format!("/api/v1/songs/{}/stream", big.id));

    // Playback starts before the full file has been downloaded: headers and
    // the first chunk arrive quickly while the response is still incomplete.
    let started = Instant::now();
    let mut first = server
        .client
        .get(&url)
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    assert_eq!(first.content_length(), Some(size));
    let first_chunk = tokio::time::timeout(Duration::from_secs(5), first.chunk())
        .await
        .expect("first chunk should arrive promptly")
        .expect("first chunk should not fail")
        .expect("first chunk should not be empty");
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(
        first_chunk.len() < expected.len(),
        "first chunk should be a partial piece, got {} bytes",
        first_chunk.len()
    );

    assert!(
        wait_until(|| server.core.active_streams() >= 1, Duration::from_secs(2)).await,
        "the open stream should be counted as active"
    );

    // A second concurrent request (for example, prefetching the next track)
    // must be served at the same time.
    let second_client = server.client.clone();
    let second_url = url.clone();
    let second_key = key.clone();
    let second = tokio::spawn(async move {
        let response = second_client
            .get(&second_url)
            .bearer_auth(&second_key)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.content_length(), Some(size));
        response.bytes().await.unwrap()
    });

    assert!(
        wait_until(|| server.core.active_streams() == 2, Duration::from_secs(3)).await,
        "both concurrent streams should be active at once, saw {}",
        server.core.active_streams()
    );

    // Drain the first stream while the second is in flight.
    let mut received = first_chunk.to_vec();
    while let Some(chunk) = first.chunk().await.unwrap() {
        received.extend_from_slice(&chunk);
    }
    assert_eq!(received.len() as u64, size);
    assert_eq!(received, expected);

    let second_bytes = tokio::time::timeout(Duration::from_secs(20), second)
        .await
        .expect("second stream timed out")
        .unwrap();
    assert_eq!(second_bytes.len() as u64, size);
    assert_eq!(second_bytes.as_ref(), expected.as_slice());

    assert!(
        wait_until(|| server.core.active_streams() == 0, Duration::from_secs(2)).await,
        "active streams did not drop to zero, saw {}",
        server.core.active_streams()
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn remove_phone_aborts_inflight_streams() {
    let server = TestServer::with_big_library().await;
    let songs = server.core.songs_page(0, 100).2;
    let big = find_song(&songs, "Long Silence");
    let size = big.size;
    let url = server.url(&format!("/api/v1/songs/{}/stream", big.id));

    // --- Path 1: Remove Phone from the desktop UI (Core::remove_phone) -----
    let key = server.pair("Streaming Phone").await;
    let first_code = server.core.pairing_code();

    let mut response = server
        .client
        .get(&url)
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let first_chunk = tokio::time::timeout(Duration::from_secs(5), response.chunk())
        .await
        .expect("first chunk timed out")
        .unwrap()
        .unwrap();
    assert!(!first_chunk.is_empty());
    let mut received = first_chunk.len() as u64;
    assert!(wait_until(|| server.core.active_streams() >= 1, Duration::from_secs(2)).await);

    server.core.remove_phone().unwrap();

    // The key is invalid immediately, the code changed, and the open stream
    // ends well before all bytes were delivered.
    assert!(!server.core.is_paired());
    assert_ne!(server.core.pairing_code(), first_code);
    let drain = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match response.chunk().await {
                Ok(Some(chunk)) => received += chunk.len() as u64,
                Ok(None) => break,
                Err(_) => break,
            }
        }
    })
    .await;
    assert!(drain.is_ok(), "the revoked stream did not end promptly");
    assert!(
        received < size,
        "revoked stream must stop early, received {received} of {size} bytes"
    );
    assert!(
        wait_until(|| server.core.active_streams() == 0, Duration::from_secs(2)).await,
        "active streams did not drop to zero after Remove Phone"
    );

    let response = server
        .client
        .get(server.url("/api/v1/songs"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_error(response, StatusCode::UNAUTHORIZED, "unauthorized").await;

    // --- Path 2: the phone unpairs itself via DELETE /pair while streaming --
    let second_code = server.core.pairing_code();
    let key2 = server.pair("Second Phone").await;
    assert_ne!(server.core.pairing_code(), second_code);

    let mut response = server
        .client
        .get(&url)
        .bearer_auth(&key2)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let first_chunk = tokio::time::timeout(Duration::from_secs(5), response.chunk())
        .await
        .expect("first chunk timed out")
        .unwrap()
        .unwrap();
    let mut received2 = first_chunk.len() as u64;
    assert!(wait_until(|| server.core.active_streams() >= 1, Duration::from_secs(2)).await);

    let delete_response = server
        .client
        .delete(server.url("/api/v1/pair"))
        .bearer_auth(&key2)
        .send()
        .await
        .unwrap();
    assert_eq!(delete_response.status(), StatusCode::OK);
    assert!(!server.core.is_paired());
    assert_ne!(server.core.pairing_code(), second_code);

    let drain = tokio::time::timeout(Duration::from_secs(10), async {
        while let Some(chunk) = response_chunk(&mut response).await {
            received2 += chunk.len() as u64;
        }
    })
    .await;
    assert!(drain.is_ok(), "self-unpaired stream did not end promptly");
    assert!(
        received2 < size,
        "self-unpaired stream must stop early, received {received2} of {size} bytes"
    );
    assert!(
        wait_until(|| server.core.active_streams() == 0, Duration::from_secs(2)).await,
        "active streams did not drop to zero after DELETE /pair"
    );

    // The phone can pair again with the new code and stream normally.
    let key3 = server.pair("Re-paired Phone").await;
    let response = server
        .client
        .get(&url)
        .bearer_auth(&key3)
        .header(header::RANGE, "bytes=0-1023")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::PARTIAL_CONTENT);
    assert_eq!(response.bytes().await.unwrap().len(), 1024);
}

async fn response_chunk(response: &mut reqwest::Response) -> Option<bytes::Bytes> {
    match response.chunk().await {
        Ok(Some(chunk)) => Some(chunk),
        Ok(None) | Err(_) => None,
    }
}

// ---------------------------------------------------------------------------
// Covers, errors and peer filtering
// ---------------------------------------------------------------------------

#[tokio::test]
async fn covers_are_served_with_correct_type_or_404() {
    let server = TestServer::with_sample_library().await;
    let key = server.pair("Cover Phone").await;
    let songs = server.core.songs_page(0, 100).2;

    let midnight = find_song(&songs, "Midnight City");
    let sunrise = find_song(&songs, "Sunrise");
    let cafe = find_song(&songs, "Café del Mar");

    // PNG cover on the MP3.
    let expected_png = std::fs::read(fixtures_dir().join("cover.png")).unwrap();
    let response = server
        .client
        .get(server.url(&format!("/api/v1/songs/{}/cover", midnight.id)))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "image/png"
    );
    assert_eq!(
        response.headers().get(header::CONTENT_LENGTH).unwrap().to_str().unwrap(),
        expected_png.len().to_string()
    );
    assert_eq!(response.bytes().await.unwrap().as_ref(), expected_png.as_slice());

    // `?size=` never upscales an already-small cover, and a malformed size is
    // ignored instead of failing the request.
    for query in ["?size=512", "?size=not-a-number"] {
        let response = server
            .client
            .get(server.url(&format!(
                "/api/v1/songs/{}/cover{query}",
                midnight.id
            )))
            .bearer_auth(&key)
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(response.bytes().await.unwrap().as_ref(), expected_png.as_slice());
    }

    // The M4A cover type and bytes match what the library reads from the tags.
    let expected_cafe = read_cover(
        &server
            .library_path()
            .join("Energy 52/Greatest Hits/02 - Café del Mar.m4a"),
    )
    .expect("M4A has a cover");
    let response = server
        .client
        .get(server.url(&format!("/api/v1/songs/{}/cover", cafe.id)))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap().to_str().unwrap(),
        expected_cafe.mime
    );
    assert!(response.headers().get(header::CONTENT_TYPE).unwrap().to_str().unwrap().starts_with("image/"));
    assert_eq!(response.bytes().await.unwrap().as_ref(), expected_cafe.data.as_slice());

    // A song without an embedded cover -> 404 JSON with a clear error code.
    let response = server
        .client
        .get(server.url(&format!("/api/v1/songs/{}/cover", sunrise.id)))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    let body = assert_error(response, StatusCode::NOT_FOUND, "cover_not_found").await;
    assert!(body["message"].as_str().unwrap().contains("cover"));

    // Unknown song id -> 404 not_found, not cover_not_found.
    let response = server
        .client
        .get(server.url(&format!("/api/v1/songs/{}/cover", "f".repeat(64))))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_error(response, StatusCode::NOT_FOUND, "not_found").await;
}

#[tokio::test]
async fn errors_use_the_json_shape_for_unknown_routes_and_methods() {
    let server = TestServer::with_sample_library().await;
    let key = server.pair("Errors Phone").await;

    let response = server
        .client
        .get(server.url("/api/v1/does-not-exist"))
        .send()
        .await
        .unwrap();
    assert_error(response, StatusCode::NOT_FOUND, "not_found").await;

    let response = server
        .client
        .get(server.url("/"))
        .send()
        .await
        .unwrap();
    assert_error(response, StatusCode::NOT_FOUND, "not_found").await;

    let response = server
        .client
        .post(server.url("/api/v1/songs"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_error(response, StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed").await;

    let response = server
        .client
        .get(server.url("/api/v1/pair"))
        .send()
        .await
        .unwrap();
    assert_error(response, StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed").await;
}

#[tokio::test]
async fn peer_allowlist_is_enforced_by_the_router_middleware() {
    let settings_dir = tempfile::tempdir().unwrap();
    let core = Core::load(settings_path_in(settings_dir.path()));
    let app = api::router(core.clone());

    async fn get_status(app: &axum::Router, peer: Option<IpAddr>) -> axum::response::Response {
        let mut request = Request::builder()
            .uri("/api/v1/status")
            .body(axum::body::Body::empty())
            .unwrap();
        if let Some(peer) = peer {
            request
                .extensions_mut()
                .insert(axum::extract::ConnectInfo(SocketAddr::new(peer, 51234)));
        }
        app.clone().oneshot(request).await.unwrap()
    }

    for allowed in [
        "127.0.0.1",
        "::1",
        "192.168.1.25",
        "10.20.30.40",
        "172.20.10.2",
        "100.64.0.7",
        "100.101.102.103",
        "fd7a:115c:a1e0::42",
        "::ffff:192.168.1.25",
        "::ffff:100.64.0.7",
    ] {
        let peer: IpAddr = allowed.parse().unwrap();
        let response = get_status(&app, Some(peer)).await;
        assert_eq!(
            response.status(),
            StatusCode::OK,
            "peer {allowed} should be allowed"
        );
    }

    for denied in [
        "8.8.8.8",
        "1.1.1.1",
        "172.15.0.1",
        "172.32.0.1",
        "169.254.10.20",
        "100.63.0.1",
        "100.128.0.1",
        "203.0.113.9",
        "2001:4860:4860::8888",
        "::ffff:8.8.8.8",
    ] {
        let peer: IpAddr = denied.parse().unwrap();
        let response = get_status(&app, Some(peer)).await;
        assert_eq!(
            response.status(),
            StatusCode::FORBIDDEN,
            "peer {denied} must be refused"
        );
        let body = axum::body::to_bytes(response.into_body(), 16 * 1024)
            .await
            .unwrap();
        let value: Value = serde_json::from_slice(&body).unwrap();
        assert_exact_keys(&value, &["error", "message"]);
        assert_eq!(value["error"], "forbidden");
    }

    // Missing connection info is refused as well.
    let response = get_status(&app, None).await;
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    // Forbidden peers are refused even for protected endpoints and POST /pair
    // (before authentication or body handling).
    let mut request = Request::builder()
        .method("GET")
        .uri("/api/v1/songs")
        .body(axum::body::Body::empty())
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8)),
        40000,
    )));
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);

    let code = core.pairing_code();
    let mut request = Request::builder()
        .method("POST")
        .uri("/api/v1/pair")
        .header(header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(
            json!({ "code": code, "device_name": "Remote" }).to_string(),
        ))
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::new(203, 0, 113, 50)),
        40000,
    )));
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::FORBIDDEN);
    assert!(!core.is_paired(), "a refused peer must not be able to pair");

    // The same POST from a Tailscale peer succeeds.
    let mut request = Request::builder()
        .method("POST")
        .uri("/api/v1/pair")
        .header(header::CONTENT_TYPE, "application/json")
        .body(axum::body::Body::from(
            json!({ "code": code, "device_name": "Tailscale Phone" }).to_string(),
        ))
        .unwrap();
    request.extensions_mut().insert(axum::extract::ConnectInfo(SocketAddr::new(
        IpAddr::V4(Ipv4Addr::new(100, 101, 102, 103)),
        40000,
    )));
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 16 * 1024)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&body).unwrap();
    assert_exact_keys(&value, &["key"]);
    assert!(core.is_paired());
    assert_eq!(core.paired_device().as_deref(), Some("Tailscale Phone"));
}
