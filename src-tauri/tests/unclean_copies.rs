//! Stream copies known to come out wrong: what is detected, and what each
//! choice does with the original. Run against the real CLI and ffmpeg.
#![cfg(all(unix, feature = "cli"))]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

use histv_lib::copy_faults::{among, of, to_ask, to_start, CopyFault};
use histv_lib::encoder::BatchRequest;
use histv_lib::events::EventSink;
use histv_lib::queue::{add_paths_to_queue, QueueItem};

struct Quiet;

impl EventSink for Quiet {
    fn log(&self, _: &str) {}
    fn file_progress(&self, _: f64, _: f64, _: f64, _: Option<(u8, u8)>) {}
    fn batch_progress(&self, _: u32, _: usize) {}
    fn batch_status(&self, _: &str) {}
    fn queue_item_updated(&self, _: usize, _: &str) {}
    fn queue_item_probed(&self, _: usize, _: &QueueItem) {}
    fn batch_started(&self) {}
    fn batch_finished(&self, _: u32, _: u32, _: u32, _: &str) {}
    fn ffmpeg_stderr(&self, _: &str) {}
    fn batch_command(&self, _: &str) {}
    fn ffmpeg_download_progress(&self, _: &str) {}
    fn toast(&self, _: &str) {}
    fn post_batch(&self, _: &str, _: u32) {}
}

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

fn case() -> Option<(tempfile::TempDir, tempfile::TempDir)> {
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return None;
    }
    Some((tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()))
}

/// The top half states the frame's number as two shades of grey.
fn numbered(secs: u32) -> String {
    format!(
        "testsrc=size=320x240:rate=25:d={secs},format=yuv420p,geq=cb='cb(X,Y)':cr='cr(X,Y)'\
         :lum='if(gt(Y,H/2),lum(X,Y),if(lt(X,W/2),16+mod(N,25)*8,16+floor(N/25)*8))'"
    )
}

/// Four seconds of numbered pictures with AC-3 sound.
fn film(dir: &Path, name: &str, video: &[&str]) -> PathBuf {
    let out = dir.join(name);
    let pictures = numbered(4);
    let mut args = vec!["-f", "lavfi", "-i", &pictures, "-f", "lavfi", "-i"];
    args.extend(["sine=d=4", "-c:a", "ac3", "-b:a", "96k"]);
    args.extend(video);
    ffmpeg(&args, &out);
    out
}

/// H.264 with B-frames in AVI, VOB or MPG.
fn reordered(dir: &Path, ext: &str) -> PathBuf {
    let muxer: &[&str] = match ext {
        "vob" => &["-f", "vob"],
        "mpg" => &["-f", "mpeg"],
        _ => &[],
    };
    let video = [&["-c:v", "libx264", "-bf", "2"][..], muxer].concat();
    film(dir, &format!("film.{ext}"), &video)
}

/// An MPEG-4 AVI marked as holding packed B-frames.
fn marked(dir: &Path) -> PathBuf {
    let path = film(dir, "packed.avi", &["-c:v", "mpeg4", "-bf", "1"]);
    let mut file = std::fs::read(&path).unwrap();
    let at = (4..file.len() - 13)
        .find(|&i| file[i..].starts_with(b"Lavc") && file[i - 4..i] == [0, 0, 1, 0xB2])
        .expect("no encoder mark in the pictures");
    let length = file[at..]
        .iter()
        .take_while(|&&b| b.is_ascii_alphanumeric() || b == b'.')
        .count();
    file[at..at + length].fill(0);
    file[at..at + 13].copy_from_slice(b"DivX503b1393p");
    std::fs::write(&path, &file).unwrap();
    path
}

/// An MP4 cut `hidden` frames after a keyframe, as trimming tools cut: its
/// edit list hides that much picture and sound.
fn trimmed(dir: &Path, hidden: u32) -> PathBuf {
    let whole = dir.join("whole.mp4");
    let pictures = numbered(14);
    #[rustfmt::skip]
    ffmpeg(&["-f", "lavfi", "-i", &pictures, "-f", "lavfi", "-i", "sine=d=14",
        "-c:v", "libx264", "-g", "125", "-sc_threshold", "0", "-bf", "0",
        "-c:a", "aac", "-b:a", "128k"], &whole);
    let from = format!("{}", 5.0 + f64::from(hidden) * 0.04);
    let cut = dir.join("cut.mp4");
    let whole_name = whole.to_str().unwrap();
    ffmpeg(
        &["-ss", &from, "-i", whole_name, "-map", "0", "-c", "copy"],
        &cut,
    );
    std::fs::remove_file(whole).unwrap();
    cut
}

