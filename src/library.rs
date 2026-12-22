//! Music library scanning, tag reading, embedded cover extraction and search.
//!
//! Music files are only ever opened for reading. The scanner canonicalizes
//! every file, refuses symlinks/reparse points that leave the chosen folder,
//! and turns each readable file into a `SongEntry`. A failed file is counted as
//! skipped and never aborts the scan.

use crate::model::Song;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::probe::Probe;
use lofty::tag::{ItemKey, Tag};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;
use unicode_normalization::char::is_combining_mark;
use unicode_normalization::UnicodeNormalization;
use walkdir::WalkDir;

pub const UNKNOWN_ARTIST: &str = "Unknown Artist";
pub const UNKNOWN_ALBUM: &str = "Unknown Album";

/// A scanned song plus the data needed to serve it and search it quickly.
#[derive(Debug, Clone)]
pub struct SongEntry {
    pub song: Song,
    pub path: PathBuf,
    pub norm_title: String,
    pub norm_artist: String,
    pub norm_album: String,
    pub norm_album_artist: String,
}

/// Result of scanning a folder. Consumed by `Core::replace_library`.
#[derive(Debug, Clone)]
pub struct ScanResult {
    pub root: PathBuf,
    pub entries: Vec<SongEntry>,
    pub skipped: usize,
}

/// Embedded cover image returned by `read_cover`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CoverData {
    pub mime: String,
    pub data: Vec<u8>,
}

/// Stable song id: SHA-256 of the forward-slash-separated path relative to the
/// chosen music folder. It does not depend on scan order, timestamps or the
/// absolute location of the music folder.
pub fn stable_id(relative_path: &str) -> String {
    let digest = Sha256::digest(relative_path.as_bytes());
    hex::encode(digest)
}

/// Convert an absolute path below `root` into the canonical relative string used
/// for hashing.
pub fn relative_path_string(root: &Path, path: &Path) -> Option<String> {
    let relative = path.strip_prefix(root).ok()?;
    let parts: Vec<String> = relative
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => {
                Some(part.to_string_lossy().into_owned())
            }
            _ => None,
        })
        .collect();
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("/"))
    }
}

/// MIME type for the two supported extensions, or `None` for other files.
pub fn mime_for_extension(extension: &str) -> Option<&'static str> {
    if extension.eq_ignore_ascii_case("mp3") {
        Some("audio/mpeg")
    } else if extension.eq_ignore_ascii_case("m4a") {
        Some("audio/mp4")
    } else {
        None
    }
}

fn audio_mime_for_path(path: &Path) -> Option<&'static str> {
    path.extension()
        .and_then(|extension| extension.to_str())
        .and_then(mime_for_extension)
}

/// Normalize text for search: lower-case, strip accents/diacritics and fold a
/// few letters that do not decompose under Unicode NFKD. Works for any script.
pub fn normalize_for_search(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for character in input.chars() {
        for lower in character.to_lowercase() {
            for folded in lower.nfkd() {
                if is_combining_mark(folded) {
                    continue;
                }
                match folded {
                    'ß' => out.push_str("ss"),
                    'æ' => out.push_str("ae"),
                    'œ' => out.push_str("oe"),
                    'ø' => out.push('o'),
                    'ł' => out.push('l'),
                    'đ' | 'ð' => out.push('d'),
                    'þ' => out.push_str("th"),
                    'ı' => out.push('i'),
                    // Greek final sigma should match normal sigma.
                    'ς' => out.push('σ'),
                    other => out.push(other),
                }
            }
        }
    }
    out
}

