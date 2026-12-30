//! A source is never removed when its output does not keep all of its Dolby
//! Vision or HDR10+ metadata: run the real encode loop against stub ffmpeg
//! and MP4Box and check what is left on disk.
//!
//! The stub handles any command whose arguments contain `STUBSRC` and passes
//! the rest to the system ffmpeg. For a raw HEVC demux it copies the fixture
//! named after the source (`<name>.source.h265` or `<name>.encoded.h265`);
//! everything else writes `ENCODED:<input path>`. The stub MP4Box reports a
//! version that can package Dolby Vision and then fails.

#![cfg(all(unix, feature = "dovi"))]

use histv_lib::encoder::{run_encode_loop, BatchSettings, EncoderInfo};
use histv_lib::events::{BatchControl, EventSink};
use histv_lib::probe::ProbeResult;
use histv_lib::queue::{AudioStreamInfo, QueueItem, QueueItemStatus};
use histv_lib::staging::WaveItem;
use std::path::PathBuf;
use std::sync::{Mutex, Once};

mod common;

static SETUP: Once = Once::new();

fn root() -> PathBuf {
    PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("dynamic-metadata")
}

fn setup() {
    SETUP.call_once(|| {
        let root = root();
        let _ = std::fs::remove_dir_all(&root);
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let real = std::env::var_os("PATH")
            .and_then(|p| {
                std::env::split_paths(&p)
                    .map(|d| d.join("ffmpeg"))
                    .find(|p| p.is_file())
            })
            .unwrap_or_else(|| PathBuf::from("/bin/false"));
        let ffmpeg = format!(
            r#"#!/bin/sh
[ "$*" = -version ] && {{ echo 'ffmpeg version 6.1.1-stub'; exit 0; }}
case "$*" in *STUBSRC*) ;; *) exec "{real}" "$@" ;; esac
in=""; prev=""; last=""
for a in "$@"; do [ "$prev" = "-i" ] && in="$a"; prev="$a"; last="$a"; done
# The completeness check's decode of the source.
[ "$last" = - ] && exit 0
name=$(basename "$in"); name=${{name%%.*}}
echo "$*" >> "{root}/$name.args"
case "$name:$last" in
  STUBSRC-hangdemux:*source.h265) echo $$ > "{root}/$name.pid"; exec sleep 30 ;;
esac
case "$last" in
  *source.h265|*encoded.h265)
    f="{root}/$name.$(basename "$last")"
    [ -f "$f" ] && {{ cp "$f" "$last"; exit 0; }} ;;
esac
printf 'ENCODED:%s' "$in" > "$last"
"#,
            real = real.display(),
            root = root.display()
        );
        let mp4box = format!(
            r#"#!/bin/sh
[ "$1" = -version ] && {{ echo 'MP4Box - GPAC version 2.4' >&2; exit 0; }}
case "$*" in *STUBSRC-hangbox*) echo $$ > "{root}/STUBSRC-hangbox.pid"; exec sleep 30 ;; esac
exit 1
"#,
            root = root.display()
        );
        use std::os::unix::fs::PermissionsExt;
        for (name, body) in [("ffmpeg", ffmpeg.as_str()), ("MP4Box", mp4box.as_str())] {
            let path = bin.join(name);
            std::fs::write(&path, body).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        common::write_stub_ffprobe(&bin);
        std::env::set_var("HISTV_TMP", root.join("staging"));
        histv_lib::ffmpeg::init(Some(&bin), None, &Sink::default());
        histv_lib::dovi_tools::init(Some(&bin), &Sink::default());
    });
}

// ── Bitstream fixtures ──────────────────────────────────────────

/// `stream` with `nal` added before the first slice of every picture, and
/// the number of pictures.
fn per_picture(stream: &[u8], nal: &[u8]) -> Vec<u8> {
    let starts: Vec<usize> = (0..stream.len().saturating_sub(2))
        .filter(|&i| stream[i..i + 3] == [0, 0, 1])
        .collect();
    let mut out = Vec::new();
    for (n, &start) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(stream.len());
        let body = &stream[start + 3..end];
        let is_vcl = (body[0] >> 1) & 0x3f < 32;
        if is_vcl && body.len() > 2 && body[2] & 0x80 != 0 {
            out.extend([0, 0, 0, 1]);
            out.extend_from_slice(nal);
        }
        out.extend_from_slice(&stream[start..end]);
    }
    out
}

