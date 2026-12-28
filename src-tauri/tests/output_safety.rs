//! End-to-end output safety: run the real encode loop against a stub ffmpeg
//! that succeeds, fails or runs slowly on demand, and check what is left
//! on disk.
//!
//! The stub handles any command whose arguments contain `STUBSRC` (our test
//! sources) and passes everything else (capability checks) to the system
//! ffmpeg. For an encode it writes `ENCODED:<input path>` to the output, or,
//! when the input name contains `FAIL`, writes `partial` and exits 1. With
//! `HWFAIL` in the input name only the NVENC encode fails that way. An input
//! name containing `SLOW` makes it wait 5 s first. With `APPEAR` in it, a
//! file turns up at the output path (same name) while the encode runs.
//!
//! Each file under tests/ is its own process, so `ffmpeg::init` and
//! `HISTV_TMP` are set once here without affecting other tests.

#![cfg(unix)]

use histv_lib::encoder::{run_encode_loop, BatchSettings, EncoderInfo};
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
case "$in" in *SLOW*) sleep 5 ;; esac
case "$in" in *LATER*) printf theirs > "$(cat "{root}/$(basename "$in").dest")" ;; esac
case "$in" in *APPEAR*) n=$(basename "$in"); printf theirs > "$(dirname "$(dirname "$last")")/${{n%.*}}.mkv" ;; esac
case "$in" in *SWFAIL*) printf partial > "$last"; exit 1 ;; esac
case "$in" in *HWFAIL*) case "$*" in *nvenc*) printf partial > "$last"; exit 1 ;; esac ;;
  *FAIL*) printf partial > "$last"; exit 1 ;; esac
printf 'ENCODED:%s' "$in" > "$last"
exit 0
"#,
            real = real.display(),
            root = root.display()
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
    /// When a batch status line contains this text, Cancel All is pressed.
    cancel_on_status: Option<String>,
    cancel_all: AtomicBool,
}

impl EventSink for Sink {
    fn log(&self, m: &str) {
        self.logs.lock().unwrap().push(m.to_string());
    }
    fn file_progress(&self, _: f64, _: f64, _: f64, _: Option<(u8, u8)>) {}
    fn batch_progress(&self, _: u32, _: usize) {}
    fn batch_status(&self, s: &str) {
        if let Some(ref t) = self.cancel_on_status {
            if s.contains(t.as_str()) {
                self.cancel_all.store(true, Ordering::SeqCst);
            }
        }
    }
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

struct Control<'a> {
    sink: &'a Sink,
    overwrite: &'static str,
    fallback: &'static str,
    fallback_offered: AtomicBool,
    prompts: Mutex<Vec<String>>,
    /// Folders the user added.
    inputs: Vec<PathBuf>,
    /// Originals in the queue but outside the batch.
    originals: Mutex<Vec<PathBuf>>,
    /// Queued, or added as a folder, while the overwrite prompt is open.
    queued_at_prompt: Option<PathBuf>,
    folder_at_prompt: Option<PathBuf>,
    delete_unticked: bool,
    added_folders: Mutex<Vec<PathBuf>>,
}

impl<'a> Control<'a> {
    fn new(sink: &'a Sink, overwrite: &'static str) -> Self {
        Self {
            sink,
            overwrite,
            fallback: "no",
            fallback_offered: AtomicBool::new(false),
            prompts: Mutex::new(Vec::new()),
            inputs: Vec::new(),
            originals: Mutex::new(Vec::new()),
            queued_at_prompt: None,
            folder_at_prompt: None,
            delete_unticked: false,
            added_folders: Mutex::new(Vec::new()),
        }
    }
}

impl BatchControl for Control<'_> {
    fn should_cancel_current(&self) -> bool {
        false
    }
    fn should_cancel_all(&self) -> bool {
        self.sink.cancel_all.load(Ordering::SeqCst)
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
    fn overwrite_prompt(&self, path: &str) -> String {
        self.prompts.lock().unwrap().push(path.to_string());
        self.originals
            .lock()
            .unwrap()
            .extend(self.queued_at_prompt.clone());
        self.added_folders
            .lock()
            .unwrap()
            .extend(self.folder_at_prompt.clone());
        self.overwrite.to_string()
    }
    fn keeps(&self, path: &Path) -> bool {
        let mut folders = self.inputs.clone();
        folders.extend(self.added_folders.lock().unwrap().clone());
        histv_lib::output_install::in_input_folder(path, &folders)
    }
    fn holds_original(&self, path: &Path) -> bool {
        let originals = self.originals.lock().unwrap();
        originals
            .iter()
            .any(|o| histv_lib::output_install::may_be_same_file(path, o))
    }
    fn hw_fallback_offered(&self) -> bool {
        self.fallback_offered.load(Ordering::SeqCst)
    }
    fn set_hw_fallback_offered(&self) {
        self.fallback_offered.store(true, Ordering::SeqCst)
    }
    fn fallback_prompt(&self, _: &str) -> String {
        self.fallback.to_string()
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
        data_loss: "ask".into(),
        listed_losses: None,
        local_tmp: None,
        video_encoder: encoder.to_string(),
        codec_family: family.to_string(),
        audio_encoder: "auto".to_string(),
        audio_cap: 640,
        output_container: "mkv".to_string(),
    }
}