fn clean_tag(tag: &Tag, key: ItemKey) -> Option<String> {
    tag.get_string(key)
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

fn parse_leading_u32(text: &str) -> Option<u32> {
    let head = text
        .trim()
        .split(|c: char| c == '/' || c == '-' || c.is_whitespace())
        .next()?
        .trim();
    head.parse::<u32>().ok()
}

/// Extract a four-digit year from tags such as "2011", "2011-05-03" or "2011/05".
fn parse_year(text: &str) -> Option<u32> {
    let mut digits = String::new();
    for character in text.chars() {
        if character.is_ascii_digit() {
            digits.push(character);
            if digits.len() == 4 {
                return digits.parse::<u32>().ok();
            }
        } else if !digits.is_empty() {
            digits.clear();
        }
    }
    None
}

fn picture_mime(picture: &Picture) -> String {
    let tag_mime = picture
        .mime_type()
        .map(MimeType::as_str)
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if tag_mime.starts_with("image/") && tag_mime != "image/jpg" {
        return tag_mime;
    }
    if tag_mime == "image/jpg" {
        return "image/jpeg".to_owned();
    }
    sniff_image_mime(picture.data())
        .unwrap_or("application/octet-stream")
        .to_owned()
}

fn sniff_image_mime(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if data.starts_with(b"GIF87a") || data.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if data.starts_with(b"BM") {
        Some("image/bmp")
    } else if data.len() >= 12 && data.starts_with(b"RIFF") && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else {
        None
    }
}

fn has_embedded_cover(tag: &Tag) -> bool {
    tag.pictures().iter().any(|picture| !picture.data().is_empty())
}

fn read_song_entry(
    path: &Path,
    id: String,
    mime: &'static str,
) -> Result<SongEntry, String> {
    let metadata = fs::metadata(path).map_err(|error| error.to_string())?;
    let size = metadata.len();

    let tagged = Probe::open(path)
        .map_err(|error| error.to_string())?
        .guess_file_type()
        .map_err(|error| error.to_string())?
        .read()
        .map_err(|error| error.to_string())?;

    let duration_ms = duration_to_millis(tagged.properties().duration());
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag());

    let file_title = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().trim().to_owned())
        .filter(|stem| !stem.is_empty())
        .unwrap_or_else(|| "Unknown Title".to_owned());

    let (
        title,
        artist,
        album,
        album_artist,
        track,
        disc,
        year,
        genre,
        has_cover,
    ) = if let Some(tag) = tag {
        let title = clean_tag(tag, ItemKey::TrackTitle).unwrap_or(file_title);
        let artist =
            clean_tag(tag, ItemKey::TrackArtist).unwrap_or_else(|| UNKNOWN_ARTIST.to_owned());
        let album =
            clean_tag(tag, ItemKey::AlbumTitle).unwrap_or_else(|| UNKNOWN_ALBUM.to_owned());
        let album_artist = clean_tag(tag, ItemKey::AlbumArtist).unwrap_or_default();
        let genre = clean_tag(tag, ItemKey::Genre).unwrap_or_default();
        let track = clean_tag(tag, ItemKey::TrackNumber).and_then(|text| parse_leading_u32(&text));
        let disc = clean_tag(tag, ItemKey::DiscNumber).and_then(|text| parse_leading_u32(&text));
        let year = clean_tag(tag, ItemKey::Year)
            .or_else(|| clean_tag(tag, ItemKey::RecordingDate))
            .or_else(|| clean_tag(tag, ItemKey::OriginalReleaseDate))
            .and_then(|text| parse_year(&text));
        let has_cover = has_embedded_cover(tag);
        (
            title,
            artist,
            album,
            album_artist,
            track,
            disc,
            year,
            genre,
            has_cover,
        )
    } else {
        (
            file_title,
            UNKNOWN_ARTIST.to_owned(),
            UNKNOWN_ALBUM.to_owned(),
            String::new(),
            None,
            None,
            None,
            String::new(),
            false,
        )
    };

    let norm_title = normalize_for_search(&title);
    let norm_artist = normalize_for_search(&artist);
    let norm_album = normalize_for_search(&album);
    let norm_album_artist = normalize_for_search(&album_artist);

    Ok(SongEntry {
        song: Song {
            id,
            title,
            artist,
            album,
            album_artist,
            track,
            disc,
            year,
            genre,
            duration_ms,
            mime: mime.to_owned(),
            size,
            has_cover,
        },
        path: path.to_path_buf(),
        norm_title,
        norm_artist,
        norm_album,
        norm_album_artist,
    })
}

