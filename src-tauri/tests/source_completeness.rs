//! A source is removed or overwritten only when the output carries all of it.
//! Real ffmpeg, real encode loop, damaged and healthy fixtures.

#![cfg(unix)]

use histv_lib::encoder::{run_encode_loop, BatchSettings, EncoderInfo};
use histv_lib::events::{BatchControl, EventSink};
use histv_lib::queue::{add_paths_to_queue, QueueItem, QueueItemStatus};
use histv_lib::staging::WaveItem;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, Once};

mod common;

static SETUP: Once = Once::new();

fn setup() -> bool {
    if !common::require_ffmpeg() {
        eprintln!("ffmpeg not found - skipped");
        return false;
    }
    SETUP.call_once(|| {
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("source-completeness");
        std::env::set_var("HISTV_TMP", root.join("staging"));
        histv_lib::ffmpeg::init(None, None, &Sink::default());
    });
    true
}

#[derive(Default)]
struct Sink {
    logs: Mutex<Vec<String>>,
    /// Cancel the current file as soon as its output is being checked.
    cancel_at_check: bool,
    /// Lengthen the staged copy once ffmpeg has its command.
    grow_staged: bool,
    /// Each step of the check and how far through it was.
    checks: Mutex<Vec<(String, f64)>>,
}

impl EventSink for Sink {
    fn log(&self, m: &str) {
        let mut logs = self.logs.lock().unwrap();
        if self.grow_staged && m.starts_with("  CMD:") {
            let staged = logs.iter().find_map(|l| {
                let path = l.strip_prefix("  Staging input to ")?;
                path.rsplit_once(" (").map(|(path, _)| path.to_string())
            });
            use std::io::Write;
            let file = std::fs::OpenOptions::new()
                .append(true)
                .open(staged.expect("a staged copy"));
            file.unwrap().write_all(b"x").unwrap();
        }
        logs.push(m.to_string());
    }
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
    fn check_progress(&self, step: &str, percent: f64) {
        self.checks
            .lock()
            .unwrap()
            .push((step.to_string(), percent));
    }
}

struct Control<'a>(&'a Sink);

impl BatchControl for Control<'_> {
    fn should_cancel_current(&self) -> bool {
        let logs = self.0.logs.lock().unwrap();
        self.0.cancel_at_check && logs.iter().any(|l| l.contains("Checking the output"))
    }
    fn should_cancel_all(&self) -> bool {
        false
    }
    fn is_paused(&self) -> bool {
        false
    }
    fn clear_cancel_current(&self) {}
    fn overwrite_always(&self) -> bool {
        true
    }
    fn set_overwrite_always(&self) {}
    fn overwrite_prompt(&self, _: &str) -> String {
        "yes".into()
    }
    fn hw_fallback_offered(&self) -> bool {
        true
    }
    fn set_hw_fallback_offered(&self) {}
    fn fallback_prompt(&self, _: &str) -> String {
        "no".into()
    }
}

const VIDEO: &str = "testsrc2=s=320x240:r=24:d=6";
const AUDIO: &str = "sine=d=6";

/// Encode a fixture from the two test sources with `args`.
fn make(path: &Path, video: &str, args: &[&str]) {
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", video])
        .args(["-f", "lavfi", "-i", AUDIO])
        .args(args)
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success(), "fixture {}", path.display());
}

fn plain(path: &Path) {
    let mut args = vec!["-c:v", "libx264", "-c:a", "aac"];
    if path.extension().unwrap() == "mp4" {
        args.extend(["-movflags", "+faststart"]);
    }
    make(path, VIDEO, &args);
}

fn truncate(path: &Path) {
    let data = std::fs::read(path).unwrap();
    std::fs::write(path, &data[..data.len() * 45 / 100]).unwrap();
}

/// Zero a stretch in the middle, keeping the length.
fn hole(path: &Path) {
    let mut data = std::fs::read(path).unwrap();
    let len = data.len();
    data[len * 4 / 10..len * 6 / 10].fill(0);
    std::fs::write(path, data).unwrap();
}

/// Zero some audio packets only, leaving video and timestamps as they were.
fn audio_hole(path: &Path) {
    packet_hole(path, "a:0");
}

/// Zero some packets of one stream, leaving the others and every timestamp as
/// they were.
fn packet_hole(path: &Path, stream: &str) {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", stream])
        .args(["-show_entries", "packet=pos,size", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    let text = String::from_utf8(out.stdout).unwrap();
    let packets: Vec<(usize, usize)> = text
        .lines()
        .filter_map(|l| {
            let mut f = l.split(',');
            let size = f.next()?.parse().ok()?;
            Some((f.next()?.parse().ok()?, size))
        })
        .collect();
    let mut data = std::fs::read(path).unwrap();
    for &(pos, size) in &packets[packets.len() / 3..packets.len() / 2] {
        data[pos..pos + size].fill(0);
    }
    std::fs::write(path, data).unwrap();
}

/// (threshold in Mbps): 0.001 forces a re-encode, 1000 a stream copy.
const ENCODE: f64 = 0.001;
const COPY: f64 = 1000.0;

fn settings(mode: &str, out: &Path, threshold: f64) -> BatchSettings {
    BatchSettings {
        compatibility_mode: false,
        preserve_av1: false,
        precision_mode: false,
        output_folder: out.to_string_lossy().into_owned(),
        output_mode: mode.to_string(),
        threshold,
        qp_i: 30,
        qp_p: 32,
        crf_val: 30,
        rate_control_mode: "QP".to_string(),
        pix_fmt: "yuv420p".to_string(),
        delete_source: mode == "folder",
        save_log: false,
        post_command: None,
        peak_multiplier: 1.5,
        threads: 0,
        low_priority: false,
        force_local: false,
        full_colour: String::new(),
        interlaced: String::new(),
        video_encoder: "libx264".to_string(),
        codec_family: "h264".to_string(),
        audio_encoder: "auto".to_string(),
        audio_cap: 640,
        output_container: "auto".to_string(),
        choice: Default::default(),
        fault: None,
    }
}

/// Run one file through the loop. Returns the item and the log.
fn run(path: &Path, s: &BatchSettings, staged: bool) -> (QueueItem, String) {
    run_as(path, s, staged, None)
}

/// `run`, with the probe saying the source has `mbps` of video.
fn run_as(path: &Path, s: &BatchSettings, staged: bool, mbps: Option<f64>) -> (QueueItem, String) {
    run_into(&Sink::default(), path, s, staged, mbps)
}

/// `run_as`, reporting to `sink`.
fn run_into(
    sink: &Sink,
    path: &Path,
    s: &BatchSettings,
    staged: bool,
    mbps: Option<f64>,
) -> (QueueItem, String) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut queue = Vec::new();
    add_paths_to_queue(&mut queue, &[path.to_string_lossy().into_owned()]);
    // The probe cannot time a file that declares no duration; give such a
    // fixture the figures of the same encode that does.
    queue[0].probe = rt
        .block_on(histv_lib::probe::probe_file(&queue[0].full_path, sink))
        .unwrap_or_else(|_| {
            let twin = path.with_file_name("twin.mp4");
            plain(&twin);
            let probe = rt
                .block_on(histv_lib::probe::probe_file(&twin.to_string_lossy(), sink))
                .unwrap();
            std::fs::remove_file(twin).unwrap();
            probe
        });
    if let Some(mbps) = mbps {
        queue[0].probe.video_bitrate_mbps = mbps;
        queue[0].probe.video_bitrate_bps = mbps * 1_000_000.0;
    }
    let encoders = [EncoderInfo {
        name: "libx264".into(),
        codec_family: "h264".into(),
        is_hardware: false,
        pads_sizes: false,
    }];
    let plan = staged.then(|| {
        vec![WaveItem::Wave {
            indices: vec![0],
            total_stage_bytes: 0,
        }]
    });
    rt.block_on(run_encode_loop(
        sink,
        &Control(sink),
        &mut queue,
        s,
        &encoders,
        plan,
        None,
    ));
    let log = sink.logs.lock().unwrap().join("\n");
    (queue.remove(0), log)
}

/// The source must survive byte for byte, the row must say so, and an output
/// must have been kept under another name.
fn assert_kept(name: &str, mode: &str, threshold: f64, damage: &dyn Fn(&Path), staged: bool) {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join(name);
    plain(&src);
    damage(&src);
    let before = std::fs::read(&src).unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let mut s = settings(mode, &out, threshold);
    // A folder run also asks for the original to be deleted.
    s.delete_source = mode == "folder";
    let (item, log) = run(&src, &s, staged);
    let tag = format!("{name} {mode} threshold {threshold} staged {staged}\n{log}");
    assert!(src.exists(), "source removed: {tag}");
    assert!(
        std::fs::read(&src).unwrap() == before,
        "source changed: {tag}"
    );
    assert_eq!(item.status, QueueItemStatus::OriginalKept, "{tag}");
    assert!(log.contains("Original kept, "), "{tag}");
    let kept_in = if mode == "replace" {
        dir.path()
    } else {
        out.as_path()
    };
    let outputs: Vec<String> = std::fs::read_dir(kept_in)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file() && *p != src)
        .map(|p| p.file_name().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(outputs.len(), 1, "{outputs:?} {tag}");
    assert!(!outputs[0].contains("histv-tmp"), "{outputs:?}");
}

#[test]
fn truncated_sources_are_kept() {
    if !setup() {
        return;
    }
    for name in ["t.mp4", "t.mkv"] {
        for mode in ["replace", "folder"] {
            for threshold in [ENCODE, COPY] {
                assert_kept(name, mode, threshold, &truncate, false);
            }
        }
    }
}

#[test]
fn sources_with_holes_are_kept() {
    if !setup() {
        return;
    }
    for name in ["h.mp4", "h.mkv"] {
        for mode in ["replace", "folder"] {
            for threshold in [ENCODE, COPY] {
                assert_kept(name, mode, threshold, &hole, false);
            }
        }
    }
}

#[test]
fn damaged_audio_that_is_only_copied_is_noticed() {
    if !setup() {
        return;
    }
    assert_kept("a.mp4", "replace", ENCODE, &audio_hole, false);
    assert_kept("a.mp4", "replace", COPY, &audio_hole, false);
    assert_kept("a.mp4", "folder", ENCODE, &audio_hole, false);
}

#[test]
fn a_staged_copy_of_the_wrong_size_keeps_the_original() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("s.mkv");
    plain(&src);
    let before = std::fs::read(&src).unwrap();
    let folder = tempfile::tempdir().unwrap();
    let replace = settings("replace", dir.path(), ENCODE);
    // A file staged from a share is never deleted, whatever its copy is like.
    for (s, status, why) in [
        (
            deleting_source(&replace, folder.path()),
            QueueItemStatus::Done,
            "Done",
        ),
        (
            replace,
            QueueItemStatus::OriginalKept,
            "the staged copy and the original differ in size",
        ),
    ] {
        let sink = Sink {
            grow_staged: true,
            ..Sink::default()
        };
        let (item, log) = run_into(&sink, &src, &s, true, None);
        assert_eq!(item.status, status, "{log}");
        assert!(std::fs::read(&src).unwrap() == before, "{log}");
        assert!(log.contains(why), "{log}");
    }
}

#[test]
fn a_damaged_source_staged_from_a_share_is_kept() {
    if !setup() {
        return;
    }
    assert_kept("s.mkv", "replace", ENCODE, &truncate, true);
}

#[test]
fn an_output_missing_a_track_does_not_replace_its_source() {
    if !setup() {
        return;
    }
    // A GIF track is encoded like a picture, without the audio beside it.
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("m.mkv");
    make(&src, VIDEO, &["-c:v", "gif", "-c:a", "libmp3lame"]);
    let s = settings("replace", dir.path(), ENCODE);
    assert_original_kept(&src, &s, "Original kept, ");
}

#[test]
fn an_original_with_an_unverified_output_beside_it_is_not_encoded_again() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("t.mkv");
    plain(&src);
    truncate(&src);
    let s = settings("replace", dir.path(), ENCODE);
    run(&src, &s, false);
    let first = dir.path().join("t.unverified.mkv");
    std::fs::write(&first, b"mine").unwrap();
    // Also when the next run would write another container.
    for s in [s.clone(), mp4_settings("replace", dir.path(), ENCODE)] {
        let (item, log) = run(&src, &s, false);
        assert_eq!(item.status.to_string(), "UnverifiedExists", "{log}");
        assert!(log.contains("Not re-encoded"), "{log}");
        assert!(log.contains("t.unverified.mkv"), "{log}");
        assert!(!log.contains("CMD:"), "{log}");
    }
    assert_eq!(std::fs::read(&first).unwrap(), b"mine");
    assert_eq!(video_files(dir.path()), ["t.mkv", "t.unverified.mkv"]);

    // Adding the folder does not queue the unverified output.
    let mut queue = Vec::new();
    add_paths_to_queue(&mut queue, &[dir.path().to_string_lossy().into_owned()]);
    let names: Vec<_> = queue.iter().map(|i| i.file_name.as_str()).collect();
    assert_eq!(names, ["t.mkv"]);
    let numbered = dir.path().join("t.unverified-2.mkv");
    std::fs::write(&numbered, b"mine").unwrap();
    add_paths_to_queue(&mut queue, &[numbered.to_string_lossy().into_owned()]);
    assert_eq!(queue.len(), 1);
}

fn video_files(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n.ends_with(".mkv") || n.ends_with(".mp4"))
        .collect();
    names.sort();
    names
}

fn assert_replaced(label: &str, name: &str, video: &str, args: &[&str], staged: bool) {
    for (mode, threshold) in [("replace", ENCODE), ("folder", ENCODE), ("replace", COPY)] {
        // Delete source never removes a file staged from a share.
        if staged && mode == "folder" {
            continue;
        }
        // ffmpeg cannot copy AVI B-frames into Matroska: that encode fails.
        if threshold == COPY && name.ends_with(".avi") {
            continue;
        }
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join(name);
        make(&src, video, args);
        let before = std::fs::read(&src).unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir_all(&out).unwrap();
        let (item, log) = run(&src, &settings(mode, &out, threshold), staged);
        let tag = format!("{label} {mode} threshold {threshold}\n{log}");
        assert_eq!(item.status, QueueItemStatus::Done, "{tag}");
        let gone = !src.exists() || std::fs::read(&src).unwrap() != before;
        assert!(gone, "source not replaced: {tag}");
    }
}