fn encoders() -> Vec<EncoderInfo> {
    vec![
        EncoderInfo {
            name: "libx264".into(),
            codec_family: "h264".into(),
            is_hardware: false,
        },
        EncoderInfo {
            name: "h264_nvenc".into(),
            codec_family: "h264".into(),
            is_hardware: true,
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
            color_transfer: "bt709".into(),
            audio_streams: vec![AudioStreamInfo {
                index: 0,
                codec: "aac".into(),
                bitrate_kbps: 128,
                channels: 2,
                channel_layout: String::new(),
            }],
            duration_secs: 1.0,
            dovi_profile: None,
            dovi_bl_compat_id: None,
            has_hdr10plus: false,
            hdr10plus_profile: String::new(),
            video_rotation: 0,
            orientation: Default::default(),
            video_fps: 25.0,
            subtitle_stream_count: 0,
            subtitle_codecs: Vec::new(),
            x265_refuses_dovi: false,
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

#[test]
fn failed_encode_leaves_an_existing_output_byte_identical() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let mut queue = vec![source(&dir.path().join("STUBSRC-FAIL-a.mkv"))];
    let previous = out.join("STUBSRC-FAIL-a.mkv");
    std::fs::write(&previous, b"previous good output").unwrap();

    let sink = Sink::default();
    let ctrl = Control::new(&sink, "yes");
    let s = settings("folder", &out, "libx264", "h264");
    let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, local_plan(1));

    assert_eq!((done, failed), (0, 1));
    assert_eq!(queue[0].status, QueueItemStatus::Failed);
    assert_eq!(std::fs::read(&previous).unwrap(), b"previous good output");
    assert_eq!(names(&out), vec!["STUBSRC-FAIL-a.mkv"]);
}

#[test]
fn cancelled_encode_leaves_an_existing_output_byte_identical() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let mut queue = vec![source(&dir.path().join("STUBSRC-SLOW-c.mkv"))];
    let previous = out.join("STUBSRC-SLOW-c.mkv");
    std::fs::write(&previous, b"previous good output").unwrap();

    let sink = Sink {
        cancel_on_status: Some("[1/1]".into()),
        ..Sink::default()
    };
    let ctrl = Control::new(&sink, "yes");
    let s = settings("folder", &out, "libx264", "h264");
    let (done, _, _, cancelled) = run(&sink, &ctrl, &mut queue, &s, local_plan(1));

    assert_eq!(done, 0);
    assert!(cancelled);
    assert_eq!(std::fs::read(&previous).unwrap(), b"previous good output");
    assert_eq!(names(&out), vec!["STUBSRC-SLOW-c.mkv"]);
}

#[test]
fn successful_encode_replaces_the_existing_output_and_leaves_no_staged_file() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let src = dir.path().join("STUBSRC-ok.mkv");
    let mut queue = vec![source(&src)];
    let target = out.join("STUBSRC-ok.mkv");
    std::fs::write(&target, b"previous output").unwrap();

    let sink = Sink::default();
    let ctrl = Control::new(&sink, "yes");
    let s = settings("folder", &out, "libx264", "h264");
    let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, local_plan(1));

    assert_eq!((done, failed), (1, 0));
    assert_eq!(queue[0].status, QueueItemStatus::Done);
    let got = String::from_utf8(std::fs::read(&target).unwrap()).unwrap();
    assert!(got.starts_with("ENCODED:"), "{got}");
    assert_eq!(names(&out), vec!["STUBSRC-ok.mkv"]);
}

#[test]
fn replace_mode_asks_before_overwriting_a_different_file() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("STUBSRC-sib.mp4");
    let mut queue = vec![source(&src)];
    let sibling = dir.path().join("STUBSRC-sib.mkv");
    std::fs::write(&sibling, b"a different film").unwrap();

    let sink = Sink::default();
    let ctrl = Control::new(&sink, "no");
    let s = settings("replace", dir.path(), "libx264", "h264");
    let (_, _, skipped, _) = run(&sink, &ctrl, &mut queue, &s, local_plan(1));

    assert_eq!(ctrl.prompts.lock().unwrap().len(), 1);
    assert_eq!(skipped, 1);
    assert_eq!(std::fs::read(&sibling).unwrap(), b"a different film");
    assert_eq!(std::fs::read(&src).unwrap(), vec![b's'; 1000]);
}

#[test]
fn unticking_delete_source_mid_batch_keeps_the_originals() {
    setup();
    for plan in [local_plan(1), wave(1)] {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let src = dir.path().join("STUBSRC-unticked.mkv");
        let mut queue = vec![source(&src)];
        let mut s = settings("folder", &out, "libx264", "h264");
        s.delete_source = true;
        let sink = Sink::default();
        let mut ctrl = Control::new(&sink, "yes");
        ctrl.delete_unticked = true;

        let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, plan);

        assert_eq!((done, failed), (1, 0));
        assert!(src.exists(), "the original was deleted");
        assert_eq!(names(&out), vec!["STUBSRC-unticked.mkv"]);
    }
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
        let sink = Sink::default();
        sink.cancel_all.store(cancelled, Ordering::SeqCst);
        let ctrl = Control::new(&sink, "yes");
        run(&sink, &ctrl, &mut queue, &s, local_plan(1));
        assert_eq!(marker.exists(), !cancelled, "cancelled: {cancelled}");
    }
}

#[test]
fn folder_mode_refuses_an_output_that_is_the_source() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("STUBSRC-self.mkv");
    let mut queue = vec![source(&src)];

    let sink = Sink::default();
    let ctrl = Control::new(&sink, "yes");
    // Output folder is the source's own folder, same name and container.
    let s = settings("folder", dir.path(), "libx264", "h264");
    let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, local_plan(1));

    assert_eq!((done, failed), (0, 1));
    assert_eq!(std::fs::read(&src).unwrap(), vec![b's'; 1000]);
}

#[test]
fn hardware_failure_that_stops_the_batch_is_counted_as_failed() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let mut queue = vec![
        source(&dir.path().join("STUBSRC-FAIL-hw.mkv")),
        source(&dir.path().join("STUBSRC-after-hw.mkv")),
    ];

    let sink = Sink::default();
    // Control::new declines the software fallback.
    let ctrl = Control::new(&sink, "yes");
    let s = settings("folder", &out, "h264_nvenc", "h264");
    let (done, failed, skipped, stopped) = run(&sink, &ctrl, &mut queue, &s, local_plan(2));

    assert_eq!((done, failed, skipped), (0, 1, 0));
    assert!(stopped);
    assert_eq!(queue[0].status, QueueItemStatus::Failed);
    assert_eq!(queue[1].status, QueueItemStatus::Pending);
    let logs = sink.logs.lock().unwrap();
    assert!(
        logs.iter()
            .any(|l| l.starts_with("Batch stopped (encoder failed). Done: 0, Failed: 1")),
        "{logs:?}"
    );
}

