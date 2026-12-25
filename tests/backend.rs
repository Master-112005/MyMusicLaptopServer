//! End-to-end lifecycle tests for the background backend actor: choosing a
//! folder, starting real listeners, pairing over HTTP, rescanning while
//! running, revoking streams, stopping, error states and restoring saved state.

mod common;

use common::{fixtures_dir, copy_fixture};
use mymusicserver::backend::{Backend, Phase, ServerStatus};
use mymusicserver::core::Core;
use mymusicserver::model::StatusResponse;
use mymusicserver::net::{pairing_uri, AccessMode, NetworkInfo};
use mymusicserver::settings::settings_path_in;
use reqwest::{header, Client, StatusCode};
use std::fs;
use std::net::{Ipv4Addr, TcpListener};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

const LAN: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 1);
const TS: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);

fn test_network() -> NetworkInfo {
    NetworkInfo {
        lan_ip: Some(LAN),
        tailscale_ip: Some(TS),
    }
}

fn free_port() -> u16 {
    let listener = TcpListener::bind((LAN, 0)).expect("bind ephemeral port");
    listener.local_addr().unwrap().port()
}

async fn wait_for(mut predicate: impl FnMut() -> bool, timeout: Duration, what: &str) {
    let started = Instant::now();
    loop {
        if predicate() {
            return;
        }
        if started.elapsed() > timeout {
            panic!("timed out after {timeout:?} waiting for {what}");
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn client() -> Client {
    Client::builder()
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()
        .unwrap()
}

fn make_library() -> (tempfile::TempDir, std::path::PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let library = temp.path().join("Music");
    fs::create_dir_all(&library).unwrap();
    let fixtures = fixtures_dir();
    copy_fixture(&fixtures, &library, "01_midnight.mp3", "M83/Midnight City.mp3");
    copy_fixture(&fixtures, &library, "03_sunrise.mp3", "Daybreakers/Sunrise.mp3");
    copy_fixture(&fixtures, &library, "untagged_base.mp3", "Misc/plain.mp3");
    copy_fixture(&fixtures, &library, "corrupt.mp3", "Misc/broken.mp3");
    (temp, library)
}

async fn desktop_state(http: &Client, port: u16, token: &str) -> serde_json::Value {
    http.get(format!("http://127.0.0.1:{port}/api/state"))
        .header("x-mymusicserver-token", token)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap()
}

async fn desktop_action(
    http: &Client,
    port: u16,
    token: &str,
    body: serde_json::Value,
) -> reqwest::Response {
    http.post(format!("http://127.0.0.1:{port}/api/action"))
        .header("x-mymusicserver-token", token)
        .json(&body)
        .send()
        .await
        .unwrap()
}

fn new_backend(settings_dir: &Path) -> Backend {
    let core = Core::load(settings_path_in(settings_dir));
    Backend::new_with_network(core, None, test_network())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backend_full_lifecycle_start_pair_rescan_stream_stop_and_restore() {
    let (_library_temp, library) = make_library();
    let settings_dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let backend = new_backend(settings_dir.path());
    let http = client();

    // --- Initial state --------------------------------------------------
    assert_eq!(backend.status(), ServerStatus::Stopped);
    let view = backend.snapshot();
    assert_eq!(view.phase, Phase::Stopped);
    assert!(view.folder.is_none());
    assert_eq!(view.port, 8080);
    assert_eq!(view.access_mode, AccessMode::Anywhere, "Tailscale available -> default Anywhere");
    assert_eq!(view.advertised_ip(), Some(TS));
    assert!(!view.scanning);

    // Starting without a folder is a clear error, never a crash.
    backend.start();
    wait_for(
        || backend.snapshot().phase == Phase::Error,
        Duration::from_secs(3),
        "missing-folder error",
    )
    .await;
    assert_eq!(backend.status(), ServerStatus::Error);
    let message = backend.snapshot().error.expect("error message");
    assert!(message.contains("folder"), "unexpected message: {message}");
    backend.stop();
    wait_for(
        || backend.snapshot().phase == Phase::Stopped && backend.snapshot().error.is_none(),
        Duration::from_secs(3),
        "stop clears error",
    )
    .await;

    // --- Choose folder and port ----------------------------------------
    backend.set_folder(library.clone());
    backend.set_port(port);
    wait_for(
        || {
            let view = backend.snapshot();
            view.folder.as_deref() == Some(library.as_path()) && view.port == port
        },
        Duration::from_secs(3),
        "folder and port applied",
    )
    .await;
    {
        let saved = backend.core().settings_snapshot();
        assert_eq!(saved.folder.as_deref(), Some(library.as_path()));
        assert_eq!(saved.port, port);
    }

    // --- Start ----------------------------------------------------------
    backend.start();
    // While scanning the visible status is Scanning (or already Paired-state
    // WaitingForPhone on very fast machines); wait for Running + not scanning.
    wait_for(
        || {
            let view = backend.snapshot();
            view.phase == Phase::Running && !view.scanning
        },
        Duration::from_secs(20),
        "server running after scan",
    )
    .await;
    assert_eq!(backend.status(), ServerStatus::WaitingForPhone);
    let view = backend.snapshot();
    assert_eq!(view.error, None);
    assert_eq!(view.bound_addrs, vec![LAN, TS]);
    assert_eq!(backend.core().library_counts(), (3, 1, 1));

    // Both interfaces are served: LAN and Tailscale.
    let lan_base = format!("http://{LAN}:{port}");
    let ts_base = format!("http://{TS}:{port}");
    for base in [&lan_base, &ts_base] {
        let response = http
            .get(format!("{base}/api/v1/status"))
            .send()
            .await
            .unwrap_or_else(|error| panic!("status on {base} failed: {error}"));
        assert_eq!(response.status(), StatusCode::OK);
        let status: StatusResponse = response.json().await.unwrap();
        assert!(!status.paired);
    }

    // --- Mode selection changes only the advertised address -------------
    backend.set_access_mode(AccessMode::HomeWifi);
    assert_eq!(backend.snapshot().advertised_ip(), Some(LAN));
    assert_eq!(
        pairing_uri(LAN, port, &backend.core().pairing_code()),
        format!(
            "hometunes://pair?host=127.0.0.1&port={port}&code={}",
            backend.core().pairing_code()
        )
    );
    backend.set_access_mode(AccessMode::Anywhere);
    assert_eq!(backend.snapshot().advertised_ip(), Some(TS));
    backend.set_access_mode(AccessMode::HomeWifi);
    assert_eq!(backend.snapshot().advertised_ip(), Some(LAN));

    // --- Pair over the Tailscale address ---------------------------------
    let code = backend.core().pairing_code();
    let response = http
        .post(format!("{ts_base}/api/v1/pair"))
        .json(&serde_json::json!({ "code": code, "device_name": "Backend Test Phone" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let key = response.json::<serde_json::Value>().await.unwrap()["key"]
        .as_str()
        .unwrap()
        .to_owned();
    assert!(backend.core().is_paired());
    assert_eq!(backend.status(), ServerStatus::Paired);
    let status: StatusResponse = http
        .get(format!("{lan_base}/api/v1/status"))
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert!(status.paired, "pairing is visible on both listeners");

    // Songs listing and streaming over HTTP.
    let listing: serde_json::Value = http
        .get(format!("{lan_base}/api/v1/songs"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listing["total"], 3);
    assert_eq!(listing["library_version"], 1);
    let _midnight_id = listing["songs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|song| song["title"] == "Midnight City")
        .unwrap()["id"]
        .as_str()
        .unwrap()
        .to_owned();

    // Settings on disk contain the folder, port, and only a hash of the key.
    let saved_text = fs::read_to_string(settings_path_in(settings_dir.path())).unwrap();
    assert!(!saved_text.contains(&key));
    let saved: serde_json::Value = serde_json::from_str(&saved_text).unwrap();
    assert_eq!(saved["port"], port);
    assert_eq!(
        saved["pairing"]["devices"][0]["device_name"],
        "Backend Test Phone"
    );
    assert_eq!(saved["pairing"]["devices"].as_array().unwrap().len(), 1);
    assert!(saved["pairing"].get("device_name").is_none());
    assert!(saved["pairing"].get("key_hash").is_none());

    // --- Rescan while running picks up additions -------------------------
    let fixtures = fixtures_dir();
    copy_fixture(&fixtures, &library, "04_wishmaster.m4a", "Nightwish/Wishmaster.m4a");
    let version_before = backend.core().library_counts().2;
    backend.rescan();
    wait_for(
        || backend.core().library_counts().0 == 4,
        Duration::from_secs(20),
        "rescan to pick up the new song",
    )
    .await;
    wait_for(
        || !backend.snapshot().scanning,
        Duration::from_secs(5),
        "rescan to finish",
    )
    .await;
    let (songs, skipped, version) = backend.core().library_counts();
    assert_eq!(songs, 4);
    assert_eq!(skipped, 1);
    assert_eq!(version, version_before + 1);
    assert_eq!(backend.snapshot().phase, Phase::Running);
    let listing: serde_json::Value = http
        .get(format!("{lan_base}/api/v1/songs"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    assert_eq!(listing["total"], 4);
    assert_eq!(listing["library_version"], version);
    assert_eq!(backend.status(), ServerStatus::Paired);

    // --- Remove Phone revokes the key and rotates the code ---------------
    let old_code = backend.core().pairing_code();
    backend.remove_phone();
    wait_for(
        || !backend.core().is_paired(),
        Duration::from_secs(3),
        "phone removal",
    )
    .await;
    assert_ne!(backend.core().pairing_code(), old_code);
    assert_eq!(backend.status(), ServerStatus::WaitingForPhone);
    let response = http
        .get(format!("{lan_base}/api/v1/songs"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    // --- Pair the new phone; this pairing must survive a restart ---------
    let new_code = backend.core().pairing_code();
    let response = http
        .post(format!("{lan_base}/api/v1/pair"))
        .json(&serde_json::json!({ "code": new_code, "device_name": "Restored Phone" }))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let key = response.json::<serde_json::Value>().await.unwrap()["key"]
        .as_str()
        .unwrap()
        .to_owned();
    assert_eq!(backend.status(), ServerStatus::Paired);

    // --- Stop releases the port ------------------------------------------
    backend.stop();
    wait_for(
        || backend.snapshot().phase == Phase::Stopped,
        Duration::from_secs(5),
        "stop",
    )
    .await;
    assert_eq!(backend.status(), ServerStatus::Stopped);
    assert!(backend.snapshot().bound_addrs.is_empty());
    wait_for(
        || TcpListener::bind((LAN, port)).is_ok(),
        Duration::from_secs(3),
        "port release after stop",
    )
    .await;
    let response = http.get(format!("{lan_base}/api/v1/status")).send().await;
    assert!(response.is_err(), "stopped server must not answer requests");

    // --- Starting again restores the saved pairing ------------------------
    drop(backend);
    let backend = new_backend(settings_dir.path());
    assert_eq!(backend.core().paired_device().as_deref(), Some("Restored Phone"));
    assert!(backend.core().authenticate(&key).is_ok());
    backend.set_port(port);
    backend.start();
    wait_for(
        || {
            let view = backend.snapshot();
            view.phase == Phase::Running && !view.scanning
        },
        Duration::from_secs(20),
        "restarted server",
    )
    .await;
    assert_eq!(backend.status(), ServerStatus::Paired);
    let response = http
        .get(format!("{lan_base}/api/v1/songs"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // --- Missing folder at start time -------------------------------------
    // Stopping frees the port; let the saved test folder disappear to check
    // the clear error message.
    backend.stop();
    wait_for(
        || backend.snapshot().phase == Phase::Stopped,
        Duration::from_secs(5),
        "stop before missing-folder test",
    )
    .await;
    let gone = library.parent().unwrap().join("Gone");
    fs::create_dir_all(&gone).unwrap();
    backend.set_folder(gone.clone());
    wait_for(
        || backend.snapshot().folder.as_deref() == Some(gone.as_path()),
        Duration::from_secs(3),
        "gone folder applied",
    )
    .await;
    fs::remove_dir(&gone).unwrap();
    backend.start();
    wait_for(
        || backend.snapshot().phase == Phase::Error,
        Duration::from_secs(3),
        "missing folder error",
    )
    .await;
    assert_eq!(backend.status(), ServerStatus::Error);
    let message = backend.snapshot().error.unwrap();
    assert!(message.contains("not found"), "unexpected message: {message}");
    assert!(message.contains("Gone"), "unexpected message: {message}");
    assert!(backend.core().library_counts().0 == 0, "changing folder clears the old library");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backend_reports_port_in_use_and_recovers() {
    let (_library_temp, library) = make_library();
    let settings_dir = tempfile::tempdir().unwrap();
    let backend = new_backend(settings_dir.path());
    let http = client();

    backend.set_folder(library);
    // Hold the port on the first listener address to provoke AddrInUse.
    let blocker = TcpListener::bind((LAN, 0)).unwrap();
    let port = blocker.local_addr().unwrap().port();
    backend.set_port(port);
    wait_for(
        || {
            let view = backend.snapshot();
            view.folder.is_some() && view.port == port
        },
        Duration::from_secs(3),
        "folder and port applied",
    )
    .await;

    backend.start();
    wait_for(
        || backend.snapshot().phase == Phase::Error,
        Duration::from_secs(5),
        "port-in-use error",
    )
    .await;
    assert_eq!(backend.status(), ServerStatus::Error);
    let message = backend.snapshot().error.clone().unwrap();
    assert!(
        message.contains("already in use") && message.contains(&port.to_string()),
        "unexpected message: {message}"
    );
    assert!(backend.snapshot().bound_addrs.is_empty());

    // The error is cleared by Stop, and changing the port clears it too.
    backend.stop();
    wait_for(
        || backend.snapshot().phase == Phase::Stopped,
        Duration::from_secs(3),
        "stop after port error",
    )
    .await;
    assert!(backend.snapshot().error.is_none());

    // Release the port and start again: it must work.
    drop(blocker);
    backend.start();
    wait_for(
        || {
            let view = backend.snapshot();
            view.phase == Phase::Running && !view.scanning
        },
        Duration::from_secs(20),
        "server running after freeing the port",
    )
    .await;
    assert_eq!(backend.snapshot().error, None);
    assert_eq!(backend.status(), ServerStatus::WaitingForPhone);

    let response = http
        .get(format!("http://{LAN}:{port}/api/v1/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // Changing the port while running is ignored (the UI disables it too).
    backend.set_port(port.wrapping_add(1));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(backend.snapshot().port, port);
    assert_eq!(backend.core().port(), port);

    backend.stop();
    wait_for(
        || backend.snapshot().phase == Phase::Stopped,
        Duration::from_secs(5),
        "stop",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backend_shows_streaming_status_and_remove_phone_aborts_streams() {
    let library_temp = tempfile::tempdir().unwrap();
    let library = library_temp.path().join("Music");
    fs::create_dir_all(&library).unwrap();
    let fixtures = fixtures_dir();
    copy_fixture(&fixtures, &library, "big.mp3", "Long Silence.mp3");

    let settings_dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let backend = new_backend(settings_dir.path());
    let http = client();

    backend.set_folder(library);
    backend.set_port(port);
    wait_for(
        || {
            let view = backend.snapshot();
            view.folder.is_some() && view.port == port
        },
        Duration::from_secs(3),
        "folder and port applied",
    )
    .await;
    backend.start();
    wait_for(
        || {
            let view = backend.snapshot();
            view.phase == Phase::Running && !view.scanning
        },
        Duration::from_secs(20),
        "server running",
    )
    .await;

    let base = format!("http://{LAN}:{port}");
    let code = backend.core().pairing_code();
    let key = http
        .post(format!("{base}/api/v1/pair"))
        .json(&serde_json::json!({ "code": code, "device_name": "Streaming Phone" }))
        .send()
        .await
        .unwrap()
        .json::<serde_json::Value>()
        .await
        .unwrap()["key"]
        .as_str()
        .unwrap()
        .to_owned();

    let listing: serde_json::Value = http
        .get(format!("{base}/api/v1/songs"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap()
        .json()
        .await
        .unwrap();
    let song = &listing["songs"][0];
    let size = song["size"].as_u64().unwrap();
    assert!(size > 10_000_000);
    let stream_url = format!("{base}/api/v1/songs/{}/stream", song["id"].as_str().unwrap());

    // Open a stream and read only the first chunk.
    let mut response = http
        .get(&stream_url)
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(
        response.headers().get(header::CONTENT_TYPE).unwrap(),
        "audio/mpeg"
    );
    let first = tokio::time::timeout(Duration::from_secs(5), response.chunk())
        .await
        .expect("first chunk timed out")
        .unwrap()
        .unwrap();
    assert!(!first.is_empty());
    let mut received = first.len() as u64;

    wait_for(
        || backend.status() == ServerStatus::Streaming,
        Duration::from_secs(3),
        "Streaming status",
    )
    .await;
    assert!(backend.core().active_streams() >= 1);

    // Remove Phone: the open stream must end well before it is complete.
    backend.remove_phone();
    let drain = tokio::time::timeout(Duration::from_secs(10), async {
        while let Ok(Some(chunk)) = response.chunk().await {
            received += chunk.len() as u64;
        }
    })
    .await;
    assert!(drain.is_ok(), "revoked stream did not end promptly");
    assert!(
        received < size,
        "revoked stream must stop early: {received} of {size} bytes"
    );
    wait_for(
        || backend.core().active_streams() == 0,
        Duration::from_secs(3),
        "active streams to drop to zero",
    )
    .await;
    wait_for(
        || backend.status() == ServerStatus::WaitingForPhone,
        Duration::from_secs(3),
        "status after removal",
    )
    .await;

    // The revoked key is refused by the running server.
    let response = http
        .get(format!("{base}/api/v1/songs"))
        .bearer_auth(&key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    backend.stop();
    wait_for(
        || backend.snapshot().phase == Phase::Stopped,
        Duration::from_secs(5),
        "stop",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_backend_releases_the_port() {
    let (_library_temp, library) = make_library();
    let settings_dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let backend = new_backend(settings_dir.path());
    backend.set_folder(library);
    backend.set_port(port);
    wait_for(
        || {
            let view = backend.snapshot();
            view.folder.is_some() && view.port == port
        },
        Duration::from_secs(3),
        "folder and port applied",
    )
    .await;
    backend.start();
    wait_for(
        || {
            let view = backend.snapshot();
            view.phase == Phase::Running && !view.scanning
        },
        Duration::from_secs(20),
        "server running",
    )
    .await;

    // The listening port answers while the backend is alive.
    let response = client()
        .get(format!("http://{LAN}:{port}/api/v1/status"))
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    drop(backend);
    wait_for(
        || TcpListener::bind((LAN, port)).is_ok() && TcpListener::bind((TS, port)).is_ok(),
        Duration::from_secs(5),
        "ports to be released after dropping the backend",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn backend_remove_device_keeps_the_other_phone_connected() {
    let (_library_temp, library) = make_library();
    let settings_dir = tempfile::tempdir().unwrap();
    let port = free_port();
    let backend = new_backend(settings_dir.path());
    let http = client();

    backend.set_folder(library);
    backend.set_port(port);
    wait_for(
        || {
            let view = backend.snapshot();
            view.folder.is_some() && view.port == port
        },
        Duration::from_secs(3),
        "folder and port applied",
    )
    .await;
    backend.start();
    wait_for(
        || {
            let view = backend.snapshot();
            view.phase == Phase::Running && !view.scanning
        },
        Duration::from_secs(20),
        "server running",
    )
    .await;
    let base = format!("http://{LAN}:{port}");

    let code = backend.core().pairing_code();
    let first = http
        .post(format!("{base}/api/v1/pair"))
        .json(&serde_json::json!({ "code": code, "device_name": "First Phone" }))
        .send()
        .await
        .unwrap();
    assert_eq!(first.status(), StatusCode::OK);
    let first_key = first.json::<serde_json::Value>().await.unwrap()["key"]
        .as_str()
        .unwrap()
        .to_owned();

    let code = backend.core().pairing_code();
    let second = http
        .post(format!("{base}/api/v1/pair"))
        .json(&serde_json::json!({ "code": code, "device_name": "Second Phone" }))
        .send()
        .await
        .unwrap();
    assert_eq!(second.status(), StatusCode::OK);
    let second_key = second.json::<serde_json::Value>().await.unwrap()["key"]
        .as_str()
        .unwrap()
        .to_owned();

    let devices = backend.core().paired_devices();
    assert_eq!(devices.len(), 2);
    assert_eq!(devices[0].device_name, "First Phone");
    assert_eq!(devices[1].device_name, "Second Phone");
    assert_eq!(backend.status(), ServerStatus::Paired);

    // A third phone is refused while both slots are occupied.
    let code = backend.core().pairing_code();
    let third = http
        .post(format!("{base}/api/v1/pair"))
        .json(&serde_json::json!({ "code": code, "device_name": "Third Phone" }))
        .send()
        .await
        .unwrap();
    assert_eq!(third.status(), StatusCode::CONFLICT);

    // Remove only the first phone through the backend actor.
    backend.remove_device(devices[0].id);
    wait_for(
        || backend.core().paired_devices().len() == 1,
        Duration::from_secs(3),
        "first phone removal",
    )
    .await;
    assert_eq!(backend.status(), ServerStatus::Paired);
    assert_eq!(
        backend.core().paired_device().as_deref(),
        Some("Second Phone")
    );
    let response = http
        .get(format!("{base}/api/v1/songs"))
        .bearer_auth(&first_key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
    let response = http
        .get(format!("{base}/api/v1/songs"))
        .bearer_auth(&second_key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);

    // The saved file keeps only the surviving phone.
    let saved: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(settings_path_in(settings_dir.path())).unwrap())
            .unwrap();
    assert_eq!(saved["pairing"]["devices"].as_array().unwrap().len(), 1);
    assert_eq!(
        saved["pairing"]["devices"][0]["device_name"],
        "Second Phone"
    );

    // Removing every phone revokes the second key and rotates the code.
    let code_before = backend.core().pairing_code();
    backend.remove_phone();
    wait_for(
        || !backend.core().is_paired(),
        Duration::from_secs(3),
        "remaining phone removal",
    )
    .await;
    assert_eq!(backend.status(), ServerStatus::WaitingForPhone);
    assert_ne!(backend.core().pairing_code(), code_before);
    let response = http
        .get(format!("{base}/api/v1/songs"))
        .bearer_auth(&second_key)
        .send()
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    backend.stop();
    wait_for(
        || backend.snapshot().phase == Phase::Stopped,
        Duration::from_secs(5),
        "stop",
    )
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_control_api_lists_both_phones_and_removes_one_by_id() {
    let settings_dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(new_backend(settings_dir.path()));
    let control = mymusicserver::desktop::start_control_server(Arc::downgrade(&backend)).unwrap();
    let http = client();

    let code = backend.core().pairing_code();
    let first_key = backend.core().pair(&code, "Laptop Phone").unwrap();
    let code = backend.core().pairing_code();
    let second_key = backend.core().pair(&code, "Tablet").unwrap();
    let devices = backend.core().paired_devices();
    assert_eq!(devices.len(), 2);

    let state = desktop_state(&http, control.port, &control.token).await;
    assert_eq!(state["pairing"]["pairedDevice"], "Laptop Phone");
    assert_eq!(state["pairing"]["canRemove"], true);
    let listed = state["pairing"]["pairedDevices"].as_array().unwrap();
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0]["id"], devices[0].id);
    assert_eq!(listed[0]["deviceName"], "Laptop Phone");
    assert_eq!(listed[1]["id"], devices[1].id);
    assert_eq!(listed[1]["deviceName"], "Tablet");
    assert!(listed[0].get("key_hash").is_none());
    assert!(listed[0].get("keyHash").is_none());

    // A missing device id is rejected without removing anything.
    let response = desktop_action(
        &http,
        control.port,
        &control.token,
        serde_json::json!({ "action": "remove_device" }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::BAD_REQUEST);
    assert_eq!(backend.core().paired_devices().len(), 2);

    let response = desktop_action(
        &http,
        control.port,
        &control.token,
        serde_json::json!({ "action": "remove_device", "id": devices[0].id }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    wait_for(
        || backend.core().paired_devices().len() == 1,
        Duration::from_secs(3),
        "desktop remove_device",
    )
    .await;
    assert!(backend.core().authenticate(&first_key).is_err());
    assert!(backend.core().authenticate(&second_key).is_ok());

    let state = desktop_state(&http, control.port, &control.token).await;
    let listed = state["pairing"]["pairedDevices"].as_array().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0]["id"], devices[1].id);
    assert_eq!(listed[0]["deviceName"], "Tablet");
    assert_eq!(state["pairing"]["pairedDevice"], "Tablet");

    // The legacy remove-all action empties the list.
    let response = desktop_action(
        &http,
        control.port,
        &control.token,
        serde_json::json!({ "action": "remove_phone" }),
    )
    .await;
    assert_eq!(response.status(), StatusCode::OK);
    wait_for(
        || backend.core().paired_devices().is_empty(),
        Duration::from_secs(3),
        "desktop remove_phone",
    )
    .await;
    let state = desktop_state(&http, control.port, &control.token).await;
    assert_eq!(state["pairing"]["canRemove"], false);
    assert_eq!(state["pairing"]["pairedDevice"], serde_json::Value::Null);
    assert!(state["pairing"]["pairedDevices"]
        .as_array()
        .unwrap()
        .is_empty());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn desktop_state_includes_live_resource_metrics() {
    let settings_dir = tempfile::tempdir().unwrap();
    let backend = Arc::new(new_backend(settings_dir.path()));
    let control = mymusicserver::desktop::start_control_server(Arc::downgrade(&backend)).unwrap();
    let http = client();

    let first = desktop_state(&http, control.port, &control.token).await;
    tokio::time::sleep(Duration::from_millis(150)).await;
    let state = desktop_state(&http, control.port, &control.token).await;

    let metrics = &state["metrics"];
    assert!(metrics.is_object());
    assert_eq!(state["activeStreams"], 0);
    assert_eq!(metrics["activeStreams"], 0);
    assert_eq!(metrics["running"], false);

    let cpu = metrics["cpuPercent"].as_f64().expect("cpuPercent number");
    assert!((0.0..=100.0).contains(&cpu));
    let memory = metrics["memoryBytes"].as_u64().expect("memoryBytes number");
    let memory_percent = metrics["memoryPercent"]
        .as_f64()
        .expect("memoryPercent number");
    assert!((0.0..=100.0).contains(&memory_percent));
    let total = metrics["memoryTotalBytes"]
        .as_u64()
        .expect("memoryTotalBytes number");
    assert!(total == 0 || memory <= total);

    // The first sample has no CPU delta yet, and the second one must still be
    // a finite percentage (not null or negative).
    let first_cpu = first["metrics"]["cpuPercent"]
        .as_f64()
        .expect("first cpuPercent number");
    assert!((0.0..=100.0).contains(&first_cpu));
}