#[test]
fn healthy_sources_are_still_replaced() {
    if !setup() {
        return;
    }
    let std = ["-c:v", "libx264", "-c:a", "aac"];
    assert_replaced("mp4", "a.mp4", VIDEO, &std, false);
    assert_replaced("mkv", "a.mkv", VIDEO, &std, false);
    assert_replaced("staged", "a.mkv", VIDEO, &std, true);
    assert_replaced(
        "audio longer",
        "a.mp4",
        "testsrc2=s=320x240:r=24:d=4",
        &std,
        false,
    );
    assert_replaced("mpeg-ts", "a.ts", VIDEO, &std, false);
    let avi = ["-c:v", "mpeg4", "-bf", "2", "-c:a", "libmp3lame"];
    assert_replaced("avi", "a.avi", VIDEO, &avi, false);
    for name in ["o.mkv", "o.mp4"] {
        let mut off = std.to_vec();
        off.extend(["-output_ts_offset", "10"]);
        assert_replaced("start offset", name, VIDEO, &off, false);
    }
    let mut vfr = std.to_vec();
    vfr.extend(["-vf", "select='not(mod(n,7))+lt(n,50)'"]);
    assert_replaced("variable rate", "v.mkv", VIDEO, &vfr, false);
    let mut live = std.to_vec();
    live.extend(["-f", "matroska", "-live", "1"]);
    assert_replaced("no declared duration", "n.mkv", VIDEO, &live, false);
}

#[test]
fn healthy_pictures_are_still_replaced() {
    if !setup() {
        return;
    }
    for name in ["g.gif", "w.webp"] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join(name);
        let status = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=160x120:r=10:d=3",
            ])
            .arg(&src)
            .status()
            .unwrap();
        // Not every ffmpeg build can write WebP.
        if !status.success() && name.ends_with(".webp") {
            continue;
        }
        assert!(status.success());
        let (item, log) = run(&src, &settings("replace", dir.path(), ENCODE), false);
        assert_eq!(item.status, QueueItemStatus::Done, "{name}\n{log}");

        // Cut short, the same picture is kept.
        let status = Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-y",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=s=160x120:r=10:d=3",
            ])
            .arg(&src)
            .status()
            .unwrap();
        assert!(status.success());
        let whole = std::fs::read(&src).unwrap();
        for percent in [60, 99] {
            std::fs::write(&src, &whole[..whole.len() * percent / 100]).unwrap();
            let (item, log) = run(&src, &settings("replace", dir.path(), ENCODE), false);
            assert_ne!(
                item.status,
                QueueItemStatus::Done,
                "{name} {percent}%\n{log}"
            );
            assert!(src.exists(), "{name} {percent}%\n{log}");
        }
    }
}

/// An MKV carrying `subs`, a subtitle file's bytes, as its only subtitle track.
fn make_subbed(path: &Path, sub_name: &str, subs: &[u8]) {
    let sub = path.with_file_name(sub_name);
    std::fs::write(&sub, subs).unwrap();
    let sub_arg = sub.to_string_lossy().into_owned();
    make(
        path,
        VIDEO,
        &[
            "-i", &sub_arg, "-c:v", "libx264", "-c:a", "aac", "-c:s", "copy",
        ],
    );
    std::fs::remove_file(sub).unwrap();
}

fn mp4_settings(mode: &str, out: &Path, threshold: f64) -> BatchSettings {
    let mut s = settings(mode, out, threshold);
    s.output_container = "mp4".to_string();
    s
}

/// Half-second cues, one after another; `line` gives each one's text.
fn srt(line: impl Fn(usize) -> Vec<u8>) -> Vec<u8> {
    let mut out = Vec::new();
    for n in 0..10 {
        let (from, to) = (n * 500, n * 500 + 400);
        out.extend(
            format!(
                "{}\n00:00:{:02},{:03} --> 00:00:{:02},{:03}\n",
                n + 1,
                from / 1000,
                from % 1000,
                to / 1000,
                to % 1000
            )
            .bytes(),
        );
        out.extend(line(n));
        out.extend(b"\n\n");
    }
    out
}

/// Replace `src` with an MP4, or delete it after making one: it has to survive
/// untouched.
fn assert_survives_mp4(src: &Path) {
    for threshold in [ENCODE, COPY] {
        let dir = src.parent().unwrap();
        assert_original_kept(
            src,
            &mp4_settings("replace", dir, threshold),
            "Original kept, ",
        );
        // Left there, it would stop the next run before it encoded.
        std::fs::remove_file(src.with_extension("unverified.mp4")).unwrap();
    }
}

fn assert_becomes_mp4(src: &Path) {
    let dir = src.parent().unwrap();
    let (item, log) = run(src, &mp4_settings("replace", dir, ENCODE), false);
    assert_eq!(item.status, QueueItemStatus::Done, "{log}");
    assert!(!src.exists(), "{log}");
}

#[test]
fn subtitle_lines_that_do_not_convert_to_mp4_keep_the_original() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("l.mkv");
    let subs = srt(|n| {
        if n == 3 || n == 7 {
            b"caf\xe9 \xe0 c\xf4t\xe9".to_vec()
        } else {
            format!("line {n}").into_bytes()
        }
    });
    make_subbed(&src, "l.srt", &subs);
    assert_survives_mp4(&src);
}

#[test]
fn healthy_text_subtitles_still_replace_the_original_with_mp4() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("u.mkv");
    make_subbed(&src, "u.srt", &srt(|n| format!("café {n}").into_bytes()));
    assert_becomes_mp4(&src);

    // A file whose timestamps do not start at zero.
    let plain = dir.path().join("z.mkv");
    make_subbed(&plain, "z.srt", &srt(|n| format!("line {n}").into_bytes()));
    let src = dir.path().join("offset.mkv");
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&plain)
        .args(["-map", "0", "-c", "copy", "-output_ts_offset", "10"])
        .arg(&src)
        .status()
        .unwrap();
    assert!(status.success());
    assert_becomes_mp4(&src);
}

#[test]
fn an_output_with_a_subtitle_line_cut_short_is_refused() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("o.mkv");
    let subs = "1\n00:00:01,000 --> 00:00:05,000\nstays up\n\n\
                2\n00:00:02,000 --> 00:00:03,000\nmeanwhile\n";
    make_subbed(&src, "o.srt", subs.as_bytes());
    // As ffmpeg writes it, without the merge.
    let out = dir.path().join("o.mp4");
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-i"])
        .arg(&src)
        .args(["-map", "0", "-c", "copy", "-c:s", "mov_text"])
        .arg(&out)
        .status()
        .unwrap();
    assert!(status.success());
    let sink = Sink::default();
    let control = Control(&sink);
    let check = histv_lib::completeness::Check {
        source: &src,
        output: &out,
        threads: 0,
        low_priority: false,
        webp: None,
        tonemapped: false,
        may_lose_fields: false,
        shows_hidden: false,
        encoded_video: false,
        keeps_times: false,
        rebuilt: false,
        encoded_audio: &[],
        duration_secs: 6.0,
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let why = rt.block_on(histv_lib::completeness::verify(&check, &control, &sink));
    let why = why.unwrap_err();
    assert!(why.contains("cuts short the subtitle line"), "{why}");
}

fn tracks(path: &Path) -> String {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries", "stream=codec_type"])
        .args(["-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap()
}

/// An MKV with a font attached.
fn make_with_font(path: &Path, extra: &[&str]) {
    let font = path.with_file_name("f.ttf");
    std::fs::write(&font, b"not really a font").unwrap();
    let font_arg = font.to_string_lossy().into_owned();
    // `extra` comes first: it may name another input.
    let mut args = extra.to_vec();
    args.extend(["-c:v", "libx264", "-c:a", "aac"]);
    args.extend([
        "-attach",
        &font_arg,
        "-metadata:s:t:0",
        "mimetype=application/x-truetype-font",
    ]);
    make(path, VIDEO, &args);
    std::fs::remove_file(font).unwrap();
}

#[test]
fn attachments_are_carried_into_mkv_output() {
    if !setup() {
        return;
    }
    for threshold in [ENCODE, COPY] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("f.mkv");
        make_with_font(&src, &[]);
        let before = std::fs::read(&src).unwrap();
        let (item, log) = run(&src, &settings("replace", dir.path(), threshold), false);
        assert_eq!(item.status, QueueItemStatus::Done, "{log}");
        assert!(std::fs::read(&src).unwrap() != before, "{log}");
        assert!(tracks(&src).contains("attachment"), "{log}");
    }

    // An encode that comes out larger is remuxed from the source instead.
    let dir = tempfile::tempdir().unwrap();
    let made = dir.path().join("small.mkv");
    let cover = dir.path().join("cover.jpg");
    picture(&cover);
    make_with_cover(&made, &cover, &["-c:v", "mpeg4", "-q:v", "31"]);
    // Named .webm so that its stated bitrate is not corrected from the file:
    // taken for a high one, it is encoded far above its real rate.
    let src = dir.path().join("small.webm");
    std::fs::rename(made, &src).unwrap();
    let mut s = settings("replace", dir.path(), 50.0);
    s.output_container = "mkv".to_string();
    let (item, log) = run_as(&src, &s, false, Some(1000.0));
    let src = dir.path().join("small.mkv");
    assert!(log.contains("remuxing"), "{log}");
    assert_eq!(item.status, QueueItemStatus::Done, "{log}");
    assert!(tracks(&src).contains("attachment"), "{log}");
    assert!(layout(&src).contains("attached_pic=1"), "{log}");
}

/// The remux that stands in for a larger encode marks no subtitle track
/// default, as the encode marks none.
#[test]
fn the_larger_output_remux_keeps_the_subtitle_flags() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let srt = dir.path().join("a.srt");
    std::fs::write(&srt, "1\n00:00:01,000 --> 00:00:02,000\nhello\n").unwrap();
    let srt = srt.to_string_lossy().into_owned();
    let made = dir.path().join("small.mkv");
    #[rustfmt::skip]
    make(&made, VIDEO, &[
        "-i", &srt, "-i", &srt, "-map", "0:v", "-map", "1:a", "-map", "2", "-map", "3",
        "-c:v", "mpeg4", "-q:v", "31", "-c:a", "aac", "-c:s", "srt",
        "-disposition:s:0", "0", "-disposition:s:1", "0",
    ]);
    // Named .webm so that its stated bitrate is not corrected from the file.
    let src = dir.path().join("small.webm");
    std::fs::rename(made, &src).unwrap();
    let before = subtitle_dispositions(&src);
    let mut s = settings("replace", dir.path(), 50.0);
    s.output_container = "mkv".to_string();
    let (item, log) = run_as(&src, &s, false, Some(1000.0));
    assert!(log.contains("remuxing"), "{log}");
    assert_eq!(item.status, QueueItemStatus::Done, "{log}");
    assert_eq!(
        subtitle_dispositions(&dir.path().join("small.mkv")),
        before,
        "{log}"
    );
}

