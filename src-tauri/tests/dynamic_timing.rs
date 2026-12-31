//! A converted HDR10+ or Dolby Vision file plays every picture at its time,
//! with its own metadata, or the original is kept: run the real encode loop
//! with the system ffmpeg (and MP4Box for Dolby Vision) on generated clips.
//!
//! Tests return early, saying why, where ffmpeg has no libx265 or MP4Box is
//! missing.

#![cfg(all(unix, feature = "dovi"))]

mod common;

use histv_lib::encoder::{run_encode_loop, BatchSettings};
use histv_lib::events::{BatchControl, EventSink};
use histv_lib::probe::ProbeResult;
use histv_lib::queue::{QueueItem, QueueItemStatus};
use histv_lib::staging::WaveItem;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, Once};

const FRAMES: usize = 48;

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

static SETUP: Once = Once::new();

fn setup() {
    SETUP.call_once(|| {
        histv_lib::ffmpeg::init(None, None, &Sink::default());
        histv_lib::dovi_tools::init(None, &Sink::default());
    });
}

fn has_x265() -> bool {
    let found = Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("libx265"));
    if !found {
        eprintln!("skipped: ffmpeg with libx265 not found");
    }
    found
}

fn output_of(program: &str, args: &[&str]) -> Vec<u8> {
    let out = Command::new(program).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

fn ffmpeg(args: &[&str]) -> Vec<u8> {
    let mut all = vec!["-nostdin", "-v", "error", "-y"];
    all.extend_from_slice(args);
    output_of("ffmpeg", &all)
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

// ── Source clips ────────────────────────────────────────────────

#[derive(Clone, Copy)]
enum Meta {
    Dovi,
    Hdr10Plus,
}

/// The metadata NAL of the picture shown `n`th.
fn metadata_nal(meta: Meta, n: usize) -> Vec<u8> {
    match meta {
        Meta::Hdr10Plus => hdr10plus::hevc::encode_hdr10plus_nal(
            &hdr10plus::metadata::Hdr10PlusMetadata {
                itu_t_t35_country_code: 0xB5,
                itu_t_t35_terminal_provider_code: 0x3C,
                itu_t_t35_terminal_provider_oriented_code: 1,
                application_identifier: 4,
                application_version: 1,
                num_windows: 1,
                average_maxrgb: 1000 + n as u32 * 37,
                profile: "A".into(),
                ..Default::default()
            },
            false,
        )
        .unwrap(),
        Meta::Dovi => dolby_vision::rpu::dovi_rpu::DoviRpu::profile81_config(
            &dolby_vision::rpu::generate::GenerateConfig {
                source_max_pq: Some(3000 + n as u16),
                ..Default::default()
            },
        )
        .unwrap()
        .write_hevc_unspec62_nalu()
        .unwrap(),
    }
}

/// Byte ranges of the NAL units of an Annex B stream, start codes left out.
fn nals(stream: &[u8]) -> Vec<std::ops::Range<usize>> {
    let starts: Vec<usize> = (0..stream.len().saturating_sub(2))
        .filter(|&i| stream[i..i + 3] == [0, 0, 1])
        .collect();
    starts
        .iter()
        .enumerate()
        .map(|(n, &s)| {
            let mut end = starts.get(n + 1).copied().unwrap_or(stream.len());
            while end > s + 3 && stream[end - 1] == 0 {
                end -= 1;
            }
            s + 3..end
        })
        .collect()
}

/// The metadata NALs of a video, in stream order.
fn stream_metadata(video: &Path, meta: Meta) -> Vec<Vec<u8>> {
    let stream = ffmpeg(&[
        "-i",
        text(video),
        "-map",
        "0:v:0",
        "-c",
        "copy",
        "-bsf:v",
        "hevc_mp4toannexb",
        "-f",
        "hevc",
        "-",
    ]);
    let want = metadata_nal(meta, 0);
    nals(&stream)
        .into_iter()
        .map(|r| &stream[r])
        .filter(|n| match meta {
            Meta::Dovi => n[0] == want[0],
            // SEI prefix holding ITU-T T.35 user data with Samsung's code.
            Meta::Hdr10Plus => n[0] == want[0] && n[2] == 4 && n[4..7] == want[4..7],
        })
        .map(<[u8]>::to_vec)
        .collect()
}

/// Presentation times in seconds, relative to the first, in order.
fn times(video: &Path) -> Vec<f64> {
    let out = output_of(
        "ffprobe",
        &[
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-show_entries",
            "packet=pts_time",
            "-of",
            "csv=p=0",
            text(video),
        ],
    );
    let mut t: Vec<f64> = String::from_utf8_lossy(&out)
        .lines()
        .filter_map(|l| l.trim_end_matches(',').parse().ok())
        .collect();
    t.sort_by(f64::total_cmp);
    t.iter().map(|v| v - t[0]).collect()
}

/// The codec of each stream.
fn codecs(video: &Path) -> Vec<String> {
    let out = output_of(
        "ffprobe",
        &[
            "-v",
            "error",
            "-show_entries",
            "stream=codec_name",
            "-of",
            "csv=p=0",
            text(video),
        ],
    );
    let mut codecs: Vec<String> = String::from_utf8_lossy(&out)
        .lines()
        .map(|l| l.trim_end_matches(',').to_string())
        // 4.4 writes a blank line per side data section.
        .filter(|l| !l.is_empty())
        .collect();
    codecs.sort();
    codecs
}

/// Every picture as small grey pixels, in playing order.
fn pictures(video: &Path) -> Vec<Vec<u8>> {
    ffmpeg(&[
        "-i",
        text(video),
        "-map",
        "0:v:0",
        // Number the pictures so none is dropped or repeated; -fps_mode is
        // newer than ffmpeg 4.4.
        "-vf",
        "scale=80:60,format=gray,settb=1/30,setpts=N",
        "-r",
        "30",
        "-f",
        "rawvideo",
        "-",
    ])
    .chunks(80 * 60)
    .map(<[u8]>::to_vec)
    .collect()
}

/// Write an HEVC source with B-frames whose metadata NAL number `n` belongs
/// to the `n`th picture shown. `seconds` gives that picture's time.
fn source_clip(path: &Path, meta: Meta, audio: &str, seconds: &dyn Fn(usize) -> f64) {
    let raw = path.with_extension("raw.h265");
    // The stream states this rate, and the last picture lasts one turn of it.
    let rate = 1.0 / (seconds(1) - seconds(0));
    let input = format!("testsrc2=s=320x240:r={rate}:d=2,trim=end_frame={FRAMES}");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        &input,
        "-c:v",
        "libx265",
        "-pix_fmt",
        "yuv420p10le",
        "-crf",
        "4",
        "-x265-params",
        "log-level=error:bframes=3:b-adapt=0:keyint=24:min-keyint=24:scenecut=0:open-gop=0:repeat-headers=1:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc",
        "-f",
        "hevc",
        text(&raw),
    ]);
    // Frames are listed as shown; their positions give the stream order.
    let listed = output_of(
        "ffprobe",
        &[
            "-v",
            "error",
            "-show_entries",
            "frame=pkt_pos",
            "-of",
            "csv=p=0",
            text(&raw),
        ],
    );
    let positions: Vec<u64> = String::from_utf8_lossy(&listed)
        .lines()
        .filter_map(|l| l.trim_end_matches(',').parse().ok())
        .collect();
    assert_eq!(positions.len(), FRAMES);
    let mut shown: Vec<usize> = (0..FRAMES).collect();
    shown.sort_by_key(|&n| positions[n]);
    assert!(
        shown.windows(2).any(|w| w[0] > w[1]),
        "source has no B-frames"
    );

    let stream = std::fs::read(&raw).unwrap();
    let mut with_meta = Vec::new();
    let mut picture = 0;
    for r in nals(&stream) {
        let body = &stream[r];
        let is_vcl = (body[0] >> 1) & 0x3f < 32;
        if is_vcl && body[2] & 0x80 != 0 {
            with_meta.extend([0, 0, 0, 1]);
            with_meta.extend(metadata_nal(meta, shown[picture]));
            picture += 1;
        }
        with_meta.extend([0, 0, 0, 1]);
        with_meta.extend_from_slice(body);
    }
    assert_eq!(picture, FRAMES);
    std::fs::write(&raw, with_meta).unwrap();

    // Give each packet its time; raw HEVC carries none. ffmpeg 4.4 splits a
    // bitstream filter list at every comma, so the expressions use none.
    let pts: Vec<String> = shown
        .iter()
        .enumerate()
        .map(|(d, &n)| format!("not(N-{d})*{}", seconds(n)))
        .collect();
    let dts: Vec<String> = (0..FRAMES)
        .map(|d| format!("not(N-{d})*{}", seconds(d)))
        .collect();
    // Decode times run a fixed second ahead of presentation.
    let setts = format!(
        "setts=pts=({})/TB:dts=({}-1)/TB",
        pts.join("+"),
        dts.join("+")
    );
    let timed = path.with_extension("timed.mp4");
    ffmpeg(&[
        "-framerate",
        "30000/1001",
        "-i",
        text(&raw),
        "-f",
        "lavfi",
        "-i",
        "sine=frequency=440:duration=1.5",
        "-c:v",
        "copy",
        "-c:a",
        audio,
        "-bsf:v",
        &setts,
        text(&timed),
    ]);
    if path.extension().is_some_and(|e| e == "mkv") {
        // ffmpeg 4.4 scales setts times wrongly when writing Matroska itself,
        // and copies negative decode times into it unevenly.
        ffmpeg(&[
            "-i",
            text(&timed),
            "-map",
            "0",
            "-c",
            "copy",
            "-avoid_negative_ts",
            "make_zero",
            text(path),
        ]);
        std::fs::remove_file(&timed).unwrap();
    } else {
        std::fs::rename(&timed, path).unwrap();
    }
    std::fs::remove_file(&raw).unwrap();
}

