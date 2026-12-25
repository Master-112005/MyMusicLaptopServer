//! Shared application state: settings, pairing persistence, the library and
//! the count of active streams. Both the HTTP handlers and the egui front-end
//! hold an `Arc<Core>`.

use crate::covers::CoverCache;
use crate::library::{
    is_inside_root, load_index, save_index, scan_folder_reusing, Library, ScanResult, SongEntry,
};
use crate::model::Song;
use crate::pairing::{
    key_hash_from_hex, key_hash_to_hex, new_key, AuthError, PairError, PairingRuntime,
    PairedClient, PairedDevice, MAX_PAIRED_DEVICES,
};
use crate::settings::{
    load_settings, save_settings, AppSettings, PairedDeviceSettings, PairingSettings,
};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard};
use std::time::{Duration, Instant};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UnpairError {
    Unauthorized,
    Storage(String),
}

struct Inner {
    settings: AppSettings,
    pairing: PairingRuntime,
}

pub struct Core {
    inner: Mutex<Inner>,
    library: RwLock<Library>,
    active_streams: AtomicUsize,
    /// Bumped whenever a phone is removed, so open streams only need the
    /// pairing lock after something actually changed.
    revocations: AtomicU64,
    covers: CoverCache,
    settings_path: PathBuf,
}

impl Core {
    /// Load saved settings and pairing from `settings_path`. Missing or damaged
    /// files produce safe defaults; stored key hashes restore the paired phones
    /// (including a single-phone pairing written by an older version).
    pub fn load(settings_path: impl Into<PathBuf>) -> std::sync::Arc<Self> {
        let settings_path = settings_path.into();
        let mut settings = load_settings(&settings_path);
        settings.pairing = settings.pairing.normalize_legacy();

        let mut clients = Vec::new();
        let mut cleaned_devices = Vec::new();
        for device in settings.pairing.devices.iter().take(MAX_PAIRED_DEVICES) {
            let Some(key_hash) = key_hash_from_hex(&device.key_hash) else {
                continue;
            };
            let trimmed = device.device_name.trim();
            let device_name = if trimmed.is_empty() {
                "Paired Phone".to_owned()
            } else {
                trimmed.to_owned()
            };
            clients.push(PairedClient {
                id: clients.len() as u64 + 1,
                device_name: device_name.clone(),
                key_hash,
            });
            cleaned_devices.push(PairedDeviceSettings {
                device_name,
                key_hash: key_hash_to_hex(&key_hash),
            });
        }
        // Drop partial, corrupt or extra pairing records instead of carrying
        // them around in memory.
        settings.pairing = if cleaned_devices.is_empty() {
            PairingSettings::default()
        } else {
            PairingSettings {
                devices: cleaned_devices,
                device_name: None,
                key_hash: None,
            }
        };

        let pairing = PairingRuntime::new(clients);
        std::sync::Arc::new(Self {
            inner: Mutex::new(Inner { settings, pairing }),
            library: RwLock::new(Library::new()),
            active_streams: AtomicUsize::new(0),
            revocations: AtomicU64::new(0),
            covers: CoverCache::default(),
            settings_path,
        })
    }

