//! End-to-end output safety: run the real encode loop against a stub ffmpeg
//! and check what is left on disk.
//!
//! The stub handles any command whose arguments contain `STUBSRC` (our test
//! sources) and passes everything else (capability checks) to the system
//! ffmpeg. For an encode it writes `ENCODED:<input path>` to the output; with
//! `HWFAIL` in the input name the NVENC encode instead writes `partial` and
//! exits 1.
//!
//! Each file under tests/ is its own process, so `ffmpeg::init` and
//! `HISTV_TMP` are set once here without affecting other tests.

#![cfg(unix)]

use histv_lib::encoder::{
    run_encode_loop, run_encode_loop_with_remote_output, BatchSettings, EncoderInfo,
};
use histv_lib::events::{BatchControl, EventSink};
use histv_lib::probe::ProbeResult;
use histv_lib::queue::{AudioStreamInfo, QueueItem, QueueItemStatus};
use histv_lib::staging::WaveItem;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once};

mod common;

static SETUP: Once = Once::new();

/// Install the stub ffmpeg and a private staging dir, once per process.
fn setup() {
    SETUP.call_once(|| {
        // Cargo's scratch folder for integration tests (inside target/),
        // emptied at the start of each run so nothing piles up.
        let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("output-safety");
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let real = which("ffmpeg").unwrap_or_else(|| PathBuf::from("/bin/false"));
        let script = format!(
            r#"#!/bin/sh
case "$*" in *STUBSRC*) ;; *) exec "{real}" "$@" ;; esac
in=""; prev=""; last=""
for a in "$@"; do [ "$prev" = "-i" ] && in="$a"; prev="$a"; last="$a"; done
# The completeness check's decode of the source.
[ "$last" = - ] && exit 0
case "$in" in *HWFAIL*) case "$*" in *nvenc*) printf partial > "$last"; exit 1 ;; esac ;; esac
case "$in" in *ENCFAIL*) printf partial > "$last"; exit 1 ;; esac
{{ printf 'ENCODED:'; cat "$in"; }} > "$last"
exit 0
"#,
            real = real.display()
        );
        let stub = bin.join("ffmpeg");
        std::fs::write(&stub, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
        common::write_stub_ffprobe(&bin);
        std::env::set_var("HISTV_TMP", root.join("staging"));
        histv_lib::ffmpeg::init(Some(&bin), None, &Sink::default());
    });
}

fn which(name: &str) -> Option<PathBuf> {
    std::env::var_os("PATH").and_then(|paths| {
        std::env::split_paths(&paths)
            .map(|d| d.join(name))
            .find(|p| p.is_file())
    })
}

#[derive(Default)]
struct Sink {
    logs: Mutex<Vec<String>>,
}