const INTRA: &[u8] = include_bytes!("fixtures/intra_only.h265");
/// Twelve pictures with B-frames.
const BFRAMES: &[u8] = include_bytes!("fixtures/gop_bframes.h265");
/// A parameter set and no pictures.
const NO_PICTURES: &[u8] = &[0, 0, 0, 1, 0x40, 0x01];

fn rpu_stream() -> Vec<u8> {
    let rpu = dolby_vision::rpu::dovi_rpu::DoviRpu::profile81_config(
        &dolby_vision::rpu::generate::GenerateConfig::default(),
    )
    .unwrap();
    per_picture(INTRA, &rpu.write_hevc_unspec62_nalu().unwrap())
}

fn hdr10plus_stream() -> Vec<u8> {
    per_picture(INTRA, &hdr10plus_nal())
}

fn hdr10plus_nal() -> Vec<u8> {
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
    hdr10plus::hevc::encode_hdr10plus_nal(&meta, false).unwrap()
}

fn fixture(name: &str, part: &str, bytes: &[u8]) {
    setup();
    std::fs::write(root().join(format!("{name}.{part}.h265")), bytes).unwrap();
}

// ── Harness ─────────────────────────────────────────────────────

#[derive(Default)]
struct Sink {
    logs: Mutex<Vec<String>>,
    statuses: Mutex<Vec<String>>,
}

impl EventSink for Sink {
    fn log(&self, m: &str) {
        self.logs.lock().unwrap().push(m.to_string());
    }
    fn file_progress(&self, _: f64, _: f64, _: f64, _: Option<(u8, u8)>) {}
    fn batch_progress(&self, _: u32, _: usize) {}
    fn batch_status(&self, _: &str) {}
    fn queue_item_updated(&self, _: usize, s: &str) {
        self.statuses.lock().unwrap().push(s.to_string());
    }
    fn queue_item_probed(&self, _: usize, _: &QueueItem) {}
    fn batch_started(&self) {}
    fn batch_finished(&self, _: u32, _: u32, _: u32, _: &str) {}
    fn ffmpeg_stderr(&self, _: &str) {}
    fn batch_command(&self, _: &str) {}
    fn ffmpeg_download_progress(&self, _: &str) {}
    fn toast(&self, _: &str) {}
    fn post_batch(&self, _: &str, _: u32) {}
}