// ── Harness ─────────────────────────────────────────────────────

struct Job {
    _dir: tempfile::TempDir,
    source: PathBuf,
    /// Copy of the source as it was before the run.
    original: PathBuf,
    item: QueueItem,
    sink: Sink,
}

/// Re-encode a generated clip in Replace mode with libx265.
fn replace(meta: Meta, ext: &str, seconds: &dyn Fn(usize) -> f64) -> Job {
    replace_with_audio(meta, ext, "aac", seconds)
}

fn replace_with_audio(meta: Meta, ext: &str, audio: &str, seconds: &dyn Fn(usize) -> f64) -> Job {
    setup();
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join(format!("clip.{ext}"));
    source_clip(&source, meta, audio, seconds);
    let original = dir.path().join(format!("original.{ext}"));
    std::fs::copy(&source, &original).unwrap();
    // As probed; Dolby Vision clips carry no configuration record to read.
    let mut probe = probe_of(&source);
    if matches!(meta, Meta::Dovi) {
        probe.dovi_profile = Some(8);
        probe.dovi_bl_compat_id = Some(1);
    }
    let item = QueueItem {
        full_path: source.to_string_lossy().into_owned(),
        file_name: format!("clip.{ext}"),
        base_name: "clip".into(),
        status: QueueItemStatus::Pending,
        source_bytes: std::fs::metadata(&source).unwrap().len(),
        probe,
    };
    let settings = BatchSettings {
        compatibility_mode: false,
        preserve_av1: false,
        precision_mode: false,
        output_folder: "output".into(),
        output_mode: "replace".into(),
        threshold: 0.2,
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
        video_encoder: "libx265".into(),
        codec_family: "hevc".into(),
        audio_encoder: "auto".to_string(),
        audio_cap: 640,
        output_container: "auto".to_string(),
        choice: Default::default(),
        fault: None,
    };
    let sink = Sink::default();
    let mut queue = vec![item];
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(run_encode_loop(
            &sink,
            &Yes,
            &mut queue,
            &settings,
            &[],
            Some(vec![WaveItem::Local { queue_index: 0 }]),
            None,
        ));
    Job {
        _dir: dir,
        source,
        original,
        item: queue.remove(0),
        sink,
    }
}