/// Two files whose hardware encode fails at once, with the software fallback
/// accepted. The second file's software encode fails too.
fn second_hardware_failure(mode: &str, delete_source: bool) {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let first = dir.path().join("STUBSRC-HWFAIL-1.mkv");
    let second = dir.path().join("STUBSRC-HWFAIL-SWFAIL-2.mkv");
    let mut queue = vec![source(&first), source(&second)];

    let sink = Sink::default();
    let mut ctrl = Control::new(&sink, "yes");
    ctrl.fallback = "yes";
    let mut s = settings(mode, &out, "h264_nvenc", "h264");
    s.delete_source = delete_source;
    let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, local_plan(2));

    assert_eq!((done, failed), (1, 1));
    assert_eq!(queue[1].status, QueueItemStatus::Failed);
    assert_eq!(std::fs::read(&second).unwrap(), vec![b's'; 1000]);
    if mode == "folder" {
        assert_eq!(names(&out), vec!["STUBSRC-HWFAIL-1.mkv"]);
    } else {
        assert_eq!(
            names(dir.path()),
            vec!["STUBSRC-HWFAIL-1.mkv", "STUBSRC-HWFAIL-SWFAIL-2.mkv", "out"]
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

fn wave(n: usize) -> Option<Vec<WaveItem>> {
    Some(vec![WaveItem::Wave {
        indices: (0..n).collect(),
        total_stage_bytes: 1000 * n as u64,
    }])
}

fn read_string(p: &Path) -> String {
    String::from_utf8_lossy(&std::fs::read(p).unwrap()).into_owned()
}

#[test]
fn same_base_name_in_one_wave_reaches_its_own_folder() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let (a, b) = (dir.path().join("a"), dir.path().join("b"));
    std::fs::create_dir(&a).unwrap();
    std::fs::create_dir(&b).unwrap();
    let mut queue = vec![
        source(&a.join("STUBSRC-same.mkv")),
        source(&b.join("STUBSRC-same.mkv")),
    ];

    let sink = Sink::default();
    let ctrl = Control::new(&sink, "yes");
    let s = settings("replace", dir.path(), "libx264", "h264");
    let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, wave(2));

    assert_eq!((done, failed), (2, 0));
    // Each encode was made from its own staged input (index 0 and 1).
    let got_a = read_string(&a.join("STUBSRC-same.mkv"));
    let got_b = read_string(&b.join("STUBSRC-same.mkv"));
    assert!(
        got_a.starts_with("ENCODED:") && got_a.ends_with("/0_STUBSRC-same.mkv"),
        "{got_a}"
    );
    assert!(
        got_b.starts_with("ENCODED:") && got_b.ends_with("/1_STUBSRC-same.mkv"),
        "{got_b}"
    );
    assert_eq!(names(&a), vec!["STUBSRC-same.mkv"]);
    assert_eq!(names(&b), vec!["STUBSRC-same.mkv"]);
}

#[test]
fn cancel_all_keeps_encodes_already_finished_in_the_wave() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let mut queue = vec![
        source(&dir.path().join("STUBSRC-keep1.mkv")),
        source(&dir.path().join("STUBSRC-SLOW-keep2.mkv")),
    ];

    let sink = Sink {
        cancel_on_status: Some("[2/2]".into()),
        ..Sink::default()
    };
    let ctrl = Control::new(&sink, "yes");
    let s = settings("beside", dir.path(), "libx264", "h264");
    let (done, _, _, cancelled) = run(&sink, &ctrl, &mut queue, &s, wave(2));

    assert!(cancelled);
    assert_eq!(done, 1);
    assert_eq!(queue[0].status, QueueItemStatus::Done);
    let kept = read_string(&dir.path().join("output").join("STUBSRC-keep1.mkv"));
    assert!(kept.starts_with("ENCODED:"), "{kept}");
    assert_eq!(names(&dir.path().join("output")), vec!["STUBSRC-keep1.mkv"]);
}

#[test]
fn failed_delivery_is_not_marked_done() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let mut queue = vec![source(&dir.path().join("STUBSRC-undeliverable.mkv"))];
    // A file where the "output" folder should go: the copy back must fail.
    std::fs::write(dir.path().join("output"), b"not a folder").unwrap();

    let sink = Sink::default();
    let ctrl = Control::new(&sink, "yes");
    let s = settings("beside", dir.path(), "libx264", "h264");
    let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, wave(1));

    assert_eq!((done, failed), (0, 1));
    assert_eq!(queue[0].status, QueueItemStatus::Failed);
    let logs = sink.logs.lock().unwrap();
    let kept = logs
        .iter()
        .find_map(|l| l.trim().strip_prefix("Encoded file preserved at: "))
        .expect("no preserved-at line");
    assert!(read_string(Path::new(kept)).starts_with("ENCODED:"));
}

/// Like `run`, but the output folder is treated as a remote mount, so
/// folder-mode encodes of staged files are copied back like a share.
fn run_remote_output(
    sink: &Sink,
    ctrl: &Control,
    queue: &mut [QueueItem],
    s: &BatchSettings,
    plan: Option<Vec<WaveItem>>,
) -> (u32, u32, u32, bool) {
    let rt = tokio::runtime::Runtime::new().unwrap();
    rt.block_on(histv_lib::encoder::run_encode_loop_with_remote_output(
        sink,
        ctrl,
        queue,
        s,
        &encoders(),
        plan,
        None,
    ))
}

