//! An output whose picture does not decode at the source's size keeps the
//! source, and sizes `av1_vaapi` would pad go to `libsvtav1`.
//!
//! The last test needs a padding `av1_vaapi` and skips without one.

#![cfg(unix)]

mod common;

use histv_lib::completeness::{verify, Check};
use histv_lib::encoder::{detect_encoders, run_encode_loop, BatchSettings, EncoderInfo};
use histv_lib::events::{BatchControl, EventSink};
use histv_lib::probe::probe_file;
use histv_lib::queue::{QueueItem, QueueItemStatus};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Mutex;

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

struct Control;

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
        false
    }
    fn set_hw_fallback_offered(&self) {}
    fn fallback_prompt(&self, _: &str) -> String {
        "yes".to_string()
    }
}

fn ffmpeg(args: &[&str]) {
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y"])
        .args(args)
        .output()
        .expect("ffmpeg");
    assert!(
        out.status.success(),
        "ffmpeg {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// The size of the first decoded picture, which the container need not report.
fn decoded_size(path: &Path) -> String {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0"])
        .args(["-read_intervals", "%+2", "-show_entries"])
        .args(["frame=width,height", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .expect("ffprobe");
    let text = String::from_utf8_lossy(&out.stdout);
    let first = text.lines().next().unwrap_or("");
    first.split(',').take(2).collect::<Vec<_>>().join("x")
}

/// `name` in `dir`: a test picture of `size`, with `extra` output options.
fn clip(dir: &Path, name: &str, size: &str, extra: &[&str]) -> PathBuf {
    let path = dir.join(name);
    let input = format!("testsrc2=s={size}:r=25:d=1");
    let mut args = vec!["-f", "lavfi", "-i", &input];
    args.extend(extra);
    args.push(path.to_str().unwrap());
    ffmpeg(&args);
    path
}

fn convert_to(source: &Path, out: &Path, extra: &[&str]) {
    let mut args = vec!["-i", source.to_str().unwrap()];
    args.extend(extra);
    args.push(out.to_str().unwrap());
    ffmpeg(&args);
}

async fn check(source: &Path, output: &Path) -> Result<(), String> {
    let check = Check {
        source,
        output,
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
        duration_secs: 0.0,
    };
    verify(&check, &Control, &Sink::default()).await
}

const H264: &[&str] = &["-c:v", "libx264", "-pix_fmt", "yuv420p"];

#[tokio::test]
async fn a_padded_or_scaled_picture_keeps_the_original() {
    if !common::require_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let source = clip(dir.path(), "source.mkv", "1366x768", H264);
    for (name, filter, size) in [
        ("padded.mkv", "pad=1408:768", "1408x768"),
        ("cut.mkv", "crop=1360:768", "1360x768"),
    ] {
        let output = dir.path().join(name);
        convert_to(&source, &output, &["-vf", filter, "-c:v", "libx264"]);
        let why = check(&source, &output).await.expect_err(name);
        assert!(why.contains(size) && why.contains("1366x768"), "{why}");
    }
    let same = dir.path().join("same.mkv");
    convert_to(&source, &same, H264);
    assert_eq!(check(&source, &same).await, Ok(()));
}

#[tokio::test]
async fn an_intended_turn_or_even_padding_passes() {
    if !common::require_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let flat = clip(dir.path(), "flat.mp4", "640x360", H264);
    let turned = dir.path().join("turned.mp4");
    common::quarter_turn(&flat, &turned);
    // Re-encoding turns the pixels; copying keeps the matrix.
    for (name, extra, size) in [
        ("pixels.mp4", H264, "360x640"),
        ("copy.mp4", &["-c", "copy"][..], "640x360"),
    ] {
        let output = dir.path().join(name);
        convert_to(&turned, &output, extra);
        assert_eq!(decoded_size(&output), size);
        assert_eq!(check(&turned, &output).await, Ok(()), "{name}");
    }
    // An animation of odd size is padded to even.
    let gif = clip(dir.path(), "odd.gif", "101x75", &[]);
    let output = dir.path().join("gif.mp4");
    let mut extra = vec!["-vf", "pad=ceil(iw/2)*2:ceil(ih/2)*2"];
    extra.extend(H264);
    convert_to(&gif, &output, &extra);
    assert_eq!(check(&gif, &output).await, Ok(()));
}

fn av1(padding_hardware: bool) -> Vec<EncoderInfo> {
    let mut list = vec![EncoderInfo {
        name: "libsvtav1".into(),
        codec_family: "av1".into(),
        is_hardware: false,
        pads_sizes: false,
    }];
    if padding_hardware {
        list.push(EncoderInfo {
            name: "av1_vaapi".into(),
            codec_family: "av1".into(),
            is_hardware: true,
            pads_sizes: true,
        });
    }
    list
}

/// Replace an AV1 clip of `size`: its status, decoded size and the log.
async fn replace(size: &str, encoders: &[EncoderInfo]) -> (QueueItemStatus, String, String) {
    let dir = tempfile::tempdir().unwrap();
    let extra = ["-c:v", "libsvtav1", "-crf", "8", "-pix_fmt", "yuv420p"];
    let src = clip(dir.path(), "clip.mkv", size, &extra);
    let sink = Sink::default();
    let probe = probe_file(src.to_str().unwrap(), &sink)
        .await
        .expect("probe");
    let mut queue = vec![QueueItem {
        full_path: src.to_string_lossy().into_owned(),
        file_name: "clip.mkv".into(),
        base_name: "clip".into(),
        status: QueueItemStatus::Pending,
        source_bytes: std::fs::metadata(&src).unwrap().len(),
        probe,
    }];
    let settings = BatchSettings {
        output_folder: "output".into(),
        output_mode: "replace".into(),
        threshold: 0.3,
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
        precision_mode: false,
        compatibility_mode: false,
        preserve_av1: true,
        force_local: false,
        full_colour: String::new(),
        interlaced: String::new(),
        video_encoder: "auto".into(),
        codec_family: "auto".into(),
        audio_encoder: "auto".into(),
        audio_cap: 640,
        output_container: "auto".into(),
        choice: Default::default(),
        fault: None,
    };
    run_encode_loop(&sink, &Control, &mut queue, &settings, encoders, None, None).await;
    let log = sink.0.lock().unwrap().join("\n");
    (queue[0].status.clone(), decoded_size(&src), log)
}

#[tokio::test]
async fn a_size_the_hardware_would_pad_goes_to_software() {
    if !common::require_ffmpeg() || !common::has_encoder("libsvtav1") {
        common::skipped("no ffmpeg with libsvtav1");
        return;
    }
    let (status, size, log) = replace("854x480", &av1(true)).await;
    assert_eq!(status, QueueItemStatus::Done, "{log}");
    assert_eq!(size, "854x480");
    assert!(log.contains("using libsvtav1"), "{log}");
    assert!(!log.contains("-c:v av1_vaapi"), "{log}");
}

#[tokio::test]
async fn real_av1_vaapi_keeps_every_size() {
    if !common::require_ffmpeg() {
        return;
    }
    let (encoders, _) = detect_encoders(&Sink::default()).await;
    if !encoders
        .iter()
        .any(|e| e.name == "av1_vaapi" && e.pads_sizes)
    {
        return eprintln!("skipped: no padding av1_vaapi");
    }
    for (size, hardware) in [
        ("1280x720", true),
        ("640x384", true),
        ("854x480", false),
        ("1366x768", false),
        ("720x576", false),
        ("1920x1080", false),
    ] {
        let (status, decoded, log) = replace(size, &encoders).await;
        assert_eq!(status, QueueItemStatus::Done, "{size}\n{log}");
        assert_eq!(decoded, size, "{log}");
        assert_eq!(log.contains("-c:v av1_vaapi"), hardware, "{size}\n{log}");
    }
}