/// An MP4 whose edit list hides `secs` of sound and no picture.
fn sound_trimmed(dir: &Path, secs: f64) -> PathBuf {
    let whole = film(dir, "whole.mp4", &["-c:v", "libx264", "-c:a", "aac"]);
    let out = dir.join("sound.mp4");
    let (name, offset) = (whole.to_str().unwrap(), format!("-{secs}"));
    #[rustfmt::skip]
    ffmpeg(&["-i", name, "-itsoffset", &offset, "-i", name,
        "-map", "0:v", "-map", "1:a", "-c", "copy"], &out);
    out
}

/// `whole` with the video's and the sound's edit lists replaced by `edits`,
/// each the second of the track it starts at and how long it plays.
fn with_edits(whole: &Path, edits: &[(f64, f64)], out: &Path) {
    fn find(data: &[u8], from: usize, to: usize, kind: &[u8]) -> Vec<(usize, usize)> {
        let mut found = Vec::new();
        let mut at = from;
        while at + 8 <= to {
            let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
            if &data[at + 4..at + 8] == kind {
                found.push((at, size));
            }
            at += size;
        }
        found
    }
    let number = |data: &[u8], at: usize| u32::from_be_bytes(data[at..at + 4].try_into().unwrap());
    let grow = |data: &mut Vec<u8>, at: usize, by: i64| {
        let size = i64::from(number(data, at)) + by;
        data[at..at + 4].copy_from_slice(&(size as u32).to_be_bytes());
    };
    let mut data = std::fs::read(whole).unwrap();
    let (moov, size) = find(&data, 0, data.len(), b"moov")[0];
    // The sample tables must not move.
    assert_eq!(moov + size, data.len(), "moov is not last");
    let mvhd = find(&data, moov + 8, moov + size, b"mvhd")[0].0;
    let movie = f64::from(number(&data, mvhd + 20));
    // Back to front, so that earlier offsets stay good.
    for (trak, size) in find(&data, moov + 8, moov + size, b"trak")
        .into_iter()
        .rev()
    {
        let tkhd = find(&data, trak + 8, trak + size, b"tkhd")[0];
        let mdia = find(&data, trak + 8, trak + size, b"mdia")[0];
        let mdhd = find(&data, mdia.0 + 8, mdia.0 + mdia.1, b"mdhd")[0].0;
        let media = f64::from(number(&data, mdhd + 20));
        let old = find(&data, trak + 8, trak + size, b"edts");
        // Where the track's own first edit starts: the encoder's delay.
        let delay = old
            .first()
            .map_or(0.0, |e| f64::from(number(&data, e.0 + 8 + 16 + 4)));
        let entries: Vec<u8> = edits
            .iter()
            .flat_map(|&(from, secs)| {
                [
                    (secs * movie) as u32,
                    (from * media + delay) as u32,
                    0x0001_0000,
                ]
            })
            .flat_map(u32::to_be_bytes)
            .collect();
        let mut edts = (entries.len() as u32 + 24).to_be_bytes().to_vec();
        edts.extend(b"edts");
        edts.extend((entries.len() as u32 + 16).to_be_bytes());
        edts.extend(b"elst");
        edts.extend([0u32, edits.len() as u32].map(u32::to_be_bytes).concat());
        edts.extend(entries);
        let (at, length) = old.first().copied().unwrap_or((tkhd.0 + tkhd.1, 0));
        let by = edts.len() as i64 - length as i64;
        data.splice(at..at + length, edts);
        grow(&mut data, trak, by);
        grow(&mut data, moov, by);
    }
    std::fs::write(out, data).unwrap();
}

/// Twelve seconds, a keyframe every five, edited as `edits` says.
fn edited(dir: &Path, name: &str, edits: &[(f64, f64)]) -> PathBuf {
    let whole = dir.join("uncut.mp4");
    let pictures = numbered(12);
    #[rustfmt::skip]
    ffmpeg(&["-f", "lavfi", "-i", &pictures, "-f", "lavfi", "-i", "sine=d=12",
        "-c:v", "libx264", "-g", "125", "-sc_threshold", "0", "-bf", "2",
        "-c:a", "aac", "-b:a", "128k"], &whole);
    let out = dir.join(name);
    with_edits(&whole, edits, &out);
    std::fs::remove_file(whole).unwrap();
    out
}