fn probe_of(video: &Path) -> ProbeResult {
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(histv_lib::probe::probe_file(text(video), &Sink::default()))
        .unwrap()
}

impl Job {
    fn log(&self) -> String {
        self.sink.0.lock().unwrap().join("\n")
    }

    fn assert_converted_in_time(&self, meta: Meta) {
        assert_eq!(self.item.status, QueueItemStatus::Done, "{}", self.log());
        assert!(!self.log().contains("copying video"), "{}", self.log());
        let output = if self.source.exists() {
            self.source.clone()
        } else {
            self.source.with_extension("mp4")
        };
        assert_ne!(
            std::fs::read(&output).unwrap(),
            std::fs::read(&self.original).unwrap()
        );

        let (want, got) = (times(&self.original), times(&output));
        assert_eq!(got.len(), want.len(), "{}", self.log());
        for (n, (w, g)) in want.iter().zip(&got).enumerate() {
            assert!((w - g).abs() < 0.005, "picture {n} at {g}, not {w}");
        }

        assert_eq!(codecs(&output), codecs(&self.original), "{}", self.log());

        let (want, got) = (pictures(&self.original), pictures(&output));
        assert_eq!((want.len(), got.len()), (FRAMES, FRAMES));
        for (n, picture) in got.iter().enumerate() {
            let distance = |other: &Vec<u8>| -> u64 {
                picture
                    .iter()
                    .zip(other)
                    .map(|(&a, &b)| u64::from(a.abs_diff(b)).pow(2))
                    .sum()
            };
            let nearest = (0..want.len()).min_by_key(|&m| distance(&want[m]));
            assert_eq!(nearest, Some(n), "wrong picture in place {n}");
        }

        // The `n`th picture shown carries the `n`th metadata, wherever the
        // stream puts it.
        let listed = output_of(
            "ffprobe",
            &[
                "-v",
                "error",
                "-select_streams",
                "v:0",
                "-show_entries",
                "packet=pts",
                "-of",
                "csv=p=0",
                text(&output),
            ],
        );
        let pts: Vec<i64> = String::from_utf8_lossy(&listed)
            .lines()
            .filter_map(|l| l.trim_end_matches(',').parse().ok())
            .collect();
        let mut sorted = pts.clone();
        sorted.sort_unstable();
        let carried = stream_metadata(&output, meta);
        assert_eq!(carried.len(), FRAMES, "{}", self.log());
        for (decode, nal) in carried.iter().enumerate() {
            let shown = sorted.binary_search(&pts[decode]).unwrap();
            assert!(
                *nal == metadata_nal(meta, shown),
                "picture {shown} carries another picture's metadata"
            );
        }
    }

