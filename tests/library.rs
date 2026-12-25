//! Library scanning, metadata, cover, rescan and search tests.

mod common;

use common::{big_fixture, build_sample_library, copy_fixture, fixtures_dir};
use mymusicserver::library::{
    normalize_for_search, read_cover, scan_folder, search_page, stable_id, Library, SongEntry,
    UNKNOWN_ALBUM, UNKNOWN_ARTIST,
};
use mymusicserver::model::Song;
use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

fn find<'a>(entries: &'a [SongEntry], title: &str) -> &'a SongEntry {
    entries
        .iter()
        .find(|entry| entry.song.title == title)
        .unwrap_or_else(|| panic!("song {title:?} not found in scanned library"))
}

#[test]
fn scan_reads_tags_recurses_and_applies_fallbacks() {
    let (_temp, library) = build_sample_library();
    let file_before = library.join("M83/Hurry Up, We're Dreaming/01 - Midnight City.mp3");
    let bytes_before = fs::read(&file_before).unwrap();
    let modified_before = fs::metadata(&file_before).unwrap().modified().unwrap();

    let scan = scan_folder(&library).expect("sample library should scan");
    assert!(scan.root.is_absolute());
    assert_eq!(scan.entries.len(), 7, "6 tagged songs + 1 untagged song");
    assert_eq!(scan.skipped, 1, "the corrupt .mp3 is skipped, other files ignored");

    // -- MP3 with ID3v2 tags and an embedded PNG cover --------------------
    let midnight = find(&scan.entries, "Midnight City");
    let expected_relative = "M83/Hurry Up, We're Dreaming/01 - Midnight City.mp3";
    let canonical_file = fs::canonicalize(&file_before).unwrap();
    let canonical_rel = canonical_file
        .strip_prefix(&scan.root)
        .unwrap()
        .components()
        .map(|c| c.as_os_str().to_string_lossy().into_owned())
        .collect::<Vec<_>>()
        .join("/");
    assert_eq!(canonical_rel, expected_relative);
    assert_eq!(midnight.song.id, stable_id(expected_relative));
    assert_eq!(midnight.song.id.len(), 64);

    let song = &midnight.song;
    assert_eq!(song.title, "Midnight City");
    assert_eq!(song.artist, "M83");
    assert_eq!(song.album, "Hurry Up, We're Dreaming");
    assert_eq!(song.album_artist, "M83");
    assert_eq!(song.track, Some(1), "the '/10' total must be stripped");
    assert_eq!(song.disc, Some(1), "the '/2' total must be stripped");
    assert_eq!(song.year, Some(2011));
    assert_eq!(song.genre, "Synthwave");
    assert!(
        (450..=800).contains(&song.duration_ms),
        "unexpected duration {} ms",
        song.duration_ms
    );
    assert_eq!(song.mime, "audio/mpeg");
    assert_eq!(song.size, bytes_before.len() as u64);
    assert!(song.has_cover);

    // -- M4A with MP4 tags (accented title) and cover ---------------------
    let cafe = find(&scan.entries, "Café del Mar");
    assert_eq!(cafe.song.artist, "Energy 52");
    assert_eq!(cafe.song.album, "Greatest Hits");
    assert_eq!(cafe.song.album_artist, "Various Artists");
    assert_eq!(cafe.song.track, Some(2));
    assert_eq!(cafe.song.disc, Some(1));
    assert_eq!(cafe.song.year, Some(1993));
    assert_eq!(cafe.song.genre, "Trance");
    assert_eq!(cafe.song.mime, "audio/mp4");
    assert!((450..=800).contains(&cafe.song.duration_ms));
    assert!(cafe.song.has_cover, "the M4A fixture has an attached picture");

    // -- MP3 without a cover ----------------------------------------------
    let sunrise = find(&scan.entries, "Sunrise");
    assert_eq!(sunrise.song.artist, "The Daybreakers");
    assert_eq!(sunrise.song.album, "Night Songs");
    assert_eq!(sunrise.song.track, Some(3));
    assert_eq!(sunrise.song.year, Some(2001));
    assert!(!sunrise.song.has_cover);
    assert_eq!(sunrise.song.mime, "audio/mpeg");

    // -- M4A with no cover -------------------------------------------------
    let wishmaster = find(&scan.entries, "Wishmaster");
    assert_eq!(wishmaster.song.artist, "Nightwish");
    assert_eq!(wishmaster.song.album, "Wishmaster");
    assert_eq!(wishmaster.song.track, Some(1));
    assert_eq!(wishmaster.song.year, Some(2000));
    assert_eq!(wishmaster.song.mime, "audio/mp4");
    assert!(!wishmaster.song.has_cover);

    // -- Non-Latin tags ----------------------------------------------------
    let nochnaya = find(&scan.entries, "Ночная прогулка");
    assert_eq!(nochnaya.song.artist, "Кино");
    assert_eq!(nochnaya.song.album, "Группа крови");
    assert_eq!(nochnaya.song.year, Some(1988));
    assert_eq!(nochnaya.song.mime, "audio/mpeg");

    let yoru = find(&scan.entries, "夜の散歩");
    assert_eq!(yoru.song.artist, "宇多田ヒカル");
    assert_eq!(yoru.song.album, "Distance");
    assert_eq!(yoru.song.year, Some(2001));
    assert_eq!(yoru.song.mime, "audio/mp4");

    // -- Missing tags fall back to file name / Unknown Artist / Unknown Album
    let untagged = find(&scan.entries, "untagged track");
    assert_eq!(untagged.song.artist, UNKNOWN_ARTIST);
    assert_eq!(untagged.song.album, UNKNOWN_ALBUM);
    assert_eq!(untagged.song.album_artist, "");
    assert_eq!(untagged.song.genre, "");
    assert_eq!(untagged.song.track, None);
    assert_eq!(untagged.song.disc, None);
    assert_eq!(untagged.song.year, None);
    assert!(!untagged.song.has_cover);
    assert_eq!(untagged.song.mime, "audio/mpeg");

    // -- Unique ids and stable ordering ------------------------------------
    let unique: HashSet<&str> = scan.entries.iter().map(|e| e.song.id.as_str()).collect();
    assert_eq!(unique.len(), scan.entries.len());
    assert!(scan
        .entries
        .windows(2)
        .all(|pair| pair[0].norm_title <= pair[1].norm_title));

    // -- The scan never modifies music files -------------------------------
    assert_eq!(fs::read(&file_before).unwrap(), bytes_before);
    assert_eq!(
        fs::metadata(&file_before).unwrap().modified().unwrap(),
        modified_before
    );
}