impl Sink {
    fn warning(&self) -> String {
        let logs = self.logs.lock().unwrap();
        logs.iter()
            .find(|l| l.contains("WARNING:") && l.contains("riginal kept"))
            .unwrap_or_else(|| panic!("no warning in {logs:#?}"))
            .clone()
    }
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

#[derive(Clone, Copy)]
enum Meta {
    Dovi,
    Hdr10Plus,
}

struct Job {
    dir: tempfile::TempDir,
    source: PathBuf,
    item: QueueItem,
    settings: BatchSettings,
    sink: Sink,
}

/// A source (1000 bytes of filler) probed as a 40 Mbps HDR HEVC file, to be
/// re-encoded with `encoder`.
fn job(name: &str, meta: Meta, mode: &str, encoder: &str) -> Job {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("out");
    std::fs::create_dir(&out).unwrap();
    let source = dir.path().join(format!("{name}.mkv"));
    std::fs::write(&source, vec![b's'; 1000]).unwrap();
    let item = QueueItem {
        full_path: source.to_string_lossy().into_owned(),
        file_name: format!("{name}.mkv"),
        base_name: name.to_string(),
        status: QueueItemStatus::Pending,
        source_bytes: 1000,
        probe: ProbeResult {
            video_codec: "hevc".into(),
            pix_fmt: "yuv420p".into(),
            video_width: 320,
            video_height: 240,
            video_bitrate_bps: 40_000_000.0,
            video_bitrate_mbps: 40.0,
            is_hdr: true,
            label: Default::default(),
            color_transfer: "smpte2084".into(),
            audio_streams: vec![AudioStreamInfo {
                index: 0,
                codec: "aac".into(),
                bitrate_kbps: 128,
                wide_lfe: false,
                resample_to: None,
                trimmed: false,
            }],
            duration_secs: 1.0,
            dovi_profile: matches!(meta, Meta::Dovi).then_some(8),
            dovi_bl_compat_id: matches!(meta, Meta::Dovi).then_some(1),
            has_hdr10plus: matches!(meta, Meta::Hdr10Plus),
            video_fps: 25.0,
            subtitle_stream_count: 0,
            orientation: Default::default(),
        },
    };
    let family = if encoder == "libx264" { "h264" } else { "hevc" };
    let settings = BatchSettings {
        compatibility_mode: false,
        preserve_av1: false,
        precision_mode: false,
        output_folder: out.to_string_lossy().into_owned(),
        output_mode: mode.to_string(),
        threshold: 4.0,
        qp_i: 20,
        qp_p: 22,
        crf_val: 20,
        rate_control_mode: "QP".to_string(),
        pix_fmt: "p010le".to_string(),
        delete_source: false,
        save_log: false,
        post_command: None,
        peak_multiplier: 1.5,
        threads: 0,
        low_priority: false,
        force_local: false,
        full_colour: String::new(),
        interlaced: String::new(),
        video_encoder: encoder.to_string(),
        codec_family: family.to_string(),
        audio_encoder: "auto".to_string(),
        audio_cap: 640,
        output_container: "mp4".to_string(),
        choice: Default::default(),
        fault: None,
    };
    Job {
        dir,
        source,
        item,
        settings,
        sink: Sink::default(),
    }
}

impl Job {
    fn run(&mut self, wave: bool) -> (u32, u32) {
        let plan = if wave {
            WaveItem::Wave {
                indices: vec![0],
                total_stage_bytes: 1000,
            }
        } else {
            WaveItem::Local { queue_index: 0 }
        };
        self.run_under(&Yes, plan)
    }

    fn run_under(&mut self, control: &dyn BatchControl, plan: WaveItem) -> (u32, u32) {
        let encoders: Vec<EncoderInfo> = [("libx264", "h264"), ("hevc_nvenc", "hevc")]
            .iter()
            .map(|&(name, family)| EncoderInfo {
                name: name.into(),
                codec_family: family.into(),
                is_hardware: !name.starts_with("lib"),
                pads_sizes: false,
            })
            .collect();
        let mut queue = vec![self.item.clone()];
        let rt = tokio::runtime::Runtime::new().unwrap();
        let (done, failed, _, _) = rt.block_on(run_encode_loop(
            &self.sink,
            control,
            &mut queue,
            &self.settings,
            &encoders,
            Some(vec![plan]),
            None,
        ));
        self.item = queue.remove(0);
        (done, failed)
    }

    fn assert_source_intact(&self) {
        assert!(
            std::fs::read(&self.source).ok() == Some(vec![b's'; 1000]),
            "source changed or removed: {:#?}",
            self.sink.logs.lock().unwrap()
        );
    }

    /// Replace mode: the source is the only file left, unchanged.
    fn assert_not_converted(&mut self, wave: bool, step: &str) {
        assert_eq!(self.run(wave), (0, 1));
        self.assert_source_intact();
        let left: Vec<PathBuf> = std::fs::read_dir(self.dir.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.is_file())
            .collect();
        assert_eq!(left, vec![self.source.clone()]);
        assert_eq!(self.item.status, QueueItemStatus::NotConverted);
        assert_eq!(
            self.sink
                .statuses
                .lock()
                .unwrap()
                .last()
                .map(String::as_str),
            Some("NotConverted")
        );
        let warning = self.sink.warning();
        assert!(warning.contains(step), "{warning}");
        assert!(
            warning.contains("Not converted, original kept"),
            "{warning}"
        );
    }

