//! The read through the queue before a batch: what it reads, what it shows
//! while reading, and that it can be stopped.

mod common;

use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use histv_lib::encoder::{BatchRequest, BatchSettings, EncoderInfo};
use histv_lib::events::{BatchControl, EventSink};
use histv_lib::queue::{add_paths_to_queue, QueueItem};

#[derive(Default)]
struct Sink(Mutex<Vec<String>>, AtomicUsize);

impl EventSink for Sink {
    fn check_progress(&self, step: &str, _: f64) {
        self.1.fetch_add(1, Ordering::SeqCst);
        let mut steps = self.0.lock().unwrap();
        if steps.last().map(String::as_str) != Some(step) {
            steps.push(step.to_string());
        }
    }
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

struct Control(bool);

impl BatchControl for Control {
    fn should_cancel_current(&self) -> bool {
        false
    }
    fn should_cancel_all(&self) -> bool {
        self.0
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
        "no".into()
    }
    fn hw_fallback_offered(&self) -> bool {
        false
    }
    fn set_hw_fallback_offered(&self) {}
    fn fallback_prompt(&self, _: &str) -> String {
        "no".into()
    }
}

/// A probed file of one second.
fn queued(dir: &Path, name: &str, pix_fmt: &str) -> Vec<QueueItem> {
    let path = dir.join(name);
    let done = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i"])
        .arg("testsrc=size=320x240:rate=25:duration=1")
        .args(["-f", "lavfi", "-i", "sine=duration=1", "-c:v", "libx264"])
        .args(["-b:v", "8M", "-pix_fmt", pix_fmt, "-c:a", "aac"])
        .arg(&path)
        .status()
        .unwrap();
    assert!(done.success());
    let mut queue = Vec::new();
    add_paths_to_queue(&mut queue, &[path.to_string_lossy().into_owned()]);
    let rt = tokio::runtime::Runtime::new().unwrap();
    queue[0].probe = rt
        .block_on(histv_lib::probe::probe_file(
            &queue[0].full_path,
            &Sink::default(),
        ))
        .unwrap();
    queue
}

fn settings(data_loss: &str, full_colour: &str) -> BatchSettings {
    let mut settings: BatchSettings = serde_json::from_value::<BatchRequest>(serde_json::json!({
        "outputMode": "replace",
        "targetBitrate": 0.001,
        "videoEncoder": "libx264",
        "codecFamily": "h264",
    }))
    .unwrap()
    .into_batch_settings();
    settings.data_loss = data_loss.into();
    settings.full_colour = full_colour.into();
    settings
}

fn ask(
    queue: &[QueueItem],
    settings: &BatchSettings,
    encoders: &[EncoderInfo],
    stop: bool,
) -> (histv_lib::fidelity::Questions, Vec<String>) {
    let sink = Sink::default();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let found = rt.block_on(histv_lib::fidelity::questions(
        queue,
        settings,
        encoders,
        &Control(stop),
        &sink,
    ));
    let steps = sink.0.into_inner().unwrap();
    (found, steps)
}

#[test]
fn a_file_is_read_once_with_its_progress_shown() {
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let queue = queued(dir.path(), "once.mkv", "yuv420p");
    let settings = settings("ask", "");
    let (_, steps) = ask(&queue, &settings, &[], false);
    assert_eq!(steps, ["Reading once.mkv (1 of 1)"]);
    let (_, steps) = ask(&queue, &settings, &[], false);
    assert!(steps.is_empty(), "read again: {steps:?}");
}

#[test]
fn a_stopped_read_is_reported_and_not_kept() {
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let queue = queued(dir.path(), "stopped.mkv", "yuv420p");
    let settings = settings("ask", "");
    let (found, _) = ask(&queue, &settings, &[], true);
    assert!(found.cancelled);
    let (found, steps) = ask(&queue, &settings, &[], false);
    assert!(!found.cancelled);
    assert!(!steps.is_empty(), "a stopped read was kept");
}

#[test]
fn nothing_is_read_where_the_answer_is_already_given() {
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let queue = queued(dir.path(), "answered.mkv", "yuv420p");
    for answer in ["convert", "keep", "skip"] {
        let (found, steps) = ask(&queue, &settings(answer, ""), &[], false);
        assert!(found.losses.is_empty() && steps.is_empty(), "{steps:?}");
    }
}

#[test]
fn losses_wait_for_the_answer_that_changes_them() {
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let queue = queued(dir.path(), "colour.mkv", "yuv444p");
    let encoders = [EncoderInfo {
        name: "h264_nvenc".into(),
        codec_family: "h264".into(),
        is_hardware: true,
        pads_sizes: false,
    }];
    let mut unanswered = settings("ask", "ask");
    unanswered.video_encoder = "h264_nvenc".into();
    let (found, steps) = ask(&queue, &unanswered, &encoders, false);
    assert_eq!(found.colour_files, 1);
    assert!(found.losses_pending);
    assert!(steps.is_empty(), "{steps:?}");

    let mut answered = unanswered.clone();
    answered.full_colour = "preserve".into();
    let (found, steps) = ask(&queue, &answered, &encoders, false);
    assert!(!found.losses_pending);
    assert!(!steps.is_empty());
}

/// 4:2:2 has more colour than a graphics card keeps here, as 4:4:4 does.
#[test]
fn a_422_file_is_asked_about() {
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let queue = queued(dir.path(), "camera.mkv", "yuv422p10le");
    let encoders = [EncoderInfo {
        name: "h264_nvenc".into(),
        codec_family: "h264".into(),
        is_hardware: true,
        pads_sizes: false,
    }];
    let mut unanswered = settings("ask", "ask");
    unanswered.video_encoder = "h264_nvenc".into();
    let (found, _) = ask(&queue, &unanswered, &encoders, false);
    assert_eq!(found.colour_files, 1);
}

/// Interlacing that begins late is asked about before the batch too.
#[test]
fn a_file_interlaced_later_on_is_asked_about() {
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let mut all = Vec::new();
    for (n, order) in ["prog", "tff"].iter().enumerate() {
        let part = dir.path().join(format!("part{n}.ts"));
        let done = Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i"])
            .arg("testsrc2=s=320x240:r=25:d=4")
            .args(["-vf", &format!("setfield={order}"), "-c:v", "mpeg2video"])
            .args(["-flags", if n == 0 { "+low_delay" } else { "+ildct+ilme" }])
            .args([
                "-b:v",
                "4M",
                "-bf",
                "0",
                "-output_ts_offset",
                &(n * 4).to_string(),
            ])
            .arg(&part)
            .status()
            .unwrap();
        assert!(done.success());
        all.extend(std::fs::read(&part).unwrap());
    }
    let path = dir.path().join("late.ts");
    std::fs::write(&path, all).unwrap();
    let mut queue = Vec::new();
    add_paths_to_queue(&mut queue, &[path.to_string_lossy().into_owned()]);
    let rt = tokio::runtime::Runtime::new().unwrap();
    queue[0].probe = rt
        .block_on(histv_lib::probe::probe_file(
            &queue[0].full_path,
            &Sink::default(),
        ))
        .unwrap();
    let mut unanswered = settings("ask", "");
    unanswered.interlaced = "ask".into();
    unanswered.video_encoder = "libx265".into();
    unanswered.codec_family = "hevc".into();
    let (found, _) = ask(&queue, &unanswered, &[], false);
    assert_eq!(found.interlaced_files, 1);
}