fn subtitle_dispositions(path: &Path) -> String {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "s"])
        .args(["-show_entries", "stream_disposition=default,forced"])
        .args(["-of", "compact=p=0"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn attachments_that_the_output_cannot_hold_do_not_keep_the_original() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("f.mkv");
    make_with_font(&src, &[]);
    assert_converted(&src, mp4_settings("replace", dir.path(), ENCODE));
}

/// A small picture in the format its name says.
fn picture(path: &Path) {
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-f", "lavfi", "-i", "color=red:s=64x64"])
        .args(["-frames:v", "1", "-update", "1"])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
}

/// An MKV with a font and then `cover` attached.
fn make_with_cover(path: &Path, cover: &Path, video_codec: &[&str]) {
    let font = path.with_file_name("f.ttf");
    std::fs::write(&font, b"not really a font").unwrap();
    let font_arg = font.to_string_lossy().into_owned();
    let cover_arg = cover.to_string_lossy().into_owned();
    let mime = if cover.extension().unwrap() == "png" {
        "mimetype=image/png"
    } else {
        "mimetype=image/jpeg"
    };
    let name = format!("filename={}", cover.file_name().unwrap().to_string_lossy());
    let mut args = vec!["-c:a", "aac"];
    args.extend(video_codec);
    args.extend([
        "-attach",
        &font_arg,
        "-metadata:s:t:0",
        "mimetype=application/x-truetype-font",
        "-attach",
        &cover_arg,
        "-metadata:s:t:1",
        mime,
        "-metadata:s:t:1",
        &name,
    ]);
    make(path, VIDEO, &args);
    std::fs::remove_file(font).unwrap();
}

/// Each stream's type, whether it is cover art, and its attached name.
fn layout(path: &Path) -> String {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-show_entries"])
        .arg("stream=codec_type:stream_disposition=attached_pic:stream_tags=filename")
        .args(["-of", "compact=p=0"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap()
}

/// The bytes of the cover image, the second video stream of these files.
fn cover_bytes(path: &Path) -> Vec<u8> {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-map", "0:v:1", "-c", "copy", "-f", "image2pipe", "-"])
        .output()
        .unwrap();
    out.stdout
}

#[test]
fn an_mkv_cover_image_is_carried_over_as_an_attachment() {
    if !setup() {
        return;
    }
    for (name, threshold) in [("cover.jpg", ENCODE), ("cover.png", COPY)] {
        let dir = tempfile::tempdir().unwrap();
        let cover = dir.path().join(name);
        picture(&cover);
        let src = dir.path().join("c.mkv");
        make_with_cover(&src, &cover, &["-c:v", "libx264"]);
        let before = std::fs::read(&src).unwrap();
        let (item, log) = run(&src, &settings("replace", dir.path(), threshold), false);
        assert_eq!(item.status, QueueItemStatus::Done, "{log}");
        assert!(std::fs::read(&src).unwrap() != before, "{log}");
        let got = layout(&src);
        let line = format!("codec_type=video|disposition:attached_pic=1|tag:filename={name}");
        assert!(got.contains(&line), "{got}\n{log}");
        assert_eq!(got.matches("codec_type=video").count(), 2, "{got}");
        assert_eq!(got.matches("codec_type=attachment").count(), 1, "{got}");
        assert_eq!(cover_bytes(&src), std::fs::read(&cover).unwrap(), "{got}");
        for entry in std::fs::read_dir(dir.path()).unwrap() {
            let left = entry.unwrap().file_name();
            assert!(!left.to_string_lossy().contains("histv-tmp"), "{left:?}");
        }
    }
}

/// An MP4 with cover art, chapters and a timecode, as cameras and taggers
/// write them.
fn make_tagged_mp4(path: &Path, cover: &Path) {
    let movie = path.with_file_name("movie.mp4");
    make(
        &movie,
        VIDEO,
        &["-c:v", "libx264", "-c:a", "aac", "-timecode", "01:02:03:04"],
    );
    let chapters = path.with_file_name("chapters.txt");
    std::fs::write(
        &chapters,
        ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1\nSTART=0\nEND=3\ntitle=one\n\
         [CHAPTER]\nTIMEBASE=1/1\nSTART=3\nEND=6\ntitle=two\n",
    )
    .unwrap();
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&movie)
        .arg("-i")
        .arg(&chapters)
        .arg("-i")
        .arg(cover)
        .args([
            "-map",
            "0:v",
            "-map",
            "0:a",
            "-map",
            "2:v",
            "-map_chapters",
            "1",
        ])
        .args(["-c", "copy", "-disposition:v:1", "attached_pic"])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::remove_file(movie).unwrap();
    std::fs::remove_file(chapters).unwrap();
}

#[test]
fn mp4_cover_art_is_carried_into_the_output() {
    if !setup() {
        return;
    }
    for (container, threshold) in [("auto", ENCODE), ("auto", COPY), ("mkv", ENCODE)] {
        let dir = tempfile::tempdir().unwrap();
        let cover = dir.path().join("cover.jpg");
        picture(&cover);
        let src = dir.path().join("c.mp4");
        make_tagged_mp4(&src, &cover);
        let mut s = settings("replace", dir.path(), threshold);
        s.output_container = container.to_string();
        let (item, log) = run(&src, &s, false);
        assert_eq!(item.status, QueueItemStatus::Done, "{container}\n{log}");
        let out = if container == "mkv" {
            dir.path().join("c.mkv")
        } else {
            src
        };
        let got = layout(&out);
        assert_eq!(got.matches("attached_pic=1").count(), 1, "{got}\n{log}");
        assert_eq!(cover_bytes(&out), std::fs::read(&cover).unwrap(), "{got}");
    }
}

#[test]
fn fewer_audio_channels_than_the_original_do_not_keep_it() {
    if !setup() {
        return;
    }
    // ffmpeg's E-AC-3 encoder stops at 5.1, and MP4 cannot take the FLAC. The
    // encode comes out larger, so this goes by way of the remux.
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("s.mkv");
    make(
        &src,
        VIDEO,
        &["-c:v", "libx264", "-c:a", "flac", "-ac", "8"],
    );
    assert_converted(&src, mp4_settings("replace", dir.path(), ENCODE));
}

/// A camera MOV with a timecode track, or with telemetry an MPEG-TS carrying a
/// data track.
fn make_camera_mov(path: &Path, telemetry: bool) {
    let movie = path.with_file_name("movie.mov");
    make(
        &movie,
        VIDEO,
        &["-c:v", "libx264", "-c:a", "aac", "-timecode", "01:02:03:04"],
    );
    if !telemetry {
        std::fs::rename(movie, path).unwrap();
        return;
    }
    let data = path.with_file_name("telemetry.bin");
    std::fs::write(&data, vec![7u8; 4000]).unwrap();
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(&movie)
        .args(["-f", "data", "-i"])
        .arg(&data)
        .args(["-map", "0:v", "-map", "0:a", "-map", "1:d", "-c", "copy"])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::remove_file(movie).unwrap();
    std::fs::remove_file(data).unwrap();
}

#[test]
fn a_data_track_left_behind_does_not_keep_the_original() {
    if !setup() {
        return;
    }
    for container in ["mp4", "mkv"] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("g.ts");
        make_camera_mov(&src, true);
        let mut s = settings("replace", dir.path(), ENCODE);
        s.output_container = container.to_string();
        assert_converted(&src, s);
    }
}

#[test]
fn a_timecode_that_survives_does_not_keep_the_original() {
    if !setup() {
        return;
    }
    for container in ["mp4", "mkv"] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("t.mov");
        make_camera_mov(&src, false);
        let mut s = settings("replace", dir.path(), ENCODE);
        s.output_container = container.to_string();
        let (item, log) = run(&src, &s, false);
        assert_eq!(item.status, QueueItemStatus::Done, "{container}\n{log}");
    }
}

fn video_codec(path: &Path) -> String {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-show_entries", "stream=codec_name", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn compatibility_mode_output_is_h264_however_small_the_source() {
    if !setup() {
        return;
    }
    // At the second quantiser the H.264 encode comes out larger than the
    // source, which must not bring the source's video back.
    for quantiser in [30, 1] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("low.mp4");
        make(
            &src,
            VIDEO,
            &["-c:v", "libx265", "-crf", "45", "-c:a", "aac"],
        );
        let mut s = settings("replace", dir.path(), COPY);
        s.compatibility_mode = true;
        (s.qp_i, s.qp_p, s.crf_val) = (quantiser, quantiser, quantiser);
        let (item, log) = run(&src, &s, false);
        assert_eq!(item.status, QueueItemStatus::Done, "{log}");
        assert_eq!(video_codec(&src), "h264", "{log}");
        assert!(!log.contains("Already H.264"), "{log}");
    }
}

/// Two lines, the second shown while the first is still up, styled and placed.
const ASS: &str = "[Script Info]\nScriptType: v4.00+\n\n[V4+ Styles]\n\
    Format: Name, Fontname, Fontsize\nStyle: Default,Arial,20\n\n[Events]\n\
    Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\n\
    Dialogue: 0,0:00:01.00,0:00:05.00,Default,,0,0,0,,{\\an8}stays up\n\
    Dialogue: 0,0:00:02.00,0:00:03.00,Default,,0,0,0,,{\\i1}meanwhile{\\i0}\n";

/// The subtitle track of `path` as SRT, without markup.
fn shown(path: &Path) -> String {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-map", "0:s:0", "-f", "srt", "-"])
        .output()
        .unwrap();
    let srt = String::from_utf8(out.stdout)
        .unwrap()
        .replace("{\\an8}", "")
        .replace('\r', "");
    // Drop the <i> and <font> tags.
    srt.split('<')
        .enumerate()
        .map(|(i, part)| match part.split_once('>') {
            Some((_, rest)) if i > 0 => rest,
            _ => part,
        })
        .collect()
}

#[test]
fn styled_subtitles_do_not_keep_the_original() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("a.mkv");
    let one_line = ASS.rsplit_once("Dialogue").unwrap().0;
    make_subbed(&src, "a.ass", one_line.as_bytes());
    assert_converted(&src, mp4_settings("replace", dir.path(), ENCODE));
}

#[test]
fn overlapping_lines_are_merged_in_mp4_and_the_original_is_replaced() {
    if !setup() {
        return;
    }
    let srt = "1\n00:00:01,000 --> 00:00:05,000\nstays up\n\n\
               2\n00:00:02,000 --> 00:00:03,000\n<i>meanwhile</i>\n";
    for (name, subs, threshold, compat) in [
        ("o.srt", srt, ENCODE, true),
        ("o.ass", ASS, ENCODE, true),
        ("o.srt", srt, COPY, true),
        ("o.srt", srt, ENCODE, false),
        ("o.ass", ASS, ENCODE, false),
        ("o.srt", srt, COPY, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("o.mkv");
        make_subbed(&src, name, subs.as_bytes());
        let mut s = mp4_settings("replace", dir.path(), threshold);
        s.compatibility_mode = compat;
        let (item, log) = run(&src, &s, false);
        assert_eq!(item.status, QueueItemStatus::Done, "{name}\n{log}");
        // The MP4 starts at its audio's priming samples, 23ms before the picture.
        let got = shown(&dir.path().join("o.mp4")).replace(",023", ",000");
        for cue in [
            "00:00:01,000 --> 00:00:02,000\nstays up\n\n",
            "00:00:02,000 --> 00:00:03,000\nstays up\nmeanwhile\n\n",
            "00:00:03,000 --> 00:00:05,000\nstays up\n",
        ] {
            assert!(got.contains(cue), "{name}: {got}\n{log}");
        }
    }
}

#[test]
fn styled_subtitles_and_fonts_do_not_keep_the_original_in_compatibility_mode() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let ass = dir.path().join("s.ass");
    std::fs::write(&ass, ASS).unwrap();
    let ass_arg = ass.to_string_lossy().into_owned();
    let src = dir.path().join("f.mkv");
    make_with_font(&src, &["-i", &ass_arg, "-c:s", "copy"]);
    std::fs::remove_file(ass).unwrap();
    let mut s = settings("replace", dir.path(), ENCODE);
    s.compatibility_mode = true;
    let out = assert_converted(&src, s);
    assert!(shown(&out.path().join("f.mp4")).contains("meanwhile"));
}

/// PQ (HDR10) or HLG, by its transfer name.
fn make_hdr(path: &Path, transfer: &str) {
    let params =
        format!("log-level=error:colorprim=bt2020:transfer={transfer}:colormatrix=bt2020nc");
    let args = [
        "-pix_fmt",
        "yuv420p10le",
        "-c:v",
        "libx265",
        "-x265-params",
        &params,
        "-c:a",
        "aac",
    ];
    make(path, VIDEO, &args);
}

#[test]
fn hdr_that_becomes_standard_range_does_not_keep_the_original() {
    if !setup() {
        return;
    }
    for transfer in ["smpte2084", "arib-std-b67"] {
        // Compatibility mode, then HDR unticked.
        for (compat, pix_fmt) in [(true, "p010le"), (false, "yuv420p")] {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("h.mkv");
            make_hdr(&src, transfer);
            let mut s = settings("replace", dir.path(), ENCODE);
            (s.compatibility_mode, s.pix_fmt) = (compat, pix_fmt.into());
            assert_converted(&src, s);
        }
    }
}

#[test]
fn hdr_that_is_kept_replaces_the_original() {
    if !setup() {
        return;
    }
    for transfer in ["smpte2084", "arib-std-b67"] {
        for threshold in [ENCODE, COPY] {
            let case = format!("{transfer} {threshold}");
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("h.mkv");
            make_hdr(&src, transfer);
            let mut s = settings("replace", dir.path(), threshold);
            s.pix_fmt = "p010le".into();
            let (item, log) = run(&src, &s, false);
            assert_eq!(item.status, QueueItemStatus::Done, "{case}\n{log}");
            assert_eq!(video_files(dir.path()), ["h.mkv"], "{case}\n{log}");
        }
    }
}

/// The mastering display and light levels of `path`'s video.
fn hdr_static(path: &Path) -> histv_lib::hdr_static::HdrStatic {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let sink = Sink::default();
    rt.block_on(histv_lib::hdr_static::read(path, &Control(&sink)))
        .unwrap()
}

/// A PQ source that states its mastering display and light levels.
fn make_mastered(path: &Path) {
    let params = "log-level=error:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:\
                  master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)\
                  L(10000000,1):max-cll=1000,400";
    let args = [
        "-pix_fmt",
        "yuv420p10le",
        "-c:v",
        "libx265",
        "-x265-params",
        params,
        "-c:a",
        "aac",
    ];
    make(path, VIDEO, &args);
}

/// Every supported ffmpeg gives libx265 the values; an encoder that cannot take
/// them does not keep the original.
#[test]
fn hdr_brightness_limits_are_carried_where_the_encoder_takes_them() {
    if !setup() {
        return;
    }
    for (encoder, family) in [("libx265", "hevc"), ("libx264", "h264")] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("m.mkv");
        make_mastered(&src);
        let had = hdr_static(&src);
        assert!(had.mastering.is_some() && had.light == Some((1000, 400)));
        let mut s = settings("replace", dir.path(), ENCODE);
        (s.pix_fmt, s.video_encoder, s.codec_family) =
            ("p010le".into(), encoder.into(), family.into());

        let (item, log) = run(&src, &s, false);
        assert_eq!(item.status, QueueItemStatus::Done, "{log}");
        if encoder == "libx265" {
            assert!(had.kept_in(&hdr_static(&src)), "{log}");
        }
    }
}

/// An odd width has no 4:2:0.
#[test]
fn hdr_brightness_limits_survive_an_odd_full_colour_picture() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("m.mkv");
    let params = "log-level=error:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc:\
                  max-cll=1000,400";
    let args = [
        "-vf",
        "scale=639:360",
        "-pix_fmt",
        "yuv444p10le",
        "-c:v",
        "libx265",
        "-x265-params",
        params,
    ];
    make(&src, VIDEO, &args);
    assert_eq!(hdr_static(&src).light, Some((1000, 400)));
    let mut s = settings("replace", dir.path(), ENCODE);
    (s.pix_fmt, s.video_encoder, s.codec_family) =
        ("p010le".into(), "libx265".into(), "hevc".into());
    s.full_colour = "preserve".into();

    let (item, log) = run(&src, &s, false);
    assert_eq!(item.status, QueueItemStatus::Done, "{log}");
    assert!(!log.contains("brightness limits"), "{log}");
    assert_eq!(hdr_static(&src).light, Some((1000, 400)), "{log}");
}

