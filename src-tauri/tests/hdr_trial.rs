//! The trial encode that asks whether the HDR brightness limits survive, and
//! whether a file is judged copied or encoded, with a stub ffmpeg and ffprobe.

#![cfg(all(unix, feature = "cli"))]

use std::path::PathBuf;
use std::sync::Once;
use std::time::{Duration, Instant};

use histv_lib::encoder::{run_encode_loop, BatchSettings, EncoderInfo};
use histv_lib::events::{BatchControl, EventSink};
use histv_lib::losses::Loss;
use histv_lib::probe::ProbeResult;
use histv_lib::queue::{QueueItem, QueueItemStatus};
use histv_lib::staging::WaveItem;

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("hdr-trial")
}

const FRAME: &str = r#"{"frames":[{"side_data_list":[{"side_data_type":"Content light level metadata","max_content":1000,"max_average":400}]}]}"#;

fn setup() {
    static SETUP: Once = Once::new();
    SETUP.call_once(|| {
        let root = root();
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        // The source's name says what goes wrong.
        let ffmpeg = format!(
            r#"#!/bin/sh
[ "$*" = -version ] && {{ echo 'ffmpeg version 6.1.1-stub'; exit 0; }}
in=""; prev=""; last=""
for a in "$@"; do [ "$prev" = "-i" ] && in="$a"; prev="$a"; last="$a"; done
name=$(basename "$in"); name=${{name%%.*}}
echo "$*" >> "{root}/$name.args"
case "$name:$last" in
  hang*:*histv-hdr-trial*) exec sleep 60 ;;
  *:*histv-hdr-trial*) exit 1 ;;
esac
# Only an output file: a question such as `-h encoder=libsvtav1` writes nothing.
case "$last" in *.mkv|*.mp4) echo encoded > "$last" ;; esac
"#,
            root = root.display()
        );
        let ffprobe = format!(
            r#"#!/bin/sh
[ "$*" = -version ] && {{ echo 'ffprobe version 6.1.1-stub'; exit 0; }}
for a in "$@"; do last="$a"; done
case "$*" in
  *field_order*)
    case "$last" in *lace*) echo 'frame|interlaced_frame=1|top_field_first=1' ;; esac ;;
  *-show_frames*)
    case "$last" in *slowread*) exec sleep 60 ;; esac
    echo '{FRAME}' ;;
  *) echo '{{}}' ;;
esac
"#
        );
        use std::os::unix::fs::PermissionsExt;
        for (name, body) in [("ffmpeg", ffmpeg), ("ffprobe", ffprobe)] {
            let path = bin.join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        histv_lib::ffmpeg::init(Some(&bin), None, &Sink);
    });
}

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

/// Cancels the batch once `after` has passed.
struct Control {
    started: Instant,
    after: Duration,
}

impl Control {
    fn never() -> Self {
        Self {
            started: Instant::now(),
            after: Duration::MAX,
        }
    }
}