#[test]
fn scan_accepts_uppercase_extensions_and_empty_folders() {
    let temp = tempfile::tempdir().unwrap();
    let library = temp.path().join("lib");
    fs::create_dir_all(&library).unwrap();
    let fixtures = fixtures_dir();
    copy_fixture(&fixtures, &library, "03_sunrise.mp3", "UPPER.MP3");
    copy_fixture(&fixtures, &library, "04_wishmaster.m4a", "nested/OTHER.M4A");

    let scan = scan_folder(&library).unwrap();
    assert_eq!(scan.entries.len(), 2);
    assert_eq!(scan.skipped, 0);
    assert_eq!(find(&scan.entries, "Sunrise").song.mime, "audio/mpeg");
    assert_eq!(find(&scan.entries, "Wishmaster").song.mime, "audio/mp4");

    let empty = temp.path().join("empty");
    fs::create_dir_all(&empty).unwrap();
    let scan = scan_folder(&empty).unwrap();
    assert!(scan.entries.is_empty());
    assert_eq!(scan.skipped, 0);
}

#[test]
fn scan_reports_missing_folder_and_non_folder_paths() {
    let temp = tempfile::tempdir().unwrap();
    let missing = temp.path().join("does-not-exist");
    let error = scan_folder(&missing).unwrap_err();
    assert!(error.contains("not found"), "unexpected error: {error}");

    let file = temp.path().join("a-file.mp3");
    fs::write(&file, b"data").unwrap();
    let error = scan_folder(&file).unwrap_err();
    assert!(error.contains("not a folder"), "unexpected error: {error}");
}

