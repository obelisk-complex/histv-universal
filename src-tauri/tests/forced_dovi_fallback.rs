//! `--fallback no` with a forced hardware encoder on a Dolby Vision file: where
//! Dolby Vision would replace the encoder, the file fails. Real encode loop, stub ffmpeg and MP4Box.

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

/// A forced encoder, the source's Dolby Vision profile, the encoders detection
/// found, and whether Dolby Vision replaces the forced one.
type Case = (&'static str, u8, &'static [&'static str], bool);

/// Messages that say an encoder was replaced.
fn swapped(log: &str) -> bool {
    [
        "falling back to lib",
        "switching from",
        "forcing HEVC encoder",
    ]
    .iter()
    .any(|m| log.contains(m))
}

/// Encode a Dolby Vision file for each case: the forced encoder refused or not,
/// and the choice left to the app.
async fn check(root: &Path, cases: &[Case]) {
    for &(forced, profile, detected, replaces) in cases {
        for (chosen, refused) in [(forced, true), (forced, false), ("auto", true)] {
            let case = format!("{forced}-p{profile}-{chosen}-{refused}");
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
                item.probe.dovi_profile = Some(profile);
                item.probe.dovi_bl_compat_id = Some(u8::from(profile == 8));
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
                full_colour: String::new(),
                interlaced: String::new(),
                data_loss: "ask".into(),
                listed_losses: None,
                local_tmp: None,
                video_encoder: chosen.into(),
                codec_family: "auto".into(),
                audio_encoder: "auto".into(),
                audio_cap: 640,
                output_container: "auto".into(),
            };
            let encoders: Vec<_> = detected
                .iter()
                .map(|name| EncoderInfo {
                    name: name.to_string(),
                    codec_family: name.split('_').next().unwrap().into(),
                    is_hardware: true,
                })
                .collect();
            let sink = Sink::default();
            let control = Control { refused };
            run_encode_loop(
                &sink, &control, &mut queue, &settings, &encoders, None, None,
            )
            .await;
            let log = sink.0.lock().unwrap().join("\n");

            let stops = replaces && chosen != "auto" && refused;
            let why = log.lines().filter(|l| l.contains("--fallback no"));
            assert_eq!(why.clone().count(), usize::from(stops), "{case}\n{log}");
            if chosen != "auto" {
                assert_eq!(swapped(&log), replaces && !refused, "{case}\n{log}");
            }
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

/// An MP4Box of this GPAC version; 2.2 is the first that packages Dolby Vision.
fn mp4box(bin: &Path, version: &str) {
    write_stub(
        &bin.join("MP4Box"),
        &format!(
            "#!/bin/sh\n[ \"$1\" = -version ] && echo 'MP4Box - GPAC version {version}' >&2\n\
             exit 0\n"
        ),
    );
    histv_lib::dovi_tools::init(Some(bin), &Sink::default());
}

const VAAPI: &[&str] = &["hevc_vaapi", "h264_vaapi"];
const NVENC: &[&str] = &["h264_nvenc", "hevc_nvenc"];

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
  *encoder=libx265*|*encoder=libsvtav1*) echo "  -dolbyvision <boolean>"; exit 0 ;;
  *-encoders*) printf ' V....D libx265 H.265\n V....D libsvtav1 AV1\n'; exit 0 ;;
esac
for last in "$@"; do :; done
case "$last" in *.mkv|*.mp4|*.hevc) printf encoded > "$last" ;; esac
"#,
    );
    histv_lib::ffmpeg::init(Some(&bin), None, &Sink::default());
    mp4box(&bin, "2.4");

    check(
        &root.join("pipeline"),
        &[
            ("hevc_vaapi", 8, VAAPI, true),
            ("h264_vaapi", 8, VAAPI, true),
            ("h264_nvenc", 8, NVENC, true),
            ("av1_nvenc", 8, &["av1_nvenc", "hevc_nvenc"], true),
            ("hevc_nvenc", 8, NVENC, false),
        ],
    )
    .await;

    // An ffmpeg whose libx265 and libsvtav1 code Dolby Vision themselves: the
    // route names the encoder.
    detect_encoders(&Sink::default()).await;
    assert!(ffmpeg_caps().dovi_x265 && ffmpeg_caps().dovi_svtav1);
    check(
        &root.join("native"),
        &[
            ("hevc_vaapi", 8, VAAPI, true),
            ("h264_vaapi", 8, VAAPI, true),
            ("av1_nvenc", 10, &["av1_nvenc"], true),
            ("hevc_nvenc", 5, NVENC, false),
        ],
    )
    .await;

    // No MP4Box that packages Dolby Vision, so no hardware route.
    mp4box(&bin, "1.0");
    check(
        &root.join("no-mp4box"),
        &[
            ("hevc_nvenc", 5, NVENC, true),
            ("h264_nvenc", 8, NVENC, true),
        ],
    )
    .await;
}
