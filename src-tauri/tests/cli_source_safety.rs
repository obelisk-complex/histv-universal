//! Run the real CLI and check source files: `--dry-run` writes nothing, and an
//! output folder that is the source's own folder never costs the source.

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

#[test]
fn plain_dry_run_writes_nothing() {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("stale.mkv");
    stale_tag_mkv(&src);
    let before = std::fs::read(&src).unwrap();

    cli(home.path(), &["--dry-run"], &src);

    assert!(
        std::fs::read(&src).unwrap() == before,
        "source was modified"
    );
    assert_eq!(names(dir.path()), vec!["stale.mkv"]);
}

/// `-o` pointing at the source's folder, with `--overwrite yes`. A relative
/// input made ffmpeg write over it; an absolute one got it deleted.
fn source_survives_output_over_it(relative: bool) {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    // MP4, so tag repair cannot touch the bytes compared below.
    let src = dir.path().join("self.mp4");
    stale_tag_mkv(&src);
    let before = std::fs::read(&src).unwrap();
    let (input, output) = if relative {
        (Path::new("self.mp4"), Path::new("."))
    } else {
        (src.as_path(), dir.path())
    };

    let run = Command::new(env!("CARGO_BIN_EXE_histv-cli"))
        .arg(input)
        .arg("-o")
        .arg(output)
        .args(["--overwrite", "yes", "-e", "libx264", "-b", "0.05"])
        .env("HOME", home.path())
        .env("XDG_DATA_HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .current_dir(dir.path())
        .output()
        .unwrap();

    let err = String::from_utf8_lossy(&run.stderr);
    assert!(
        std::fs::read(&src).ok() == Some(before),
        "source lost: {err}"
    );
    assert!(!run.status.success(), "{err}");
}

#[test]
fn relative_output_dot_keeps_the_source() {
    source_survives_output_over_it(true);
}

#[test]
fn absolute_output_over_the_source_keeps_it() {
    source_survives_output_over_it(false);
}

/// The default output folder sits inside the folder being scanned, so a second
/// run finds the first run's output.
#[test]
fn a_second_run_over_the_same_folder_succeeds() {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    stale_tag_mkv(&dir.path().join("v.mkv"));
    let run = |mode: &str| {
        Command::new(env!("CARGO_BIN_EXE_histv-cli"))
            .args([".", "--overwrite", "yes", "-e", "libx264", "-b", "0.05"])
            .args(["--output-mode", mode])
            .env("HOME", home.path())
            .env("XDG_DATA_HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .current_dir(dir.path())
            .output()
            .unwrap()
    };
    for (mode, attempt) in [("folder", 1), ("folder", 2), ("beside", 3)] {
        let out = run(mode);
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(out.status.success(), "{mode} run {attempt}: {err}");
    }
}

/// Only HISTV's default output folder is taken for an earlier run's output.
#[test]
fn a_chosen_output_folder_inside_the_scan_keeps_its_sources() {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    for chosen in ["Movies", "output"] {
        let home = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        for sub in [chosen, "Other"] {
            std::fs::create_dir_all(dir.path().join("lib").join(sub)).unwrap();
        }
        let original = dir.path().join("lib").join(chosen).join("a.mkv");
        stale_tag_mkv(&original);
        stale_tag_mkv(&dir.path().join("lib/Other/a.mkv"));
        let before = std::fs::metadata(&original).unwrap().len();

        let run = Command::new(env!("CARGO_BIN_EXE_histv-cli"))
            .args(["lib", "-o", &format!("lib/{chosen}"), "--overwrite", "yes"])
            .args(["-e", "libx264", "-b", "0.05"])
            .env("HOME", home.path())
            .env("XDG_DATA_HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .current_dir(dir.path())
            .output()
            .unwrap();

        let err = String::from_utf8_lossy(&run.stderr);
        // Tag repair may touch the original; an encode would shrink it.
        let after = std::fs::metadata(&original).unwrap().len();
        assert!(after.abs_diff(before) < 1024, "{chosen}: {err}");
        assert!(!run.status.success(), "{chosen}: {err}");
    }
}

#[test]
fn adding_a_file_does_not_write_into_it() {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let out = tempfile::tempdir().unwrap();
    let src = dir.path().join("stale.mkv");
    stale_tag_mkv(&src);
    let before = std::fs::read(&src).unwrap();
    let out_arg = out.path().to_string_lossy().into_owned();
    cli(
        home.path(),
        &["--output-mode", "folder", "--output", &out_arg],
        &src,
    );
    assert!(std::fs::read(&src).unwrap() == before, "source changed");
}

#[test]
fn a_compatibility_mode_plan_does_not_copy_hevc() {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("low.mp4");
    let made = Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=d=2:s=160x120"])
        .args(["-c:v", "libx265", "-crf", "45"])
        .arg(&src)
        .status()
        .unwrap();
    assert!(made.success());
    let plan = cli(
        home.path(),
        &["--compat", "--dry-run", "--bitrate", "50"],
        &src,
    );
    assert!(!plan.contains("Copy"), "{plan}");
}

#[test]
fn a_compatibility_mode_plan_does_not_copy_10_bit_h264() {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("low.mp4");
    let made = Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=d=2:s=160x120"])
        .args(["-c:v", "libx264", "-pix_fmt", "yuv420p10le"])
        .arg(&src)
        .status()
        .unwrap();
    assert!(made.success());
    let plan = cli(
        home.path(),
        &["--compat", "--dry-run", "--bitrate", "50"],
        &src,
    );
    assert!(!plan.contains("Copy"), "{plan}");
}

/// Run histv-cli on `args` from `cwd` while `locked` cannot be written; its
/// messages. `None` when that cannot be arranged (root writes anywhere).
#[cfg(unix)]
fn run_locked(cwd: &Path, locked: &Path, args: &[&str]) -> Option<String> {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let set = |mode| {
        std::fs::set_permissions(locked, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    set(0o555);
    let out = std::fs::write(locked.join("try"), b"").is_err().then(|| {
        Command::new(env!("CARGO_BIN_EXE_histv-cli"))
            .args(args)
            .args(["-e", "libx264", "-b", "0.001"])
            .env("HOME", home.path())
            .env("XDG_DATA_HOME", home.path())
            .env("XDG_CONFIG_HOME", home.path())
            .current_dir(cwd)
            .output()
            .unwrap()
    });
    set(0o755);
    out.map(|o| String::from_utf8_lossy(&o.stderr).into_owned())
}

#[cfg(unix)]
#[test]
fn an_unwritable_working_directory_is_named() {
    if !common::require_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    stale_tag_mkv(&dir.path().join("a.mkv"));
    let args = ["a.mkv", "--output-mode", "replace"];
    let Some(err) = run_locked(dir.path(), dir.path(), &args) else {
        return;
    };
    let named = format!(
        "cannot write to {}",
        dir.path().canonicalize().unwrap().display()
    );
    assert!(err.contains(&named), "{err}");
}

#[cfg(unix)]
#[test]
fn an_existing_output_is_skipped_even_in_a_folder_that_cannot_be_written() {
    if !common::require_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    stale_tag_mkv(&dir.path().join("a.mkv"));
    let out = dir.path().join("output");
    std::fs::create_dir(&out).unwrap();
    std::fs::write(out.join("a.mkv"), b"earlier").unwrap();
    let args = ["a.mkv", "--output-mode", "beside", "--overwrite", "skip"];
    let Some(err) = run_locked(dir.path(), &out, &args) else {
        return;
    };
    assert!(err.contains("Skipped"), "{err}");
    assert!(!err.contains("cannot write"), "{err}");
}

#[test]
fn a_read_only_output_folder_does_not_stop_skipping() {
    use std::os::unix::fs::PermissionsExt;
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let src = dir.path().join("done.mkv");
    stale_tag_mkv(&src);
    std::fs::write(out.join("done.mkv"), b"earlier encode").unwrap();
    std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o555)).unwrap();

    let run = Command::new(env!("CARGO_BIN_EXE_histv-cli"))
        .args([
            "--overwrite",
            "skip",
            "-e",
            "libx264",
            "--codec",
            "h264",
            "-o",
        ])
        .arg(&out)
        .arg(&src)
        .env("HOME", home.path())
        .env("XDG_DATA_HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .current_dir(home.path())
        .output()
        .unwrap();
    std::fs::set_permissions(&out, std::fs::Permissions::from_mode(0o755)).unwrap();

    let err = String::from_utf8_lossy(&run.stderr);
    // 3: nothing was encoded.
    assert_eq!(run.status.code(), Some(3), "{err}");
    assert_eq!(
        std::fs::read(out.join("done.mkv")).unwrap(),
        b"earlier encode"
    );
}

/// The CLI always forces an encoder, HEVC by default. An H.264 file just over
/// the target is still copied, as the plan says, not re-encoded.
#[test]
fn an_h264_file_just_over_the_target_is_copied() {
    if !common::require_ffmpeg() {
        eprintln!("skipped: ffmpeg not available");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("a.mkv");
    let ok = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .args(["testsrc2=d=4:r=25:s=320x240,noise=alls=60:allf=t"])
        .args(["-c:v", "libx264", "-preset", "ultrafast"])
        .args(["-b:v", "2M", "-minrate", "2M", "-maxrate", "2M"])
        .args(["-bufsize", "500k", "-x264-params", "nal-hrd=cbr"])
        .arg(&src)
        .status()
        .unwrap()
        .success();
    assert!(ok, "could not make the fixture");

    let err = cli(home.path(), &["--bitrate", "1.75"], &src);

    let out = home.path().join("output/a.mkv");
    let probe = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-show_entries", "stream=codec_name", "-of", "csv=p=0"])
        .arg(&out)
        .output()
        .unwrap();
    assert_eq!(
        String::from_utf8_lossy(&probe.stdout).trim(),
        "h264",
        "{err}"
    );
}
