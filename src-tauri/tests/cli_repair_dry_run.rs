//! `--repair-tags` and `--deep-repair` with `--dry-run`: run the real CLI on
//! an MKV with stale statistics tags and check that nothing is written.

#![cfg(all(unix, feature = "cli"))]

mod common;

use std::path::Path;
use std::process::Command;

/// A 2-second MKV whose video statistics tags are far off.
fn stale_tag_mkv(path: &Path) {
    let ok = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .args(["testsrc2=d=2:r=25:s=160x120", "-c:v", "libx264"])
        .args(["-preset", "ultrafast"])
        .args(["-metadata:s:v:0", "BPS=999999999"])
        .args(["-metadata:s:v:0", "NUMBER_OF_BYTES=99999999999"])
        .args(["-metadata:s:v:0", "NUMBER_OF_FRAMES=9999999"])
        .arg(path)
        .status()
        .unwrap()
        .success();
    assert!(ok, "could not make the fixture");
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

/// Run histv-cli on `src` with a private HOME; returns stderr.
fn cli(home: &Path, flags: &[&str], src: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_histv-cli"))
        .env("XDG_CACHE_HOME", env!("CARGO_TARGET_TMPDIR"))
        .args(flags)
        .arg(src)
        .env("HOME", home)
        .env("XDG_DATA_HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .current_dir(home)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(out.status.success(), "{err}");
    err
}

fn dry_run_writes_nothing(flag: &str) {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("stale.mkv");
    stale_tag_mkv(&src);
    let before = std::fs::read(&src).unwrap();

    let err = cli(home.path(), &[flag, "--dry-run"], &src);

    assert!(
        std::fs::read(&src).unwrap() == before,
        "source was modified"
    );
    assert_eq!(names(dir.path()), vec!["stale.mkv"]);
    assert!(err.contains("stale.mkv - would update "), "{err}");
    assert!(err.contains("No files were modified."), "{err}");

    // The same command without --dry-run does patch this fixture.
    cli(home.path(), &[flag], &src);
    assert!(
        std::fs::read(&src).unwrap() != before,
        "fixture not patchable"
    );
}

#[test]
fn repair_tags_dry_run_writes_nothing() {
    dry_run_writes_nothing("--repair-tags");
}

#[test]
fn deep_repair_dry_run_writes_nothing() {
    dry_run_writes_nothing("--deep-repair");
}
