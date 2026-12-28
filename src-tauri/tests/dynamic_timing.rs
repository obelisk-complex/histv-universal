//! A converted HDR10+ or Dolby Vision file plays every picture at its time,
//! with its own metadata, or the original is kept: run the real encode loop
//! with the system ffmpeg (and MP4Box for Dolby Vision) on generated clips.
//!
//! The HDR10+ injector serves hardware encoders, so a wrapper stands in for
//! `hevc_nvenc` with libx265. A clip named `NATIVE*` asks for `libx265`, and
//! the wrapper accepts `dhdr10-info` and drops it, so the native route runs
//! on a libx265 built without HDR10+; `NATIVESHORT` also loses pictures.
//!
//! Tests return early, saying why, where ffmpeg has no libx265 or MP4Box is
//! missing.

#![cfg(all(unix, feature = "dovi"))]

mod common;

use histv_lib::encoder::{
    detect_encoders, ffmpeg_caps, run_encode_loop, BatchSettings, EncoderInfo,
};
use histv_lib::events::{BatchControl, EventSink};
use histv_lib::hdr10plus_pipeline::{inject_hdr10plus, ExtractedHdr10Plus};
use histv_lib::probe::{probe_file, ProbeResult};
use histv_lib::queue::{AudioStreamInfo, QueueItem, QueueItemStatus};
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
        let bin = Path::new(env!("CARGO_TARGET_TMPDIR")).join("dynamic-timing/bin");
        std::fs::create_dir_all(&bin).unwrap();
        let real = std::env::var_os("PATH")
            .and_then(|p| {
                std::env::split_paths(&p)
                    .map(|d| d.join("ffmpeg"))
                    .find(|p| p.is_file())
            })
            .unwrap_or_else(|| PathBuf::from("/bin/false"));
        use std::os::unix::fs::PermissionsExt;
        let wrapper = bin.join("ffmpeg");
        std::fs::write(&wrapper, WRAPPER.replace("REAL", &real.to_string_lossy())).unwrap();
        std::fs::set_permissions(&wrapper, std::fs::Permissions::from_mode(0o755)).unwrap();
        histv_lib::ffmpeg::init(Some(&bin), None, &Sink::default());
        // Fills the ffmpeg capabilities the routes are chosen from.
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(detect_encoders(&Sink::default()));
        // MP4Box, unless a test has it refuse to mark a track.
        let mp4box = bin.join("MP4Box");
        std::fs::write(&mp4box, MP4BOX_WRAPPER).unwrap();
        std::fs::set_permissions(&mp4box, std::fs::Permissions::from_mode(0o755)).unwrap();
        histv_lib::dovi_tools::init(Some(&bin), &Sink::default());
    });
}

const MP4BOX_WRAPPER: &str = r#"#!/bin/bash
case "$*" in *-kind*NOBOX*) exit 1 ;; esac
PATH=${PATH#"$(dirname "$0"):"} exec MP4Box "$@"
"#;

const WRAPPER: &str = r#"#!/bin/bash
args=(); short=(); nvenc=; skip=
for a in "$@"; do
  if [ -n "$skip" ]; then skip=; continue; fi
  case "$a" in
    hevc_nvenc) a=libx265; nvenc=1 ;;
    -preset|-rc|-hwaccel|-hwaccel_output_format) [ -n "$nvenc" ] || [[ $a == -hwaccel* ]] && { skip=1; continue; } ;;
    *dhdr10-info=*)
      a=$(sed -E 's/dhdr10-info=[^:]*/log-level=error/' <<<"$a")
      case "$*" in *NATIVESHORT*) short=(-frames:v 40) ;; esac ;;
    -strict) case "$*" in *DROPDV*) skip=1; continue ;; esac ;;
  esac
  args+=("$a")
done
n=${#args[@]}
# An ffmpeg that writes no forced flag into MP4, as 4.4.
case "$*" in *NOFORCE*)
  case "${args[n-1]}" in *.mp4) short=(-disposition:s:0 -forced) ;; esac ;;
