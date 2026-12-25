//! Music library scanning, tag reading, embedded cover extraction and search.
//!
//! Music files are only ever opened for reading. The scanner canonicalizes
//! every file, refuses symlinks/reparse points that leave the chosen folder,
//! and turns each readable file into a `SongEntry`. A failed file is counted as
//! skipped and never aborts the scan.

use crate::model::Song;
use lofty::config::ParseOptions;
use lofty::file::{AudioFile, TaggedFileExt};
use lofty::picture::{MimeType, Picture, PictureType};
use lofty::probe::Probe;
use lofty::tag::{ItemKey, Tag};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};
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
    /// File modification time when the tags were read. Together with the size
    /// it decides whether a later scan can reuse this entry.
    pub modified: Option<SystemTime>,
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

impl SongEntry {
    fn new(song: Song, path: PathBuf, modified: Option<SystemTime>) -> Self {
        Self {
            norm_title: normalize_for_search(&song.title),
            norm_artist: normalize_for_search(&song.artist),
            norm_album: normalize_for_search(&song.album),
            norm_album_artist: normalize_for_search(&song.album_artist),
            song,
            path,
            modified,
        }
    }
}

/// A supported audio file found by the directory walk.
struct Candidate {
    path: PathBuf,
    id: String,
    mime: &'static str,
    size: u64,
    modified: Option<SystemTime>,
}

fn read_song_entry(candidate: &Candidate) -> Result<SongEntry, String> {
    let Candidate {
        path,
        id,
        mime,
        size,
        modified,
    } = candidate;
    let (id, mime, size) = (id.clone(), *mime, *size);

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

    Ok(SongEntry::new(
        Song {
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
        path.clone(),
        *modified,
    ))
}

/// Read the tags of every candidate on a few threads. A file that cannot be
/// parsed (even one that makes the parser panic) is only counted as skipped.
fn read_all(candidates: &[Candidate]) -> Vec<SongEntry> {
    let threads = std::thread::available_parallelism()
        .map(|count| count.get())
        .unwrap_or(1)
        // Leave room for playback and the rest of the laptop.
        .min(4)
        .min(candidates.len());
    let next = AtomicUsize::new(0);
    let work = || {
        let mut read = Vec::new();
        while let Some(candidate) = candidates.get(next.fetch_add(1, Ordering::Relaxed)) {
            if let Ok(Ok(entry)) = std::panic::catch_unwind(|| read_song_entry(candidate)) {
                read.push(entry);
            }
        }
        read
    };
    std::thread::scope(|scope| {
        let helpers: Vec<_> = (1..threads).map(|_| scope.spawn(work)).collect();
        let mut entries = work();
        for helper in helpers {
            entries.extend(helper.join().unwrap_or_default());
        }
        entries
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
    scan_folder_reusing(folder, Vec::new())
}

/// Like `scan_folder`, but files whose size and modification time still match
/// an entry in `previous` are not opened or parsed again.
pub fn scan_folder_reusing(
    folder: &Path,
    previous: Vec<SongEntry>,
) -> Result<ScanResult, String> {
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

    let mut previous: HashMap<PathBuf, SongEntry> = previous
        .into_iter()
        .map(|entry| (entry.path.clone(), entry))
        .collect();
    let mut entries = Vec::new();
    let mut candidates = Vec::new();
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

        // The root is canonical, links are not followed and every directory
        // was checked above, so this path is already inside the root. It is
        // checked again each time the file is served.
        let Some(relative) = relative_path_string(&root, path) else {
            skipped += 1;
            continue;
        };
        let Ok(metadata) = entry.metadata() else {
            skipped += 1;
            continue;
        };
        let modified = metadata.modified().ok();
        let size = metadata.len();
        // The id depends on the chosen folder, which may differ from last time.
        let id = stable_id(&relative);
        match previous.remove(path) {
            Some(known)
                if modified.is_some()
                    && known.modified == modified
                    && known.song.size == size
                    && known.song.id == id =>
            {
                entries.push(known);
            }
            _ => candidates.push(Candidate {
                path: path.to_path_buf(),
                id,
                mime,
                size,
                modified,
            }),
        }
    }

    let read = read_all(&candidates);
    skipped += candidates.len() - read.len();
    entries.extend(read);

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

/// Saved copy of the scanned tags, so a restart does not parse every file again.
#[derive(Serialize, Deserialize)]
struct Index {
    version: String,
    songs: Vec<IndexedSong>,
}

#[derive(Serialize, Deserialize)]
struct IndexedSong {
    path: PathBuf,
    modified: SystemTime,
    song: Song,
}

/// Load a saved index. A missing, damaged or older index is simply ignored.
pub fn load_index(file: &Path) -> Vec<SongEntry> {
    let Some(index) = fs::read(file)
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Index>(&bytes).ok())
        .filter(|index| index.version == env!("CARGO_PKG_VERSION"))
    else {
        return Vec::new();
    };
    index
        .songs
        .into_iter()
        .map(|saved| SongEntry::new(saved.song, saved.path, Some(saved.modified)))
        .collect()
}

/// Save the index through a temporary file, so it is never left half-written.
pub fn save_index(file: &Path, entries: &[SongEntry]) -> std::io::Result<()> {
    let index = Index {
        version: env!("CARGO_PKG_VERSION").to_owned(),
        songs: entries
            .iter()
            // JSON cannot hold a path that is not valid Unicode.
            .filter(|entry| entry.path.to_str().is_some())
            .filter_map(|entry| {
                Some(IndexedSong {
                    path: entry.path.clone(),
                    modified: entry.modified?,
                    song: entry.song.clone(),
                })
            })
            .collect(),
    };
    if let Some(parent) = file.parent() {
        fs::create_dir_all(parent)?;
    }
    let temp = file.with_extension("tmp");
    fs::write(&temp, serde_json::to_vec(&index)?)?;
    fs::rename(&temp, file)
}

/// Read the embedded cover from a song file on demand. Prefers the front cover
/// and falls back to the first non-empty picture.
pub fn read_cover(path: &Path) -> Option<CoverData> {
    let tagged = Probe::open(path)
        .ok()?
        .options(ParseOptions::new().read_properties(false))
        .guess_file_type()
        .ok()?
        .read()
        .ok()?;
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

/// Re-verify at request time that a song's real path is a file that is still
/// inside the scanned root.
pub fn is_inside_root(path: &Path, root: &Path) -> bool {
    fs::canonicalize(path)
        .is_ok_and(|canonical| canonical.starts_with(root) && canonical.is_file())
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

    pub fn entries(&self) -> &[SongEntry] {
        &self.entries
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

    /// Look up a song and the root it must stay inside. This does no disk I/O;
    /// the caller verifies the path with `is_inside_root` after releasing any
    /// lock. Requests never supply filesystem paths.
    pub fn lookup(&self, id: &str) -> Option<(SongEntry, PathBuf)> {
        let index = *self.by_id.get(id)?;
        Some((self.entries.get(index)?.clone(), self.root.clone()?))
    }

    /// `lookup` plus the root check, for callers that hold no lock.
    pub fn resolve_song(&self, id: &str) -> Option<SongEntry> {
        let (entry, root) = self.lookup(id)?;
        is_inside_root(&entry.path, &root).then_some(entry)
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
