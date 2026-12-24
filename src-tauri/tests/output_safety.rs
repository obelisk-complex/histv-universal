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

use histv_lib::encoder::{run_encode_loop, BatchSettings, EncoderInfo};
use histv_lib::events::{BatchControl, EventSink};
use histv_lib::probe::ProbeResult;
use histv_lib::queue::{AudioStreamInfo, QueueItem, QueueItemStatus};
use histv_lib::staging::WaveItem;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, Once};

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
case "$in" in *HWFAIL*) case "$*" in *nvenc*) printf partial > "$last"; exit 1 ;; esac ;; esac
printf 'ENCODED:%s' "$in" > "$last"
exit 0
"#,
            real = real.display()
        );
        let stub = bin.join("ffmpeg");
        std::fs::write(&stub, script).unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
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
}

impl BatchControl for Control {
    fn should_cancel_current(&self) -> bool {
        false
    }
    fn should_cancel_all(&self) -> bool {
        false
    }
    fn is_paused(&self) -> bool {
        false
    }
    fn clear_cancel_current(&self) {}
    fn overwrite_always(&self) -> bool {
        false
    }
    fn set_overwrite_always(&self) {}
    fn overwrite_prompt(&self, _: &str) -> String {
        "yes".to_string()
    }
    fn hw_fallback_offered(&self) -> bool {
        self.fallback_offered.load(Ordering::SeqCst)
    }
    fn set_hw_fallback_offered(&self) {
        self.fallback_offered.store(true, Ordering::SeqCst)
    }
    fn fallback_prompt(&self, _: &str) -> String {
        "yes".to_string()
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
            }],
            duration_secs: 1.0,
            dovi_profile: None,
            dovi_bl_compat_id: None,
            has_hdr10plus: false,
            video_fps: 25.0,
            subtitle_stream_count: 0,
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
/// accepted. The offer is made once per batch, so the second file only fails.
fn second_hardware_failure(mode: &str, delete_source: bool) {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let first = dir.path().join("STUBSRC-HWFAIL-1.mkv");
    let second = dir.path().join("STUBSRC-HWFAIL-2.mkv");
    let mut queue = vec![source(&first), source(&second)];

    let sink = Sink::default();
    let ctrl = Control::default();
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
