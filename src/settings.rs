//! Persistent settings stored in `%APPDATA%\MyMusicServer\settings.json`.
//!
//! Only the SHA-256 hashes of paired clients' keys are written to disk. Raw
//! keys are returned to each client once and are never stored or logged.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

pub const DEFAULT_PORT: u16 = 8080;
pub const SETTINGS_FILE_NAME: &str = "settings.json";

fn default_port() -> u16 {
    DEFAULT_PORT
}

/// One paired phone that survives a restart.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedDeviceSettings {
    /// Name chosen by the paired phone.
    #[serde(default)]
    pub device_name: String,
    /// Lower-case hex SHA-256 of this phone's API key. Never the key itself.
    #[serde(default)]
    pub key_hash: String,
}

/// Pairing information that survives a restart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingSettings {
    /// Currently paired phones (up to two).
    #[serde(default)]
    pub devices: Vec<PairedDeviceSettings>,
    /// Legacy single-phone fields written by older versions. Migrated into
    /// `devices` on load and omitted from new saves.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key_hash: Option<String>,
}

impl PairingSettings {
    /// Move legacy single-phone fields into `devices` and clear them so the
    /// next save writes only the new format.
    pub fn normalize_legacy(mut self) -> Self {
        if self.devices.is_empty() {
            if let (Some(name), Some(hash)) = (self.device_name.take(), self.key_hash.take()) {
                if !hash.trim().is_empty() {
                    self.devices.push(PairedDeviceSettings {
                        device_name: name,
                        key_hash: hash,
                    });
                }
            }
        }
        self.device_name = None;
        self.key_hash = None;
        self
    }
}

/// Everything MyMusicServer persists between launches.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppSettings {
    #[serde(default)]
    pub folder: Option<PathBuf>,
    #[serde(default = "default_port")]
    pub port: u16,
    #[serde(default)]
    pub pairing: PairingSettings,
    /// Whether the built-in Tailscale node (no Tailscale app needed) is on.
    #[serde(default)]
    pub builtin_tailscale: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            folder: None,
            port: DEFAULT_PORT,
            pairing: PairingSettings::default(),
            builtin_tailscale: false,
        }
    }
}

impl AppSettings {
    /// Clamp nonsensical values that may have been edited into the file by hand.
    pub fn sanitized(mut self) -> Self {
        if self.port == 0 {
            self.port = DEFAULT_PORT;
        }
        self.folder = self
            .folder
            .filter(|path| !path.as_os_str().is_empty());
        self
    }
}

/// User-visible application folder name (under `%APPDATA%` and `%LOCALAPPDATA%`).
const APP_DIR_NAME: &str = "MyMusicServer";
/// Folder used by releases before the rename to MyMusicServer.
const LEGACY_APP_DIR_NAME: &str = "HomeTunes";

fn app_data_dir_in(base: Option<std::ffi::OsString>, sub: &str) -> Option<PathBuf> {
    base.filter(|value| !value.is_empty())
        .map(|value| PathBuf::from(value).join(sub))
}

/// `%APPDATA%\MyMusicServer` on Windows. A harmless fallback is provided for
/// development and tests on other platforms.
pub fn data_dir() -> PathBuf {
    if let Some(dir) = app_data_dir_in(std::env::var_os("APPDATA"), APP_DIR_NAME) {
        return dir;
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        return PathBuf::from(home).join(".config").join(APP_DIR_NAME);
    }
    std::env::temp_dir().join(APP_DIR_NAME)
}

/// `%LOCALAPPDATA%\MyMusicServer` on Windows, for things that should not roam
/// with a user profile (the built-in Tailscale node identity and its helper).
pub fn local_data_dir() -> PathBuf {
    app_data_dir_in(std::env::var_os("LOCALAPPDATA"), APP_DIR_NAME).unwrap_or_else(data_dir)
}

fn legacy_data_dir() -> PathBuf {
    if let Some(dir) = app_data_dir_in(std::env::var_os("APPDATA"), LEGACY_APP_DIR_NAME) {
        return dir;
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        return PathBuf::from(home)
            .join(".config")
            .join(LEGACY_APP_DIR_NAME);
    }
    std::env::temp_dir().join(LEGACY_APP_DIR_NAME)
}

fn legacy_local_data_dir() -> PathBuf {
    app_data_dir_in(std::env::var_os("LOCALAPPDATA"), LEGACY_APP_DIR_NAME)
        .unwrap_or_else(legacy_data_dir)
}

/// Full path of the settings file in the given data directory.
pub fn settings_path_in(data_dir: &Path) -> PathBuf {
    data_dir.join(SETTINGS_FILE_NAME)
}

/// Default settings file path (`%APPDATA%\MyMusicServer\settings.json`).
pub fn default_settings_path() -> PathBuf {
    settings_path_in(&data_dir())
}

/// Carry settings, pairing, built-in Tailscale state and the unpacked helper
/// over from the old `HomeTunes` folders the first time MyMusicServer starts.
/// Existing MyMusicServer folders are never touched.
pub fn migrate_legacy_data() {
    migrate_dir(&legacy_data_dir(), &data_dir());
    migrate_dir(&legacy_local_data_dir(), &local_data_dir());
}

fn migrate_dir(legacy: &Path, current: &Path) {
    if current.exists() || !legacy.exists() {
        return;
    }
    if fs::rename(legacy, current).is_ok() {
        return;
    }
    // Rename can fail across volumes or when a file is briefly locked; copy
    // recursively in that case and leave the old folder alone.
    let _ = copy_dir_all(legacy, current);
}