esac
if [ ${#short[@]} -gt 0 ]; then
  args=("${args[@]:0:n-1}" "${short[@]}" "${args[n-1]}")
fi
exec "REAL" "${args[@]}"
"#;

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

fn source_max_pq(nal: &[u8]) -> u16 {
    dolby_vision::rpu::dovi_rpu::DoviRpu::parse_unspec62_nalu(nal)
        .unwrap()
        .vdr_dm_data
        .unwrap()
        .source_max_pq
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
    source_clip_of(FRAMES, path, meta, audio, seconds);
}

/// `source_clip` with `frames` pictures.
fn source_clip_of(
    frames: usize,
    path: &Path,
    meta: Meta,
    audio: &str,
    seconds: &dyn Fn(usize) -> f64,
) {
    let raw = path.with_extension("raw.h265");
    // A 25 fps clip is drawn at 25 too: what MP4Box does with the encode of
    // it depends on the pictures.
    let rate = if seconds(1) == 0.04 {
        "25"
    } else {
        "30000/1001"
    };
    let input = format!(
        "testsrc2=s=320x240:r={rate}:d={},trim=end_frame={frames}",
        frames / 25 + 1
    );
    let mut params = "log-level=error:bframes=3:b-adapt=0:keyint=24:min-keyint=24:scenecut=0:open-gop=0:repeat-headers=1:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc".to_string();
    if path.file_stem().is_some_and(|s| s == "MDCV") {
        params.push_str(
            ":master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)L(10000000,1)",
        );
    }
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
        &params,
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
    assert_eq!(positions.len(), frames);
    let mut shown: Vec<usize> = (0..frames).collect();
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
        // One slice a picture. The HDR10+ SEI goes before it; an RPU ends
        // the access unit, where ffmpeg's decoder looks for it.
        let first = is_vcl && body[2] & 0x80 != 0;
        let nal = first.then(|| metadata_nal(meta, shown[picture]));
        let (before, after) = match meta {
            Meta::Hdr10Plus => (nal, None),
            Meta::Dovi => (None, nal),
        };
        for unit in [before.as_deref(), Some(body), after.as_deref()]
            .into_iter()
            .flatten()
        {
            with_meta.extend([0, 0, 0, 1]);
            with_meta.extend_from_slice(unit);
        }
        picture += usize::from(first);
    }
    assert_eq!(picture, frames);
    std::fs::write(&raw, with_meta).unwrap();

    // Give each packet its time; raw HEVC carries none. ffmpeg 4.4 splits a
    // bitstream filter list at every comma, so the expressions use none.
    let pts: Vec<String> = shown
        .iter()
        .enumerate()
        .map(|(d, &n)| format!("not(N-{d})*{}", seconds(n)))
        .collect();
    let dts: Vec<String> = (0..frames)
        .map(|d| format!("not(N-{d})*{}", seconds(d)))
        .collect();
    // Decode times run a fixed second ahead of presentation.
    let setts = format!("setts=pts=({})/TB:dts=({}-1)/TB", sum(&pts), sum(&dts));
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

/// The terms added in pairs: ffmpeg's expression parser refuses a few
/// hundred added one after another.
fn sum(terms: &[String]) -> String {
    match terms {
        [term] => term.clone(),
        _ => {
            let (a, b) = terms.split_at(terms.len() / 2);
            format!("({}+{})", sum(a), sum(b))
        }
    }
}

/// Attach a stand-in font to a Matroska clip.
fn attach_font(clip: &Path) {
    let font = clip.with_file_name("font.ttf");
    let fonted = clip.with_file_name("fonted.mkv");
    std::fs::write(&font, [7u8; 2000]).unwrap();
    ffmpeg(&[
        "-i",
        text(clip),
        "-map",
        "0",
        "-c",
        "copy",
        "-attach",
        text(&font),
        "-metadata:s:t",
        "mimetype=application/x-truetype-font",
        text(&fonted),
    ]);
    std::fs::rename(&fonted, clip).unwrap();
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
    replace_clip("clip", meta, ext, "aac", seconds)
}

fn replace_clip(
    name: &str,
    meta: Meta,
    ext: &str,
    audio: &str,
    seconds: &dyn Fn(usize) -> f64,
) -> Job {
    run_clip(name, meta, ext, audio, seconds, Clip::default())
}

/// How a job differs from the usual one.
struct Clip {
    frames: usize,
    /// The bitrate above which the video is re-encoded, in Mbps.
    threshold: f64,
    /// The source is given what `dress` adds (Matroska only).
    dressed: bool,
    /// The source carries a Dolby Vision configuration record of this
    /// profile (MP4Box `dvp`), written into the clip's own container.
    dvp: Option<&'static str>,
    /// Instead of the encoder the name and `Meta` pick.
    encoder: Option<&'static str>,
    output_container: &'static str,
}

impl Default for Clip {
    fn default() -> Self {
        Clip {
            frames: FRAMES,
            threshold: 0.2,
            dressed: false,
            dvp: None,
            encoder: None,
            output_container: "auto",
        }
    }
}

fn run_clip(
    name: &str,
    meta: Meta,
    ext: &str,
    audio: &str,
    seconds: &dyn Fn(usize) -> f64,
    clip: Clip,
) -> Job {
    setup();
    let encoder = if let Some(forced) = clip.encoder {
        forced
    } else if name.starts_with("NATIVE") {
        "libx265"
    } else if matches!(meta, Meta::Hdr10Plus) {
        "hevc_nvenc"
    } else {
        "libx265"
    };
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join(format!("{name}.{ext}"));
    source_clip_of(clip.frames, &source, meta, audio, seconds);
    if let Some(dvp) = clip.dvp {
        add_dovi_record(&source, dvp);
    }
    if clip.dressed {
        dress(&source);
    }
    if name.starts_with("FONT") {
        attach_font(&source);
    }
    let original = dir.path().join(format!("original.{ext}"));
    std::fs::copy(&source, &original).unwrap();
    let item = QueueItem {
        full_path: source.to_string_lossy().into_owned(),
        file_name: format!("{name}.{ext}"),
        base_name: name.into(),
        status: QueueItemStatus::Pending,
        source_bytes: std::fs::metadata(&source).unwrap().len(),
        probe: ProbeResult {
            video_codec: "hevc".into(),
            pix_fmt: "yuv420p".into(),
            video_width: 320,
            video_height: 240,
            video_bitrate_bps: 40_000_000.0,
            video_bitrate_mbps: 40.0,
            is_hdr: true,
            color_transfer: "smpte2084".into(),
            audio_streams: (0..if clip.dressed { 2 } else { 1 })
                .map(|index| AudioStreamInfo {
                    index,
                    codec: audio.into(),
                    bitrate_kbps: 128,
                    channels: 1,
                    channel_layout: String::new(),
                })
                .collect(),
            duration_secs: seconds(clip.frames).max(2.0),
            dovi_profile: matches!(meta, Meta::Dovi).then_some(match clip.dvp {
                Some("5") => 5,
                _ => 8,
            }),
            dovi_bl_compat_id: matches!(meta, Meta::Dovi).then_some(match clip.dvp {
                Some("5") => 0,
                _ => 1,
            }),
            has_hdr10plus: matches!(meta, Meta::Hdr10Plus),
            hdr10plus_profile: "A".into(),
            video_rotation: 0,
            orientation: Default::default(),
            video_fps: 29.97,
            subtitle_stream_count: u32::from(clip.dressed),
            subtitle_codecs: clip.dressed.then(|| "subrip".into()).into_iter().collect(),
            x265_refuses_dovi: matches!(meta, Meta::Dovi) && name != "MDCV",
        },
    };
    let settings = BatchSettings {
        compatibility_mode: false,
        preserve_av1: false,
        precision_mode: false,
        output_folder: "output".into(),
        output_mode: "replace".into(),
        threshold: clip.threshold,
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
        data_loss: "ask".into(),
        listed_losses: None,
        local_tmp: None,
        video_encoder: encoder.into(),
        codec_family: "hevc".into(),
        audio_encoder: "auto".to_string(),
        audio_cap: 640,
        output_container: clip.output_container.to_string(),
    };
    let sink = Sink::default();
    let mut queue = vec![item];
    let encoders: Vec<EncoderInfo> = ["libx265", "hevc_nvenc"]
        .iter()
        .map(|&name| EncoderInfo {
            name: name.into(),
            codec_family: "hevc".into(),
            is_hardware: name != "libx265",
        })
        .collect();
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(run_encode_loop(
            &sink,
            &Yes,
            &mut queue,
            &settings,
            &encoders,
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
        // ffmpeg writes its own RPU bytes when it codes DV, so there the
        // picture is told by the number the source's RPU carries.
        let recoded = self.log().contains("native RPU coding");
        for (decode, nal) in carried.iter().enumerate() {
            let shown = sorted.binary_search(&pts[decode]).unwrap();
            let same = if recoded {
                source_max_pq(nal) == source_max_pq(&metadata_nal(meta, shown))
            } else {
                *nal == metadata_nal(meta, shown)
            };
            assert!(same, "picture {shown} carries another picture's metadata");
        }
    }

    fn assert_original_kept(&self) {
        self.assert_original_kept_without_pictures_check();
        assert_eq!(pictures(&self.source), pictures(&self.original));
    }

    fn assert_original_kept_without_pictures_check(&self) {
        assert_eq!(
            self.item.status,
            QueueItemStatus::NotConverted,
            "{}",
            self.log()
        );
        // Matroska statistics tags are corrected in place before encoding,
        // so compare the content rather than the bytes.
        assert_eq!(times(&self.source), times(&self.original));
        assert!(
            self.log().contains("Not converted, original kept"),
            "{}",
            self.log()
        );
    }
}

fn constant(n: usize) -> f64 {
    n as f64 * 1001.0 / 30000.0
}

/// Half the clip at 30000/1001 fps, half at a third of that.
fn variable(n: usize) -> f64 {
    constant(n + 2 * n.saturating_sub(FRAMES / 2))
}

/// HDR10+ is per-frame side data: the probe has to read a picture to find it.
#[test]
fn probe_finds_hdr10plus_in_a_real_clip() {
    if !has_x265() {
        return;
    }
    setup();
    let dir = tempfile::tempdir().unwrap();
    let probe = |clip: &Path| {
        tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(histv_lib::probe::probe_file(text(clip), &Sink::default()))
            .unwrap()
    };
    for ext in ["mp4", "mkv"] {
        let clip = dir.path().join(format!("plus.{ext}"));
        source_clip(&clip, Meta::Hdr10Plus, "aac", &constant);
        assert!(probe(&clip).has_hdr10plus, "{ext}");
    }
    let clip = dir.path().join("dovi.mp4");
    source_clip(&clip, Meta::Dovi, "aac", &constant);
    assert!(!probe(&clip).has_hdr10plus, "PQ without HDR10+");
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

/// Fonts for styled subtitles travel as Matroska attachments.
#[test]
fn hdr10plus_mkv_keeps_its_attached_font() {
    if has_x265() {
        let job = replace_clip("FONT", Meta::Hdr10Plus, "mkv", "aac", &constant);
        job.assert_converted_in_time(Meta::Hdr10Plus);
        assert!(codecs(&job.source).contains(&"ttf".to_string()));
    }
}

/// A rebuilt file that lacks an attachment must not replace the original.
#[test]
fn remux_check_refuses_a_lost_attachment() {
    if !has_x265() {
        return;
    }
    setup();
    let dir = tempfile::tempdir().unwrap();
    let encoded = dir.path().join("encoded.mkv");
    let rebuilt = dir.path().join("rebuilt.mkv");
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        "testsrc2=s=320x240:r=25:d=1",
        "-c:v",
        "libx265",
        text(&encoded),
    ]);
    std::fs::copy(&encoded, &rebuilt).unwrap();
    attach_font(&encoded);
    let result = tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(histv_lib::hevc_utils::check_remux(&encoded, &rebuilt));
    assert_eq!(result, Err("Tracks lost in the remux".to_string()));
}

/// The raw HEVC remux would give a variable rate clip a constant one.
#[test]
fn hdr10plus_mp4_with_a_variable_frame_rate_keeps_the_original() {
    if has_x265() {
        replace(Meta::Hdr10Plus, "mp4", &variable).assert_original_kept();
    }
}

#[test]
fn hdr10plus_mkv_with_a_variable_frame_rate_keeps_the_original() {
    if has_x265() {
        replace(Meta::Hdr10Plus, "mkv", &variable).assert_original_kept();
    }
}

/// libx265 pairs metadata entry `n` with picture `n`, so a different picture
/// count means it cannot be trusted.
#[test]
fn hdr10plus_coded_by_x265_with_fewer_pictures_keeps_the_original() {
    if has_x265() {
        let job = replace_clip("NATIVESHORT", Meta::Hdr10Plus, "mp4", "aac", &constant);
        job.assert_original_kept_without_pictures_check();
        assert!(job.log().contains("Frame count differs"), "{}", job.log());
    }
}

#[test]
fn hdr10plus_coded_by_x265_with_every_picture_is_replaced() {
    if has_x265() {
        let job = replace_clip("NATIVE", Meta::Hdr10Plus, "mp4", "aac", &constant);
        assert_eq!(job.item.status, QueueItemStatus::Done, "{}", job.log());
        assert!(job.log().contains("coded by libx265"), "{}", job.log());
    }
}

/// The injector itself refuses metadata that does not match the pictures.
#[test]
fn injection_refuses_a_different_picture_count() {
    if !has_x265() {
        return;
    }
    setup();
    let dir = tempfile::tempdir().unwrap();
    let encoded = dir.path().join("encoded.mp4");
    let size = "testsrc2=s=320x240:r=25:d=1";
    ffmpeg(&[
        "-f",
        "lavfi",
        "-i",
        size,
        "-c:v",
        "libx265",
        "-bf",
        "0",
        text(&encoded),
    ]);
    for count in [24, 26] {
        let metadata = ExtractedHdr10Plus {
            sei_nalus: vec![metadata_nal(Meta::Hdr10Plus, 0); count],
            metadata: Vec::new(),
            encode_failures: 0,
            order_unverified: false,
        };
        let result = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(inject_hdr10plus(
                &encoded,
                &dir.path().join("out.mp4"),
                &metadata,
                &Sink::default(),
            ));
        let error = result.err().expect("injected a mismatched count");
        assert!(error.contains("Frame count differs"), "{error}");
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
        let job = replace(Meta::Dovi, "mp4", &constant);
        job.assert_converted_in_time(Meta::Dovi);
        // x265 refuses 8.1 without mastering display metadata.
        if ffmpeg_caps().dovi_x265 {
            assert!(
                job.log().contains("using the RPU pipeline"),
                "{}",
                job.log()
            );
        }
    }
}

#[test]
fn dolby_vision_with_mastering_display_is_coded_by_x265_where_it_can() {
    if has_x265() && has_mp4box() {
        let job = replace_clip("MDCV", Meta::Dovi, "mp4", "aac", &constant);
        job.assert_converted_in_time(Meta::Dovi);
        assert_eq!(
            job.log().contains("native RPU coding"),
            ffmpeg_caps().dovi_x265,
            "{}",
            job.log()
        );
    }
}

#[test]
fn probe_finds_dolby_vision_that_x265_would_refuse() {
    if !(has_x265() && has_mp4box()) {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    for (name, refused) in [("bare", true), ("MDCV", false)] {
        let clip = dir.path().join(format!("{name}.mp4"));
        source_clip(&clip, Meta::Dovi, "aac", &constant);
        let raw = dir.path().join(format!("{name}.h265"));
        ffmpeg(&["-i", text(&clip), "-c:v", "copy", "-an", text(&raw)]);
        let dovi = dir.path().join(format!("{name}-dv.mp4"));
        output_of(
            "MP4Box",
            &[
                "-add",
                &format!("{}:dvp=8.1:colr=nclc,9,16,9", text(&raw)),
                "-new",
                text(&dovi),
            ],
        );
        let probe = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(probe_file(text(&dovi), &Sink::default()))
            .unwrap();
        assert_eq!(probe.dovi_profile, Some(8), "{name}");
        assert_eq!(probe.x265_refuses_dovi, refused, "{name}");

        // With HDR10+ too: the pre-flight knows the route the refusal takes,
        // which cannot carry both.
        let both = ProbeResult {
            has_hdr10plus: true,
            hdr10plus_profile: "A".into(),
            ..probe
        };
        let loses = histv_lib::encoder::hdr10plus_preflight_issue(&both, "libx265");
        if ffmpeg_caps().dovi_x265 {
            assert_eq!(loses.is_some(), refused, "{name}: {loses:?}");
        }
    }
}

#[test]
fn dolby_vision_with_a_variable_frame_rate_keeps_the_original() {
    if has_x265() && has_mp4box() {
        replace(Meta::Dovi, "mp4", &variable).assert_original_kept();
    }
}

/// MP4Box takes every track from the encode, so the check passes.
#[test]
fn dolby_vision_with_eac3_sound_keeps_the_track() {
    if has_x265() && has_mp4box() {
        replace_clip("clip", Meta::Dovi, "mp4", "eac3", &constant)
            .assert_converted_in_time(Meta::Dovi);
    }
}

/// Give a Matroska clip what a film carries beside its picture: chapters, two
/// named audio tracks and a named subtitle track.
fn dress(clip: &Path) {
    let chapters = clip.with_file_name("chapters.txt");
    let subtitles = clip.with_file_name("subtitles.srt");
    let dressed = clip.with_file_name("dressed.mkv");
    std::fs::write(
        &chapters,
        ";FFMETADATA1\n\
         [CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=600\ntitle=One\n\
         [CHAPTER]\nTIMEBASE=1/1000\nSTART=600\nEND=1500\ntitle=Two\n",
    )
    .unwrap();
    std::fs::write(&subtitles, "1\n00:00:00,200 --> 00:00:01,000\nhello\n").unwrap();
    #[rustfmt::skip]
    ffmpeg(&[
        "-i", text(clip), "-i", text(&chapters), "-i", text(&subtitles),
        "-map", "0:v", "-map", "0:a", "-map", "0:a", "-map", "2",
        "-map_chapters", "1", "-c", "copy", "-metadata", "title=My Film: = é",
        "-metadata:s:a:0", "title=Main", "-metadata:s:a:0", "language=eng",
        "-metadata:s:a:1", "title=Commentary", "-metadata:s:a:1", "language=fre",
        "-metadata:s:s:0", "title=Signs", "-metadata:s:s:0", "language=ger",
        "-disposition:a:0", "0", "-disposition:a:1", "default",
        "-disposition:s:0", "forced",
        text(&dressed),
    ]);
    std::fs::rename(&dressed, clip).unwrap();
}

/// Each chapter's start and title.
fn chapters(video: &Path) -> Vec<String> {
    let out = output_of(
        "ffprobe",
        &[
            "-v",
            "error",
            "-show_entries",
            "chapter=start_time:chapter_tags=title",
            "-of",
            "csv=p=0",
            text(video),
        ],
    );
    String::from_utf8_lossy(&out)
        .lines()
        .map(str::to_string)
        .collect()
}

/// The kind, language and flags of each audio and subtitle track.
fn tracks(video: &Path) -> Vec<String> {
    let out = output_of(
        "ffprobe",
        &[
            "-v",
            "error",
            "-show_entries",
            "stream=codec_type:stream_tags=language:stream_disposition=default,forced",
            "-of",
            "compact=p=0",
            text(video),
        ],
    );
    let kind = marked_forced(video);
    String::from_utf8_lossy(&out)
        .lines()
        .filter(|l| l.contains("codec_type=audio") || l.contains("codec_type=subtitle"))
        // ffprobe 4.4 does not read the forced flag of an MP4, so the file's
        // own mark is read for it. These clips have one subtitle track.
        .map(|l| match kind && l.contains("codec_type=subtitle") {
            true => l.replace("forced=0", "forced=1"),
            false => l.to_string(),
        })
        .collect()
}

/// Whether the file carries the MP4 `kind` box that marks a track forced.
fn marked_forced(video: &Path) -> bool {
    let bytes = std::fs::read(video).unwrap();
    let mark = b"urn:mpeg:dash:role:2011\0forced-subtitle";
    bytes.windows(mark.len()).any(|w| w == mark)
}

/// A dressed clip under an ffmpeg that drops the forced flag.
fn unforced(name: &str, meta: Meta, clip: Clip) -> Job {
    let clip = Clip {
        dressed: true,
        ..clip
    };
    run_clip(name, meta, "mkv", "aac", &constant, clip)
}

/// One that is only copied, into MP4. Not Dolby Vision, whose record ffmpeg
/// 4.4 cannot copy from Matroska to MP4.
fn unforced_copy(name: &str) -> Job {
    let clip = Clip {
        threshold: 50.0,
        output_container: "mp4",
        ..Clip::default()
    };
    unforced(name, Meta::Hdr10Plus, clip)
}

#[test]
fn the_forced_flag_survives_the_mp4box_route() {
    if !(has_x265() && has_mp4box()) {
        return;
    }
    let clip = Clip {
        dvp: Some("8.1"),
        ..Clip::default()
    };
    let job = unforced("NOFORCE", Meta::Dovi, clip);
    assert_eq!(job.item.status, QueueItemStatus::Done, "{}", job.log());
    let output = if job.source.exists() {
        job.source.clone()
    } else {
        job.source.with_extension("mp4")
    };
    assert_eq!(tracks(&output), tracks(&job.original), "{}", job.log());
}

#[test]
fn the_forced_flag_survives_a_copy_into_mp4() {
    if !(has_x265() && has_mp4box()) {
        return;
    }
    let job = unforced_copy("NOFORCE-copy");
    assert_eq!(job.item.status, QueueItemStatus::Done, "{}", job.log());
    let output = job.source.with_extension("mp4");
    assert!(marked_forced(&output), "{}", job.log());
    assert_eq!(tracks(&output), tracks(&job.original), "{}", job.log());
}

#[test]
fn replace_keeps_the_source_when_the_forced_flag_cannot_be_written() {
    if !(has_x265() && has_mp4box()) {
        return;
    }
    let job = unforced_copy("NOFORCE-NOBOX");
    assert_eq!(
        job.item.status,
        QueueItemStatus::OriginalKept,
        "{}",
        job.log()
    );
    assert_eq!(
        std::fs::read(&job.source).unwrap(),
        std::fs::read(&job.original).unwrap(),
        "{}",
        job.log()
    );
    assert!(job.log().contains("forced subtitle"), "{}", job.log());
}

/// The title of the file as a whole.
fn title(video: &Path) -> String {
    let out = output_of(
        "ffprobe",
        &[
            "-v",
            "error",
            "-show_entries",
            "format_tags=title",
            "-of",
            "default=nw=1:nk=1",
            text(video),
        ],
    );
    String::from_utf8_lossy(&out).trim().to_string()
}

/// The track names `dress` gave that the file holds: a tag in Matroska, a
/// `name` box in MP4, which not every ffprobe lists.
fn names(video: &Path) -> Vec<&'static str> {
    let bytes = std::fs::read(video).unwrap();
    ["Main", "Commentary", "Signs"]
        .into_iter()
        .filter(|n| bytes.windows(n.len()).any(|w| w == n.as_bytes()))
        .collect()
}

/// A stream copy converts nothing, so there is nothing x265 could refuse:
/// the file stays the Matroska it was.
#[test]
fn copied_dolby_vision_that_x265_would_refuse_keeps_its_container() {
    if !(has_x265() && has_mp4box()) {
        return;
    }
    // Without native DV in x265 every DV file takes the MP4 route.
    if !ffmpeg_caps().dovi_x265 {
        common::skipped("libx265 without Dolby Vision coding");
        return;
    }
    let clip = Clip {
        threshold: 50.0,
        dressed: true,
        dvp: Some("8.1"),
        ..Clip::default()
    };
    let job = run_clip("clip", Meta::Dovi, "mkv", "aac", &constant, clip);
    assert_eq!(job.item.status, QueueItemStatus::Done, "{}", job.log());
    assert!(job.source.exists(), "{}", job.log());
    assert!(!job.source.with_extension("mp4").exists(), "{}", job.log());
    assert!(!job.log().contains("requires MP4"), "{}", job.log());
    assert_eq!(codecs(&job.source), codecs(&job.original), "{}", job.log());
    assert_eq!(tracks(&job.source), tracks(&job.original), "{}", job.log());
    assert_eq!(names(&job.source), names(&job.original), "{}", job.log());
    assert_eq!(chapters(&job.source), chapters(&job.original));
}

/// MP4Box 2.2.1 gives two pictures one time when a raw stream uses
/// b-pyramid, which shows only on more than a few dozen pictures.
#[test]
fn dolby_vision_of_a_few_hundred_frames_is_converted() {
    if !(has_x265() && has_mp4box()) {
        return;
    }
    let clip = Clip {
        frames: 300,
        ..Clip::default()
    };
    // At 25 fps; at 30000/1001 the times round apart.
    let job = run_clip("clip", Meta::Dovi, "mp4", "aac", &|n| n as f64 / 25.0, clip);
    assert_eq!(job.item.status, QueueItemStatus::Done, "{}", job.log());
    let (want, got) = (times(&job.original), times(&job.source));
    assert_eq!(got.len(), want.len(), "{}", job.log());
    for (n, (w, g)) in want.iter().zip(&got).enumerate() {
        assert!((w - g).abs() < 0.005, "picture {n} at {g}, not {w}");
    }
}

#[test]
fn dolby_vision_keeps_chapters_track_names_and_flags() {
    if !(has_x265() && has_mp4box()) {
        return;
    }
    let clip = Clip {
        dressed: true,
        ..Clip::default()
    };
    let job = run_clip("clip", Meta::Dovi, "mkv", "aac", &constant, clip);
    assert_eq!(job.item.status, QueueItemStatus::Done, "{}", job.log());
    // The MP4 route forces MP4; native DV coding keeps Matroska.
    let output = if job.source.exists() {
        job.source.clone()
    } else {
        job.source.with_extension("mp4")
    };
    assert_eq!(chapters(&output), chapters(&job.original), "{}", job.log());
    assert_eq!(tracks(&output), tracks(&job.original), "{}", job.log());
    assert_eq!(names(&output), names(&job.original), "{}", job.log());
    assert_eq!(title(&output), title(&job.original), "{}", job.log());
}

/// Give `clip` a Dolby Vision configuration record, keeping its container.
fn add_dovi_record(clip: &Path, dvp: &str) {
    let raw = clip.with_file_name("record.h265");
    ffmpeg(&["-i", text(clip), "-c:v", "copy", "-an", text(&raw)]);
    let boxed = clip.with_file_name("record.mp4");
    output_of(
        "MP4Box",
        &[
            "-add",
            &format!("{}:dvp={dvp}:fps=25", text(&raw)),
            "-new",
            text(&boxed),
        ],
    );
    let joined = clip.with_file_name(format!(
        "joined.{}",
        clip.extension().unwrap().to_string_lossy()
    ));
    ffmpeg(&[
        "-i",
        text(&boxed),
        "-i",
        text(clip),
        "-map",
        "0:v:0",
        "-map",
        "1:a",
        "-c",
        "copy",
        "-strict",
        "unofficial",
        text(&joined),
    ]);
    std::fs::rename(&joined, clip).unwrap();
    std::fs::remove_file(&raw).unwrap();
    std::fs::remove_file(&boxed).unwrap();
}

/// The profile and compatibility id of the file's Dolby Vision record.
fn dovi_record(video: &Path) -> (Option<u8>, Option<u8>) {
    tokio::runtime::Runtime::new()
        .unwrap()
        .block_on(histv_lib::probe::dovi_record_of(video))
}

/// A Dolby Vision file at its target bitrate, under an encoder that would
/// take the MP4 route if it had to be re-encoded.
fn copied_dovi(name: &str, ext: &str, dvp: &'static str, container: &'static str) -> Job {
    let clip = Clip {
        threshold: 50.0,
        dvp: Some(dvp),
        encoder: Some("hevc_nvenc"),
        output_container: container,
        ..Clip::default()
    };
    run_clip(name, Meta::Dovi, ext, "aac", &constant, clip)
}

/// The job wrote `output` as a copy that keeps the record and every RPU, or,
/// where this ffmpeg cannot write the record there, left the source alone.
fn assert_copied_or_untouched(job: &Job, output: &Path) {
    let want = dovi_record(&job.original);
    assert!(want.0.is_some(), "source has no record");
    if job.item.status == QueueItemStatus::NotConverted {
        // ffmpeg 4.4 reads and writes no record in Matroska.
        assert!(ffmpeg_caps().no_fps_mode, "{}", job.log());
        assert_untouched(job);
        return;
    }
    assert_eq!(job.item.status, QueueItemStatus::Done, "{}", job.log());
    assert_eq!(dovi_record(output), want, "{}", job.log());
    assert_eq!(
        stream_metadata(output, Meta::Dovi),
        stream_metadata(&job.original, Meta::Dovi)
    );
    assert!(!job.log().contains("requires MP4"), "{}", job.log());
    assert!(!job.log().contains("output is HDR10"), "{}", job.log());
}

fn assert_untouched(job: &Job) {
    assert_eq!(
        std::fs::read(&job.source).unwrap(),
        std::fs::read(&job.original).unwrap(),
        "{}",
        job.log()
    );
    let left: Vec<_> = std::fs::read_dir(job.source.parent().unwrap())
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .filter(|n| {
            n.to_string_lossy().starts_with("clip") || n.to_string_lossy().starts_with("DROPDV")
        })
        .collect();
    assert_eq!(left.len(), 1, "{left:?}");
}

#[test]
fn copied_dolby_vision_under_a_hardware_encoder_stays_matroska() {
    if !(has_x265() && has_mp4box()) {
        return;
    }
    // ffmpeg 4.4 cannot write the record into the Matroska fixture.
    if ffmpeg_caps().no_fps_mode {
        common::skipped("ffmpeg that writes no Matroska Dolby Vision record");
        return;
    }
    let job = copied_dovi("clip", "mkv", "8.1", "auto");
    assert!(!job.source.with_extension("mp4").exists(), "{}", job.log());
    assert_copied_or_untouched(&job, &job.source);
}

#[test]
fn copied_dolby_vision_takes_the_matroska_container_asked_for() {
    if !(has_x265() && has_mp4box()) {
        return;
    }
    for dvp in ["8.1", "5"] {
        let job = copied_dovi("clip", "mp4", dvp, "mkv");
        assert!(!job.log().contains("ffmpeg exited"), "{}", job.log());
        assert_copied_or_untouched(&job, &job.source.with_extension("mkv"));
    }
}

#[test]
fn copy_that_loses_the_dolby_vision_record_leaves_the_file_untouched() {
    if !(has_x265() && has_mp4box()) {
        return;
    }
    let job = copied_dovi("DROPDV", "mp4", "8.1", "auto");
    assert_eq!(
        job.item.status,
        QueueItemStatus::NotConverted,
        "{}",
        job.log()
    );
    assert!(job.log().contains("Dolby Vision record"), "{}", job.log());
    assert_untouched(&job);
}

/// ffprobe 4.4 reads no Dolby Vision record from Matroska.
#[test]
fn probe_finds_the_dolby_vision_record_of_a_matroska_file() {
    if !(has_x265() && has_mp4box()) {
        return;
    }
    setup();
    let dir = tempfile::tempdir().unwrap();
    for (dvp, profile, compat) in [("5", 5, 0), ("8.1", 8, 1), ("8.4", 8, 4)] {
        // MP4Box writes the record into MP4; the Matroska copy of it is made
        // by an ffmpeg that can, or is the fixture below.
        let clip = dir.path().join(format!("p{profile}{compat}.mp4"));
        source_clip(&clip, Meta::Dovi, "aac", &constant);
        add_dovi_record(&clip, dvp);
        let matroska = clip.with_extension("mkv");
        ffmpeg(&[
            "-i",
            text(&clip),
            "-map",
            "0",
            "-c",
            "copy",
            "-tag:v",
            "hvc1",
            "-strict",
            "unofficial",
            text(&matroska),
        ]);
        if ffmpeg_caps().no_fps_mode {
            common::skipped("ffmpeg that writes no Matroska Dolby Vision record");
            return;
        }
        assert_eq!(
            histv_lib::mkv_tags::dovi_record(&matroska),
            Some((profile, compat))
        );
        let probe = tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(probe_file(text(&matroska), &Sink::default()))
            .unwrap();
        assert_eq!(probe.dovi_profile, Some(profile));
        assert_eq!(probe.dovi_bl_compat_id, Some(compat));
        assert_eq!(histv_lib::mkv_tags::dovi_record(&clip), None);
    }
}
