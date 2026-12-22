//! Shared helpers for the integration tests.
//!
//! Tests copy pre-built, tiny audio fixtures into temporary folders so they
//! never depend on ffmpeg at test time and never touch the user's real music
//! or settings.

#![allow(dead_code)]

use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

/// Folder holding the pre-built audio and image fixtures.
pub fn fixtures_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests")
        .join("fixtures")
}

/// Copy one fixture into `library` at the given relative path.
pub fn copy_fixture(fixtures: &Path, library: &Path, fixture: &str, relative: &str) -> PathBuf {
    let target = library.join(relative);
    if let Some(parent) = target.parent() {
        fs::create_dir_all(parent).unwrap();
    }
    fs::copy(fixtures.join(fixture), &target).unwrap();
    target
}

/// A temporary music folder with six tagged songs, one untagged song, one
/// corrupt `.mp3`, an image and a text file.
///
/// Returns `(temp_dir, library_dir)`. Keep `temp_dir` alive for the test.
pub fn build_sample_library() -> (TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let library = temp.path().join("Music");
    fs::create_dir_all(&library).unwrap();
    let fixtures = fixtures_dir();

    copy_fixture(
        &fixtures,
        &library,
        "01_midnight.mp3",
        "M83/Hurry Up, We're Dreaming/01 - Midnight City.mp3",
    );
    copy_fixture(
        &fixtures,
        &library,
        "02_cafe.m4a",
        "Energy 52/Greatest Hits/02 - Café del Mar.m4a",
    );
    copy_fixture(
        &fixtures,
        &library,
        "03_sunrise.mp3",
        "The Daybreakers/Night Songs/03 - Sunrise.mp3",
    );
    copy_fixture(
        &fixtures,
        &library,
        "04_wishmaster.m4a",
        "Nightwish/Wishmaster/01 - Wishmaster.m4a",
    );
    copy_fixture(
        &fixtures,
        &library,
        "05_nochnaya.mp3",
        "Кино/Группа крови/04 - Ночная прогулка.mp3",
    );
    copy_fixture(
        &fixtures,
        &library,
        "06_yoru.m4a",
        "宇多田ヒカル/Distance/07 - 夜の散歩.m4a",
    );
    copy_fixture(&fixtures, &library, "untagged_base.mp3", "Misc/untagged track.mp3");
    copy_fixture(&fixtures, &library, "corrupt.mp3", "Misc/broken.mp3");
    fs::write(
        library.join("cover.png"),
        fs::read(fixtures.join("cover.png")).unwrap(),
    )
    .unwrap();
    fs::write(library.join("readme.txt"), "not a song").unwrap();

    (temp, library)
}

/// Path of the big fixture used for streaming/cancellation tests.
pub fn big_fixture() -> PathBuf {
    fixtures_dir().join("big.mp3")
}
