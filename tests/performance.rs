//! Regression tests for the server cache and transfer performance work.

mod common;

use common::{build_sample_library, copy_fixture, fixtures_dir};
use mymusicserver::api;
use mymusicserver::core::Core;
use mymusicserver::library::{
    load_index, save_index, scan_folder, scan_folder_reusing, stable_id,
};
use mymusicserver::settings::settings_path_in;
use reqwest::{header, Client, StatusCode};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;

struct TestServer {
    _settings: TempDir,
    _library: TempDir,
    core: Arc<Core>,
    base: String,
    client: Client,
    _shutdown: tokio::sync::oneshot::Sender<()>,
}

impl TestServer {
    async fn spawn(library: PathBuf, library_temp: TempDir) -> Self {
        let settings = tempfile::tempdir().unwrap();
        let core = Core::load(settings_path_in(settings.path()));
        core.replace_library(scan_folder(&library).unwrap());
        let listener = tokio::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .unwrap();
        let addr = listener.local_addr().unwrap();
        let app = api::router(core.clone());
        let (shutdown, rx) = tokio::sync::oneshot::channel::<()>();
        tokio::spawn(async move {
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
            _settings: settings,
            _library: library_temp,
            core,
            base: format!("http://{addr}"),
            client,
            _shutdown: shutdown,
        }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base, path)
    }

    async fn pair(&self) -> String {
        let code = self.core.pairing_code();
        let response = self
            .client
            .post(self.url("/api/v1/pair"))
            .json(&serde_json::json!({ "code": code, "device_name": "Perf Phone" }))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        response.json::<serde_json::Value>().await.unwrap()["key"]
            .as_str()
            .unwrap()
            .to_owned()
    }
}

#[test]
fn unchanged_files_are_reused_and_changed_files_are_read_again() {
    let (_temp, library) = build_sample_library();
    let first = scan_folder(&library).unwrap();
    assert!(first.entries.iter().all(|entry| entry.modified.is_some()));

    let second = scan_folder_reusing(&library, first.entries.clone()).unwrap();
    assert_eq!(second.entries.len(), first.entries.len());
    assert_eq!(second.skipped, first.skipped);
    for (before, after) in first.entries.iter().zip(&second.entries) {
        assert_eq!(before.song.id, after.song.id);
        assert_eq!(before.song.title, after.song.title);
        assert_eq!(before.path, after.path);
    }

    // Replace one song with a different recording; it must be parsed again.
    let target = library.join("M83/Hurry Up, We're Dreaming/01 - Midnight City.mp3");
    std::fs::copy(fixtures_dir().join("03_sunrise.mp3"), &target).unwrap();
    let target = std::fs::canonicalize(&target).unwrap();
    let third = scan_folder_reusing(&library, second.entries).unwrap();
    let changed = third
        .entries
        .iter()
        .find(|entry| entry.path == target)
        .unwrap();
    assert_eq!(changed.song.title, "Sunrise");
}

#[test]
fn saved_index_survives_a_round_trip_and_damage_is_ignored() {
    let (_temp, library) = build_sample_library();
    let scan = scan_folder(&library).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("library-index.json");

    save_index(&file, &scan.entries).unwrap();
    let loaded = load_index(&file);
    assert_eq!(loaded.len(), scan.entries.len());
    assert!(loaded.iter().zip(&scan.entries).all(|(saved, scanned)| {
        saved.song.id == scanned.song.id
            && saved.song.title == scanned.song.title
            && saved.path == scanned.path
    }));

    std::fs::write(&file, b"{not valid json").unwrap();
    assert!(load_index(&file).is_empty());
    assert!(load_index(&dir.path().join("missing.json")).is_empty());
}

#[tokio::test]
async fn library_pages_are_gzipped_and_covers_revalidate_with_etag() {
    let (library_temp, library) = build_sample_library();
    let server = TestServer::spawn(library, library_temp).await;
    let key = server.pair().await;

    let response = server
        .client
        .get(server.url("/api/v1/songs?limit=100"))
        .bearer_auth(&key)
        .header(header::ACCEPT_ENCODING, "gzip")
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_ENCODING).unwrap(),
        "gzip"
    );
    assert!(!response.bytes().await.unwrap().is_empty());

    let songs = server.core.songs_page(0, 100).2;
    let midnight = songs.iter().find(|song| song.title == "Midnight City").unwrap();
    let url = server.url(&format!("/api/v1/songs/{}/cover?size=256", midnight.id));
    let first = server
        .client
        .get(&url)
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let etag = first.headers().get(header::ETAG).unwrap().clone();
    let first_bytes = first.bytes().await.unwrap();

    // Served from the cover cache a second time with the same validator.
    let second = server
        .client
        .get(&url)
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    assert_eq!(second.headers().get(header::ETAG).unwrap(), &etag);
    assert_eq!(second.bytes().await.unwrap(), first_bytes);

    let cached = server
        .client
        .get(&url)
        .bearer_auth(&key)
        .header(header::IF_NONE_MATCH, etag)
        .send()
        .await
        .unwrap();
    assert_eq!(cached.status(), StatusCode::NOT_MODIFIED);
    assert!(cached.bytes().await.unwrap().is_empty());
}

#[tokio::test]
async fn removing_the_phone_cuts_an_open_stream() {
    let library_temp = tempfile::tempdir().unwrap();
    let library = library_temp.path().join("Music");
    std::fs::create_dir_all(&library).unwrap();
    copy_fixture(&fixtures_dir(), &library, "big.mp3", "Long Silence.mp3");
    let server = TestServer::spawn(library, library_temp).await;
    let key = server.pair().await;

    let id = stable_id("Long Silence.mp3");
    let url = server.url(&format!("/api/v1/songs/{id}/stream"));
    let mut response = server
        .client
        .get(&url)
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let first = tokio::time::timeout(Duration::from_secs(5), response.chunk())
        .await
        .unwrap()
        .unwrap();
    assert!(first.is_some());

    server.core.remove_phone().unwrap();
    let finished = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            match response.chunk().await {
                Ok(Some(_)) => continue,
                Ok(None) | Err(_) => return,
            }
        }
    })
    .await;
    assert!(finished.is_ok(), "stream kept running after the phone was removed");
}