    /// Replaced by a file without the dynamic metadata, its pictures over the
    /// same time and its sound as it was.
    fn assert_converted_without_it(&self) {
        assert_eq!(self.item.status, QueueItemStatus::Done, "{}", self.log());
        let output = self.source.clone();
        let (want, got) = (times(&self.original), times(&output));
        let (want, got) = (want.last().unwrap(), got.last().unwrap());
        assert!((want - got).abs() < 0.1, "{want} became {got}");
        assert_eq!(codecs(&output), codecs(&self.original), "{}", self.log());
    }
}

fn constant(n: usize) -> f64 {
    n as f64 * 1001.0 / 30000.0
}

/// Half the clip at 30000/1001 fps, half at a third of that.
fn variable(n: usize) -> f64 {
    constant(n + 2 * n.saturating_sub(FRAMES / 2))
}

/// 60 pictures a second with one 12 ms late and the next 3 ms early: close
/// enough for ffmpeg's grid to drop one, and for the raw HEVC remux to even out.
fn uneven(n: usize) -> f64 {
    n as f64 / 60.0
        + match n {
            25 => 0.012,
            26 => -0.003,
            _ => 0.0,
        }
}

/// Replaced by a file the metadata step rebuilt at an even rate, its pictures
/// within what that step is allowed.
fn replaces_an_uneven_clip(meta: Meta, ext: &str) {
    let job = replace(meta, ext, &uneven);
    let log = job.log();
    assert!(log.contains("-enc_time_base"), "{log}");
    assert_eq!(job.item.status, QueueItemStatus::Done, "{log}");
    let preserved = match meta {
        Meta::Dovi => "Dolby Vision preserved",
        Meta::Hdr10Plus => "HDR10+ preserved",
    };
    assert!(log.contains(preserved), "{log}");
    assert_ne!(
        std::fs::read(&job.source).unwrap(),
        std::fs::read(&job.original).unwrap()
    );
    let (want, got) = (times(&job.original), times(&job.source));
    assert_eq!(got.len(), want.len(), "{log}");
    let furthest = want.iter().zip(&got).map(|(w, g)| (w - g).abs());
    let furthest = furthest.fold(0.0, f64::max);
    assert!((0.008..0.02).contains(&furthest), "{furthest} s: {log}");
    assert_eq!(stream_metadata(&job.source, meta).len(), FRAMES, "{log}");
}