#[test]
fn missing_hdr_brightness_limits_do_not_keep_the_original() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (src, out) = (dir.path().join("m.mkv"), dir.path().join("o.mkv"));
    make_mastered(&src);
    make_hdr(&out, "smpte2084");
    let sink = Sink::default();
    let control = Control(&sink);
    let check = histv_lib::completeness::Check {
        source: &src,
        output: &out,
        threads: 0,
        low_priority: false,
        webp: None,
        tonemapped: false,
        may_lose_fields: false,
        shows_hidden: false,
        encoded_video: false,
        keeps_times: false,
        rebuilt: false,
        encoded_audio: &[],
        duration_secs: 6.0,
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(histv_lib::completeness::verify(&check, &control, &sink))
        .unwrap();
}

/// AAC, which Compatibility mode writes, holds 96 kHz at most.
#[test]
fn sound_resampled_to_a_lower_rate_does_not_keep_the_original() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("r.mkv");
    let args = [
        "-c:v",
        "libx264",
        "-af",
        "aresample",
        "-ar",
        "192000",
        "-c:a",
        "flac",
    ];
    make(&src, VIDEO, &args);
    let mut s = settings("replace", dir.path(), ENCODE);
    s.compatibility_mode = true;
    assert_converted(&src, s);
}

#[test]
fn a_small_mpeg4_video_is_copied_into_mp4() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("m.mp4");
    make(&src, VIDEO, &["-c:v", "mpeg4", "-c:a", "aac"]);
    // As the app runs it: the target codec follows from the source's.
    let mut s = settings("replace", dir.path(), COPY);
    (s.codec_family, s.video_encoder) = ("auto".into(), "auto".into());
    let (item, log) = run(&src, &s, false);
    assert_eq!(item.status, QueueItemStatus::Done, "{log}");
    assert_eq!(video_codec(&src), "mpeg4", "{log}");
}

fn pixel_format(path: &Path) -> String {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-show_entries", "stream=pix_fmt", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().trim().to_string()
}

#[test]
fn compatibility_mode_output_is_8_bit_420_however_small_the_source() {
    if !setup() {
        return;
    }
    // At the second quantiser the encode comes out larger than the source.
    for (format, quantiser) in [("yuv420p10le", 30), ("yuv422p", 30), ("yuv420p10le", 1)] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("h.mp4");
        make(
            &src,
            VIDEO,
            &[
                "-c:v", "libx264", "-crf", "45", "-pix_fmt", format, "-c:a", "aac",
            ],
        );
        assert_eq!(pixel_format(&src), format);
        let mut s = settings("replace", dir.path(), COPY);
        s.compatibility_mode = true;
        (s.qp_i, s.qp_p, s.crf_val) = (quantiser, quantiser, quantiser);
        let (item, log) = run(&src, &s, false);
        assert_eq!(item.status, QueueItemStatus::Done, "{format}\n{log}");
        assert_eq!(pixel_format(&src), "yuv420p", "{format}\n{log}");
    }
}

#[test]
fn full_colour_does_not_keep_the_original_in_compatibility_mode() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("h.mp4");
    let video = ["-c:v", "libx264", "-pix_fmt", "yuv444p", "-c:a", "aac"];
    make(&src, VIDEO, &video);
    let mut s = settings("replace", dir.path(), ENCODE);
    s.compatibility_mode = true;
    let out = assert_converted(&src, s);
    assert_eq!(pixel_format(&out.path().join("h.mp4")), "yuv420p");
}

#[test]
fn a_cancelled_check_leaves_only_the_original() {
    if !setup() {
        return;
    }
    for (mode, staged) in [("replace", false), ("replace", true), ("folder", false)] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("h.mp4");
        plain(&src);
        let before = std::fs::read(&src).unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir_all(&out).unwrap();
        let sink = Sink {
            cancel_at_check: true,
            ..Sink::default()
        };
        let (item, log) = run_into(&sink, &src, &settings(mode, &out, ENCODE), staged, None);
        let tag = format!("{mode} staged {staged}\n{log}");
        assert_eq!(item.status, QueueItemStatus::Cancelled, "{tag}");
        assert!(std::fs::read(&src).unwrap() == before, "{tag}");
        let files = |d: &Path| {
            let entries = std::fs::read_dir(d).unwrap().map(|e| e.unwrap().path());
            entries.filter(|p| p.is_file()).count()
        };
        assert_eq!((files(dir.path()), files(&out)), (1, 0), "{tag}");
    }
}

#[test]
fn a_folder_that_cannot_be_written_is_named_and_nothing_is_encoded() {
    use std::os::unix::fs::PermissionsExt;
    if !setup() {
        return;
    }
    let lock = |dir: &Path, mode: u32| {
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    for (mode, staged) in [
        ("replace", false),
        ("replace", true),
        ("beside", false),
        ("folder", false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        let out = dir.path().join("out");
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        let src = from.join("h.mp4");
        plain(&src);
        let locked = if mode == "folder" { &out } else { &from };
        lock(locked, 0o555);
        // Root writes there anyway.
        if std::fs::write(locked.join("try"), b"").is_ok() {
            return;
        }
        let (item, log) = run(&src, &settings(mode, &out, ENCODE), staged);
        lock(locked, 0o755);
        let tag = format!("{mode} staged {staged}\n{log}");
        assert_eq!(item.status, QueueItemStatus::Failed, "{tag}");
        assert!(log.contains("cannot write to "), "{tag}");
        assert!(!log.contains("CMD"), "{tag}");
        assert!(src.exists(), "{tag}");
    }
}

#[test]
fn compatible_video_is_recognised_in_a_transport_stream() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("h.ts");
    make(&src, VIDEO, &["-c:v", "libx264", "-pix_fmt", "yuv420p"]);
    assert!(histv_lib::probe::is_compat_video(&src));
}

#[test]
fn a_transport_stream_cut_inside_a_packet_is_kept() {
    if !setup() {
        return;
    }
    let std = ["-c:v", "libx264", "-c:a", "aac"];
    let mut m2ts = std.to_vec();
    m2ts.extend(["-f", "mpegts", "-mpegts_m2ts_mode", "1"]);
    let mut pictures = std.to_vec();
    pictures.extend(["-f", "mpegts"]);
    // The name says nothing about the packet size.
    for (name, args, packet) in [
        ("a.ts", &std[..], 188),
        ("a.m2ts", &m2ts, 192),
        ("b.ts", &m2ts, 192),
        ("c.mpg", &pictures, 188),
    ] {
        // Whole; starting inside a packet; with junk first; cut short.
        for (label, skip, junk, cut) in [
            ("healthy", 0, 0, 0),
            ("starts mid-packet", 100, 0, 0),
            ("leading junk", 0, 333, 0),
            ("cut short", 0, 0, packet * 40 + 50),
        ] {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join(name);
            make(&src, VIDEO, args);
            let mut bytes = std::fs::read(&src).unwrap();
            assert_eq!(bytes.len() % packet, 0, "{name}");
            bytes.truncate(bytes.len() - cut);
            let mut damaged = vec![0xAA; junk];
            damaged.extend(&bytes[skip..]);
            std::fs::write(&src, &damaged).unwrap();
            let (item, log) = run(&src, &settings("replace", dir.path(), ENCODE), false);
            let tag = format!("{name} {label}\n{log}");
            if cut == 0 {
                assert_eq!(item.status, QueueItemStatus::Done, "{tag}");
            } else {
                assert_eq!(item.status, QueueItemStatus::OriginalKept, "{tag}");
                assert!(log.contains("partway through a packet"), "{tag}");
                assert!(std::fs::read(&src).unwrap() == damaged, "{tag}");
                let folder = tempfile::tempdir().unwrap();
                let s = settings("replace", dir.path(), ENCODE);
                let (_, log) = run(&src, &deleting_source(&s, folder.path()), false);
                assert!(std::fs::read(&src).ok() == Some(damaged), "{log}");
            }
        }
    }
}

/// A `.sup` file: one PGS picture shown from 1 s to 3 s. ffmpeg has no PGS
/// encoder, so the segments are written by hand.
fn pgs() -> Vec<u8> {
    fn segment(out: &mut Vec<u8>, seconds: u32, kind: u8, body: &[u8]) {
        out.extend(b"PG");
        out.extend((seconds * 90_000).to_be_bytes());
        out.extend([0; 4]);
        out.push(kind);
        out.extend((body.len() as u16).to_be_bytes());
        out.extend(body);
    }
    let mut out = Vec::new();
    // 320x240, composition 0, epoch start, one object at (10, 10).
    let shown = [
        1, 64, 0, 240, 0x10, 0, 0, 0x80, 0, 0, 1, 0, 0, 0, 0, 0, 10, 0, 10,
    ];
    let window = [1, 0, 0, 10, 0, 10, 0, 4, 0, 2];
    segment(&mut out, 1, 0x16, &shown);
    segment(&mut out, 1, 0x17, &window);
    segment(&mut out, 1, 0x14, &[0, 0, 1, 235, 128, 128, 255]);
    // Object 0: 4x2 pixels of colour 1, run-length coded.
    let mut object = vec![0, 0, 0, 0xC0, 0, 0, 16, 0, 4, 0, 2];
    object.extend([1, 1, 1, 1, 0, 0, 1, 1, 1, 1, 0, 0]);
    segment(&mut out, 1, 0x15, &object);
    segment(&mut out, 1, 0x80, &[]);
    segment(&mut out, 3, 0x16, &[1, 64, 0, 240, 0x10, 0, 1, 0, 0, 0, 0]);
    segment(&mut out, 3, 0x17, &window);
    segment(&mut out, 3, 0x80, &[]);
    out
}

/// An MKV with a PGS track ahead of a text track whose lines overlap.
fn make_with_pictures(path: &Path) {
    let sup = path.with_file_name("p.sup");
    let srt = path.with_file_name("t.srt");
    std::fs::write(&sup, pgs()).unwrap();
    let lines = "1\n00:00:01,000 --> 00:00:05,000\nstays up\n\n\
                 2\n00:00:02,000 --> 00:00:03,000\nmeanwhile\n";
    std::fs::write(&srt, lines).unwrap();
    let (sup_arg, srt_arg) = (sup.to_string_lossy(), srt.to_string_lossy());
    make(
        path,
        VIDEO,
        &[
            "-i", &sup_arg, "-i", &srt_arg, "-map", "0:v", "-map", "1:a", "-map", "2:s", "-map",
            "3:s", "-c:v", "libx264", "-c:a", "aac", "-c:s", "copy",
        ],
    );
    std::fs::remove_file(sup).unwrap();
    std::fs::remove_file(srt).unwrap();
}

#[test]
fn picture_subtitles_are_left_out_of_mp4_and_the_original_is_kept() {
    if !setup() {
        return;
    }
    for threshold in [ENCODE, COPY] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("p.mkv");
        make_with_pictures(&src);
        assert_eq!(tracks(&src).matches("subtitle").count(), 2);
        let before = std::fs::read(&src).unwrap();
        let mut s = settings("replace", dir.path(), threshold);
        s.compatibility_mode = true;
        let (item, log) = run(&src, &s, false);
        assert_eq!(item.status, QueueItemStatus::OriginalKept, "{log}");
        assert!(std::fs::read(&src).unwrap() == before, "{log}");
        assert!(log.contains("0 of 1") || log.contains("1 of 2"), "{log}");
        let output = dir.path().join("p.unverified.mp4");
        assert_eq!(tracks(&output).matches("subtitle").count(), 1, "{log}");
        // The overlapping lines are still merged beside the missing track.
        let got = shown(&output).replace(",023", ",000");
        assert!(got.contains("stays up\nmeanwhile"), "{got}\n{log}");

        std::fs::remove_file(output).unwrap();
        let folder = tempfile::tempdir().unwrap();
        let (item, log) = run(&src, &deleting_source(&s, folder.path()), false);
        assert_eq!(item.status, QueueItemStatus::OriginalKept, "{log}");
        assert!(std::fs::read(&src).unwrap() == before, "{log}");
    }
}

