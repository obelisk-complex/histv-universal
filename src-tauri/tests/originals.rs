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

const FORCED_MARK: &[u8] = b"urn:mpeg:dash:role:2011\0forced-subtitle";

fn find(data: &[u8], what: &[u8]) -> Vec<usize> {
    let found = data.windows(what.len()).enumerate();
    found
        .filter(|(_, w)| *w == what)
        .map(|(at, _)| at)
        .collect()
}

/// Whether each track after the video of an MP4 written with `+faststart`
/// carries the forced mark. Read from the file: ffprobe 4.4 does not.
fn forced_marks(video: &Path) -> Vec<bool> {
    let data = std::fs::read(video).unwrap();
    let end = find(&data, b"mdat")[0];
    let traks = find(&data[..end], b"trak");
    let ends = traks.iter().skip(1).copied().chain([end]);
    let tracks = traks.iter().zip(ends).skip(1);
    tracks
        .map(|(&from, to)| !find(&data[from..to], FORCED_MARK).is_empty())
        .collect()
}

/// The marks an MP4 can only carry if ffmpeg or MP4Box writes them.
fn other_flags(video: &Path) -> Vec<String> {
    run(
        "ffprobe",
        &[
            "-v",
            "error",
            "-select_streams",
            "s",
            "-show_entries",
            "stream_disposition=hearing_impaired,comment",
            "-of",
            "compact=p=0",
            text(video),
        ],
    )
    .lines()
    .map(str::to_string)
    .collect()
}

fn packages_dolby_vision() -> bool {
    Command::new("MP4Box")
        .arg("-version")
        .output()
        .is_ok_and(|out| {
            let version = [out.stdout, out.stderr].concat();
            histv_lib::dovi_tools::mp4box_supports_dvp(&String::from_utf8_lossy(&version))
        })
}

/// An H.264 MKV with one subtitle track for each of `dispositions`.
fn subtitled(dir: &Path, dispositions: &[&str]) -> PathBuf {
    let subtitles = dir.join("a.srt");
    std::fs::write(&subtitles, "1\n00:00:00,100 --> 00:00:00,900\nhello\n").unwrap();
    let src = dir.join("film.mkv");
    let mut args = vec!["-v", "error", "-y", "-f", "lavfi", "-i"];
    args.push("testsrc2=s=320x240:r=24:d=1");
    for _ in dispositions {
        args.extend(["-i", text(&subtitles)]);
    }
    let maps: Vec<String> = (0..=dispositions.len()).map(|n| n.to_string()).collect();
    for map in &maps {
        args.extend(["-map", map]);
    }
    args.extend(["-c:v", "libx264", "-c:s", "srt"]);
    let options: Vec<String> = (0..dispositions.len())
        .map(|n| format!("-disposition:s:{n}"))
        .collect();
    for (option, disposition) in options.iter().zip(dispositions) {
        args.extend([option.as_str(), disposition]);
    }
    args.push(text(&src));
    run("ffmpeg", &args);
    src
}

/// What a plain remux by the tests' ffmpeg keeps in MP4: 4.4 writes no mark.
fn remuxed(src: &Path, dir: &Path) -> PathBuf {
    let trial = dir.join("trial.mp4");
    #[rustfmt::skip]
    run("ffmpeg", &[
        "-v", "error", "-y", "-i", text(src), "-map", "0", "-c:v", "copy",
        "-c:s", "mov_text", "-movflags", "+faststart", text(&trial),
    ]);
    trial
}

