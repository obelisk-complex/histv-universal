//! Precision mode with each software encoder, on little memory and on much.
//! Run against the real CLI and ffmpeg.
#![cfg(feature = "cli")]

use std::path::{Path, PathBuf};
use std::process::Command;

mod common;

/// Seconds of MJPEG, which is re-encoded however small it is.
fn film(dir: &Path, secs: u32, size: &str) -> PathBuf {
    let out = dir.join("film.mkv");
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg(format!("testsrc2=size={size}:rate=25:d={secs}"))
        .args(["-c:v", "mjpeg", "-q:v", "20"])
        .arg(&out)
        .status()
        .unwrap();
    assert!(status.success());
    out
}

fn pictures(path: &Path) -> usize {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-count_packets", "-select_streams", "v:0"])
        .args(["-show_entries", "stream=nb_read_packets", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .trim_end_matches(',')
        .parse()
        .unwrap()
}

/// Converts `src` in place in precision mode, on a machine with `ram` GB, and
/// returns the log. The new file has every picture.
fn convert(src: &Path, ram: u32, args: &[&str]) -> String {
    let home = tempfile::tempdir().unwrap();
    let had = pictures(src);
    let out = Command::new(env!("CARGO_BIN_EXE_histv-cli"))
        .args(["--precision", "--rc", "crf", "-b", "50"])
        .args(["--overwrite", "yes", "--fallback", "yes"])
        .args(["--save-log", "false", "--output-mode", "replace"])
        .args(["--container", "mkv"])
        .args(args)
        .arg(src)
        .env("HOME", home.path())
        .env("HISTV_RAM_GB", ram.to_string())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .current_dir(home.path())
        .output()
        .unwrap();
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "{log}");
    assert_eq!(pictures(src), had, "{log}");
    log
}

#[test]
fn precision_mode_converts_with_each_software_encoder_on_any_memory() {
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return;
    }
    for encoder in ["libx264", "libx265", "libsvtav1"] {
        if !common::has_encoder(encoder) {
            common::skipped(&format!("no {encoder}"));
            continue;
        }
        for ram in [4, 32] {
            let dir = tempfile::tempdir().unwrap();
            let src = film(dir.path(), 4, "320x240");
            let log = convert(&src, ram, &["--encoder", encoder, "--crf", "24"]);
            let long = encoder == "libx264" && ram == 32;
            let said = if long {
                "Precision mode: rc-lookahead 250 (32GB RAM)".to_string()
            } else {
                format!("Precision mode: default lookahead ({ram}GB RAM)")
            };
            assert!(log.contains(&said), "{encoder} {ram}: {log}");
            assert_eq!(log.contains("-rc-lookahead"), long, "{encoder}: {log}");
            assert!(log.contains("-crf 24"), "{encoder}: {log}");
            assert!(log.contains("-maxrate 75000000"), "{encoder}: {log}");
        }
    }
}

/// A CRF estimate above the source's bitrate leads to CQP, which also has to
/// encode on little memory. Files under two minutes are not estimated.
#[test]
fn precision_mode_falls_back_to_cqp_on_little_memory() {
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return;
    }
    for encoder in ["libx264", "libx265"] {
        let dir = tempfile::tempdir().unwrap();
        let src = film(dir.path(), 125, "160x120");
        let log = convert(&src, 4, &["--encoder", encoder, "--crf", "1"]);
        assert!(log.contains("falling back to CQP"), "{encoder}: {log}");
    }
}

/// A graphics card encoder that fails hands the file to a software one.
#[test]
fn precision_mode_with_a_failing_card_encoder_converts_on_little_memory() {
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return;
    }
    // One this system's ffmpeg cannot run.
    let card = if cfg!(target_os = "macos") {
        "h264_amf"
    } else {
        "h264_videotoolbox"
    };
    let dir = tempfile::tempdir().unwrap();
    let src = film(dir.path(), 4, "320x240");
    let log = convert(&src, 4, &["--encoder", card]);
    assert!(log.contains("Falling back to software encoder"), "{log}");
}