#[test]
fn hdr10plus_rebuilt_at_an_even_rate_replaces_an_uneven_original() {
    if has_x265() {
        replaces_an_uneven_clip(Meta::Hdr10Plus, "mp4");
        replaces_an_uneven_clip(Meta::Hdr10Plus, "mkv");
    }
}

/// HDR10+ is per-frame side data: the probe has to read a picture to find it.
#[test]
fn probe_finds_hdr10plus_in_a_real_clip() {
    if !has_x265() {
        return;
    }
    setup();
    let dir = tempfile::tempdir().unwrap();
    for ext in ["mp4", "mkv"] {
        let clip = dir.path().join(format!("plus.{ext}"));
        source_clip(&clip, Meta::Hdr10Plus, "aac", &constant);
        assert!(probe_of(&clip).has_hdr10plus, "{ext}");
    }
    let clip = dir.path().join("dovi.mp4");
    source_clip(&clip, Meta::Dovi, "aac", &constant);
    assert!(!probe_of(&clip).has_hdr10plus, "PQ without HDR10+");
}

#[test]
fn hdr10plus_mp4_plays_in_order_with_its_own_metadata() {
    if has_x265() {
        replace(Meta::Hdr10Plus, "mp4", &constant).assert_converted_in_time(Meta::Hdr10Plus);
    }
}

#[test]
fn hdr10plus_mkv_plays_in_order_with_its_own_metadata() {
    if has_x265() {
        replace(Meta::Hdr10Plus, "mkv", &constant).assert_converted_in_time(Meta::Hdr10Plus);
    }
}

/// ffmpeg repeats pictures to give MP4 a constant rate, so they no longer
/// pair up with the metadata.
#[test]
fn hdr10plus_mp4_with_a_variable_frame_rate_is_converted_without_it() {
    if has_x265() {
        replace(Meta::Hdr10Plus, "mp4", &variable).assert_converted_without_it();
    }
}

/// Matroska keeps the variable rate, which the raw HEVC remux would lose.
#[test]
fn hdr10plus_mkv_with_a_variable_frame_rate_is_converted_without_it() {
    if has_x265() {
        replace(Meta::Hdr10Plus, "mkv", &variable).assert_converted_without_it();
    }
}

fn has_mp4box() -> bool {
    setup();
    let found = histv_lib::dovi_tools::capabilities().can_package_dovi_mp4;
    if !found {
        common::skipped("MP4Box with Dolby Vision support not found");
    }
    found
}

#[test]
fn dolby_vision_plays_in_order_with_its_own_metadata() {
    if has_x265() && has_mp4box() {
        replace(Meta::Dovi, "mp4", &constant).assert_converted_in_time(Meta::Dovi);
    }
}

#[test]
fn dolby_vision_with_a_variable_frame_rate_is_converted_without_it() {
    if has_x265() && has_mp4box() {
        replace(Meta::Dovi, "mp4", &variable).assert_converted_without_it();
    }
}

#[test]
fn dolby_vision_rebuilt_at_an_even_rate_replaces_an_uneven_original() {
    if has_x265() && has_mp4box() {
        replaces_an_uneven_clip(Meta::Dovi, "mp4");
    }
}

/// The Dolby Vision packaging carries AAC only.
#[test]
fn dolby_vision_that_would_lose_the_sound_is_left_out_instead() {
    if has_x265() && has_mp4box() {
        let job = replace_with_audio(Meta::Dovi, "mp4", "eac3", &constant);
        job.assert_converted_without_it();
    }
}