/// Replace a file with these subtitle tracks by MP4. It is replaced where the
/// new file holds every mark, and otherwise left alone with the loss said.
fn replace_with_mp4(dispositions: &[&str]) {
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let src = subtitled(dir.path(), dispositions);
    let original = std::fs::read(&src).unwrap();
    let forced: Vec<bool> = dispositions.iter().map(|d| d.contains("forced")).collect();
    let trial = remuxed(&src, home.path());
    let keeps_forced = forced_marks(&trial) == forced || packages_dolby_vision();
    let keeps_others = other_flags(&trial) == other_flags(&src);

    let log = replace(home.path(), &["-b", "50", "--container", "mp4"], &src);

    let said_forced = log.contains("Subtitles for foreign speech no longer show on their own");
    assert_eq!(said_forced, !keeps_forced, "{dispositions:?}: {log}");
    let mp4 = dir.path().join("film.mp4");
    if keeps_forced && keeps_others {
        assert_eq!(forced_marks(&mp4), forced, "{dispositions:?}: {log}");
        assert!(!src.exists(), "{dispositions:?}: {log}");
    } else {
        assert!(std::fs::read(&src).unwrap() == original, "{log}");
        assert!(!mp4.exists(), "{dispositions:?}: {log}");
        assert!(dir.path().join("output/film.mp4").is_file(), "{log}");
    }
}

#[test]
fn replace_keeps_the_forced_flag_in_mp4() {
    replace_with_mp4(&["forced"]);
}

#[test]
fn replace_keeps_each_of_several_forced_flags_in_mp4() {
    replace_with_mp4(&["forced", "forced"]);
}

#[test]
fn replace_keeps_forced_and_unforced_tracks_apart_in_mp4() {
    replace_with_mp4(&["0", "forced", "0"]);
}

#[test]
fn replace_keeps_or_keeps_back_a_hearing_impaired_track() {
    replace_with_mp4(&["forced", "hearing_impaired"]);
}

#[test]
fn replace_keeps_or_keeps_back_a_forced_commentary_track() {
    replace_with_mp4(&["forced+comment"]);
}

/// An ffmpeg that passes the check ahead and then writes an encode without the
/// marks: the check after the encode keeps the original.
#[test]
fn a_forced_mark_dropped_by_the_encode_keeps_the_original() {
    use std::os::unix::fs::PermissionsExt;
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return;
    }
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let src = subtitled(dir.path(), &["forced"]);
    let original = std::fs::read(&src).unwrap();

    // HISTV takes the ffmpeg and MP4Box beside it first.
    let bin = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let cli = bin.path().join("histv-cli");
    std::fs::hard_link(env!("CARGO_BIN_EXE_histv-cli"), &cli).unwrap();
    let real = |name: &str| {
        let path = std::env::var_os("PATH").unwrap();
        let mut found = std::env::split_paths(&path).map(|d| d.join(name));
        found.find(|p| p.is_file()).unwrap()
    };
    std::os::unix::fs::symlink(real("ffprobe"), bin.path().join("ffprobe")).unwrap();
    let ffmpeg = format!(
        r#"#!/bin/sh
for last; do :; done
case "$last" in
  *histv-tmp*.mp4)
    n=$#; i=1
    for a; do [ $i -lt $n ] && set -- "$@" "$a"; i=$((i+1)); done
    shift $n
    : > "{dropped}"
    exec "{real}" "$@" -disposition:s 0 "$last" ;;
esac
exec "{real}" "$@"
"#,
        dropped = home.path().join("dropped").display(),
        real = real("ffmpeg").display()
    );
    for (name, body) in [
        ("ffmpeg", ffmpeg.as_str()),
        ("MP4Box", "#!/bin/sh\n[ \"$1\" = -version ]\n"),
    ] {
        let path = bin.path().join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let out = Command::new(&cli)
        .args(["--output-mode", "replace", "--overwrite", "yes"])
        .args(["-b", "50", "--container", "mp4"])
        .arg(&src)
        .env("HOME", home.path())
        .env("XDG_DATA_HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .current_dir(home.path())
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stderr);

    assert!(home.path().join("dropped").exists(), "{log}");
    assert!(std::fs::read(&src).unwrap() == original, "{log}");
    assert!(!dir.path().join("film.mp4").exists(), "{log}");
    assert!(log.contains("forced subtitle"), "{log}");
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
