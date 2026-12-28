//! An ffmpeg that stops making progress and ignores SIGTERM, as ffmpeg 6.1
//! does after a failed MP4 header: Cancel ends it, and so does the stall limit.
//! Real encode loop, stub ffmpeg.

#![cfg(target_os = "linux")]

use histv_lib::encoder::{run_encode_loop, BatchSettings, EncoderInfo};
use histv_lib::events::{BatchControl, EventSink};
use histv_lib::queue::{add_paths_to_queue, QueueItem, QueueItemStatus};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Default)]
struct Sink(Mutex<Vec<String>>);

impl EventSink for Sink {
    fn log(&self, m: &str) {
        self.0.lock().unwrap().push(m.to_string());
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

static CANCEL: AtomicBool = AtomicBool::new(false);

struct Control;

impl BatchControl for Control {
    fn should_cancel_current(&self) -> bool {
        CANCEL.load(SeqCst)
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

/// Running, as opposed to gone or waiting to be reaped.
fn running(pid: u32) -> bool {
    std::fs::read_to_string(format!("/proc/{pid}/stat"))
        .is_ok_and(|s| !s.rsplit(") ").next().is_some_and(|r| r.starts_with('Z')))
}

fn names(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != "ffmpeg_logs")
        .collect()
}

/// Run one file, cancelling after `cancel_after`. Returns how long it took.
async fn run(root: &Path, cancel_after: Option<Duration>) -> (Duration, QueueItemStatus, String) {
    let (media, pid_file) = (root.join("media"), root.join("pid"));
    let _ = std::fs::remove_file(&pid_file);
    let source = media.join("STUBSRC.mkv");
    std::fs::write(&source, b"source").unwrap();
    let mut queue = Vec::new();
    add_paths_to_queue(&mut queue, &[source.to_string_lossy().into_owned()]);
    queue[0].probe.video_codec = "h264".into();
    queue[0].probe.video_bitrate_mbps = 40.0;
    queue[0].probe.duration_secs = 10.0;
    let settings = BatchSettings {
        compatibility_mode: false,
        preserve_av1: false,
        precision_mode: false,
        output_folder: media.to_string_lossy().into_owned(),
        output_mode: "replace".into(),
        threshold: 4.0,
        qp_i: 20,
        qp_p: 22,
        crf_val: 20,
        rate_control_mode: "QP".into(),
        pix_fmt: "yuv420p".into(),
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
        video_encoder: "libx264".into(),
        codec_family: "h264".into(),
        audio_encoder: "auto".into(),
        audio_cap: 640,
        output_container: "auto".into(),
    };
    let encoders = [EncoderInfo {
        name: "libx264".into(),
        codec_family: "h264".into(),
        is_hardware: false,
    }];
    let sink = Sink::default();
    let started = Instant::now();
    let batch = run_encode_loop(
        &sink, &Control, &mut queue, &settings, &encoders, None, None,
    );
    let canceller = async {
        if let Some(after) = cancel_after {
            tokio::time::sleep(after).await;
            CANCEL.store(true, SeqCst);
        }
    };
    tokio::time::timeout(Duration::from_secs(40), async {
        tokio::join!(batch, canceller)
    })
    .await
    .expect("the batch hung");
    let took = started.elapsed();
    let pid: u32 = std::fs::read_to_string(&pid_file)
        .expect("ffmpeg ran")
        .trim()
        .parse()
        .unwrap();
    assert!(!running(pid), "ffmpeg {pid} is still running");
    assert_eq!(std::fs::read(&source).unwrap(), b"source");
    assert_eq!(names(&media), ["STUBSRC.mkv"]);
    let log = sink.0.lock().unwrap().join("\n");
    (took, queue[0].status.clone(), log)
}

#[tokio::test(flavor = "multi_thread")]
async fn an_ffmpeg_that_ignores_sigterm_is_still_ended() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("stalled-ffmpeg");
    let _ = std::fs::remove_dir_all(&root);
    let (bin, media) = (root.join("bin"), root.join("media"));
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&media).unwrap();
    let stub = bin.join("ffmpeg");
    let script = format!(
        r#"#!/bin/sh
case "$*" in *STUBSRC*) ;; *) exit 0 ;; esac
for last in "$@"; do :; done
printf partial > "$last"
trap '' TERM INT
echo $$ > "{pid}"
exec sleep 60
"#,
        pid = root.join("pid").display()
    );
    std::fs::write(&stub, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    histv_lib::ffmpeg::init(Some(&bin), None, &Sink::default());

    // Cancel: five seconds to leave on "q", then SIGKILL.
    let (took, status, log) = run(&root, Some(Duration::from_secs(2))).await;
    assert!(took < Duration::from_secs(20), "{took:?}\n{log}");
    assert_eq!(status, QueueItemStatus::Cancelled, "{log}");

    // No progress at all, and nobody cancels.
    CANCEL.store(false, SeqCst);
    std::env::set_var("HISTV_STALL_SECS", "3");
    let (took, status, log) = run(&root, None).await;
    assert!(took < Duration::from_secs(20), "{took:?}\n{log}");
    assert_eq!(status, QueueItemStatus::Failed, "{log}");
    assert!(log.contains("made no progress"), "{log}");
}