fn duration_to_millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// Scan `folder` recursively for `.mp3` and `.m4a` files.
///
/// The returned root is canonical. Symlinks and Windows reparse points are not
/// followed outside the root (and file links are never served).
pub fn scan_folder(folder: &Path) -> Result<ScanResult, String> {
    if !folder.exists() {
        return Err(format!("Music folder not found: {}", folder.display()));
    }
    if !folder.is_dir() {
        return Err(format!(
            "The selected path is not a folder: {}",
            folder.display()
        ));
    }
    let root = fs::canonicalize(folder)
        .map_err(|error| format!("Could not open music folder {}: {error}", folder.display()))?;
    fs::read_dir(&root)
        .map_err(|error| format!("Could not read music folder {}: {error}", folder.display()))?;

    let mut entries = Vec::new();
    let mut skipped = 0usize;

    let root_for_filter = root.clone();
    let walker = WalkDir::new(&root)
        .follow_links(false)
        .into_iter()
        .filter_entry(move |entry| {
            if entry.depth() == 0 {
                return true;
            }
            // Never descend into a directory that resolves outside the root
            // (covers symlinks and Windows junctions/reparse points).
            if entry.file_type().is_dir() {
                match fs::canonicalize(entry.path()) {
                    Ok(canonical) => canonical.starts_with(&root_for_filter),
                    Err(_) => false,
                }
            } else {
                true
            }
        });

    for entry in walker {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        if entry.depth() == 0 {
            continue;
        }

        let path = entry.path();
        let is_audio_name = audio_mime_for_path(path).is_some();

        // A file symlink is never followed, even if it points inside the root.
        if entry.file_type().is_symlink() {
            if is_audio_name {
                skipped += 1;
            }
            continue;
        }
        if !entry.file_type().is_file() {
            continue;
        }
        let Some(mime) = audio_mime_for_path(path) else {
            continue;
        };

        let canonical = match fs::canonicalize(path) {
            Ok(canonical) => canonical,
            Err(_) => {
                skipped += 1;
                continue;
            }
        };
        if !canonical.starts_with(&root) {
            skipped += 1;
            continue;
        }
        let Some(relative) = relative_path_string(&root, &canonical) else {
            skipped += 1;
            continue;
        };
        let id = stable_id(&relative);
        match read_song_entry(&canonical, id, mime) {
            Ok(entry) => entries.push(entry),
            Err(_) => skipped += 1,
        }
    }

    entries.sort_by(|left, right| {
        left.norm_title
            .cmp(&right.norm_title)
            .then_with(|| left.norm_artist.cmp(&right.norm_artist))
            .then_with(|| left.norm_album.cmp(&right.norm_album))
            .then_with(|| left.norm_album_artist.cmp(&right.norm_album_artist))
            .then_with(|| left.song.id.cmp(&right.song.id))
    });

    Ok(ScanResult {
        root,
        entries,
        skipped,
    })
}

/// Read the embedded cover from a song file on demand. Prefers the front cover
/// and falls back to the first non-empty picture.
pub fn read_cover(path: &Path) -> Option<CoverData> {
    let tagged = Probe::open(path).ok()?.guess_file_type().ok()?.read().ok()?;
    let tag = tagged.primary_tag().or_else(|| tagged.first_tag())?;
    let pictures = tag.pictures();
    let picture = pictures
        .iter()
        .find(|picture| picture.pic_type() == PictureType::CoverFront && !picture.data().is_empty())
        .or_else(|| pictures.iter().find(|picture| !picture.data().is_empty()))?;
    Some(CoverData {
        mime: picture_mime(picture),
        data: picture.data().to_vec(),
    })
}

/// Return the ranking bucket for a song, or `None` if a query word is missing:
/// 0 = every word is in the title, 1 = every word is in title/artist/album
/// artist (with at least one in the artist fields), 2 = an album match is needed.
fn search_bucket(entry: &SongEntry, terms: &[&str], combined_query: &str) -> Option<u8> {
    if terms.is_empty() {
        // An empty search lists the whole library in normal library order.
        return Some(3);
    }
    // A contiguous phrase in the title is the strongest signal.
    let phrase_in_title = !combined_query.is_empty() && entry.norm_title.contains(combined_query);

    let mut all_in_title = true;
    let mut all_without_album = true;
    for term in terms {
        let in_title = entry.norm_title.contains(term);
        let in_artist = entry.norm_artist.contains(term) || entry.norm_album_artist.contains(term);
        let in_album = entry.norm_album.contains(term);
        if !(in_title || in_artist || in_album) {
            return None;
        }
        if !in_title {
            all_in_title = false;
        }
        if !(in_title || in_artist) {
            all_without_album = false;
        }
    }

    if phrase_in_title {
        Some(0)
    } else if all_in_title {
        Some(1)
    } else if all_without_album {
        Some(2)
    } else {
        Some(3)
    }
}

/// Search entries. Every normalized query word must match a substring of the
/// title, artist, album artist or album. Results are grouped title matches
/// first, then artist/album-artist matches, then album matches, preserving
/// library order within each group.
pub fn search_page(
    entries: &[SongEntry],
    query: &str,
    offset: usize,
    limit: usize,
) -> (usize, Vec<Song>) {
    let normalized_query = normalize_for_search(query);
    let normalized_query = normalized_query.trim();
    let terms: Vec<&str> = normalized_query.split_whitespace().collect();

    if terms.is_empty() {
        let total = entries.len();
        let songs = entries
            .iter()
            .skip(offset)
            .take(limit)
            .map(|entry| entry.song.clone())
            .collect();
        return (total, songs);
    }

    let mut ranked: Vec<(u8, usize)> = Vec::new();
    for (index, entry) in entries.iter().enumerate() {
        if let Some(bucket) = search_bucket(entry, &terms, normalized_query) {
            ranked.push((bucket, index));
        }
    }
    ranked.sort_by_key(|(bucket, _)| *bucket);

    let total = ranked.len();
    let songs = ranked
        .iter()
        .skip(offset)
        .take(limit)
        .map(|(_, index)| entries[*index].song.clone())
        .collect();
    (total, songs)
}

