//! Persistent settings stored in `%APPDATA%\HomeTunes\settings.json`.
//!
//! Only the SHA-256 hash of a paired client's key is written to disk. The raw
//! key is returned to the client once and is never stored or logged.

use serde::{Deserialize, Serialize};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

pub const DEFAULT_PORT: u16 = 8080;
pub const SETTINGS_FILE_NAME: &str = "settings.json";

fn default_port() -> u16 {
    DEFAULT_PORT
}

/// Pairing information that survives a restart.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingSettings {
    /// Name chosen by the paired phone.
    #[serde(default)]
    pub device_name: Option<String>,
    /// Lower-case hex SHA-256 of the API key. Never the key itself.
    #[serde(default)]
    pub key_hash: Option<String>,
}

/// Everything HomeTunes persists between launches.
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

/// `%APPDATA%\HomeTunes` on Windows. A harmless fallback is provided for
/// development and tests on other platforms.
pub fn data_dir() -> PathBuf {
    if let Some(appdata) = std::env::var_os("APPDATA") {
        if !appdata.is_empty() {
            return PathBuf::from(appdata).join("HomeTunes");
        }
    }
    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        return PathBuf::from(home).join(".config").join("HomeTunes");
    }
    std::env::temp_dir().join("HomeTunes")
}

/// `%LOCALAPPDATA%\HomeTunes` on Windows, for things that should not roam with
/// a user profile (the built-in Tailscale node identity and its helper).
pub fn local_data_dir() -> PathBuf {
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        if !local.is_empty() {
            return PathBuf::from(local).join("HomeTunes");
        }
    }
    data_dir()
}

/// Full path of the settings file in the given data directory.
pub fn settings_path_in(data_dir: &Path) -> PathBuf {
    data_dir.join(SETTINGS_FILE_NAME)
}

/// Default settings file path (`%APPDATA%\HomeTunes\settings.json`).
pub fn default_settings_path() -> PathBuf {
    settings_path_in(&data_dir())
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
                .unwrap_or_default()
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

    fs::write(&temp_path, json)?;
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