    fn inner(&self) -> MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn library_read(&self) -> RwLockReadGuard<'_, Library> {
        self.library.read().unwrap_or_else(PoisonError::into_inner)
    }

    fn library_write(&self) -> RwLockWriteGuard<'_, Library> {
        self.library.write().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn settings_path(&self) -> &Path {
        &self.settings_path
    }

    pub fn settings_snapshot(&self) -> AppSettings {
        self.inner().settings.clone()
    }

    // ------------------------------------------------------------------
    // Folder and port
    // ------------------------------------------------------------------

    pub fn folder(&self) -> Option<PathBuf> {
        self.inner().settings.folder.clone()
    }

    pub fn set_folder(&self, folder: Option<PathBuf>) -> Result<(), String> {
        let mut inner = self.inner();
        let previous = inner.settings.folder.clone();
        inner.settings.folder = folder;
        if let Err(error) = save_settings(&self.settings_path, &inner.settings) {
            inner.settings.folder = previous;
            return Err(format!("Could not save settings: {error}"));
        }
        Ok(())
    }

    pub fn port(&self) -> u16 {
        self.inner().settings.port
    }

    pub fn set_port(&self, port: u16) -> Result<(), String> {
        if port == 0 {
            return Err("Port must be between 1 and 65535.".to_owned());
        }
        let mut inner = self.inner();
        let previous = inner.settings.port;
        inner.settings.port = port;
        if let Err(error) = save_settings(&self.settings_path, &inner.settings) {
            inner.settings.port = previous;
            return Err(format!("Could not save settings: {error}"));
        }
        Ok(())
    }

    pub fn builtin_tailscale_enabled(&self) -> bool {
        self.inner().settings.builtin_tailscale
    }

    /// Persist the built-in Tailscale switch. Node identity and sign-in state
    /// live separately in the Tailscale state directory.
    pub fn set_builtin_tailscale(&self, enabled: bool) -> Result<(), String> {
        let mut inner = self.inner();
        let previous = inner.settings.builtin_tailscale;
        inner.settings.builtin_tailscale = enabled;
        if let Err(error) = save_settings(&self.settings_path, &inner.settings) {
            inner.settings.builtin_tailscale = previous;
            return Err(format!("Could not save settings: {error}"));
        }
        Ok(())
    }

    // ------------------------------------------------------------------
    // Pairing
    // ------------------------------------------------------------------

    pub fn pairing_code(&self) -> String {
        self.inner().pairing.code().to_owned()
    }

    /// First paired phone's name, kept for single-phone callers and snapshots.
    pub fn paired_device(&self) -> Option<String> {
        self.inner().pairing.paired_device().map(str::to_owned)
    }

    /// Every currently paired phone (id + name, never keys).
    pub fn paired_devices(&self) -> Vec<PairedDevice> {
        paired_device_list(&self.inner().pairing)
    }

    /// Pairing code and paired phones read under one lock, so UI snapshots
    /// never mix the code from before a pairing change with the list after it.
    pub fn pairing_snapshot(&self) -> (String, Vec<PairedDevice>) {
        let inner = self.inner();
        (
            inner.pairing.code().to_owned(),
            paired_device_list(&inner.pairing),
        )
    }

    pub fn is_paired(&self) -> bool {
        self.inner().pairing.is_paired()
    }

    /// Remaining lockout time, if pairing is currently blocked.
    pub fn lockout_remaining(&self) -> Option<Duration> {
        self.inner().pairing.lock_remaining(Instant::now())
    }

    /// Attempt to pair. The check, code rotation and key storage all happen
    /// under one mutex, so simultaneous attempts cannot exceed the two-phone
    /// limit.
    pub fn pair(&self, code: &str, device_name: &str) -> Result<String, PairError> {
        let now = Instant::now();
        let mut inner = self.inner();

        inner.pairing.check_pair(code, now)?;

        let (key, key_hash) = new_key();
        let previous_pairing = inner.settings.pairing.clone();
        inner
            .settings
            .pairing
            .devices
            .push(PairedDeviceSettings {
                device_name: device_name.to_owned(),
                key_hash: key_hash_to_hex(&key_hash),
            });

        // Persist before committing in memory: if the key cannot be saved, the
        // phone would not survive a restart, so the pairing is rolled back.
        if let Err(error) = save_settings(&self.settings_path, &inner.settings) {
            inner.settings.pairing = previous_pairing;
            return Err(PairError::Storage(format!(
                "Could not save the pairing to {}: {error}",
                self.settings_path.display()
            )));
        }

        inner.pairing.complete_pair(device_name.to_owned(), key_hash);
        Ok(key)
    }

    /// Validate an API key and return the paired client id (stream epoch).
    pub fn authenticate(&self, key: &str) -> Result<u64, AuthError> {
        self.inner().pairing.authenticate(key)
    }

    /// The client unpaired itself via `DELETE /pair`. Only the calling phone
    /// is removed; any other paired phone remains connected.
    pub fn unpair_with_key(&self, key: &str) -> Result<(), UnpairError> {
        let mut inner = self.inner();
        if inner.pairing.unpair_with_key(key).is_none() {
            return Err(UnpairError::Unauthorized);
        }
        self.revocations.fetch_add(1, Ordering::SeqCst);

        // Invalidate immediately, even if saving the settings file fails.
        inner.settings.pairing = pairing_settings_from(&inner.pairing);
        save_settings(&self.settings_path, &inner.settings)
            .map_err(|error| UnpairError::Storage(format!("Could not save settings: {error}")))
    }

    /// Remove one paired phone by its id ("Remove phone" in the UI). The other
    /// phone's key and streams are untouched; the pairing code rotates.
    pub fn remove_device(&self, id: u64) -> Result<(), String> {
        let mut inner = self.inner();
        if !inner.pairing.unpair_device(id) {
            return Err("That phone is no longer paired.".to_owned());
        }
        self.revocations.fetch_add(1, Ordering::SeqCst);
        inner.settings.pairing = pairing_settings_from(&inner.pairing);
        save_settings(&self.settings_path, &inner.settings)
            .map_err(|error| format!("Could not save settings: {error}"))
    }

    /// Remove every paired phone. Kept for legacy callers and tests.
    pub fn remove_phone(&self) -> Result<(), String> {
        let mut inner = self.inner();
        inner.pairing.unpair_all();
        self.revocations.fetch_add(1, Ordering::SeqCst);
        inner.settings.pairing = PairingSettings::default();
        save_settings(&self.settings_path, &inner.settings)
            .map_err(|error| format!("Could not save settings: {error}"))
    }

    /// True while a stream opened by the phone with id `epoch` still belongs
    /// to a paired phone.
    pub fn stream_authorized(&self, epoch: u64) -> bool {
        self.inner().pairing.is_epoch_authorized(epoch)
    }

    /// Changes each time a phone is removed. See `stream_authorized`.
    pub fn revocation_count(&self) -> u64 {
        self.revocations.load(Ordering::SeqCst)
    }

    // ------------------------------------------------------------------
    // Active stream accounting (drives the "Streaming" status in the UI)
    // ------------------------------------------------------------------

    pub fn active_streams(&self) -> usize {
        self.active_streams.load(Ordering::SeqCst)
    }

    pub(crate) fn stream_started(&self) {
        self.active_streams.fetch_add(1, Ordering::SeqCst);
    }

    pub(crate) fn stream_finished(&self) {
        // Saturating decrement: never wrap below zero even if called twice by a
        // future bug.
        let _ = self
            .active_streams
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |current| {
                Some(current.saturating_sub(1))
            });
    }

    // ------------------------------------------------------------------
    // Library
    // ------------------------------------------------------------------

    /// Scan `folder`, reusing what is already known about unchanged files (from
    /// the loaded library, or from the saved index after a restart). Blocking.
    pub fn scan(&self, folder: &Path) -> Result<ScanResult, String> {
        let index = self.settings_path.with_file_name("library-index.json");
        let mut previous = self.library_read().entries().to_vec();
        if previous.is_empty() {
            previous = load_index(&index);
        }
        let scan = scan_folder_reusing(folder, previous)?;
        // Only a cache: if it cannot be saved the next start is just slower.
        let _ = save_index(&index, &scan.entries);
        Ok(scan)
    }

    pub fn covers(&self) -> &CoverCache {
        &self.covers
    }

    /// Swap in a completed scan. Returns true if the library version changed.
    pub fn replace_library(&self, scan: ScanResult) -> bool {
        self.library_write().replace(scan)
    }

    pub fn reset_library(&self) {
        self.library_write().clear();
    }

    /// `(songs found, files skipped, library version)`.
    pub fn library_counts(&self) -> (usize, usize, u64) {
        self.library_read().counts()
    }

    /// `(total, library_version, page of songs)`.
    pub fn songs_page(&self, offset: usize, limit: usize) -> (usize, u64, Vec<Song>) {
        let library = self.library_read();
        let (total, songs) = library.page(offset, limit);
        (total, library.version(), songs)
    }

    /// `(total matches, library_version, page of songs)`.
    pub fn search(&self, query: &str, offset: usize, limit: usize) -> (usize, u64, Vec<Song>) {
        let library = self.library_read();
        let (total, songs) = library.search(query, offset, limit);
        (total, library.version(), songs)
    }

    /// Resolve a song id to its entry, re-checking that the file still lives
    /// inside the scanned music folder.
    /// This touches the disk, so async callers should use a blocking thread.
    pub fn resolve_song(&self, id: &str) -> Option<SongEntry> {
        let (entry, root) = self.library_read().lookup(id)?;
        is_inside_root(&entry.path, &root).then_some(entry)
    }
}