/// With `-e libsvtav1` alone the MP4 was tagged `hvc1`, on which ffmpeg 6.1
/// never exits.
#[test]
fn a_forced_av1_encoder_writes_mp4() {
    if !setup() || !common::has_encoder("libsvtav1") {
        common::skipped("no ffmpeg with libsvtav1");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("f.mp4");
    plain(&src);
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let mut s = settings("folder", &out, ENCODE);
    s.video_encoder = "libsvtav1".to_string();
    s.codec_family = "auto".to_string();
    let (item, log) = run(&src, &s, false);
    assert_eq!(item.status, QueueItemStatus::Done, "{log}");
    assert_eq!(video_codec(&out.join("f.mp4")).trim(), "av1", "{log}");
}

/// An MPEG-TS whose picture changes size halfway, as broadcasts do. ffmpeg
/// scales or crops the second half to the first size and exits 0.
#[test]
fn a_picture_that_changes_size_partway_keeps_the_original() {
    if !setup() {
        return;
    }
    for sizes in [["320x240", "640x360"], ["640x360", "320x240"]] {
        let dir = tempfile::tempdir().unwrap();
        let parts: Vec<Vec<u8>> = sizes
            .iter()
            .map(|size| {
                let part = dir.path().join(format!("{size}.ts"));
                let video = format!("testsrc2=s={size}:r=24:d=6");
                make(&part, &video, &["-c:v", "libx264", "-c:a", "aac"]);
                let bytes = std::fs::read(&part).unwrap();
                std::fs::remove_file(part).unwrap();
                bytes
            })
            .collect();
        let src = dir.path().join("r.ts");
        std::fs::write(&src, parts.concat()).unwrap();
        let s = settings("replace", dir.path(), ENCODE);
        assert_original_kept(&src, &s, "changes picture shape");
    }
}

/// Which of `path`'s subtitle tracks are marked default.
fn subtitle_defaults(path: &Path) -> String {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "s"])
        .args(["-show_entries", "stream_disposition=default"])
        .args(["-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().replace('\n', " ")
}

#[test]
fn mp4_marks_only_the_sources_default_subtitle_tracks() {
    if !setup() {
        return;
    }
    for (first, second, wanted) in [
        ("0", "0", "0 0 "),
        ("0", "default", "0 1 "),
        ("default", "0", "1 0 "),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let srt = dir.path().join("t.srt");
        std::fs::write(&srt, "1\n00:00:01,000 --> 00:00:02,000\nline\n").unwrap();
        let srt = srt.to_string_lossy().into_owned();
        let src = dir.path().join("d.mkv");
        let args = [
            "-i",
            &srt,
            "-i",
            &srt,
            "-map",
            "0:v",
            "-map",
            "1:a",
            "-map",
            "2:s",
            "-map",
            "3:s",
            "-c:v",
            "libx264",
            "-c:a",
            "aac",
            "-c:s",
            "copy",
            "-disposition:s:0",
            first,
            "-disposition:s:1",
            second,
            // Or ffmpeg 4.4 marks the first track default when none is.
            "-default_mode",
            "passthrough",
        ];
        make(&src, VIDEO, &args);
        assert_eq!(subtitle_defaults(&src), wanted);
        let mut s = settings("replace", dir.path(), ENCODE);
        s.compatibility_mode = true;
        let (item, log) = run(&src, &s, false);
        assert_eq!(item.status, QueueItemStatus::Done, "{log}");
        assert_eq!(
            subtitle_defaults(&dir.path().join("d.mp4")),
            wanted,
            "{log}"
        );
    }
}

/// An MP4 that starts ten seconds in, with a text track. The track holds an
/// empty sample from zero up to its first line.
fn make_late_with_text(path: &Path) {
    let plain_part = path.with_file_name("plain.mp4");
    plain(&plain_part);
    let srt = path.with_file_name("late.srt");
    std::fs::write(&srt, "1\n00:00:00,500 --> 00:00:01,000\nline\n").unwrap();
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-i"])
        .arg(&plain_part)
        .arg("-i")
        .arg(&srt)
        .args(["-map", "0", "-map", "1", "-c", "copy", "-c:s", "mov_text"])
        .args(["-output_ts_offset", "10", "-movflags", "+faststart"])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::remove_file(plain_part).unwrap();
    std::fs::remove_file(srt).unwrap();
}

#[test]
fn a_late_mp4_with_a_text_track_is_replaced_and_a_damaged_one_is_not() {
    if !setup() {
        return;
    }
    for threshold in [ENCODE, COPY] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("late.mp4");
        make_late_with_text(&src);
        let (item, log) = run(&src, &settings("replace", dir.path(), threshold), false);
        assert_eq!(item.status, QueueItemStatus::Done, "{log}");

        for damage in [truncate, hole] {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("late.mp4");
            make_late_with_text(&src);
            damage(&src);
            let before = std::fs::read(&src).unwrap();
            let (item, log) = run(&src, &settings("replace", dir.path(), threshold), false);
            assert_ne!(item.status, QueueItemStatus::Done, "{log}");
            assert!(std::fs::read(&src).unwrap() == before, "{log}");
        }
    }
}

fn seconds(path: &Path) -> f64 {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-show_entries",
            "format=duration",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout).trim().parse().unwrap()
}

/// An MPEG-TS of `parts` end to end, each the arguments that make it. The
/// second number is how many video packets are dropped from a part's start.
fn spliced(path: &Path, parts: &[(&str, &[&str], u32)]) {
    let mut whole = Vec::new();
    // Each part's clock runs on from the one before, as a recording's does.
    let mut offset = 0.0;
    for (video, args, drop) in parts {
        let part = path.with_file_name("part.ts");
        let at = format!("{offset:.6}");
        let mut timed = args.to_vec();
        timed.extend(["-shortest", "-output_ts_offset", &at]);
        make(&part, video, &timed);
        if *drop > 0 {
            let cut = path.with_file_name("cut.ts");
            let status = Command::new("ffmpeg")
                .args(["-v", "error", "-y", "-i"])
                .arg(&part)
                // Parts that drop run at 24 pictures a second. The noise filter's
                // `drop` is newer than ffmpeg 4.4.
                .args(["-c", "copy", "-copyinkf", "-output_ts_offset", &at, "-ss"])
                .arg(format!("{:.6}", f64::from(*drop) / 24.0))
                .arg(&cut)
                .status()
                .unwrap();
            assert!(status.success());
            std::fs::rename(cut, &part).unwrap();
        }
        offset += seconds(&part);
        whole.extend(std::fs::read(&part).unwrap());
        std::fs::remove_file(part).unwrap();
    }
    std::fs::write(path, whole).unwrap();
}

/// `s`, converting into a folder of its own and then deleting the original.
fn deleting_source(s: &BatchSettings, folder: &Path) -> BatchSettings {
    let mut s = s.clone();
    s.output_mode = "folder".into();
    s.output_folder = folder.to_string_lossy().into_owned();
    s.delete_source = true;
    s
}

fn assert_original_kept(src: &Path, s: &BatchSettings, why: &str) {
    let before = std::fs::read(src).unwrap();
    let folder = tempfile::tempdir().unwrap();
    for s in [s.clone(), deleting_source(s, folder.path())] {
        let (item, log) = run(src, &s, false);
        assert_eq!(item.status, QueueItemStatus::OriginalKept, "{log}");
        assert!(std::fs::read(src).unwrap() == before, "{log}");
        assert!(log.contains(why), "{log}");
    }
}

/// Deletes the original after converting into a folder, then replaces it.
/// Returns that folder, which holds the first of the two outputs.
fn assert_converted(src: &Path, s: BatchSettings) -> tempfile::TempDir {
    let before = std::fs::read(src).unwrap();
    let folder = tempfile::tempdir().unwrap();
    let (item, log) = run(src, &deleting_source(&s, folder.path()), false);
    assert_eq!(item.status, QueueItemStatus::Done, "{log}");
    assert!(!src.exists(), "{log}");

    std::fs::write(src, &before).unwrap();
    let (item, log) = run(src, &s, false);
    assert_eq!(item.status, QueueItemStatus::Done, "{log}");
    assert!(std::fs::read(src).ok().as_ref() != Some(&before), "{log}");
    folder
}

/// Intra refresh writes no keyframe after the first, so the new size starts on
/// a frame that is not one.
#[test]
fn a_picture_that_changes_size_between_keyframes_keeps_the_original() {
    if !setup() {
        return;
    }
    let args = [
        "-c:v",
        "libx264",
        "-x264-params",
        "intra-refresh=1:repeat-headers=1:keyint=12:bframes=0",
        "-c:a",
        "aac",
    ];
    for [a, b] in [["320x240", "640x360"], ["640x360", "320x240"]] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("r.ts");
        let video = |size| format!("testsrc2=s={size}:r=24:d=4");
        // Twelve dropped: the second part starts on a refresh boundary and
        // decodes without an error.
        spliced(&src, &[(&video(a), &args, 0), (&video(b), &args, 12)]);
        let s = settings("replace", dir.path(), ENCODE);
        assert_original_kept(&src, &s, "changes picture shape");
    }
}

#[test]
fn a_pixel_aspect_that_changes_partway_keeps_the_original() {
    if !setup() {
        return;
    }
    for [a, b] in [["16/15", "64/45"], ["64/45", "16/15"]] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("r.ts");
        let video = "testsrc2=s=720x576:r=25:d=4";
        let (a, b) = (format!("setsar={a}"), format!("setsar={b}"));
        let args = |sar| ["-vf", sar, "-c:v", "mpeg2video", "-c:a", "aac"];
        spliced(&src, &[(video, &args(&a), 0), (video, &args(&b), 0)]);
        let s = settings("replace", dir.path(), ENCODE);
        assert_original_kept(&src, &s, "changes picture shape");
    }
}

/// Six seconds of AC-3 in each of `channels` in turn.
fn changing_audio(path: &Path, channels: &[&str]) {
    let args: Vec<[&str; 6]> = channels
        .iter()
        .map(|n| ["-c:v", "libx264", "-c:a", "ac3", "-ac", n])
        .collect();
    let parts: Vec<(&str, &[&str], u32)> = args.iter().map(|a| (VIDEO, &a[..], 0)).collect();
    spliced(path, &parts);
}

#[test]
fn audio_that_changes_to_more_channels_partway_does_not_keep_the_original() {
    if !setup() {
        return;
    }
    for channels in [&["2", "6", "2"][..], &["2", "6"]] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("r.ts");
        changing_audio(&src, channels);
        let mut s = settings("replace", dir.path(), ENCODE);
        s.audio_encoder = "aac".into();
        assert_converted(&src, s);
    }
}

/// A copy keeps every change, and a transcode that starts with the most
/// channels loses none.
#[test]
fn a_source_that_changes_partway_and_loses_nothing_is_still_replaced() {
    if !setup() {
        return;
    }
    for (channels, encoder) in [(["2", "6", "2"], "auto"), (["6", "2", "6"], "aac")] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("r.ts");
        changing_audio(&src, &channels);
        let mut s = settings("replace", dir.path(), ENCODE);
        s.audio_encoder = encoder.into();
        let (item, log) = run(&src, &s, false);
        assert_eq!(item.status, QueueItemStatus::Done, "{encoder} {log}");
    }
}

/// Six seconds of film starting at `offset`, with text subtitles timed from
/// zero.
fn late_start(path: &Path, offset: &str, cues: &str) {
    let film = path.with_file_name("film.mp4");
    plain(&film);
    let srt = path.with_file_name("cues.srt");
    std::fs::write(&srt, cues).unwrap();
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-itsoffset", offset, "-i"])
        .arg(&film)
        .arg("-i")
        .arg(&srt)
        .args(["-map", "0", "-map", "1", "-c", "copy", "-c:s"])
        .arg(if path.extension().unwrap() == "mp4" {
            "mov_text"
        } else {
            "srt"
        })
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::remove_file(film).unwrap();
    std::fs::remove_file(srt).unwrap();
}

#[test]
fn a_late_starting_film_whose_cues_survive_is_still_replaced() {
    if !setup() {
        return;
    }
    let early = "1\n00:00:00,200 --> 00:00:01,200\nEARLY\n\n";
    let inside = "1\n00:00:12,000 --> 00:00:13,000\nINFILM\n\n";
    for (name, offset, cues) in [("in.mp4", "10", inside), ("early.mkv", "2", early)] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join(name);
        late_start(&src, offset, cues);
        let (item, log) = run(&src, &settings("replace", dir.path(), ENCODE), false);
        assert_eq!(item.status, QueueItemStatus::Done, "{name}\n{log}");
    }
}

/// Six seconds of AAC in each (channels, sample rate) in turn, as broadcasts
/// change it.
fn changing_aac(path: &Path, parts: &[(&str, &str)]) {
    let args: Vec<[&str; 8]> = parts
        .iter()
        .map(|(n, rate)| ["-c:v", "libx264", "-c:a", "aac", "-ac", n, "-ar", rate])
        .collect();
    let parts: Vec<(&str, &[&str], u32)> = args.iter().map(|a| (VIDEO, &a[..], 0)).collect();
    spliced(path, &parts);
}

/// A copy keeps every packet but only the first part's decoder setup.
#[test]
fn copied_aac_that_changes_partway_keeps_the_original() {
    if !setup() {
        return;
    }
    for threshold in [ENCODE, COPY] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("r.ts");
        changing_aac(&src, &[("6", "48000"), ("2", "48000")]);
        let s = settings("replace", dir.path(), threshold);
        assert_original_kept(&src, &s, "the new file does not decode");
    }
}

/// How long the first sound track of `path` plays, and its tone in cycles a
/// second between each pair of seconds.
fn tone(path: &Path, between: &[(f64, f64)]) -> (f64, Vec<f64>) {
    let rate = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "a:0"])
        .args(["-show_entries", "stream=sample_rate", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    let rate: f64 = String::from_utf8_lossy(&rate.stdout)
        .lines()
        .next()
        .and_then(|l| l.trim_end_matches(',').parse().ok())
        .unwrap();
    let out = Command::new("ffmpeg")
        .args(["-v", "quiet", "-i"])
        .arg(path)
        .args(["-map", "0:a:0", "-ac", "1", "-f", "s16le", "-"])
        .output()
        .unwrap();
    let samples: Vec<i16> = out
        .stdout
        .chunks_exact(2)
        .map(|b| i16::from_le_bytes([b[0], b[1]]))
        .collect();
    let tones = between
        .iter()
        .map(|&(from, to)| {
            let part = &samples[(from * rate) as usize..(to * rate) as usize];
            let cycles = part.windows(2).filter(|w| w[0] < 0 && w[1] >= 0).count();
            cycles as f64 / (to - from)
        })
        .collect();
    (samples.len() as f64 / rate, tones)
}

const RATE_CHANGES: &str = "AAC sound changes sample rate partway";

/// ffmpeg times every AAC frame of a transport stream by one rate and moves the
/// picture to fit, so no such recording is removed.
#[test]
fn a_transport_stream_whose_aac_changes_sample_rate_keeps_its_original() {
    if !setup() {
        return;
    }
    for threshold in [ENCODE, COPY] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("r.ts");
        changing_aac(&src, &[("2", "48000"), ("2", "44100")]);
        let s = settings("replace", dir.path(), threshold);
        assert_original_kept(&src, &s, RATE_CHANGES);
        // The new file, saved beside it, keeps the speed of its sound.
        let out = dir.path().join("r.unverified.mkv");
        let (length, tones) = tone(&out, &[(2.0, 4.0), (8.0, 10.0)]);
        assert!((length - 12.0).abs() < 0.5, "{length}");
        assert!(tones.iter().all(|t| (t - 440.0).abs() < 5.0), "{tones:?}");
    }

    // The clock runs on, steps back, starts again or wraps.
    let on: &[(&str, &str)] = &[("24000", "10"), ("48000", "14")];
    let back: &[(&str, &str)] = &[("48000", "0"), ("44100", "3"), ("48000", "6")];
    let restart: &[(&str, &str)] = &[("48000", "1000"), ("44100", "10")];
    // The clock wraps after 95443.7 seconds.
    let wrap: &[(&str, &str)] = &[("48000", "95438"), ("44100", "95442")];
    // ffprobe reads a clock that starts again as a wrap, and the length check
    // then speaks first.
    for (parts, ext, threshold, why) in [
        (on, "mkv", ENCODE, RATE_CHANGES),
        (on, "mp4", COPY, RATE_CHANGES),
        (back, "mkv", ENCODE, RATE_CHANGES),
        (restart, "mp4", COPY, "the output video ends at"),
        (wrap, "mkv", ENCODE, RATE_CHANGES),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("r.ts");
        rate_parts(&src, parts, "0");
        let mut s = settings("replace", dir.path(), threshold);
        s.output_container = ext.to_string();
        assert_original_kept(&src, &s, why);
    }
}