#[test]
fn wave_replace_refuses_to_overwrite_an_earlier_files_output() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let mut queue = vec![
        source(&dir.path().join("STUBSRC-dup.avi")),
        source(&dir.path().join("STUBSRC-dup.mp4")),
    ];
    let sink = Sink::default();
    let ctrl = Control::new(&sink, "yes");
    let s = settings("replace", dir.path(), "libx264", "h264");
    let (done, failed, skipped, _) = run(&sink, &ctrl, &mut queue, &s, wave(2));

    // dup.mkv is the only copy of dup.avi now: refused without a prompt.
    assert!(ctrl.prompts.lock().unwrap().is_empty());
    assert_eq!((done, failed, skipped), (1, 1, 0));
    assert_eq!(queue[1].status, QueueItemStatus::Failed);
    // The .avi's encode survives, the .mp4 is untouched.
    let mkv = read_string(&dir.path().join("STUBSRC-dup.mkv"));
    assert!(mkv.ends_with("/0_STUBSRC-dup.avi"), "{mkv}");
    assert_eq!(
        std::fs::read(dir.path().join("STUBSRC-dup.mp4")).unwrap(),
        vec![b's'; 1000]
    );
    // The refused encode is kept locally and its path logged.
    let logs = sink.logs.lock().unwrap();
    let kept = logs
        .iter()
        .find_map(|l| l.trim().strip_prefix("Encoded file kept at: "))
        .expect("no kept-at line");
    assert!(read_string(Path::new(kept)).ends_with("/1_STUBSRC-dup.mp4"));
}

#[test]
fn wave_replace_asks_before_overwriting_a_file_from_before_the_batch() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let mut queue = vec![source(&dir.path().join("STUBSRC-sib.avi"))];
    std::fs::write(dir.path().join("STUBSRC-sib.mkv"), b"USERFILE").unwrap();
    let sink = Sink::default();
    let ctrl = Control::new(&sink, "no");
    let s = settings("replace", dir.path(), "libx264", "h264");
    let (done, failed, skipped, _) = run(&sink, &ctrl, &mut queue, &s, wave(1));

    assert_eq!(ctrl.prompts.lock().unwrap().len(), 1);
    assert_eq!((done, failed, skipped), (0, 0, 1));
    assert_eq!(
        std::fs::read(dir.path().join("STUBSRC-sib.mkv")).unwrap(),
        b"USERFILE"
    );
}

#[test]
fn wave_beside_honours_overwrite_no() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let mut queue = vec![source(&dir.path().join("STUBSRC-userfile.mkv"))];
    std::fs::create_dir(dir.path().join("output")).unwrap();
    let existing = dir.path().join("output").join("STUBSRC-userfile.mkv");
    std::fs::write(&existing, b"USERFILE").unwrap();
    let sink = Sink::default();
    let ctrl = Control::new(&sink, "no");
    let s = settings("beside", dir.path(), "libx264", "h264");
    let (done, _, skipped, _) = run(&sink, &ctrl, &mut queue, &s, wave(1));

    assert_eq!(ctrl.prompts.lock().unwrap().len(), 1);
    assert_eq!((done, skipped), (0, 1));
    assert_eq!(std::fs::read(&existing).unwrap(), b"USERFILE");
}

#[test]
fn wave_folder_mode_refuses_to_deliver_over_the_source() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("STUBSRC-remote-self.mkv");
    let mut queue = vec![source(&src)];
    let sink = Sink::default();
    let ctrl = Control::new(&sink, "yes");
    // Remote output folder is the source's own folder.
    let s = settings("folder", dir.path(), "libx264", "h264");
    let (done, failed, _, _) = run_remote_output(&sink, &ctrl, &mut queue, &s, wave(1));

    assert_eq!((done, failed), (0, 1));
    assert!(ctrl.prompts.lock().unwrap().is_empty());
    assert_eq!(std::fs::read(&src).unwrap(), vec![b's'; 1000]);
}

#[test]
fn wave_replace_refuses_to_deliver_over_another_items_source() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let mut queue = vec![
        source(&dir.path().join("STUBSRC-other.avi")),
        source(&dir.path().join("STUBSRC-other.mkv")),
    ];
    let sink = Sink::default();
    let ctrl = Control::new(&sink, "yes");
    let s = settings("replace", dir.path(), "libx264", "h264");
    let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, wave(2));

    assert_eq!((done, failed), (1, 1));
    assert_eq!(queue[0].status, QueueItemStatus::Failed);
    assert_eq!(
        std::fs::read(dir.path().join("STUBSRC-other.avi")).unwrap(),
        vec![b's'; 1000]
    );
    let mkv = read_string(&dir.path().join("STUBSRC-other.mkv"));
    assert!(mkv.ends_with("/1_STUBSRC-other.mkv"), "{mkv}");
}

#[test]
fn replace_never_overwrites_a_backup_left_by_an_earlier_crash() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    // Local replace: the old fixed backup name was "<source>.histv-bak".
    let local_src = dir.path().join("STUBSRC-strand-local.mp4");
    let mut queue = vec![source(&local_src)];
    let stranded_local = dir.path().join("STUBSRC-strand-local.mp4.histv-bak");
    std::fs::write(&stranded_local, b"ORIGINAL FROM A CRASH").unwrap();
    let sink = Sink::default();
    let ctrl = Control::new(&sink, "yes");
    let s = settings("replace", dir.path(), "libx264", "h264");
    let (done, ..) = run(&sink, &ctrl, &mut queue, &s, local_plan(1));
    assert_eq!(done, 1);
    assert_eq!(
        std::fs::read(&stranded_local).unwrap(),
        b"ORIGINAL FROM A CRASH"
    );

    // Remote replace: the old fixed backup name was "<stem>.histv-bak.<ext>".
    let remote = dir.path().join("share");
    std::fs::create_dir(&remote).unwrap();
    let mut queue = vec![source(&remote.join("STUBSRC-strand-remote.mp4"))];
    let stranded_remote = remote.join("STUBSRC-strand-remote.histv-bak.mkv");
    std::fs::write(&stranded_remote, b"ORIGINAL FROM A CRASH").unwrap();
    let (done, ..) = run(&sink, &ctrl, &mut queue, &s, wave(1));
    assert_eq!(done, 1);
    assert_eq!(
        std::fs::read(&stranded_remote).unwrap(),
        b"ORIGINAL FROM A CRASH"
    );
}