impl EventSink for Sink {
    fn log(&self, m: &str) {
        self.logs.lock().unwrap().push(m.to_string());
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
}

#[derive(Default)]
struct Control {
    fallback_offered: AtomicBool,
    /// Answer to every overwrite prompt; `None` answers "yes".
    answer: Option<&'static str>,
    decline_fallback: bool,
    delete_unticked: bool,
    cancelled: bool,
}

impl BatchControl for Control {
    fn should_cancel_current(&self) -> bool {
        false
    }
    fn should_cancel_all(&self) -> bool {
        self.cancelled
    }
    fn is_paused(&self) -> bool {
        false
    }
    fn clear_cancel_current(&self) {}
    fn delete_source_allowed(&self) -> bool {
        !self.delete_unticked
    }
    fn overwrite_always(&self) -> bool {
        false
    }
    fn set_overwrite_always(&self) {}
    fn overwrite_prompt(&self, _: &str) -> String {
        self.answer.unwrap_or("yes").to_string()
    }
    fn hw_fallback_offered(&self) -> bool {
        self.fallback_offered.load(Ordering::SeqCst)
    }
    fn set_hw_fallback_offered(&self) {
        self.fallback_offered.store(true, Ordering::SeqCst)
    }
    fn fallback_prompt(&self, _: &str) -> String {
        if self.decline_fallback { "no" } else { "yes" }.to_string()
    }
}

fn settings(mode: &str, out: &Path, encoder: &str, family: &str) -> BatchSettings {
    BatchSettings {
        compatibility_mode: false,
        preserve_av1: false,
        precision_mode: false,
        output_folder: out.to_string_lossy().into_owned(),
        output_mode: mode.to_string(),
        threshold: 4.0,
        qp_i: 20,
        qp_p: 22,
        crf_val: 20,
        rate_control_mode: "QP".to_string(),
        pix_fmt: "yuv420p".to_string(),
        delete_source: false,
        save_log: false,
        post_command: None,
        peak_multiplier: 1.5,
        threads: 0,
        low_priority: false,
        force_local: false,
        full_colour: String::new(),
        interlaced: String::new(),
        video_encoder: encoder.to_string(),
        codec_family: family.to_string(),
        audio_encoder: "auto".to_string(),
        audio_cap: 640,
        output_container: "mkv".to_string(),
        choice: Default::default(),
        fault: None,
    }
}

fn encoders() -> Vec<EncoderInfo> {
    vec![
        EncoderInfo {
            name: "libx264".into(),
            codec_family: "h264".into(),
            is_hardware: false,
            pads_sizes: false,
        },
        EncoderInfo {
            name: "h264_nvenc".into(),
            codec_family: "h264".into(),
            is_hardware: true,
            pads_sizes: false,
        },
    ]
}

/// A source file (1000 bytes of filler) and its queue item, probed as a
/// 40 Mbps H.264 file so the decision is always a re-encode.
fn source(path: &Path) -> QueueItem {
    std::fs::write(path, vec![b's'; 1000]).unwrap();
    QueueItem {
        full_path: path.to_string_lossy().into_owned(),
        file_name: path.file_name().unwrap().to_string_lossy().into_owned(),
        base_name: path.file_stem().unwrap().to_string_lossy().into_owned(),
        status: QueueItemStatus::Pending,
        source_bytes: 1000,
        probe: ProbeResult {
            video_codec: "h264".into(),
            pix_fmt: "yuv420p".into(),
            video_width: 320,
            video_height: 240,
            video_bitrate_bps: 40_000_000.0,
            video_bitrate_mbps: 40.0,
            is_hdr: false,
            label: Default::default(),
            color_transfer: "bt709".into(),
            audio_streams: vec![AudioStreamInfo {
                index: 0,
                codec: "aac".into(),
                bitrate_kbps: 128,
                wide_lfe: false,
                resample_to: None,
                trimmed: false,
            }],
            duration_secs: 1.0,
            dovi_profile: None,
            dovi_bl_compat_id: None,
            has_hdr10plus: false,
            video_fps: 25.0,
            subtitle_stream_count: 0,
            orientation: Default::default(),
        },
    }
}

/// Names in `dir`, sorted (to spot stray staged files).
fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != "ffmpeg_logs")
        .collect();
    v.sort();
    v
}

fn run(
    sink: &Sink,
    ctrl: &Control,
    queue: &mut [QueueItem],
    s: &BatchSettings,
    plan: Option<Vec<WaveItem>>,
) -> (u32, u32, u32, bool) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_encode_loop(
        sink,
        ctrl,
        queue,
        s,
        &encoders(),
        plan,
        None,
    ))
}

fn local_plan(n: usize) -> Option<Vec<WaveItem>> {
    Some(
        (0..n)
            .map(|queue_index| WaveItem::Local { queue_index })
            .collect(),
    )
}

/// Two files whose hardware encode fails at once, with the software fallback
/// declined. The one answer covers both.
fn second_hardware_failure(mode: &str, delete_source: bool) {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let first = dir.path().join("STUBSRC-HWFAIL-1.mkv");
    let second = dir.path().join("STUBSRC-HWFAIL-2.mkv");
    let mut queue = vec![source(&first), source(&second)];

    let sink = Sink::default();
    let ctrl = Control {
        decline_fallback: true,
        ..Control::default()
    };
    let mut s = settings(mode, &out, "h264_nvenc", "h264");
    s.delete_source = delete_source;
    let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, local_plan(2));

    assert_eq!((done, failed), (0, 2));
    assert_eq!(queue[1].status, QueueItemStatus::Failed);
    assert_eq!(std::fs::read(&second).unwrap(), vec![b's'; 1000]);
    if mode == "folder" {
        assert_eq!(names(&out), Vec::<String>::new());
    } else {
        assert_eq!(
            names(dir.path()),
            vec!["STUBSRC-HWFAIL-1.mkv", "STUBSRC-HWFAIL-2.mkv", "out"]
        );
    }
}

#[test]
fn second_hardware_failure_never_replaces_its_source() {
    second_hardware_failure("replace", false);
}

#[test]
fn second_hardware_failure_never_deletes_its_source_or_leaves_an_output() {
    second_hardware_failure("folder", true);
}