/// HE-AAC is coded at half the rate it decodes to. Joined to AAC-LC it decodes
/// to one rate throughout, and ffmpeg still moves the picture.
#[test]
fn he_aac_joined_to_aac_lc_keeps_its_original() {
    if !setup() {
        return;
    }
    for he_first in [true, false] {
        for threshold in [ENCODE, COPY] {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("r.ts");
            let mut parts = [he_part(dir.path(), "10"), lc_part(dir.path(), "12")];
            if !he_first {
                parts = [lc_part(dir.path(), "10"), he_part(dir.path(), "12")];
            }
            std::fs::write(&src, parts.concat()).unwrap();
            let s = settings("replace", dir.path(), threshold);
            assert_original_kept(&src, &s, RATE_CHANGES);
        }
    }
}

/// HE-AAC throughout decodes to twice its coded rate and changes nothing.
#[test]
fn a_transport_stream_of_he_aac_is_still_replaced() {
    if !setup() {
        return;
    }
    for threshold in [ENCODE, COPY] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("r.ts");
        std::fs::write(&src, he_part(dir.path(), "10")).unwrap();
        assert_converted(&src, settings("replace", dir.path(), threshold));
    }
}

/// Two seconds of picture and of the HE-AAC that fdkaac made from a tone.
fn he_part(dir: &Path, offset: &str) -> Vec<u8> {
    let sound = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/he_aac.aac");
    let part = dir.join("he.ts");
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc2=s=640x360:r=25:d=2")
        .arg("-i")
        .arg(sound)
        .args(["-c:v", "libx264", "-c:a", "copy"])
        .args(["-output_ts_offset", offset])
        .arg(&part)
        .status()
        .unwrap();
    assert!(status.success());
    let bytes = std::fs::read(&part).unwrap();
    std::fs::remove_file(part).unwrap();
    bytes
}

/// Two seconds of picture and AAC-LC at 48 kHz.
fn lc_part(dir: &Path, offset: &str) -> Vec<u8> {
    let part = dir.join("lc.ts");
    converted_from(
        "testsrc2=s=640x360:r=25:d=2",
        &[
            "-f",
            "lavfi",
            "-i",
            "sine=r=48000:d=2",
            "-c:v",
            "libx264",
            "-c:a",
            "aac",
            "-ac",
            "2",
            "-output_ts_offset",
            offset,
        ],
        &part,
    );
    let bytes = std::fs::read(&part).unwrap();
    std::fs::remove_file(part).unwrap();
    bytes
}

/// Joined recordings whose parts each begin a little before the last one ended.
#[test]
fn small_overlaps_between_joined_parts_do_not_keep_the_original() {
    if !setup() {
        return;
    }
    let offsets = ["10", "12.88", "15.76", "18.64", "21.52"];
    let parts: Vec<(&str, &str)> = offsets.iter().map(|o| ("48000", *o)).collect();
    for threshold in [ENCODE, COPY] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("r.ts");
        rate_parts_of(&src, &parts, "0", 3);
        assert_converted(&src, settings("replace", dir.path(), threshold));
    }
}

/// The check after the encode still refuses a copy.
#[test]
fn a_copy_of_aac_that_changes_sample_rate_is_refused() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (src, out) = (dir.path().join("r.ts"), dir.path().join("o.mkv"));
    changing_aac(&src, &[("2", "48000"), ("2", "44100")]);
    // NUT keeps each frame's own header, and is no transport stream.
    let nut = src.with_extension("nut");
    converted(&src, &["-c", "copy"], &nut);
    let src = nut;
    let copy = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-i"])
        .arg(&src)
        .args(["-c", "copy"])
        .arg(&out)
        .status()
        .unwrap();
    assert!(copy.success());
    let sink = Sink::default();
    let control = Control(&sink);
    let check = histv_lib::completeness::Check {
        source: &src,
        output: &out,
        threads: 0,
        low_priority: false,
        webp: None,
        tonemapped: false,
        may_lose_fields: false,
        shows_hidden: false,
        encoded_video: false,
        keeps_times: false,
        rebuilt: false,
        encoded_audio: &[],
        duration_secs: 12.0,
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let why = rt.block_on(histv_lib::completeness::verify(&check, &control, &sink));
    let why = why.unwrap_err();
    assert!(why.contains("the output does not"), "{why}");
}

/// The remux that stands in for a larger encode takes the sound from the
/// source again.
#[test]
fn aac_that_changes_sample_rate_is_encoded_on_the_larger_output_remux() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let made = dir.path().join("r.ts");
    let parts: Vec<[&str; 10]> = ["48000", "44100"]
        .iter()
        .map(|r| {
            [
                "-c:v",
                "mpeg2video",
                "-q:v",
                "31",
                "-c:a",
                "aac",
                "-ac",
                "2",
                "-ar",
                r,
            ]
        })
        .collect();
    let parts: Vec<(&str, &[&str], u32)> = parts.iter().map(|a| (VIDEO, &a[..], 0)).collect();
    spliced(&made, &parts);
    // Named .webm so that its stated bitrate is not corrected from the file, and
    // NUT inside, as a transport stream of this kind is kept.
    let src = dir.path().join("r.webm");
    converted(&made, &["-c", "copy", "-f", "nut"], &src);
    let mut s = settings("replace", dir.path(), 50.0);
    s.output_container = "mkv".to_string();
    let (item, log) = run_as(&src, &s, false, Some(1000.0));
    assert!(log.contains("remuxing"), "{log}");
    assert_eq!(item.status, QueueItemStatus::Done, "{log}");
    let (length, tones) = tone(&dir.path().join("r.mkv"), &[(2.0, 4.0), (8.0, 10.0)]);
    assert!((length - 12.0).abs() < 0.5, "{length}");
    assert!(tones.iter().all(|t| (t - 440.0).abs() < 5.0), "{tones:?}");
}

/// The line says the new file is saved, so it waits for the checks. H.264 with
/// B-frames in AVI would play out of order if copied into MP4.
#[test]
fn a_larger_encode_is_said_to_be_saved_only_once_it_has_passed_the_checks() {
    if !setup() {
        return;
    }
    for spoiled in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("r.avi");
        make(
            &src,
            VIDEO,
            &["-c:v", "libx264", "-bf", "2", "-crf", "40", "-c:a", "ac3"],
        );
        if spoiled {
            hole(&src);
        }
        let mut s = settings("replace", dir.path(), 50.0);
        s.output_container = "mp4".to_string();
        let (item, log) = run_as(&src, &s, false, Some(1000.0));
        let said = log.find("r.avi: Larger encode saved, frames play out of order");
        if spoiled {
            assert_eq!(item.status, QueueItemStatus::OriginalKept, "{log}");
            assert_eq!(said, None, "{log}");
        } else {
            assert_eq!(item.status, QueueItemStatus::Done, "{log}");
            let checked = log.find("Checking the output against");
            assert!(checked.is_some() && said > checked, "{log}");
        }
    }
}

/// Every common audio codec, copied or converted as the defaults have it.
#[test]
fn healthy_audio_codecs_are_still_replaced() {
    if !setup() {
        return;
    }
    for (name, audio) in [
        ("a.mkv", &["ac3", "-ac", "6"][..]),
        ("a.mkv", &["eac3", "-ac", "6"]),
        // ffmpeg 4.4's DTS encoder takes 5.1 only with side speakers.
        (
            "a.mkv",
            &["dca", "-af", "aformat=cl=5.1(side)", "-strict", "-2"],
        ),
        ("a.mkv", &["truehd", "-strict", "-2"]),
        ("a.mkv", &["flac", "-ac", "8"]),
        ("a.mkv", &["libmp3lame"]),
        ("a.mkv", &["libopus", "-ac", "6"]),
        ("a.mkv", &["aac", "-ac", "6"]),
        ("a.ts", &["aac", "-ac", "6"]),
        ("a.ts", &["ac3", "-ac", "6"]),
        ("a.ts", &["eac3"]),
        ("a.ts", &["libmp3lame"]),
        ("a.ts", &["aac", "-ar", "44100"]),
        ("a.avi", &["libmp3lame"]),
        ("a.mp4", &["aac"]),
    ] {
        let mut args = vec!["-c:v", "libx264", "-c:a"];
        args.extend(audio);
        assert_replaced(&format!("{name} {audio:?}"), name, VIDEO, &args, false);
    }
}

/// An MP4 or MKV that states one aspect over a bitstream that changes it.
#[test]
fn a_pixel_aspect_hidden_by_the_containers_keeps_the_original() {
    if !setup() {
        return;
    }
    for name in ["c.mp4", "c.mkv"] {
        for codec in ["libx264", "mpeg2video"] {
            let dir = tempfile::tempdir().unwrap();
            let ts = dir.path().join("r.ts");
            let video = "testsrc2=s=720x576:r=25:d=4";
            let args = |sar| ["-vf", sar, "-c:v", codec, "-c:a", "aac"];
            let (a, b) = (args("setsar=16/15"), args("setsar=64/45"));
            spliced(&ts, &[(video, &a, 0), (video, &b, 0)]);
            let src = dir.path().join(name);
            let status = Command::new("ffmpeg")
                .args(["-v", "error", "-i"])
                .arg(&ts)
                .args(["-c", "copy", "-aspect", "4:3"])
                .arg(&src)
                .status()
                .unwrap();
            assert!(status.success());
            std::fs::remove_file(ts).unwrap();
            let s = settings("replace", dir.path(), ENCODE);
            assert_original_kept(&src, &s, "changes picture shape");
        }
    }
}

/// The check reads the whole file, several times over: it says how far it is.
#[test]
fn the_check_reports_its_progress() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("p.mkv");
    plain(&src);
    let sink = Sink::default();
    let (item, log) = run_into(
        &sink,
        &src,
        &settings("replace", dir.path(), ENCODE),
        false,
        None,
    );
    assert_eq!(item.status, QueueItemStatus::Done, "{log}");
    let seen = sink.checks.lock().unwrap();
    for step in [
        "Reading the original",
        "Checking the original",
        "Checking the original's picture",
        "Decoding the new file",
    ] {
        let percents: Vec<f64> = seen.iter().filter(|c| c.0 == step).map(|c| c.1).collect();
        assert!(percents.len() > 1, "{step}: {seen:?}");
        assert!(percents.windows(2).all(|w| w[0] < w[1]), "{step}: {seen:?}");
        assert!(percents[percents.len() - 1] > 90.0, "{step}: {seen:?}");
    }
}

/// The header gives the first part's depth, and the encode writes it all at
/// that depth.
#[test]
fn a_bit_depth_that_rises_partway_does_not_keep_the_original() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("r.ts");
    let args = |format| ["-c:v", "libx264", "-pix_fmt", format, "-c:a", "aac"];
    let (a, b) = (args("yuv420p"), args("yuv420p10le"));
    spliced(&src, &[(VIDEO, &a, 0), (VIDEO, &b, 0)]);
    assert_converted(&src, settings("replace", dir.path(), ENCODE));
}

#[test]
fn the_same_shape_in_another_size_does_not_keep_the_original() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("r.ts");
    let args = ["-c:v", "libx264", "-c:a", "aac"];
    let video = |size| format!("testsrc2=s={size}:r=24:d=4");
    spliced(
        &src,
        &[(&video("320x240"), &args, 0), (&video("640x480"), &args, 0)],
    );
    assert_converted(&src, settings("replace", dir.path(), ENCODE));
}

#[test]
fn fewer_channels_do_not_keep_the_original() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("s.mkv");
    make(
        &src,
        VIDEO,
        &["-c:v", "libx264", "-c:a", "flac", "-ac", "8"],
    );
    assert_converted(&src, mp4_settings("replace", dir.path(), ENCODE));
}

/// A transport stream whose header already states the later channel count: the
/// encode still starts from the first.
#[test]
fn channels_the_first_frame_lacks_do_not_keep_the_original() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("r.ts");
    let args = |n| ["-c:v", "libx264", "-c:a", "ac3", "-ac", n];
    let (two, six) = (args("2"), args("6"));
    let part = |d| format!("testsrc2=s=320x240:r=24:d={d}");
    spliced(&src, &[(&part("0.5"), &two, 0), (&part("8"), &six, 0)]);
    let mut s = settings("replace", dir.path(), ENCODE);
    s.audio_encoder = "aac".into();
    assert_converted(&src, s);
}

/// AC-3 and E-AC-3 hold 5.1. Left to choose, ffmpeg 6.1 writes 5.0 of anything
/// wider, and the bass channel is gone.
#[test]
fn more_than_six_channels_keep_the_bass_channel() {
    if !setup() {
        return;
    }
    for layout in ["7.1", "6.1", "7.1(wide)"] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("s.mkv");
        let sound = format!("aformat=cl={layout}");
        let args = ["-c:v", "libx264", "-c:a", "flac", "-af", &sound];
        make(&src, VIDEO, &args);
        let s = mp4_settings("replace", dir.path(), ENCODE);
        assert_converted(&src, s);
        let out = Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "a", "-show_entries"])
            .args(["stream=channels,channel_layout", "-of", "csv=p=0"])
            .arg(src.with_extension("mp4"))
            .output()
            .unwrap();
        let written = String::from_utf8_lossy(&out.stdout);
        let written = written.trim().trim_end_matches(',');
        assert_eq!(written, "6,5.1(side)", "{layout}");
    }
}