#[test]
fn a_source_with_a_very_long_name_still_encodes() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    // 236 + ".mkv" = 240 bytes, legal on every desktop filesystem.
    let stem = format!("STUBSRC-{}", "x".repeat(228));
    let mut queue = vec![source(&dir.path().join(format!("{stem}.mkv")))];
    let sink = Sink::default();
    let ctrl = Control::new(&sink, "yes");
    let s = settings("folder", &out, "libx264", "h264");
    let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, local_plan(1));

    assert_eq!((done, failed), (1, 0));
    assert!(read_string(&out.join(format!("{stem}.mkv"))).starts_with("ENCODED:"));
}

#[test]
fn local_output_never_replaces_another_queued_source() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let queued_source = out.join("STUBSRC-q.mkv");
    let mut queue = vec![
        source(&dir.path().join("STUBSRC-q.avi")),
        source(&queued_source),
    ];
    let sink = Sink::default();
    let ctrl = Control::new(&sink, "yes");
    let s = settings("folder", &out, "libx264", "h264");
    let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, local_plan(2));

    // Item 1 would overwrite item 2's source; item 2 would overwrite itself.
    assert_eq!((done, failed), (0, 2));
    assert!(ctrl.prompts.lock().unwrap().is_empty());
    assert_eq!(std::fs::read(&queued_source).unwrap(), vec![b's'; 1000]);
}

/// Replace mode, [x.mkv, x.avi], answer "yes": x.mkv's encode replaces
/// x.mkv and is then the only copy of that file. x.avi would end up with
/// the same name, so it is refused whatever the answer, and nothing asks.
fn keeps_an_encode_that_replaced_its_source(plan: Option<Vec<WaveItem>>, name: &str) {
    setup();
    // A wave is checked before either delivery, while x.mkv is still a source.
    let why = if name.ends_with("wave") {
        "is the source of another file"
    } else {
        "same name"
    };
    let dir = tempfile::tempdir().unwrap();
    let avi = dir.path().join(format!("{name}.avi"));
    let mut queue = vec![
        source(&dir.path().join(format!("{name}.mkv"))),
        source(&avi),
    ];
    let sink = Sink::default();
    let ctrl = Control::new(&sink, "yes");
    let s = settings("replace", dir.path(), "libx264", "h264");
    let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, plan);

    let logs = sink.logs.lock().unwrap().join("\n");
    assert_eq!((done, failed), (1, 1), "{logs}");
    assert!(ctrl.prompts.lock().unwrap().is_empty());
    let mkv = read_string(&dir.path().join(format!("{name}.mkv")));
    assert!(mkv.ends_with(&format!("{name}.mkv")), "{mkv}");
    assert!(std::fs::read(&avi).unwrap() == vec![b's'; 1000]);
    assert!(logs.contains(why), "{logs}");
}

#[test]
fn local_replace_keeps_an_encode_that_replaced_its_source() {
    keeps_an_encode_that_replaced_its_source(local_plan(2), "STUBSRC-inplace-local");
}

#[test]
fn wave_replace_keeps_an_encode_that_replaced_its_source() {
    keeps_an_encode_that_replaced_its_source(wave(2), "STUBSRC-inplace-wave");
}

/// Folder mode, [a/y.avi, b/y.mp4], both to out/y.mkv. With delete_source
/// the first encode is the only copy of a/y.avi and is never overwritten;
/// without it the ordinary overwrite question applies.
fn same_stem_into_one_folder(delete_source: bool, name: &str) -> (u32, u32, usize, String) {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    for d in ["a", "b", "out"] {
        std::fs::create_dir(dir.path().join(d)).unwrap();
    }
    let second = dir.path().join("b").join(format!("{name}.mp4"));
    let mut queue = vec![
        source(&dir.path().join("a").join(format!("{name}.avi"))),
        source(&second),
    ];
    let sink = Sink::default();
    let ctrl = Control::new(&sink, "yes");
    let mut s = settings("folder", &out, "libx264", "h264");
    s.delete_source = delete_source;
    let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, local_plan(2));
    let prompts = ctrl.prompts.lock().unwrap().len();
    if delete_source {
        assert!(std::fs::read(&second).unwrap() == vec![b's'; 1000]);
    }
    (
        done,
        failed,
        prompts,
        read_string(&out.join(format!("{name}.mkv"))),
    )
}

#[test]
fn delete_source_keeps_an_encode_that_is_the_only_copy() {
    let (done, failed, prompts, y) = same_stem_into_one_folder(true, "STUBSRC-stem-del");
    assert_eq!((done, failed, prompts), (1, 1, 0));
    assert!(y.ends_with("STUBSRC-stem-del.avi"), "{y}");
}

#[test]
fn without_delete_source_a_same_name_output_is_an_overwrite_question() {
    let (done, failed, prompts, y) = same_stem_into_one_folder(false, "STUBSRC-stem-keep");
    assert_eq!((done, failed, prompts), (2, 0, 1));
    assert!(y.ends_with("STUBSRC-stem-keep.mp4"), "{y}");
}

