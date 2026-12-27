//! The forced flag stays on its own subtitle track in MP4 output, whatever
//! handler the source's tracks have. Runs the real CLI, ffmpeg and MP4Box.

#![cfg(all(unix, feature = "cli"))]

mod common;

use std::path::Path;
use std::process::Command;

fn output(program: &str, args: &[&str]) -> std::process::Output {
    let out = Command::new(program).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

fn has_tools() -> bool {
    let mp4box = Command::new("MP4Box")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success());
    let found = mp4box && common::require_ffmpeg();
    if !found {
        common::skipped("ffmpeg or MP4Box not found");
    }
    found
}

/// Whether each timed text track of the MP4 is marked forced, as MP4Box
/// lists them: ffprobe 4.4 does not read the mark.
fn forced_marks(video: &Path) -> Vec<bool> {
    let out = output("MP4Box", &["-info", text(video)]);
    let info =
        String::from_utf8_lossy(&out.stderr).into_owned() + &String::from_utf8_lossy(&out.stdout);
    info.split("# Track ")
        .skip(1)
        .filter(|track| track.contains("tx3g"))
        .map(|track| track.contains("forced-subtitle"))
        .collect()
}

/// An MP4 with a full subtitle track and, after it, a forced one, each
/// imported with the handler named (MP4Box's own is `text`).
fn source(dir: &Path, handlers: [&str; 2]) -> std::path::PathBuf {
    let video = dir.join("v.mp4");
    #[rustfmt::skip]
    output("ffmpeg", &[
        "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=320x240:r=24:d=1",
        "-c:v", "libx264", text(&video),
    ]);
    let subtitles = [("full.srt", "all of it"), ("forced.srt", "signs")].map(|(name, line)| {
        let path = dir.join(name);
        std::fs::write(&path, format!("1\n00:00:00,100 --> 00:00:00,900\n{line}\n")).unwrap();
        path
    });
    let [full, forced] = [0, 1].map(|n| format!("{}{}", text(&subtitles[n]), handlers[n]));
    let mixed = dir.join("mixed.mp4");
    #[rustfmt::skip]
    output("MP4Box", &[
        "-quiet", "-add", text(&video), "-add", &full, "-add", &forced, "-new", text(&mixed),
    ]);
    let film = dir.join("film.mp4");
    output(
        "MP4Box",
        &[
            "-quiet",
            "-kind",
            "3=urn:mpeg:dash:role:2011=forced-subtitle",
            text(&mixed),
            "-out",
            text(&film),
        ],
    );
    assert_eq!(forced_marks(&film), [false, true], "fixture");
    film
}

/// Replace the file; it is then either untouched or has its marks as they were.
fn replace_keeps_the_marks(handlers: [&str; 2]) {
    if !has_tools() {
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let film = source(dir.path(), handlers);
    let original = std::fs::read(&film).unwrap();

    let out = Command::new(env!("CARGO_BIN_EXE_histv-cli"))
        .env("XDG_CACHE_HOME", env!("CARGO_TARGET_TMPDIR"))
        .args(["--output-mode", "replace", "--overwrite", "yes", "-b", "50"])
        .arg(&film)
        .env("HOME", home.path())
        .env("XDG_DATA_HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .current_dir(home.path())
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stderr);

    assert!(std::fs::read(&film).unwrap() != original, "{log}");
    assert_eq!(forced_marks(&film), [false, true], "{log}");
}

#[test]
fn a_text_track_ahead_of_a_forced_one_is_not_marked() {
    replace_keeps_the_marks(["", ":hdlr=sbtl"]);
}

#[test]
fn a_forced_track_with_the_text_handler_stays_forced() {
    replace_keeps_the_marks(["", ""]);
}