/// Safe-to-display list of paired phones from the live runtime.
fn paired_device_list(pairing: &PairingRuntime) -> Vec<PairedDevice> {
    pairing
        .paired_devices()
        .iter()
        .map(|client| PairedDevice {
            id: client.id,
            device_name: client.device_name.clone(),
        })
        .collect()
}

/// Build the persisted pairing list from the live runtime so settings on disk
/// always mirror exactly which phones remain paired.
fn pairing_settings_from(pairing: &PairingRuntime) -> PairingSettings {
    PairingSettings {
        devices: pairing
            .paired_devices()
            .iter()
            .map(|client| PairedDeviceSettings {
                device_name: client.device_name.clone(),
                key_hash: key_hash_to_hex(&client.key_hash),
            })
            .collect(),
        device_name: None,
        key_hash: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pairing::hash_key;
    use crate::settings::settings_path_in;

    fn temp_core() -> (tempfile::TempDir, std::sync::Arc<Core>) {
        let dir = tempfile::tempdir().unwrap();
        let core = Core::load(settings_path_in(dir.path()));
        (dir, core)
    }

    #[test]
    fn pairing_is_persisted_as_a_hash_and_restored() {
        let (dir, core) = temp_core();
        let code = core.pairing_code();
        let key = core.pair("000000", "Phone").unwrap_err();
        assert_eq!(key, PairError::WrongCode);
        let code2 = core.pairing_code();
        // Code did not change after a single failure.
        assert_eq!(code, code2);

        let key = core.pair(&code, "Pixel 9").unwrap();
        assert_eq!(key.len(), 64);
        let saved = std::fs::read_to_string(core.settings_path()).unwrap();
        assert!(!saved.contains(&key), "raw key must never be written to disk");
        assert!(saved.contains(&key_hash_to_hex(&hash_key(&key))));
        assert_eq!(core.authenticate(&key), Ok(1));

        // A fresh Core from the same file remembers the phone and key.
        let restored = Core::load(settings_path_in(dir.path()));
        assert!(restored.is_paired());
        assert_eq!(restored.paired_device().as_deref(), Some("Pixel 9"));
        assert!(restored.authenticate(&key).is_ok());
    }

    #[test]
    fn two_phones_persist_and_legacy_single_phone_settings_migrate() {
        let (dir, core) = temp_core();

        let code1 = core.pairing_code();
        let key1 = core.pair(&code1, "Pixel 9").unwrap();
        let code2 = core.pairing_code();
        assert_ne!(code2, code1);
        let key2 = core.pair(&code2, "Tablet").unwrap();
        let third_code = core.pairing_code();
        assert_eq!(
            core.pair(&third_code, "Third Phone").unwrap_err(),
            PairError::AlreadyPaired
        );

        let saved = std::fs::read_to_string(core.settings_path()).unwrap();
        assert!(!saved.contains(&key1));
        assert!(!saved.contains(&key2));
        let parsed: AppSettings = serde_json::from_str(&saved).unwrap();
        assert_eq!(parsed.pairing.devices.len(), 2);
        assert!(parsed.pairing.device_name.is_none());
        assert!(parsed.pairing.key_hash.is_none());

        // Both phones and their independent keys survive a restart.
        let restored = Core::load(settings_path_in(dir.path()));
        assert_eq!(restored.paired_devices().len(), 2);
        assert_eq!(restored.paired_device().as_deref(), Some("Pixel 9"));
        let devices = restored.paired_devices();
        assert_eq!(devices[0].device_name, "Pixel 9");
        assert_eq!(devices[1].device_name, "Tablet");
        assert_ne!(devices[0].id, devices[1].id);
        let id1 = restored.authenticate(&key1).unwrap();
        let id2 = restored.authenticate(&key2).unwrap();
        assert_eq!(id1, devices[0].id);
        assert_eq!(id2, devices[1].id);

        // Removing one phone persists only the remaining phone.
        restored.remove_device(id1).unwrap();
        assert_eq!(restored.authenticate(&key1), Err(AuthError::Unauthorized));
        assert_eq!(restored.authenticate(&key2).unwrap(), id2);
        let reloaded = Core::load(settings_path_in(dir.path()));
        assert_eq!(reloaded.paired_devices().len(), 1);
        assert_eq!(reloaded.paired_device().as_deref(), Some("Tablet"));
        assert!(reloaded.authenticate(&key2).is_ok());
        assert!(reloaded.authenticate(&key1).is_err());

        // A settings file written by the old single-phone version migrates.
        let legacy_dir = tempfile::tempdir().unwrap();
        let legacy_path = settings_path_in(legacy_dir.path());
        let legacy_hash = key_hash_to_hex(&hash_key("legacy-key"));
        std::fs::write(
            &legacy_path,
            format!(
                r#"{{"folder":null,"port":8080,"pairing":{{"device_name":"Old Phone","key_hash":"{legacy_hash}"}}}}"#
            ),
        )
        .unwrap();
        let migrated = Core::load(&legacy_path);
        assert!(migrated.is_paired());
        assert_eq!(migrated.paired_device().as_deref(), Some("Old Phone"));
        assert_eq!(migrated.authenticate("legacy-key"), Ok(1));
        assert_eq!(migrated.paired_devices().len(), 1);
    }
}