/// The seconds that return and the pictures that play over others.
fn returns(path: &Path, ext: &str) -> Option<(f64, u32)> {
    match fault_of(path, ext)? {
        CopyFault::HiddenFootage {
            secs, overlapping, ..
        } => Some((secs, overlapping)),
        other => panic!("{other:?}"),
    }
}

#[test]
fn footage_hidden_anywhere_is_found_with_what_plays_over_it() {
    let Some((_home, dir)) = case() else { return };
    let dir = dir.path();
    // 3 s cut from the middle, two seconds after a keyframe.
    let middle = edited(dir, "middle.mp4", &[(0.0, 4.0), (7.0, 5.0)]);
    // The last 4 s cut.
    let end = edited(dir, "end.mp4", &[(0.0, 8.0)]);
    // Two seconds cut from each end.
    let ends = edited(dir, "ends.mp4", &[(2.0, 8.0)]);
    // A part shown twice.
    let twice = edited(dir, "twice.mp4", &[(0.0, 8.0), (6.0, 6.0)]);
    for ext in ["mkv", "mp4"] {
        let (secs, over) = returns(&middle, ext).expect("the middle cut");
        assert!(
            (7.9..8.2).contains(&secs) && over >= 45,
            "{ext} {secs} {over}"
        );
        let (secs, over) = returns(&end, ext).expect("the hidden end");
        assert!(
            (3.8..4.1).contains(&secs) && over == 0,
            "{ext} {secs} {over}"
        );
        let (_, over) = returns(&twice, ext).expect("the part shown twice");
        assert!(over >= 20, "{ext} {over}");
    }
    // Into MP4 the start stays hidden.
    let (all, _) = returns(&ends, "mkv").expect("both ends");
    let (end, _) = returns(&ends, "mp4").expect("the end");
    assert!(
        (3.8..4.1).contains(&all) && (1.8..2.1).contains(&end),
        "{all} {end}"
    );
}

fn fault_of(path: &Path, ext: &str) -> Option<CopyFault> {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(of(path, ext)).unwrap()
}

#[test]
fn h264_and_packed_b_frames_from_avi_and_program_streams_are_out_of_order_in_mp4() {
    let Some((_home, dir)) = case() else { return };
    let mut files: Vec<_> = ["avi", "vob", "mpg"]
        .iter()
        .map(|ext| reordered(dir.path(), ext))
        .collect();
    files.push(marked(dir.path()));
    for file in files {
        let fault = fault_of(&file, "mp4");
        assert!(matches!(fault, Some(CopyFault::OutOfOrder)), "{file:?}");
        // ffmpeg fails a copy of these into Matroska, or times it rightly.
        assert_eq!(fault_of(&file, "mkv"), None, "{file:?}");
    }
}

#[test]
fn a_trimmed_mp4_or_mov_shows_its_hidden_start_in_matroska() {
    let Some((_home, dir)) = case() else { return };
    // One frame, one second, and more than the check's first two seconds.
    for hidden in [1, 25, 75] {
        let cut = trimmed(dir.path(), hidden);
        let mov = cut.with_extension("mov");
        ffmpeg(&["-i", cut.to_str().unwrap(), "-c", "copy"], &mov);
        for file in [cut, mov] {
            let Some(CopyFault::HiddenFootage { secs, sound, .. }) = fault_of(&file, "mkv") else {
                panic!("{hidden} frames of {file:?} not found");
            };
            // ffmpeg keeps about a second of sound ahead of a cut.
            let picture = f64::from(hidden) * 0.04;
            assert!(secs > picture - 0.001 && secs < picture + 0.1, "{secs}");
            assert_eq!(sound, [0]);
            assert_eq!(fault_of(&file, "mp4"), None);
        }
    }
    let file = sound_trimmed(dir.path(), 0.5);
    let Some(CopyFault::HiddenFootage { secs, .. }) = fault_of(&file, "mkv") else {
        panic!("hidden sound not found");
    };
    assert!((secs - 0.52).abs() < 0.05, "{secs}");
}