/// Every packet is there, on time, and the pictures in them cannot be read.
#[test]
fn a_new_file_whose_picture_does_not_decode_keeps_the_original() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (src, out) = (dir.path().join("a.mp4"), dir.path().join("o.mp4"));
    plain(&src);
    std::fs::copy(&src, &out).unwrap();
    packet_hole(&out, "v:0");
    let sink = Sink::default();
    let control = Control(&sink);
    let check = histv_lib::completeness::Check {
        source: &src,
        output: &out,
        threads: 0,
        low_priority: false,
        webp: None,
        tonemapped: false,
        may_lose_fields: false,
        shows_hidden: false,
        encoded_video: false,
        keeps_times: false,
        rebuilt: false,
        encoded_audio: &[],
        duration_secs: 6.0,
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    let why = rt.block_on(histv_lib::completeness::verify(&check, &control, &sink));
    let why = why.unwrap_err();
    assert!(why.contains("does not decode"), "{why}");
}

/// Each subtitle line of `path` as seconds from the film's start to where it
/// appears and leaves.
fn lines_on_film(path: &Path) -> Vec<(f64, f64)> {
    let entries = |select: &str, entries: &str| {
        let out = Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", select, "-of", "csv=p=0"])
            .args(["-show_entries", entries])
            .arg(path)
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stdout).into_owned()
    };
    // The last packet of a track may have no length.
    let number = |v: &str| v.trim().parse::<f64>().ok();
    let film = entries("a:0", "stream=start_time");
    let film = film.lines().next().unwrap().trim_end_matches(',');
    let film = number(film).unwrap();
    entries("s:0", "packet=pts_time,duration_time,size")
        .lines()
        .filter_map(|l| {
            let mut fields = l.split(',');
            let (at, length) = (number(fields.next()?)?, number(fields.next()?)?);
            // Two bytes is MP4's empty sample.
            (number(fields.next()?)? > 2.0).then_some((at - film, at - film + length))
        })
        .collect()
}

#[test]
fn timed_text_keeps_its_time_where_the_first_line_is_before_the_film() {
    if !setup() {
        return;
    }
    let (early, straddle) = ("00:00:02,400", "00:00:04,000");
    for (offset, first, until) in [
        ("2", "00:00:00,200", "00:00:01,200"),
        ("2", "00:00:01,000", straddle),
        ("2", "00:00:01,600", early),
        ("2", "00:00:01,900", early),
        ("10", "00:00:03,000", "00:00:04,000"),
    ] {
        let later = if offset == "10" { 12 } else { 5 };
        let cues = format!(
            "1\n{first} --> {until}\nEARLY\n\n\
             2\n00:00:{later:02},000 --> 00:00:{:02},000\nINFILM\n\n",
            later + 1
        );
        for threshold in [ENCODE, COPY] {
            let dir = tempfile::tempdir().unwrap();
            let src = dir.path().join("l.mp4");
            late_start(&src, offset, &cues);
            let before = lines_on_film(&src);
            let bytes = std::fs::read(&src).unwrap();
            let s = settings("replace", dir.path(), threshold);
            let (_, log) = run(&src, &s, false);
            assert!(std::fs::read(&src).unwrap() != bytes, "{first}: {log}");
            let after = lines_on_film(&src);
            assert_eq!(after.len(), before.len(), "{first}: {after:?}");
            for (a, b) in before.iter().zip(&after) {
                let off = (a.0 - b.0).abs().max((a.1 - b.1).abs());
                assert!(off < 0.1, "{first}: {before:?} became {after:?}");
            }
        }
    }
}

/// An MP4 cut without re-encoding hides what comes before the cut, which an
/// encode leaves out.
#[test]
fn a_cut_file_with_a_long_hidden_lead_in_is_replaced() {
    if !common::require_ffmpeg() {
        return common::skipped("ffmpeg not found");
    }
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let whole = dir.path().join("whole.mp4");
    let src = dir.path().join("film.mp4");
    let run = |args: &[&str]| {
        let done = std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-y"])
            .args(args)
            .status()
            .unwrap();
        assert!(done.success(), "{args:?}");
    };
    #[rustfmt::skip]
    run(&[
        "-f", "lavfi", "-i", "testsrc=size=320x240:rate=25:d=20",
        "-f", "lavfi", "-i", "sine=d=20", "-c:v", "libx264", "-crf", "4",
        "-g", "125", "-bf", "0", "-c:a", "aac", whole.to_str().unwrap(),
    ]);
    let from = whole.to_str().unwrap();
    run(&[
        "-ss",
        "6.9",
        "-i",
        from,
        "-c",
        "copy",
        src.to_str().unwrap(),
    ]);
    std::fs::remove_file(&whole).unwrap();
    let before = std::fs::read(&src).unwrap();
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_histv-cli"))
        .args(["--overwrite", "yes"])
        .args(["--output-mode", "replace", "--container", "mp4"])
        .args(["-e", "libx265", "-b", "0.05", "--audio-cap", "64"])
        .arg(&src)
        .env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path())
        .current_dir(home.path())
        .output()
        .unwrap();
    let log = String::from_utf8_lossy(&out.stderr);
    assert!(std::fs::read(&src).unwrap() != before, "{log}");
}

/// What the check says of `output` as the conversion of `source`, its sound
/// encoded and its picture copied.
fn checked(source: &Path, output: &Path) -> Result<(), String> {
    checked_as(source, output, false, false)
}

/// `checked`, of an output whose video was encoded.
fn checked_encode(source: &Path, output: &Path) -> Result<(), String> {
    checked_as(source, output, true, false)
}

/// `checked_encode`, of an encode that was to keep every picture's time.
fn checked_times(source: &Path, output: &Path) -> Result<(), String> {
    checked_as(source, output, true, true)
}

fn checked_as(
    source: &Path,
    output: &Path,
    encoded_video: bool,
    keeps_times: bool,
) -> Result<(), String> {
    let sink = Sink::default();
    let control = Control(&sink);
    let check = histv_lib::completeness::Check {
        shows_hidden: false,
        source,
        output,
        threads: 0,
        low_priority: false,
        webp: None,
        tonemapped: false,
        may_lose_fields: false,
        encoded_video,
        keeps_times,
        rebuilt: false,
        encoded_audio: &[0],
        duration_secs: 12.0,
    };
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(histv_lib::completeness::verify(&check, &control, &sink))
}

/// Convert `source` with `args`, without HISTV.
fn converted(source: &Path, args: &[&str], out: &Path) {
    let done = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-i"])
        .arg(source)
        .args(args)
        .arg(out)
        .status()
        .unwrap();
    assert!(done.success(), "{}", out.display());
}

/// Four seconds of AAC at each of `rates`, in one transport stream.
fn rate_change(path: &Path, rates: [&str; 2]) {
    // From ten seconds, so that sound ahead of the picture moves neither part.
    rate_parts(path, &[(rates[0], "10"), (rates[1], "14")], "0");
}

/// Four seconds for each sample rate and the second its clock starts at.
fn rate_parts(path: &Path, parts: &[(&str, &str)], late: &str) {
    rate_parts_of(path, parts, late, 4);
}

fn rate_parts_of(path: &Path, parts: &[(&str, &str)], late: &str, secs: u32) {
    let mut whole = Vec::new();
    for (rate, offset) in parts {
        let part = path.with_file_name("part.ts");
        let status = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg(format!("testsrc2=s=640x360:r=25:d={secs}"))
            .args(["-itsoffset", late, "-f", "lavfi", "-i"])
            .arg(format!("sine=d={secs}"))
            .args(["-c:v", "libx264"])
            .args(["-c:a", "aac", "-ac", "2", "-ar", rate])
            .args(["-output_ts_offset", offset])
            .arg(&part)
            .status()
            .unwrap();
        assert!(status.success());
        whole.extend(std::fs::read(&part).unwrap());
        std::fs::remove_file(part).unwrap();
    }
    std::fs::write(path, whole).unwrap();
}

/// The transport stream `ts`, H.264 and AAC, as a program stream. ffmpeg's own
/// program stream muxer takes no AAC.
fn program_stream(ts: &Path, path: &Path) {
    let mut pes: Vec<(u8, Vec<u8>)> = Vec::new();
    for packet in std::fs::read(ts).unwrap().chunks(188) {
        let id = match u16::from_be_bytes([packet[1] & 31, packet[2]]) {
            0x100 => 0xe0,
            0x101 => 0xc0,
            _ => continue,
        };
        let adaptation = packet[3] & 0x20 != 0;
        let payload = &packet[4 + usize::from(adaptation) * (1 + usize::from(packet[4]))..];
        if packet[1] & 0x40 != 0 {
            pes.push((id, payload.to_vec()));
        } else if let Some(last) = pes.iter_mut().rev().find(|p| p.0 == id) {
            last.1.extend(payload);
        }
    }
    let mut out = Vec::new();
    let mut packs = Vec::new();
    for (n, (id, packet)) in pes.iter().enumerate() {
        let length = usize::from(u16::from_be_bytes([packet[4], packet[5]]));
        let end = if length > 0 { 6 + length } else { packet.len() };
        let header = &packet[6..9 + usize::from(packet[8])];
        let payload = &packet[9 + usize::from(packet[8])..end];
        // The pack's clock: a tenth of a second before the packet's own time.
        let stamp = if packet[7] >> 6 == 3 { 14 } else { 9 };
        let t = packet[stamp..stamp + 5]
            .iter()
            .map(|&b| u64::from(b))
            .collect::<Vec<_>>();
        let t = (t[0] >> 1 & 7) << 30 | t[1] << 22 | (t[2] >> 1) << 15 | t[3] << 7 | t[4] >> 1;
        let t = t.saturating_sub(9000);
        let scr: u64 = 0x44 << 40
            | (t >> 30 & 7) << 43
            | (t >> 15 & 0x7fff) << 27
            | 1 << 26
            | (t & 0x7fff) << 11
            | 1 << 10
            | 1;
        packs.push(out.len());
        out.extend([0, 0, 1, 0xba]);
        out.extend(&scr.to_be_bytes()[2..]);
        out.extend([0x01, 0x89, 0xc3, 0xf8]);
        // The stream map, which names H.264 and AAC.
        if n % 20 == 0 {
            out.extend([0, 0, 1, 0xbc, 0, 18, 0xe1, 0xff, 0, 0, 0, 8]);
            out.extend([0x1b, 0xe0, 0, 0, 0x0f, 0xc0, 0, 0, 0, 0, 0, 0]);
        }
        for (i, part) in payload.chunks(2000).enumerate() {
            let header = if i == 0 { header } else { &[0x80, 0, 0] };
            out.extend([0, 0, 1, *id]);
            out.extend(
                u16::try_from(header.len() + part.len())
                    .unwrap()
                    .to_be_bytes(),
            );
            out.extend(header);
            out.extend(part);
        }
    }
    out.extend([0, 0, 1, 0xb9]);
    start_tail_in_padding(&mut out, &packs);
    std::fs::write(path, out).unwrap();
}

/// ffprobe takes a program stream's length from the times in its last 250000
/// bytes. A tail that starts inside AAC can read sound as a packet header and
/// report hours, so padding is put where the tail of `out` starts.
fn start_tail_in_padding(out: &mut Vec<u8>, packs: &[usize]) {
    let Some(start) = out.len().checked_sub(250_000) else {
        return;
    };
    let at = *packs.iter().find(|&&pack| pack > start).unwrap();
    // The tail then starts 16 bytes into the filler.
    let filler = u16::try_from(at - start + 16).unwrap();
    let mut padding = vec![0, 0, 1, 0xbe];
    padding.extend(filler.to_be_bytes());
    padding.resize(6 + usize::from(filler), 0xff);
    out.splice(at..at, padding);
}

/// A program stream, as .mpg and .vob are, holds AAC as a transport stream does.
#[test]
fn a_program_stream_is_kept_only_where_its_aac_changes_sample_rate() {
    if !setup() {
        return;
    }
    for ext in ["mpg", "vob"] {
        for (rates, changes) in [(["48000", "24000"], true), (["48000", "48000"], false)] {
            let dir = tempfile::tempdir().unwrap();
            let ts = dir.path().join("r.ts");
            changing_aac(&ts, &[("2", rates[0]), ("2", rates[1])]);
            let src = dir.path().join("r").with_extension(ext);
            program_stream(&ts, &src);
            let read = seconds(&src);
            assert!(
                (11.0..14.0).contains(&read),
                "fixture {ext} {rates:?}: ffprobe reads {read} s for 12 s of film"
            );
            std::fs::remove_file(ts).unwrap();
            let s = settings("replace", dir.path(), ENCODE);
            if changes {
                assert_original_kept(&src, &s, RATE_CHANGES);
            } else {
                assert_converted(&src, s);
            }
        }
    }
}

/// Where the clock jumps, pictures are counted.
#[test]
fn pictures_lost_where_the_clock_jumps_keep_the_original() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("r.ts");
    rate_parts(&src, &[("48000", "0"), ("48000", "3")], "0");
    for ext in ["mkv", "mp4"] {
        let whole = dir.path().join("whole").with_extension(ext);
        let args = ["-c:v", "libx264", "-bf", "0", "-c:a", "aac"];
        converted(&src, &args, &whole);
        assert_eq!(checked(&src, &whole), Ok(()), "{ext}");
        let short = dir.path().join("short").with_extension(ext);
        let args = [
            "-vf",
            "select='not(between(n,40,54))'",
            "-c:v",
            "libx264",
            "-bf",
            "0",
            "-c:a",
            "aac",
            // Or a constant rate fills the hole with repeats.
            "-vsync",
            "vfr",
        ];
        converted(&src, &args, &short);
        let refused = checked(&src, &short);
        assert!(
            refused.as_ref().is_err_and(|e| e.contains("pictures")),
            "{ext}: {refused:?}"
        );
    }
}

