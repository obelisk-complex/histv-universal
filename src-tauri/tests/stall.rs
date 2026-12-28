//! An ffmpeg that stops making progress is killed, ignoring SIGTERM or not, and
//! the original is left alone. Real encode loop, stub ffmpeg.

#![cfg(unix)]

use histv_lib::encoder::{run_encode_loop, BatchSettings};
use histv_lib::events::{BatchControl, EventSink};
use histv_lib::queue::{add_paths_to_queue, QueueItem, QueueItemStatus};
use std::path::PathBuf;
use std::sync::Mutex;

/// Replace mode asks ffprobe about the source, so it has to be a video.
const SOURCE: &[u8] = include_bytes!("fixtures/intra_only.h265");

/// An ffmpeg has been started.
static SPAWNED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[derive(Default)]
struct Sink(Mutex<Vec<String>>);

impl EventSink for Sink {
    fn log(&self, m: &str) {
        if m.contains("ffmpeg PID") {
            SPAWNED.store(true, std::sync::atomic::Ordering::SeqCst);
        }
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

/// `answer` is what the user says to the offer of a software encoder.
struct Control {
    answer: &'static str,
    offered: std::sync::atomic::AtomicBool,
    prompts: std::sync::atomic::AtomicU32,
    /// When the pause flag was first read, if this run is to be paused.
    pause: Option<Mutex<Option<std::time::Instant>>>,
}

impl BatchControl for Control {
    fn should_cancel_current(&self) -> bool {
        false
    }
    fn should_cancel_all(&self) -> bool {
        false
    }
    fn is_paused(&self) -> bool {
        let Some(pause) = &self.pause else {
            return false;
        };
        // With ffmpeg running: not paused at the first read, then paused for
        // longer than the limit.
        if !SPAWNED.load(std::sync::atomic::Ordering::SeqCst) {
            return false;
        }
        let mut since = pause.lock().unwrap();
        match *since {
            None => {
                *since = Some(std::time::Instant::now());
                false
            }
            Some(at) => at.elapsed().as_secs() < 3,
        }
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
        self.offered.load(std::sync::atomic::Ordering::SeqCst)
    }
    fn set_hw_fallback_offered(&self) {
        self.offered
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }
    fn fallback_prompt(&self, _: &str) -> String {
        self.prompts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.answer.into()
    }
}

fn settings(out: &std::path::Path) -> BatchSettings {
    BatchSettings {
        compatibility_mode: false,
        preserve_av1: false,
        precision_mode: false,
        output_folder: out.to_string_lossy().into_owned(),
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
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stuck_encode_is_killed_and_the_original_is_kept() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("stall");
    let _ = std::fs::remove_dir_all(&root);
    let (bin, media, out) = (root.join("bin"), root.join("media"), root.join("out"));
    for dir in [&bin, &media, &out] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let stub = bin.join("ffmpeg");
    // `exec`, so the process that ignores SIGTERM is the one spawned.
    std::fs::write(&stub, "#!/bin/sh\ntrap '' TERM\nexec sleep 60\n").unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    histv_lib::ffmpeg::init(Some(&bin), None, &Sink::default());
    std::env::set_var("HISTV_STALL_SECS", "2");

    let source = media.join("a.mkv");
    std::fs::write(&source, SOURCE).unwrap();
    let mut queue = Vec::new();
    add_paths_to_queue(&mut queue, &[source.to_string_lossy().into_owned()]);
    queue[0].probe.video_codec = "h264".into();
    queue[0].probe.video_bitrate_mbps = 40.0;
    queue[0].probe.duration_secs = 10.0;
    let settings = settings(&out);
    let sink = Sink::default();
    let control = Control {
        answer: "no",
        offered: Default::default(),
        prompts: Default::default(),
        pause: None,
    };
    let started = std::time::Instant::now();
    run_encode_loop(&sink, &control, &mut queue, &settings, &[], None, None).await;
    let log = sink.0.lock().unwrap().join("\n");
    assert!(started.elapsed().as_secs() < 30, "{log}");
    assert_eq!(queue[0].status, QueueItemStatus::Failed, "{log}");
    assert!(log.contains("made no progress"), "{log}");
    assert_eq!(std::fs::read(&source).unwrap(), SOURCE, "{log}");

    // An encode that is paused for longer than the limit is left to finish.
    std::fs::write(
        &stub,
        "#!/bin/sh\nsleep 4\nfor last in \"$@\"; do :; done\nprintf x > \"$last\"\n",
    )
    .unwrap();
    queue[0].status = QueueItemStatus::Pending;
    SPAWNED.store(false, std::sync::atomic::Ordering::SeqCst);
    let sink = Sink::default();
    let control = Control {
        answer: "no",
        offered: Default::default(),
        prompts: Default::default(),
        pause: Some(Default::default()),
    };
    run_encode_loop(&sink, &control, &mut queue, &settings, &[], None, None).await;
    let log = sink.0.lock().unwrap().join("\n");
    assert!(!log.contains("made no progress"), "{log}");
}

/// Very slow encoders can go many minutes between frames while working.
#[cfg(unix)]
#[test]
fn an_encode_that_is_working_without_output_is_left_to_finish() {
    // Its own process: the stall test above sets the stub and limit globally.
    let out = std::process::Command::new(std::env::current_exe().unwrap())
        .args(["--exact", "busy_encode", "--ignored", "--nocapture"])
        .output()
        .unwrap();
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{text}");
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "run by an_encode_that_is_working_without_output_is_left_to_finish"]
async fn busy_encode() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("busy");
    let _ = std::fs::remove_dir_all(&root);
    let (bin, media, out) = (root.join("bin"), root.join("media"), root.join("out"));
    for dir in [&bin, &media, &out] {
        std::fs::create_dir_all(dir).unwrap();
    }
    let stub = bin.join("ffmpeg");
    // Five seconds of computing before anything is written.
    std::fs::write(
        &stub,
        "#!/bin/sh\nend=$(($(date +%s) + 5))\nwhile [ $(date +%s) -lt $end ]; do\n\
         i=0; while [ $i -lt 20000 ]; do i=$((i+1)); done\ndone\n\
         for last in \"$@\"; do :; done\nprintf x > \"$last\"\n",
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    histv_lib::ffmpeg::init(Some(&bin), None, &Sink::default());
    std::env::set_var("HISTV_STALL_SECS", "2");

    let source = media.join("a.mkv");
    std::fs::write(&source, SOURCE).unwrap();
    let mut queue = Vec::new();
    add_paths_to_queue(&mut queue, &[source.to_string_lossy().into_owned()]);
    queue[0].probe.video_codec = "h264".into();
    queue[0].probe.video_bitrate_mbps = 40.0;
    queue[0].probe.duration_secs = 10.0;
    let sink = Sink::default();
    let control = Control {
        answer: "no",
        offered: Default::default(),
        prompts: Default::default(),
        pause: None,
    };
    run_encode_loop(
        &sink,
        &control,
        &mut queue,
        &settings(&out),
        &[],
        None,
        None,
    )
    .await;
    let log = sink.0.lock().unwrap().join("\n");
    assert!(!log.contains("made no progress"), "{log}");
}
