//! A 10-bit source stays 10-bit, except in Compatibility mode. Where the
//! encoder cannot write 10-bit, the original is kept. Real ffmpeg encodes.

#![cfg(unix)]

use histv_lib::encoder::{run_encode_loop, BatchSettings, EncoderInfo};
use histv_lib::events::{BatchControl, EventSink};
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

fn dir(name: &str) -> PathBuf {
    let d = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("bit-depth")
        .join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A one-second 10-bit HEVC sample, SDR or PQ; a 16-bit APNG for `.apng`.
fn sample(path: &Path, hdr: bool) {
    if path.extension().is_some_and(|e| e == "apng") {
        let status = Command::new("ffmpeg")
            .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
            .arg("testsrc2=size=320x240:rate=25:duration=1,format=rgb48be")
            .args(["-c:v", "apng", "-plays", "0"])
            .arg(path)
            .status()
            .unwrap();
        assert!(status.success(), "could not make {path:?}");
        return;
    }
    let mut params = "log-level=error".to_string();
    if hdr {
        params.push_str(":colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc");
    }
    let status = Command::new("ffmpeg")
        .args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=320x240:rate=25:duration=1")
        .args(["-c:v", "libx265", "-preset", "ultrafast", "-qp", "4"])
        .args(["-pix_fmt", "yuv420p10le", "-x265-params", &params])
        .arg(path)
        .status()
        .unwrap();
    assert!(status.success(), "could not make {path:?}");
}

fn pix_fmt(path: &Path) -> String {
    let o = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "V:0", "-show_entries"])
        .args(["stream=pix_fmt", "-of", "default=nw=1:nk=1"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

struct Run {
    src: PathBuf,
    original: Vec<u8>,
    status: QueueItemStatus,
    log: String,
}

struct Case {
    name: &'static str,
    encoder: &'static str,
    family: &'static str,
    mode: &'static str,
    delete_source: bool,
    compat: bool,
    hdr: bool,
    file: &'static str,
}

const BASE: Case = Case {
    name: "",
    encoder: "libx265",
    family: "hevc",
    mode: "folder",
    delete_source: false,
    compat: false,
    hdr: false,
    file: "clip.mkv",
};

fn encode(case: Case) -> Run {
    let dir = dir(case.name);
    let src = dir.join(case.file);
    sample(&src, case.hdr);
    let original = std::fs::read(&src).unwrap();
    let out = dir.join("out");
    std::fs::create_dir_all(&out).unwrap();
    let sink = Sink::default();
    histv_lib::ffmpeg::init(None, None, &sink);
    let rt = tokio::runtime::Runtime::new().unwrap();
    let probe = rt
        .block_on(histv_lib::probe::probe_file(src.to_str().unwrap(), &sink))
        .unwrap();
    let mut queue = vec![QueueItem {
        full_path: src.to_string_lossy().into_owned(),
        file_name: case.file.into(),
        base_name: "clip".into(),
        status: QueueItemStatus::Pending,
        source_bytes: original.len() as u64,
        probe,
    }];
    let settings = BatchSettings {
        compatibility_mode: case.compat,
        preserve_av1: false,
        precision_mode: false,
        output_folder: out.to_string_lossy().into_owned(),
        output_mode: case.mode.into(),
        // Below the source, so it is re-encoded.
        threshold: 0.3,
        qp_i: 30,
        qp_p: 32,
        crf_val: 30,
        rate_control_mode: "QP".into(),
        // HDR is not preserved, so a PQ source is tone-mapped to SDR.
        pix_fmt: "yuv420p".into(),
        delete_source: case.delete_source,
        save_log: false,
        post_command: None,
        peak_multiplier: 1.5,
        threads: 0,
        low_priority: false,
        force_local: false,
        local_tmp: None,
        video_encoder: case.encoder.into(),
        codec_family: case.family.into(),
        audio_encoder: "auto".into(),
        audio_cap: 640,
        output_container: "mkv".into(),
    };
    let encoders = vec![EncoderInfo {
        name: case.encoder.into(),
        codec_family: case.family.into(),
        is_hardware: !case.encoder.starts_with("lib"),
    }];
    rt.block_on(run_encode_loop(
        &sink, &Control, &mut queue, &settings, &encoders, None, None,
    ));
    let log = sink.logs.lock().unwrap().join("\n");
    Run {
        src,
        original,
        status: queue[0].status.clone(),
        log,
    }
}

fn output_of(run: &Run) -> PathBuf {
    let out = run.src.parent().unwrap().join("out");
    let mkv = out.join("clip.mkv");
    if mkv.exists() {
        mkv
    } else {
        out.join("clip.mp4")
    }
}

#[test]
fn software_encoders_keep_a_ten_bit_source_ten_bit() {
    for (name, encoder, family) in [
        ("x265", "libx265", "hevc"),
        ("x264", "libx264", "h264"),
        ("svtav1", "libsvtav1", "av1"),
    ] {
        let run = encode(Case {
            name,
            encoder,
            family,
            ..BASE
        });
        assert_eq!(run.status, QueueItemStatus::Done, "{}", run.log);
        assert_eq!(pix_fmt(&output_of(&run)), "yuv420p10le", "{}", run.log);
    }
}

#[test]
fn tone_mapping_a_ten_bit_source_stays_ten_bit() {
    let run = encode(Case {
        name: "tonemap",
        hdr: true,
        ..BASE
    });
    assert_eq!(run.status, QueueItemStatus::Done, "{}", run.log);
    assert_eq!(pix_fmt(&output_of(&run)), "yuv420p10le", "{}", run.log);
}

#[test]
fn compatibility_mode_writes_eight_bit() {
    let run = encode(Case {
        name: "compat",
        encoder: "libx264",
        family: "h264",
        compat: true,
        ..BASE
    });
    assert_eq!(run.status, QueueItemStatus::Done, "{}", run.log);
    assert_eq!(pix_fmt(&output_of(&run)), "yuv420p", "{}", run.log);
}

/// The hardware H.264 encoders cannot write 10-bit, so libx264 takes over,
/// without the hardware being touched.
#[test]
fn a_hardware_h264_choice_hands_a_ten_bit_source_to_libx264() {
    for (name, mode) in [("h264-hw-folder", "folder"), ("h264-hw-replace", "replace")] {
        let run = encode(Case {
            name,
            encoder: "h264_vaapi",
            family: "h264",
            mode,
            ..BASE
        });
        assert_eq!(run.status, QueueItemStatus::Done, "{}", run.log);
        let output = if mode == "replace" {
            run.src.clone()
        } else {
            output_of(&run)
        };
        assert_eq!(pix_fmt(&output), "yuv420p10le", "{}", run.log);
        assert!(run.log.contains("libx264"), "{}", run.log);
    }
}

/// The encoder can write 10-bit and still did not: image sources are converted
/// to 8-bit 4:2:0.
#[test]
fn an_eight_bit_output_does_not_replace_a_deeper_original() {
    let run = encode(Case {
        name: "replace-image",
        mode: "replace",
        file: "clip.apng",
        ..BASE
    });
    assert_eq!(run.status, QueueItemStatus::NotConverted, "{}", run.log);
    assert_eq!(std::fs::read(&run.src).unwrap(), run.original);
    assert!(run.log.contains("the output is not 10-bit"), "{}", run.log);
}

#[test]
fn an_eight_bit_output_does_not_delete_a_deeper_original() {
    let run = encode(Case {
        name: "delete-image",
        delete_source: true,
        file: "clip.apng",
        ..BASE
    });
    assert_eq!(run.status, QueueItemStatus::MetadataLost, "{}", run.log);
    assert_eq!(std::fs::read(&run.src).unwrap(), run.original);
}