#[test]
fn kept_encode_is_in_the_staging_folder_named_in_the_log() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    // A folder where the output file should go: the install must fail.
    std::fs::create_dir(out.join("STUBSRC-blocked.mkv")).unwrap();
    let mut queue = vec![source(&dir.path().join("STUBSRC-blocked.mkv"))];
    let sink = Sink::default();
    let ctrl = Control::new(&sink, "yes");
    let s = settings("folder", &out, "libx264", "h264");
    let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, local_plan(1));

    assert_eq!((done, failed), (0, 1));
    let logs = sink.logs.lock().unwrap();
    let kept = logs
        .iter()
        .find_map(|l| l.split_once("It is kept at ").map(|(_, p)| Path::new(p)))
        .expect("no kept-at line");
    assert_eq!(kept.parent(), Some(out.join(".histv-tmp").as_path()));
    assert!(read_string(kept).starts_with("ENCODED:"));
    assert_eq!(names(&out.join(".histv-tmp")).len(), 1);
}

/// The log warns about sidecars beside the source the user queued, whether
/// the file is encoded in place or from a staged copy, and leaves them alone.
#[test]
fn replace_mode_warns_before_an_extension_change_strands_sidecars() {
    setup();
    for plan in [local_plan(1), wave(1)] {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("STUBSRC-side.mkv");
        let mut queue = vec![source(&src)];
        let srt = dir.path().join("STUBSRC-side.en.srt");
        std::fs::write(&srt, b"subtitles").unwrap();

        let sink = Sink::default();
        let ctrl = Control::new(&sink, "yes");
        let mut s = settings("replace", dir.path(), "libx264", "h264");
        s.output_container = "mp4".to_string();
        let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, plan);

        assert_eq!((done, failed), (1, 0));
        let logs = sink.logs.lock().unwrap();
        let warnings: Vec<&String> = logs
            .iter()
            .filter(|l| l.contains("Sonarr/Radarr"))
            .collect();
        assert_eq!(warnings.len(), 1, "{logs:#?}");
        assert!(warnings[0].starts_with("  WARNING: STUBSRC-side.mkv: "));
        assert!(
            warnings[0].contains(": STUBSRC-side.en.srt. "),
            "{}",
            warnings[0]
        );
        assert_eq!(std::fs::read(&srt).unwrap(), b"subtitles");
    }
}

/// `--local-tmp` (`BatchSettings::local_tmp`) wins over `HISTV_TMP`, and a
/// file already in that folder under the staged name is left alone.
#[test]
fn staged_copies_go_to_the_local_tmp_folder() {
    setup();
    let tmp = tempfile::tempdir().unwrap();
    let dir = tmp.path().to_path_buf();
    let local_tmp = dir.join("my-tmp");
    std::fs::create_dir_all(&local_tmp).unwrap();
    std::fs::write(local_tmp.join("0_STUBSRC.mkv"), b"mine").unwrap();
    let out = dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let mut queue = vec![source(&dir.join("STUBSRC.mkv"))];
    let mut s = settings("folder", &out, "libx264", "h264");
    s.local_tmp = Some(local_tmp.clone());
    let sink = Sink::default();
    let control = Control::new(&sink, "yes");
    let plan = vec![WaveItem::Wave {
        indices: vec![0],
        total_stage_bytes: 1000,
    }];
    let (done, ..) = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(run_encode_loop(
            &sink,
            &control,
            &mut queue,
            &s,
            &encoders(),
            Some(plan),
            None,
        ));
    let log = sink.logs.lock().unwrap().join("\n");
    assert_eq!(done, 1, "{log}");
    let written = std::fs::read_to_string(out.join("STUBSRC.mkv")).unwrap();
    let staged_input = Path::new(written.strip_prefix("ENCODED:").unwrap());
    assert_eq!(
        staged_input.parent().and_then(Path::parent),
        Some(local_tmp.as_path()),
        "{log}"
    );
    assert_eq!(names(&local_tmp), ["0_STUBSRC.mkv"], "{log}");
    assert_eq!(
        std::fs::read(local_tmp.join("0_STUBSRC.mkv")).unwrap(),
        b"mine"
    );
}

/// The source sits in the output folder (named directly, or through a
/// symlink) and is encoded from a staged copy: it is still never the target.
#[test]
fn staged_folder_mode_never_delivers_over_the_source() {
    setup();
    for via_link in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let media = dir.path().join("media");
        std::fs::create_dir(&media).unwrap();
        let out = if via_link {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(&media, &link).unwrap();
            link
        } else {
            media.clone()
        };
        let src = media.join("STUBSRC-staged-self.mkv");
        let mut queue = vec![source(&src)];
        let sink = Sink::default();
        let ctrl = Control::new(&sink, "yes");
        let s = settings("folder", &out, "libx264", "h264");
        let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, wave(1));

        assert_eq!((done, failed), (0, 1), "via_link={via_link}");
        assert_eq!(std::fs::read(&src).unwrap(), vec![b's'; 1000]);
    }
}

/// Delete source with a staged input removes the real source once the encode
/// is in place, whether it was written straight there or copied back.
#[test]
fn staged_delete_source_deletes_the_real_source_after_delivery() {
    setup();
    for (mode, remote_output) in [("folder", false), ("folder", true), ("beside", false)] {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let src = dir.path().join("STUBSRC-del.mkv");
        let mut queue = vec![source(&src)];
        let sink = Sink::default();
        let ctrl = Control::new(&sink, "yes");
        let mut s = settings(mode, &out, "libx264", "h264");
        s.delete_source = true;
        let (done, failed, _, _) = if remote_output {
            run_remote_output(&sink, &ctrl, &mut queue, &s, wave(1))
        } else {
            run(&sink, &ctrl, &mut queue, &s, wave(1))
        };

        let logs = sink.logs.lock().unwrap().join("\n");
        assert_eq!((done, failed), (1, 0), "{logs}");
        assert!(
            !src.exists(),
            "{mode} remote_output={remote_output}: {logs}"
        );
        assert_eq!(logs.matches("Source file deleted").count(), 1, "{logs}");
    }
}