#[test]
fn rescan_picks_up_added_and_removed_songs_and_keeps_ids_stable() {
    let temp = tempfile::tempdir().unwrap();
    let library_dir = temp.path().join("lib");
    fs::create_dir_all(&library_dir).unwrap();
    let fixtures = fixtures_dir();

    copy_fixture(&fixtures, &library_dir, "03_sunrise.mp3", "A/one.mp3");
    copy_fixture(&fixtures, &library_dir, "04_wishmaster.m4a", "B/two.m4a");

    let mut library = Library::new();
    assert_eq!(library.version(), 0);
    assert!(library.replace(scan_folder(&library_dir).unwrap()));
    assert_eq!(library.version(), 1);
    assert_eq!(library.len(), 2);
    assert_eq!(library.skipped(), 0);

    let id_one_first = library
        .resolve_song(&stable_id("A/one.mp3"))
        .expect("one.mp3 must be served by its id")
        .song
        .id;
    let id_two_first = library
        .resolve_song(&stable_id("B/two.m4a"))
        .unwrap()
        .song
        .id;

    // A rescan with no changes must not bump the version.
    assert!(!library.replace(scan_folder(&library_dir).unwrap()));
    assert_eq!(library.version(), 1);

    // Add a song that sorts first; existing ids must not change.
    copy_fixture(&fixtures, &library_dir, "01_midnight.mp3", "0/zero.mp3");
    assert!(library.replace(scan_folder(&library_dir).unwrap()));
    assert_eq!(library.version(), 2);
    assert_eq!(library.len(), 3);
    assert_eq!(
        library.resolve_song(&stable_id("A/one.mp3")).unwrap().song.id,
        id_one_first
    );
    assert_eq!(
        library.resolve_song(&stable_id("B/two.m4a")).unwrap().song.id,
        id_two_first
    );
    assert!(library.resolve_song(&stable_id("0/zero.mp3")).is_some());

    // Remove a song; its id disappears and the version changes.
    fs::remove_file(library_dir.join("A/one.mp3")).unwrap();
    assert!(library.replace(scan_folder(&library_dir).unwrap()));
    assert_eq!(library.version(), 3);
    assert_eq!(library.len(), 2);
    assert!(library.resolve_song(&stable_id("A/one.mp3")).is_none());
    assert!(library.resolve_song(&stable_id("0/zero.mp3")).is_some());
    assert!(library.resolve_song(&stable_id("B/two.m4a")).is_some());

    // A skipped-file count change is also a library change.
    copy_fixture(&fixtures, &library_dir, "corrupt.mp3", "0/broken.mp3");
    assert!(library.replace(scan_folder(&library_dir).unwrap()));
    assert_eq!(library.version(), 4);
    assert_eq!(library.skipped(), 1);
    assert_eq!(library.len(), 2);

    // Unknown ids and path-like ids are never resolved.
    assert!(library.resolve_song("not-a-real-id").is_none());
    assert!(library.resolve_song("../A/one.mp3").is_none());
    assert!(library.resolve_song(&stable_id("../outside.mp3")).is_none());

    // Clearing resets everything.
    library.clear();
    assert_eq!(library.version(), 0);
    assert_eq!(library.len(), 0);
    assert_eq!(library.skipped(), 0);
}

#[test]
fn deleting_a_file_after_scanning_makes_it_unresolvable() {
    let temp = tempfile::tempdir().unwrap();
    let library_dir = temp.path().join("lib");
    fs::create_dir_all(&library_dir).unwrap();
    let fixtures = fixtures_dir();
    let file = copy_fixture(&fixtures, &library_dir, "03_sunrise.mp3", "one.mp3");

    let mut library = Library::new();
    library.replace(scan_folder(&library_dir).unwrap());
    let id = stable_id("one.mp3");
    assert!(library.resolve_song(&id).is_some());

    fs::remove_file(&file).unwrap();
    assert!(
        library.resolve_song(&id).is_none(),
        "a song deleted from disk must not resolve"
    );
}