#[test]
fn unticking_delete_source_mid_batch_keeps_the_originals() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let src = dir.path().join("STUBSRC-unticked.mkv");
    let mut queue = vec![source(&src)];
    let mut s = settings("folder", &out, "libx264", "h264");
    s.delete_source = true;
    let ctrl = Control {
        delete_unticked: true,
        ..Control::default()
    };

    let (done, failed, _, _) = run(&Sink::default(), &ctrl, &mut queue, &s, local_plan(1));

    assert_eq!((done, failed), (1, 0));
    assert!(src.exists(), "the original was deleted");
    assert_eq!(names(&out), vec!["STUBSRC-unticked.mkv"]);
}

#[test]
fn the_post_command_runs_only_if_the_batch_was_not_cancelled() {
    setup();
    for cancelled in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("ran");
        let mut queue = vec![source(&dir.path().join("STUBSRC-post.mkv"))];
        let mut s = settings("folder", &dir.path().join("out"), "libx264", "h264");
        std::fs::create_dir(dir.path().join("out")).unwrap();
        s.post_command = Some(format!("touch '{}'", marker.display()));
        let ctrl = Control {
            cancelled,
            ..Control::default()
        };
        run(&Sink::default(), &ctrl, &mut queue, &s, local_plan(1));
        assert_eq!(marker.exists(), !cancelled, "cancelled: {cancelled}");
    }
}

/// Folder mode with the output folder spelled as the source's own folder.
/// `queued` are the sources; none may change, whatever the overwrite answer.
fn output_over_source(
    queued: &[&str],
    spelled: fn(&Path) -> PathBuf,
    plan: fn(usize) -> Option<Vec<WaveItem>>,
) -> (u32, u32) {
    setup();
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir(dir.path().join("sub")).unwrap();
    let paths: Vec<PathBuf> = queued.iter().map(|n| dir.path().join(n)).collect();
    let mut queue: Vec<QueueItem> = paths.iter().map(|p| source(p)).collect();

    let sink = Sink::default();
    let ctrl = Control::default(); // answers "yes" to every overwrite prompt
    let s = settings("folder", &spelled(dir.path()), "libx264", "h264");
    let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, plan(paths.len()));

    for p in &paths {
        assert_eq!(std::fs::read(p).unwrap(), vec![b's'; 1000], "{p:?}");
    }
    (done, failed)
}

fn wave_plan(n: usize) -> Option<Vec<WaveItem>> {
    Some(vec![WaveItem::Wave {
        indices: (0..n).collect(),
        total_stage_bytes: 1000 * n as u64,
    }])
}

#[test]
fn folder_mode_refuses_an_output_that_is_the_source() {
    let got = output_over_source(&["STUBSRC-self.mkv"], |d| d.to_path_buf(), local_plan);
    assert_eq!(got, (0, 1));
}

#[test]
fn another_spelling_of_the_source_folder_is_still_refused() {
    let got = output_over_source(&["STUBSRC-self.mkv"], |d| d.join("sub/.."), local_plan);
    assert_eq!(got, (0, 1));
}

#[test]
fn a_staged_source_is_still_protected() {
    let got = output_over_source(&["STUBSRC-self.mkv"], |d| d.to_path_buf(), wave_plan);
    assert_eq!(got, (0, 1));
}

#[test]
fn another_queued_files_source_is_not_overwritten() {
    // STUBSRC-pair.mp4 would be written to STUBSRC-pair.mkv.
    let got = output_over_source(
        &["STUBSRC-pair.mp4", "STUBSRC-pair.mkv"],
        |d| d.to_path_buf(),
        local_plan,
    );
    assert_eq!(got, (0, 2));
}

// ── Delivery safety ────────────────────────────────────────────

/// A source holding `content`, so an output shows which file it came from.
fn source_with(path: &Path, content: &str) -> QueueItem {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let item = source(path);
    std::fs::write(path, content).unwrap();
    item
}

fn read(p: &Path) -> String {
    std::fs::read_to_string(p).unwrap_or_default()
}

fn skipping() -> Control {
    Control {
        answer: Some("no"),
        ..Control::default()
    }
}

/// Run with the output folder treated as a remote mount.
fn run_remote_output(
    sink: &Sink,
    ctrl: &Control,
    queue: &mut [QueueItem],
    s: &BatchSettings,
    plan: Option<Vec<WaveItem>>,
) -> (u32, u32, u32, bool) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(run_encode_loop_with_remote_output(
        sink,
        ctrl,
        queue,
        s,
        &encoders(),
        plan,
    ))
}

