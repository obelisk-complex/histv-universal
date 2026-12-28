//! `--fallback no` with a forced AV1 encoder: a size the encoder pads fails
//! that file instead of going to libsvtav1. Real encode loop, stub ffmpeg.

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
async fn a_refused_software_encoder_fails_the_file_the_hardware_would_pad() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("forced_av1_fallback");
    let _ = std::fs::remove_dir_all(&root);
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    write_stub(
        &bin.join("ffmpeg"),
        r#"#!/bin/sh
for last in "$@"; do :; done
case "$*" in
  *s=1366x768*) echo "1376 768" > "$last" ;;
  *s=1280x768*) echo "1280 768" > "$last" ;;
  *) case "$last" in *.mkv|*.mp4) printf encoded > "$last" ;; esac ;;
esac
"#,
    );
    // The hardware encoder pads 1366x768 and writes 1280x768 as asked.
    write_stub(
        &bin.join("ffprobe"),
        r#"#!/bin/sh
for last in "$@"; do :; done
read w h < "$last" 2>/dev/null || exit 1
case "$w" in [0-9]*) printf '{"frames":[{"width":%s,"height":%s}],"streams":[{}]}' "$w" "$h" ;; *) exit 1 ;; esac
"#,
    );
    histv_lib::ffmpeg::init(Some(&bin), None, &Sink::default());

    for refused in [true, false] {
        let from = root.join(format!("refused-{refused}"));
        let out = root.join(format!("refused-{refused}-out"));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        let mut queue = Vec::new();
        // A size the hardware pads, one it writes exactly, and a padded size
        // that is copied, so no encoder is needed.
        let files = [
            ("padded.mkv", 1366, "h264", 40.0),
            ("exact.mkv", 1280, "h264", 40.0),
            ("copied.mkv", 1366, "av1", 1.0),
        ];
        for (name, ..) in files {
            let source = from.join(name);
            std::fs::write(&source, b"source").unwrap();
            add_paths_to_queue(&mut queue, &[source.to_string_lossy().into_owned()]);
        }
        for (item, (_, width, codec, mbps)) in queue.iter_mut().zip(files) {
            item.probe.video_width = width;
            item.probe.video_height = 768;
            item.probe.video_codec = codec.into();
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
            local_tmp: None,
            video_encoder: "av1_nvenc".into(),
            codec_family: "av1".into(),
            audio_encoder: "auto".into(),
            audio_cap: 640,
            output_container: "auto".into(),
        };
        let encoders = [EncoderInfo {
            name: "av1_nvenc".into(),
            codec_family: "av1".into(),
            is_hardware: true,
        }];
        let sink = Sink::default();
        let control = Control { refused };
        run_encode_loop(
            &sink, &control, &mut queue, &settings, &encoders, None, None,
        )
        .await;
        let log = sink.0.lock().unwrap().join("\n");

        use QueueItemStatus::{Done, Failed};
        let first = if refused { Failed } else { Done };
        for (item, status) in queue.iter().zip([first, Done, Done]) {
            assert_eq!(item.status, status, "{refused} {}\n{log}", item.file_name);
        }
        for (name, ..) in files {
            assert_eq!(std::fs::read(from.join(name)).unwrap(), b"source");
        }
        let why = log
            .lines()
            .filter(|l| l.contains("1366x768") && l.contains("--fallback no"))
            .count();
        assert_eq!(why, usize::from(refused), "{log}");
        assert_eq!(out.join("padded.mkv").exists(), !refused, "{log}");
        assert_eq!(log.contains("libsvtav1"), !refused, "{log}");
    }
}