fn copy_dir_all(source: &Path, target: &Path) -> io::Result<()> {
    fs::create_dir_all(target)?;
    for entry in fs::read_dir(source)? {
        let entry = entry?;
        let file_type = entry.file_type()?;
        let destination = target.join(entry.file_name());
        if file_type.is_dir() {
            copy_dir_all(&entry.path(), &destination)?;
        } else {
            fs::copy(entry.path(), &destination)?;
        }
    }
    Ok(())
}

/// Load settings. A missing file means "first launch" and yields defaults.
/// A damaged file also yields defaults instead of preventing startup.
pub fn load_settings(path: &Path) -> AppSettings {
    match fs::read_to_string(path) {
        Ok(text) => {
            // Tolerate a UTF-8 byte-order mark added by some Windows editors.
            let text = text.strip_prefix('\u{feff}').unwrap_or(&text);
            serde_json::from_str::<AppSettings>(text)
                .map(AppSettings::sanitized)
                .unwrap_or_else(|_| {
                    // Keep a copy: the next save overwrites the damaged file.
                    let _ = fs::copy(path, path.with_extension("json.bad"));
                    AppSettings::default()
                })
        }
        Err(_) => AppSettings::default(),
    }
}

/// Persist settings with a same-directory temporary file followed by a rename,
/// so a crash cannot leave a half-written `settings.json` behind.
pub fn save_settings(path: &Path, settings: &AppSettings) -> io::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "settings path has no folder"))?;
    fs::create_dir_all(parent)?;

    let json = serde_json::to_vec_pretty(settings)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;

    let file_name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(SETTINGS_FILE_NAME);
    let temp_path = parent.join(format!(".{file_name}.{}.tmp", std::process::id()));

    // Flush to disk before the rename, so a power cut cannot replace the
    // settings (and the pairing) with an empty file.
    let mut temp = fs::File::create(&temp_path)?;
    temp.write_all(&json)?;
    temp.sync_all()?;
    drop(temp);
    if let Err(error) = fs::rename(&temp_path, path) {
        let _ = fs::remove_file(&temp_path);
        return Err(error);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn legacy_folder_is_migrated_only_when_needed() {
        let root = tempfile::tempdir().unwrap();
        let legacy = root.path().join("HomeTunes");
        let current = root.path().join("MyMusicServer");
        fs::create_dir_all(&legacy).unwrap();
        fs::write(legacy.join("settings.json"), "{}").unwrap();

        migrate_dir(&legacy, &current);
        assert!(!legacy.exists());
        assert_eq!(fs::read_to_string(current.join("settings.json")).unwrap(), "{}");

        // An existing MyMusicServer folder always wins.
        let legacy2 = root.path().join("Legacy2");
        fs::create_dir_all(&legacy2).unwrap();
        fs::write(legacy2.join("settings.json"), "old").unwrap();
        fs::write(current.join("settings.json"), "new").unwrap();
        migrate_dir(&legacy2, &current);
        assert_eq!(fs::read_to_string(current.join("settings.json")).unwrap(), "new");
        assert!(legacy2.exists());

        // Missing legacy folder is a no-op.
        migrate_dir(&root.path().join("Missing"), &root.path().join("Fresh"));
        assert!(!root.path().join("Fresh").exists());
    }

    #[test]
    fn missing_damaged_and_bom_prefixed_files_are_handled() {
        let dir = tempfile::tempdir().unwrap();
        let path = settings_path_in(dir.path());

        // Missing file -> defaults.
        assert_eq!(load_settings(&path), AppSettings::default());

        // UTF-8 BOM (as written by some Windows editors) is tolerated.
        let json = r#"{"folder":"C:\\Music","port":9000,"pairing":{"device_name":null,"key_hash":null}}"#;
        fs::write(&path, format!("\u{feff}{json}")).unwrap();
        let loaded = load_settings(&path);
        assert_eq!(loaded.folder.as_deref(), Some(Path::new("C:\\Music")));
        assert_eq!(loaded.port, 9000);

        // Port zero is clamped back to the default.
        fs::write(&path, r#"{"port":0}"#).unwrap();
        assert_eq!(load_settings(&path).port, DEFAULT_PORT);

        // Damaged files never prevent startup.
        fs::write(&path, "{ not json").unwrap();
        assert_eq!(load_settings(&path), AppSettings::default());

        // Saving then loading round-trips, and the saved file has no BOM.
        let settings = AppSettings {
            folder: Some(dir.path().join("Music")),
            port: 9123,
            builtin_tailscale: true,
            ..AppSettings::default()
        };
        save_settings(&path, &settings).unwrap();
        let raw = fs::read(&path).unwrap();
        assert!(!raw.starts_with(&[0xEF, 0xBB, 0xBF]));
        assert_eq!(load_settings(&path), settings);

        // Settings written by an older version without the built-in Tailscale
        // field still load, with the switch safely off.
        fs::write(
            &path,
            r#"{"folder":"C:\\Music","port":8080,"pairing":{"device_name":null,"key_hash":null}}"#,
        )
        .unwrap();
        let old = load_settings(&path);
        assert!(!old.builtin_tailscale);
        assert_eq!(old.folder.as_deref(), Some(Path::new("C:\\Music")));
    }
}
