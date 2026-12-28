//! A source with more than 8 bits per sample keeps them, except in
//! compatibility mode. Where the output comes out 8-bit the source is kept.
//!
//! The software tests need ffmpeg with 10-bit libx264 and libx265. The VAAPI
//! tests skip when no `hevc_vaapi` device answers.

#![cfg(unix)]

mod common;

use histv_lib::encoder::{detect_encoders, run_encode_loop, BatchSettings, EncoderInfo};
use histv_lib::events::{BatchControl, EventSink};
use histv_lib::probe::probe_file;
use histv_lib::queue::{QueueItem, QueueItemStatus};
use std::path::Path;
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

#[derive(Clone, Copy, Debug)]
struct Source {
    file: &'static str,
    codec: &'static [&'static str],
    pix_fmt: &'static str,
    hdr: bool,
}

const HEVC: Source = Source {
    file: "clip.mkv",
    codec: &["libx265", "-x265-params", "log-level=error"],
    pix_fmt: "yuv420p10le",
    hdr: false,
};
const H264: Source = Source {
    codec: &["libx264"],
    ..HEVC
};
/// 4:2:2, which no VAAPI decoder here takes.
const FFV1: Source = Source {
    codec: &["ffv1"],
    pix_fmt: "yuv422p10le",
    ..HEVC
};
const HDR10: Source = Source {
    codec: &[
        "libx265",
        "-x265-params",
        "log-level=error:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc",
    ],
    hdr: true,
    ..HEVC
};

#[derive(Clone, Copy)]
struct Options {
    preserve_hdr: bool,
    compat: bool,
    delete_source: bool,
}

const REPLACE: Options = Options {
    preserve_hdr: true,
    compat: false,
    delete_source: false,
};

