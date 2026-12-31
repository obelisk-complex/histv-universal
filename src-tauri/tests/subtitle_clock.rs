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

fn run(home: &Path, src: &Path, flags: &[&str], container: &str) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_histv-cli"))
        .args(["--overwrite", "yes", "--fallback", "yes"])
        .args(["--output-mode", "replace"])
        .args(["--container", container])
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

/// Replaces `src` with a file in `container` and returns it with the log.
fn convert(home: &Path, src: &Path, flags: &[&str], container: &str) -> (PathBuf, String) {
    let before = std::fs::read(src).unwrap();
    let log = run(home, src, flags, container);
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
    cut_at(dir, 5.0 + lead, 125, sound, cues)
}

/// The same, cut at `from` seconds of a film with a keyframe every `gop`
/// frames. Empty `cues` leave out the text track.
fn cut_at(dir: &Path, from: f64, gop: u32, sound: bool, cues: &str) -> PathBuf {
    let subs = dir.join("s.srt");
    std::fs::write(&subs, cues).unwrap();
    let whole = dir.join("whole.mp4");
    let subs = subs.to_str().unwrap();
    // Long enough to outlast the text track's length, which ffmpeg 8.1
    // overstates in a cut file.
    // The top half states the frame's number as two shades of grey.
    let numbered = "testsrc=size=320x240:rate=25:d=20,format=yuv420p,geq=cb='cb(X,Y)':cr='cr(X,Y)'\
        :lum='if(gt(Y,H/2),lum(X,Y),if(lt(X,W/2),16+mod(N,25)*8,16+floor(N/25)*8))'";
    let mut args = vec!["-f", "lavfi", "-i", numbered];
    args.extend(["-f", "lavfi", "-i", "sine=d=20"]);
    if !cues.is_empty() {
        args.extend(["-i", subs, "-map", "2:s", "-c:s", "mov_text"]);
    }
    args.extend(["-map", "0:v"]);
    if sound {
        args.extend(["-map", "1:a", "-c:a", "aac", "-b:a", "128k"]);
    }
    // Large enough that the target is below it, so it is encoded.
    let gop = gop.to_string();
    args.extend(["-c:v", "libx264", "-crf", "4", "-g", &gop, "-bf", "0"]);
    ffmpeg(&args, &whole);
    let src = dir.join("film.mp4");
    let from = from.to_string();
    let whole = whole.to_str().unwrap().to_string();
    ffmpeg(
        &["-ss", &from, "-i", &whole, "-map", "0", "-c", "copy"],
        &src,
    );
    std::fs::remove_file(whole).unwrap();
    assert!(packets(&src, "v:0").iter().any(|p| !p.3), "nothing hidden");
    src
}

/// The pictures a player shows: how many, the number of the first, and when it
/// appears after the first sound.
fn shown_pictures(path: &Path) -> (usize, usize, f64) {
    let run = |args: &[&str]| {
        Command::new("ffmpeg")
            .args(["-nostdin", "-v", "info", "-copyts", "-i"])
            .arg(path)
            .args(args)
            .output()
            .unwrap()
    };
    let start = |log: &[u8]| -> f64 {
        let log = String::from_utf8_lossy(log);
        let after = log.split_once("pts_time:").unwrap().1;
        after.split_whitespace().next().unwrap().parse().unwrap()
    };
    let small = "format=yuv420p,crop=iw:ih/2:0:0,scale=4:2:flags=area,showinfo";
    let pictures = |sync: &str| {
        #[rustfmt::skip]
        let out = run(&["-map", "0:v:0", sync, "passthrough", "-vf", small,
            "-f", "rawvideo", "-pix_fmt", "yuv420p", "-"]);
        out
    };
    // ffmpeg 4.4 has no `-fps_mode`, and ffmpeg 9 no `-vsync`.
    let mut video = pictures("-fps_mode");
    if video.stdout.is_empty() {
        video = pictures("-vsync");
    }
    let shade = |v: u8| (f64::from(v) - 16.0) / 8.0;
    let first = shade(video.stdout[0]).round() + 25.0 * shade(video.stdout[3]).round();
    let sounds = run(&["-map", "0:a:0?", "-af", "ashowinfo", "-f", "null", "-"]);
    let sound = String::from_utf8_lossy(&sounds.stderr);
    let sound = if sound.contains("pts_time:") {
        start(&sounds.stderr)
    } else {
        0.0
    };
    // Twelve bytes a 4x2 picture.
    let count = video.stdout.len() / 12;
    (count, first as usize, start(&video.stderr) - sound)
}