#[test]
fn replace_keeps_same_named_staged_files_apart() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let a = dir.path().join("a/STUBSRC-ep.mkv");
    let b = dir.path().join("b/STUBSRC-ep.mkv");
    let mut queue = vec![source_with(&a, "AAAA"), source_with(&b, "BBBB")];
    let s = settings("replace", dir.path(), "libx264", "h264");

    let sink = Sink::default();
    let got = run(&sink, &Control::default(), &mut queue, &s, wave_plan(2));

    assert_eq!(got, (2, 0, 0, false), "{:#?}", sink.logs.lock().unwrap());
    assert_eq!(read(&a), "ENCODED:AAAA");
    assert_eq!(read(&b), "ENCODED:BBBB");
}

#[test]
fn a_source_that_cannot_be_staged_is_still_delivered_before_deletion() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    // The "0_" staging prefix pushes this past the 255-byte name limit.
    let name = format!("STUBSRC-{}.mkv", "x".repeat(242));
    let src = dir.path().join(&name);
    let mut queue = vec![source_with(&src, "AAAA")];
    let mut s = settings("folder", &out, "libx264", "h264");
    s.delete_source = true;

    let got = run_remote_output(
        &Sink::default(),
        &Control::default(),
        &mut queue,
        &s,
        wave_plan(1),
    );

    assert_eq!(read(&out.join(&name)), "ENCODED:AAAA");
    assert!(!src.exists());
    assert_eq!(got, (1, 0, 0, false));
}

#[test]
fn a_failed_copy_back_is_failed_and_keeps_the_encode() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    // A folder where the output belongs makes the copy-back fail.
    std::fs::create_dir_all(out.join("STUBSRC-c.mkv")).unwrap();
    let src = dir.path().join("STUBSRC-c.mkv");
    let mut queue = vec![source_with(&src, "CCCC")];
    let mut s = settings("folder", &out, "libx264", "h264");
    s.delete_source = true;
    let sink = Sink::default();

    let got = run_remote_output(&sink, &Control::default(), &mut queue, &s, wave_plan(1));

    assert_eq!(got, (0, 1, 0, false));
    assert_eq!(queue[0].status, QueueItemStatus::Failed);
    assert_eq!(read(&src), "CCCC");
    let logs = sink.logs.lock().unwrap();
    let kept = logs
        .iter()
        .find_map(|l| l.trim().strip_prefix("Encoded file preserved at: "))
        .expect("no preserved path logged");
    assert_eq!(read(Path::new(kept)), "ENCODED:CCCC");
}

#[test]
fn a_remote_output_folder_honours_overwrite_skip() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    std::fs::write(out.join("STUBSRC-d.mkv"), "PRECIOUS").unwrap();
    let mut queue = vec![source_with(&dir.path().join("STUBSRC-d.mkv"), "DDDD")];
    let s = settings("folder", &out, "libx264", "h264");

    let got = run_remote_output(&Sink::default(), &skipping(), &mut queue, &s, wave_plan(1));

    assert_eq!(read(&out.join("STUBSRC-d.mkv")), "PRECIOUS");
    assert_eq!(got, (0, 0, 1, false));
}

#[test]
fn beside_a_staged_source_honours_overwrite_skip() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let old = dir.path().join("output/STUBSRC-e.mkv");
    std::fs::create_dir(dir.path().join("output")).unwrap();
    std::fs::write(&old, "PRECIOUS").unwrap();
    let mut queue = vec![source_with(&dir.path().join("STUBSRC-e.mkv"), "EEEE")];
    let s = settings("beside", dir.path(), "libx264", "h264");

    let got = run(&Sink::default(), &skipping(), &mut queue, &s, wave_plan(1));

    assert_eq!(read(&old), "PRECIOUS");
    assert_eq!(got, (0, 0, 1, false));
}

#[test]
fn replace_asks_before_overwriting_an_unrelated_file() {
    for plan in [local_plan, wave_plan] {
        setup();
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("STUBSRC-f.mp4");
        let other = dir.path().join("STUBSRC-f.mkv");
        std::fs::write(&other, "PRECIOUS").unwrap();
        let mut queue = vec![source_with(&src, "FFFF")];
        let s = settings("replace", dir.path(), "libx264", "h264");

        let got = run(&Sink::default(), &skipping(), &mut queue, &s, plan(1));

        assert_eq!(read(&other), "PRECIOUS");
        assert_eq!(read(&src), "FFFF");
        assert_eq!(got, (0, 0, 1, false));
    }
}

#[test]
fn a_failed_encode_keeps_the_output_it_was_to_overwrite() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    std::fs::write(out.join("STUBSRC-ENCFAIL.mkv"), "PRECIOUS").unwrap();
    let mut queue = vec![source_with(&dir.path().join("STUBSRC-ENCFAIL.mkv"), "GGGG")];
    let s = settings("folder", &out, "libx264", "h264");

    run(
        &Sink::default(),
        &Control::default(),
        &mut queue,
        &s,
        local_plan(1),
    );

    assert_eq!(read(&out.join("STUBSRC-ENCFAIL.mkv")), "PRECIOUS");
    assert_eq!(names(&out), vec!["STUBSRC-ENCFAIL.mkv"]);
}