#[test]
fn embedded_covers_are_read_on_demand() {
    let (_temp, library) = build_sample_library();
    let scan = scan_folder(&library).unwrap();

    let midnight = find(&scan.entries, "Midnight City");
    let cover = read_cover(&midnight.path).expect("midnight has a PNG cover");
    assert_eq!(cover.mime, "image/png");
    assert!(cover
        .data
        .starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]));
    let original_png = fs::read(fixtures_dir().join("cover.png")).unwrap();
    assert_eq!(cover.data, original_png);

    let sunrise = find(&scan.entries, "Sunrise");
    assert!(read_cover(&sunrise.path).is_none());

    let cafe = find(&scan.entries, "Café del Mar");
    let cafe_cover = read_cover(&cafe.path).expect("the M4A fixture has a cover");
    assert_eq!(cafe_cover.mime, "image/jpeg");
    assert!(cafe_cover.data.starts_with(&[0xFF, 0xD8, 0xFF]));

    assert!(read_cover(&library.join("Misc/broken.mp3")).is_none());
}

#[test]
fn search_matches_case_accents_partial_words_and_non_latin_text() {
    let (_temp, library) = build_sample_library();
    let scan = scan_folder(&library).unwrap();
    let entries = &scan.entries;

    let titles = |query: &str| -> Vec<String> {
        let (_, songs) = search_page(entries, query, 0, 100);
        songs.into_iter().map(|song| song.title).collect()
    };

    assert_eq!(titles("midnight"), vec!["Midnight City"]);
    assert_eq!(titles("MID"), vec!["Midnight City"]);
    assert_eq!(titles("midn"), vec!["Midnight City"]);

    // Accent-insensitive in both directions.
    assert_eq!(titles("cafe"), vec!["Café del Mar"]);
    assert_eq!(titles("CAFÉ"), vec!["Café del Mar"]);
    assert_eq!(titles("café del"), vec!["Café del Mar"]);
    assert_eq!(titles("del mar"), vec!["Café del Mar"]);

    // Artist, album and album artist.
    assert_eq!(titles("m83"), vec!["Midnight City"]);
    assert_eq!(titles("hurry"), vec!["Midnight City"]);
    assert_eq!(titles("daybreak"), vec!["Sunrise"]);
    assert_eq!(titles("various"), vec!["Café del Mar"]);
    // Multi-word: every word must match somewhere across title/artist/album.
    assert_eq!(titles("midnight m83"), vec!["Midnight City"]);
    assert_eq!(titles("night song"), vec!["Sunrise"]);
    assert!(titles("midnight nightwish").is_empty());

    // Genre is not part of the searched fields.
    assert!(titles("synthwave").is_empty());
    assert!(titles("trance").is_empty());

    // Cyrillic and Japanese, case-insensitive where case exists.
    assert_eq!(titles("ночная"), vec!["Ночная прогулка"]);
    assert_eq!(titles("НОЧ"), vec!["Ночная прогулка"]);
    assert_eq!(titles("кино"), vec!["Ночная прогулка"]);
    assert_eq!(titles("夜"), vec!["夜の散歩"]);
    assert_eq!(titles("宇多田"), vec!["夜の散歩"]);
    assert_eq!(titles("distance"), vec!["夜の散歩"]);

    // No match at all.
    assert!(titles("zzzzzz-not-there").is_empty());
}