#[test]
fn staged_delete_source_keeps_the_source_when_delivery_fails() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("STUBSRC-del-undeliverable.mkv");
    let mut queue = vec![source(&src)];
    std::fs::write(dir.path().join("output"), b"not a folder").unwrap();
    let sink = Sink::default();
    let ctrl = Control::new(&sink, "yes");
    let mut s = settings("beside", dir.path(), "libx264", "h264");
    s.delete_source = true;
    let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, wave(1));

    assert_eq!((done, failed), (0, 1));
    assert_eq!(std::fs::read(&src).unwrap(), vec![b's'; 1000]);
    let logs = sink.logs.lock().unwrap().join("\n");
    assert!(!logs.contains("Source file deleted"), "{logs}");
}

/// Replace mode over a file that is not the source says so.
#[test]
fn replace_mode_logs_that_it_replaced_an_unrelated_file() {
    setup();
    for plan in [local_plan(1), wave(1)] {
        let dir = tempfile::tempdir().unwrap();
        let mut queue = vec![source(&dir.path().join("STUBSRC-other-file.mp4"))];
        let other = dir.path().join("STUBSRC-other-file.mkv");
        std::fs::write(&other, b"a different film").unwrap();
        let sink = Sink::default();
        let ctrl = Control::new(&sink, "yes");
        let s = settings("replace", dir.path(), "libx264", "h264");
        let (done, ..) = run(&sink, &ctrl, &mut queue, &s, plan);

        assert_eq!(done, 1);
        let logs = sink.logs.lock().unwrap().join("\n");
        let line = format!(
            "WARNING: Replaced an existing file that was not the source: {}",
            other.display()
        );
        assert_eq!(logs.matches(&line).count(), 1, "{logs}");
    }
}

/// Overwrite "skip" for a remote destination is settled before the encode,
/// so nothing is encoded and then left in the staging folder.
#[test]
fn staged_skip_is_decided_before_encoding() {
    setup();
    for (mode, remote_output) in [("folder", true), ("beside", false), ("replace", false)] {
        let dir = tempfile::tempdir().unwrap();
        let out = match mode {
            "folder" => dir.path().join("out"),
            "beside" => dir.path().join("output"),
            _ => dir.path().to_path_buf(),
        };
        std::fs::create_dir_all(&out).unwrap();
        // Replace mode needs an output name that differs from the source's.
        let src = dir.path().join("STUBSRC-skip.avi");
        let existing = out.join("STUBSRC-skip.mkv");
        std::fs::write(&existing, b"theirs").unwrap();
        let mut queue = vec![source(&src)];
        let sink = Sink::default();
        let ctrl = Control::new(&sink, "no");
        let s = settings(mode, &out, "libx264", "h264");
        let (done, failed, skipped, _) = if remote_output {
            run_remote_output(&sink, &ctrl, &mut queue, &s, wave(1))
        } else {
            run(&sink, &ctrl, &mut queue, &s, wave(1))
        };

        let logs = sink.logs.lock().unwrap().join("\n");
        assert_eq!((done, failed, skipped), (0, 0, 1), "{mode}: {logs}");
        assert_eq!(std::fs::read(&existing).unwrap(), b"theirs");
        assert!(!logs.contains("Encoded file kept"), "{mode}: {logs}");
        assert_eq!(
            *ctrl.prompts.lock().unwrap(),
            [existing.to_string_lossy().into_owned()],
            "{mode}"
        );
    }
}

/// "yes" given before the encode is not asked for again at the copy back.
#[test]
fn staged_overwrite_is_asked_once() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    std::fs::write(out.join("STUBSRC-once.mkv"), b"theirs").unwrap();
    let mut queue = vec![source(&dir.path().join("STUBSRC-once.mkv"))];
    let sink = Sink::default();
    let ctrl = Control::new(&sink, "yes");
    let s = settings("folder", &out, "libx264", "h264");
    let (done, ..) = run_remote_output(&sink, &ctrl, &mut queue, &s, wave(1));

    assert_eq!(done, 1);
    assert!(read_string(&out.join("STUBSRC-once.mkv")).starts_with("ENCODED:"));
    assert_eq!(ctrl.prompts.lock().unwrap().len(), 1);
}

/// A file that turns up at the output path during the encode was never
/// asked about, so it is left alone and the encode is kept.
#[test]
fn a_file_appearing_during_the_encode_is_not_overwritten() {
    setup();
    for mode in ["folder", "replace"] {
        let dir = tempfile::tempdir().unwrap();
        let out = if mode == "folder" {
            dir.path().join("out")
        } else {
            dir.path().to_path_buf()
        };
        std::fs::create_dir_all(&out).unwrap();
        // Replace mode writes beside the source, under another extension.
        let src = dir.path().join("STUBSRC-APPEAR.avi");
        let theirs = out.join("STUBSRC-APPEAR.mkv");
        let mut queue = vec![source(&src)];
        let sink = Sink::default();
        let ctrl = Control::new(&sink, "yes");
        let mut s = settings(mode, &out, "libx264", "h264");
        s.delete_source = true;
        let (done, failed, _, _) = run(&sink, &ctrl, &mut queue, &s, local_plan(1));

        let logs = sink.logs.lock().unwrap().join("\n");
        assert_eq!((done, failed), (0, 1), "{mode}: {logs}");
        assert_eq!(read_string(&theirs), "theirs", "{mode}: {logs}");
        assert_eq!(std::fs::read(&src).unwrap(), vec![b's'; 1000], "{mode}");
        assert!(logs.contains("The encoded file is kept at"), "{logs}");
    }
}