/// Stream copy and encode to MP4 of a cut file show what the source shows.
#[test]
fn a_cut_file_stays_cut_in_mp4() {
    for (lead, sound) in [(0.32, true), (0.92, true), (0.32, false)] {
        for flags in [ENCODE, COPY] {
            let Some((home, dir)) = case() else { return };
            let src = cut(dir.path(), lead, sound);
            let had = shown_pictures(&src);
            let lines_had = lines(&src, false);
            let flags = [flags, &["--audio-cap", "640"]].concat();
            let (new, log) = convert(home.path(), &src, &flags, "mp4");
            let has = shown_pictures(&new);
            assert_eq!((had.0, had.1), (has.0, has.1), "{lead} {sound}: {log}");
            assert!((had.2 - has.2).abs() < 0.05, "{had:?} {has:?}: {log}");
            // ffmpeg 8.1 ends the last line with the film, so starts only.
            let starts = |l: Vec<(f64, f64)>| l.iter().map(|l| (l.0, l.0)).collect::<Vec<_>>();
            same_times(&starts(lines_had), &starts(lines(&new, false)), &log);
        }
    }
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
fn a_cut_through_a_line_on_screen_keeps_the_original_or_every_line_in_place() {
    let cues = "1\n00:00:05,200 --> 00:00:06,500\nONSCREEN\n\n\
                2\n00:00:12,000 --> 00:00:12,800\nSECOND\n";
    let encode = [ENCODE, &["--audio-cap", "64"]].concat();
    let Some((home, dir)) = case() else { return };
    let src = cut_with(dir.path(), 1.1, true, cues);
    let had = lines(&src, false);
    let (new, log) = convert(home.path(), &src, &encode, "mkv");
    same_times(&had, &lines(&new, true), &log);
    // MP4 has no way to keep both the lines and the cut.
    for flags in [&encode[..], COPY] {
        let Some((home, dir)) = case() else { return };
        let src = cut_with(dir.path(), 1.1, true, cues);
        let before = std::fs::read(&src).unwrap();
        let log = run(home.path(), &src, flags, "mp4");
        assert!(std::fs::read(&src).unwrap() == before, "{log}");
        // ffmpeg 8.1.4 writes the first line of this cut 6.5 s early on some
        // runs and at zero on others, and each is refused for what it is.
        let why = [
            "Original kept, the output shows the subtitle line \"ONSCREEN\" at the wrong time",
            "Original kept, the output drops or cuts short the subtitle line at -1.3s-3.9s",
        ];
        assert!(why.iter().any(|why| log.contains(why)), "{log}");
    }
}

/// However long the hidden part is, the picture it opens with is found.
#[test]
fn a_long_hidden_lead_in_is_converted_and_stays_cut() {
    let cues = "1\n00:00:13,000 --> 00:00:14,000\nFIRST\n\n\
                2\n00:00:16,000 --> 00:00:17,000\nSECOND\n";
    let encode = [ENCODE, &["--audio-cap", "640"]].concat();
    // 1.9, 2.1 and 6 seconds hidden.
    for (from, gop) in [(6.92, 125), (7.12, 125), (6.0, 200)] {
        for (flags, container) in [(&encode[..], "mp4"), (COPY, "mp4"), (&encode, "mkv")] {
            for cues in [cues, ""] {
                let Some((home, dir)) = case() else { return };
                let src = cut_at(dir.path(), from, gop, true, cues);
                let had = shown_pictures(&src);
                let (new, log) = convert(home.path(), &src, flags, container);
                let has = shown_pictures(&new);
                assert_eq!((had.0, had.1), (has.0, has.1), "{from} {cues}: {log}");
                // Matroska has no way to hide the start of the sound.
                if container == "mp4" {
                    assert!((had.2 - has.2).abs() < 0.05, "{had:?} {has:?}: {log}");
                }
            }
        }
    }
}

/// A copy into Matroska shows the hidden part, so the user is asked.
#[test]
fn a_copy_that_would_bring_back_a_long_hidden_part_can_keep_the_original() {
    for from in [7.12, 9.0] {
        let Some((home, dir)) = case() else { return };
        let src = cut_at(dir.path(), from, 125, true, "");
        let before = std::fs::read(&src).unwrap();
        let keep = [COPY, &["--unclean-copies", "keep"]].concat();
        let log = run(home.path(), &src, &keep, "mkv");
        assert!(std::fs::read(&src).unwrap() == before, "{log}");
        assert!(log.contains("Original kept,"), "{log}");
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