/// The live library held by `Core`. `version` only increases when the scanned
/// contents actually change, so clients can cache by `library_version`.
#[derive(Debug, Default)]
pub struct Library {
    root: Option<PathBuf>,
    entries: Vec<SongEntry>,
    by_id: HashMap<String, usize>,
    skipped: usize,
    version: u64,
}

impl Library {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.root = None;
        self.entries.clear();
        self.by_id.clear();
        self.skipped = 0;
        self.version = 0;
    }

    /// Replace the contents with a completed scan. Returns true if the version
    /// changed.
    pub fn replace(&mut self, scan: ScanResult) -> bool {
        let songs_changed = self.entries.len() != scan.entries.len()
            || self
                .entries
                .iter()
                .zip(scan.entries.iter())
                .any(|(old, new)| old.song != new.song);
        let changed = self.version == 0 || songs_changed || self.skipped != scan.skipped;

        let mut by_id = HashMap::with_capacity(scan.entries.len());
        for (index, entry) in scan.entries.iter().enumerate() {
            by_id.insert(entry.song.id.clone(), index);
        }

        self.root = Some(scan.root);
        self.entries = scan.entries;
        self.by_id = by_id;
        self.skipped = scan.skipped;
        if changed {
            self.version = self.version.wrapping_add(1).max(1);
        }
        changed
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn skipped(&self) -> usize {
        self.skipped
    }

    pub fn counts(&self) -> (usize, usize, u64) {
        (self.entries.len(), self.skipped, self.version)
    }

    pub fn page(&self, offset: usize, limit: usize) -> (usize, Vec<Song>) {
        let total = self.entries.len();
        let songs = self
            .entries
            .iter()
            .skip(offset)
            .take(limit)
            .map(|entry| entry.song.clone())
            .collect();
        (total, songs)
    }

    pub fn search(&self, query: &str, offset: usize, limit: usize) -> (usize, Vec<Song>) {
        search_page(&self.entries, query, offset, limit)
    }

    /// Look up a song by id and re-verify at request time that its real path is
    /// still inside the scanned root. Requests never supply filesystem paths.
    pub fn resolve_song(&self, id: &str) -> Option<SongEntry> {
        let index = *self.by_id.get(id)?;
        let entry = self.entries.get(index)?;
        let root = self.root.as_ref()?;
        let canonical = fs::canonicalize(&entry.path).ok()?;
        if !canonical.starts_with(root) || !canonical.is_file() {
            return None;
        }
        Some(entry.clone())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalization_ignores_case_and_accents() {
        assert_eq!(normalize_for_search("Café del Mar"), "cafe del mar");
        assert_eq!(normalize_for_search("CAFÉ DEL MAR"), "cafe del mar");
        assert_eq!(normalize_for_search("Björk — Jóga"), "bjork — joga");
        assert_eq!(normalize_for_search("Ночная прогулка"), "ночная прогулка");
        assert_eq!(normalize_for_search("НОЧНАЯ ПРОГУЛКА"), "ночная прогулка");
        assert_eq!(normalize_for_search("Straße"), "strasse");
        assert_eq!(normalize_for_search("ΟΔΟΣ"), normalize_for_search("οδός"));
        assert_eq!(normalize_for_search("夜の散歩"), "夜の散歩");
    }

    #[test]
    fn stable_id_is_sha256_of_relative_path() {
        // SHA-256("abc") is a well-known test vector.
        assert_eq!(
            stable_id("abc"),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_ne!(stable_id("a/song.mp3"), stable_id("b/song.mp3"));
        assert_eq!(stable_id("a/song.mp3").len(), 64);
    }

    #[test]
    fn leading_numbers_and_years_parse() {
        assert_eq!(parse_leading_u32("3/12"), Some(3));
        assert_eq!(parse_leading_u32(" 7 "), Some(7));
        assert_eq!(parse_leading_u32("A1"), None);
        assert_eq!(parse_year("2011-05-03"), Some(2011));
        assert_eq!(parse_year("1993"), Some(1993));
        assert_eq!(parse_year("not a year"), None);
    }
}