/// Encoder delay, B-frame offsets and short sound trims are not faults.
#[test]
fn ordinary_files_are_not_faults() {
    let Some((_home, dir)) = case() else { return };
    let dir = dir.path();
    let x264 = |bf| ["-c:v", "libx264", "-bf", bf];
    for (name, video, sound) in [
        ("a.mp4", x264("2"), "aac"),
        ("b.mp4", x264("16"), "aac"),
        ("c.mp4", x264("0"), "aac"),
        ("d.mp4", x264("2"), "libmp3lame"),
        ("e.mp4", x264("2"), "ac3"),
        ("f.mov", x264("2"), "aac"),
    ] {
        let video = [&video[..], &["-c:a", sound]].concat();
        let file = film(dir, name, &video);
        assert_eq!(fault_of(&file, "mkv"), None, "{name} {sound}");
    }
    for (name, video) in [
        ("g.avi", x264("0")),
        ("h.avi", ["-c:v", "mpeg4", "-bf", "2"]),
        ("i.ts", x264("2")),
        ("j.mkv", x264("2")),
    ] {
        let file = film(dir, name, &video);
        assert_eq!(fault_of(&file, "mp4"), None, "{name}");
    }
    let file = film(
        dir,
        "k.vob",
        &["-c:v", "mpeg2video", "-bf", "2", "-f", "vob"],
    );
    assert_eq!(fault_of(&file, "mp4"), None);
    // Cameras, phones and editors write these: a delayed start, fragments,
    // and offsets in place of the edit list.
    for (name, args) in [
        ("l.mp4", &["-itsoffset", "1"][..]),
        ("m.mp4", &["-movflags", "frag_keyframe+empty_moov"][..]),
        ("n.mp4", &["-movflags", "negative_cts_offsets"][..]),
        ("o.mp4", &["-video_track_timescale", "90000"][..]),
    ] {
        let out = dir.join(name);
        let pictures = numbered(4);
        let (before, after) = args.split_at(if args[0] == "-itsoffset" { 2 } else { 0 });
        let mut all = before.to_vec();
        all.extend([
            "-f", "lavfi", "-i", &pictures, "-f", "lavfi", "-i", "sine=d=4",
        ]);
        all.extend(["-c:v", "libx264", "-c:a", "aac"]);
        all.extend(after);
        ffmpeg(&all, &out);
        assert_eq!(fault_of(&out, "mkv"), None, "{name}");
        assert_eq!(fault_of(&out, "mp4"), None, "{name}");
    }
    // 0.1 s of sound is within what an encoder may hide of its own.
    assert_eq!(fault_of(&sound_trimmed(dir, 0.1), "mkv"), None);
}