#[test]
fn replace_never_overwrites_the_only_copy_of_a_replaced_source() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let mut queue = vec![
        source_with(&dir.path().join("STUBSRC-h.avi"), "AVI"),
        source_with(&dir.path().join("STUBSRC-h.mp4"), "MP4"),
    ];
    let s = settings("replace", dir.path(), "libx264", "h264");

    let got = run(
        &Sink::default(),
        &Control::default(),
        &mut queue,
        &s,
        local_plan(2),
    );

    assert_eq!(read(&dir.path().join("STUBSRC-h.mkv")), "ENCODED:AVI");
    assert_eq!(read(&dir.path().join("STUBSRC-h.mp4")), "MP4");
    assert_eq!(got, (1, 1, 0, false));
}

#[test]
fn cancelling_a_wave_still_delivers_what_was_reported_done() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let mut queue = vec![
        source_with(&dir.path().join("STUBSRC-i1.mkv"), "ONE"),
        source_with(&dir.path().join("STUBSRC-i2.mkv"), "TWO"),
    ];
    let s = settings("folder", &out, "libx264", "h264");
    let sink = Sink::default();
    let ctrl = CancelAfterFirst(Control::default(), Some(&sink));
    let rt = tokio::runtime::Runtime::new().unwrap();
    let got = rt.block_on(run_encode_loop_with_remote_output(
        &sink,
        &ctrl,
        &mut queue,
        &s,
        &encoders(),
        wave_plan(2),
    ));

    assert_eq!(got, (1, 0, 0, true));
    assert_eq!(queue[0].status, QueueItemStatus::Done);
    assert_eq!(read(&out.join("STUBSRC-i1.mkv")), "ENCODED:ONE");
}

/// Cancels the batch once the first file has been encoded.
#[derive(Default)]
struct CancelAfterFirst<'a>(Control, Option<&'a Sink>);

impl BatchControl for CancelAfterFirst<'_> {
    fn should_cancel_current(&self) -> bool {
        false
    }
    fn should_cancel_all(&self) -> bool {
        self.1.is_some_and(|sink| {
            let logs = sink.logs.lock().unwrap();
            logs.iter().any(|l| l.starts_with("  Encoded ("))
        })
    }
    fn is_paused(&self) -> bool {
        false
    }
    fn clear_cancel_current(&self) {}
    fn overwrite_always(&self) -> bool {
        false
    }
    fn set_overwrite_always(&self) {}
    fn overwrite_prompt(&self, p: &str) -> String {
        self.0.overwrite_prompt(p)
    }
    fn hw_fallback_offered(&self) -> bool {
        false
    }
    fn set_hw_fallback_offered(&self) {}
    fn fallback_prompt(&self, p: &str) -> String {
        self.0.fallback_prompt(p)
    }
}

#[test]
fn a_folder_walk_skips_only_this_runs_own_earlier_encodes() {
    use histv_lib::queue::{add_paths_to_queue_excluding, WalkSkip};
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    std::fs::create_dir(root.join("output")).unwrap();
    for name in ["a.mkv", "output/a.mkv", "output/only.mkv"] {
        std::fs::write(root.join(name), "x").unwrap();
    }
    let out = root.join("output");
    let path = |n: &str| root.join(n).to_string_lossy().into_owned();
    let queued = |paths: &[String], skip| {
        let mut queue = Vec::new();
        add_paths_to_queue_excluding(&mut queue, paths, skip);
        let mut got: Vec<String> = queue.into_iter().map(|q| q.full_path).collect();
        got.sort();
        got
    };
    let all = vec![path("a.mkv"), path("output/a.mkv"), path("output/only.mkv")];
    let without_earlier = vec![path("a.mkv"), path("output/only.mkv")];
    let walk = [root.to_string_lossy().into_owned()];

    for skip in [WalkSkip::Folder(&out), WalkSkip::BesideEncodes] {
        assert_eq!(queued(&walk, skip), without_earlier);
    }
    // Another output folder is chosen, or the file or its folder is named.
    assert_eq!(queued(&walk, WalkSkip::Folder(root)), all);
    let named = [path("a.mkv"), path("output/a.mkv")];
    assert_eq!(queued(&named, WalkSkip::BesideEncodes), named);
    let folder = [out.to_string_lossy().into_owned()];
    assert_eq!(queued(&folder, WalkSkip::Folder(&out)).len(), 2);
}
