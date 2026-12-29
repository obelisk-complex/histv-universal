//! Replace mode leaves a file with all it had, or leaves it alone. Runs the
//! real CLI with the system ffmpeg.

#![cfg(all(unix, feature = "cli"))]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

fn run(program: &str, args: &[&str]) -> String {
    let out = Command::new(program).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// Run histv-cli in Replace mode on `src` with a private HOME; returns its log.
fn replace(home: &Path, flags: &[&str], src: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_histv-cli"))
        .args(["--output-mode", "replace", "--overwrite", "yes"])
        .args(flags)
        .arg(src)
        .env("HOME", home)
        .env("XDG_DATA_HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .current_dir(home)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The flags of each subtitle track.
fn subtitle_flags(video: &Path) -> Vec<String> {
    run(
        "ffprobe",
        &[
            "-v",
            "error",
            "-select_streams",
            "s",
            "-show_entries",
            "stream_disposition=default,forced,hearing_impaired",
            "-of",
            "compact=p=0",
            text(video),
        ],
    )
    .lines()
    .map(str::to_string)
    .collect()
}

#[test]
fn replace_keeps_the_subtitle_flags_in_matroska() {
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let subtitles = dir.path().join("a.srt");
    std::fs::write(&subtitles, "1\n00:00:00,100 --> 00:00:00,900\nhello\n").unwrap();
    let src = dir.path().join("film.mkv");
    #[rustfmt::skip]
    run("ffmpeg", &[
        "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=320x240:r=24:d=1",
        "-i", text(&subtitles), "-i", text(&subtitles),
        "-map", "0:v", "-map", "1", "-map", "2", "-c:v", "libx264", "-c:s", "srt",
        "-disposition:s:0", "forced", "-disposition:s:1", "hearing_impaired",
        text(&src),
    ]);
    let before = subtitle_flags(&src);
    let original = std::fs::read(&src).unwrap();

    let log = replace(home.path(), &["-b", "50"], &src);

    assert!(std::fs::read(&src).unwrap() != original, "{log}");
    assert_eq!(subtitle_flags(&src), before, "{log}");
}

/// ffmpeg 4.4 writes no forced flag into MP4, and reads none back, so the
/// file's own mark is looked for. Without an MP4Box that can write it, the
/// loss is said ahead, the original stays and the new file goes in `output`.
#[test]
fn replace_keeps_the_forced_flag_in_mp4() {
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let subtitles = dir.path().join("a.srt");
    std::fs::write(&subtitles, "1\n00:00:00,100 --> 00:00:00,900\nhello\n").unwrap();
    let src = dir.path().join("film.mkv");
    #[rustfmt::skip]
    run("ffmpeg", &[
        "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=320x240:r=24:d=1",
        "-i", text(&subtitles), "-map", "0:v", "-map", "1", "-c:v", "libx264",
        "-c:s", "srt", "-disposition:s:0", "forced", text(&src),
    ]);

    let original = std::fs::read(&src).unwrap();

    let log = replace(home.path(), &["-b", "50", "--container", "mp4"], &src);

    let Ok(mp4) = std::fs::read(dir.path().join("film.mp4")) else {
        assert!(std::fs::read(&src).unwrap() == original, "{log}");
        assert!(
            log.contains("Subtitles for foreign speech no longer show on their own"),
            "{log}"
        );
        assert!(dir.path().join("output/film.mp4").is_file(), "{log}");
        return;
    };
    let mark = b"urn:mpeg:dash:role:2011\0forced-subtitle";
    assert!(mp4.windows(mark.len()).any(|w| w == mark), "{log}");
}

// ── Dolby Vision in Matroska ────────────────────────────────────

/// One second of profile 8.1 with DTS sound and a forced subtitle track.
/// Kept as a file: ffmpeg 4.4 cannot write a Dolby Vision record into
/// Matroska.
fn dovi_fixture(dir: &Path) -> (PathBuf, Vec<u8>) {
    let bytes = include_bytes!("fixtures/dovi81.mkv").to_vec();
    let src = dir.join("film.mkv");
    std::fs::write(&src, &bytes).unwrap();
    (src, bytes)
}

fn record(video: &Path) -> (Option<u8>, Option<u8>) {
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(histv_lib::probe::dovi_record_of(video))
}

#[test]
fn the_record_of_a_matroska_file_is_read() {
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (src, _) = dovi_fixture(dir.path());
    assert_eq!(record(&src), (Some(8), Some(1)));
}

/// A copy stays the Matroska it was, with its record. An ffmpeg that cannot
/// write the record leaves the original.
#[test]
fn a_copied_dolby_vision_file_stays_matroska() {
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (src, original) = dovi_fixture(dir.path());

    let log = replace(home.path(), &["-b", "50"], &src);

    assert!(!dir.path().join("film.mp4").exists(), "{log}");
    assert!(!dir.path().join("film.unverified.mp4").exists(), "{log}");
    assert_eq!(record(&src), (Some(8), Some(1)), "{log}");
    let kept = std::fs::read(&src).unwrap() == original;
    assert!(kept || log.contains("Done"), "{log}");
}

/// A re-encode never replaces the file with one that lacks its Dolby Vision.
#[test]
fn an_encode_does_not_drop_dolby_vision() {
    if !common::require_ffmpeg() || !common::has_encoder("libx265") {
        common::skipped("ffmpeg with libx265 not found");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (src, original) = dovi_fixture(dir.path());

    let log = replace(home.path(), &["-b", "0.05", "-e", "libx265"], &src);

    let mp4 = dir.path().join("film.mp4");
    if mp4.exists() {
        assert_eq!(record(&mp4), (Some(8), Some(1)), "{log}");
    } else if std::fs::read(&src).unwrap() != original {
        assert_eq!(record(&src), (Some(8), Some(1)), "{log}");
    }
}
