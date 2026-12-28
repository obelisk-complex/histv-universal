//! A file whose software fallback fails is counted as failed, and the batch goes
//! on to the next one. Real encode loop, stub ffmpeg.

#![cfg(unix)]

use histv_lib::encoder::{run_encode_loop, BatchSettings, EncoderInfo};
use histv_lib::events::{BatchControl, EventSink};
use histv_lib::queue::{add_paths_to_queue, QueueItem, QueueItemStatus};
use std::path::PathBuf;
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

/// `answer` is what the user says to the offer of a software encoder.
struct Control {
    answer: &'static str,
    offered: std::sync::atomic::AtomicBool,
    prompts: std::sync::atomic::AtomicU32,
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

#[tokio::test(flavor = "multi_thread")]
async fn a_failed_fallback_fails_that_file_and_the_batch_goes_on() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("fallback");
    let _ = std::fs::remove_dir_all(&root);
    let (bin, media) = (root.join("bin"), root.join("media"));
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&media).unwrap();
    let stub = bin.join("ffmpeg");
    let script = r#"#!/bin/sh
case "$*" in *LATE*h264_nvenc*) sleep 31; exit 1 ;; *BAD*|*HW*h264_nvenc*) exit 1 ;; *GOOD*|*HW*|*LATE*) ;; *) exit 0 ;; esac
for last in "$@"; do :; done
printf encoded > "$last"
"#;
    std::fs::write(&stub, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    histv_lib::ffmpeg::init(Some(&bin), None, &Sink::default());

    for answer in ["yes", "no"] {
        let (from, out) = (media.join(answer), media.join(format!("{answer}-out")));
        std::fs::create_dir_all(&from).unwrap();
        std::fs::create_dir_all(&out).unwrap();
        let mut queue = Vec::new();
        // LATE's hardware encode fails after half a minute, which is offered
        // the software encoder like any other.
        let late: &[&str] = if answer == "yes" { &["LATE.mkv"] } else { &[] };
        for name in ["BAD.mkv", "HW1.mkv", "HW2.mkv", "GOOD.mkv"]
            .iter()
            .chain(late)
        {
            let source = from.join(name);
            std::fs::write(&source, b"source").unwrap();
            add_paths_to_queue(&mut queue, &[source.to_string_lossy().into_owned()]);
        }
        for item in &mut queue {
            item.probe.video_codec = "h264".into();
            item.probe.video_bitrate_mbps = 40.0;
            item.probe.duration_secs = 10.0;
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
            video_encoder: "h264_nvenc".into(),
            codec_family: "h264".into(),
            audio_encoder: "auto".into(),
            audio_cap: 640,
            output_container: "auto".into(),
        };
        let encoders = [EncoderInfo {
            name: "h264_nvenc".into(),
            codec_family: "h264".into(),
            is_hardware: true,
            pads_sizes: false,
        }];
        let sink = Sink::default();
        let control = Control {
            answer,
            offered: Default::default(),
            prompts: Default::default(),
        };
        let counts = run_encode_loop(
            &sink, &control, &mut queue, &settings, &encoders, None, None,
        )
        .await;
        let log = sink.0.lock().unwrap().join("\n");
        // HW1 and HW2 fail on the hardware encoder only: the one answer covers
        // both, and they are encoded in software after "yes".
        let (done, hw) = match answer {
            "yes" => ((4, 1), QueueItemStatus::Done),
            _ => ((1, 3), QueueItemStatus::Failed),
        };
        assert_eq!(counts, (done.0, done.1, 0, false), "{answer}\n{log}");
        assert_eq!(queue[0].status, QueueItemStatus::Failed, "{log}");
        assert_eq!(queue[1].status, hw, "{log}");
        assert_eq!(queue[2].status, hw, "{log}");
        for item in &queue[3..] {
            assert_eq!(item.status, QueueItemStatus::Done, "{log}");
        }
        assert_eq!(control.prompts.into_inner(), 1, "{log}");
        assert!(!log.to_lowercase().contains("stopping batch"), "{log}");
        let summary = format!("Batch done. Done: {}, Failed: {}", done.0, done.1);
        assert!(log.contains(&summary), "{log}");
    }
}
