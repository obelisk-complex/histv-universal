//! `--audio ac3|eac3|copy` against the real ffmpeg: encode small generated
//! samples and check the audio streams of the output with ffprobe.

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
        .join("audio-choice")
        .join(name);
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

/// A one-second H.264 sample with one audio track per `(codec, layout, kbps)`.
fn sample(path: &Path, tracks: &[(&str, &str, u32)]) {
    let mut c = Command::new("ffmpeg");
    c.args(["-v", "error", "-y", "-f", "lavfi", "-i"])
        .arg("testsrc=size=128x96:rate=25:duration=1");
    for (_, layout, _) in tracks {
        c.args(["-f", "lavfi", "-i"]).arg(format!(
            "anoisesrc=sample_rate=48000:duration=1,aformat=channel_layouts={layout}"
        ));
    }
    c.args(["-map", "0:v"]);
    for i in 0..tracks.len() {
        c.args(["-map", &format!("{}:a", i + 1)]);
    }
    c.args([
        "-c:v",
        "libx264",
        "-preset",
        "ultrafast",
        "-pix_fmt",
        "yuv420p",
    ]);
    for (i, (codec, _, kbps)) in tracks.iter().enumerate() {
        c.args([&format!("-c:a:{i}"), *codec]);
        if *kbps > 0 {
            c.args([format!("-b:a:{i}"), format!("{kbps}k")]);
        }
    }
    c.args(["-strict", "-2"]).arg(path);
    assert!(c.status().unwrap().success(), "could not make {path:?}");
}

/// `(codec, channels)` of each audio stream.
fn audio_of(path: &Path) -> Vec<(String, u32)> {
    let o = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "a", "-show_entries"])
        .args(["stream=codec_name,channels", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&o.stdout)
        .lines()
        // ffprobe 4.4 adds a blank line after a stream with side data.
        .filter(|l| !l.is_empty())
        .map(|l| {
            let mut f = l.split(',');
            (
                f.next().unwrap().to_string(),
                f.next().unwrap().parse().unwrap(),
            )
        })
        .collect()
}

fn want(v: &[(&str, u32)]) -> Vec<(String, u32)> {
    v.iter().map(|(c, n)| (c.to_string(), *n)).collect()
}

/// Encode `src` (video is copied) and return the output's audio and the log.
fn encode(src: &Path, audio: &str, container: &str, compat: bool) -> (Vec<(String, u32)>, String) {
    let out = src.parent().unwrap().join("out");
    let sink = Sink::default();
    histv_lib::ffmpeg::init(None, None, &sink);
    let probe = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(histv_lib::probe::probe_file(src.to_str().unwrap(), &sink))
        .unwrap();
    let mut queue = vec![QueueItem {
        full_path: src.to_string_lossy().into_owned(),
        file_name: src.file_name().unwrap().to_string_lossy().into_owned(),
        base_name: src.file_stem().unwrap().to_string_lossy().into_owned(),
        status: QueueItemStatus::Pending,
        source_bytes: std::fs::metadata(src).unwrap().len(),
        probe,
    }];
    let settings = BatchSettings {
        compatibility_mode: compat,
        preserve_av1: false,
        precision_mode: false,
        output_folder: out.to_string_lossy().into_owned(),
        output_mode: "folder".into(),
        threshold: 1000.0,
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
        video_encoder: "libx264".into(),
        codec_family: "auto".into(),
        audio_encoder: audio.into(),
        audio_cap: 640,
        output_container: container.into(),
    };
    let encoders = vec![EncoderInfo {
        name: "libx264".into(),
        codec_family: "h264".into(),
        is_hardware: false,
    }];
    std::fs::create_dir_all(&out).unwrap();
    let (done, failed, _, _) = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(run_encode_loop(
            &sink, &Control, &mut queue, &settings, &encoders, None, None,
        ));
    let log = sink.logs.lock().unwrap().join("\n");
    assert_eq!((done, failed), (1, 0), "{log}");
    let ext = if compat { "mp4" } else { container };
    let name = format!("{}.{ext}", queue[0].base_name);
    (audio_of(&out.join(name)), log)
}

/// AAC stereo, AC3 stereo, DTS 5.1 and FLAC 7.1.
fn mixed(path: &Path) {
    sample(
        path,
        &[
            ("aac", "stereo", 128),
            ("ac3", "stereo", 192),
            ("dca", "5.1(side)", 1536),
            ("flac", "7.1", 0),
        ],
    );
}

