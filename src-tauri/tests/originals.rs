//! Replace mode leaves a file with all it had, or leaves it alone. Runs the
//! real CLI with the system ffmpeg.

#![cfg(all(unix, feature = "cli"))]

mod common;

use std::path::Path;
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