#[test]
fn search_orders_title_matches_then_artist_then_album() {
    let (_temp, library) = build_sample_library();
    let scan = scan_folder(&library).unwrap();

    // "night" is in:
    //   - the title of Midnight City        -> title match
    //   - the artist Nightwish (Wishmaster) -> artist match
    //   - the album Night Songs (Sunrise)   -> album match
    let (total, songs) = search_page(&scan.entries, "night", 0, 100);
    assert_eq!(total, 3);
    let titles: Vec<&str> = songs.iter().map(|song| song.title.as_str()).collect();
    assert_eq!(titles, vec!["Midnight City", "Wishmaster", "Sunrise"]);

    // A synthetic library with one song per bucket makes the ordering
    // independent of the real fixture titles.
    let entries = vec![
        make_entry(1, "Unrelated", "Nobody", "Nothing", ""),
        make_entry(2, "Quiet Song", "Nobody", "Blue Album", ""),
        make_entry(3, "Quiet Song", "Blue Artist", "Other Album", ""),
        make_entry(4, "Blue Title", "Nobody", "Other Album", ""),
        make_entry(5, "Quiet Song", "Somebody", "Other Album", ""),
    ];
    let (total, songs) = search_page(&entries, "blue", 0, 100);
    assert_eq!(total, 3);
    let ids: Vec<&str> = songs.iter().map(|song| song.id.as_str()).collect();
    assert_eq!(ids, vec!["0000000000000000000000000000000000000000000000000000000000000004", "0000000000000000000000000000000000000000000000000000000000000003", "0000000000000000000000000000000000000000000000000000000000000002"]);

    // A song whose title and artist both match "blue" outranks an album-only
    // match; the title-only song still comes first.
    let entries = vec![
        make_entry(1, "Blue Moon", "Nobody", "Nothing", ""),
        make_entry(2, "Ordinary", "Nobody", "Blue Note", ""),
        make_entry(3, "Ordinary", "Blue Band", "Blue Note", ""),
    ];
    let (_, songs) = search_page(&entries, "blue", 0, 100);
    let titles: Vec<&str> = songs.iter().map(|song| song.title.as_str()).collect();
    assert_eq!(titles, vec!["Blue Moon", "Ordinary", "Ordinary"]);
    assert_eq!(songs[1].artist, "Blue Band");
    assert_eq!(songs[2].album, "Blue Note");
}

#[test]
fn search_paging_and_empty_queries() {
    let (_temp, library) = build_sample_library();
    let scan = scan_folder(&library).unwrap();
    let entries = &scan.entries;

    // Empty or whitespace-only queries list every song in library order.
    let all_ids: Vec<String> = entries.iter().map(|e| e.song.id.clone()).collect();
    for query in ["", "   ", "\t"] {
        let (total, songs) = search_page(entries, query, 0, 100);
        assert_eq!(total, entries.len());
        let ids: Vec<String> = songs.iter().map(|s| s.id.clone()).collect();
        assert_eq!(ids, all_ids);
    }

    // Paging an empty query.
    let (total, page) = search_page(entries, "", 2, 2);
    assert_eq!(total, entries.len());
    assert_eq!(page.len(), 2);
    assert_eq!(page[0].id, all_ids[2]);
    assert_eq!(page[1].id, all_ids[3]);

    // Paging a real query preserves the total and slices the ranking.
    let (total_all, all) = search_page(entries, "night", 0, 100);
    let (total, middle) = search_page(entries, "night", 1, 1);
    assert_eq!(total_all, 3);
    assert_eq!(total, 3);
    assert_eq!(middle.len(), 1);
    assert_eq!(middle[0].id, all[1].id);

    // Offsets past the end are simply empty.
    let (total, past) = search_page(entries, "night", 50, 10);
    assert_eq!(total, 3);
    assert!(past.is_empty());
}

#[test]
fn normalization_handles_unusual_letters_and_scripts() {
    assert_eq!(normalize_for_search("Café del Mar"), "cafe del mar");
    assert_eq!(normalize_for_search("Straße"), "strasse");
    assert_eq!(normalize_for_search("Björk"), "bjork");
    assert_eq!(normalize_for_search("ΟΔΟΣ"), normalize_for_search("οδός"));
    assert_eq!(normalize_for_search("НОЧНАЯ"), normalize_for_search("ночная"));
}

