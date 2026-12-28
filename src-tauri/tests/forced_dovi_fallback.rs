//! `--fallback no` with a forced hardware encoder on a Dolby Vision file: it
//! fails instead of going to libx265. Real encode loop, stub ffmpeg and MP4Box.

#![cfg(all(target_os = "linux", feature = "dovi"))]

use histv_lib::encoder::{
    detect_encoders, ffmpeg_caps, run_encode_loop, BatchSettings, EncoderInfo,
};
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

/// Encode a Dolby Vision file with each forced VAAPI encoder, refused or not,
/// and with the choice left to the app.
async fn check(root: &Path) {
    for forced in ["hevc_vaapi", "h264_vaapi"] {
        let family = &forced[..4];
        for (chosen, refused) in [(forced, true), (forced, false), ("auto", true)] {
            let case = format!("{forced}-{chosen}-{refused}");
            let from = root.join(&case);
            let out = root.join(format!("{case}-out"));
            std::fs::create_dir_all(&from).unwrap();
            std::fs::create_dir_all(&out).unwrap();
            let mut queue = Vec::new();
            // The second is at a low enough bitrate to be copied.
            let files = [("encoded.mkv", 40.0), ("copied.mkv", 1.0)];
            for (name, _) in files {
                let source = from.join(name);
                std::fs::write(&source, b"source").unwrap();
                add_paths_to_queue(&mut queue, &[source.to_string_lossy().into_owned()]);
            }
            for (item, (_, mbps)) in queue.iter_mut().zip(files) {
                item.probe.video_width = 1920;
                item.probe.video_height = 1080;
                item.probe.video_codec = "hevc".into();
                item.probe.pix_fmt = "yuv420p10le".into();
                item.probe.is_hdr = true;
                item.probe.color_transfer = "smpte2084".into();
                item.probe.dovi_profile = Some(8);
                item.probe.dovi_bl_compat_id = Some(1);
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
                pix_fmt: "p010le".into(),
                delete_source: false,
                save_log: false,
                post_command: None,
                peak_multiplier: 1.5,
                threads: 0,
                low_priority: false,
                force_local: false,
                local_tmp: None,
                video_encoder: chosen.into(),
                codec_family: "auto".into(),
                audio_encoder: "auto".into(),
                audio_cap: 640,
                output_container: "auto".into(),
            };
            let encoders = ["hevc_vaapi", "h264_vaapi"].map(|name| EncoderInfo {
                name: name.into(),
                codec_family: name[..4].into(),
                is_hardware: true,
            });
            let sink = Sink::default();
            let control = Control { refused };
            run_encode_loop(
                &sink, &control, &mut queue, &settings, &encoders, None, None,
            )
            .await;
            let log = sink.0.lock().unwrap().join("\n");

            let stops = chosen != "auto" && refused;
            let why = log.lines().filter(|l| l.contains("--fallback no"));
            assert_eq!(
                why.clone().count(),
                usize::from(stops),
                "{case} {family}\n{log}"
            );
            assert_eq!(log.contains("libx265"), !stops, "{case}\n{log}");
            if stops {
                let line = why.collect::<String>();
                for part in ["encoded.mkv", "Dolby Vision", forced] {
                    assert!(line.contains(part), "{case}\n{log}");
                }
                assert_eq!(queue[0].status, QueueItemStatus::Failed, "{case}\n{log}");
                assert!(log.contains("copying video"), "{case}\n{log}");
                assert!(!out.join("encoded.mkv").exists() && !out.join("encoded.mp4").exists());
            }
            for (name, _) in files {
                assert_eq!(std::fs::read(from.join(name)).unwrap(), b"source");
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_refused_software_encoder_fails_a_dolby_vision_file_on_vaapi() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("forced_dovi_fallback");
    let _ = std::fs::remove_dir_all(&root);
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    write_stub(
        &bin.join("ffmpeg"),
        r#"#!/bin/sh
case "$*" in
  *encoder=libx265*) echo "  -dolbyvision <boolean>"; exit 0 ;;
  *-encoders*) echo " V....D libx265 H.265"; exit 0 ;;
esac
for last in "$@"; do :; done
case "$last" in *.mkv|*.mp4|*.hevc) printf encoded > "$last" ;; esac
"#,
    );
    write_stub(
        &bin.join("MP4Box"),
        r#"#!/bin/sh
[ "$1" = -version ] && echo 'MP4Box - GPAC version 2.4' >&2
exit 0
"#,
    );
    histv_lib::ffmpeg::init(Some(&bin), None, &Sink::default());
    histv_lib::dovi_tools::init(Some(&bin), &Sink::default());

    check(&root.join("pipeline")).await;
    // An ffmpeg whose libx265 codes Dolby Vision itself: the route changes the
    // encoder before the RPU pipeline is reached.
    detect_encoders(&Sink::default()).await;
    assert!(ffmpeg_caps().dovi_x265);
    check(&root.join("native")).await;
}