/// A file already in an output folder inside an added folder may be an
/// original, so no overwrite answer replaces it.
#[test]
fn a_file_in_an_output_folder_inside_an_input_folder_is_kept() {
    setup();
    for (mode, staged) in [("folder", false), ("folder", true), ("beside", false)] {
        let dir = tempfile::tempdir().unwrap();
        let out = dir
            .path()
            .join(if mode == "folder" { "out" } else { "output" });
        std::fs::create_dir_all(&out).unwrap();
        let theirs = out.join("STUBSRC-kept.mkv");
        std::fs::write(&theirs, b"theirs").unwrap();
        let mut queue = vec![source(&dir.path().join("STUBSRC-kept.avi"))];
        let sink = Sink::default();
        let mut ctrl = Control::new(&sink, "yes");
        ctrl.inputs = vec![dir.path().to_path_buf()];
        let s = settings(mode, &out, "libx264", "h264");
        let (done, failed, skipped, _) = if staged {
            run_remote_output(&sink, &ctrl, &mut queue, &s, wave(1))
        } else {
            run(&sink, &ctrl, &mut queue, &s, local_plan(1))
        };

        let logs = sink.logs.lock().unwrap().join("\n");
        assert_eq!((done, failed, skipped), (0, 0, 1), "{mode}: {logs}");
        assert_eq!(read_string(&theirs), "theirs", "{mode}");
        assert!(logs.contains("Kept: "), "{mode}: {logs}");
        assert!(ctrl.prompts.lock().unwrap().is_empty(), "{mode}");
    }
}

/// Replace mode has no output folder: another file at the output name is
/// still asked about.
#[test]
fn replace_mode_still_asks_inside_an_input_folder() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("STUBSRC-ask.mkv"), b"theirs").unwrap();
    let mut queue = vec![source(&dir.path().join("STUBSRC-ask.avi"))];
    let sink = Sink::default();
    let mut ctrl = Control::new(&sink, "yes");
    ctrl.inputs = vec![dir.path().to_path_buf()];
    let s = settings("replace", dir.path(), "libx264", "h264");
    let (done, ..) = run(&sink, &ctrl, &mut queue, &s, local_plan(1));
    assert_eq!(done, 1);
    assert_eq!(ctrl.prompts.lock().unwrap().len(), 1);
}

/// The same for a file that turns up while a staged encode runs.
#[test]
fn a_file_appearing_in_a_nested_output_folder_is_not_replaced() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let theirs = out.join("STUBSRC-LATER.mkv");
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("output-safety");
    std::fs::write(
        root.join("0_STUBSRC-LATER.avi.dest"),
        theirs.to_string_lossy().as_bytes(),
    )
    .unwrap();
    let mut queue = vec![source(&dir.path().join("STUBSRC-LATER.avi"))];
    let sink = Sink::default();
    let mut ctrl = Control::new(&sink, "yes");
    ctrl.inputs = vec![dir.path().to_path_buf()];
    let s = settings("folder", &out, "libx264", "h264");
    let (done, ..) = run_remote_output(&sink, &ctrl, &mut queue, &s, wave(1));

    let logs = sink.logs.lock().unwrap().join("\n");
    assert_eq!(done, 0, "{logs}");
    assert_eq!(read_string(&theirs), "theirs", "{logs}");
    assert!(ctrl.prompts.lock().unwrap().is_empty(), "{logs}");
}

/// An original that is in the queue but not in this batch (a Failed row in
/// the GUI) is not replaced by another row's output.
#[test]
fn an_original_outside_the_batch_is_never_replaced() {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir_all(&out).unwrap();
    let original = out.join("STUBSRC-row.mkv");
    std::fs::write(&original, b"an original").unwrap();
    let mut queue = vec![source(&dir.path().join("STUBSRC-row.avi"))];
    let sink = Sink::default();
    let mut ctrl = Control::new(&sink, "yes");
    ctrl.originals = Mutex::new(vec![original.clone()]);
    let s = settings("folder", &out, "libx264", "h264");
    let (done, failed, ..) = run(&sink, &ctrl, &mut queue, &s, local_plan(1));

    let logs = sink.logs.lock().unwrap().join("\n");
    assert_eq!((done, failed), (0, 1), "{logs}");
    assert_eq!(read_string(&original), "an original", "{logs}");
}

/// The user adds the file, or its folder, to the queue after the overwrite
/// was approved and before the encode is installed. It is left alone.
#[test]
fn a_file_or_folder_added_during_the_encode_is_not_replaced() {
    setup();
    for (mode, staged, folder) in [
        ("folder", false, false),
        ("folder", false, true),
        ("folder", true, false),
        ("folder", true, true),
        ("replace", false, false),
        ("replace", true, false),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let out = if mode == "folder" {
            dir.path().join("out")
        } else {
            dir.path().to_path_buf()
        };
        std::fs::create_dir_all(&out).unwrap();
        // Replace mode needs an output name that differs from the source's.
        let src = dir.path().join("STUBSRC-added.avi");
        let theirs = out.join("STUBSRC-added.mkv");
        std::fs::write(&theirs, b"theirs").unwrap();
        let mut queue = vec![source(&src)];
        let sink = Sink::default();
        let mut ctrl = Control::new(&sink, "yes");
        if folder {
            ctrl.folder_at_prompt = Some(out.clone());
        } else {
            ctrl.queued_at_prompt = Some(theirs.clone());
        }
        let s = settings(mode, &out, "libx264", "h264");
        let (done, ..) = if !staged {
            run(&sink, &ctrl, &mut queue, &s, local_plan(1))
        } else if mode == "folder" {
            run_remote_output(&sink, &ctrl, &mut queue, &s, wave(1))
        } else {
            run(&sink, &ctrl, &mut queue, &s, wave(1))
        };

        let case = format!("{mode} staged={staged} folder={folder}");
        let logs = sink.logs.lock().unwrap().join("\n");
        assert_eq!(done, 0, "{case}: {logs}");
        assert_eq!(read_string(&theirs), "theirs", "{case}: {logs}");
        assert_eq!(std::fs::read(&src).unwrap(), vec![b's'; 1000], "{case}");
    }
}
