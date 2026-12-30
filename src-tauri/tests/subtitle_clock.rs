//! Each subtitle line stays on screen at the same moment of the film. Run
//! against the real CLI and ffmpeg.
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

/// Replaces `src` with a file in `container` and returns it with the log.
fn convert(home: &Path, src: &Path, flags: &[&str], container: &str) -> (PathBuf, String) {
    let before = std::fs::read(src).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_histv-cli"))
        .args(["--overwrite", "yes", "--fallback", "yes"])
        .args(["--save-log", "false", "--output-mode", "replace"])
        .args(["--container", container])
        .args(flags)
        .arg(src)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .current_dir(home)
        .output()
        .unwrap();
    let log = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    let new = src.with_extension(container);
    let replaced = std::fs::read(&new).is_ok_and(|now| now != before);
    assert!(replaced && (new == src || !src.exists()), "{log}");
    let video = if flags.contains(&"-e") {
        "-c:v libx265"
    } else {
        "-c:v copy"
    };
    assert!(log.contains(video), "{log}");
    (new, log)
}

/// Each packet of `track` as its time, length, size and whether a player
/// shows it.
fn packets(path: &Path, track: &str) -> Vec<(f64, f64, f64, bool)> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", track, "-of", "compact"])
        .args(["-show_entries", "packet=pts_time,duration_time,size,flags"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter(|l| l.starts_with("packet|"))
        .map(|line| {
            let field = |key: &str| {
                line.split('|')
                    .find_map(|f| f.strip_prefix(key)?.strip_prefix('='))
                    .unwrap_or_default()
                    .trim_end_matches("side_data")
            };
            let number = |key: &str| field(key).parse().unwrap_or(0.0);
            let shown = !field("flags").contains('D');
            (
                number("pts_time"),
                number("duration_time"),
                number("size"),
                shown,
            )
        })
        .collect()
}

/// When each line of `path` appears and leaves, counted from the first sound,
/// or the first picture of a silent film. `hidden` counts packets the file
/// marks as not to be shown.
fn lines(path: &Path, hidden: bool) -> Vec<(f64, f64)> {
    let first = |track: &str| {
        packets(path, track)
            .into_iter()
            .filter(|p| hidden || p.3)
            .map(|p| p.0)
            .reduce(f64::min)
    };
    let film = first("a:0").or_else(|| first("v:0")).unwrap();
    packets(path, "s:0")
        .into_iter()
        // Two bytes is MP4's empty sample.
        .filter(|p| p.2 > 2.0)
        .map(|(at, length, ..)| (at - film, at - film + length))
        .collect()
}

#[track_caller]
fn same_times(had: &[(f64, f64)], has: &[(f64, f64)], what: &str) {
    assert_eq!(had.len(), has.len(), "{has:?}: {what}");
    for (a, b) in had.iter().zip(has) {
        let off = (a.0 - b.0).abs().max((a.1 - b.1).abs());
        assert!(off < 0.1, "{had:?} became {has:?}: {what}");
    }
}

const ENCODE: &[&str] = &["-e", "libx265", "-b", "0.05"];
const COPY: &[&str] = &["-b", "100"];

/// MP4 with timed text cut without re-encoding, `lead` seconds of picture and
/// sound hidden before its start.
fn cut(dir: &Path, lead: f64, sound: bool) -> PathBuf {
    let cues = "1\n00:00:06,000 --> 00:00:07,000\nFIRST\n\n\
                2\n00:00:08,000 --> 00:00:09,000\nSECOND\n";
    cut_with(dir, lead, sound, cues)
}

fn cut_with(dir: &Path, lead: f64, sound: bool, cues: &str) -> PathBuf {
    let subs = dir.join("s.srt");
    std::fs::write(&subs, cues).unwrap();
    let whole = dir.join("whole.mp4");
    let subs = subs.to_str().unwrap();
    // Long enough to outlast the text track's length, which ffmpeg 8.1
    // overstates in a cut file.
    let mut args = vec!["-f", "lavfi", "-i", "testsrc=size=320x240:rate=25:d=20"];
    args.extend(["-f", "lavfi", "-i", "sine=d=20", "-i", subs]);
    args.extend(["-map", "0:v", "-map", "2:s", "-c:s", "mov_text"]);
    if sound {
        args.extend(["-map", "1:a", "-c:a", "aac", "-b:a", "128k"]);
    }
    // Large enough that the target is below it, so it is encoded.
    args.extend(["-c:v", "libx264", "-crf", "4", "-g", "125", "-bf", "0"]);
    ffmpeg(&args, &whole);
    let src = dir.join("film.mp4");
    let from = format!("{}", 5.0 + lead);
    let whole = whole.to_str().unwrap().to_string();
    ffmpeg(
        &["-ss", &from, "-i", &whole, "-map", "0", "-c", "copy"],
        &src,
    );
    std::fs::remove_file(whole).unwrap();
    assert!(packets(&src, "v:0").iter().any(|p| !p.3), "nothing hidden");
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
fn a_silent_cut_file_is_converted_with_its_lines_in_place() {
    for (flags, container) in [(ENCODE, "mp4"), (ENCODE, "mkv"), (COPY, "mkv")] {
        let Some((home, dir)) = case() else { return };
        let src = cut(dir.path(), 0.32, false);
        let copied = flags == COPY;
        let had = lines(&src, copied);
        let (new, log) = convert(home.path(), &src, flags, container);
        same_times(&had, &lines(&new, true), &log);
    }
}

#[test]
fn a_cut_file_with_sound_is_converted_with_its_lines_in_place() {
    for cap in ["640", "64"] {
        for container in ["mp4", "mkv"] {
            let Some((home, dir)) = case() else { return };
            let src = cut(dir.path(), 0.32, true);
            let had = lines(&src, cap == "640");
            let flags = [ENCODE, &["--audio-cap", cap]].concat();
            let (new, log) = convert(home.path(), &src, &flags, container);
            same_times(&had, &lines(&new, true), &log);
        }
    }
}

#[test]
fn a_cut_through_a_line_on_screen_leaves_every_line_at_its_time() {
    let cues = "1\n00:00:05,200 --> 00:00:06,500\nONSCREEN\n\n\
                2\n00:00:12,000 --> 00:00:12,800\nSECOND\n";
    let encode = [ENCODE, &["--audio-cap", "64"]].concat();
    for (flags, container) in [(&encode[..], "mp4"), (&encode, "mkv"), (COPY, "mp4")] {
        let Some((home, dir)) = case() else { return };
        let src = cut_with(dir.path(), 1.1, true, cues);
        let had = lines(&src, flags == COPY);
        let (new, log) = convert(home.path(), &src, flags, container);
        same_times(&had, &lines(&new, true), &log);
    }
}

/// MKV whose first line, at 0.2 s, comes before its picture and sound.
fn line_before_the_film(dir: &Path, picture: &str, sound: Option<&str>) -> PathBuf {
    let subs = dir.join("s.srt");
    let cues = "1\n00:00:00,200 --> 00:00:01,400\nEARLY\n\n\
                2\n00:00:03,000 --> 00:00:04,000\nINFILM\n";
    std::fs::write(&subs, cues).unwrap();
    let src = dir.join("film.mkv");
    let mut args = vec!["-itsoffset", picture, "-f", "lavfi"];
    args.extend(["-i", "testsrc=size=320x240:rate=25:d=5"]);
    if let Some(at) = sound {
        args.extend(["-itsoffset", at, "-f", "lavfi", "-i", "sine=d=5"]);
    }
    args.extend(["-i", subs.to_str().unwrap(), "-map", "0:v"]);
    let text = if sound.is_some() { "2:s" } else { "1:s" };
    args.extend(["-map", text, "-c:s", "srt"]);
    if sound.is_some() {
        args.extend(["-map", "1:a", "-c:a", "aac"]);
    }
    args.extend(["-c:v", "libx264", "-crf", "4", "-bf", "0"]);
    ffmpeg(&args, &src);
    src
}

#[test]
fn a_line_before_a_silent_picture_keeps_its_time_in_mp4() {
    let Some((home, dir)) = case() else { return };
    let src = line_before_the_film(dir.path(), "1", None);
    let had = lines(&src, true);
    let (new, log) = convert(home.path(), &src, ENCODE, "mp4");
    same_times(&had, &lines(&new, true), &log);
}

#[test]
fn a_line_before_the_film_keeps_its_time_from_matroska_into_mp4() {
    for flags in [ENCODE, COPY] {
        let Some((home, dir)) = case() else { return };
        let src = line_before_the_film(dir.path(), "1.2", Some("1.6"));
        let had = lines(&src, true);
        let (new, log) = convert(home.path(), &src, flags, "mp4");
        same_times(&had, &lines(&new, true), &log);
    }
}

/// Good files must not be taken for ones whose lines come up early.
#[test]
fn lines_that_overlap_repeat_or_touch_do_not_keep_the_original() {
    let cues = "1\n00:00:00,500 --> 00:00:02,000\nUNDER\n\n\
                2\n00:00:01,000 --> 00:00:01,500\nOVER\n\n\
                3\n00:00:02,000 --> 00:00:02,500\nAGAIN\n\n\
                4\n00:00:02,500 --> 00:00:03,000\nAGAIN\n\n\
                5\n00:00:03,500 --> 00:00:04,000\nAGAIN\n\n\
                6\n00:00:03,700 --> 00:00:04,500\nAGAIN\n";
    for flags in [ENCODE, COPY] {
        let Some((home, dir)) = case() else { return };
        let subs = dir.path().join("s.srt");
        std::fs::write(&subs, cues).unwrap();
        let src = dir.path().join("film.mkv");
        let mut args = vec!["-f", "lavfi", "-i", "testsrc=size=320x240:rate=25:d=5"];
        args.extend(["-i", subs.to_str().unwrap(), "-map", "0:v", "-map", "1:s"]);
        args.extend(["-c:s", "srt", "-c:v", "libx264", "-crf", "4"]);
        ffmpeg(&args, &src);
        convert(home.path(), &src, flags, "mp4");
    }
}