#[test]
fn ac3_and_eac3_produce_that_codec_and_keep_surround_beyond_51() {
    for codec in ["ac3", "eac3"] {
        let src = dir(codec).join("in.mkv");
        mixed(&src);
        let (got, log) = encode(&src, codec, "mkv", false);
        assert_eq!(
            got,
            want(&[(codec, 2), (codec, 2), (codec, 6), ("flac", 8)]),
            "{log}"
        );
        assert!(log.contains("NOTE: Audio 3"), "{log}");
    }
}

#[test]
fn copy_leaves_every_stream_alone_even_above_the_cap() {
    let src = dir("copy").join("in.mkv");
    mixed(&src);
    let (got, log) = encode(&src, "copy", "mkv", false);
    assert_eq!(
        got,
        want(&[("aac", 2), ("ac3", 2), ("dts", 6), ("flac", 8)]),
        "{log}"
    );
}

#[test]
fn copy_into_mp4_converts_only_what_mp4_cannot_hold() {
    let src = dir("copy-mp4").join("in.mkv");
    mixed(&src);
    let (got, log) = encode(&src, "copy", "mp4", false);
    assert_eq!(
        got,
        want(&[("aac", 2), ("ac3", 2), ("eac3", 6), ("eac3", 6)]),
        "{log}"
    );
    assert!(log.contains("NOTE: Audio 2"), "{log}");
}

#[test]
fn ac3_into_mp4_downmixes_a_71_track_mp4_cannot_hold() {
    let src = dir("ac3-mp4").join("in.mkv");
    sample(&src, &[("flac", "7.1", 0)]);
    let (got, log) = encode(&src, "ac3", "mp4", false);
    assert_eq!(got, want(&[("ac3", 6)]), "{log}");
    assert!(log.contains("5.1"), "{log}");
}

#[test]
fn copy_of_bluray_pcm_into_mkv_is_stored_losslessly() {
    let src = dir("bluray").join("in.m2ts");
    // Checked in: ffmpeg 4.4 has no pcm_bluray encoder.
    std::fs::write(&src, include_bytes!("fixtures/pcm_bluray.m2ts")).unwrap();
    let (got, log) = encode(&src, "copy", "mkv", false);
    assert_eq!(got, want(&[("flac", 2)]), "{log}");
}

#[test]
fn compat_mode_uses_aac_and_says_the_choice_was_not_used() {
    let src = dir("compat").join("in.mkv");
    sample(&src, &[("ac3", "stereo", 192)]);
    let (got, log) = encode(&src, "copy", "mp4", true);
    assert_eq!(got, want(&[("aac", 2)]), "{log}");
    assert!(log.contains("--audio copy"), "{log}");
}

/// Six-channel layouts with a back centre or front centres, which AC3 and
/// EAC3 lack: ffmpeg alone would write 5.0, one channel short.
const NO_AC3_LAYOUT: [&str; 3] = ["6.0", "6.0(front)", "hexagonal"];

#[test]
fn a_layout_ac3_lacks_loses_no_channel_without_a_note() {
    for codec in ["ac3", "eac3"] {
        for (i, layout) in NO_AC3_LAYOUT.iter().enumerate() {
            let src = dir(&format!("layout-{codec}-{i}")).join("in.mkv");
            sample(&src, &[("flac", layout, 0)]);
            // MKV can keep the track.
            let (got, log) = encode(&src, codec, "mkv", false);
            assert_eq!(got, want(&[("flac", 6)]), "{layout}: {log}");
            assert!(log.contains("NOTE: Audio 0"), "{layout}: {log}");
            // MP4 cannot: all six are mixed into 5.1.
            let (got, log) = encode(&src, codec, "mp4", false);
            assert_eq!(got, want(&[(codec, 6)]), "{layout}: {log}");
            assert!(log.contains("downmixing to 5.1"), "{layout}: {log}");
        }
    }
}

#[test]
fn copy_of_pcm_matroska_has_no_tag_for_becomes_flac() {
    let src = dir("f32be").join("in.mov");
    sample(&src, &[("pcm_f32be", "stereo", 0)]);
    let (got, log) = encode(&src, "copy", "mkv", false);
    assert_eq!(got, want(&[("flac", 2)]), "{log}");
}