impl BatchControl for Control {
    fn should_cancel_current(&self) -> bool {
        false
    }
    fn should_cancel_all(&self) -> bool {
        self.started.elapsed() >= self.after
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

fn job(
    dir: &std::path::Path,
    name: &str,
    codec: &str,
    mbps: f64,
    encoder: &str,
) -> (QueueItem, BatchSettings, Vec<EncoderInfo>) {
    setup();
    let source = dir.join(format!("{name}.mkv"));
    std::fs::write(&source, vec![b's'; 1000]).unwrap();
    let probe = ProbeResult {
        video_codec: codec.into(),
        pix_fmt: "yuv420p10le".into(),
        video_width: 320,
        video_height: 240,
        video_bitrate_bps: mbps * 1_000_000.0,
        video_bitrate_mbps: mbps,
        is_hdr: true,
        color_transfer: "smpte2084".into(),
        audio_streams: Vec::new(),
        duration_secs: 1.0,
        dovi_profile: None,
        dovi_bl_compat_id: None,
        has_hdr10plus: false,
        video_fps: 25.0,
        subtitle_stream_count: 0,
        orientation: Default::default(),
    };
    let item = QueueItem {
        full_path: source.to_string_lossy().into_owned(),
        file_name: format!("{name}.mkv"),
        base_name: name.to_string(),
        status: QueueItemStatus::Pending,
        source_bytes: 1000,
        probe,
    };
    let family = if encoder.contains("264") {
        "h264"
    } else {
        "hevc"
    };
    let settings = BatchSettings {
        compatibility_mode: false,
        preserve_av1: false,
        precision_mode: false,
        output_folder: dir.join("out").to_string_lossy().into_owned(),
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
        threads: 2,
        low_priority: true,
        force_local: false,
        full_colour: String::new(),
        interlaced: String::new(),
        data_loss: "keep".into(),
        listed_losses: None,
        video_encoder: "auto".into(),
        codec_family: "auto".into(),
        audio_encoder: "auto".into(),
        audio_cap: 640,
        output_container: "mkv".into(),
    };
    let encoders = vec![EncoderInfo {
        name: encoder.into(),
        codec_family: family.into(),
        is_hardware: !encoder.starts_with("lib"),
        pads_sizes: false,
    }];
    (item, settings, encoders)
}

/// The commands the stub ffmpeg ran on `name`: trials, then the rest.
fn commands(name: &str) -> (Vec<String>, Vec<String>) {
    let all = std::fs::read_to_string(root().join(format!("{name}.args"))).unwrap_or_default();
    all.lines()
        .map(String::from)
        .partition(|line| line.contains("histv-hdr-trial"))
}

fn predict(
    item: &QueueItem,
    settings: &BatchSettings,
    encoders: &[EncoderInfo],
    control: &Control,
) -> histv_lib::losses::Losses {
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(histv_lib::losses::predict(
            item, settings, encoders, "Reading", control, &Sink,
        ))
}

#[test]
fn an_encoder_that_takes_the_values_is_given_them_when_the_trial_fails() {
    let dir = tempfile::tempdir().unwrap();
    let (item, settings, encoders) = job(dir.path(), "fail-encode", "hevc", 40.0, "libx265");
    let mut queue = vec![item];
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(run_encode_loop(
            &Sink,
            &Control::never(),
            &mut queue,
            &settings,
            &encoders,
            Some(vec![WaveItem::Local { queue_index: 0 }]),
            None,
        ));
    let (trials, encodes) = commands("fail-encode");
    let encode = encodes
        .iter()
        .find(|c| c.contains("-c:v libx265"))
        .unwrap_or_else(|| panic!("no encode in {encodes:#?}"));
    assert!(encode.contains("max-cll=1000,400"), "{encode}");
    let trial = trials.first().expect("no trial");
    assert!(trial.contains("-threads 2"), "{trial}");
}

#[test]
fn a_failed_trial_is_tried_again() {
    let dir = tempfile::tempdir().unwrap();
    let (item, settings, encoders) = job(dir.path(), "fail-again", "hevc", 40.0, "libx265");
    let first = predict(&item, &settings, &encoders, &Control::never());
    assert!(first.contains(&Loss::HdrStatic), "{first:?}");
    let tried = commands("fail-again").0.len();
    predict(&item, &settings, &encoders, &Control::never());
    assert_eq!(commands("fail-again").0.len(), tried * 2);
}

#[test]
fn a_cancel_stops_the_trial_and_the_read() {
    for name in ["hang-trial", "slowread"] {
        let dir = tempfile::tempdir().unwrap();
        let (item, settings, encoders) = job(dir.path(), name, "hevc", 40.0, "libx265");
        let control = Control {
            started: Instant::now(),
            after: Duration::from_secs(1),
        };
        predict(&item, &settings, &encoders, &control);
        let took = control.started.elapsed();
        assert!(took < Duration::from_secs(10), "{name}: {took:?}");
    }
}

/// H.264 a little over the target is copied, so nothing of it is lost.
#[test]
fn a_copied_file_loses_no_brightness_limits() {
    let dir = tempfile::tempdir().unwrap();
    let (item, settings, encoders) = job(dir.path(), "fail-copy", "h264", 4.5, "h264_nvenc");
    let found = predict(&item, &settings, &encoders, &Control::never());
    assert!(!found.contains(&Loss::HdrStatic), "{found:?}");
    assert!(commands("fail-copy").0.is_empty());
}

/// Runs the batch on one file: the command that wrote it, if one ran, and the
/// status it ended with.
fn encode(
    item: QueueItem,
    settings: &BatchSettings,
    encoders: &[EncoderInfo],
) -> (Option<String>, QueueItemStatus) {
    let name = item.base_name.clone();
    let mut queue = vec![item];
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(run_encode_loop(
            &Sink,
            &Control::never(),
            &mut queue,
            settings,
            encoders,
            Some(vec![WaveItem::Local { queue_index: 0 }]),
            None,
        ));
    let written = commands(&name)
        .1
        .into_iter()
        .find(|c| c.contains("-map 0:v:0"));
    (written, queue[0].status.clone())
}

/// Just above the target a file already in its codec is copied, and loses
/// nothing that only an encode drops. Well above it, it is encoded.
#[test]
fn the_prediction_and_the_encode_agree_on_what_is_copied() {
    let cases = [("h264", "libx264"), ("av1", "libsvtav1")];
    for (codec, encoder) in cases {
        for (mbps, copied) in [(3.0, true), (4.5, true), (7.0, false)] {
            let dir = tempfile::tempdir().unwrap();
            let name = format!("fail-{codec}-{mbps:.0}");
            let (mut item, mut settings, encoders) = job(dir.path(), &name, codec, mbps, encoder);
            // AV1 stays AV1 only when asked to.
            settings.preserve_av1 = true;
            item.probe.has_hdr10plus = true;
            let found = predict(&item, &settings, &encoders, &Control::never());
            for loss in [Loss::Hdr10Plus, Loss::HdrStatic] {
                assert_eq!(found.contains(&loss), !copied, "{codec} {mbps}: {found:?}");
            }
            let (command, _) = encode(item, &settings, &encoders);
            let command = command.expect("nothing was written");
            assert_eq!(command.contains("-c:v copy"), copied, "{command}");
        }
    }
}

/// AV1 that is not to stay AV1 is encoded just above the target too.
#[test]
fn av1_on_its_way_to_hevc_is_judged_encoded() {
    let dir = tempfile::tempdir().unwrap();
    let (item, settings, encoders) = job(dir.path(), "fail-tohevc", "av1", 4.5, "libx265");
    let found = predict(&item, &settings, &encoders, &Control::never());
    assert!(found.contains(&Loss::HdrStatic), "{found:?}");
    let (command, _) = encode(item, &settings, &encoders);
    let command = command.expect("nothing was written");
    assert!(command.contains("-c:v libx265"), "{command}");
}

/// Only a file that is encoded has its interlacing to lose.
#[test]
fn an_interlaced_file_is_skipped_only_if_it_would_be_encoded() {
    let cases = [
        ("av1", "libsvtav1", 4.5, "p010le", false),
        ("av1", "libsvtav1", 7.0, "p010le", true),
        // Converting HDR to SDR encodes however small the file is.
        ("hevc", "libx265", 3.0, "yuv420p", true),
    ];
    for (codec, encoder, mbps, pix_fmt, encoded) in cases {
        let dir = tempfile::tempdir().unwrap();
        let name = format!("lace-{codec}-{mbps:.0}");
        let (item, mut settings, encoders) = job(dir.path(), &name, codec, mbps, encoder);
        settings.preserve_av1 = true;
        settings.pix_fmt = pix_fmt.into();
        settings.interlaced = "skip".into();
        let (_, status) = encode(item, &settings, &encoders);
        let skipped = status == QueueItemStatus::Skipped;
        assert_eq!(skipped, encoded, "{codec} {mbps} {pix_fmt}: {status:?}");
    }
}
