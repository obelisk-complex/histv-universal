//! HDR10+ that starts after the first picture, in a real file and with the
//! real ffmpeg: the probe reports it and replace mode keeps the source.

#![cfg(feature = "dovi")]

use histv_lib::encoder::{run_encode_loop, BatchSettings, EncoderInfo};
use histv_lib::events::{BatchControl, EventSink};
use histv_lib::queue::{QueueItem, QueueItemStatus};
use histv_lib::staging::WaveItem;
use std::path::Path;
use std::process::Command;

mod common;

struct Sink;

impl EventSink for Sink {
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

struct Yes;

impl BatchControl for Yes {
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
        "yes".into()
    }
    fn hw_fallback_offered(&self) -> bool {
        false
    }
    fn set_hw_fallback_offered(&self) {}
    fn fallback_prompt(&self, _: &str) -> String {
        "no".into()
    }
}

/// `stream` with an HDR10+ SEI before every picture from `first` on.
fn hdr10plus_from_picture(stream: &[u8], first: usize) -> Vec<u8> {
    let meta = hdr10plus::metadata::Hdr10PlusMetadata {
        itu_t_t35_country_code: 0xB5,
        itu_t_t35_terminal_provider_code: 0x3C,
        itu_t_t35_terminal_provider_oriented_code: 1,
        application_identifier: 4,
        application_version: 1,
        num_windows: 1,
        profile: "A".into(),
        ..Default::default()
    };
    let nal = hdr10plus::hevc::encode_hdr10plus_nal(&meta, false).unwrap();
    let starts: Vec<usize> = (0..stream.len().saturating_sub(2))
        .filter(|&i| stream[i..i + 3] == [0, 0, 1])
        .collect();
    let mut out = stream[..starts[0]].to_vec();
    let mut picture = 0;
    for (n, &start) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(stream.len());
        let body = &stream[start + 3..end];
        if (body[0] >> 1) & 0x3f < 32 && body.len() > 2 && body[2] & 0x80 != 0 {
            if picture >= first {
                out.extend([0, 0, 0, 1]);
                out.extend_from_slice(&nal);
            }
            picture += 1;
        }
        out.extend_from_slice(&stream[start..end]);
    }
    assert!(picture > first, "only {picture} pictures");
    out
}

