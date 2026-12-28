//! `--fallback no` with a forced encoder: a file the card cannot take, by size
//! or depth, fails instead of going to software. Real encode loop, stub ffmpeg.

#![cfg(unix)]

use histv_lib::encoder::{run_encode_loop, BatchSettings, EncoderInfo};
use histv_lib::events::{BatchControl, EventSink};
use histv_lib::queue::{add_paths_to_queue, QueueItem, QueueItemStatus};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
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

struct Control {
    refused: bool,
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
        true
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
        if self.refused { "no" } else { "yes" }.into()
    }
    fn software_refused(&self) -> bool {
        self.refused
    }
}

fn write_stub(path: &Path, script: &str) {
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_software_encoder_fails_the_file_the_card_cannot_take() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("forced_card_fallback");
    let _ = std::fs::remove_dir_all(&root);
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    // The card takes nothing of 640x480 and nothing in 10 bits.
    write_stub(
        &bin.join("ffmpeg"),
        r#"#!/bin/sh
case "$*" in *color=black:s=640x480*|*color=black*p010le*) exit 1 ;; esac
for last in "$@"; do :; done
case "$last" in *.mkv|*.mp4) printf encoded > "$last" ;; esac
"#,
    );
    histv_lib::ffmpeg::init(Some(&bin), None, &Sink::default());

    // Name, width, source codec, pixel format, Mbps, and why it cannot be
    // encoded on the card. A file at 1 Mbps is copied, so no encoder is needed.
    type File = (
        &'static str,
        u32,
        &'static str,
        &'static str,
        f64,
        &'static str,
    );
    let hevc: &[File] = &[
        ("small.mkv", 640, "h264", "yuv420p", 40.0, "640x480"),
        ("tenbit.mkv", 1280, "h264", "yuv420p10le", 40.0, "10-bit"),
        ("fits.mkv", 1280, "h264", "yuv420p", 40.0, ""),
        ("copied.mkv", 640, "hevc", "yuv420p", 1.0, ""),
    ];
    let h264: &[File] = &[
        ("tenbit.mkv", 1280, "h264", "yuv420p10le", 40.0, "10-bit"),
        ("fits.mkv", 1280, "h264", "yuv420p", 40.0, ""),
        ("copied.mkv", 1280, "h264", "yuv420p10le", 1.0, ""),
    ];

    for (encoder, family, files) in [("hevc_nvenc", "hevc", hevc), ("h264_nvenc", "h264", h264)] {
        for (chosen, refused) in [(encoder, true), (encoder, false), ("auto", true)] {
            let case = format!("{encoder}-{chosen}-{refused}");
            let from = root.join(&case);
            let out = root.join(format!("{case}-out"));
            std::fs::create_dir_all(&from).unwrap();
            std::fs::create_dir_all(&out).unwrap();
            let mut queue = Vec::new();
            for (name, ..) in files {
                let source = from.join(name);
                std::fs::write(&source, b"source").unwrap();
                add_paths_to_queue(&mut queue, &[source.to_string_lossy().into_owned()]);
            }
            for (item, &(_, width, codec, pix_fmt, mbps, _)) in queue.iter_mut().zip(files) {
                item.probe.video_width = width;
                item.probe.video_height = if width == 640 { 480 } else { 720 };
                item.probe.video_codec = codec.into();
                item.probe.pix_fmt = pix_fmt.into();
                item.probe.video_bitrate_mbps = mbps;
                item.probe.duration_secs = 0.0;
            }
            let settings = BatchSettings {
                compatibility_mode: false,
                preserve_av1: false,
                precision_mode: false,
                output_folder: out.to_string_lossy().into_owned(),
                output_mode: "folder".into(),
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
                video_encoder: chosen.into(),
                codec_family: family.into(),
                audio_encoder: "auto".into(),
                audio_cap: 640,
                output_container: "auto".into(),
            };
            let encoders = [EncoderInfo {
                name: encoder.into(),
                codec_family: family.into(),
                is_hardware: true,
                pads_sizes: false,
            }];
            let sink = Sink::default();
            let control = Control { refused };
            run_encode_loop(
                &sink, &control, &mut queue, &settings, &encoders, None, None,
            )
            .await;
            let log = sink.0.lock().unwrap().join("\n");

            let stops = chosen != "auto" && refused;
            let mut failed = 0;
            for (item, &(name, .., why)) in queue.iter().zip(files) {
                let fails = stops && !why.is_empty();
                failed += usize::from(fails);
                let want = if fails {
                    QueueItemStatus::Failed
                } else {
                    QueueItemStatus::Done
                };
                assert_eq!(item.status, want, "{case} {name}\n{log}");
                assert_eq!(out.join(name).exists(), !fails, "{case} {name}\n{log}");
                assert_eq!(std::fs::read(from.join(name)).unwrap(), b"source");
                if fails {
                    let said = log.lines().any(|l| {
                        l.contains(name) && l.contains(why) && l.contains("--fallback no")
                    });
                    assert!(said, "{case} {name}\n{log}");
                }
            }
            let lines = log.lines().filter(|l| l.contains("--fallback no")).count();
            assert_eq!(lines, failed, "{case}\n{log}");
            let swapped = log.contains("using software") || log.contains("using libx264");
            assert_eq!(swapped, !stops, "{case}\n{log}");
        }
    }
}
