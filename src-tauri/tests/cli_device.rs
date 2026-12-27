//! `--device` naming a card that is not there stops the run before any file is
//! touched.
#![cfg(all(target_os = "linux", feature = "cli"))]

mod common;

use std::process::Command;

#[test]
fn an_absent_device_stops_the_run() {
    if !common::require_ffmpeg() {
        common::skipped("no ffmpeg");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("a.mkv");
    std::fs::write(&source, b"not a video").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_histv-cli"))
        .env("XDG_CACHE_HOME", dir.path())
        .args(["--device", "ffff:ff:1f.7", "--output-mode", "replace"])
        .arg(&source)
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(4), "{said}");
    assert!(
        said.contains("No graphics card matches --device ffff:ff:1f.7"),
        "{said}"
    );
    assert_eq!(std::fs::read(&source).unwrap(), b"not a video");
}