    /// Replace mode: the source gives way to the output.
    fn assert_converted(&mut self, wave: bool) {
        assert_eq!(self.run(wave), (1, 0));
        let log = self.sink.logs.lock().unwrap().join("\n");
        assert!(!self.source.exists(), "{log}");
        assert_eq!(self.item.status, QueueItemStatus::Done, "{log}");
    }
}

// ── Replace mode ────────────────────────────────────────────────

/// Compatibility mode is H.264, Dolby Vision or not.
#[test]
fn compatibility_mode_writes_h264_from_dolby_vision() {
    let mut j = job("STUBSRC-compat", Meta::Dovi, "replace", "libx264");
    j.settings.compatibility_mode = true;
    j.assert_converted(false);
    let args = std::fs::read_to_string(root().join("STUBSRC-compat.args")).unwrap();
    assert!(args.contains("-c:v libx264"), "{args}");
    assert!(
        !args.contains("libx265") && !args.contains("hevc"),
        "{args}"
    );
}

/// HDR10+ the probe did not see: further into the file than the probe read,
/// or in a source it does not examine.
#[test]
fn hdr10plus_found_after_the_probe_does_not_keep_the_original() {
    for (name, codec) in [("STUBSRC-late", "hevc"), ("STUBSRC-lateav1", "av1")] {
        let mut j = job(name, Meta::Hdr10Plus, "replace", "libx264");
        j.item.probe.has_hdr10plus = false;
        j.item.probe.video_codec = codec.into();
        let mut bytes = vec![b's'; 1000];
        bytes.extend(hdr10plus_nal());
        std::fs::write(&j.source, &bytes).unwrap();
        j.assert_converted(false);
        assert!(j.logged("HDR10+"), "{name}");
    }
}

/// A source that cannot be read through may carry HDR10+.
#[test]
fn replace_keeps_the_source_when_the_hdr10plus_check_fails() {
    let mut j = job("STUBSRC-unread", Meta::Hdr10Plus, "replace", "libx264");
    j.item.probe.has_hdr10plus = false;
    // A directory in the file's place: opening or reading it fails, as root too.
    std::fs::remove_file(&j.source).unwrap();
    std::fs::create_dir(&j.source).unwrap();
    assert_eq!(j.run(false), (0, 1));
    assert!(j.source.is_dir());
    assert_eq!(j.item.status, QueueItemStatus::NotConverted);
    let warning = j.sink.warning();
    assert!(warning.contains("HDR10+ check failed"), "{warning}");
    assert!(!root().join("STUBSRC-unread.args").exists(), "encoded");
}

/// A copy of VP9 can drop the HDR10+ its container holds beside the pictures.
#[test]
fn a_vp9_copy_with_hdr10plus_is_not_kept() {
    let mut j = job("STUBSRC-vp9", Meta::Hdr10Plus, "replace", "hevc_nvenc");
    j.item.probe.video_codec = "vp9".into();
    j.item.probe.video_bitrate_mbps = 1.0;
    j.item.probe.video_bitrate_bps = 1_000_000.0;
    j.assert_converted(false);
}

#[test]
fn replace_still_converts_an_av1_file_without_hdr10plus() {
    let mut j = job("STUBSRC-av1sdr", Meta::Hdr10Plus, "replace", "libx264");
    j.item.probe.has_hdr10plus = false;
    j.item.probe.video_codec = "av1".into();
    j.item.probe.is_hdr = false;
    j.item.probe.color_transfer = "bt709".into();
    assert_eq!(j.run(false), (1, 0), "{:#?}", j.sink.logs.lock().unwrap());
    assert_eq!(j.item.status, QueueItemStatus::Done);
}

#[test]
fn failed_dolby_vision_packaging_does_not_keep_an_hdr10_original() {
    fixture("STUBSRC-dvbox", "source", &rpu_stream());
    fixture("STUBSRC-dvbox", "encoded", INTRA);
    let mut j = job("STUBSRC-dvbox", Meta::Dovi, "replace", "hevc_nvenc");
    j.assert_converted(false);
}

#[test]
fn failed_dolby_vision_extraction_does_not_keep_an_hdr10_original() {
    let mut j = job("STUBSRC-dvext", Meta::Dovi, "replace", "hevc_nvenc");
    j.assert_converted(false);
}

#[test]
fn failed_hdr10plus_extraction_does_not_keep_the_original() {
    let mut j = job("STUBSRC-hpext", Meta::Hdr10Plus, "replace", "hevc_nvenc");
    j.assert_converted(false);
}

#[test]
fn failed_hdr10plus_injection_does_not_keep_the_original() {
    fixture("STUBSRC-hpinj", "source", &hdr10plus_stream());
    fixture("STUBSRC-hpinj", "encoded", NO_PICTURES);
    let mut j = job("STUBSRC-hpinj", Meta::Hdr10Plus, "replace", "hevc_nvenc");
    j.assert_converted(false);
}

/// ffmpeg before 7 can hand the VAAPI remux stale parameter sets.
#[test]
fn vaapi_hdr10plus_on_an_old_ffmpeg_does_not_keep_the_original() {
    fixture("STUBSRC-vaapi", "source", &hdr10plus_stream());
    fixture("STUBSRC-vaapi", "encoded", INTRA);
    let mut j = job("STUBSRC-vaapi", Meta::Hdr10Plus, "replace", "hevc_vaapi");
    j.assert_converted(false);
}

#[test]
fn an_encoder_without_hdr10plus_does_not_keep_the_original() {
    let mut j = job("STUBSRC-hp264", Meta::Hdr10Plus, "replace", "libx264");
    j.assert_converted(false);
}

#[test]
fn sdr_output_from_an_hdr10_base_does_not_keep_the_original() {
    let mut j = job("STUBSRC-dvsdr", Meta::Dovi, "replace", "libx264");
    j.settings.pix_fmt = "yuv420p".into();
    j.assert_converted(false);
}

#[test]
fn a_failed_step_does_not_keep_a_staged_original() {
    let mut j = job("STUBSRC-wave", Meta::Hdr10Plus, "replace", "hevc_nvenc");
    j.assert_converted(true);
}

#[test]
fn replace_still_replaces_a_stream_copy() {
    let mut j = job("STUBSRC-copy", Meta::Hdr10Plus, "replace", "hevc_nvenc");
    j.item.probe.video_bitrate_mbps = 1.0;
    j.item.probe.video_bitrate_bps = 1_000_000.0;
    // The bitrate is re-read from the MKV size, less the audio.
    j.item.probe.audio_streams.clear();
    assert_eq!(j.run(false), (1, 0), "{:#?}", j.sink.logs.lock().unwrap());
    assert!(!j.source.exists());
    assert_eq!(j.item.status, QueueItemStatus::Done);
}

/// Metadata for half the pictures: which picture each belongs to is unknown.
fn half_covered(metadata: Vec<u8>) -> Vec<u8> {
    [metadata, INTRA.to_vec()].concat()
}

impl Job {
    fn logged(&self, what: &str) -> bool {
        self.sink
            .logs
            .lock()
            .unwrap()
            .iter()
            .any(|l| l.contains(what))
    }
}

#[test]
fn hdr10plus_in_an_unverified_order_is_not_written_into_the_output() {
    fixture(
        "STUBSRC-hporder",
        "source",
        &half_covered(hdr10plus_stream()),
    );
    fixture("STUBSRC-hporder", "encoded", INTRA);
    let mut j = job("STUBSRC-hporder", Meta::Hdr10Plus, "folder", "hevc_nvenc");
    j.run(false);
    assert!(j.logged("could not be matched") || j.logged("metadata frames for"));
    assert!(!j.logged("HDR10+: Injecting"));
}

#[test]
fn incomplete_dolby_vision_data_is_not_written_into_the_output() {
    fixture("STUBSRC-dvpart", "source", &half_covered(rpu_stream()));
    fixture("STUBSRC-dvpart", "encoded", INTRA);
    let mut j = job("STUBSRC-dvpart", Meta::Dovi, "folder", "hevc_nvenc");
    j.run(false);
    assert!(j.logged("RPUs for"));
    assert!(!j.logged("DV: Extracting encoded HEVC"));
}

/// MP4Box writes the record on the packaged file. The encode itself has none
/// of the data a record would promise.
#[test]
fn an_encode_left_without_dolby_vision_data_carries_no_record_of_it() {
    let mut j = job("STUBSRC-dvnorec", Meta::Dovi, "folder", "hevc_nvenc");
    j.run(false);
    let args = std::fs::read_to_string(root().join("STUBSRC-dvnorec.args")).unwrap();
    let encode = args
        .lines()
        .find(|l| l.contains("-c:v hevc_nvenc"))
        .unwrap();
    assert!(!encode.contains("-strict"), "{encode}");
}

// ── Which Dolby Vision keeps the original ───────────────────────

/// Profile and base layer compatibility, and whether that base is a picture
/// on its own.
const PROFILES: [(u8, Option<u8>, bool); 8] = [
    (5, Some(0), false),
    (5, None, false),
    (7, Some(6), true),
    (7, Some(0), false),
    (8, Some(1), true),
    (8, Some(2), true),
    (8, Some(4), true),
    (8, None, false),
];

/// The ways an encode ends up without its source's Dolby Vision.
const ROUTES: [&str; 3] = ["sdr", "extraction", "packaging"];

/// Replace mode and delete source remove a Dolby Vision original only when the
/// file without its Dolby Vision is still a picture.
#[test]
fn a_dolby_vision_original_is_removed_only_when_its_base_layer_stands() {
    for (profile, compat, stands) in PROFILES {
        for route in ROUTES {
            for delete in [false, true] {
                let name = format!("STUBSRC-m{profile}{}{route}{delete}", compat.unwrap_or(9));
                if route == "packaging" {
                    fixture(&name, "source", &rpu_stream());
                    fixture(&name, "encoded", INTRA);
                }
                let mode = if delete { "folder" } else { "replace" };
                let encoder = if route == "sdr" {
                    "libx264"
                } else {
                    "hevc_nvenc"
                };
                let mut j = job(&name, Meta::Dovi, mode, encoder);
                j.item.probe.dovi_profile = Some(profile);
                j.item.probe.dovi_bl_compat_id = compat;
                j.settings.delete_source = delete;
                if route == "sdr" {
                    j.settings.pix_fmt = "yuv420p".into();
                }
                j.run(false);
                let log = j.sink.logs.lock().unwrap().join("\n");
                let case = format!("{profile}.{compat:?} {route} delete {delete}\n{log}");
                assert_eq!(!j.source.exists(), stands, "{case}");
                if stands {
                    assert_eq!(j.item.status, QueueItemStatus::Done, "{case}");
                } else {
                    j.assert_source_intact();
                }
            }
        }
    }
}

/// Without a label saying the base is HDR, the encode would write its pictures
/// as standard range.
#[test]
fn an_unlabelled_hdr_base_does_not_stand_for_the_original() {
    let mut j = job("STUBSRC-nolabel", Meta::Dovi, "replace", "libx264");
    j.item.probe.is_hdr = false;
    j.item.probe.color_transfer = String::new();
    j.settings.pix_fmt = "yuv420p".into();
    j.run(false);
    j.assert_source_intact();
}

/// HDR10+ left out is an ordinary loss: the HDR10 picture is whole.
#[test]
fn hdr10plus_that_cannot_be_carried_does_not_keep_the_original() {
    for delete in [false, true] {
        for encoder in ["libx264", "hevc_nvenc"] {
            let name = format!("STUBSRC-hpgone{encoder}{delete}");
            let mode = if delete { "folder" } else { "replace" };
            let mut j = job(&name, Meta::Hdr10Plus, mode, encoder);
            j.settings.delete_source = delete;
            assert_eq!(j.run(false), (1, 0), "{:#?}", j.sink.logs.lock().unwrap());
            assert!(!j.source.exists());
            assert_eq!(j.item.status, QueueItemStatus::Done);
        }
    }
}

// ── Delete source and separate outputs ──────────────────────────

#[test]
fn delete_source_deletes_an_hdr10_original_when_packaging_fails() {
    fixture("STUBSRC-dvdel", "source", &rpu_stream());
    fixture("STUBSRC-dvdel", "encoded", INTRA);
    let mut j = job("STUBSRC-dvdel", Meta::Dovi, "folder", "hevc_nvenc");
    j.settings.delete_source = true;
    let output = j.dir.path().join("out/STUBSRC-dvdel.mp4");
    assert_eq!(j.run(false), (1, 0));
    assert!(output.exists());
    assert_eq!(j.item.status, QueueItemStatus::Done);
    assert!(!j.source.exists());
}

#[test]
fn delete_source_keeps_a_staged_source() {
    let mut j = job("STUBSRC-wavedel", Meta::Hdr10Plus, "beside", "hevc_nvenc");
    j.settings.delete_source = true;
    let output = j.dir.path().join("output/STUBSRC-wavedel.mp4");
    assert_eq!(j.run(true), (1, 0));
    assert!(output.exists());
    assert_eq!(j.item.status, QueueItemStatus::Done);
    j.assert_source_intact();
}

#[test]
fn a_separate_output_is_written_without_hdr10plus() {
    let mut j = job("STUBSRC-folder", Meta::Hdr10Plus, "folder", "libx264");
    let output = j.dir.path().join("out/STUBSRC-folder.mp4");
    assert_eq!(j.run(false), (1, 0));
    assert!(output.exists());
    assert_eq!(j.item.status, QueueItemStatus::Done);
    j.assert_source_intact();
}

#[test]
fn delete_source_still_deletes_a_file_without_dynamic_metadata() {
    let mut j = job("STUBSRC-plain", Meta::Hdr10Plus, "folder", "libx264");
    j.item.probe.has_hdr10plus = false;
    j.settings.delete_source = true;
    assert_eq!(j.run(false), (1, 0));
    assert!(!j.source.exists());
    assert_eq!(j.item.status, QueueItemStatus::Done);
}

/// ffmpeg writes the Dolby Vision configuration record into MP4 only with
/// `-strict unofficial`.
#[test]
fn a_dolby_vision_copy_into_mp4_keeps_the_configuration_record() {
    let mut j = job("STUBSRC-dvcopy", Meta::Dovi, "replace", "hevc_nvenc");
    j.item.probe.video_bitrate_mbps = 1.0;
    j.item.probe.video_bitrate_bps = 1_000_000.0;
    j.item.probe.audio_streams.clear();
    assert_eq!(j.run(false), (1, 0), "{:#?}", j.sink.logs.lock().unwrap());
    let args = std::fs::read_to_string(root().join("STUBSRC-dvcopy.args")).unwrap();
    assert!(args.contains("-strict unofficial"), "{args}");
}

/// The stub ffprobe finds no record in this copy.
#[test]
fn a_copy_that_lost_its_dolby_vision_record_keeps_the_original() {
    for mode in ["folder", "replace"] {
        let mut j = job("STUBSRC-norecord", Meta::Dovi, mode, "hevc_nvenc");
        j.settings.delete_source = mode == "folder";
        j.item.probe.video_bitrate_mbps = 1.0;
        j.item.probe.video_bitrate_bps = 1_000_000.0;
        j.item.probe.audio_streams.clear();
        assert_eq!(j.run(false), (0, 1), "{mode}");
        j.assert_source_intact();
        let logs = j.sink.logs.lock().unwrap().join("\n");
        assert!(logs.contains("lose its Dolby Vision record"), "{logs}");
    }
}

#[test]
fn replace_keeps_the_source_of_a_profile_5_copy() {
    let mut j = job("STUBSRC-p5copy", Meta::Dovi, "replace", "hevc_nvenc");
    j.item.probe.dovi_profile = Some(5);
    j.item.probe.video_bitrate_mbps = 1.0;
    j.item.probe.video_bitrate_bps = 1_000_000.0;
    j.item.probe.audio_streams.clear();
    j.assert_not_converted(false, "profile 5 sample entry");
}

// ── Picture order ───────────────────────────────────────────────

/// Raw HEVC carries no timestamps, so reordered pictures cannot be remuxed.
#[test]
fn b_frames_that_cannot_carry_hdr10plus_do_not_keep_the_original() {
    fixture(
        "STUBSRC-bf",
        "source",
        &per_picture(BFRAMES, &hdr10plus_nal()),
    );
    fixture("STUBSRC-bf", "encoded", BFRAMES);
    let mut j = job("STUBSRC-bf", Meta::Hdr10Plus, "replace", "hevc_nvenc");
    j.assert_converted(false);
}

#[test]
fn hdr10plus_is_encoded_without_b_frames() {
    fixture("STUBSRC-nobf", "source", &hdr10plus_stream());
    let mut j = job("STUBSRC-nobf", Meta::Hdr10Plus, "replace", "hevc_nvenc");
    j.run(false);
    let args = std::fs::read_to_string(root().join("STUBSRC-nobf.args")).unwrap();
    assert!(args.contains("-bf 0"), "{args}");
}

/// Cancels once the named stub tool has started and written its process number.
struct CancelWhenRunning(PathBuf);

impl BatchControl for CancelWhenRunning {
    fn should_cancel_current(&self) -> bool {
        std::fs::read_to_string(&self.0).is_ok_and(|pid| pid.ends_with('\n'))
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

/// The helper tools read the whole file: Cancel stops them where they are.
#[cfg(target_os = "linux")]
#[test]
fn cancel_stops_a_running_dynamic_metadata_tool() {
    for (name, meta) in [
        // While the metadata is being read from the source.
        ("STUBSRC-hangdemux", Meta::Dovi),
        ("STUBSRC-hangdemux", Meta::Hdr10Plus),
        // While MP4Box packages the output.
        ("STUBSRC-hangbox", Meta::Dovi),
    ] {
        fixture("STUBSRC-hangbox", "source", &rpu_stream());
        fixture("STUBSRC-hangbox", "encoded", INTRA);
        let pid_file = root().join(format!("{name}.pid"));
        let _ = std::fs::remove_file(&pid_file);
        let mut j = job(name, meta, "replace", "hevc_nvenc");
        let started = std::time::Instant::now();
        let control = CancelWhenRunning(pid_file.clone());
        j.run_under(&control, WaveItem::Local { queue_index: 0 });
        let log = j.sink.logs.lock().unwrap().join("\n");
        assert!(started.elapsed().as_secs() < 20, "{name}: {log}");
        assert_eq!(j.item.status, QueueItemStatus::Cancelled, "{name}: {log}");
        j.assert_source_intact();
        let files = std::fs::read_dir(j.dir.path())
            .unwrap()
            .filter(|e| e.as_ref().unwrap().path().is_file())
            .count();
        assert_eq!(files, 1, "{name}: {log}");
        let pid = std::fs::read_to_string(&pid_file).unwrap();
        let running = std::path::Path::new("/proc").join(pid.trim()).exists();
        assert!(!running, "{name}: the tool outlived the cancel");
    }
}

/// An output whose Dolby Vision record cannot be looked for may still carry it.
#[test]
fn replace_keeps_the_source_when_the_dolby_vision_record_cannot_be_removed() {
    let mut j = job("STUBSRC-dvrec", Meta::Dovi, "replace", "libx264");
    j.settings.output_container = "mkv".into();
    // SDR output, so the record is one to drop.
    j.settings.pix_fmt = "yuv420p".into();
    assert_eq!(j.run(false), (0, 1), "{:#?}", j.sink.logs.lock().unwrap());
    j.assert_source_intact();
    assert_eq!(j.item.status, QueueItemStatus::Failed);
    let left: Vec<PathBuf> = std::fs::read_dir(j.dir.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.is_file())
        .collect();
    assert_eq!(left, vec![j.source.clone()]);
}