/// The numbers of the pictures a player shows, their times, and the seconds of
/// sound.
fn shown(path: &Path) -> (Vec<u32>, Vec<f64>, f64) {
    let run = |args: &[&str]| {
        Command::new("ffmpeg")
            .args(["-nostdin", "-v", "info", "-copyts", "-i"])
            .arg(path)
            .args(args)
            .output()
            .unwrap()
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
    let shade = |v: u8| ((f64::from(v) - 16.0) / 8.0).round() as u32;
    // Twelve bytes a 4x2 picture.
    let numbers = video.stdout.chunks_exact(12);
    let numbers = numbers.map(|p| shade(p[0]) + 25 * shade(p[3])).collect();
    let times = String::from_utf8_lossy(&video.stderr)
        .split("pts_time:")
        .skip(1)
        .filter_map(|after| after.split_whitespace().next()?.parse().ok())
        .collect();
    #[rustfmt::skip]
    let sound = run(&["-map", "0:a:0", "-f", "s16le", "-ac", "1", "-ar", "48000", "-"]);
    (numbers, times, sound.stdout.len() as f64 / 96_000.0)
}

/// The same pictures, in order, at times that only go forward, and as much
/// sound. A program stream leaves pictures untimed, and any encode of one may
/// drop a few.
fn assert_shows_the_same(source: &(Vec<u32>, Vec<f64>, f64), new: &Path, log: &str) {
    let (numbers, times, sound) = shown(new);
    assert!(
        numbers.windows(2).all(|w| w[0] <= w[1]),
        "{numbers:?} {log}"
    );
    assert!(times.windows(2).all(|w| w[0] < w[1]), "{times:?} {log}");
    let distinct = |mut n: Vec<u32>| {
        n.dedup();
        n
    };
    let (kept, had) = (distinct(numbers), distinct(source.0.clone()));
    assert!(kept.iter().all(|n| had.contains(n)), "{kept:?} {log}");
    assert!(kept.len() * 100 >= had.len() * 95, "{kept:?} {log}");
    assert_eq!(kept.first(), had.first(), "{log}");
    assert!(
        (sound - source.2).abs() < 0.1,
        "{sound} {}: {log}",
        source.2
    );
}

/// Runs the CLI in Replace mode, unless `args` chooses another.
fn convert(home: &Path, src: &Path, container: &str, args: &[&str]) -> String {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_histv-cli"));
    cmd.args(["--overwrite", "yes", "--fallback", "yes"])
        .args(["--save-log", "false", "--audio-cap", "640"])
        .args(["--container", container]);
    if !args.contains(&"--output-mode") {
        cmd.args(["--output-mode", "replace"]);
    }
    if !args.contains(&"-b") {
        cmd.args(["-b", "100"]);
    }
    let out = cmd
        .args(args)
        .arg(src)
        .env("HOME", home)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .current_dir(home)
        .output()
        .unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A faulted file of each kind, and the container that brings out the fault.
fn faulted(dir: &Path) -> [(PathBuf, &'static str, &'static str); 2] {
    [
        (
            reordered(dir, "avi"),
            "mp4",
            "Frames play out of order in a copy",
        ),
        // More than the two seconds that used to keep the original.
        (
            trimmed(dir, 75),
            "mkv",
            "3.0 s of trimmed footage plays in a copy",
        ),
    ]
}

#[test]
fn keeping_the_original_converts_as_planned_and_leaves_it() {
    for which in 0..2 {
        for mode in [&[][..], &["--output-mode", "folder", "--delete-source"]] {
            let Some((home, dir)) = case() else { return };
            let (src, container, fault) = faulted(dir.path()).into_iter().nth(which).unwrap();
            let before = std::fs::read(&src).unwrap();
            let out = dir.path().join("new");
            let folder = ["--output", out.to_str().unwrap()];
            let args = [mode, &folder, &["--unclean-copies", "keep"]].concat();
            let log = convert(home.path(), &src, container, &args);
            assert!(std::fs::read(&src).unwrap() == before, "{log}");
            let new = src.with_extension(container);
            let new = match mode.is_empty() {
                true => new,
                false => out.join(new.file_name().unwrap()),
            };
            assert!(new.exists(), "{log}");
            assert!(log.contains("-c:v copy"), "{log}");
            let line = format!(": {fault} (Keep originals)");
            assert!(log.contains(&line), "{log}");
            let kept = fault.replace("in a copy", "in the copy").to_lowercase();
            assert!(log.contains(&format!("Original kept, {kept}")), "{log}");
        }
    }
}

#[test]
fn copy_and_remove_does_what_the_settings_say() {
    for which in 0..2 {
        // Chosen, and not chosen with no terminal to ask at.
        for (flags, choice) in [
            (
                &["--unclean-copies", "copy"][..],
                "Copy and remove originals",
            ),
            (&[], "Copy and remove originals"),
        ] {
            let Some((home, dir)) = case() else { return };
            let (src, container, fault) = faulted(dir.path()).into_iter().nth(which).unwrap();
            let log = convert(home.path(), &src, container, flags);
            let new = src.with_extension(container);
            assert!(!src.exists() && new.exists(), "{log}");
            assert!(log.contains("-c:v copy"), "{log}");
            let line = format!(": {fault} ({choice})");
            assert!(log.contains(&line), "{log}");
        }
        let Some((home, dir)) = case() else { return };
        let (src, container, _) = faulted(dir.path()).into_iter().nth(which).unwrap();
        let out = dir.path().join("new");
        let folder = ["--output-mode", "folder", "--delete-source"];
        let args = [&folder[..], &["--output", out.to_str().unwrap()]].concat();
        let log = convert(home.path(), &src, container, &args);
        assert!(!src.exists(), "{log}");
    }
}

/// Fill a stretch of the middle of the file with rubbish.
fn spoil(path: &Path) {
    let mut file = std::fs::read(path).unwrap();
    let from = file.len() / 3;
    for (n, byte) in file[from..from + 6000].iter_mut().enumerate() {
        *byte = (n * 37 % 251) as u8;
    }
    std::fs::write(path, file).unwrap();
}

#[test]
fn copy_and_remove_still_keeps_an_original_with_another_fault() {
    for which in 0..2 {
        let Some((home, dir)) = case() else { return };
        let (src, container, _) = faulted(dir.path()).into_iter().nth(which).unwrap();
        spoil(&src);
        let before = std::fs::read(&src).unwrap();
        let log = convert(home.path(), &src, container, &["--unclean-copies", "copy"]);
        assert!(std::fs::read(&src).unwrap() == before, "{log}");
        assert!(log.contains("Original kept,"), "{log}");
    }
}

#[test]
fn transcoding_replaces_the_original_with_frames_in_order_and_the_cut_kept() {
    let Some((home, dir)) = case() else { return };
    let dir = dir.path();
    let mut files: Vec<_> = ["avi", "vob", "mpg"]
        .iter()
        .map(|ext| (reordered(dir, ext), "mp4"))
        .collect();
    files.push((marked(dir), "mp4"));
    files.push((trimmed(dir, 75), "mkv"));
    for (n, (src, container)) in files.into_iter().enumerate() {
        let source = shown(&src);
        let log = convert(
            home.path(),
            &src,
            container,
            &["--unclean-copies", "transcode"],
        );
        let new = src.with_extension(container);
        assert!(!src.exists() && new.exists(), "{n}: {log}");
        assert!(!log.contains("-c:v copy"), "{log}");
        assert!(log.contains("(Fix by transcoding)"), "{log}");
        assert_shows_the_same(&source, &new, &log);
    }
}

/// Over a long program stream of H.264 many pictures have no time, and ffmpeg
/// gives two the same one, so an encode can drop pictures.
#[test]
fn a_transcode_that_drops_pictures_keeps_the_original() {
    let Some((home, dir)) = case() else { return };
    let long = dir.path().join("long.mpg");
    let pictures = numbered(20);
    #[rustfmt::skip]
    ffmpeg(&["-f", "lavfi", "-i", &pictures, "-f", "lavfi", "-i", "sine=d=20",
        "-c:a", "ac3", "-c:v", "libx264", "-bf", "2", "-g", "25", "-f", "mpeg"], &long);
    let had = shown(&long).0.len();
    let log = convert(
        home.path(),
        &long,
        "mp4",
        &["--unclean-copies", "transcode"],
    );
    if long.exists() {
        assert!(log.contains("Original kept, video has "), "{log}");
    } else {
        let has = shown(&long.with_extension("mp4")).0.len();
        assert!(has >= had, "{has} of {had} {log}");
    }
}

/// An encode larger than its source is normally replaced by a copy, which
/// would bring the fault back.
#[test]
fn a_transcode_larger_than_its_source_is_kept_at_the_users_quality() {
    for (rc, flags, quality) in [
        ("qp", ["--qp-i", "4", "--qp-p", "4"], "-qp 4"),
        ("crf", ["--crf", "4", "--qp-p", "30"], "-crf 4"),
    ] {
        for which in 0..2 {
            let Some((home, dir)) = case() else { return };
            let (src, container, _) = faulted(dir.path()).into_iter().nth(which).unwrap();
            let source = shown(&src);
            let had = std::fs::metadata(&src).unwrap().len();
            let choice = ["--unclean-copies", "transcode", "--rc", rc, "--precision"];
            // Precision mode takes the software encoder, which has CRF.
            let choice = &choice[..if rc == "crf" { 5 } else { 4 }];
            let args = [&flags[..], choice].concat();
            let log = convert(home.path(), &src, container, &args);
            let new = src.with_extension(container);
            assert!(!src.exists(), "{log}");
            assert!(std::fs::metadata(&new).unwrap().len() > had, "{log}");
            assert!(!log.contains("remuxing"), "{log}");
            assert!(log.contains(quality), "{log}");
            assert_shows_the_same(&source, &new, &log);
        }
    }
}

/// Delete source never removes a file copied from a share to be encoded.
#[test]
fn a_staged_file_that_delete_source_keeps_is_not_asked_about() {
    let Some((home, dir)) = case() else { return };
    let src = reordered(dir.path(), "avi");
    let local = home.path().join("staging");
    let args = [
        "--output-mode",
        "folder",
        "--delete-source",
        "--remote",
        "always",
        "--local-tmp",
        local.to_str().unwrap(),
    ];
    let log = convert(home.path(), &src, "mp4", &args);
    assert!(src.exists() && log.contains("Done: 1, Failed: 0"), "{log}");
    assert!(!log.contains("Does not copy cleanly"), "{log}");

    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut queue = Vec::new();
    add_paths_to_queue(&mut queue, &[src.to_string_lossy().into_owned()]);
    queue[0].probe = rt
        .block_on(histv_lib::probe::probe_file(&queue[0].full_path, &Quiet))
        .unwrap();
    let asked = |mode: &str, staged: bool| {
        let request = serde_json::json!({
            "outputFolder": dir.path(), "outputMode": mode, "compatibilityMode": true,
            "targetBitrate": 100.0, "deleteSource": mode == "folder",
        });
        let settings: BatchRequest = serde_json::from_value(request).unwrap();
        let settings = settings.into_batch_settings();
        rt.block_on(to_ask(&queue, &settings, |_| staged)).len()
    };
    assert_eq!(asked("folder", false), 1);
    assert_eq!(asked("folder", true), 0);
    assert_eq!(asked("replace", true), 1);
}

/// Added during a batch, a file with a fault waits to be asked about.
#[test]
fn a_file_nobody_was_asked_about_waits_and_the_others_start() {
    let Some((_home, dir)) = case() else { return };
    let faulty = reordered(dir.path(), "avi");
    let clean = film(dir.path(), "clean.mp4", &["-c:v", "libx264", "-bf", "0"]);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut queue = Vec::new();
    for src in [&faulty, &clean] {
        add_paths_to_queue(&mut queue, &[src.to_string_lossy().into_owned()]);
    }
    for item in &mut queue {
        item.probe = rt
            .block_on(histv_lib::probe::probe_file(&item.full_path, &Quiet))
            .unwrap();
    }
    let starts = |mode: &str, choice: &str| {
        let request = serde_json::json!({
            "outputFolder": dir.path(), "outputMode": mode, "compatibilityMode": true,
            "targetBitrate": 100.0, "uncleanCopies": choice,
        });
        let settings: BatchRequest = serde_json::from_value(request).unwrap();
        let settings = settings.into_batch_settings();
        rt.block_on(to_start(&queue, &settings, |_| false))
    };
    assert_eq!(starts("replace", "ask"), [1]);
    for choice in ["keep", "copy", "transcode", "unchecked"] {
        assert_eq!(starts("replace", choice), [0, 1], "{choice}");
    }
    // Nothing is removed, so there is nothing to ask.
    assert_eq!(starts("folder", "ask"), [0, 1]);

    // Nor does a file the window did not look at start.
    let looked = [queue[1].full_path.clone()];
    assert_eq!(among(vec![0, 1], &queue, &looked), [1]);
    assert_eq!(among(vec![0, 1], &queue, &[]), [0, 1]);
}

/// "ask" reaches the encoder from the window for a file nobody was asked about,
/// and "unchecked" when it could not look. Neither is the user's choice.
#[test]
fn a_file_nobody_was_asked_about_is_not_logged_as_the_users_choice() {
    for sent in ["ask", "unchecked"] {
        let request = serde_json::json!({ "outputMode": "replace", "uncleanCopies": sent });
        let settings: BatchRequest = serde_json::from_value(request).unwrap();
        let choice = settings.into_batch_settings().choice;
        assert_eq!(choice.button(), None, "{sent}");
    }
}

/// Staged files are asked about and treated as local ones are.
#[test]
fn a_staged_file_gets_the_same_choice() {
    for choice in ["keep", "copy", "transcode"] {
        let Some((home, dir)) = case() else { return };
        let src = reordered(dir.path(), "avi");
        let source = shown(&src);
        let local = home.path().join("staging");
        let args = [
            "--remote",
            "always",
            "--local-tmp",
            local.to_str().unwrap(),
            "--unclean-copies",
            choice,
        ];
        let log = convert(home.path(), &src, "mp4", &args);
        let new = src.with_extension("mp4");
        assert!(
            new.exists() && log.contains("out of order in a copy ("),
            "{log}"
        );
        assert_eq!(src.exists(), choice == "keep", "{log}");
        assert_eq!(
            log.contains("Original kept, frames play out of order in the copy"),
            choice == "keep",
            "{log}"
        );
        if choice == "transcode" {
            assert_shows_the_same(&source, &new, &log);
        }
    }
}

/// An AVI that is named as the output would be.
#[test]
fn a_kept_original_with_the_outputs_name_is_not_written_over() {
    let Some((home, dir)) = case() else { return };
    let avi = reordered(dir.path(), "avi");
    let src = avi.with_extension("mp4");
    std::fs::rename(&avi, &src).unwrap();
    let before = std::fs::read(&src).unwrap();
    let log = convert(home.path(), &src, "mp4", &["--unclean-copies", "keep"]);
    assert!(std::fs::read(&src).unwrap() == before, "{log}");
    let others = std::fs::read_dir(dir.path()).unwrap().count();
    assert_eq!(others, 2, "{log}");
    assert!(
        log.contains("Original kept, frames play out of order in the copy"),
        "{log}"
    );
}

/// An ffprobe that cannot read packets: only a file that could have a fault is
/// looked at that far.
#[test]
fn a_file_that_cannot_be_looked_at_keeps_its_original() {
    use std::os::unix::fs::PermissionsExt;
    let Some((home, dir)) = case() else { return };
    let src = trimmed(dir.path(), 25);
    let before = std::fs::read(&src).unwrap();
    let path = std::env::var_os("PATH").unwrap();
    let real = |name| {
        let mut found = std::env::split_paths(&path).map(|d| d.join(name));
        found.find(|p| p.is_file()).unwrap()
    };
    let bin = tempfile::tempdir_in(env!("CARGO_TARGET_TMPDIR")).unwrap();
    let cli = bin.path().join("histv-cli");
    std::fs::hard_link(env!("CARGO_BIN_EXE_histv-cli"), &cli).unwrap();
    std::os::unix::fs::symlink(real("ffmpeg"), bin.path().join("ffmpeg")).unwrap();
    let stub = bin.path().join("ffprobe");
    let body = format!(
        "#!/bin/sh\ncase \"$*\" in *packet=stream_index,pts_time,duration_time,flags*) exit 1 ;; esac\n\
         exec \"{}\" \"$@\"\n",
        real("ffprobe").display()
    );
    std::fs::write(&stub, body).unwrap();
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    let out = Command::new(cli)
        .args([
            "--output-mode",
            "replace",
            "--container",
            "mkv",
            "-b",
            "100",
        ])
        .args(["--save-log", "false", "--unclean-copies", "copy"])
        .arg(&src)
        .env("HOME", home.path())
        .current_dir(home.path())
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(std::fs::read(&src).unwrap() == before, "{log}");
    assert!(
        log.contains("Copy faults not checked (ffprobe failed"),
        "{log}"
    );
    assert!(log.contains("Done: 0, Failed: 1"), "{log}");
}

fn old_ffmpeg() -> bool {
    let out = Command::new("ffmpeg").arg("-version").output().unwrap();
    String::from_utf8_lossy(&out.stdout).starts_with("ffmpeg version 4.")
}

/// Accepting the fault, or asking for a transcode, has to work as well where
/// the hidden footage is not at the start.
#[test]
fn a_cut_from_the_middle_or_end_can_be_copied_or_transcoded() {
    for (name, edits) in [
        ("middle", &[(0.0, 4.0), (7.0, 5.0)][..]),
        ("end", &[(0.0, 8.0)][..]),
    ] {
        for container in ["mkv", "mp4"] {
            for choice in ["copy", "transcode", "keep"] {
                let Some((home, dir)) = case() else { return };
                let src = edited(dir.path(), "cut.mp4", edits);
                let before = std::fs::read(&src).unwrap();
                let source = shown(&src);
                let log = convert(home.path(), &src, container, &["--unclean-copies", choice]);
                let case = format!("{name} {container} {choice}\n{log}");
                assert!(log.contains("of trimmed footage"), "{case}");
                if choice == "keep" {
                    assert!(std::fs::read(&src).unwrap() == before, "{case}");
                    continue;
                }
                // ffmpeg 4.4 states the uncut length for such a file, and it
                // is kept as cut short, as before.
                if old_ffmpeg() && log.contains("Original kept, the original ends at") {
                    assert!(std::fs::read(&src).unwrap() == before, "{case}");
                    continue;
                }
                assert!(log.contains("Done: 1, Failed: 0"), "{case}");
                let new = src.with_extension(container);
                if choice == "transcode" {
                    assert_shows_the_same(&source, &new, &case);
                }
            }
        }
    }
}

/// With nothing to remove there is no choice to make.
#[test]
fn a_run_that_removes_nothing_says_nothing_of_it() {
    let Some((home, dir)) = case() else { return };
    let src = reordered(dir.path(), "avi");
    let out = dir.path().join("new");
    let args = [
        "--output-mode",
        "folder",
        "--output",
        out.to_str().unwrap(),
        "--unclean-copies",
        "transcode",
    ];
    let log = convert(home.path(), &src, "mp4", &args);
    assert!(src.exists() && log.contains("-c:v copy"), "{log}");
    assert!(!log.contains("copy cleanly"), "{log}");
}

#[test]
fn a_job_file_gives_the_choice() {
    let Some((home, dir)) = case() else { return };
    let src = reordered(dir.path(), "avi");
    let job = dir.path().join("job.json");
    let text = serde_json::json!({
        "files": [src], "uncleanCopies": "keep", "outputMode": "replace",
        "container": "mp4", "bitrate": 100.0,
    });
    std::fs::write(&job, text.to_string()).unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_histv-cli"))
        .args(["--save-log", "false", "--job"])
        .arg(&job)
        .env("HOME", home.path())
        .current_dir(home.path())
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(
        src.exists() && log.contains("Original kept, frames play out of order in the copy"),
        "{log}"
    );
}