fn ffmpeg(args: &[&str], dir: &Path) {
    let out = Command::new("ffmpeg")
        .args(["-y", "-v", "error"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn hdr10plus_starting_at_picture_10_is_found_and_does_not_keep_the_source() {
    if !common::require_ffmpeg() {
        return;
    }
    histv_lib::ffmpeg::init(None, None, &Sink);
    let dir = tempfile::tempdir().unwrap();
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc2=d=1:r=25:s=320x240",
            "-pix_fmt",
            "yuv420p10le",
            "-c:v",
            "libx265",
            "-x265-params",
            "log-level=error:bframes=0:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc",
            "plain.h265",
        ],
        dir.path(),
    );
    let plain = std::fs::read(dir.path().join("plain.h265")).unwrap();
    std::fs::write(
        dir.path().join("late.h265"),
        hdr10plus_from_picture(&plain, 10),
    )
    .unwrap();
    for name in ["plain", "late"] {
        ffmpeg(
            &[
                "-r",
                "25",
                "-i",
                &format!("{name}.h265"),
                "-c",
                "copy",
                &format!("{name}.mp4"),
            ],
            dir.path(),
        );
    }

    let rt = tokio::runtime::Runtime::new().unwrap();
    let probe = |name: &str| {
        let path = dir.path().join(name);
        rt.block_on(histv_lib::probe::probe_file(path.to_str().unwrap(), &Sink))
            .unwrap()
    };
    assert_eq!(probe("plain.mp4").color_transfer, "smpte2084");
    assert!(!probe("plain.mp4").has_hdr10plus);
    let late = probe("late.mp4");
    assert!(late.has_hdr10plus, "HDR10+ from picture 10 not found");

    let source = dir.path().join("late.mp4");
    let before = std::fs::read(&source).unwrap();
    let mut queue = vec![QueueItem {
        full_path: source.to_string_lossy().into_owned(),
        file_name: "late.mp4".into(),
        base_name: "late".into(),
        status: QueueItemStatus::Pending,
        source_bytes: before.len() as u64,
        probe: late,
    }];
    // The probe's flag is cleared: the encode's own read has to find it.
    queue[0].probe.has_hdr10plus = false;
    let (done, failed) = replace(&rt, &mut queue, "mp4");
    assert_eq!((done, failed), (1, 0));
    assert!(
        std::fs::read(&source).ok() != Some(before),
        "source not replaced"
    );
}

/// Re-encode the queued file in Replace mode with libx265.
fn replace(rt: &tokio::runtime::Runtime, queue: &mut [QueueItem], container: &str) -> (u32, u32) {
    let settings = BatchSettings {
        compatibility_mode: false,
        preserve_av1: false,
        precision_mode: false,
        output_folder: "output".into(),
        output_mode: "replace".into(),
        threshold: 0.001,
        qp_i: 30,
        qp_p: 32,
        crf_val: 30,
        rate_control_mode: "QP".into(),
        pix_fmt: "p010le".into(),
        delete_source: false,
        save_log: false,
        post_command: None,
        peak_multiplier: 1.5,
        threads: 0,
        low_priority: false,
        force_local: false,
        full_colour: String::new(),
        interlaced: String::new(),
        video_encoder: "libx265".into(),
        codec_family: "hevc".into(),
        audio_encoder: "auto".into(),
        audio_cap: 640,
        output_container: container.into(),
        choice: Default::default(),
        fault: None,
    };
    let encoders = [EncoderInfo {
        name: "libx265".into(),
        codec_family: "hevc".into(),
        is_hardware: false,
        pads_sizes: false,
    }];
    let (done, failed, _, _) = rt.block_on(run_encode_loop(
        &Sink,
        &Yes,
        queue,
        &settings,
        &encoders,
        Some(vec![WaveItem::Local { queue_index: 0 }]),
        None,
    ));
    (done, failed)
}

/// The fonts that subtitles use stay with a file whose HDR10+ is re-injected.
#[cfg(feature = "dovi")]
#[test]
fn hdr10plus_conversion_keeps_attachments() {
    if !common::require_ffmpeg() {
        return;
    }
    histv_lib::ffmpeg::init(None, None, &Sink);
    let dir = tempfile::tempdir().unwrap();
    #[rustfmt::skip]
    ffmpeg(&[
        "-f", "lavfi", "-i", "testsrc2=d=1:r=25:s=320x240", "-pix_fmt", "yuv420p10le",
        "-c:v", "libx265", "-x265-params",
        "log-level=error:bframes=0:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc",
        "plain.h265",
    ], dir.path());
    let plain = std::fs::read(dir.path().join("plain.h265")).unwrap();
    std::fs::write(
        dir.path().join("hdr.h265"),
        hdr10plus_from_picture(&plain, 0),
    )
    .unwrap();
    std::fs::write(dir.path().join("font.ttf"), [7u8; 2000]).unwrap();
    ffmpeg(
        &["-r", "25", "-i", "hdr.h265", "-c", "copy", "hdr.mp4"],
        dir.path(),
    );
    #[rustfmt::skip]
    ffmpeg(&[
        "-i", "hdr.mp4", "-c", "copy", "-attach", "font.ttf",
        "-metadata:s:t", "mimetype=application/x-truetype-font", "film.mkv",
    ], dir.path());

    let source = dir.path().join("film.mkv");
    let before = std::fs::read(&source).unwrap();
    let rt = tokio::runtime::Runtime::new().unwrap();
    let probe = rt
        .block_on(histv_lib::probe::probe_file(
            source.to_str().unwrap(),
            &Sink,
        ))
        .unwrap();
    assert!(probe.has_hdr10plus);
    let mut queue = vec![QueueItem {
        full_path: source.to_string_lossy().into_owned(),
        file_name: "film.mkv".into(),
        base_name: "film".into(),
        status: QueueItemStatus::Pending,
        source_bytes: before.len() as u64,
        probe,
    }];
    assert_eq!(replace(&rt, &mut queue, "mkv"), (1, 0));
    assert!(std::fs::read(&source).unwrap() != before, "not converted");
    assert_eq!(queue[0].status, QueueItemStatus::Done);
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "t"])
        .args(["-show_entries", "stream_tags=filename", "-of", "csv=p=0"])
        .arg(&source)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "font.ttf");
}
