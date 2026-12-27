//! Run the real CLI: repeated folder runs, and what the plan announces.

#![cfg(all(unix, feature = "cli"))]

mod common;

use std::path::Path;
use std::process::Command;

fn video(path: &Path) {
    let ok = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .args(["testsrc2=d=1:r=25:s=160x120", "-c:v", "libx264"])
        .args(["-preset", "ultrafast"])
        .arg(path)
        .status()
        .unwrap()
        .success();
    assert!(ok, "could not make the fixture");
}

/// Run histv-cli in `dir` with a private HOME; returns (success, stderr).
fn cli(dir: &Path, args: &[&str]) -> (bool, String) {
    let home = tempfile::tempdir().unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_histv-cli"))
        .env("XDG_CACHE_HOME", env!("CARGO_TARGET_TMPDIR"))
        .args(["-e", "libx264", "--remote", "never"])
        .args(args)
        .env("HOME", home.path())
        .env("XDG_DATA_HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .current_dir(dir)
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    (out.status.success(), err)
}

#[test]
fn a_second_folder_run_does_not_queue_the_first_runs_output() {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    video(&dir.path().join("v.mkv"));
    for run in 1..=2 {
        let (ok, err) = cli(dir.path(), &[".", "--overwrite", "yes"]);
        // The second run keeps the first run's encode, so encodes nothing.
        assert_eq!(ok, run == 1, "run {run}: {err}");
        assert_eq!(err.contains("Kept: "), run == 2, "run {run}: {err}");
        assert!(err.contains("Collected 1 file "), "run {run}: {err}");
    }
    // Naming a file in the output folder still queues it.
    let (_, err) = cli(dir.path(), &["output/v.mkv", "-o", "again", "--dry-run"]);
    assert!(err.contains("Collected 1 file "), "{err}");
}

#[test]
fn the_plan_announces_an_unrelated_file_replace_mode_will_replace() {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    video(&dir.path().join("a.mp4"));
    std::fs::write(dir.path().join("a.mkv"), b"a different film").unwrap();
    let line = "a.mp4: a.mkv already exists and will be replaced";
    for (policy, announced) in [("yes", true), ("skip", false), ("ask", false)] {
        let (_, err) = cli(
            dir.path(),
            &[
                "a.mp4",
                "--output-mode",
                "replace",
                "--container",
                "mkv",
                "--overwrite",
                policy,
                "--dry-run",
            ],
        );
        assert_eq!(err.contains(line), announced, "{policy}: {err}");
    }
}

#[test]
fn a_second_beside_run_does_not_queue_the_first_runs_output() {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    video(&dir.path().join("v.mp4"));
    let args = [".", "--output-mode", "beside", "--container", "mkv"];
    for run in 1..=2 {
        let (ok, err) = cli(dir.path(), &[&args[..], &["--overwrite", "yes"]].concat());
        // The second run keeps the first run's encode, so encodes nothing.
        assert_eq!(ok, run == 1, "run {run}: {err}");
        assert_eq!(err.contains("Kept: "), run == 2, "run {run}: {err}");
        assert!(err.contains("Collected 1 file "), "run {run}: {err}");
    }
    // A file in `output` with no same-named video beside the folder queues.
    video(&dir.path().join("output").join("other.mkv"));
    let (_, err) = cli(dir.path(), &[&args[..], &["--dry-run"]].concat());
    assert!(err.contains("Collected 2 files "), "{err}");
    // So do a named file and a named `output` folder.
    for (input, n) in [("output/v.mkv", "1 file "), ("output", "2 files ")] {
        let (_, err) = cli(dir.path(), &[input, "--output-mode", "beside", "--dry-run"]);
        assert!(err.contains(&format!("Collected {n}")), "{input}: {err}");
    }
}

/// An original that sits in the output folder is not searched, and no other
/// file's encode replaces it, on this run or a later one.
#[test]
fn an_original_in_the_output_folder_is_never_overwritten() {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    for mode in ["folder", "beside"] {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib");
        let (source, kept, args): (_, _, &[&str]) = if mode == "folder" {
            (
                lib.join("Other/a.mkv"),
                lib.join("Movies/a.mkv"),
                &["lib", "-o", "lib/Movies"],
            )
        } else {
            (
                lib.join("a.mkv"),
                lib.join("output/a.mkv"),
                &["lib", "--output-mode", "beside"],
            )
        };
        std::fs::create_dir_all(source.parent().unwrap()).unwrap();
        std::fs::create_dir_all(kept.parent().unwrap()).unwrap();
        video(&source);
        std::fs::write(&kept, b"an original").unwrap();
        for run in 1..=2 {
            let (_, err) = cli(dir.path(), &[args, &["--overwrite", "yes"]].concat());
            assert_eq!(
                std::fs::read(&kept).unwrap(),
                b"an original",
                "{mode} run {run}: {err}"
            );
        }
    }
}

/// With the output folder inside an input folder, or around it, a file
/// already there is kept: HISTV's own earlier encode cannot be told apart
/// from an original.
#[test]
fn overlapping_input_and_output_folders_never_replace_a_file() {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    // Output inside the input, then around it.
    for (input, out) in [("lib", "lib/done"), ("lib/incoming", "lib")] {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("lib/incoming")).unwrap();
        video(&dir.path().join("lib/incoming/a.mkv"));
        let args = [input, "-o", out, "--overwrite", "yes"];
        let (ok, err) = cli(dir.path(), &args);
        assert!(ok, "{err}");
        let encode = dir.path().join(out).join("a.mkv");
        std::fs::write(&encode, b"an original").unwrap();
        let (_, err) = cli(dir.path(), &args);
        assert_eq!(std::fs::read(&encode).unwrap(), b"an original", "{err}");
        assert!(err.contains("Kept: "), "{err}");
    }
}
