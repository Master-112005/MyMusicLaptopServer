//! Shared application state: settings, pairing persistence, the library and
//! the count of active streams. Both the HTTP handlers and the egui front-end
//! hold an `Arc<Core>`.

use crate::library::{Library, ScanResult, SongEntry};
use crate::model::Song;
use crate::pairing::{
    key_hash_from_hex, key_hash_to_hex, new_key, AuthError, PairError, PairingRuntime,
    PairedClient,
};
use crate::settings::{load_settings, save_settings, AppSettings, PairingSettings};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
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
    settings_path: PathBuf,
}

impl Core {
    /// Load saved settings and pairing from `settings_path`. Missing or damaged
    /// files produce safe defaults; a stored key hash restores the paired phone.
    pub fn load(settings_path: impl Into<PathBuf>) -> std::sync::Arc<Self> {
        let settings_path = settings_path.into();
        let mut settings = load_settings(&settings_path);

        let paired = match (&settings.pairing.key_hash, &settings.pairing.device_name) {
            (Some(hash_text), device_name) => key_hash_from_hex(hash_text).map(|key_hash| PairedClient {
                device_name: device_name
                    .clone()
                    .filter(|name| !name.trim().is_empty())
                    .unwrap_or_else(|| "Paired Phone".to_owned()),
                key_hash,
            }),
            _ => None,
        };
        if paired.is_none() {
            // Drop partial or corrupt pairing records instead of carrying them
            // around in memory.
            settings.pairing = PairingSettings::default();
        }

        let pairing = PairingRuntime::new(paired);
        std::sync::Arc::new(Self {
            inner: Mutex::new(Inner { settings, pairing }),
            library: RwLock::new(Library::new()),
            active_streams: AtomicUsize::new(0),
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

    pub fn paired_device(&self) -> Option<String> {
        self.inner().pairing.paired_device().map(str::to_owned)
    }

    pub fn is_paired(&self) -> bool {
        self.inner().pairing.is_paired()
    }

    /// Remaining lockout time, if pairing is currently blocked.
    pub fn lockout_remaining(&self) -> Option<Duration> {
        self.inner().pairing.lock_remaining(Instant::now())
    }

    /// Attempt to pair. The check, code rotation and key storage all happen
    /// under one mutex, so simultaneous attempts cannot both succeed.
    pub fn pair(&self, code: &str, device_name: &str) -> Result<String, PairError> {
        let now = Instant::now();
        let mut inner = self.inner();

        inner.pairing.check_pair(code, now)?;

        let (key, key_hash) = new_key();
        let previous_pairing = inner.settings.pairing.clone();
        inner.settings.pairing = PairingSettings {
            device_name: Some(device_name.to_owned()),
            key_hash: Some(key_hash_to_hex(&key_hash)),
        };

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

    /// Validate an API key and return the pairing epoch it belongs to.
    pub fn authenticate(&self, key: &str) -> Result<u64, AuthError> {
        self.inner().pairing.authenticate(key)
    }

    /// The client unpaired itself via `DELETE /pair`.
    pub fn unpair_with_key(&self, key: &str) -> Result<(), UnpairError> {
        let mut inner = self.inner();
        inner
            .pairing
            .authenticate(key)
            .map_err(|_| UnpairError::Unauthorized)?;

        // Invalidate immediately, even if saving the settings file fails.
        inner.pairing.unpair();
        inner.settings.pairing = PairingSettings::default();
        save_settings(&self.settings_path, &inner.settings)
            .map_err(|error| UnpairError::Storage(format!("Could not save settings: {error}")))
    }

    /// "Remove Phone" in the window. Also used for a paired client whose saved
    /// pairing is being discarded.
    pub fn remove_phone(&self) -> Result<(), String> {
        let mut inner = self.inner();
        inner.pairing.unpair();
        inner.settings.pairing = PairingSettings::default();
        save_settings(&self.settings_path, &inner.settings)
            .map_err(|error| format!("Could not save settings: {error}"))
    }

    /// True while a stream opened at `epoch` still belongs to the paired phone.
    pub fn stream_authorized(&self, epoch: u64) -> bool {
        self.inner().pairing.is_epoch_authorized(epoch)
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
    pub fn resolve_song(&self, id: &str) -> Option<SongEntry> {
        self.library_read().resolve_song(id)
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
        assert_eq!(core.authenticate(&key), Ok(2));

        // A fresh Core from the same file remembers the phone and key.
        let restored = Core::load(settings_path_in(dir.path()));
        assert!(restored.is_paired());
        assert_eq!(restored.paired_device().as_deref(), Some("Pixel 9"));
        assert!(restored.authenticate(&key).is_ok());
    }
}