#[test]
fn search_finds_results_quickly_in_a_ten_thousand_song_library() {
    let mut entries = Vec::with_capacity(10_000);
    for index in 0..10_000usize {
        let (title, artist, album, album_artist) = if index % 500 == 0 {
            (
                format!("Midnight Echo {index}"),
                format!("Artist {}", index % 97),
                format!("Night Collection {}", index % 31),
                "Various Artists".to_owned(),
            )
        } else if index % 777 == 0 {
            (
                format!("Ночная прогулка {index}"),
                "Кино".to_owned(),
                "Группа крови".to_owned(),
                "Кино".to_owned(),
            )
        } else {
            (
                format!("Synthetic Track {index}"),
                format!("Artist {}", index % 97),
                format!("Album {}", index % 211),
                format!("Album Artist {}", index % 53),
            )
        };
        entries.push(make_entry(index, &title, &artist, &album, &album_artist));
    }

    // Warm-up call, then time realistic queries (single word, multi-word,
    // accented, non-Latin, and a query matching nothing).
    let _ = search_page(&entries, "warm-up", 0, 100);
    let queries = [
        "midnight",
        "night collection",
        "synthetic 9999",
        "cafe",
        "ночная кино",
        "zzzz-no-match",
    ];
    for query in queries {
        let started = Instant::now();
        let (total, songs) = search_page(&entries, query, 0, 100);
        let elapsed = started.elapsed();
        assert!(
            elapsed.as_millis() < 100,
            "search for {query:?} took {elapsed:?} (total matches: {total}, returned: {})",
            songs.len()
        );
    }
}

fn make_entry(id: usize, title: &str, artist: &str, album: &str, album_artist: &str) -> SongEntry {
    SongEntry {
        song: Song {
            id: format!("{id:064x}"),
            title: title.to_owned(),
            artist: artist.to_owned(),
            album: album.to_owned(),
            album_artist: album_artist.to_owned(),
            track: None,
            disc: None,
            year: None,
            genre: String::new(),
            duration_ms: 0,
            mime: "audio/mpeg".to_owned(),
            size: 0,
            has_cover: false,
        },
        path: PathBuf::new(),
        modified: None,
        norm_title: normalize_for_search(title),
        norm_artist: normalize_for_search(artist),
        norm_album: normalize_for_search(album),
        norm_album_artist: normalize_for_search(album_artist),
    }
}

#[cfg(windows)]
#[test]
fn junction_pointing_outside_the_music_folder_is_not_followed() {
    use std::process::Command;

    let temp = tempfile::tempdir().unwrap();
    let library = temp.path().join("Music");
    let outside = temp.path().join("Outside");
    fs::create_dir_all(&library).unwrap();
    fs::create_dir_all(&outside).unwrap();
    let fixtures = fixtures_dir();

    copy_fixture(&fixtures, &library, "04_wishmaster.m4a", "inside.m4a");
    copy_fixture(&fixtures, &outside, "03_sunrise.mp3", "outside_song.mp3");

    let junction = library.join("linked-outside");
    let status = Command::new("cmd")
        .args(["/C", "mklink", "/J"])
        .arg(&junction)
        .arg(&outside)
        .status();
    let Ok(status) = status else {
        eprintln!("skipping junction test: could not run cmd");
        return;
    };
    if !status.success() || !junction.exists() {
        eprintln!("skipping junction test: could not create a junction here");
        return;
    }

    let scan = scan_folder(&library).unwrap();
    let titles: Vec<&str> = scan.entries.iter().map(|e| e.song.title.as_str()).collect();
    assert_eq!(titles, vec!["Wishmaster"], "songs outside the folder must not be scanned");

    // Clean up the junction before the temp dir is removed.
    let _ = Command::new("cmd")
        .args(["/C", "rmdir"])
        .arg(&junction)
        .status();
}

#[test]
fn big_fixture_is_scannable() {
    // Guard the large streaming fixture used by the API tests.
    let temp = tempfile::tempdir().unwrap();
    let library = temp.path().join("lib");
    fs::create_dir_all(&library).unwrap();
    let big = big_fixture();
    assert!(big.exists(), "tests/fixtures/big.mp3 is missing");
    fs::copy(&big, library.join("big.mp3")).unwrap();
    let scan = scan_folder(&library).unwrap();
    assert_eq!(scan.entries.len(), 1);
    assert_eq!(scan.entries[0].song.title, "Long Silence");
    assert!(scan.entries[0].song.size > 5_000_000);
}
