//! An original that would lose extra data is replaced only when the user
//! accepted that loss. Run against the real CLI and ffmpeg.
#![cfg(all(unix, feature = "cli"))]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

fn ffmpeg(args: &[&str], out: &Path) {
    let done = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y"])
        .args(args)
        .arg(out)
        .output()
        .unwrap();
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
}

fn replace(home: &Path, src: &Path, flags: &[&str]) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_histv-cli"))
        .args(["--output-mode", "replace", "--overwrite", "yes"])
        .args([
            "--fallback",
            "yes",
            "--save-log",
            "false",
            "--bitrate",
            "0.5",
        ])
        .args(flags)
        .arg(src)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .current_dir(home)
        .output()
        .unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A half transparent video, which no encoder here keeps transparent.
fn transparent(dir: &Path) -> PathBuf {
    let src = dir.join("film.mkv");
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=25:duration=1",
            "-vf",
            "format=yuva420p,colorchannelmixer=aa=0.5",
            "-c:v",
            "ffv1",
        ],
        &src,
    );
    src
}

fn case() -> Option<(tempfile::TempDir, tempfile::TempDir)> {
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return None;
    }
    Some((tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()))
}

#[test]
fn a_predicted_loss_keeps_the_original_and_writes_a_new_file_by_default() {
    let Some((home, dir)) = case() else { return };
    let src = transparent(dir.path());
    let before = std::fs::read(&src).unwrap();
    let out = replace(home.path(), &src, &[]);
    assert!(out.contains("would lose transparency"), "{out}");
    assert_eq!(std::fs::read(&src).unwrap(), before, "{out}");
    assert!(dir.path().join("output/film.mkv").is_file(), "{out}");
}

#[test]
fn an_accepted_loss_replaces_the_original() {
    let Some((home, dir)) = case() else { return };
    let src = transparent(dir.path());
    let before = std::fs::read(&src).unwrap();
    let out = replace(home.path(), &src, &["--data-loss", "convert"]);
    assert!(out.contains("converting anyway"), "{out}");
    assert_ne!(std::fs::read(&src).unwrap(), before, "{out}");
    assert!(!dir.path().join("film.unverified.mkv").exists(), "{out}");
}

#[test]
fn skip_leaves_the_file_alone() {
    let Some((home, dir)) = case() else { return };
    let src = transparent(dir.path());
    let before = std::fs::read(&src).unwrap();
    let out = replace(home.path(), &src, &["--data-loss", "skip"]);
    assert!(out.contains("skipped"), "{out}");
    assert_eq!(std::fs::read(&src).unwrap(), before, "{out}");
    assert!(!dir.path().join("output").exists(), "{out}");
}

#[test]
fn an_ordinary_file_is_not_said_to_lose_anything() {
    let Some((home, dir)) = case() else { return };
    let src = dir.path().join("film.mkv");
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=25:duration=1",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=1",
            "-c:v",
            "libx264",
            "-b:v",
            "8M",
            "-c:a",
            "aac",
            "-metadata:s:a:0",
            "title=Commentary",
            "-metadata:s:a:0",
            "language=eng",
        ],
        &src,
    );
    let out = replace(home.path(), &src, &["--data-loss", "skip"]);
    assert!(!out.contains("would lose"), "{out}");
    assert!(out.contains("Done: 1"), "{out}");
}
