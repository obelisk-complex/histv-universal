//! The picture an output decodes to is the size of the source's, or the source
//! is kept. Sizes a hardware AV1 encoder cannot write exactly go to libsvtav1.
//!
//! The VAAPI tests skip when no `av1_vaapi` device answers.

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

fn run(args: &[&str]) -> std::process::Output {
    let out = Command::new("ffmpeg")
        .args(["-nostdin"])
        .args(args)
        .output()
        .expect("ffmpeg");
    assert!(
        out.status.success(),
        "ffmpeg {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out
}

/// What the first frame of `path` decodes to, whatever its header says.
fn decoded(path: &Path) -> String {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
        .args(["frame=width,height", "-of", "csv=p=0:s=x"])
        .arg(path)
        .output()
        .expect("ffprobe");
    let shown = String::from_utf8_lossy(&out.stdout).into_owned();
    let line = shown.lines().next().unwrap_or_default();
    line.trim_end_matches('x').to_string()
}

fn clip(dir: &Path, name: &str, size: &str, encode: &[&str]) -> PathBuf {
    let path = dir.join(name);
    let input = format!("testsrc2=s={size}:r=25:d=1");
    let mut args = vec!["-v", "error", "-y", "-f", "lavfi", "-i", &input];
    args.extend(encode);
    args.push(path.to_str().unwrap());
    run(&args);
    path
}

fn reencode(source: &Path, name: &str, filter: &str) -> PathBuf {
    let path = source.with_file_name(name);
    run(&[
        "-v",
        "error",
        "-y",
        "-i",
        source.to_str().unwrap(),
        "-vf",
        filter,
        "-c:v",
        "ffv1",
        path.to_str().unwrap(),
    ]);
    path
}

async fn checked(source: &Path, output: &Path) -> Result<(), String> {
    let check = Check {
        accepted: Default::default(),
        source,
        output,
        threads: 0,
        low_priority: false,
        webp: None,
        compat: false,
        may_lose_colour: false,
        duration_secs: 0.0,
    };
    verify(&check, &Control, &Sink::default()).await
}

#[tokio::test]
async fn a_padded_or_cropped_picture_keeps_the_original() {
    if !common::require_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let source = clip(dir.path(), "a.mkv", "320x240", &["-c:v", "ffv1"]);
    let same = reencode(&source, "same.mkv", "null");
    assert_eq!(checked(&source, &same).await, Ok(()));
    for (filter, size) in [("pad=320:256", "320x256"), ("crop=320:224", "320x224")] {
        let got = checked(&source, &reencode(&source, "off.mkv", filter)).await;
        let why = format!("the output picture is {size} and the original is 320x240");
        assert_eq!(got, Err(why));
    }
}

#[tokio::test]
async fn an_odd_size_rounded_up_to_even_is_the_whole_picture() {
    if !common::require_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    // testsrc2 only makes even sizes, so the odd one is cut from a larger one.
    let encode = [
        "-vf",
        "format=yuv444p,crop=321:241:0:0:exact=1",
        "-c:v",
        "ffv1",
    ];
    let source = clip(dir.path(), "a.mkv", "400x300", &encode);
    assert_eq!(decoded(&source), "321x241");
    let even = reencode(&source, "even.mkv", "pad=322:242");
    assert_eq!(checked(&source, &even).await, Ok(()));
    let over = reencode(&source, "over.mkv", "pad=324:242");
    assert!(checked(&source, &over).await.is_err());
}

#[tokio::test]
async fn a_turned_source_written_upright_is_the_same_picture() {
    if !common::require_ffmpeg() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let stored = clip(dir.path(), "stored.mp4", "320x240", &["-c:v", "libx264"]);
    let source = dir.path().join("a.mp4");
    common::quarter_turn(&stored, &source);
    let upright = reencode(&source, "upright.mkv", "null");
    assert_eq!(decoded(&upright), "240x320");
    assert_eq!(checked(&source, &upright).await, Ok(()));
    // Turned back to lie as stored, it is no longer the shown picture.
    let flat = reencode(&source, "flat.mkv", "transpose=1");
    assert!(checked(&source, &flat).await.is_err());
}

/// An odd size is padded to even, and a forced encoder of another codec family
/// than the source's gets that codec's MP4 tag. ffmpeg 6.1 never exits when
/// handed `hvc1` for AV1, and fails when handed it for H.264.
#[tokio::test]
async fn a_forced_software_encoder_takes_odd_sizes_and_mp4() {
    if !common::require_ffmpeg() {
        return;
    }
    // As the app does before any batch, for the flags this ffmpeg takes.
    detect_encoders(&Sink::default()).await;
    for (encoder, family) in [
        ("libx264", "h264"),
        ("libx265", "hevc"),
        ("libsvtav1", "av1"),
    ] {
        if !common::has_encoder(encoder) {
            common::skipped(&format!("no {encoder}"));
            continue;
        }
        let encoders = [EncoderInfo {
            name: encoder.into(),
            codec_family: family.into(),
            is_hardware: false,
        }];
        let dir = tempfile::tempdir().unwrap();
        let odd = [
            "-vf",
            "format=yuv422p,crop=321:241:0:0:exact=1",
            "-c:v",
            "ffv1",
        ];
        let odd = clip(dir.path(), "odd.mkv", "400x300", &odd);
        let (status, log) = replace_file(&odd, encoder, &encoders).await;
        assert_eq!(status, QueueItemStatus::Done, "{encoder}\n{log}");
        assert_eq!(decoded(&odd), "322x242", "{encoder}");

        let mp4 = [
            "-c:v",
            "libx265",
            "-x265-params",
            "log-level=error",
            "-crf",
            "8",
        ];
        let mp4 = clip(dir.path(), "a.mp4", "640x360", &mp4);
        let (status, log) = replace_file(&mp4, encoder, &encoders).await;
        assert_eq!(status, QueueItemStatus::Done, "{encoder}\n{log}");
    }
}

async fn av1_vaapi() -> Option<Vec<EncoderInfo>> {
    if !common::require_ffmpeg() {
        return None;
    }
    let (encoders, _) = detect_encoders(&Sink::default()).await;
    if encoders.iter().any(|e| e.name == "av1_vaapi") {
        Some(encoders)
    } else {
        eprintln!("skipped: no av1_vaapi device");
        None
    }
}

/// Replace an AV1 source of `size`, returning what now decodes and the log.
async fn replace(size: &str, encoders: &[EncoderInfo]) -> (QueueItemStatus, String, String) {
    let dir = tempfile::tempdir().unwrap();
    let encode = ["-c:v", "libsvtav1", "-crf", "8"];
    let src = clip(dir.path(), "clip.mkv", size, &encode);
    let (status, log) = replace_file(&src, "auto", encoders).await;
    (status, decoded(&src), log)
}

/// Replace `src` using `encoder`.
async fn replace_file(
    src: &Path,
    encoder: &str,
    encoders: &[EncoderInfo],
) -> (QueueItemStatus, String) {
    let name = src.file_name().unwrap().to_string_lossy().into_owned();
    let sink = Sink::default();
    let probe = probe_file(src.to_str().unwrap(), &sink)
        .await
        .expect("probe");
    let mut queue = vec![QueueItem {
        full_path: src.to_string_lossy().into_owned(),
        file_name: name,
        base_name: src.file_stem().unwrap().to_string_lossy().into_owned(),
        status: QueueItemStatus::Pending,
        source_bytes: std::fs::metadata(src).unwrap().len(),
        probe,
    }];
    let settings = BatchSettings {
        output_folder: String::new(),
        output_mode: "replace".into(),
        threshold: 1.0,
        qp_i: 20,
        qp_p: 22,
        crf_val: 20,
        rate_control_mode: "QP".into(),
        pix_fmt: "p010le".into(),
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
        data_loss: "ask".into(),
        listed_losses: None,
        local_tmp: None,
        video_encoder: encoder.into(),
        codec_family: "auto".into(),
        audio_encoder: "auto".into(),
        audio_cap: 640,
        output_container: "auto".into(),
    };
    let settings = BatchSettings {
        threshold: 0.5,
        ..settings
    };
    run_encode_loop(&sink, &Control, &mut queue, &settings, encoders, None, None).await;
    let log = sink.logs.lock().unwrap().join("\n");
    (queue[0].status.clone(), log)
}

#[tokio::test]
async fn a_size_vaapi_av1_cannot_write_goes_to_libsvtav1() {
    let Some(encoders) = av1_vaapi().await else {
        return;
    };
    // AMD VCN 4 pads these; a device that writes them exactly keeps them.
    let dir = tempfile::tempdir().unwrap();
    for size in ["1366x768", "1920x1080"] {
        let source = clip(dir.path(), "a.mkv", size, &["-c:v", "ffv1"]);
        let hardware = dir.path().join("hw.mkv");
        run(&[
            "-v",
            "error",
            "-y",
            "-vaapi_device",
            "/dev/dri/renderD128",
            "-i",
            source.to_str().unwrap(),
            "-vf",
            "format=nv12,hwupload",
            "-c:v",
            "av1_vaapi",
            hardware.to_str().unwrap(),
        ]);
        let exact = decoded(&hardware) == size;
        assert_eq!(
            checked(&source, &hardware).await.is_ok(),
            exact,
            "{size} decodes as {}",
            decoded(&hardware)
        );

        let (status, shown, log) = replace(size, &encoders).await;
        assert_eq!(status, QueueItemStatus::Done, "{log}");
        assert_eq!(shown, size, "{log}");
        assert_eq!(log.contains("using libsvtav1"), !exact, "{size}\n{log}");
    }
}

#[tokio::test]
async fn a_size_vaapi_av1_writes_exactly_stays_on_the_hardware() {
    let Some(encoders) = av1_vaapi().await else {
        return;
    };
    let (status, shown, log) = replace("1280x720", &encoders).await;
    assert_eq!(status, QueueItemStatus::Done, "{log}");
    assert_eq!(shown, "1280x720", "{log}");
    assert!(log.contains("av1_vaapi"), "{log}");
    assert!(!log.contains("using libsvtav1"), "{log}");
}