struct Outcome {
    status: QueueItemStatus,
    source_untouched: bool,
    /// `codec,pix_fmt` of what was written in the source's place.
    output: Option<String>,
    /// Picture likeness to the source in dB, for an output that replaced it.
    psnr: f64,
    log: String,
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

fn stream(path: &Path) -> String {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-show_entries"])
        .args(["stream=codec_name,pix_fmt", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .expect("ffprobe");
    String::from_utf8_lossy(&out.stdout)
        .trim()
        .trim_end_matches(',')
        .to_string()
}

fn psnr(a: &Path, b: &Path) -> f64 {
    let out = run(&[
        "-i",
        a.to_str().unwrap(),
        "-i",
        b.to_str().unwrap(),
        "-lavfi",
        "[0:v]format=yuv420p[a];[1:v]format=yuv420p[b];[a][b]psnr",
        "-f",
        "null",
        "-",
    ]);
    let log = String::from_utf8_lossy(&out.stderr).into_owned();
    let value = log
        .split("average:")
        .nth(1)
        .and_then(|s| s.split(' ').next())
        .unwrap_or_else(|| panic!("no PSNR in {log}"));
    value.parse().unwrap_or(f64::INFINITY)
}

async fn convert(source: Source, options: Options, encoders: &[EncoderInfo]) -> Outcome {
    // As the app does before any batch: detection records what this ffmpeg
    // takes (`-vsync` rather than `-fps_mode` before 5.1).
    static DETECTED: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    DETECTED
        .get_or_init(|| async {
            detect_encoders(&Sink::default()).await;
        })
        .await;
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join(source.file);
    let mut args = vec!["-v", "error", "-f", "lavfi", "-i"];
    args.extend(["testsrc2=s=1280x720:r=25:d=2", "-pix_fmt", source.pix_fmt]);
    args.push("-c:v");
    args.extend(source.codec);
    // Well above the target bitrate, so that it is re-encoded.
    args.extend(["-crf", "8"]);
    args.push(src.to_str().unwrap());
    run(&args);
    let copy = dir.path().join("untouched");
    std::fs::copy(&src, &copy).unwrap();

    let sink = Sink::default();
    let probe = probe_file(src.to_str().unwrap(), &sink)
        .await
        .expect("probe");
    assert_eq!(probe.is_hdr, source.hdr, "source tags");
    let mut queue = vec![QueueItem {
        full_path: src.to_string_lossy().into_owned(),
        file_name: source.file.into(),
        base_name: "clip".into(),
        status: QueueItemStatus::Pending,
        source_bytes: std::fs::metadata(&src).unwrap().len(),
        probe,
    }];
    let out_dir = dir.path().join("out");
    std::fs::create_dir(&out_dir).unwrap();
    let settings = BatchSettings {
        output_folder: out_dir.to_string_lossy().into_owned(),
        output_mode: if options.delete_source {
            "folder"
        } else {
            "replace"
        }
        .into(),
        threshold: 1.0,
        qp_i: 20,
        qp_p: 22,
        crf_val: 20,
        rate_control_mode: "QP".into(),
        // "p010le" is the Preserve HDR setting.
        pix_fmt: if options.preserve_hdr {
            "p010le"
        } else {
            "yuv420p"
        }
        .into(),
        delete_source: options.delete_source,
        save_log: false,
        post_command: None,
        peak_multiplier: 1.5,
        threads: 0,
        low_priority: false,
        precision_mode: false,
        compatibility_mode: options.compat,
        preserve_av1: false,
        force_local: false,
        full_colour: String::new(),
        interlaced: String::new(),
        data_loss: "ask".into(),
        listed_losses: None,
        local_tmp: None,
        video_encoder: "auto".into(),
        codec_family: "auto".into(),
        audio_encoder: "auto".into(),
        audio_cap: 640,
        output_container: "auto".into(),
    };
    run_encode_loop(&sink, &Control, &mut queue, &settings, encoders, None, None).await;

    let source_untouched =
        std::fs::read(&src).ok() == Some(std::fs::read(&copy).expect("saved copy"));
    let written = if options.delete_source {
        out_dir.join("clip.mkv")
    } else if options.compat {
        dir.path().join("clip.mp4")
    } else {
        dir.path().join("clip.mkv")
    };
    let done = queue[0].status == QueueItemStatus::Done;
    // An HDR source converted to SDR is compared with the same tone mapping.
    let tone_mapped = source.hdr && !options.preserve_hdr && !options.compat;
    let reference = if done && tone_mapped {
        let path = dir.path().join("reference.mkv");
        run(&[
            "-v",
            "error",
            "-i",
            copy.to_str().unwrap(),
            "-vf",
            "zscale=t=linear,tonemap=hable:desat=0,\
             zscale=t=bt709:p=bt709:m=bt709:r=tv,format=yuv420p10le",
            "-c:v",
            "ffv1",
            path.to_str().unwrap(),
        ]);
        path
    } else {
        copy.clone()
    };
    let log = sink.logs.lock().unwrap().join("\n");
    Outcome {
        status: queue[0].status.clone(),
        source_untouched,
        output: done.then(|| stream(&written)),
        psnr: if done {
            psnr(&written, &reference)
        } else {
            0.0
        },
        log,
    }
}

async fn converts(source: Source, options: Options, encoders: &[EncoderInfo], want: &str) {
    let got = convert(source, options, encoders).await;
    assert_eq!(got.output.as_deref(), Some(want), "{source:?}\n{}", got.log);
    // Compatibility mode's tone mapping changes the picture by intent.
    if !(source.hdr && options.compat) {
        assert!(got.psnr > 30.0, "{source:?}: {} dB\n{}", got.psnr, got.log);
    }
}

fn encoder(name: &str, family: &str, is_hardware: bool) -> EncoderInfo {
    EncoderInfo {
        name: name.into(),
        codec_family: family.into(),
        is_hardware,
    }
}

fn software() -> Vec<EncoderInfo> {
    vec![
        encoder("libx264", "h264", false),
        encoder("libx265", "hevc", false),
    ]
}

#[tokio::test]
async fn ten_bit_sdr_stays_ten_bit() {
    if !common::require_ffmpeg() {
        return;
    }
    converts(HEVC, REPLACE, &software(), "hevc,yuv420p10le").await;
    converts(H264, REPLACE, &software(), "h264,yuv420p10le").await;
    converts(FFV1, REPLACE, &software(), "hevc,yuv420p10le").await;
}

#[tokio::test]
async fn hdr_converted_to_sdr_stays_ten_bit() {
    if !common::require_ffmpeg() {
        return;
    }
    let options = Options {
        preserve_hdr: false,
        ..REPLACE
    };
    converts(HDR10, options, &software(), "hevc,yuv420p10le").await;
}

#[tokio::test]
async fn compatibility_mode_writes_eight_bit() {
    if !common::require_ffmpeg() {
        return;
    }
    let options = Options {
        compat: true,
        ..REPLACE
    };
    for source in [HEVC, H264, HDR10] {
        converts(source, options, &software(), "h264,yuv420p").await;
    }
}

#[tokio::test]
async fn an_eight_bit_output_never_takes_a_ten_bit_original_away() {
    if !common::require_ffmpeg() {
        return;
    }
    // MPEG-4 Part 2 stands in for a hardware encoder that writes 8-bit only.
    let eight_bit = [encoder("mpeg4", "hevc", true)];
    for delete_source in [false, true] {
        let options = Options {
            delete_source,
            ..REPLACE
        };
        let got = convert(HEVC, options, &eight_bit).await;
        assert!(got.source_untouched, "{}", got.log);
        assert_eq!(got.status, QueueItemStatus::OriginalKept, "{}", got.log);
        assert!(got.log.contains("8-bit"), "{}", got.log);
    }
}

#[tokio::test]
async fn a_ten_bit_output_never_takes_a_deeper_original_away() {
    if !common::require_ffmpeg() {
        return;
    }
    for pix_fmt in ["yuv420p12le", "gbrp16le"] {
        let source = Source {
            codec: &["ffv1"],
            pix_fmt,
            ..HEVC
        };
        for delete_source in [false, true] {
            let options = Options {
                delete_source,
                ..REPLACE
            };
            let got = convert(source, options, &software()).await;
            assert!(got.source_untouched, "{pix_fmt}\n{}", got.log);
            assert_eq!(got.status, QueueItemStatus::OriginalKept, "{}", got.log);
            assert!(got.log.contains("10-bit"), "{}", got.log);
        }
    }
}

async fn vaapi() -> Option<Vec<EncoderInfo>> {
    if !common::require_ffmpeg() {
        return None;
    }
    let (encoders, _) = detect_encoders(&Sink::default()).await;
    if encoders.iter().any(|e| e.name == "hevc_vaapi") {
        Some(encoders)
    } else {
        eprintln!("skipped: no hevc_vaapi device");
        None
    }
}

#[tokio::test]
async fn vaapi_keeps_ten_bit() {
    let Some(encoders) = vaapi().await else {
        return;
    };
    converts(HEVC, REPLACE, &encoders, "hevc,yuv420p10le").await;
    // H.264 hardware encoders write 8-bit only.
    converts(H264, REPLACE, &encoders, "h264,yuv420p10le").await;
    converts(FFV1, REPLACE, &encoders, "hevc,yuv420p10le").await;
    let tonemapped = Options {
        preserve_hdr: false,
        ..REPLACE
    };
    converts(HDR10, tonemapped, &encoders, "hevc,yuv420p10le").await;
}