/// ffmpeg leaves a hole in an FLV's clock as it is, so the new file has it too.
#[test]
fn a_hole_in_an_flv_does_not_keep_the_original() {
    if !setup() {
        return;
    }
    for threshold in [ENCODE, COPY] {
        let dir = tempfile::tempdir().unwrap();
        let whole = dir.path().join("whole.flv");
        make(
            &whole,
            VIDEO,
            &["-c:v", "libx264", "-bf", "0", "-c:a", "aac"],
        );
        let src = dir.path().join("h.flv");
        // A minute later from 3 s on, in FLV's milliseconds. ffmpeg 4.4 splits at commas.
        let later = "setts=ts=TS+60000*(1+(TS-2999.5)/abs(TS-2999.5))/2";
        converted(
            &whole,
            &["-c", "copy", "-bsf:v", later, "-bsf:a", later],
            &src,
        );
        std::fs::remove_file(whole).unwrap();
        assert_converted(&src, settings("replace", dir.path(), threshold));
    }
}

/// A screen recording: two seconds at 60 pictures a second, then four a second,
/// in a file whose H.264 states 30.
fn variable_rate(path: &Path) {
    let raw = path.with_file_name("raw.h264");
    let video = "testsrc2=s=320x240:r=30:d=4.54";
    converted_from(video, &["-c:v", "libx264", "-bf", "0"], &raw);
    let cfr = path.with_file_name("cfr.mp4");
    let timescale = ["-video_track_timescale", "90000"];
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-r", "30", "-i"])
        .arg(&raw)
        .args(["-c:v", "copy"])
        .args(timescale)
        .arg(&cfr)
        .status()
        .unwrap();
    assert!(status.success());
    // 1500 ticks a picture, 22500 from the 120th. No commas, for ffmpeg 4.4.
    let times = "setts=ts=N*1500+(N-120+abs(N-120))*10500";
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-i"])
        .arg(&cfr)
        .args(["-c:v", "copy", "-bsf:v", times])
        .args(timescale)
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::remove_file(raw).unwrap();
    std::fs::remove_file(cfr).unwrap();
}

/// When each picture of `path` is shown, from the first.
fn picture_times(path: &Path) -> Vec<f64> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-show_entries", "packet=pts_time", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout).into_owned();
    let mut times: Vec<f64> = text
        .lines()
        .filter_map(|l| l.trim_end_matches(',').parse().ok())
        .collect();
    times.sort_by(f64::total_cmp);
    times.iter().map(|t| t - times[0]).collect()
}

/// ffmpeg places the pictures on a grid of one rate, and drops those of a
/// variable rate that fall between.
#[test]
fn an_encode_keeps_every_picture_of_a_variable_rate_video() {
    if !setup() {
        return;
    }
    for ext in ["mkv", "mp4"] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("v.mp4");
        variable_rate(&src);
        let had = picture_times(&src);
        assert_eq!(had.len(), 137);
        let mut s = settings("replace", dir.path(), ENCODE);
        s.output_container = ext.to_string();
        let folder = assert_converted(&src, s);
        let made = picture_times(&folder.path().join("v").with_extension(ext));
        assert_eq!(made.len(), had.len(), "{ext}");
        let off = had.iter().zip(&made).map(|(a, b)| (a - b).abs());
        assert!(off.fold(0.0, f64::max) < 0.005, "{ext}: {made:?}");
    }
}

/// The command for a constant rate is the one it was.
#[test]
fn a_constant_rate_video_is_given_no_other_timing() {
    if !setup() {
        return;
    }
    for name in ["c.mp4", "c.mkv", "c.ts"] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join(name);
        plain(&src);
        let (item, log) = run(&src, &settings("replace", dir.path(), ENCODE), false);
        assert_eq!(item.status, QueueItemStatus::Done, "{log}");
        assert!(!log.contains("-enc_time_base"), "{log}");
    }
}

/// Pictures dropped here and there leave the length and the longest gap as they
/// were.
#[test]
fn an_encode_that_drops_pictures_keeps_the_original() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("p.mp4");
    plain(&src);
    let short = dir.path().join("o.mkv");
    let args = [
        "-vf",
        "select='mod(n,4)'",
        "-vsync",
        "vfr",
        "-c:v",
        "libx264",
    ];
    converted(&src, &[&args[..], &["-c:a", "aac"]].concat(), &short);
    let refused = checked_encode(&src, &short);
    assert_eq!(refused, Err("video has 108 pictures (original 144)".into()));
}

/// A picture moved by 50 ms leaves the count, the length and the longest gap
/// as they were.
#[test]
fn an_encode_that_moves_a_picture_keeps_the_original() {
    if !setup() {
        return;
    }
    let moved = "settb=1/90000,setpts='PTS+if(eq(N,130),0.05/TB,0)'";
    for ext in ["mkv", "mp4"] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("v.mp4");
        variable_rate(&src);
        let encode = ["-vsync", "vfr", "-enc_time_base:v", "1/90000"];
        let encode = [&encode[..], &["-c:v", "libx264", "-bf", "0", "-c:a", "aac"]].concat();
        let kept = dir.path().join("kept").with_extension(ext);
        converted(&src, &encode, &kept);
        assert_eq!(checked_times(&src, &kept), Ok(()), "{ext}");
        let off = dir.path().join("off").with_extension(ext);
        converted(&src, &[&encode[..], &["-vf", moved]].concat(), &off);
        assert_eq!(checked_encode(&src, &off), Ok(()), "{ext}");
        let refused = "a picture is shown at 4.550 s (original 4.500 s)";
        assert_eq!(checked_times(&src, &off), Err(refused.into()), "{ext}");
    }
}

/// Four seconds of MPEG-4 in AVI with three not-coded pictures together, twice,
/// as Xvid writes a still scene: each says to show the one before again.
fn not_coded(path: &Path) {
    not_coded_and_ending_on(path, 0);
}

/// The same, then `ending` more not-coded pictures at the end.
fn not_coded_and_ending_on(path: &Path, ending: usize) {
    let raw = path.with_file_name("raw.m4v");
    converted_from(
        VIDEO,
        &["-c:v", "mpeg4", "-bf", "0", "-g", "12", "-f", "m4v"],
        &raw,
    );
    let data = std::fs::read(&raw).unwrap();
    let pictures = data
        .windows(4)
        .enumerate()
        .filter(|(_, w)| *w == [0, 0, 1, 0xB6]);
    let mut out = Vec::new();
    let mut taken = 0;
    for (n, (at, _)) in pictures.enumerate() {
        if n != 30 && n != 60 {
            continue;
        }
        out.extend(&data[taken..at]);
        taken = at;
        // A P-picture at the next tick of 24, marked not coded.
        let header: u16 = 0b0101_0000_0100_1111 | ((n % 24) as u16) << 7;
        for _ in 0..3 {
            out.extend([0, 0, 1, 0xB6]);
            out.extend(header.to_be_bytes());
        }
    }
    out.extend(&data[taken..]);
    for _ in 0..ending {
        out.extend([0, 0, 1, 0xB6]);
        out.extend(0b0101_0000_0100_1111u16.to_be_bytes());
    }
    std::fs::write(&raw, out).unwrap();
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-r", "24", "-i"])
        .arg(&raw)
        .args(["-c", "copy"])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success());
    std::fs::remove_file(raw).unwrap();
}

fn converted_from(video: &str, args: &[&str], out: &Path) {
    let done = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i", video])
        .args(args)
        .arg(out)
        .status()
        .unwrap();
    assert!(done.success(), "{}", out.display());
}

/// A not-coded picture gives the decoder nothing to pass on, so an encode has a
/// gap where it was. That is the source's own picture, held.
#[test]
fn not_coded_pictures_do_not_keep_the_original_and_other_gaps_still_do() {
    if !setup() {
        return;
    }
    for ext in ["mkv", "mp4"] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("n.avi");
        not_coded(&src);
        let mut s = settings("replace", dir.path(), ENCODE);
        s.output_container = ext.to_string();
        assert_converted(&src, s);
    }
    let dir = tempfile::tempdir().unwrap();
    let (src, out) = (dir.path().join("n.avi"), dir.path().join("o.mkv"));
    not_coded(&src);
    let args = [
        "-vf",
        "select='not(between(n,70,77))'",
        "-c:v",
        "libx264",
        "-vsync",
        "vfr",
    ];
    converted(&src, &args, &out);
    let refused = checked(&src, &out);
    assert!(
        refused.as_ref().is_err_and(|e| e.contains("gap between")),
        "{refused:?}"
    );
}

/// A film that ends on a still picture: the decoder gives its last picture at
/// the very end.
#[test]
fn a_still_ending_of_not_coded_pictures_does_not_keep_the_original() {
    if !setup() {
        return;
    }
    let version = Command::new("ffmpeg").arg("-version").output().unwrap();
    // An encode from ffmpeg 4 ends at its last coded picture, and the length
    // check keeps the original.
    let ffmpeg4 = version.stdout.starts_with(b"ffmpeg version 4.");
    for ext in ["mkv", "mp4"] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("n.avi");
        not_coded_and_ending_on(&src, 24);
        let mut s = settings("replace", dir.path(), ENCODE);
        s.output_container = ext.to_string();
        if ffmpeg4 {
            assert_original_kept(&src, &s, "the output video ends at");
        } else {
            assert_converted(&src, s);
        }
    }
}

/// The same ends and every second of sound, with the picture frozen partway or
/// starting late.
#[test]
fn a_picture_that_freezes_or_starts_late_keeps_the_original() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("r.mkv");
    make(&src, VIDEO, &["-c:v", "libx264", "-c:a", "aac"]);
    for (name, filter, why) in [
        // Three tenths of a second without a new picture.
        (
            "freeze",
            "select='not(between(t,3,3.3))'",
            "gap between pictures",
        ),
        ("late", "select='gte(t,1)'", "video is "),
    ] {
        let out = dir.path().join(name).with_extension("mkv");
        let args = ["-vf", filter, "-c:v", "libx264", "-c:a", "copy"];
        converted(&src, &args, &out);
        let refused = checked(&src, &out);
        assert!(
            refused.as_ref().is_err_and(|e| e.contains(why)),
            "{name}: {refused:?}"
        );
    }
}

/// A recording whose clock starts again, and pictures held for uneven times.
#[test]
fn uneven_and_restarting_picture_times_are_not_refused() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let restart = dir.path().join("restart.ts");
    let part: [&str; 4] = ["-c:v", "libx264", "-c:a", "aac"];
    make(&restart, VIDEO, &part);
    let twice = std::fs::read(&restart).unwrap().repeat(2);
    std::fs::write(&restart, twice).unwrap();
    let uneven = dir.path().join("uneven.mkv");
    let args = [
        "-vf",
        "setpts='(N+floor(N/7)*9)/24/TB'",
        "-c:v",
        "libx264",
        "-c:a",
        "aac",
    ];
    make(&uneven, VIDEO, &args);
    for src in [restart, uneven] {
        for ext in ["mkv", "mp4"] {
            let out = src.with_extension(format!("out.{ext}"));
            converted(&src, &["-c:v", "libx264", "-c:a", "aac"], &out);
            assert_eq!(checked(&src, &out), Ok(()), "{} {ext}", src.display());
        }
    }
}

/// Sound dropped from inside the track leaves it as long as before.
#[test]
fn sound_lost_from_aac_that_changes_sample_rate_keeps_the_original() {
    if !setup() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (src, out) = (dir.path().join("r.ts"), dir.path().join("o.mkv"));
    rate_change(&src, ["48000", "44100"]);
    let nut = src.with_extension("nut");
    converted(&src, &["-c", "copy"], &nut);
    let src = nut;
    let args = [
        "-map",
        "0:v",
        "-map",
        "0:a",
        "-c:v",
        "copy",
        "-af",
        "aselect='not(between(t,2,3.5))'",
        "-c:a",
        "aac",
        "-ar",
        "48000",
    ];
    converted(&src, &args, &out);
    let refused = checked(&src, &out);
    assert!(
        refused.as_ref().is_err_and(|e| e.contains("sound is ")),
        "{refused:?}"
    );
}

/// An MP4 header names one HDR curve, whatever each picture says after it.
#[test]
fn an_mp4_copy_of_a_recording_that_changes_hdr_curve_keeps_the_original() {
    if !setup() {
        return;
    }
    let part = |transfer: &str, primaries: &str, matrix: &str| {
        let label = format!("setparams=color_primaries={primaries}:color_trc={transfer}:colorspace={matrix},format=yuv420p10le");
        let x265 = format!("log-level=error:repeat-headers=1:colorprim={primaries}:transfer={transfer}:colormatrix={matrix}");
        [
            "-vf".to_string(),
            label,
            "-c:v".into(),
            "libx265".into(),
            "-x265-params".into(),
            x265,
            "-c:a".into(),
            "aac".into(),
        ]
    };
    let sdr = part("bt709", "bt709", "bt709");
    let pq = part("smpte2084", "bt2020", "bt2020nc");
    let hlg = part("arib-std-b67", "bt2020", "bt2020nc");
    for parts in [[&pq, &sdr], [&sdr, &pq], [&sdr, &hlg]] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("r.ts");
        let args: Vec<Vec<&str>> = parts
            .iter()
            .map(|p| p.iter().map(String::as_str).collect())
            .collect();
        let parts: Vec<(&str, &[&str], u32)> = args.iter().map(|a| (VIDEO, &a[..], 0)).collect();
        spliced(&src, &parts);
        let mut s = settings("replace", dir.path(), COPY);
        s.output_container = "mp4".to_string();
        assert_original_kept(&src, &s, "changes HDR curve partway");
    }
}
