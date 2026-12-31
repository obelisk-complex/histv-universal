use crate::copy_faults::{CopyChoice, CopyFault};
#[cfg(feature = "dovi")]
use crate::dovi_pipeline;
use crate::events::{BatchControl, EventSink};
use crate::ffmpeg as ffbin;
#[cfg(feature = "dovi")]
use crate::hdr10plus_pipeline;
use crate::output_install::{is_same_file, may_be_same_file};
use crate::queue::{QueueItem, QueueItemStatus};
use crate::staging::{StagingContext, WaveItem};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::sync::Arc;
use tokio::process::Command;

// ── Rate-control parameters (options struct) ───────────────────

/// Rate control parameters for the encoding decision.
pub struct RateControlParams<'a> {
    pub mode: &'a str,
    pub qp_i: u32,
    pub qp_p: u32,
    pub crf_val: u32,
}

// ── Encoder info & abstraction layer ────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EncoderInfo {
    pub name: String,
    pub codec_family: String, // "hevc", "h264", or "av1"
    pub is_hardware: bool,
    /// Writes a padded picture unless its sides are multiples of 64 and 16.
    #[serde(default)]
    pub pads_sizes: bool,
}

/// Encoder priority tables per platform (§8.2).
#[cfg(target_os = "windows")]
const HEVC_PRIORITY: &[&str] = &["hevc_amf", "hevc_nvenc", "hevc_qsv", "libx265"];
#[cfg(target_os = "windows")]
const H264_PRIORITY: &[&str] = &["h264_amf", "h264_nvenc", "h264_qsv", "libx264"];
#[cfg(target_os = "windows")]
const AV1_PRIORITY: &[&str] = &["av1_amf", "av1_nvenc", "av1_qsv", "libsvtav1"];

#[cfg(target_os = "macos")]
const HEVC_PRIORITY: &[&str] = &["hevc_videotoolbox", "libx265"];
#[cfg(target_os = "macos")]
const H264_PRIORITY: &[&str] = &["h264_videotoolbox", "libx264"];
#[cfg(target_os = "macos")]
const AV1_PRIORITY: &[&str] = &["av1_videotoolbox", "libsvtav1"];

#[cfg(target_os = "linux")]
const HEVC_PRIORITY: &[&str] = &["hevc_vaapi", "hevc_nvenc", "hevc_qsv", "libx265"];
#[cfg(target_os = "linux")]
const H264_PRIORITY: &[&str] = &["h264_vaapi", "h264_nvenc", "h264_qsv", "libx264"];
#[cfg(target_os = "linux")]
const AV1_PRIORITY: &[&str] = &["av1_vaapi", "av1_nvenc", "av1_qsv", "libsvtav1"];

// Fallback for other platforms (compilation only)
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
const HEVC_PRIORITY: &[&str] = &["libx265"];
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
const H264_PRIORITY: &[&str] = &["libx264"];
#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
const AV1_PRIORITY: &[&str] = &["libsvtav1"];

const AUDIO_ENCODERS: &[&str] = &["ac3", "eac3", "aac"];

/// Fixed tonemap filter chain for HDR→SDR conversion (#1).
/// Defined as a static str to avoid per-file heap allocation.
const TONEMAP_HABLE: &str =
    "zscale=t=linear,tonemap=hable:desat=0,zscale=t=bt709:p=bt709:m=bt709:r=tv,format=yuv420p";
/// The same conversion for a source whose output stays above 8 bits.
const TONEMAP_HABLE_10BIT: &str =
    "zscale=t=linear,tonemap=hable:desat=0,zscale=t=bt709:p=bt709:m=bt709:r=tv,format=yuv420p10le";

/// Files within this fraction above the threshold that are already in the
/// target codec are stream-copied rather than re-encoded. Avoids wasting
/// time on marginal bitrate gains (e.g. 4.5 Mbps vs 4.0 Mbps target).
const COPY_HYSTERESIS: f64 = 1.15;

/// Minimum file duration (seconds) required for CRF viability probing.
/// Files shorter than this skip the probe — not worth the overhead.
const MIN_PROBE_DURATION_SECS: f64 = 120.0;

/// Fractional seek points for CRF viability probe samples (25%, 50%, 75%).
const PROBE_SEEK_POINTS: [f64; 3] = [0.25, 0.50, 0.75];

/// Duration of each CRF probe sample in seconds.
const PROBE_SAMPLE_DURATION_SECS: f64 = 10.0;

/// How an `hevc_vaapi` encode is made to decode at the picture size.
#[derive(Debug, Clone, PartialEq, Eq)]
struct HevcVaapiSizeFix {
    /// Filter to run on software frames before the hardware upload.
    pad: Option<String>,
    /// `-bsf:v` value.
    bsf: String,
}

/// Mesa radeonsi codes the picture at its own alignment (width to 64, height
/// to 16) and writes that size into the in-band SPS while keeping ffmpeg's
/// crop offsets, so decoders show the padding: 1920x1080 decodes as
/// 1920x1088. ffmpeg's out-of-band SPS has the right size, so a fixed crop is
/// right for one SPS and wrong for the other.
///
/// - `bsf_has_size` (`hevc_metadata` has `width`/`height`; ffmpeg 6.1 and
///   older do not): the filter computes each SPS's crop from its own coded
///   size.
/// - Otherwise pad the software frames to 64x64 multiples before the upload,
///   so both SPSs carry the same coded size, then crop the padding.
///
/// `width` and `height` are the picture size; odd sizes cannot be expressed in
/// 4:2:0 crop units.
fn hevc_vaapi_size_fix(width: u32, height: u32, bsf_has_size: bool) -> Option<HevcVaapiSizeFix> {
    if width == 0 || height == 0 || !width.is_multiple_of(2) || !height.is_multiple_of(2) {
        return None;
    }
    if bsf_has_size {
        return Some(HevcVaapiSizeFix {
            pad: None,
            bsf: format!("hevc_metadata=width={width}:height={height}"),
        });
    }
    let (pw, ph) = (width.next_multiple_of(64), height.next_multiple_of(64));
    if (pw, ph) == (width, height) {
        return None;
    }
    Some(HevcVaapiSizeFix {
        pad: Some(format!("pad={pw}:{ph}")),
        bsf: format!(
            "hevc_metadata=crop_right={}:crop_bottom={}",
            pw - width,
            ph - height
        ),
    })
}

/// Whether `ffmpeg -h bsf=hevc_metadata` lists the size options.
fn bsf_help_has_size(help: &str) -> bool {
    ["-width", "-height"].iter().all(|option| {
        help.lines()
            .any(|l| l.split_whitespace().next() == Some(option))
    })
}

async fn hevc_metadata_has_size() -> bool {
    let mut cmd = ffbin::ffmpeg_command();
    cmd.args(["-hide_banner", "-h", "bsf=hevc_metadata"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    output_with_timeout(cmd, std::time::Duration::from_secs(30))
        .await
        .is_some_and(|o| bsf_help_has_size(&String::from_utf8_lossy(&o.stdout)))
}

/// The size `probe`'s picture is shown at.
fn shown_size(probe: &crate::probe::ProbeResult) -> (u32, u32) {
    let (w, h) = (probe.video_width, probe.video_height);
    if probe.orientation.swaps_axes() {
        (h, w)
    } else {
        (w, h)
    }
}

/// The MP4 tag for `hevc_vaapi`. From ffmpeg 8 the `hvc1` tag drops the
/// parameter sets from the stream, and the container's copy of them is not
/// what the driver encoded with (AMD/Mesa), so the picture decodes as
/// garbage. `hev1` keeps them in the stream. Unknown versions are new builds.
fn vaapi_hevc_tag(ffmpeg_major: Option<u32>) -> &'static str {
    if ffmpeg_major.is_none_or(|m| m >= 8) {
        "hev1"
    } else {
        "hvc1"
    }
}

/// Why re-encoding cannot turn a picture with this orientation into pixels.
fn cannot_turn(
    orientation: crate::probe::Orientation,
    ffmpeg_major: Option<u32>,
) -> Option<&'static str> {
    if !orientation.is_right_angled() {
        Some("the source is rotated by an angle that would cut off the corners")
    } else if orientation.is_mirrored() && ffmpeg_major.is_some_and(|m| m < 5) {
        // Older releases rotate a mirrored picture and drop the mirroring.
        Some("this ffmpeg cannot mirror the picture as the source asks")
    } else {
        None
    }
}

/// Whether `output` shows its picture the way `source` does. A copied stream
/// keeps the display matrix; a re-encode has turned the pixels instead, which
/// exchanges the sides for a quarter turn. Sides within 64 pixels match, as a
/// VAAPI header can differ from the picture by the padding.
fn shows_as_source(
    source: &crate::probe::ProbeResult,
    output: crate::probe::VideoLayout,
    copied: bool,
) -> bool {
    if copied {
        return output.orientation == source.orientation;
    }
    let (w, h) = shown_size(source);
    output.orientation.is_upright()
        && output.width.abs_diff(w) < 64
        && output.height.abs_diff(h) < 64
}

/// The major version of the ffmpeg in use.
pub(crate) async fn ffmpeg_major() -> Option<u32> {
    let version = ffbin::ffmpeg_command()
        .arg("-version")
        .stdin(std::process::Stdio::null())
        .output()
        .await;
    version
        .ok()
        .and_then(|o| parse_ffmpeg_major(&String::from_utf8_lossy(&o.stdout)))
}

/// Per-encoder flag mapping for VBR mode.
/// AV1 hardware encoders use the same flags as their H.264/HEVC counterparts.
pub fn vbr_flags(encoder: &str, target: &str, peak: &str) -> Vec<String> {
    match encoder {
        "hevc_amf" | "h264_amf" | "av1_amf" => vec![
            "-quality".into(),
            "quality".into(),
            "-rc".into(),
            "vbr_peak".into(),
            "-b:v".into(),
            target.into(),
            "-maxrate".into(),
            peak.into(),
        ],
        "hevc_nvenc" | "h264_nvenc" | "av1_nvenc" => vec![
            "-preset".into(),
            "p7".into(),
            "-rc".into(),
            "vbr".into(),
            "-b:v".into(),
            target.into(),
            "-maxrate".into(),
            peak.into(),
        ],
        "hevc_qsv" | "h264_qsv" | "av1_qsv" => vec![
            "-preset".into(),
            "veryslow".into(),
            "-b:v".into(),
            target.into(),
            "-maxrate".into(),
            peak.into(),
        ],
        "hevc_videotoolbox" | "h264_videotoolbox" | "av1_videotoolbox" => {
            vec!["-b:v".into(), target.into(), "-maxrate".into(), peak.into()]
        }
        "hevc_vaapi" | "h264_vaapi" | "av1_vaapi" => vec![
            "-rc_mode".into(),
            "VBR".into(),
            "-b:v".into(),
            target.into(),
            "-maxrate".into(),
            peak.into(),
        ],
        "libx265" | "libx264" => vec![
            "-preset".into(),
            "slow".into(),
            "-b:v".into(),
            target.into(),
            "-maxrate".into(),
            peak.into(),
        ],
        // SVT-AV1 rejects -maxrate in VBR mode (rate_control_mode=1);
        // it only accepts max_bit_rate with CRF (capped-CRF).
        "libsvtav1" => vec!["-preset".into(), "6".into(), "-b:v".into(), target.into()],
        _ => vec!["-b:v".into(), target.into(), "-maxrate".into(), peak.into()],
    }
}

/// Per-encoder flag mapping for CQP mode.
/// AV1 hardware encoders use the same flags as their H.264/HEVC counterparts.
pub fn cqp_flags(encoder: &str, qi: &str, qp: &str) -> Vec<String> {
    match encoder {
        "hevc_amf" | "h264_amf" | "av1_amf" => vec![
            "-quality".into(),
            "quality".into(),
            "-rc".into(),
            "cqp".into(),
            "-qp_i".into(),
            qi.into(),
            "-qp_p".into(),
            qp.into(),
        ],
        "hevc_nvenc" | "h264_nvenc" | "av1_nvenc" => vec![
            "-preset".into(),
            "p7".into(),
            "-rc".into(),
            "constqp".into(),
            "-qp".into(),
            qi.into(),
        ],
        "hevc_qsv" | "h264_qsv" | "av1_qsv" => vec![
            "-preset".into(),
            "veryslow".into(),
            "-global_quality".into(),
            qi.into(),
        ],
        "hevc_videotoolbox" | "h264_videotoolbox" | "av1_videotoolbox" => {
            vec!["-q:v".into(), qi.into()]
        }
        "hevc_vaapi" | "h264_vaapi" | "av1_vaapi" => {
            vec!["-rc_mode".into(), "CQP".into(), "-qp".into(), qi.into()]
        }
        "libx265" | "libx264" => vec!["-preset".into(), "slow".into(), "-qp".into(), qi.into()],
        "libsvtav1" => vec![
            "-preset".into(),
            "6".into(),
            "-rc".into(),
            "0".into(),
            "-qp".into(),
            qi.into(),
        ],
        _ => vec!["-qp".into(), qi.into()],
    }
}

/// Per-encoder flag mapping for CRF mode - only valid for software encoders.
/// Hardware encoders do not support CRF; fall back to CQP for them.
/// Accepts pre-formatted strings to avoid re-allocating per file.
pub fn crf_flags(encoder: &str, crf_str: &str, qi: &str, qp: &str) -> Vec<String> {
    match encoder {
        "libx265" | "libx264" => vec![
            "-preset".into(),
            "slow".into(),
            "-crf".into(),
            crf_str.into(),
        ],
        "libsvtav1" => vec!["-preset".into(), "6".into(), "-crf".into(), crf_str.into()],
        // HW encoders don't support CRF - fall back to CQP
        _ => cqp_flags(encoder, qi, qp),
    }
}

/// Software fallback encoder for a given codec family.
pub fn software_fallback(codec_family: &str) -> &'static str {
    match codec_family {
        "h264" => "libx264",
        "av1" => "libsvtav1",
        _ => "libx265",
    }
}

/// The codec family `encoder` writes, from its ffmpeg name.
fn encoder_family(encoder: &str) -> Option<&'static str> {
    match encoder {
        "libx265" => Some("hevc"),
        "libx264" | "libx264rgb" | "libopenh264" => Some("h264"),
        "libsvtav1" | "libaom-av1" | "librav1e" => Some("av1"),
        e if e.starts_with("hevc_") => Some("hevc"),
        e if e.starts_with("h264_") => Some("h264"),
        e if e.starts_with("av1_") => Some("av1"),
        _ => None,
    }
}

/// Human-readable codec family name for log messages.
pub fn display_codec_family(family: &str) -> &'static str {
    match family {
        "h264" => "H.264",
        "av1" => "AV1",
        _ => "HEVC",
    }
}

/// What to say where ffmpeg was killed writing a source's subtitles.
async fn font_crash(
    source: &std::path::Path,
    ext: &str,
    exit_code: i32,
    control: &dyn BatchControl,
) -> Option<&'static str> {
    // A process a signal ends has no exit code, which is read as -1.
    let crashed = exit_code == -1 && ext == "mp4";
    (crashed && crate::subtitles::names_a_font(source, control).await).then_some(
        "  ERROR: The subtitles name a font, and this ffmpeg crashes writing that into MP4. \
         Use MKV output.",
    )
}

/// A source's codec as a log names it.
fn codec_name(codec: &str) -> String {
    match codec {
        "h264" | "hevc" | "av1" => display_codec_family(codec).to_string(),
        other => other.to_uppercase(),
    }
}

/// Whether the encoder name refers to a VAAPI hardware encoder.
pub fn is_vaapi_encoder(name: &str) -> bool {
    name.ends_with("_vaapi")
}

/// Whether the encoder name refers to a QSV hardware encoder.
pub fn is_qsv_encoder(name: &str) -> bool {
    name.ends_with("_qsv")
}

// ── Encoding strategy decision ─────────────────────────────────

/// The encoding decision for a single file, determined purely from its
/// probed metadata and the batch settings. Used by both the dry-run plan
/// display and the encoding loop to ensure consistent decisions.
#[derive(Debug, Clone)]
pub enum EncodeDecision {
    /// Stream-copy: already the target codec and at/below the bitrate threshold.
    Copy,
    /// VBR transcode: source exceeds the bitrate threshold.
    Vbr { target_bps: u64, peak_bps: u64 },
    /// CQP transcode: at/below threshold, cross-codec or zero-bitrate probe.
    Cqp { qi: u32, qp: u32 },
    /// CRF transcode: at/below threshold, CRF rate-control selected.
    Crf {
        crf: u32,
        qi_fallback: u32,
        qp_fallback: u32,
    },
}

/// Determine the encoding strategy for a single file.
///
/// This is a pure function with no I/O - it uses only the probed metadata
/// and batch settings to produce a decision. Both the GUI's encoding loop
/// and the CLI's dry-run call this to avoid duplicating the decision logic.
///
/// `video_codec` is the source file's codec name (e.g. "hevc", "h264").
/// `target_codec` is the target codec name (e.g. "hevc", "h264") - note
/// this is the lowercase ffmpeg name, not the display name ("HEVC"/"H.264").
pub fn decide_encode_strategy(
    bitrate_mbps: f64,
    threshold: f64,
    video_codec: &str,
    target_codec: &str,
    rc: &RateControlParams,
    peak_multiplier: f64,
) -> EncodeDecision {
    // Codecs that cannot be stream-copied into MKV/MP4 - always transcode.
    let is_copyable = !matches!(video_codec, "gif" | "apng" | "mjpeg" | "webp");
    let is_already_target = video_codec == target_codec;

    if bitrate_mbps <= threshold || bitrate_mbps <= 0.0 {
        // Below threshold with a valid bitrate: copy as-is. The file is
        // already small enough - transcoding to a different codec doesn't
        // make it smaller and risks making it bigger.
        if bitrate_mbps > 0.0 && is_copyable {
            EncodeDecision::Copy
        } else if rc.mode == "CRF" || rc.mode == "crf" {
            EncodeDecision::Crf {
                crf: rc.crf_val,
                qi_fallback: rc.qp_i,
                qp_fallback: rc.qp_p,
            }
        } else {
            EncodeDecision::Cqp {
                qi: rc.qp_i,
                qp: rc.qp_p,
            }
        }
    } else if is_already_target && is_copyable && bitrate_mbps <= threshold * COPY_HYSTERESIS {
        EncodeDecision::Copy
    } else {
        let target_bps = (threshold * 1_000_000.0) as u64;
        let mult = if peak_multiplier > 1.0 {
            peak_multiplier
        } else {
            1.5
        };
        let peak_bps = (target_bps as f64 * mult) as u64;
        EncodeDecision::Vbr {
            target_bps,
            peak_bps,
        }
    }
}

/// A quality-based encode where the decision was to copy. Not VBR: the source
/// is already at or below the threshold, and that would risk inflating it.
pub fn encode_instead_of_copy(decision: EncodeDecision, rc: &RateControlParams) -> EncodeDecision {
    if !matches!(decision, EncodeDecision::Copy) {
        decision
    } else if rc.mode.eq_ignore_ascii_case("CRF") {
        EncodeDecision::Crf {
            crf: rc.crf_val,
            qi_fallback: rc.qp_i,
            qp_fallback: rc.qp_p,
        }
    } else {
        EncodeDecision::Cqp {
            qi: rc.qp_i,
            qp: rc.qp_p,
        }
    }
}

// ── Encoder detection (§8) ──────────────────────────────────────

/// Detect available encoders by running `ffmpeg -encoders`, then verifying
/// each hardware encoder with a single-frame test encode.
/// Software encoders (libx265/libx264) skip the test - they always work.
pub async fn detect_encoders(sink: &dyn EventSink) -> (Vec<EncoderInfo>, Vec<String>) {
    sink.log("[detect] Starting encoder detection...");

    let output = match ffbin::ffmpeg_command()
        .args(["-encoders"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
    {
        Ok(child) => match child.wait_with_output().await {
            Ok(o) => o,
            Err(e) => {
                sink.log(&format!("[detect] ffmpeg wait error: {e}"));
                return fallback_encoders();
            }
        },
        Err(e) => {
            sink.log(&format!("[detect] ffmpeg not found: {e}"));
            return fallback_encoders();
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    let mut video_encoders: Vec<EncoderInfo> = Vec::new();
    let mut audio_encoders: Vec<String> = Vec::new();

    // Parse the full encoder list once into a HashSet for O(1) lookups
    let available: HashSet<&str> = stdout
        .lines()
        .flat_map(|line| line.split_whitespace())
        .collect();

    // Classify each video encoder: software encoders are added immediately,
    // hardware candidates are collected for concurrent verification.
    let mut hw_candidates: Vec<(&'static str, &'static str)> = Vec::new();

    for &enc_name in HEVC_PRIORITY
        .iter()
        .chain(H264_PRIORITY.iter())
        .chain(AV1_PRIORITY.iter())
    {
        if !available.contains(enc_name) {
            sink.log(&format!("[detect] {enc_name} not listed in ffmpeg"));
            continue;
        }

        let family = if enc_name.starts_with("hevc") || enc_name == "libx265" {
            "hevc"
        } else if enc_name.starts_with("av1") || enc_name == "libsvtav1" {
            "av1"
        } else {
            "h264"
        };
        let is_hw = !enc_name.starts_with("lib");

        // Software encoders always work - skip test encode
        if !is_hw {
            sink.log(&format!("[detect] {enc_name} (SW) - available"));
            video_encoders.push(EncoderInfo {
                name: enc_name.to_string(),
                codec_family: family.to_string(),
                is_hardware: false,
                pads_sizes: false,
            });
            continue;
        }

        sink.log(&format!("[detect] {enc_name} - queued for testing..."));
        hw_candidates.push((enc_name, family));
    }

    video_encoders.extend(test_hardware_encoders(sink, &hw_candidates, test_detect).await);

    // Check audio encoders
    for &aenc in AUDIO_ENCODERS {
        if available.contains(aenc) {
            audio_encoders.push(aenc.to_string());
        }
    }

    // Ensure software fallbacks are always present
    ensure_fallback(&mut video_encoders, "libx265", "hevc");
    ensure_fallback(&mut video_encoders, "libx264", "h264");
    ensure_fallback(&mut video_encoders, "libsvtav1", "av1");
    if !audio_encoders.iter().any(|e| e == "ac3") {
        audio_encoders.push("ac3".to_string());
    }

    let total = video_encoders.len() + audio_encoders.len();
    sink.log(&format!(
        "[detect] Detection complete: {} encoders ({} video, {} audio)",
        total,
        video_encoders.len(),
        audio_encoders.len()
    ));

    (video_encoders, audio_encoders)
}

/// Run `passes` on each `(name, family)` candidate and return those that pass.
async fn test_hardware_encoders<F: std::future::Future<Output = bool>>(
    sink: &dyn EventSink,
    candidates: &[(&'static str, &'static str)],
    passes: impl Fn(&'static str) -> F,
) -> Vec<EncoderInfo> {
    let mut working = Vec::new();
    // Sequentially: concurrent test encodes can fail on GPUs that don't
    // support multiple simultaneous encoding sessions (e.g. AMD AMF), causing
    // all candidates to be rejected even though they work individually.
    for &(name, family) in candidates {
        if passes(name).await {
            let pads_sizes = name == "av1_vaapi" && pads_sizes(name).await;
            sink.log(&format!("[detect] {name} (HW) - works"));
            working.push(EncoderInfo {
                name: name.to_string(),
                codec_family: family.to_string(),
                is_hardware: true,
                pads_sizes,
            });
        } else {
            sink.log(&format!(
                "[detect] {name} (HW) - not available (test encode failed)"
            ));
        }
    }
    if working.is_empty() && !candidates.is_empty() {
        sink.log("[detect] No graphics card encoder works, so the processor will be used");
    }
    working
}

/// Run `cmd` with a null stdin and collect its output, or `None` if it
/// cannot start or outlives `limit` (the child is then killed).
pub(crate) async fn output_with_timeout(
    mut cmd: tokio::process::Command,
    limit: std::time::Duration,
) -> Option<std::process::Output> {
    let child = cmd
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .ok()?;
    tokio::time::timeout(limit, child.wait_with_output())
        .await
        .ok()?
        .ok()
}

/// Whether `encoder_name` pads a picture whose sides are not multiples of 64
/// and 16. A test that cannot be read counts as padding.
async fn pads_sizes(encoder_name: &str) -> bool {
    let Some(file) = test_encode(encoder_name, "1366x766").await else {
        return true;
    };
    crate::completeness::decoded_size(file.path()).await != Some((1366, 766))
}

/// Frame size of the detection encode. Hardware encoders have minimum sizes
/// (HEVC on an RX 9070 XT needs a width of 384), and 720p is inside them all.
const DETECT_SIZE: &str = "1280x720";

/// Longest one test encode may take.
const DETECT_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

/// Whether `encoder_name` passes its detection encode. With
/// `HISTV_SOFTWARE_ONLY` set, for tests, none does.
async fn test_detect(encoder_name: &str) -> bool {
    if std::env::var_os("HISTV_SOFTWARE_ONLY").is_some() {
        return false;
    }
    let nodes = detection_nodes(encoder_name);
    detect_on_nodes(ffbin::ffmpeg_command, encoder_name, &nodes).await
}

/// The render nodes to try `encoder` on, in order. A single `None` where no
/// node is involved, or there is none to try.
fn detection_nodes(encoder: &str) -> Vec<Option<String>> {
    #[cfg(target_os = "linux")]
    if is_vaapi_encoder(encoder) || is_qsv_encoder(encoder) {
        let nodes = dri_render_nodes_for(encoder);
        if !nodes.is_empty() {
            return nodes.into_iter().map(Some).collect();
        }
    }
    #[cfg(not(target_os = "linux"))]
    let _ = encoder;
    vec![None]
}

/// Render nodes for `encoder`, preferred first.
#[cfg(target_os = "linux")]
fn dri_render_nodes_for(encoder: &str) -> Vec<String> {
    dri_render_nodes(
        std::path::Path::new("/dev/dri"),
        std::path::Path::new("/sys/class/drm"),
        is_qsv_encoder(encoder),
    )
}

/// The node each encoder passed detection on. Every later step for that
/// encoder uses it (`render_node_for`).
static PASSED_NODES: std::sync::LazyLock<
    std::sync::Mutex<std::collections::HashMap<String, String>>,
> = std::sync::LazyLock::new(std::sync::Mutex::default);

/// Test `encoder` on each of `nodes` until one passes, and remember which.
async fn detect_on_nodes(
    ffmpeg: impl Fn() -> tokio::process::Command,
    encoder: &str,
    nodes: &[Option<String>],
) -> bool {
    let mut passed = None;
    for node in nodes {
        if test_encode_on(ffmpeg(), encoder, node.as_deref(), DETECT_SIZE, false)
            .await
            .is_some()
        {
            passed = Some(node.clone());
            break;
        }
    }
    let mut remembered = PASSED_NODES
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    match passed.clone().flatten() {
        Some(node) => remembered.insert(encoder.to_string(), node),
        None => remembered.remove(encoder),
    };
    passed.is_some()
}

/// Render node for `encoder` (Linux only): the one it passed detection on,
/// else the first.
fn render_node_for(encoder: &str) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        PASSED_NODES
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(encoder)
            .cloned()
            .or_else(|| dri_render_nodes_for(encoder).into_iter().next())
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = encoder;
        None
    }
}

/// Test a hardware encoder by encoding a single black frame of `size` to a
/// temp file. `None` if the encoder did not produce it.
async fn test_encode(encoder_name: &str, size: &str) -> Option<tempfile::NamedTempFile> {
    let node = render_node_for(encoder_name);
    test_encode_on(
        ffbin::ffmpeg_command(),
        encoder_name,
        node.as_deref(),
        size,
        false,
    )
    .await
}

/// Where one file is encoded.
#[derive(Debug, Clone, PartialEq, Eq)]
enum CardChoice {
    /// On the card, on this render node if one was tried.
    Card(Option<String>),
    /// No card takes this picture, for this reason.
    Software(String),
}

/// Which of `nodes` can encode a `size` picture of `pix_fmt` with `encoder`.
/// Detection tried one 8-bit 720p frame on one card, which says nothing about
/// smaller pictures (cards have minimum sizes) or 10-bit ones (older cards
/// write 8 bits only), so those are tried here.
async fn card_for_file(
    ffmpeg: impl Fn() -> tokio::process::Command,
    encoder: &str,
    nodes: &[Option<String>],
    size: (u32, u32),
    pix_fmt: &str,
) -> CardChoice {
    let ten_bit = pix_fmt == "p010le";
    let (w, h) = size;
    if !ten_bit && w >= 1280 && h >= 720 {
        return CardChoice::Card(None);
    }
    let frame = if w == 0 || h == 0 {
        DETECT_SIZE.to_string()
    } else {
        format!("{}x{}", w.next_multiple_of(2), h.next_multiple_of(2))
    };
    for node in nodes {
        if test_encode_on(ffmpeg(), encoder, node.as_deref(), &frame, ten_bit)
            .await
            .is_some()
        {
            return CardChoice::Card(node.clone());
        }
    }
    // A card that fails the detection frame too is broken, not limited: the
    // encode then fails and offers software as for any other failure.
    for node in nodes {
        if test_encode_on(ffmpeg(), encoder, node.as_deref(), DETECT_SIZE, false)
            .await
            .is_some()
        {
            let depth = if ten_bit { "10-bit " } else { "" };
            return CardChoice::Software(format!(
                "{encoder} cannot encode this {w}x{h} {depth}picture"
            ));
        }
    }
    CardChoice::Card(None)
}

/// The nodes to try a file on: the one detection passed on, then the rest.
fn nodes_to_try(encoder: &str) -> Vec<Option<String>> {
    let mut nodes = detection_nodes(encoder);
    if let Some(passed) = render_node_for(encoder) {
        nodes.retain(|n| n.as_deref() != Some(passed.as_str()));
        nodes.insert(0, Some(passed));
    }
    nodes
}

/// `test_encode` on `node`, with the ffmpeg of `cmd`, in 10 bits if
/// `ten_bit`.
async fn test_encode_on(
    mut cmd: tokio::process::Command,
    encoder_name: &str,
    node: Option<&str>,
    size: &str,
    ten_bit: bool,
) -> Option<tempfile::NamedTempFile> {
    #[cfg(not(target_os = "linux"))]
    let _ = node;
    // Use a temp file - some hardware encoders fail with -f null.
    // NamedTempFile auto-deletes on drop.
    let tmp_file = match tempfile::Builder::new()
        .prefix(&format!("histv_test_{}_", encoder_name))
        .suffix(".mp4")
        .tempfile()
    {
        Ok(f) => f,
        Err(_) => return None,
    };
    let tmp_str = tmp_file.path().to_string_lossy().to_string();

    let mut args: Vec<String> = Vec::new();

    // Hardware device initialisation - required before -i for VAAPI/QSV.
    // NVENC auto-detects the GPU but benefits from explicit init on some
    // multi-GPU systems.
    #[cfg(target_os = "linux")]
    if is_vaapi_encoder(encoder_name) {
        if let Some(render_node) = node {
            args.extend(["-vaapi_device".into(), render_node.into()]);
        } else {
            return None;
        }
    }
    #[cfg(target_os = "linux")]
    if is_qsv_encoder(encoder_name) {
        if let Some(render_node) = node {
            args.extend([
                "-init_hw_device".into(),
                format!("vaapi=va:{render_node}"),
                "-init_hw_device".into(),
                "qsv=qs@va".into(),
                "-filter_hw_device".into(),
                "qs".into(),
            ]);
        } else {
            return None;
        }
    }

    // nv12 (p010 in 10 bits) - required by most hardware encoders
    let (surface, pix_fmt) = if ten_bit {
        ("p010", "p010le")
    } else {
        ("nv12", "nv12")
    };
    args.extend([
        "-y".into(),
        "-f".into(),
        "lavfi".into(),
        "-i".into(),
        format!("color=black:s={size}:d=0.04:r=25"),
        "-frames:v".into(),
        "1".into(),
    ]);

    // VAAPI needs frames uploaded to the hardware device
    #[cfg(target_os = "linux")]
    if is_vaapi_encoder(encoder_name) {
        args.extend(["-vf".into(), format!("format={surface},hwupload")]);
    }
    #[cfg(target_os = "linux")]
    if is_qsv_encoder(encoder_name) {
        args.extend([
            "-vf".into(),
            format!("format={pix_fmt},hwupload=extra_hw_frames=64"),
        ]);
    }
    if !is_vaapi_encoder(encoder_name) && !is_qsv_encoder(encoder_name) {
        args.extend(["-pix_fmt".into(), pix_fmt.into()]);
    }

    args.extend(["-c:v".into(), encoder_name.into(), tmp_str]);

    cmd.args(&args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    output_with_timeout(cmd, DETECT_TIMEOUT)
        .await
        .is_some_and(|o| o.status.success())
        .then_some(tmp_file)
}

/// The DRI render nodes in `dir` (e.g. `renderD128`), as full paths in the
/// order to try them, from `<sysfs>/<node>/device`. QSV: Intel GPUs first.
/// Everything else: dedicated GPUs first (a possible APU after the others),
/// the one with more VRAM ahead. Ties
/// keep node number order (`read_dir` order is arbitrary). Every node stays in
/// the list, so unreadable metadata only costs a preference.
///
/// The ranking follows kalzEOS/video-transcoder (GPL-3.0), commit ba75e6a5e.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn dri_render_nodes(dir: &std::path::Path, sysfs: &std::path::Path, qsv: bool) -> Vec<String> {
    let mut nodes: Vec<_> = std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .filter_map(|entry| {
            let name = entry.ok()?.file_name().to_string_lossy().into_owned();
            let num: u32 = name.strip_prefix("renderD")?.parse().ok()?;
            let device = sysfs.join(&name).join("device");
            let read = |file: &str| std::fs::read_to_string(device.join(file)).ok();
            let preference = if qsv {
                let intel = read("vendor").is_some_and(|v| v.trim() == "0x8086");
                (intel, (false, 0))
            } else {
                let number = |file| read(file).and_then(|v| v.trim().parse::<u64>().ok());
                let vram = number("mem_info_vram_total").unwrap_or(0);
                // A PCIe card reports a real maximum link width; an integrated
                // GPU reports none, 0 or 255. Some APUs report 16, so VRAM
                // decides between those and a card.
                let dedicated = match number("max_link_width") {
                    Some(width) => matches!(width, 1 | 2 | 4 | 8 | 12 | 16 | 32),
                    None => vram > 0 && !device.join("uma").exists(),
                };
                // Some APUs report x16 too, and Intel Arc gives no VRAM
                // figure to outrank their carve-out with. amdgpu has none of
                // these files for an APU.
                let apu_like = read("vendor").is_some_and(|v| v.trim() == "0x1002")
                    && ["mem_info_vram_vendor", "board_info", "unique_id"]
                        .iter()
                        .all(|file| !device.join(file).exists());
                (
                    dedicated,
                    if dedicated {
                        (!apu_like, vram)
                    } else {
                        (false, 0)
                    },
                )
            };
            Some((std::cmp::Reverse(preference), num, name))
        })
        .collect();
    nodes.sort();
    nodes
        .into_iter()
        .map(|(_, _, name)| format!("{}/{name}", dir.display()))
        .collect()
}

fn ensure_fallback(encoders: &mut Vec<EncoderInfo>, name: &str, family: &str) {
    if !encoders.iter().any(|e| e.name == name) {
        encoders.push(EncoderInfo {
            name: name.to_string(),
            codec_family: family.to_string(),
            is_hardware: false,
            pads_sizes: false,
        });
    }
}

fn fallback_encoders() -> (Vec<EncoderInfo>, Vec<String>) {
    (
        vec![
            EncoderInfo {
                name: "libx265".into(),
                codec_family: "hevc".into(),
                is_hardware: false,
                pads_sizes: false,
            },
            EncoderInfo {
                name: "libx264".into(),
                codec_family: "h264".into(),
                is_hardware: false,
                pads_sizes: false,
            },
            EncoderInfo {
                name: "libsvtav1".into(),
                codec_family: "av1".into(),
                is_hardware: false,
                pads_sizes: false,
            },
        ],
        vec!["ac3".into()],
    )
}

// ── Per-file codec/container/audio resolution (§2.4.0) ──────────

/// Audio handling strategy for a file.
#[derive(Debug, Clone)]
pub enum AudioStrategy {
    /// Default: copy if below cap; re-encode to same codec at cap;
    /// codecs with no ffmpeg encoder fall back to EAC3.
    CopyCapped { cap_kbps: u32 },
    /// Compatibility: copy if below cap and already AAC;
    /// otherwise re-encode to AAC at cap.
    CompatCapped { cap_kbps: u32 },
}

/// Resolved per-file encoding settings.
#[derive(Debug, Clone)]
pub struct ResolvedFileSettings {
    /// The family the output's video is written in.
    pub codec_family: String,
    /// The family the copy decision compares the source with. A forced encoder
    /// does not change it: the CLI always forces one.
    pub source_family: String,
    pub encoder_name: String,
    pub container_ext: String,
    pub audio_strategy: AudioStrategy,
}

/// Resolve the output container extension for a single file.
///
/// Three layers of logic:
/// 1. **Auto resolution** - when `container_setting` is "auto", derive from source extension.
/// 2. **DV override** - when `is_dovi_tier1` is true, force MP4 (DV requires MP4 container).
/// 3. **Explicit** - when "mkv" or "mp4", use that directly.
///
/// Deterministic, no I/O - safe to call from display code.
pub fn resolve_container(
    source_path: &str,
    container_setting: &str,
    is_dovi_tier1: bool,
) -> &'static str {
    // DV Tier 1 always forces MP4
    if is_dovi_tier1 {
        return "mp4";
    }

    match container_setting {
        "mp4" => "mp4",
        "mkv" => "mkv",
        _ => {
            // "auto" or any other value: derive from source extension
            let ext = std::path::Path::new(source_path)
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            match ext.as_str() {
                "mp4" | "m4v" => "mp4",
                "mkv" => "mkv",
                _ => "mkv", // AVI, TS, WMV, MOV, WebM, FLV, VOB, etc. → MKV
            }
        }
    }
}

/// Resolve the final output container extension for a file, applying the exact
/// rules `encode_single_file` uses: a Dolby Vision Tier 1 re-encode and
/// compatibility mode both force MP4, otherwise the container is derived from
/// the configured setting / source extension. A stream copy keeps the
/// configured container. Centralised so the encode path and every
/// remote-staging back-copy path resolve the extension identically and cannot
/// drift apart (the back-copy must look for the file the encode actually wrote).
pub fn resolve_output_ext(
    source_path: &str,
    probe: &crate::probe::ProbeResult,
    settings: &BatchSettings,
    preserve_hdr: bool,
) -> &'static str {
    let caps = crate::dovi_tools::capabilities();
    let is_dovi_tier1 = probe.dovi_profile.is_some()
        && caps.can_process_dovi
        && caps.can_package_dovi_mp4
        && preserve_hdr;
    // The Dolby Vision pipeline writes HEVC.
    let encodes_dovi = is_dovi_tier1 && !copies_video(source_path, probe, "hevc", settings);
    if encodes_dovi || settings.compatibility_mode {
        return "mp4";
    }
    resolve_container(source_path, &settings.output_container, false)
}

/// Replaces the probe's video bitrate where stale MKV statistics tags misstate
/// it, and returns the figure replaced. Nothing is written to the file.
pub(crate) fn repair_bitrate(path: &str, probe: &mut crate::probe::ProbeResult) -> Option<f64> {
    let bps = crate::mkv_tags::corrected_bitrate(path, probe.duration_secs, &probe.audio_streams)?;
    let mbps = bps as f64 / 1_000_000.0;
    let stale = probe.video_bitrate_mbps;
    if (mbps - stale).abs() <= 0.1 {
        return None;
    }
    probe.video_bitrate_mbps = mbps;
    probe.video_bitrate_bps = bps as f64;
    Some(stale)
}

/// What the encode does with the video of a file written as `family`.
pub(crate) fn encode_decision(
    path: &str,
    probe: &crate::probe::ProbeResult,
    family: &str,
    settings: &BatchSettings,
) -> EncodeDecision {
    let rc = RateControlParams {
        mode: &settings.rate_control_mode,
        qp_i: settings.qp_i,
        qp_p: settings.qp_p,
        crf_val: settings.crf_val,
    };
    let decision = decide_encode_strategy(
        probe.video_bitrate_mbps,
        settings.threshold,
        &probe.video_codec,
        family,
        &rc,
        settings.peak_multiplier,
    );
    // A stream copy can neither be tonemapped nor turned into compatible
    // video.
    let compat = settings.compatibility_mode;
    let tonemaps = probe.is_hdr && (settings.pix_fmt != "p010le" || compat);
    let not_compat = compat && !crate::probe::is_compat_video(std::path::Path::new(path));
    if tonemaps || not_compat || settings.avoids_fault() {
        encode_instead_of_copy(decision, &rc)
    } else {
        decision
    }
}

/// Whether the video is stream-copied when written as `family`.
pub(crate) fn copies_video(
    path: &str,
    probe: &crate::probe::ProbeResult,
    family: &str,
    settings: &BatchSettings,
) -> bool {
    let decision = encode_decision(path, probe, family, settings);
    matches!(decision, EncodeDecision::Copy)
}

/// The container `path` is written in, when its video is to be copied.
pub(crate) fn planned_copy(
    path: &str,
    probe: &crate::probe::ProbeResult,
    settings: &BatchSettings,
) -> Option<&'static str> {
    let source_ext = std::path::Path::new(path)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    // The family a source is read as does not depend on the encoders found.
    let resolved = resolve_file_settings(&probe.video_codec, &source_ext, settings, &[]);
    let preserve_hdr = settings.pix_fmt == "p010le";
    copies_video(path, probe, &resolved.source_family, settings)
        .then(|| resolve_output_ext(path, probe, settings, preserve_hdr))
}

/// Determine codec, encoder, container, and audio strategy for a single file
/// based on its source properties and the user's batch settings.
///
/// `source_video_codec` is the lowercase ffmpeg codec name (e.g. "hevc", "h264", "av1", "mpeg2video").
/// `source_container` is the file extension without the dot (e.g. "mkv", "mp4", "avi").
pub fn resolve_file_settings(
    source_video_codec: &str,
    source_container: &str,
    settings: &BatchSettings,
    detected_encoders: &[EncoderInfo],
) -> ResolvedFileSettings {
    // 1. Codec family — compatibility mode (always H.264) takes priority,
    //    then an explicit --codec override, then per-file detection.
    let codec_family = match settings.codec_family.as_str() {
        _ if settings.compatibility_mode => "h264",
        "h264" => "h264",
        "hevc" => "hevc",
        _ if source_video_codec == "h264" => "h264",
        _ if source_video_codec == "hevc" || source_video_codec == "h265" => "hevc",
        _ if settings.preserve_av1 && source_video_codec == "av1" => "av1",
        _ => "hevc", // default conversion target
    };

    // 2. Encoder — explicit --encoder override takes priority, then
    //    precision mode forces software, then auto-detect from detected list.
    let encoder_name = match settings.video_encoder.as_str() {
        "" | "auto" => {
            if settings.precision_mode {
                software_fallback(codec_family).to_string()
            } else {
                // Prefer HW encoders over SW for the same codec family.
                // The detection list may contain both (HW added after test
                // encodes, SW added as immediate fallbacks).
                detected_encoders
                    .iter()
                    .filter(|e| e.codec_family == codec_family)
                    .max_by_key(|e| e.is_hardware as u8)
                    .map(|e| e.name.clone())
                    .unwrap_or_else(|| software_fallback(codec_family).to_string())
            }
        }
        forced => forced.to_string(),
    };

    // A forced encoder decides the codec, and so the MP4 tag: ffmpeg 6.1
    // never exits when `hvc1` is asked of AV1, and fails when asked of H.264.
    let source_family = codec_family;
    let codec_family = encoder_family(&encoder_name).unwrap_or(codec_family);

    // 3. Container - use the shared resolver
    let container_ext = if settings.compatibility_mode {
        "mp4".to_string()
    } else {
        // source_container is just the extension; build a fake path for resolve_container
        let fake_path = format!("file.{}", source_container);
        resolve_container(&fake_path, &settings.output_container, false).to_string()
    };

    // 4. Audio strategy — compat mode always forces AAC (overrides --audio),
    //    then explicit --audio takes priority, then default copy-capped.
    let cap = settings.audio_cap;
    let audio_strategy = if settings.compatibility_mode {
        AudioStrategy::CompatCapped { cap_kbps: cap }
    } else {
        match settings.audio_encoder.as_str() {
            "copy" => AudioStrategy::CopyCapped { cap_kbps: cap },
            "aac" => AudioStrategy::CompatCapped { cap_kbps: cap },
            // ac3, eac3, or any other codec: use CopyCapped so the
            // fallback codec is resolved per-stream inside
            // build_audio_args_from_probe.
            _ => AudioStrategy::CopyCapped { cap_kbps: cap },
        }
    };

    ResolvedFileSettings {
        codec_family: codec_family.to_string(),
        source_family: source_family.to_string(),
        encoder_name,
        container_ext,
        audio_strategy,
    }
}

// ── Batch encoding (§10) ────────────────────────────────────────

// ── Pre-flight check (Phase DV) ────────────────────────────────

/// Warning about a file that won't get its best-possible encode.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PreflightWarning {
    pub file_name: String,
    pub source_type: String,
    pub best_possible: String,
    pub actual_outcome: String,
    pub missing_tool: Option<String>,
}

/// Scan the queue and report files that will be degraded due to missing tools.
pub fn preflight_scan(queue: &[QueueItem]) -> Vec<PreflightWarning> {
    let caps = crate::dovi_tools::capabilities();
    let mut warnings = Vec::new();

    for item in queue {
        if item.status != QueueItemStatus::Pending {
            continue;
        }

        if dovi_picture_is_ipt(&item.probe) {
            warnings.push(PreflightWarning {
                file_name: item.file_name.clone(),
                source_type: format!(
                    "Dolby Vision Profile {}",
                    item.probe.dovi_profile.unwrap_or_default()
                ),
                best_possible: "Stream copy".to_string(),
                actual_outcome: "Not converted if re-encoded".to_string(),
                missing_tool: None,
            });
        } else if let Some(profile) = item.probe.dovi_profile {
            // Dolby Vision files without MP4Box
            if !caps.can_package_dovi_mp4 {
                let source_type = format!("Dolby Vision Profile {}", profile);
                let actual = "HDR10 fallback (DV tools not found)".to_string();
                let best = "Full DV preservation".to_string();
                warnings.push(PreflightWarning {
                    file_name: item.file_name.clone(),
                    source_type,
                    best_possible: best,
                    actual_outcome: actual,
                    missing_tool: Some("MP4Box".to_string()),
                });
            }
        }
    }

    warnings
}

/// Major release number from `ffmpeg -version` output ("ffmpeg version
/// n8.1.3 ..."), or from a bare version string. `None` for builds without a
/// release number ("N-12345-g...", "git-...", "2024-05-01-git-...").
pub fn parse_ffmpeg_major(version_output: &str) -> Option<u32> {
    let token = version_output
        .lines()
        .find_map(|l| l.strip_prefix("ffmpeg version "))
        .unwrap_or(version_output)
        .split_whitespace()
        .next()?;
    let token = token.strip_prefix('n').unwrap_or(token);
    let (major, _) = token.split_once('.')?;
    if major.is_empty() || !major.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    major.parse().ok()
}

/// Why VAAPI output cannot take HDR10+ injection with an old ffmpeg.
pub const VAAPI_OLD_FFMPEG: &str = "this ffmpeg's demuxer mis-orders the stream's parameter sets";

/// The oldest ffmpeg major version whose `hevc_mp4toannexb` puts the
/// container's parameter sets ahead of the in-band ones. Older releases put
/// them after, and `hevc_vaapi` (AMD/Mesa) writes a different PPS in-band
/// than in the container header, so the decoder picks the stale one.
const VAAPI_MIN_FFMPEG_MAJOR: u32 = 7;

/// Whether injecting HDR10+ into this encoder's output can corrupt the
/// picture with this ffmpeg.
pub fn vaapi_remux_unsafe(encoder: &str, ffmpeg_major: Option<u32>) -> bool {
    encoder == "hevc_vaapi" && ffmpeg_major.is_some_and(|m| m < VAAPI_MIN_FFMPEG_MAJOR)
}

/// [`vaapi_remux_unsafe`] against the ffmpeg in use.
pub async fn vaapi_hdr10plus_refused(encoder: &str) -> bool {
    encoder == "hevc_vaapi" && vaapi_remux_unsafe(encoder, ffmpeg_major().await)
}

/// Whether the output keeps HDR, as the user's settings decide it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputRange {
    /// Compatibility mode: H.264/MP4 SDR.
    pub compat: bool,
    /// HDR preservation is on (the "Preserve HDR" setting, no `--no-hdr`).
    pub preserve_hdr: bool,
}

impl OutputRange {
    /// Whether HDR sources are converted to SDR.
    pub fn is_sdr(self) -> bool {
        self.compat || !self.preserve_hdr
    }
}

/// Whether the pictures are in Dolby Vision's IPT colours (profiles 5 and
/// 10.0). Nothing here converts them, so they can only be copied.
pub fn dovi_picture_is_ipt(probe: &crate::probe::ProbeResult) -> bool {
    match probe.dovi_profile {
        Some(5) => true,
        Some(10) => probe.dovi_bl_compat_id == Some(0),
        _ => false,
    }
}

const P5_NOT_ENCODED: &str = "Dolby Vision profile 5 colours cannot be re-encoded";

/// Whether the base layer of a Dolby Vision file is a picture on its own.
/// Without one, dropping Dolby Vision breaks the output: profile 5, and any
/// stream whose record names no compatible base.
pub fn dovi_base_stands(profile: u8, compat: Option<u8>) -> bool {
    profile != 5 && matches!(compat, Some(1 | 2 | 4 | 6))
}

/// Whether a re-encode of `probe` may leave its Dolby Vision behind. An HDR
/// base that is not labelled HDR would be written as standard range.
pub fn dovi_droppable(probe: &crate::probe::ProbeResult) -> bool {
    let compat = probe.dovi_bl_compat_id;
    probe
        .dovi_profile
        .is_some_and(|p| dovi_base_stands(p, compat) && (compat == Some(2) || probe.is_hdr))
}

/// In replace mode, and with delete source, a re-encode that cannot do without
/// its source's Dolby Vision keeps the original when it cannot carry it. Say so
/// on those files' pre-flight rows, and add the rows that would otherwise be
/// missing.
pub fn mark_kept_originals(
    warnings: &mut Vec<PreflightWarning>,
    queue: &[QueueItem],
    out: OutputRange,
    settings: &BatchSettings,
) {
    let outcome = match settings.output_mode.as_str() {
        "replace" => "not replaced if re-encoded",
        _ if settings.delete_source => "original kept if re-encoded",
        _ => return,
    };
    for item in queue {
        let Some(profile) = item.probe.dovi_profile else {
            continue;
        };
        if item.status != QueueItemStatus::Pending
            || dovi_droppable(&item.probe)
            || dovi_picture_is_ipt(&item.probe)
        {
            continue;
        }
        let ours = |w: &PreflightWarning| w.file_name == item.file_name;
        if out.is_sdr() && !warnings.iter().any(ours) {
            warnings.push(PreflightWarning {
                file_name: item.file_name.clone(),
                source_type: format!("Dolby Vision Profile {profile}"),
                best_possible: "Full dynamic metadata preservation".to_string(),
                actual_outcome: "SDR conversion".to_string(),
                missing_tool: None,
            });
        }
        for w in warnings.iter_mut().filter(|w| ours(w)) {
            w.actual_outcome = format!("{}, {outcome}", w.actual_outcome);
        }
    }
}

/// Typed deserialization target for the frontend's `startBatch` JSON payload.
///
/// Field names use `camelCase` to match the frontend keys.  Each field has a
/// serde default that mirrors the old `unwrap_or()` fallbacks so that missing
/// keys are handled identically.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BatchRequest {
    #[serde(default = "batch_req_default_output_folder")]
    pub output_folder: String,
    #[serde(default = "batch_req_default_output_mode")]
    pub output_mode: String,
    #[serde(default = "batch_req_default_target_bitrate")]
    pub target_bitrate: f64,
    #[serde(default = "batch_req_default_qp_i")]
    pub qp_i: u32,
    #[serde(default = "batch_req_default_qp_p")]
    pub qp_p: u32,
    #[serde(default = "batch_req_default_crf")]
    pub crf: u32,
    #[serde(default = "batch_req_default_rate_control_mode")]
    pub rate_control_mode: String,
    #[serde(default = "batch_req_default_pix_fmt")]
    pub pix_fmt: String,
    #[serde(default)]
    pub delete_source: bool,
    #[serde(default)]
    pub save_log: bool,
    #[serde(default = "batch_req_default_peak_multiplier")]
    pub peak_multiplier: f64,
    #[serde(default)]
    pub threads: u32,
    #[serde(default)]
    pub low_priority: bool,
    #[serde(default)]
    pub precision_mode: bool,
    #[serde(default)]
    pub compatibility_mode: bool,
    #[serde(default)]
    pub preserve_av1: bool,
    #[serde(default)]
    pub force_local: bool,
    #[serde(
        default = "default_full_colour",
        deserialize_with = "full_colour_choice"
    )]
    pub full_colour: String,
    #[serde(default = "default_interlaced", deserialize_with = "interlaced_choice")]
    pub interlaced: String,
    /// "keep", "copy" or "transcode". Anything else is "ask", and "unchecked"
    /// says that the window could not look for files to ask about.
    #[serde(default)]
    pub unclean_copies: String,
    /// Some files may not have been asked about: those with a fault stay queued.
    #[serde(default)]
    pub hold_unanswered: bool,
    /// With `hold_unanswered`, the files the window looked at. Empty for all.
    #[serde(default)]
    pub only: Vec<String>,
    // GUI-only post-batch fields (not part of BatchSettings)
    #[serde(default)]
    pub show_toast: bool,
    #[serde(default = "batch_req_default_post_action")]
    pub post_action: String,
    #[serde(default)]
    pub post_countdown: u32,
    #[serde(default)]
    pub overwrite: bool,
}

fn batch_req_default_output_folder() -> String {
    "output".to_string()
}
pub(crate) fn default_full_colour() -> String {
    "fast".into()
}
pub(crate) fn default_interlaced() -> String {
    "h264".into()
}

/// A saved or sent full colour setting. Anything but "preserve" is the default.
pub(crate) fn full_colour_choice<'de, D: serde::Deserializer<'de>>(
    value: D,
) -> Result<String, D::Error> {
    Ok(match String::deserialize(value)?.as_str() {
        "preserve" => "preserve".into(),
        _ => default_full_colour(),
    })
}

/// A saved or sent interlaced setting. Anything but "keep-codec" or "skip" is
/// the default.
pub(crate) fn interlaced_choice<'de, D: serde::Deserializer<'de>>(
    value: D,
) -> Result<String, D::Error> {
    Ok(match String::deserialize(value)?.as_str() {
        kept @ ("keep-codec" | "skip") => kept.into(),
        _ => default_interlaced(),
    })
}

fn batch_req_default_output_mode() -> String {
    "folder".to_string()
}
fn batch_req_default_target_bitrate() -> f64 {
    5.0
}
fn batch_req_default_qp_i() -> u32 {
    20
}
fn batch_req_default_qp_p() -> u32 {
    22
}
fn batch_req_default_crf() -> u32 {
    20
}
fn batch_req_default_rate_control_mode() -> String {
    "QP".to_string()
}
fn batch_req_default_pix_fmt() -> String {
    "yuv420p".to_string()
}
fn batch_req_default_peak_multiplier() -> f64 {
    1.5
}
fn batch_req_default_post_action() -> String {
    "None".to_string()
}

impl BatchRequest {
    /// Convert the validated frontend request into the internal `BatchSettings`
    /// used by the encode loop, applying any clamping rules.
    pub fn into_batch_settings(self) -> BatchSettings {
        BatchSettings {
            output_folder: self.output_folder,
            output_container: "auto".to_string(),
            output_mode: self.output_mode,
            threshold: self.target_bitrate,
            qp_i: self.qp_i.min(51),
            qp_p: self.qp_p.min(51),
            crf_val: self.crf.min(51),
            rate_control_mode: self.rate_control_mode,
            video_encoder: "auto".to_string(),
            codec_family: "auto".to_string(),
            audio_encoder: "auto".to_string(),
            audio_cap: 640,
            pix_fmt: self.pix_fmt,
            delete_source: self.delete_source,
            save_log: self.save_log,
            post_command: None,
            peak_multiplier: self.peak_multiplier,
            threads: self.threads.min(64),
            low_priority: self.low_priority,
            precision_mode: self.precision_mode,
            compatibility_mode: self.compatibility_mode,
            preserve_av1: self.preserve_av1,
            force_local: self.force_local,
            full_colour: self.full_colour,
            interlaced: self.interlaced,
            // The window asks before it starts. A file nobody was asked about
            // keeps its original.
            choice: match self.unclean_copies.as_str() {
                "unchecked" => CopyChoice::Unchecked,
                other => CopyChoice::parse(other).unwrap_or(CopyChoice::NoAnswer),
            },
            fault: None,
        }
    }
}

/// Batch encoding settings, extracted from either CLI args or GUI settings JSON.
#[derive(Debug, Clone)]
pub struct BatchSettings {
    pub output_folder: String,
    pub output_mode: String, // "folder" | "beside" | "replace"
    pub threshold: f64,
    pub qp_i: u32,
    pub qp_p: u32,
    pub crf_val: u32,
    pub rate_control_mode: String,
    pub pix_fmt: String,
    pub delete_source: bool,
    pub save_log: bool,
    pub post_command: Option<String>,
    pub peak_multiplier: f64,
    pub threads: u32,
    pub low_priority: bool,
    pub precision_mode: bool,
    pub compatibility_mode: bool,
    pub preserve_av1: bool,
    pub force_local: bool,
    /// Full colour source, graphics card encoder: "preserve" keeps the
    /// colour on the processor. Anything else uses the card.
    pub full_colour: String,
    /// Interlaced source headed for HEVC or AV1: "keep-codec", "skip", or
    /// anything else for H.264.
    pub interlaced: String,
    pub video_encoder: String,
    pub codec_family: String,
    pub audio_encoder: String,
    pub audio_cap: u32,
    pub output_container: String,
    /// For files that do not copy cleanly.
    pub choice: CopyChoice,
    /// The fault of the file being converted. The batch sets it per file.
    pub fault: Option<CopyFault>,
}

impl BatchSettings {
    /// Whether originals are replaced or deleted.
    pub fn removes_originals(&self) -> bool {
        self.output_mode == "replace" || self.delete_source
    }

    /// This file's original stays, because of its fault.
    fn keeps_original(&self) -> bool {
        match self.fault {
            Some(CopyFault::Unread(_)) => true,
            Some(_) => matches!(
                self.choice,
                CopyChoice::Keep | CopyChoice::NoAnswer | CopyChoice::Unchecked
            ),
            None => false,
        }
    }

    /// This file could not be looked at for a fault.
    fn unread(&self) -> bool {
        matches!(self.fault, Some(CopyFault::Unread(_)))
    }

    /// This file is encoded to avoid its fault.
    fn avoids_fault(&self) -> bool {
        self.fault.is_some() && self.choice == CopyChoice::Transcode
    }

    /// This file is copied knowing that hidden footage will show.
    fn shows_hidden(&self) -> bool {
        matches!(self.fault, Some(CopyFault::HiddenFootage { .. }))
            && matches!(self.choice, CopyChoice::Copy | CopyChoice::Unasked)
    }

    /// Whether this file's original is to be replaced.
    fn replaces(&self) -> bool {
        self.output_mode == "replace" && !self.keeps_original()
    }

    /// Whether this file's original is to be deleted.
    fn deletes(&self) -> bool {
        self.delete_source && !self.keeps_original()
    }
}

/// A profile 5 stream in MP4 needs a `dvhe` sample entry, which ffmpeg
/// cannot write.
const P5_ENTRY_LOST: &str = "Dolby Vision profile 5 sample entry not kept in MP4";

/// Why an output does not keep enough of its source's Dolby Vision for the
/// source to be removed. While anything is recorded here it never is.
#[derive(Debug, Default)]
struct MetadataLoss {
    /// The base layer is a picture on its own (`dovi_droppable`), so Dolby
    /// Vision left out records nothing.
    base_stands: bool,
    reasons: Vec<String>,
    /// The only reason is that the file could not be checked for HDR10+.
    unchecked: bool,
    /// Why the output could not be shown to carry all of the source. Kept
    /// apart from the metadata reasons; also keeps the source.
    incomplete: Option<String>,
}

impl MetadataLoss {
    fn dovi(&mut self, reason: impl Into<String>) {
        if self.base_stands {
            return;
        }
        self.unchecked = false;
        self.reasons.push(reason.into());
    }

    /// The file could not be read through, so nothing is known about it.
    fn hdr10plus_unchecked(&mut self, error: &std::io::Error) {
        self.unchecked = self.reasons.is_empty();
        self.reasons.push(format!(
            "HDR10+ check failed: could not read the whole file ({error})"
        ));
    }

    fn is_empty(&self) -> bool {
        self.reasons.is_empty()
    }

    /// Replace mode: why the file was not converted.
    fn not_converted_message(&self, file_name: &str) -> String {
        if self.unchecked {
            return format!(
                "  WARNING: {file_name}: Not converted, original kept: {} (for a converted copy, use output mode Folder or Beside)",
                self.reasons.join("; "),
            );
        }
        format!(
            "  WARNING: {file_name}: Not converted, original kept: {} (for a copy without all of its Dolby Vision, use output mode Folder or Beside)",
            self.reasons.join("; "),
        )
    }

    /// The output was written elsewhere; `delete_source` was asked for.
    fn kept_message(&self, file_name: &str, output: &str, delete_source: bool) -> String {
        let without = if self.unchecked {
            "output may lack HDR10+"
        } else {
            "output without all of its Dolby Vision"
        };
        format!(
            "  WARNING: {file_name}: Original kept{}: {} ({without}: {output})",
            if delete_source { ", not deleted" } else { "" },
            self.reasons.join("; "),
        )
    }
}

/// The row message for a source kept because its output is not known to be
/// whole.
fn incomplete_message(file_name: &str, why: &str, output: &std::path::Path) -> String {
    format!(
        "  WARNING: {file_name}: Original kept, {why}\n  {file_name}: New file saved as {}",
        output.display()
    )
}

/// The reason for an original kept because its copy would not be clean.
fn kept_by_choice_message(
    file_name: &str,
    settings: &BatchSettings,
    output: &std::path::Path,
) -> String {
    let why = settings
        .fault
        .as_ref()
        .map(|fault| fault.phrase("the copy"));
    format!(
        "  {file_name}: Original kept, {}\n  {file_name}: New file saved as {}",
        why.unwrap_or_default(),
        output.display()
    )
}

/// Replace mode with metadata lost: say so and mark the row.
fn refuse_replace(
    idx: usize,
    queue: &mut [QueueItem],
    loss: &MetadataLoss,
    log_writer: &mut Option<std::io::BufWriter<std::fs::File>>,
    write_log: &(dyn Fn(&mut Option<std::io::BufWriter<std::fs::File>>, &str) + Send + Sync),
    sink: &dyn EventSink,
) {
    let msg = loss.not_converted_message(&queue[idx].file_name);
    sink.log(&msg);
    write_log(log_writer, &msg);
    queue[idx].status = QueueItemStatus::NotConverted;
    sink.queue_item_updated(idx, "NotConverted");
}

/// Leave a Dolby Vision file as it is because a copy of it would not do.
fn refuse_copy(
    idx: usize,
    queue: &mut [QueueItem],
    why: &str,
    log_writer: &mut Option<std::io::BufWriter<std::fs::File>>,
    write_log: &(dyn Fn(&mut Option<std::io::BufWriter<std::fs::File>>, &str) + Send + Sync),
    sink: &dyn EventSink,
) {
    let msg = format!(
        "  WARNING: {}: Not converted, original kept: {why}",
        queue[idx].file_name
    );
    sink.log(&msg);
    write_log(log_writer, &msg);
    queue[idx].status = QueueItemStatus::NotConverted;
    sink.queue_item_updated(idx, "NotConverted");
}

/// A copy keeps a header's label only in its own header, so it is written there.
fn label_copy_args(probe: &crate::probe::ProbeResult) -> Vec<String> {
    if probe.label.from_header || probe.label.false_rgb {
        probe.label.options()
    } else {
        Vec::new()
    }
}

/// Decoded pictures carry no label their stream does not state, so a
/// header's is put on them ahead of every other filter.
fn label_pictures(args: &mut Vec<String>, probe: &crate::probe::ProbeResult) {
    let mut label = probe.label.clone();
    // `convert_rgb` states the matrix. A tonemap reads the source's.
    if label.yuv_matrix().is_some() && !tonemaps(args) {
        label.matrix = None;
    }
    let filter = label
        .filter()
        .filter(|_| label.from_header || label.false_rgb);
    let Some(filter) = filter else {
        return;
    };
    match args.iter().position(|a| a == "-vf") {
        Some(at) => args[at + 1] = format!("{filter},{}", args[at + 1]),
        // Ahead of the output, which is last.
        None => {
            let at = args.len() - 1;
            args.splice(at..at, ["-vf".to_string(), filter]);
        }
    }
}

fn tonemaps(args: &[String]) -> bool {
    args.iter().any(|a| a.contains("zscale"))
}

/// Converts RGB pictures to YUV by a stated matrix, which the output states
/// too. ffmpeg would use BT.601 at any size and, on 8.1, could label the result
/// RGB. It goes ahead of every other filter; 4:4:4 mixes no lines, so the
/// fields of interlaced pictures stay apart.
fn convert_rgb(args: &mut Vec<String>, probe: &crate::probe::ProbeResult) {
    let Some(matrix) = probe.label.yuv_matrix().filter(|_| !tonemaps(args)) else {
        return;
    };
    let after = |flag: &str| args.iter().position(|a| a == flag).map(|at| at + 1);
    let ten = after("-pix_fmt").is_some_and(|at| args[at].contains("10"));
    let format = if ten { "yuv444p10le" } else { "yuv444p" };
    // The scale filter calls BT.2020 `bt2020`.
    let scaler = if matrix == "bt2020nc" {
        "bt2020"
    } else {
        matrix
    };
    let convert = format!(
        "scale=out_color_matrix={scaler}:out_range=tv,format={format},\
         setparams=colorspace={matrix}:range=tv"
    );
    match after("-vf") {
        Some(at) => args[at] = format!("{convert},{}", args[at]),
        None => insert_before_output(args, &["-vf".to_string(), convert]),
    }
    let stated = ["-colorspace", matrix, "-color_range", "tv"].map(String::from);
    insert_before_output(args, &stated);
}

/// The options that label a VAAPI encode of pictures decoded on the card, which
/// ffmpeg 6.1 left unlabelled. A Dolby Vision file that states no label is given
/// the one its compatibility id means.
fn vaapi_colour_args(probe: &crate::probe::ProbeResult, is_dovi_tier1: bool) -> Vec<String> {
    let mut label = probe.label.clone();
    if is_dovi_tier1 {
        // A packaged standard range base is BT.709, any other PQ or HLG.
        let (primaries, transfer, matrix) = match probe.dovi_bl_compat_id {
            Some(2) => ("bt709", "bt709", "bt709"),
            Some(4) => ("bt2020", "arib-std-b67", "bt2020nc"),
            _ => ("bt2020", "smpte2084", "bt2020nc"),
        };
        label.primaries.get_or_insert_with(|| primaries.into());
        label.transfer.get_or_insert_with(|| transfer.into());
        label.matrix.get_or_insert_with(|| matrix.into());
    }
    let mut args = label.options();
    args.extend(["-color_range".into(), "tv".into()]);
    args
}

/// Matroska refuses the `dvh1` and `dvhe` tags a Dolby Vision stream copied
/// from MP4 brings with it, and stores no tag itself.
fn mkv_dovi_tag_args(ext: &str, dovi_hevc_copy: bool) -> Vec<String> {
    if dovi_hevc_copy && ext == "mkv" {
        vec!["-tag:v".into(), "hvc1".into()]
    } else {
        Vec::new()
    }
}

/// Fail a file that the forced encoder cannot take, for the reason `why`, as
/// `--fallback no` allows no other encoder.
fn refuse_software(
    idx: usize,
    queue: &mut [QueueItem],
    why: &str,
    log_writer: &mut Option<std::io::BufWriter<std::fs::File>>,
    write_log: &(dyn Fn(&mut Option<std::io::BufWriter<std::fs::File>>, &str) + Send + Sync),
    sink: &dyn EventSink,
) -> EncodeFileResult {
    let msg = format!(
        "  ERROR: {}: Not converted: {why}, and --fallback no does not allow another encoder",
        queue[idx].file_name
    );
    sink.log(&msg);
    write_log(log_writer, &msg);
    queue[idx].status = QueueItemStatus::Failed;
    sink.queue_item_updated(idx, "Failed");
    EncodeFileResult::Failed
}

/// Result of encoding a single file, returned by `encode_single_file`.
/// The caller accumulates counters and decides whether to break the outer loop.
enum EncodeFileResult {
    /// Encode completed successfully.
    Done,
    /// Encode failed (ffmpeg error, missing output, etc.).
    Failed,
    /// File was skipped (output exists and user chose to skip).
    Skipped,
    /// User cancelled this file only (cancel-current).
    CancelledCurrent,
    /// User cancelled the entire batch (cancel-all / break 'outer).
    CancelledAll,
}

/// A work unit in the wave-aware encode loop: either a single local file
/// or a wave of remote files to stage together.
struct WaveWork {
    indices: Vec<usize>,
    /// Staging directory for this wave (None = local, no staging)
    staging_dir: Option<std::path::PathBuf>,
    total_stage_bytes: u64,
    wave_number: u32, // 0 for local items
    total_waves: u32,
}

fn cannot_write_message(name: &str, dir: &std::path::Path, e: &std::io::Error) -> String {
    // A bare file name has an empty folder: the working directory.
    let dir = match std::path::absolute(dir.join(".")) {
        Ok(full) => full.components().collect(),
        Err(_) => dir.to_path_buf(),
    };
    format!(
        "  ERROR: {name}: Not converted: cannot write to {} ({e}). \
         Check that you can save files in that folder.",
        dir.display()
    )
}

/// Move the Dolby Vision MP4 over the HDR10 encode. A failed rename leaves
/// that encode in place, and so does a picture order that could not be
/// matched to the Dolby Vision data. Returns the line that says what happened:
/// `preserved` once the package is in place.
#[cfg(feature = "dovi")]
fn swap_in_dv_output(
    dv_staging: &std::path::Path,
    temp_output_file: &std::path::Path,
    order_unverified: bool,
    preserved: &str,
    loss: &mut MetadataLoss,
) -> Result<String, String> {
    if order_unverified {
        loss.dovi("Dolby Vision frame order unverified");
        let _ = std::fs::remove_file(dv_staging);
        return Err("DV: Picture order unverified - output has HDR10 only".into());
    }
    if let Err(e) = crate::output_install::install(dv_staging, temp_output_file) {
        loss.dovi(format!("Dolby Vision output could not be renamed ({e})"));
        let _ = std::fs::remove_file(dv_staging);
        return Err(format!(
            "WARNING: Could not rename DV output: {e} - output has HDR10 only"
        ));
    }
    Ok(preserved.to_string())
}

/// Post-encode processing: DV/HDR10+ metadata injection, size check, MKV tag
/// patching, and source replacement/deletion.
///
/// Returns `true` if the file was completed successfully, `false` otherwise,
/// with the queue item marked as `Failed`, `OriginalKept` or `Cancelled`.
#[allow(clippy::too_many_arguments)]
async fn handle_post_encode(
    idx: usize,
    queue: &mut [QueueItem],
    decision: &EncodeDecision,
    temp_output_file: &std::path::Path,
    output_file: &std::path::Path,
    output_str: &str,
    final_output_str: &str,
    ext: &str,
    item_full_path: &str,
    is_image_source: bool,
    is_replace_mode: bool,
    // The wave loop copies this output to its destination afterwards.
    deliver_later: bool,
    input_staged: bool,
    dest_existed: bool,
    item_duration_secs: f64,
    final_frame_count: Option<u64>,
    // The source's path before staging.
    source_path: &str,
    // Set when the animated WebP pipeline produced the output.
    webp: Option<Option<String>>,
    // The user chose a codec that drops the interlacing.
    may_lose_fields: bool,
    // The encode converts HDR to standard range.
    tonemaps: bool,
    // The encode was to keep every picture's time.
    keeps_times: bool,
    batch_control: &dyn BatchControl,
    #[cfg(feature = "dovi")] extracted_rpus: &Option<dovi_pipeline::ExtractedRpus>,
    #[cfg(not(feature = "dovi"))] _extracted_rpus: &Option<()>,
    #[cfg(feature = "dovi")] extracted_hdr10plus: &Option<hdr10plus_pipeline::ExtractedHdr10Plus>,
    #[cfg(not(feature = "dovi"))] _extracted_hdr10plus: &Option<()>,
    settings: &BatchSettings,
    audio_strategy: &AudioStrategy,
    // Filled with whatever the DV and HDR10+ steps here fail to keep.
    loss: &mut MetadataLoss,
    log_writer: &mut Option<std::io::BufWriter<std::fs::File>>,
    write_log: &(dyn Fn(&mut Option<std::io::BufWriter<std::fs::File>>, &str) + Send + Sync),
    sink: &dyn EventSink,
) -> bool {
    // Whether the output is MP4Box's Dolby Vision package.
    #[cfg_attr(not(feature = "dovi"), allow(unused_mut))]
    let mut packaged = false;
    // Whether the HDR10+ step's rebuilt file is the output.
    #[cfg_attr(not(feature = "dovi"), allow(unused_mut))]
    let mut injected = false;
    // ── Post-encode: DV RPU injection + MP4Box packaging (Tier 1) ──
    #[cfg(feature = "dovi")]
    if let Some(ref rpus) = extracted_rpus {
        if temp_output_file.exists() {
            // Stage DV output to a separate temp file so the downstream
            // logic (size check, replace rename) works unchanged.
            let dv_staging = temp_output_file.with_extension("histv-dv.mp4");

            let step = dovi_pipeline::inject_and_package(
                temp_output_file,
                temp_output_file, // audio source: use encoded audio, not original
                &dv_staging,
                rpus,
                sink,
            );
            match crate::suspend::scope(batch_control, step).await {
                Ok(result) if result.success => {
                    let swapped = swap_in_dv_output(
                        &dv_staging,
                        temp_output_file,
                        result.order_unverified,
                        &result.message,
                        loss,
                    );
                    packaged = swapped.is_ok();
                    let line = format!("  {}", swapped.unwrap_or_else(|line| line));
                    sink.log(&line);
                    write_log(log_writer, &line);
                }
                Ok(result) => {
                    // MP4Box failed — fall through with original encode (HDR10 fallback)
                    sink.log(&format!("  {}", result.message));
                    write_log(log_writer, &format!("  {}", result.message));
                    loss.dovi(result.message.trim_end_matches(" - falling back to HDR10"));
                    let _ = std::fs::remove_file(&dv_staging);
                }
                Err(e) => {
                    sink.log(&format!(
                        "  DV injection failed: {e} - output has HDR10 only"
                    ));
                    write_log(log_writer, &format!("  DV injection failed: {e}"));
                    loss.dovi(format!("Dolby Vision injection failed ({e})"));
                    let _ = std::fs::remove_file(&dv_staging);
                }
            }
        }
    }

    // ── Post-encode: HDR10+ metadata injection (Tier 2) ──────
    #[cfg(feature = "dovi")]
    if let Some(ref meta) = extracted_hdr10plus {
        if temp_output_file.exists() {
            let injected_output = temp_output_file.with_extension(format!("hdr10p.{}", ext));

            let step = hdr10plus_pipeline::inject_hdr10plus(
                temp_output_file,
                &injected_output,
                meta,
                sink,
            );
            match crate::suspend::scope(batch_control, step).await {
                Ok(result) if result.success => {
                    sink.log(&format!("  {}", result.message));
                    write_log(log_writer, &format!("  {}", result.message));
                    // Replace the encoded file with the injected version
                    if injected_output.exists() {
                        match crate::output_install::install(&injected_output, temp_output_file) {
                            Ok(()) => injected = true,
                            Err(e) => {
                                sink.log(&format!(
                                    "  WARNING: Could not rename injected file: {e}"
                                ));
                                let _ = std::fs::remove_file(&injected_output);
                            }
                        }
                    } else {
                        sink.log("  WARNING: HDR10+ injection produced no file");
                    }
                }
                Ok(result) => {
                    sink.log(&format!("  {}", result.message));
                    write_log(log_writer, &format!("  {}", result.message));
                    let _ = std::fs::remove_file(&injected_output);
                }
                Err(e) => {
                    sink.log(&format!(
                        "  HDR10+ injection failed: {e} - output has static HDR10 only"
                    ));
                    write_log(log_writer, &format!("  HDR10+ injection failed: {e}"));
                    let _ = std::fs::remove_file(&injected_output);
                }
            }
        }
    }

    // A cancel during either step leaves no output, and is not a lost feature.
    if batch_control.should_cancel_current() || batch_control.should_cancel_all() {
        let _ = std::fs::remove_file(temp_output_file);
        queue[idx].status = QueueItemStatus::Cancelled;
        sink.queue_item_updated(idx, "Cancelled");
        return false;
    }

    // Replace mode never swaps a source for an output that lacks its
    // metadata; the source stays as it is.
    if is_replace_mode && !loss.is_empty() && temp_output_file.exists() {
        let _ = std::fs::remove_file(temp_output_file);
        refuse_replace(idx, queue, loss, log_writer, write_log, sink);
        return false;
    }

    // Post-encode size check
    // In replace mode, ffmpeg wrote to temp_output_file; in other modes temp == final.
    // Skip for Copy decisions: the output is just a remux of the source, so
    // a "remux source instead" fallback would produce the same file again.
    let is_copy = matches!(decision, EncodeDecision::Copy);
    // Whether the output's video is the source's own stream.
    let mut copied = is_copy;
    // Why a larger encode is the file saved, said once it has passed the checks.
    let mut saved_larger = None;
    if temp_output_file.exists() {
        let src_size = std::fs::metadata(item_full_path)
            .map(|m| m.len())
            .unwrap_or(0);
        let dst_size = std::fs::metadata(temp_output_file)
            .map(|m| m.len())
            .unwrap_or(0);

        // Container overhead deadband: MP4 moov atoms store per-frame index
        // entries (~16 bytes each for stsz + stco + ctts) plus audio sample
        // tables (~500 bytes/sec per stream). Outputs that exceed the source
        // by less than this + 20% margin are within expected container
        // overhead and should not trigger the remux fallback.
        let fps = queue[idx].probe.video_fps.max(1.0);
        let num_audio = queue[idx].probe.audio_streams.len() as f64;
        let video_overhead = item_duration_secs * fps * 16.0;
        let audio_overhead = item_duration_secs * 500.0 * num_audio;
        let deadband = ((video_overhead + audio_overhead + 10_240.0) * 1.2) as u64;

        // Compatibility mode never puts back video it would not itself write.
        let keeps_source_video = !settings.compatibility_mode
            || crate::probe::is_compat_video(std::path::Path::new(item_full_path));
        let mut remux = dst_size > src_size + deadband
            && src_size > 0
            && !is_image_source
            && !is_copy
            && keeps_source_video
            && !settings.avoids_fault();
        // Nor a copy with a fault where the original then goes.
        if remux && settings.removes_originals() {
            let path = std::path::Path::new(item_full_path);
            let found = crate::copy_faults::of(path, ext).await;
            let fault = found.unwrap_or_else(|why| Some(CopyFault::Unread(why)));
            if let Some(fault) = fault {
                let name = &queue[idx].file_name;
                let why = fault.phrase("a copy");
                saved_larger = Some(format!("  {name}: Larger encode saved, {why}"));
                remux = false;
            }
        }
        if remux {
            // The MP4 was for the encode. A copy of a Dolby Vision file goes
            // in the container asked for, or the file is left as it is.
            if queue[idx].probe.dovi_profile.is_some()
                && ext != resolve_container(item_full_path, &settings.output_container, false)
            {
                let _ = std::fs::remove_file(temp_output_file);
                refuse_copy(
                    idx,
                    queue,
                    "the encode was larger than the source, and only an encode needs MP4 for Dolby Vision",
                    log_writer,
                    write_log,
                    sink,
                );
                return false;
            }
            sink.log(&format!(
                "  WARNING: Output ({:.1}MB) larger than source ({:.1}MB) - remuxing source instead",
                dst_size as f64 / 1_000_000.0, src_size as f64 / 1_000_000.0,
            ));
            write_log(log_writer, "  Output larger than source - remuxing");
            copied = true;
            let _ = std::fs::remove_file(temp_output_file);

            // Remux with audio-strategy-aware stream mapping: use the same
            // audio strategy as the main encode path so compat mode re-encodes
            // incompatible audio (e.g. DTS/TrueHD → AAC for MP4).
            let (audio_map, audio_codec) = build_audio_args_from_probe(
                &queue[idx].probe.audio_streams,
                audio_strategy,
                ext,
                sink,
            );

            let mut remux_args: Vec<String> = vec!["-y".into()];
            remux_args.extend(crate::late_tracks::input_args(std::path::Path::new(
                item_full_path,
            )));
            remux_args.extend([
                "-i".into(),
                item_full_path.into(),
                "-map".into(),
                // Not cover images, which are added afterwards.
                "0:V".into(),
            ]);
            remux_args.extend(audio_map);

            if ext == "mp4" {
                // MP4: convert text subs to mov_text. Picture subtitles are
                // left out below.
                remux_args.extend([
                    "-map".into(),
                    "0:s?".into(),
                    "-c:v".into(),
                    "copy".into(),
                    "-c:s".into(),
                    "mov_text".into(),
                ]);
            } else {
                remux_args.extend([
                    "-map".into(),
                    "0:s?".into(),
                    "-c:v".into(),
                    "copy".into(),
                    "-c:s".into(),
                    "copy".into(),
                    // Keep the flags as in the source; ffmpeg would mark the
                    // first subtitle track "default" when none is.
                    "-disposition:s:0".into(),
                    "+0".into(),
                    // Attached files, such as the fonts subtitles use.
                    "-map".into(),
                    "0:t?".into(),
                    "-c:t".into(),
                    "copy".into(),
                ]);
            }
            remux_args.extend(audio_codec);
            if ext == "mp4" {
                // movenc drops the DV record and the 3D boxes otherwise.
                remux_args.extend(["-strict".into(), "unofficial".into()]);
            }
            remux_args.extend(label_copy_args(&queue[idx].probe));
            remux_args.extend(mkv_dovi_tag_args(
                ext,
                queue[idx].probe.dovi_profile.is_some() && queue[idx].probe.video_codec == "hevc",
            ));
            remux_args.extend(tag_args(item_full_path, ext).await);
            remux_args.push(output_str.into());
            keep_picture_times(&mut remux_args, item_full_path).await;
            if ext == "mp4" {
                if let Ok(pictures) = crate::subtitles::picture_tracks(
                    std::path::Path::new(item_full_path),
                    batch_control,
                )
                .await
                {
                    crate::subtitles::leave_out(&mut remux_args, &pictures);
                }
            }

            let remux_refs: Vec<&str> = remux_args.iter().map(|s| s.as_str()).collect();
            let remux_output = ffbin::ffmpeg_command()
                .args(&remux_refs)
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::piped())
                .spawn();
            let remux_status = match remux_output {
                Ok(child) => {
                    match crate::suspend::output_unless_cancelled(child, batch_control).await {
                        Some(output) => output.ok(),
                        None => {
                            let _ = std::fs::remove_file(temp_output_file);
                            queue[idx].status = QueueItemStatus::Cancelled;
                            sink.queue_item_updated(idx, "Cancelled");
                            return false;
                        }
                    }
                }
                Err(_) => None,
            };

            match remux_status {
                Some(ref o) if o.status.success() => {
                    sink.log(&format!(
                        "  Remuxed source to {} → {}",
                        ext.to_uppercase(),
                        final_output_str
                    ));
                    write_log(log_writer, &format!("  Remuxed to {}", ext.to_uppercase()));
                }
                _ => {
                    if let Some(ref o) = remux_status {
                        let stderr = String::from_utf8_lossy(&o.stderr);
                        sink.log(&format!("  Remux stderr: {stderr}"));
                        write_log(log_writer, &format!("  Remux stderr: {stderr}"));
                    }
                    sink.log("  ERROR: Remux failed");
                    write_log(log_writer, "  ERROR: Remux failed");
                    if temp_output_file.exists() {
                        let _ = std::fs::remove_file(temp_output_file);
                    }
                    queue[idx].status = QueueItemStatus::Failed;
                    sink.queue_item_updated(idx, "Failed");
                    return false;
                }
            }
        }

        // MP4 cuts a subtitle line short when the next starts over it.
        // Such lines are rewritten as one; the check below confirms it.
        if ext == "mp4" && !is_image_source {
            if let Err(e) = crate::subtitles::merge_overlaps(
                std::path::Path::new(item_full_path),
                temp_output_file,
                batch_control,
            )
            .await
            {
                let msg = format!("  WARNING: Could not merge overlapping subtitle lines: {e}");
                sink.log(&msg);
                write_log(log_writer, &msg);
            }
        }

        // Cover images are added to the finished encode, and a late first
        // chapter is put back. A remux in place of a larger encode is no
        // longer the package.
        let packaged = packaged && !copied;
        #[cfg(feature = "dovi")]
        if packaged {
            if let Err(e) = dovi_pipeline::carry_cover_and_chapters(
                std::path::Path::new(item_full_path),
                temp_output_file,
                batch_control,
            )
            .await
            {
                let msg = format!("  WARNING: Could not add the cover image and chapters: {e}");
                sink.log(&msg);
                write_log(log_writer, &msg);
            }
        }
        if !is_image_source && !packaged {
            if let Err(e) = crate::covers::carry(
                std::path::Path::new(item_full_path),
                temp_output_file,
                batch_control,
            )
            .await
            {
                let msg = format!("  WARNING: Could not add the cover image: {e}");
                sink.log(&msg);
                write_log(log_writer, &msg);
            }
        }
        // MP4 moves a late first chapter to zero.
        if ext == "mp4" && !is_image_source && !packaged {
            if let Err(e) = crate::chapters::fill_start(
                std::path::Path::new(item_full_path),
                temp_output_file,
                batch_control,
            )
            .await
            {
                let msg = format!("  WARNING: Could not keep where the first chapter starts: {e}");
                sink.log(&msg);
                write_log(log_writer, &msg);
            }
        }
        // Before the default flags, which an MP4Box pass would set again.
        let forced_lost = if is_image_source || queue[idx].probe.subtitle_stream_count == 0 {
            None
        } else {
            crate::subtitles::keep_forced(
                std::path::Path::new(item_full_path),
                temp_output_file,
                batch_control,
            )
            .await
            .err()
        };
        if let Some(why) = &forced_lost {
            let msg = format!("  WARNING: {why}");
            sink.log(&msg);
            write_log(log_writer, &msg);
        }
        // ffmpeg marks the first subtitle track of an MP4 as default when
        // none is. Undone last, as any later pass would set it again.
        if ext == "mp4" && !is_image_source && queue[idx].probe.dovi_profile.is_none() {
            if let Err(e) = crate::subtitles::keep_defaults(
                std::path::Path::new(item_full_path),
                temp_output_file,
                batch_control,
            )
            .await
            {
                let msg = format!("  WARNING: Could not clear the default subtitle flag: {e}");
                sink.log(&msg);
                write_log(log_writer, &msg);
            }
        }
        let dst_size = std::fs::metadata(temp_output_file)
            .map(|m| m.len())
            .unwrap_or(0);

        let source_probe = &queue[idx].probe;
        if !source_probe.orientation.is_upright() {
            let shown = crate::probe::read_layout(temp_output_file)
                .await
                .is_some_and(|out| shows_as_source(source_probe, out, copied));
            if !shown {
                let msg = "  ERROR: Not converted, original kept: the output would not be \
                           rotated or mirrored as the source is";
                sink.log(msg);
                write_log(log_writer, msg);
                let _ = std::fs::remove_file(temp_output_file);
                queue[idx].status = QueueItemStatus::Failed;
                sink.queue_item_updated(idx, "Failed");
                return false;
            }
        }

        if let Some(profile) = queue[idx].probe.dovi_profile.filter(|_| copied) {
            let record = (Some(profile), queue[idx].probe.dovi_bl_compat_id);
            if crate::probe::dovi_record_of(temp_output_file).await != record {
                let _ = std::fs::remove_file(temp_output_file);
                let why = format!(
                    "the copy would lose its Dolby Vision record, which this ffmpeg did not write into {}",
                    ext.to_uppercase()
                );
                refuse_copy(idx, queue, &why, log_writer, write_log, sink);
                return false;
            }
        }

        // Patch stale MKV stream statistics tags with the actual values.
        // Only needed for MKV encodes (not copies, not MP4). Source muxers
        // write BPS/NUMBER_OF_BYTES/DURATION tags that ffmpeg copies
        // verbatim; after re-encoding these are wrong and mislead
        // subsequent probes.
        if ext == "mkv" && !matches!(decision, EncodeDecision::Copy) {
            let audio_total_bps: u64 = queue[idx]
                .probe
                .audio_streams
                .iter()
                .map(|s| s.bitrate_kbps as u64 * 1000)
                .sum();

            let frames = final_frame_count.filter(|&f| f > 0);

            match crate::mkv_tags::lightweight_repair(
                temp_output_file,
                dst_size,
                item_duration_secs,
                audio_total_bps,
                frames,
                false,
            ) {
                Ok((n, bps)) if n > 0 => {
                    let mbps = bps as f64 / 1_000_000.0;
                    sink.log(&format!(
                        "  Updated {} MKV tag{} (video: {:.2}Mbps)",
                        n,
                        if n == 1 { "" } else { "s" },
                        mbps
                    ));
                }
                Ok(_) => {
                    sink.log("  No MKV statistics tags to update");
                }
                Err(e) => {
                    sink.log(&format!("  WARNING: Could not update MKV tags: {e}"));
                }
            }
        }

        // The last step before the source can be removed or written over.
        let delete_source = settings.deletes() && batch_control.delete_source_allowed();
        let removes_source = is_replace_mode || (delete_source && loss.is_empty() && !input_staged);
        let incomplete = if removes_source {
            let msg = format!("  Checking the output against {}", queue[idx].file_name);
            sink.log(&msg);
            let size = |p: &str| std::fs::metadata(p).map(|m| m.len()).ok();
            if input_staged && size(source_path) != size(item_full_path) {
                Some("the staged copy and the original differ in size".to_string())
            } else if let Some(why) = forced_lost {
                Some(why)
            } else if queue[idx].probe.label.unread {
                Some("the colour label could not be read when the file was added".to_string())
            } else {
                let encoded_audio: Vec<usize> = queue[idx]
                    .probe
                    .audio_streams
                    .iter()
                    .filter(|s| !copies_audio(s, audio_strategy, ext))
                    .map(|s| s.index as usize)
                    .collect();
                crate::completeness::verify(
                    &crate::completeness::Check {
                        source: std::path::Path::new(item_full_path),
                        output: temp_output_file,
                        threads: settings.threads,
                        low_priority: settings.low_priority,
                        tonemapped: tonemaps && !copied,
                        may_lose_fields,
                        shows_hidden: settings.shows_hidden(),
                        encoded_video: !copied,
                        keeps_times: keeps_times && !copied,
                        rebuilt: (packaged || injected) && !copied,
                        encoded_audio: &encoded_audio,
                        duration_secs: item_duration_secs,
                        webp: webp
                            .as_ref()
                            .map(|damaged| crate::completeness::WebpDecode {
                                damaged: damaged.as_deref(),
                                duration_secs: item_duration_secs,
                            }),
                    },
                    batch_control,
                    sink,
                )
                .await
                .err()
            }
        } else if webp.is_none() {
            // Nothing is at stake for the original, but a picture of the
            // wrong size is still not a finished file.
            crate::completeness::wrong_picture_size(
                std::path::Path::new(item_full_path),
                temp_output_file,
                matches!(
                    queue[idx].probe.video_codec.as_str(),
                    "gif" | "apng" | "mjpeg" | "webp"
                ),
                batch_control,
            )
            .await
        } else {
            None
        };
        // A check the user stopped says nothing about the output.
        let cancelled = batch_control.should_cancel_current() || batch_control.should_cancel_all();
        if incomplete.is_some() && cancelled {
            let _ = std::fs::remove_file(temp_output_file);
            queue[idx].status = QueueItemStatus::Cancelled;
            sink.queue_item_updated(idx, "Cancelled");
            return false;
        }
        // A staged output is delivered under another name by the wave loop.
        if deliver_later {
            loss.incomplete = incomplete;
        } else if let Some(why) = incomplete {
            let kept_at = if is_replace_mode || output_file.exists() {
                crate::output_install::unverified_path(output_file)
            } else {
                output_file.to_path_buf()
            };
            let kept_at = match crate::output_install::check_still_absent(&kept_at, false)
                .and_then(|()| crate::output_install::install(temp_output_file, &kept_at))
            {
                Ok(()) => kept_at,
                Err(e) => {
                    sink.log(&format!("  WARNING: Could not rename the output: {e}"));
                    temp_output_file.to_path_buf()
                }
            };
            let msg = incomplete_message(&queue[idx].file_name, &why, &kept_at);
            for line in msg.lines() {
                sink.log(line);
                write_log(log_writer, line);
            }
            queue[idx].status = QueueItemStatus::OriginalKept;
            sink.queue_item_updated(idx, "OriginalKept");
            return false;
        }

        let fail = |queue: &mut [QueueItem],
                    log_writer: &mut Option<std::io::BufWriter<std::fs::File>>,
                    msg: String| {
            sink.log(&msg);
            write_log(log_writer, &msg);
            queue[idx].status = QueueItemStatus::Failed;
            sink.queue_item_updated(idx, "Failed");
            false
        };
        let kept = format!("The encoded file is kept at {}", temp_output_file.display());
        let done = format!(
            "{:.1}MB from {:.1}MB",
            std::fs::metadata(temp_output_file)
                .map(|m| m.len())
                .unwrap_or(0) as f64
                / 1_000_000.0,
            std::fs::metadata(item_full_path)
                .map(|m| m.len())
                .unwrap_or(0) as f64
                / 1_000_000.0,
        );

        if let Err(e) = crate::output_install::check_still_absent(output_file, dest_existed) {
            return fail(queue, log_writer, format!("  ERROR: {e}. {kept}"));
        }

        // Replace mode on the source itself: set the source aside first, so
        // it can be put back if the encode cannot be moved into place.
        let source = std::path::Path::new(item_full_path);
        let backup =
            (is_replace_mode && !deliver_later).then(|| crate::output_install::backup_path(source));
        let backup = backup.filter(|b| match crate::output_install::install(source, b) {
            Ok(_) => true,
            Err(e) => {
                let warn = format!("  WARNING: Could not back up source for replacement: {e}");
                sink.log(&warn);
                write_log(log_writer, &warn);
                false
            }
        });

        if let Err(e) = crate::output_install::install(temp_output_file, output_file) {
            if let Some(ref b) = backup {
                if let Err(re) = crate::output_install::restore_source(b, source) {
                    let msg = format!(
                        "  ERROR: Could not put the source back ({re}). The original is at {}",
                        b.display()
                    );
                    sink.log(&msg);
                    write_log(log_writer, &msg);
                }
            }
            return fail(
                queue,
                log_writer,
                format!(
                    "  ERROR: Could not move the encoded file to {final_output_str}: {e}. {kept}"
                ),
            );
        }

        // A staged output that failed them is delivered and reported later.
        if let Some(msg) = saved_larger.filter(|_| loss.incomplete.is_none()) {
            sink.log(&msg);
            write_log(log_writer, &msg);
        }

        if input_staged && settings.deletes() && !is_replace_mode {
            let msg = "  Source kept: delete source does not remove files copied from a network share for encoding";
            sink.log(msg);
            write_log(log_writer, msg);
        }

        if deliver_later {
            sink.log(&format!(
                "  Encoded ({done}), copying to its destination next"
            ));
            write_log(log_writer, &format!("  Encoded: {done}"));
            return true;
        }

        sink.log(&format!("  Done → {final_output_str} ({done})"));
        write_log(log_writer, &format!("  Done: {done}"));

        if is_replace_mode {
            if let Some(ref b) = backup {
                let _ = std::fs::remove_file(b);
            }
            let msg = if source_was_replaced(source, output_file) {
                format!("  Replaced source → {final_output_str}")
            } else {
                format!("  WARNING: Encoded to {final_output_str}, but the source could not be removed and is still at {item_full_path}")
            };
            sink.log(&msg);
            write_log(log_writer, &msg);
        } else if settings.deletes() && loss.is_empty() && !input_staged && output_file.exists() {
            // Normal delete-source mode. The box is read again: the check
            // above takes a while. Without the check, nothing is deleted.
            if !(delete_source && batch_control.delete_source_allowed()) {
                let msg = "  Source kept: Delete source was unticked";
                sink.log(msg);
                write_log(log_writer, msg);
            } else {
                match std::fs::remove_file(item_full_path) {
                    Ok(_) => {
                        sink.log("  Source file deleted");
                        write_log(log_writer, "  Source deleted");
                    }
                    Err(e) => {
                        let warn = format!("  WARNING: Could not delete source: {e}");
                        sink.log(&warn);
                        write_log(log_writer, &warn);
                    }
                }
            }
        }

        if loss.is_empty() && settings.keeps_original() {
            let msg = kept_by_choice_message(&queue[idx].file_name, settings, output_file);
            for line in msg.lines() {
                sink.log(line);
                write_log(log_writer, line);
            }
            queue[idx].status = QueueItemStatus::OriginalKept;
            sink.queue_item_updated(idx, "OriginalKept");
        } else if loss.is_empty() {
            queue[idx].status = QueueItemStatus::Done;
            sink.queue_item_updated(idx, "Done");
        } else {
            let msg = loss.kept_message(
                &queue[idx].file_name,
                final_output_str,
                settings.delete_source,
            );
            sink.log(&msg);
            write_log(log_writer, &msg);
            queue[idx].status = QueueItemStatus::MetadataLost;
            sink.queue_item_updated(idx, "MetadataLost");
        }
        // A file that could not be checked counts as failed.
        !settings.unread()
    } else {
        sink.log("  ERROR: Output file not found after encode");
        write_log(log_writer, "  ERROR: Output file not found");
        queue[idx].status = QueueItemStatus::Failed;
        sink.queue_item_updated(idx, "Failed");
        false
    }
}

/// After an encode was installed at `output`, true when the source is really
/// gone: removed, or the output now stands at its path.
fn source_was_replaced(source: &std::path::Path, output: &std::path::Path) -> bool {
    !source.exists() || is_same_file(source, output)
}

/// Where `item`'s output ends up, before any staging rewrites its path.
fn destination_path(item: &QueueItem, settings: &BatchSettings) -> std::path::PathBuf {
    let source_dir = std::path::Path::new(&item.full_path)
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let ext = resolve_output_ext(
        &item.full_path,
        &item.probe,
        settings,
        settings.pix_fmt == "p010le",
    );
    let destination = match settings.output_mode.as_str() {
        "replace" => source_dir.to_path_buf(),
        "beside" => source_dir.join("output"),
        _ => std::path::PathBuf::from(&settings.output_folder),
    }
    .join(format!("{}.{}", item.base_name, ext));
    clear_of_source(destination, &item.full_path, settings)
}

/// Where an output goes in Replace mode when it has its source's name and the
/// source stays: beside it, as other kept originals have theirs.
fn clear_of_source(
    destination: std::path::PathBuf,
    source: &str,
    settings: &BatchSettings,
) -> std::path::PathBuf {
    let kept = settings.output_mode == "replace" && settings.keeps_original();
    if kept && may_be_same_file(&destination, std::path::Path::new(source)) {
        crate::output_install::unverified_path(&destination)
    } else {
        destination
    }
}

/// Removes an unfinished encode unless disarmed.
pub(crate) struct RemoveOnDrop(pub(crate) Option<std::path::PathBuf>);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(ref p) = self.0 {
            crate::output_install::remove_unfinished(p);
            // The DV and HDR10+ steps write beside it under these names.
            let ext = p.extension().unwrap_or_default().to_string_lossy();
            for step in ["histv-dv.mp4".to_string(), format!("hdr10p.{ext}")] {
                let _ = std::fs::remove_file(p.with_extension(step));
            }
        }
    }
}

/// How an output is matched against its own source. In Replace mode a match
/// permits writing over it unasked, so it must be certain; otherwise a match
/// protects the source, so doubt counts.
fn own_source_test(replace_mode: bool) -> fn(&std::path::Path, &std::path::Path) -> bool {
    if replace_mode {
        is_same_file
    } else {
        may_be_same_file
    }
}

/// Encode a single file from the queue. Handles field extraction, MKV tag
/// repair, encode decision, DV/HDR10+ metadata extraction, FFmpeg arg
/// assembly, precision mode CRF probe, two-pass or single-pass encode,
/// hardware fallback on failure, and post-encode processing.
#[allow(clippy::too_many_arguments)]
async fn encode_single_file(
    idx: usize,
    queue: &mut [QueueItem],
    settings: &BatchSettings,
    output_dir_override: Option<&std::path::Path>,
    detected_encoders: &[EncoderInfo],
    preserve_hdr: bool,
    cached_ram_gb: u64,
    qi_str: &str,
    qp_str: &str,
    crf_str: &str,
    file_counter: u32,
    total: usize,
    log_writer: &mut Option<std::io::BufWriter<std::fs::File>>,
    write_log: &(dyn Fn(&mut Option<std::io::BufWriter<std::fs::File>>, &str) + Send + Sync),
    sink: &dyn EventSink,
    batch_control: &dyn BatchControl,
    batch_stderr_log: Option<SharedStderrLog>,
    sources: &[String],
    // Outputs that are the only copy of a source this batch removed.
    sole_copies: &[std::path::PathBuf],
    input_staged: bool,
    // Filled with the DV and HDR10+ metadata the output does not keep.
    fallback_accepted: &mut bool,
    loss: &mut MetadataLoss,
) -> EncodeFileResult {
    // Extract read-only data from the queue item. Cloning individual
    // fields avoids a full QueueItem clone (which includes audio_streams
    // Vec, all Strings, and fields unused in the loop body).
    let item_full_path = queue[idx].full_path.clone();
    let item_file_name = queue[idx].file_name.clone();
    let item_base_name = queue[idx].base_name.clone();
    let item_video_codec = queue[idx].probe.video_codec.clone();
    let item_video_width = queue[idx].probe.video_width;
    let item_video_height = queue[idx].probe.video_height;
    // Before anything is decided by the bitrate.
    if let Some(stale) = repair_bitrate(&item_full_path, &mut queue[idx].probe) {
        sink.log(&format!(
            "  Tag repair: {stale:.2}Mbps → {:.2}Mbps",
            queue[idx].probe.video_bitrate_mbps
        ));
    }
    loss.base_stands = dovi_droppable(&queue[idx].probe);
    let item_video_bitrate_mbps = queue[idx].probe.video_bitrate_mbps;
    let item_duration_secs = queue[idx].probe.duration_secs;
    let item_is_hdr = queue[idx].probe.is_hdr;
    // Motion JPEG is video: no still picture is queued.
    let is_image_source = matches!(item_video_codec.as_str(), "gif" | "apng" | "webp");
    let is_animated_webp =
        item_video_codec == "webp" && item_full_path.to_lowercase().ends_with(".webp");

    // HDR10+ can start anywhere, so a file the probe did not flag is read
    // through before anything is decided about it.
    if !is_image_source && !queue[idx].probe.has_hdr10plus {
        sink.batch_status(&format!("[{}/{}] {}", file_counter, total, item_file_name));
        sink.log(&format!("  Checking {item_file_name} for HDR10+"));
        let found =
            crate::probe::scan_for_hdr10plus(std::path::Path::new(&item_full_path), None, || {
                batch_control.should_cancel_current() || batch_control.should_cancel_all()
            })
            .await;
        match found {
            Ok(Some(found)) => queue[idx].probe.has_hdr10plus = found,
            Ok(None) => {
                queue[idx].status = QueueItemStatus::Cancelled;
                sink.queue_item_updated(idx, "Cancelled");
                return if batch_control.should_cancel_all() {
                    EncodeFileResult::CancelledAll
                } else {
                    EncodeFileResult::CancelledCurrent
                };
            }
            Err(e) => loss.hdr10plus_unchecked(&e),
        }
    }

    // Tracks a short look misses are taken into the queue item, so that they
    // are encoded like the rest.
    match crate::late_tracks::find(std::path::Path::new(&item_full_path), batch_control).await {
        Ok(true) => {
            if let Ok(found) = crate::probe::probe_file(&item_full_path, sink).await {
                queue[idx].probe.audio_streams = found.audio_streams;
                queue[idx].probe.subtitle_stream_count = found.subtitle_stream_count;
            }
        }
        Ok(false) => {}
        // The check lists them again before an original is removed.
        Err(why) => sink.log(&format!("  WARNING: Late tracks not looked for: {why}")),
    }

    // ── DV/HDR10+ tier determination (Phase DV) ──────────────
    let item_dovi_profile = queue[idx].probe.dovi_profile;
    let caps = crate::dovi_tools::capabilities();

    // Tier 1: DV source + MP4Box available → full DV preservation
    let is_dovi_tier1 = item_dovi_profile.is_some()
        && caps.can_process_dovi
        && caps.can_package_dovi_mp4
        && preserve_hdr
        && !settings.compatibility_mode;

    // Tier 2: HDR10+ source + crate available → full metadata preservation
    #[cfg(feature = "dovi")]
    let item_dovi_bl_compat_id = queue[idx].probe.dovi_bl_compat_id;
    #[cfg(feature = "dovi")]
    let is_hdr10plus_tier2 = queue[idx].probe.has_hdr10plus
        && caps.can_process_hdr10plus
        && preserve_hdr
        && !settings.compatibility_mode
        && !is_dovi_tier1;

    // Per-file codec/encoder/container resolution (§2.4.0)
    let source_ext = std::path::Path::new(&item_full_path)
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let mut resolved =
        resolve_file_settings(&item_video_codec, &source_ext, settings, detected_encoders);
    // `--fallback no`: a forced encoder is not swapped for another. Why it
    // cannot take this file is kept, and stops it if it has to be encoded.
    let stays =
        |encoder: &str| encoder == settings.video_encoder && batch_control.software_refused();
    let mut unable = None;
    let forced_hardware = settings.video_encoder != "auto"
        && !settings.video_encoder.starts_with("lib")
        && batch_control.software_refused();
    // DV Tier 1 requires HEVC output — the RPU inject pipeline only works with
    // HEVC bitstreams. If the source has an H.264 base layer (DV Profile 8
    // with HDR10 compat), force the codec family to HEVC and re-resolve the
    // encoder name.
    if is_dovi_tier1 {
        resolved.source_family = "hevc".to_string();
    }
    if is_dovi_tier1 && resolved.codec_family != "hevc" {
        resolved.codec_family = "hevc".to_string();
        resolved.encoder_name = detected_encoders
            .iter()
            .filter(|e| e.codec_family == "hevc")
            .max_by_key(|e| e.is_hardware as u8)
            .map(|e| e.name.clone())
            .unwrap_or_else(|| software_fallback("hevc").to_string());
        if !forced_hardware {
            sink.log("  Dolby Vision requires HEVC output - forcing HEVC encoder");
        }
    }
    // AMD VAAPI 10-bit HEVC encoding previously produced visible artifacts
    // (green bar, halos). The green bar is fixable via hevc_metadata BSF
    // crop_bottom; the VUI/profile issues are resolved in ffmpeg >= 6.1.
    // Fall back to libx265 unless HISTV_ALLOW_VAAPI_DV=1 is set, which
    // permits VAAPI for DV tier 1 (for testing the full DV pipeline).
    #[cfg(target_os = "linux")]
    if is_dovi_tier1 && is_vaapi_encoder(&resolved.encoder_name) {
        let allow_vaapi_dv = std::env::var("HISTV_ALLOW_VAAPI_DV")
            .map(|v| v == "1")
            .unwrap_or(false);
        if allow_vaapi_dv {
            sink.log(
                "  Dolby Vision: HISTV_ALLOW_VAAPI_DV=1 - keeping VAAPI encoder for DV (test mode)",
            );
        } else {
            let sw = software_fallback("hevc").to_string();
            if !forced_hardware {
                sink.log(&format!(
                    "  Dolby Vision: VAAPI 10-bit encoding unreliable - falling back to {} (set HISTV_ALLOW_VAAPI_DV=1 to test VAAPI DV)",
                    sw,
                ));
            }
            resolved.encoder_name = sw;
        }
    }
    if forced_hardware && resolved.encoder_name != settings.video_encoder && is_dovi_tier1 {
        let name = &settings.video_encoder;
        unable = Some(if !name.starts_with(&*resolved.codec_family) {
            format!("Dolby Vision requires HEVC output, so {name} is not used")
        } else if is_vaapi_encoder(name) {
            format!("VAAPI 10-bit encoding is unreliable for Dolby Vision, so {name} is not used")
        } else {
            format!("{name} cannot encode Dolby Vision here")
        });
    }
    let item_pix_fmt = queue[idx].probe.pix_fmt.clone();
    // More than 8 bits per sample is kept, except in compatibility mode.
    let keeps_depth = !settings.compatibility_mode
        && !is_image_source
        && crate::probe::is_high_bit_depth(&item_pix_fmt);
    if keeps_depth && resolved.encoder_name.starts_with("h264_") {
        if stays(&resolved.encoder_name) {
            unable = Some(format!(
                "{} writes 8-bit and this source is 10-bit",
                resolved.encoder_name
            ));
        } else {
            sink.log(
                "  10-bit H.264 source: using libx264, as hardware H.264 encoders write 8-bit",
            );
            resolved.encoder_name = software_fallback("h264").to_string();
        }
    }
    // AMD's AV1 encoder codes only some sizes exactly. One that was forced
    // without passing detection is assumed to be such a one.
    if resolved.encoder_name == "av1_vaapi" {
        let pads = detected_encoders
            .iter()
            .find(|e| e.name == "av1_vaapi")
            .is_none_or(|e| e.pads_sizes);
        let (w, h) = shown_size(&queue[idx].probe);
        if pads && !(w.is_multiple_of(64) && h.is_multiple_of(16)) {
            if stays(&resolved.encoder_name) {
                unable = Some(format!("av1_vaapi would pad this {w}x{h} picture"));
            } else {
                sink.log(&format!(
                    "  av1_vaapi would pad this {w}x{h} picture: using libsvtav1"
                ));
                resolved.encoder_name = software_fallback("av1").to_string();
            }
        }
    }
    let copied = copies_video(
        &item_full_path,
        &queue[idx].probe,
        &resolved.source_family,
        settings,
    );
    let encodes = !copied && !is_image_source && !settings.compatibility_mode && !is_dovi_tier1;
    let fields = if copied || is_image_source {
        None
    } else {
        let source = std::path::Path::new(&item_full_path);
        // Interlacing can begin after the opening frames. Where the original
        // goes, every frame is looked at.
        let read = if settings.output_mode == "replace" || settings.delete_source {
            let step = format!("Reading {item_file_name}");
            crate::fidelity::fields_throughout(
                source,
                settings.threads,
                settings.low_priority,
                item_duration_secs,
                &step,
                batch_control,
                sink,
            )
            .await
        } else {
            crate::fidelity::fields(source).await
        };
        if batch_control.should_cancel_current() || batch_control.should_cancel_all() {
            queue[idx].status = QueueItemStatus::Cancelled;
            sink.queue_item_updated(idx, "Cancelled");
            return if batch_control.should_cancel_all() {
                EncodeFileResult::CancelledAll
            } else {
                EncodeFileResult::CancelledCurrent
            };
        }
        match read {
            Ok(fields) => fields,
            // The original stays whatever happens, so encode and say so.
            Err(why) if settings.output_mode != "replace" && !settings.delete_source => {
                sink.log(&format!("  WARNING: {why}. Treated as progressive"));
                None
            }
            Err(why) => {
                refuse_copy(idx, queue, &why, log_writer, write_log, sink);
                return EncodeFileResult::Failed;
            }
        }
    };
    let interlaced = fields.is_some();
    if fields == Some(crate::fidelity::BOTH_ORDERS) {
        let msg =
            "  Interlaced: the field order changes partway, so one order is written throughout";
        sink.log(msg);
        write_log(log_writer, msg);
    }
    // Only libx264 is known to keep interlacing.
    let codec = crate::fidelity::codec_of(&resolved);
    if encodes && interlaced && codec != "H.264" {
        match settings.interlaced.as_str() {
            "keep-codec" => sink.log(&format!(
                "  WARNING: Interlaced: {codec} drops the label that tells players to separate the two pictures in each frame, so moving edges can show comb-shaped lines"
            )),
            "skip" => {
                let msg = "  Skipped (interlaced): left unconverted and unchanged";
                sink.log(msg);
                write_log(log_writer, msg);
                queue[idx].status = QueueItemStatus::Skipped;
                sink.queue_item_updated(idx, "Skipped");
                return EncodeFileResult::Skipped;
            }
            _ => {
                if stays(&resolved.encoder_name) {
                    unable = Some(format!(
                        "{} cannot keep this file interlaced",
                        resolved.encoder_name
                    ));
                } else {
                    sink.log(&format!(
                        "  Interlaced: using H.264, which stays interlaced; the file is larger. {codec} here drops the label that tells players to separate the two pictures in each frame. --interlaced changes this"
                    ));
                    resolved.codec_family = "h264".to_string();
                    resolved.encoder_name = software_fallback("h264").to_string();
                }
            }
        }
    }
    if interlaced && resolved.encoder_name.starts_with("h264_") && !stays(&resolved.encoder_name) {
        sink.log("  Interlaced: using libx264, which keeps it interlaced");
        resolved.encoder_name = software_fallback("h264").to_string();
    }
    let may_lose_fields = interlaced && codec != "H.264" && settings.interlaced == "keep-codec";
    let mut keeps_colour = false;
    if encodes && crate::fidelity::more_colour_than_420(&item_pix_fmt) {
        let share = crate::fidelity::colour_share_lost(&item_pix_fmt);
        let card = !resolved.encoder_name.starts_with("lib");
        if card && settings.full_colour != "preserve" {
            sink.log(&format!(
                "  Extra colour detail: encoding on the GPU for speed, which loses {share} of the colour data"
            ));
        } else if crate::fidelity::codec_of(&resolved) == "AV1" {
            sink.log(&format!(
                "  WARNING: Extra colour detail: AV1 encoding here loses {share} of the colour data"
            ));
        } else if card && stays(&resolved.encoder_name) {
            unable = Some(format!(
                "{} would lose {share} of the colour data",
                resolved.encoder_name
            ));
        } else {
            keeps_colour = true;
            if card {
                sink.log("  Extra colour detail: encoding on the CPU to preserve all colour data, which takes longer than the GPU. --full-colour fast changes this");
                resolved.encoder_name = software_fallback(&resolved.codec_family).to_string();
            }
        }
    }
    // Per-file pixel format and optional tonemap filter (#1, #2).
    // Compatibility mode forces SDR output — H.264 "compat" targets devices
    // that don't support 10-bit/HDR, so tonemap regardless of preserve_hdr.
    // DV Tier 1 always requires 10-bit output — the RPU pipeline only works
    // with Main 10 HEVC, so override regardless of probe's colour-transfer
    // detection (some DV containers omit smpte2084 from container-level metadata).
    let force_sdr = settings.compatibility_mode;
    let (file_pix_fmt, tonemap_filter): (&str, Option<&'static str>) = if is_dovi_tier1 {
        if !item_is_hdr && queue[idx].probe.dovi_bl_compat_id != Some(2) {
            sink.log("  Dolby Vision requires 10-bit output - forcing p010le (source container omitted HDR colour metadata)");
        }
        ("p010le", None)
    } else if item_is_hdr && (!preserve_hdr || force_sdr) {
        // HDR source → SDR: tonemap via zscale + Hable curve
        if keeps_depth {
            ("p010le", Some(TONEMAP_HABLE_10BIT))
        } else {
            ("yuv420p", Some(TONEMAP_HABLE))
        }
    } else if item_is_hdr {
        // HDR source, preserve HDR
        ("p010le", None)
    } else if keeps_depth {
        ("p010le", None)
    } else {
        // SDR source
        ("yuv420p", None)
    };

    let (file_pix_fmt, tonemap_filter) = if keeps_colour {
        let kept = crate::fidelity::keeping_colour(&item_pix_fmt, file_pix_fmt);
        let filter = tonemap_filter.map(|f| {
            let end = f.rfind("format=").map_or(f.len(), |i| i + "format=".len());
            std::borrow::Cow::from(format!("{}{kept}", &f[..end]))
        });
        (kept, filter)
    } else {
        (file_pix_fmt, tonemap_filter.map(std::borrow::Cow::from))
    };

    // libx264 codes interlaced 4:2:0 two line pairs at a time. A source with
    // more colour than that is written as 4:2:2 or 4:4:4, which has no limit.
    if interlaced
        && resolved.encoder_name == "libx264"
        && !shown_size(&queue[idx].probe).1.is_multiple_of(4)
        && !crate::fidelity::more_colour_than_420(file_pix_fmt)
    {
        let why = "interlaced 4:2:0 H.264 needs a height divisible by 4";
        refuse_copy(idx, queue, why, log_writer, write_log, sink);
        return EncodeFileResult::Failed;
    }

    let orientation = queue[idx].probe.orientation;
    let mut file_encoder = resolved.encoder_name.clone();
    let file_codec_family = &resolved.codec_family;
    #[cfg(feature = "dovi")]
    let hdr10plus_wanted = is_hdr10plus_tier2;
    #[cfg(feature = "dovi")]
    let mut is_hdr10plus_tier2 =
        is_hdr10plus_tier2 && !vaapi_hdr10plus_refused(&file_encoder).await;
    // A DV Tier 1 re-encode goes in MP4, where MP4Box sets the DV flags.
    let file_ext =
        resolve_output_ext(&item_full_path, &queue[idx].probe, settings, preserve_hdr).to_string();
    if is_dovi_tier1 && file_ext != resolved.container_ext {
        sink.log("  Dolby Vision requires MP4 container - output set to MP4 for this file");
    }
    let sw_fallback = software_fallback(file_codec_family).to_string();
    let mut is_sw = file_encoder.starts_with("lib");
    let target_codec = file_codec_family.as_str();

    sink.batch_status(&format!("[{}/{}] {}", file_counter, total, item_file_name));

    queue[idx].status = QueueItemStatus::Encoding;
    sink.queue_item_updated(idx, "Encoding");

    let ext = file_ext.as_str();
    let is_replace_mode = settings.replaces();

    // Where the output finally lands: `sources` holds the paths from before
    // staging, so this is never the staged copy of a source.
    let source_dir = std::path::Path::new(&sources[idx])
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."));
    let destination = match settings.output_mode.as_str() {
        "replace" => source_dir.to_path_buf(),
        "beside" => source_dir.join("output"),
        _ => std::path::PathBuf::from(&settings.output_folder),
    }
    .join(format!("{}.{}", item_base_name, ext));
    let destination = clear_of_source(destination, &sources[idx], settings);
    // A staged file encodes into its own local folder, which the wave loop
    // copies to `destination`. ffmpeg always writes to `temp_output_file`;
    // only a finished encode is renamed onto `output_file`.
    let output_file = match output_dir_override {
        Some(d) => d.join(destination.file_name().unwrap_or_default()),
        None => destination.clone(),
    };
    if let Some(out_dir) = output_file.parent() {
        if settings.output_mode == "beside" && !out_dir.exists() {
            if let Err(e) = std::fs::create_dir_all(out_dir) {
                let err_msg = cannot_write_message(&item_file_name, out_dir, &e);
                sink.log(&err_msg);
                write_log(log_writer, &err_msg);
                queue[idx].status = QueueItemStatus::Failed;
                sink.queue_item_updated(idx, "Failed");
                return EncodeFileResult::Failed;
            }
        }
    }
    let temp_output_file = crate::output_install::staged_output_path(&output_file);
    // Plain paths: ffmpeg adds the Windows long-path prefix itself, and a
    // hand-added one breaks UNC, relative and forward-slash paths.
    let output_str = temp_output_file.to_string_lossy().to_string();

    let final_output_str = output_file.to_string_lossy().to_string();

    let log_msg = format!("[{}/{}] {}", file_counter, total, item_file_name);
    sink.log(&log_msg);
    write_log(log_writer, &log_msg);
    if let Some(fault) = &settings.fault {
        let chosen = match fault {
            CopyFault::Unread(_) => None,
            _ => settings.choice.button(),
        };
        let chosen = chosen.map(|b| format!(" ({b})")).unwrap_or_default();
        let msg = format!("  {item_file_name}: {fault}{chosen}");
        sink.log(&msg);
        write_log(log_writer, &msg);
    }
    for stream in &mut queue[idx].probe.audio_streams {
        stream.trimmed = settings.avoids_fault()
            && matches!(&settings.fault, Some(CopyFault::HiddenFootage { sound, .. })
                if sound.contains(&stream.index));
    }

    let decision = encode_decision(
        &item_full_path,
        &queue[idx].probe,
        &resolved.source_family,
        settings,
    );
    if !matches!(decision, EncodeDecision::Copy) && dovi_picture_is_ipt(&queue[idx].probe) {
        refuse_copy(idx, queue, P5_NOT_ENCODED, log_writer, write_log, sink);
        return EncodeFileResult::Failed;
    }

    if tonemap_filter.is_some() {
        sink.log("  HDR → SDR: tonemapping with Hable curve");
    }

    // Never write over a queued source, or the only copy of a removed one,
    // whatever the overwrite answer.
    let own_source =
        own_source_test(is_replace_mode)(&destination, std::path::Path::new(&sources[idx]));
    let over_source = sources.iter().enumerate().any(|(i, source)| {
        // Replace mode replacing its own source is the point of the mode.
        !(is_replace_mode && i == idx)
            && may_be_same_file(&destination, std::path::Path::new(source))
    });
    let over_sole_copy = sole_copies
        .iter()
        .any(|p| may_be_same_file(&destination, p));
    if over_source || over_sole_copy {
        let msg = if over_source {
            format!(
                "  ERROR: The output {} would replace a source file. Choose a different output folder.",
                destination.display()
            )
        } else {
            format!(
                "  ERROR: Not encoded: {} is already the encode of another file in this batch, whose original is gone.",
                destination.display()
            )
        };
        sink.log(&msg);
        write_log(log_writer, &msg);
        queue[idx].status = QueueItemStatus::Failed;
        sink.queue_item_updated(idx, "Failed");
        return EncodeFileResult::Failed;
    }

    // An earlier encode of this file is still waiting to be looked at. Encoding
    // again would only add another beside it.
    if let Some(earlier) = crate::output_install::existing_unverified(&destination) {
        let msg = format!(
            "  WARNING: {item_file_name}: Not re-encoded: an unverified output already exists: {}. \
             Check it, then delete or rename it to encode this file again.",
            earlier.display()
        );
        sink.log(&msg);
        write_log(log_writer, &msg);
        queue[idx].status = QueueItemStatus::UnverifiedExists;
        sink.queue_item_updated(idx, "UnverifiedExists");
        return EncodeFileResult::Skipped;
    }

    // Overwrite check. Replace mode replacing its own source needs no prompt;
    // any other file at the destination does.
    let dest_existed = destination.exists();
    if dest_existed && !(is_replace_mode && own_source) && !batch_control.overwrite_always() {
        let response = batch_control.overwrite_prompt(&destination.to_string_lossy());
        match response.as_str() {
            "no" | "skip" => {
                sink.log("  Skipped (output exists)");
                write_log(log_writer, "  Skipped (output exists)");
                queue[idx].status = QueueItemStatus::Skipped;
                sink.queue_item_updated(idx, "Skipped");
                return EncodeFileResult::Skipped;
            }
            "always" => {
                batch_control.set_overwrite_always();
            }
            "cancel" => {
                return EncodeFileResult::CancelledAll;
            }
            _ => {} // "yes" - proceed
        }
    }
    // A folder that cannot be written would fail every encoder alike. A staged
    // output's folder may not exist yet: its delivery creates it.
    if let Some(dir) = destination.parent() {
        if output_dir_override.is_none() || dir.exists() {
            // Tried under the name ffmpeg is about to write, so a share that
            // refuses deletion is left with no other file.
            let trial = match output_dir_override {
                Some(_) => crate::output_install::staged_output_path(&destination),
                None => temp_output_file.clone(),
            };
            if let Err(e) = std::fs::File::create_new(&trial) {
                let msg = cannot_write_message(&item_file_name, dir, &e);
                sink.log(&msg);
                write_log(log_writer, &msg);
                queue[idx].status = QueueItemStatus::Failed;
                sink.queue_item_updated(idx, "Failed");
                return EncodeFileResult::Failed;
            }
            let _ = std::fs::remove_file(&trial);
        }
    }
    let mut temp_guard = RemoveOnDrop(Some(temp_output_file.clone()));

    if let Some(why) = unable.filter(|_| !matches!(decision, EncodeDecision::Copy)) {
        return refuse_software(idx, queue, &why, log_writer, write_log, sink);
    }

    // A card that passed detection may still not take this file.
    let mut render_node = None;
    if !matches!(decision, EncodeDecision::Copy) && !is_sw {
        let size = shown_size(&queue[idx].probe);
        let nodes = nodes_to_try(&file_encoder);
        match card_for_file(
            ffbin::ffmpeg_command,
            &file_encoder,
            &nodes,
            size,
            file_pix_fmt,
        )
        .await
        {
            CardChoice::Card(node) => render_node = node,
            CardChoice::Software(why) => {
                if stays(&file_encoder) {
                    return refuse_software(idx, queue, &why, log_writer, write_log, sink);
                }
                sink.log(&format!("  {why}: using software"));
                file_encoder = sw_fallback.clone();
                is_sw = true;
                // What a VAAPI encoder could not keep, software can.
                #[cfg(feature = "dovi")]
                {
                    is_hdr10plus_tier2 = hdr10plus_wanted;
                }
            }
        }
    }
    let file_encoder = &file_encoder;

    // ── Pre-encode: DV/HDR10+ metadata extraction ────────────
    // Only extract when actually re-encoding (not copy). Extraction is
    // expensive (demux + full bitstream parse) so we skip it for copies
    // where the original bitstream (and its DV/HDR10+ data) is preserved.
    let is_copy = matches!(decision, EncodeDecision::Copy);

    // ffmpeg 6.1 copies the source's Dolby Vision record to an encode that
    // carries none of its data. Packaging writes its own.
    let drops_dovi = !is_copy && item_dovi_profile.is_some();

    // Metadata this encode cannot keep at all.
    let sdr = !preserve_hdr || settings.compatibility_mode;
    if !is_copy && item_dovi_profile.is_some() && !is_dovi_tier1 {
        loss.dovi(if sdr {
            "Dolby Vision not kept in SDR output"
        } else if !caps.can_process_dovi {
            "Dolby Vision cannot be kept (this build has no Dolby Vision support)"
        } else {
            "Dolby Vision cannot be kept (MP4Box not found)"
        });
    }
    // A copy into MP4 keeps the RPUs and, with -strict unofficial, the
    // configuration record; a profile 5 sample entry comes out wrong.
    if is_copy && ext == "mp4" && item_dovi_profile == Some(5) {
        loss.dovi(P5_ENTRY_LOST);
    }

    #[cfg(feature = "dovi")]
    let extracted_rpus = if is_dovi_tier1 && !is_copy {
        let profile = item_dovi_profile.unwrap();
        sink.log(&format!(
            "  Dolby Vision Profile {} detected - extracting RPU data for preservation",
            profile,
        ));
        let step = dovi_pipeline::extract_rpus(
            std::path::Path::new(&item_full_path),
            profile,
            item_dovi_bl_compat_id,
            sink,
        );
        match crate::suspend::scope(batch_control, step).await {
            Ok(rpus) => {
                if rpus.incomplete {
                    loss.dovi("Dolby Vision RPU extraction incomplete (DV lines in the log)");
                    None
                } else {
                    Some(rpus)
                }
            }
            Err(e) => {
                loss.dovi(format!("Dolby Vision RPU extraction failed ({e})"));
                sink.log(&format!(
                    "  DV extraction failed: {e} - falling back to HDR10"
                ));
                write_log(log_writer, &format!("  DV extraction failed: {e}"));
                None
            }
        }
    } else {
        None
    };
    #[cfg(not(feature = "dovi"))]
    let extracted_rpus: Option<()> = None;

    #[cfg(feature = "dovi")]
    let extracted_hdr10plus = if is_hdr10plus_tier2 && !is_copy {
        sink.log("  HDR10+ detected - extracting dynamic metadata for preservation");
        let step =
            hdr10plus_pipeline::extract_hdr10plus(std::path::Path::new(&item_full_path), sink);
        match crate::suspend::scope(batch_control, step).await {
            Ok(meta) => {
                if meta.encode_failures > 0 || meta.order_unverified {
                    None
                } else {
                    Some(meta)
                }
            }
            Err(e) => {
                sink.log(&format!(
                    "  HDR10+ extraction failed: {e} - falling back to static HDR10"
                ));
                write_log(log_writer, &format!("  HDR10+ extraction failed: {e}"));
                None
            }
        }
    } else {
        None
    };
    #[cfg(not(feature = "dovi"))]
    let extracted_hdr10plus: Option<()> = None;

    if batch_control.should_cancel_current() || batch_control.should_cancel_all() {
        queue[idx].status = QueueItemStatus::Cancelled;
        sink.queue_item_updated(idx, "Cancelled");
        return if batch_control.should_cancel_all() {
            EncodeFileResult::CancelledAll
        } else {
            EncodeFileResult::CancelledCurrent
        };
    }

    // Nothing would be replaced, so do not spend the encode.
    if is_replace_mode && !loss.is_empty() {
        refuse_replace(idx, queue, loss, log_writer, write_log, sink);
        return EncodeFileResult::Failed;
    }

    if !matches!(decision, EncodeDecision::Copy) && !orientation.is_upright() {
        if let Some(why) = cannot_turn(orientation, ffmpeg_major().await) {
            let msg = format!("  ERROR: Not encoded, original kept: {why}");
            sink.log(&msg);
            write_log(log_writer, &msg);
            queue[idx].status = QueueItemStatus::Failed;
            sink.queue_item_updated(idx, "Failed");
            return EncodeFileResult::Failed;
        }
    }

    // Build video args from the decision
    let mut video_args: Vec<String> = if matches!(decision, EncodeDecision::Copy) {
        let mut copy_args: Vec<String> = vec!["-c:v".into(), "copy".into()];
        if ext == "mp4" && item_dovi_profile.is_some() {
            // Keep the source's DV configuration record (movenc drops it otherwise).
            copy_args.extend(["-strict".into(), "unofficial".into()]);
        }
        copy_args.extend(mkv_dovi_tag_args(
            ext,
            item_dovi_profile.is_some() && item_video_codec == "hevc",
        ));
        copy_args.extend(label_copy_args(&queue[idx].probe));
        copy_args
    } else {
        vec!["-c:v".into(), file_encoder.to_string()]
    };
    let mut mode_desc;

    match &decision {
        EncodeDecision::Copy => {
            mode_desc = format!(
                "  Already {} at {:.2}Mbps (at/below target) - copying video",
                codec_name(&item_video_codec),
                item_video_bitrate_mbps
            );
        }
        EncodeDecision::Vbr {
            target_bps,
            peak_bps,
        } => {
            let target_str = target_bps.to_string();
            let peak_str = peak_bps.to_string();
            video_args.extend(vbr_flags(file_encoder, &target_str, &peak_str));
            let peak_mbps = *peak_bps as f64 / 1_000_000.0;
            mode_desc = format!(
                "  Video: {:.2}Mbps [{}] {}x{} - VBR target {}Mbps peak {:.2}Mbps",
                item_video_bitrate_mbps,
                item_video_codec,
                item_video_width,
                item_video_height,
                settings.threshold,
                peak_mbps
            );
        }
        EncodeDecision::Cqp { .. } => {
            video_args.extend(cqp_flags(file_encoder, qi_str, qp_str));
            mode_desc = format!(
                "  Video: {:.2}Mbps [{}] {}x{} - CQP ({}/{})",
                item_video_bitrate_mbps,
                item_video_codec,
                item_video_width,
                item_video_height,
                settings.qp_i,
                settings.qp_p
            );
        }
        EncodeDecision::Crf { crf, .. } => {
            video_args.extend(crf_flags(file_encoder, crf_str, qi_str, qp_str));
            mode_desc = format!(
                "  Video: {:.2}Mbps [{}] {}x{} - CRF {}",
                item_video_bitrate_mbps, item_video_codec, item_video_width, item_video_height, crf
            );
        }
    }

    // ── Precision mode: CRF viability probe + lookahead + maxrate ──
    // Only applies to CRF decisions with software encoders.
    let is_crf_decision = matches!(decision, EncodeDecision::Crf { .. });

    if settings.precision_mode && is_sw && is_crf_decision && !is_image_source {
        // Probe CRF viability with 3 x 10-second samples
        sink.log("  Precision mode: probing CRF viability...");

        let probe_result = probe_crf_viability(
            &CrfProbeConfig {
                input_path: &item_full_path,
                duration_secs: item_duration_secs,
                video_args: &video_args,
                pix_fmt: file_pix_fmt,
                threads: settings.threads,
                low_priority: settings.low_priority,
                stderr_log: batch_stderr_log.clone(),
            },
            sink,
            batch_control,
        )
        .await;

        // Check for cancellation during probe
        if batch_control.should_cancel_all() {
            queue[idx].status = QueueItemStatus::Cancelled;
            sink.queue_item_updated(idx, "Cancelled");
            return EncodeFileResult::CancelledAll;
        }
        if batch_control.should_cancel_current() {
            queue[idx].status = QueueItemStatus::Cancelled;
            sink.queue_item_updated(idx, "Cancelled");
            return EncodeFileResult::CancelledCurrent;
        }

        match probe_result {
            Some(avg_mbps)
                if item_video_bitrate_mbps > 0.0 && avg_mbps > item_video_bitrate_mbps =>
            {
                // CRF would produce a larger file than source - fall back to CQP
                sink.log(&format!(
                    "  Precision mode: CRF estimate {:.2}Mbps exceeds source {:.2}Mbps - falling back to CQP",
                    avg_mbps, item_video_bitrate_mbps
                ));
                write_log(
                    log_writer,
                    &format!(
                        "  Precision: CRF {:.2}Mbps > source {:.2}Mbps - CQP fallback",
                        avg_mbps, item_video_bitrate_mbps
                    ),
                );
                // Rebuild video args as CQP
                video_args = vec!["-c:v".into(), file_encoder.clone()];
                video_args.extend(cqp_flags(file_encoder, qi_str, qp_str));
                mode_desc = format!(
                    "  Video: {:.2}Mbps [{}] {}x{} - CQP ({}/{}) (precision fallback)",
                    item_video_bitrate_mbps,
                    item_video_codec,
                    item_video_width,
                    item_video_height,
                    settings.qp_i,
                    settings.qp_p
                );
                sink.log(&mode_desc);
                write_log(log_writer, &mode_desc);
            }
            Some(_) | None => {
                // CRF is viable (or file was too short to probe) - enhance
                // based on available system RAM (#3 - use cached value).
                let use_lookahead = !precision_needs_two_pass_with_ram(cached_ram_gb);
                let lookahead = if use_lookahead {
                    lookahead_for_ram_with_cache(cached_ram_gb)
                } else {
                    0
                };

                if lookahead > 0 {
                    video_args.extend(vec!["-rc-lookahead".into(), lookahead.to_string()]);
                    sink.log(&format!(
                        "  Precision mode: rc-lookahead {} ({}GB RAM)",
                        lookahead, cached_ram_gb
                    ));
                } else if use_lookahead {
                    sink.log(&format!(
                        "  Precision mode: default lookahead ({}GB RAM)",
                        cached_ram_gb
                    ));
                } else {
                    sink.log(&format!("  Precision mode: two-pass ({}GB RAM - insufficient for extended lookahead)", cached_ram_gb));
                }

                // Cap with maxrate based on the user's target and peak multiplier
                if settings.threshold > 0.0 {
                    let maxrate_bps =
                        (settings.threshold * 1_000_000.0 * settings.peak_multiplier) as u64;
                    video_args.extend(vec![
                        "-maxrate".into(),
                        maxrate_bps.to_string(),
                        "-bufsize".into(),
                        (maxrate_bps * 2).to_string(),
                    ]);
                    sink.log(&format!(
                        "  Precision mode: maxrate {:.1}Mbps ({}Mbps x {}x)",
                        maxrate_bps as f64 / 1_000_000.0,
                        settings.threshold,
                        settings.peak_multiplier
                    ));
                }

                let precision_note = if lookahead > 0 {
                    format!(" (precision: lookahead {})", lookahead)
                } else if !use_lookahead {
                    " (precision: 2-pass)".to_string()
                } else {
                    " (precision)".to_string()
                };
                mode_desc = format!("{}{}", mode_desc, precision_note);
                sink.log(&mode_desc);
                write_log(log_writer, &mode_desc);
            }
        }
    } else {
        sink.log(&mode_desc);
        write_log(log_writer, &mode_desc);
    }

    // The injector remuxes raw HEVC, which cannot time reordered pictures,
    // so the encoder must not use B-frames. After the precision probe, which
    // can rebuild the arguments.
    #[cfg(feature = "dovi")]
    if extracted_hdr10plus.is_some() {
        sink.log("  HDR10+: B-frames off for metadata injection");
        video_args.extend(["-bf".to_string(), "0".to_string()]);
    }

    // HDR kept in a re-encode: give the encoder what ffmpeg would drop.
    let keeps_hdr = item_is_hdr && tonemap_filter.is_none() && !is_copy && !is_image_source;
    if keeps_hdr {
        video_args.extend(hdr_static_args(&item_full_path, file_encoder, batch_control).await);
    }

    // Where the original goes, AAC is read for a change of sample rate, which a
    // copy does not keep.
    if !is_image_source && (settings.output_mode == "replace" || settings.delete_source) {
        for n in 0..queue[idx].probe.audio_streams.len() {
            let stream = &queue[idx].probe.audio_streams[n];
            if !stream.codec.starts_with("aac") {
                continue;
            }
            let track = stream.index;
            let step = format!("Reading {item_file_name}");
            let read = crate::completeness::audio_rates(
                std::path::Path::new(&item_full_path),
                track as usize,
                settings.threads,
                settings.low_priority,
                item_duration_secs,
                &step,
                batch_control,
                sink,
            )
            .await;
            if batch_control.should_cancel_current() || batch_control.should_cancel_all() {
                queue[idx].status = QueueItemStatus::Cancelled;
                sink.queue_item_updated(idx, "Cancelled");
                return if batch_control.should_cancel_all() {
                    EncodeFileResult::CancelledAll
                } else {
                    EncodeFileResult::CancelledCurrent
                };
            }
            match read {
                Ok(rates) if rates.len() > 1 => {
                    let msg = format!("  Audio {track} : changes sample rate partway");
                    sink.log(&msg);
                    write_log(log_writer, &msg);
                    queue[idx].probe.audio_streams[n].resample_to = rates.into_iter().max();
                }
                Ok(_) => {}
                Err(why) => {
                    refuse_copy(idx, queue, &why, log_writer, write_log, sink);
                    return EncodeFileResult::Failed;
                }
            }
        }
    }

    // Build audio args (skipped for image sources like GIF)
    let (audio_map_args, audio_codec_args) = if is_image_source {
        (Vec::new(), Vec::new())
    } else {
        build_audio_args_from_probe(
            &queue[idx].probe.audio_streams,
            &resolved.audio_strategy,
            &file_ext,
            sink,
        )
    };

    // A variable rate can put pictures closer than the grid ffmpeg times an
    // encode by.
    let mut drops_pictures = false;
    if !is_copy && !is_image_source {
        let source = std::path::Path::new(&item_full_path);
        let step = format!("Reading {item_file_name}");
        let read = crate::completeness::encode_pictures(
            source,
            settings.threads,
            settings.low_priority,
            item_duration_secs,
            &step,
            batch_control,
            sink,
        );
        // A read that fails leaves the command as it is: the check of the
        // output counts its pictures.
        if let Ok(Some(pictures)) = read.await {
            let grid = crate::completeness::within_unpaused(
                crate::completeness::FIRST_PICTURE_LIMIT,
                batch_control,
                picture_grid(source, batch_control),
            );
            let grid = grid.await.flatten();
            drops_pictures = grid.is_some_and(|rate| pictures.crowd(rate));
        }
        if batch_control.should_cancel_current() || batch_control.should_cancel_all() {
            queue[idx].status = QueueItemStatus::Cancelled;
            sink.queue_item_updated(idx, "Cancelled");
            return if batch_control.should_cancel_all() {
                EncodeFileResult::CancelledAll
            } else {
                EncodeFileResult::CancelledCurrent
            };
        }
    }

    let exit_code: i32;
    let mut final_frame_count: Option<u64>;
    let mut webp: Option<Option<String>> = None;

    // ── Animated WebP: dedicated decode + encode pipeline ──
    if is_animated_webp {
        sink.log("  Animated WebP: using RIFF decode pipeline");
        let webp_result = crate::webp_decode::transcode_animated_webp(
            &item_full_path,
            &output_str,
            &video_args,
            settings.threads,
            settings.low_priority,
            sink,
            batch_control,
        )
        .await;

        match webp_result {
            Ok(r) if r.was_cancelled => {
                if batch_control.should_cancel_all() {
                    queue[idx].status = QueueItemStatus::Cancelled;
                    sink.queue_item_updated(idx, "Cancelled");
                    return EncodeFileResult::CancelledAll;
                }
                queue[idx].status = QueueItemStatus::Cancelled;
                sink.queue_item_updated(idx, "Cancelled");
                return EncodeFileResult::CancelledCurrent;
            }
            Ok(r) if r.exit_code != 0 => {
                let err_msg = format!("  ERROR: WebP encode failed (exit code {})", r.exit_code);
                sink.log(&err_msg);
                write_log(log_writer, &err_msg);
                if temp_output_file.exists() {
                    let _ = std::fs::remove_file(&temp_output_file);
                }
                queue[idx].status = QueueItemStatus::Failed;
                sink.queue_item_updated(idx, "Failed");
                return EncodeFileResult::Failed;
            }
            Ok(r) => {
                final_frame_count = Some(r.frame_count);
                webp = Some(r.damaged);
            }

            Err(e) => {
                sink.log(&format!("  ERROR: {e}"));
                write_log(log_writer, &format!("  ERROR: {e}"));
                queue[idx].status = QueueItemStatus::Failed;
                sink.queue_item_updated(idx, "Failed");
                return EncodeFileResult::Failed;
            }
        }

        // Skip the normal ffmpeg path - jump to post-encode
    } else {
        // Assemble ffmpeg command
        let video_arg_refs: Vec<&str> = video_args.iter().map(|s| s.as_str()).collect();

        // VAAPI hwaccel decode (-hwaccel vaapi) does not propagate colour
        // metadata from the input to the output. For HDR/DV content encoded
        // through that path, explicitly set BT.2020/PQ/limited-range so the
        // output file is tagged correctly. Without this, players interpret
        // 10-bit VAAPI output as BT.709 SDR and display red or green frames.
        //
        // For all other encode paths (software, hwupload, NVENC, AMF),
        // ffmpeg propagates colour metadata from the input automatically.
        // Adding explicit flags there is redundant and can cause haloing
        // around high-contrast text: the flags force a VUI into the SPS that
        // triggers player tone mapping, creating edge overshoot on PQ content
        // that was previously displayed without mapping.
        let vaapi_hevc = file_encoder == "hevc_vaapi" && !is_copy;
        let bsf_has_size = vaapi_hevc && hevc_metadata_has_size().await;
        // Frames decoded on the device cannot be padded, and ffmpeg neither
        // turns them nor keeps the display matrix for them.
        // A source VAAPI cannot decode is decoded in software and uploaded.
        let software_decode = (vaapi_hevc && !bsf_has_size)
            || !orientation.is_upright()
            || queue[idx].probe.label.rgb.is_some()
            || !vaapi_decodes(&item_video_codec, &item_pix_fmt);
        let uses_vaapi_hwaccel_decode = is_vaapi_encoder(file_encoder)
            && file_pix_fmt == "p010le"
            && tonemap_filter.is_none()
            && !software_decode;
        let colour_args = (uses_vaapi_hwaccel_decode
            && !is_copy
            && (is_dovi_tier1 || (item_is_hdr && preserve_hdr && !force_sdr)))
            .then(|| vaapi_colour_args(&queue[idx].probe, is_dovi_tier1));

        // hevc_vaapi: the driver can code a padded picture. See
        // `hevc_vaapi_size_fix`.
        let size_fix = if vaapi_hevc && !is_image_source {
            let (mut w, mut h) = shown_size(&queue[idx].probe);
            // The fix is for the size the card is given, after `pad_even`.
            if item_video_codec == "mjpeg" {
                (w, h) = (w.next_multiple_of(2), h.next_multiple_of(2));
            }
            hevc_vaapi_size_fix(w, h, bsf_has_size)
        } else {
            None
        };

        // MP4 holds no picture subtitles, and ffmpeg fails on them. The
        // completeness check keeps an original whose output lacks them.
        let picture_subtitles = if ext == "mp4" && !is_image_source {
            crate::subtitles::picture_tracks(std::path::Path::new(&item_full_path), batch_control)
                .await
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        if !picture_subtitles.is_empty() {
            let msg = format!(
                "  WARNING: MP4 cannot hold picture subtitles: {} left out of the output",
                picture_subtitles.len()
            );
            sink.log(&msg);
            write_log(log_writer, &msg);
        }

        let tag_args = if is_image_source {
            Vec::new()
        } else {
            tag_args(&item_full_path, ext).await
        };

        let mut ffmpeg_args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: &item_full_path,
            output_path: &output_str,
            video_args: &video_arg_refs,
            pix_fmt: file_pix_fmt,
            audio_map_args: &audio_map_args,
            audio_codec_args: &audio_codec_args,
            is_image_source,
            threads: settings.threads,
            tonemap_filter: tonemap_filter.as_deref(),
            // What the output's video will be, which a copy takes from the source.
            codec_family: if is_copy {
                &item_video_codec
            } else {
                target_codec
            },
            colour_args,
            vaapi_size_fix: size_fix.as_ref(),
            software_decode,
            render_node: render_node.as_deref(),
        });
        if !is_copy {
            label_pictures(&mut ffmpeg_args, &queue[idx].probe);
        }
        keep_picture_times(&mut ffmpeg_args, &item_full_path).await;
        if vaapi_hevc && ext == "mp4" {
            let tag = vaapi_hevc_tag(ffmpeg_major().await);
            if let Some(hvc1) = ffmpeg_args.iter_mut().find(|a| *a == "hvc1") {
                *hvc1 = tag.to_string();
            }
        }
        crate::subtitles::leave_out(&mut ffmpeg_args, &picture_subtitles);
        if item_video_codec == "mjpeg" {
            crate::fidelity::pad_even(&mut ffmpeg_args);
        }
        crate::fidelity::keep_args(&mut ffmpeg_args, fields);
        if !is_copy {
            convert_rgb(&mut ffmpeg_args, &queue[idx].probe);
        }
        if drops_dovi {
            no_dovi_record_args(&mut ffmpeg_args);
        }
        insert_before_output(&mut ffmpeg_args, &tag_args);
        if drops_pictures {
            keep_every_picture(&mut ffmpeg_args, ffmpeg_major().await);
        }

        let cmd_line = format!("ffmpeg {}", ffmpeg_args.join(" "));
        sink.batch_command(&cmd_line);
        let cmd_log = format!("  CMD: {cmd_line}");
        sink.log(&cmd_log);
        write_log(log_writer, &cmd_log);

        // Shared context for run_ffmpeg_with_progress calls within this file.
        let ffmpeg_ctx = FfmpegRunContext {
            low_priority: settings.low_priority,
            stderr_log: batch_stderr_log.clone(),
            stderr_label: &item_file_name,
            sink,
            batch_control,
        };

        // Spawn ffmpeg - optionally as a two-pass encode.
        // Precision mode on low-RAM systems (<8GB) uses two-pass CRF instead
        // of extended lookahead, since the lookahead would consume too much memory.
        let precision_two_pass = settings.precision_mode
            && is_sw
            && is_crf_decision
            && precision_needs_two_pass_with_ram(cached_ram_gb);
        let use_two_pass = precision_two_pass;

        if use_two_pass {
            // ── Two-pass VBR (software encoders only) (#5) ──
            // TempDir auto-cleans passlog files on drop (including break 'outer).
            let passlog_dir = tempfile::Builder::new()
                .prefix("histv_2pass_")
                .tempdir()
                .map_err(|e| format!("Could not create passlog temp dir: {e}"));
            let passlog_prefix = match passlog_dir {
                Ok(ref d) => d.path().join("passlog").to_string_lossy().to_string(),
                Err(ref e) => {
                    sink.log(&format!("  ERROR: {e}"));
                    queue[idx].status = QueueItemStatus::Failed;
                    sink.queue_item_updated(idx, "Failed");
                    return EncodeFileResult::Failed;
                }
            };

            let fmt = if ext == "mp4" { "mp4" } else { "matroska" };

            // Pass 1: analysis only - build args fresh from components
            let pass1_args = build_two_pass_args(&ffmpeg_args, 1, &passlog_prefix, fmt);

            let pass1_cmd = format!("ffmpeg {}", pass1_args.join(" "));
            sink.batch_command(&pass1_cmd);
            write_log(log_writer, &format!("  CMD (pass 1): {pass1_cmd}"));

            match run_ffmpeg_with_progress(
                &pass1_args,
                item_duration_secs,
                Some((1, 2)),
                &ffmpeg_ctx,
            )
            .await
            {
                Ok(r) if r.was_cancelled_all => {
                    sink.log("  Cancelled (batch cancel)");
                    write_log(log_writer, "  Cancelled (batch cancel)");
                    queue[idx].status = QueueItemStatus::Cancelled;
                    sink.queue_item_updated(idx, "Cancelled");
                    return EncodeFileResult::CancelledAll;
                }
                Ok(r) if r.was_cancelled_current => {
                    sink.log("  Cancelled current file");
                    write_log(log_writer, "  Cancelled");
                    queue[idx].status = QueueItemStatus::Cancelled;
                    sink.queue_item_updated(idx, "Cancelled");
                    return EncodeFileResult::CancelledCurrent;
                }
                Ok(r) if r.exit_code != 0 => {
                    sink.log(&format!(
                        "  ERROR: Pass 1 failed (exit code {})",
                        r.exit_code
                    ));
                    write_log(log_writer, "  ERROR: Pass 1 failed");
                    queue[idx].status = QueueItemStatus::Failed;
                    sink.queue_item_updated(idx, "Failed");
                    return EncodeFileResult::Failed;
                }
                Err(e) => {
                    sink.log(&format!("  ERROR: {e}"));
                    write_log(log_writer, &format!("  ERROR: {e}"));
                    queue[idx].status = QueueItemStatus::Failed;
                    sink.queue_item_updated(idx, "Failed");
                    return EncodeFileResult::Failed;
                }
                _ => {} // pass 1 OK
            }

            // Pass 2: actual encode with stats from pass 1
            let pass2_args = build_two_pass_args(&ffmpeg_args, 2, &passlog_prefix, fmt);

            let pass2_cmd = format!("ffmpeg {}", pass2_args.join(" "));
            sink.batch_command(&pass2_cmd);
            write_log(log_writer, &format!("  CMD (pass 2): {pass2_cmd}"));

            match run_ffmpeg_with_progress(
                &pass2_args,
                item_duration_secs,
                Some((2, 2)),
                &ffmpeg_ctx,
            )
            .await
            {
                Ok(r) if r.was_cancelled_all => {
                    sink.log("  Cancelled (batch cancel)");
                    write_log(log_writer, "  Cancelled (batch cancel)");
                    if temp_output_file.exists() {
                        let _ = std::fs::remove_file(&temp_output_file);
                    }
                    queue[idx].status = QueueItemStatus::Cancelled;
                    sink.queue_item_updated(idx, "Cancelled");
                    return EncodeFileResult::CancelledAll;
                }
                Ok(r) if r.was_cancelled_current => {
                    sink.log("  Cancelled current file");
                    write_log(log_writer, "  Cancelled");
                    if temp_output_file.exists() {
                        let _ = std::fs::remove_file(&temp_output_file);
                        sink.log("  Partial output removed");
                    }
                    queue[idx].status = QueueItemStatus::Cancelled;
                    sink.queue_item_updated(idx, "Cancelled");
                    return EncodeFileResult::CancelledCurrent;
                }
                Ok(r) => {
                    exit_code = r.exit_code;
                    final_frame_count = Some(r.frame_count);
                }
                Err(e) => {
                    sink.log(&format!("  ERROR: {e}"));
                    write_log(log_writer, &format!("  ERROR: {e}"));
                    queue[idx].status = QueueItemStatus::Failed;
                    sink.queue_item_updated(idx, "Failed");
                    return EncodeFileResult::Failed;
                }
            }
            // passlog_dir dropped here — auto-cleans passlog files
        } else {
            // ── Single-pass encode ──
            match run_ffmpeg_with_progress(&ffmpeg_args, item_duration_secs, None, &ffmpeg_ctx)
                .await
            {
                Ok(r) if r.was_cancelled_all => {
                    sink.log("  Cancelled (batch cancel)");
                    write_log(log_writer, "  Cancelled (batch cancel)");
                    if temp_output_file.exists() {
                        let _ = std::fs::remove_file(&temp_output_file);
                    }
                    queue[idx].status = QueueItemStatus::Cancelled;
                    sink.queue_item_updated(idx, "Cancelled");
                    return EncodeFileResult::CancelledAll;
                }
                Ok(r) if r.was_cancelled_current => {
                    sink.log("  Cancelled current file");
                    write_log(log_writer, "  Cancelled");
                    if temp_output_file.exists() {
                        let _ = std::fs::remove_file(&temp_output_file);
                        sink.log("  Partial output removed");
                    }
                    queue[idx].status = QueueItemStatus::Cancelled;
                    sink.queue_item_updated(idx, "Cancelled");
                    return EncodeFileResult::CancelledCurrent;
                }
                Ok(r) => {
                    exit_code = r.exit_code;
                    final_frame_count = Some(r.frame_count);
                }
                Err(e) => {
                    sink.log(&format!("  ERROR: {e}"));
                    write_log(log_writer, &format!("  ERROR: {e}"));
                    queue[idx].status = QueueItemStatus::Failed;
                    sink.queue_item_updated(idx, "Failed");
                    return EncodeFileResult::Failed;
                }
            }
        }

        // Encoder failure fallback (#6 - use run_ffmpeg_with_progress),
        // however far into the file the failure comes.
        if exit_code != 0
            && !matches!(decision, EncodeDecision::Copy)
            && *file_encoder != sw_fallback
            && (!batch_control.hw_fallback_offered() || *fallback_accepted)
        {
            sink.log(&format!("  HW encoder failed for {}", item_file_name));
            // Asked once, and the answer holds for the rest of the batch.
            if !batch_control.hw_fallback_offered() {
                batch_control.set_hw_fallback_offered();
                *fallback_accepted = batch_control.fallback_prompt(&item_file_name) == "yes";
            }
            if batch_control.should_cancel_all() {
                if temp_output_file.exists() {
                    let _ = std::fs::remove_file(&temp_output_file);
                }
                queue[idx].status = QueueItemStatus::Cancelled;
                sink.queue_item_updated(idx, "Cancelled");
                return EncodeFileResult::CancelledAll;
            }

            if *fallback_accepted {
                sink.log(&format!(
                    "  Falling back to software encoder ({})...",
                    sw_fallback
                ));
                write_log(log_writer, &format!("  Fallback to {}", sw_fallback));

                if temp_output_file.exists() {
                    let _ = std::fs::remove_file(&temp_output_file);
                }

                // Rebuild with software encoder
                let mut sw_video_args: Vec<String>;
                match &decision {
                    EncodeDecision::Vbr {
                        target_bps,
                        peak_bps,
                    } => {
                        sw_video_args = vec!["-c:v".into(), sw_fallback.clone()];
                        sw_video_args.extend(vbr_flags(
                            &sw_fallback,
                            &target_bps.to_string(),
                            &peak_bps.to_string(),
                        ));
                    }
                    _ => {
                        sw_video_args = vec!["-c:v".into(), sw_fallback.clone()];
                        sw_video_args.extend(cqp_flags(&sw_fallback, qi_str, qp_str));
                    }
                }

                #[cfg(feature = "dovi")]
                if extracted_hdr10plus.is_some() {
                    sw_video_args.extend(["-bf".to_string(), "0".to_string()]);
                }
                if keeps_hdr {
                    sw_video_args.extend(
                        hdr_static_args(&item_full_path, &sw_fallback, batch_control).await,
                    );
                }

                // Reuse audio args from the primary encode - inputs haven't changed
                let sw_ref: Vec<&str> = sw_video_args.iter().map(|s| s.as_str()).collect();
                let mut sw_args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
                    input_path: &item_full_path,
                    output_path: &output_str,
                    video_args: &sw_ref,
                    pix_fmt: file_pix_fmt,
                    audio_map_args: &audio_map_args,
                    audio_codec_args: &audio_codec_args,
                    is_image_source,
                    threads: settings.threads,
                    tonemap_filter: tonemap_filter.as_deref(),
                    codec_family: target_codec,
                    colour_args: None, // SW encode propagates from input
                    vaapi_size_fix: None,
                    software_decode: false,
                    render_node: None,
                });
                label_pictures(&mut sw_args, &queue[idx].probe);
                crate::subtitles::leave_out(&mut sw_args, &picture_subtitles);
                if item_video_codec == "mjpeg" {
                    crate::fidelity::pad_even(&mut sw_args);
                }
                crate::fidelity::keep_args(&mut sw_args, fields);
                convert_rgb(&mut sw_args, &queue[idx].probe);
                if drops_dovi {
                    no_dovi_record_args(&mut sw_args);
                }
                insert_before_output(&mut sw_args, &tag_args);
                if drops_pictures {
                    keep_every_picture(&mut sw_args, ffmpeg_major().await);
                }

                let sw_cmd = format!("ffmpeg {}", sw_args.join(" "));
                sink.batch_command(&sw_cmd);
                let sw_cmd_log = format!("  CMD (fallback): {sw_cmd}");
                sink.log(&sw_cmd_log);
                write_log(log_writer, &sw_cmd_log);

                // Use shared helper for progress, pause/cancel, low-priority (#6)
                match run_ffmpeg_with_progress(&sw_args, item_duration_secs, None, &ffmpeg_ctx)
                    .await
                {
                    Ok(r) if r.was_cancelled_all => {
                        sink.log("  Cancelled (batch cancel during fallback)");
                        write_log(log_writer, "  Cancelled (batch cancel during fallback)");
                        if temp_output_file.exists() {
                            let _ = std::fs::remove_file(&temp_output_file);
                        }
                        queue[idx].status = QueueItemStatus::Cancelled;
                        sink.queue_item_updated(idx, "Cancelled");
                        return EncodeFileResult::CancelledAll;
                    }
                    Ok(r) if r.was_cancelled_current => {
                        sink.log("  Cancelled current file (during fallback)");
                        write_log(log_writer, "  Cancelled (during fallback)");
                        if temp_output_file.exists() {
                            let _ = std::fs::remove_file(&temp_output_file);
                            sink.log("  Partial output removed");
                        }
                        queue[idx].status = QueueItemStatus::Cancelled;
                        sink.queue_item_updated(idx, "Cancelled");
                        return EncodeFileResult::CancelledCurrent;
                    }
                    Ok(r) if r.exit_code != 0 => {
                        sink.log("  ERROR: Software encoder also failed for this file");
                        write_log(log_writer, "  ERROR: Software encoder also failed");
                        let source = std::path::Path::new(&item_full_path);
                        let crash = font_crash(source, ext, r.exit_code, batch_control);
                        if let Some(why) = crash.await {
                            sink.log(why);
                            write_log(log_writer, why);
                        }
                        if temp_output_file.exists() {
                            let _ = std::fs::remove_file(&temp_output_file);
                        }
                        queue[idx].status = QueueItemStatus::Failed;
                        sink.queue_item_updated(idx, "Failed");
                        return EncodeFileResult::Failed;
                    }
                    Err(e) => {
                        sink.log(&format!("  ERROR: Could not launch fallback: {e}"));
                        write_log(log_writer, &format!("  ERROR: Fallback launch failed: {e}"));
                        queue[idx].status = QueueItemStatus::Failed;
                        sink.queue_item_updated(idx, "Failed");
                        return EncodeFileResult::Failed;
                    }
                    Ok(r) => {
                        final_frame_count = Some(r.frame_count);
                    } // fallback encode OK
                }
            } else {
                sink.log("  ERROR: Encoder failed, and the software encoder was declined");
                write_log(log_writer, "  Encoder failed; software encoder declined");
                if temp_output_file.exists() {
                    let _ = std::fs::remove_file(&temp_output_file);
                }
                queue[idx].status = QueueItemStatus::Failed;
                sink.queue_item_updated(idx, "Failed");
                return EncodeFileResult::Failed;
            }
        } else if exit_code != 0 {
            if batch_control.hw_fallback_offered() && *file_encoder != sw_fallback {
                sink.log("  HW encoder failed (no software fallback for this failure)");
                write_log(log_writer, "  HW encoder failed (no software fallback)");
            }
            let err_msg = format!("  ERROR: ffmpeg exited with code {}", exit_code);
            sink.log(&err_msg);
            write_log(log_writer, &err_msg);
            let source = std::path::Path::new(&item_full_path);
            if let Some(why) = font_crash(source, ext, exit_code, batch_control).await {
                sink.log(why);
                write_log(log_writer, why);
            }
            if temp_output_file.exists() {
                let _ = std::fs::remove_file(&temp_output_file);
                sink.log("  Failed output removed");
            }
            queue[idx].status = QueueItemStatus::Failed;
            sink.queue_item_updated(idx, "Failed");
            return EncodeFileResult::Failed;
        }
    }

    // ── Post-encode processing ──
    // It installs the staged file, or keeps it and logs its path. Until it
    // returns, the guard still removes the file if the app closes.
    if drops_dovi && ext == "mkv" {
        if let Err(e) = crate::mkv_tags::drop_dovi_record(&temp_output_file) {
            let msg = format!("  ERROR: Could not remove the Dolby Vision record: {e}");
            sink.log(&msg);
            write_log(log_writer, &msg);
            let _ = std::fs::remove_file(&temp_output_file);
            queue[idx].status = QueueItemStatus::Failed;
            sink.queue_item_updated(idx, "Failed");
            return EncodeFileResult::Failed;
        }
    }

    let success = handle_post_encode(
        idx,
        queue,
        &decision,
        &temp_output_file,
        &output_file,
        &output_str,
        &final_output_str,
        ext,
        &item_full_path,
        is_image_source,
        is_replace_mode,
        output_dir_override.is_some(),
        input_staged,
        // A local output folder starts empty, so nothing is "still absent".
        dest_existed || output_dir_override.is_some(),
        item_duration_secs,
        final_frame_count,
        &sources[idx],
        webp,
        may_lose_fields,
        tonemap_filter.is_some(),
        drops_pictures,
        batch_control,
        &extracted_rpus,
        &extracted_hdr10plus,
        settings,
        &resolved.audio_strategy,
        loss,
        log_writer,
        write_log,
        sink,
    )
    .await;
    temp_guard.0 = None;

    if success {
        EncodeFileResult::Done
    } else if queue[idx].status == QueueItemStatus::Cancelled {
        if batch_control.should_cancel_all() {
            EncodeFileResult::CancelledAll
        } else {
            EncodeFileResult::CancelledCurrent
        }
    } else {
        EncodeFileResult::Failed
    }
}

/// How copying a staged file's finished encode to its destination went.
enum Delivery {
    Delivered,
    /// A file appeared at the destination and was not to be overwritten.
    Declined,
    /// Cancel was chosen, or a prompt was needed after the batch was cancelled.
    Cancelled,
    Failed,
}

/// Copy a finished local encode to `dest`: beside it first, then renamed into
/// place. Whenever it is not delivered, the local encode is kept and its path
/// logged. `dest_existed` is what the overwrite question was settled on.
#[allow(clippy::too_many_arguments)]
async fn deliver_staged_output(
    local_output: &std::path::Path,
    source: &std::path::Path,
    dest: &std::path::Path,
    mut dest_existed: bool,
    is_replace: bool,
    other_sources: &[&String],
    sole_copies: &[std::path::PathBuf],
    batch_control: &dyn BatchControl,
    batch_cancelled: bool,
    sink: &dyn EventSink,
) -> Delivery {
    let kept = || {
        sink.log(&format!(
            "  Encoded file preserved at: {}",
            local_output.display()
        ))
    };
    if !local_output.exists() {
        sink.log(&format!(
            "  ERROR: Expected output {} not found - nothing copied back",
            local_output.display()
        ));
        return Delivery::Failed;
    }
    if dest.exists() {
        let own_source = own_source_test(is_replace)(dest, source);
        let refused = (own_source && !is_replace)
            || other_sources
                .iter()
                .any(|s| may_be_same_file(dest, std::path::Path::new(s.as_str())))
            || sole_copies.iter().any(|p| may_be_same_file(dest, p));
        if refused {
            sink.log(&format!(
                "  ERROR: Not copied back: {} is a source, or the only copy of one",
                dest.display()
            ));
            kept();
            return Delivery::Failed;
        }
        // Appeared since the check before the encode: ask about it now.
        if !dest_existed && !own_source {
            let answer = if batch_cancelled {
                "cancel".to_string()
            } else if batch_control.overwrite_always() {
                "yes".to_string()
            } else {
                batch_control.overwrite_prompt(&dest.to_string_lossy())
            };
            match answer.as_str() {
                "no" | "skip" => {
                    sink.log(&format!("  Skipped (output exists): {}", dest.display()));
                    kept();
                    return Delivery::Declined;
                }
                "cancel" => {
                    kept();
                    return Delivery::Cancelled;
                }
                "always" => batch_control.set_overwrite_always(),
                _ => {}
            }
        }
        dest_existed = true;
    }

    sink.log(&format!(
        "  Moving staged output to remote: {} → {}",
        local_output.display(),
        dest.display()
    ));
    let partial = crate::output_install::staged_output_path(dest);
    let _remove_partial = RemoveOnDrop(Some(partial.clone()));
    let result: std::io::Result<()> = async {
        if let Some(dir) = dest.parent() {
            tokio::fs::create_dir_all(dir).await?;
        }
        crate::output_install::copy_cancellable(local_output, &partial).await?;
        crate::output_install::check_still_absent(dest, dest_existed)?;
        let backup = crate::output_install::backup_path(source);
        let backed_up = is_replace && crate::output_install::install(source, &backup).is_ok();
        if let Err(e) = crate::output_install::install(&partial, dest) {
            if backed_up {
                if let Err(re) = crate::output_install::restore_source(&backup, source) {
                    sink.log(&format!(
                        "  ERROR: Could not put the source back ({re}). The original is at {}",
                        backup.display()
                    ));
                }
            }
            return Err(e);
        }
        if backed_up {
            let _ = std::fs::remove_file(&backup);
        }
        Ok(())
    }
    .await;

    if let Err(e) = result {
        sink.log(&format!(
            "  ERROR: Could not copy output to remote mount: {e}"
        ));
        kept();
        return Delivery::Failed;
    }
    let _ = std::fs::remove_file(local_output);
    sink.log(&match (is_replace, source_was_replaced(source, dest)) {
        (true, true) => format!("  Replaced remote source → {}", dest.display()),
        (true, false) => format!(
            "  WARNING: Copied output to remote → {}, but the source could not be removed and is still at {}",
            dest.display(),
            source.display()
        ),
        _ => format!("  Copied output to remote → {}", dest.display()),
    });
    Delivery::Delivered
}

/// Shared encoding loop used by the CLI. Takes trait objects for output and
/// control, and a mutable queue of items to encode.
///
/// Returns (done_count, fail_count, skip_count, was_cancelled).
pub async fn run_encode_loop(
    sink: &dyn EventSink,
    batch_control: &dyn BatchControl,
    queue: &mut [QueueItem],
    settings: &BatchSettings,
    detected_encoders: &[EncoderInfo],
    wave_plan: Option<Vec<WaveItem>>,
    disk_monitor: Option<&crate::disk_monitor::DiskMonitor>,
) -> (u32, u32, u32, bool) {
    run_encode_loop_impl(
        sink,
        batch_control,
        queue,
        settings,
        detected_encoders,
        wave_plan,
        disk_monitor,
        false,
    )
    .await
}

/// `run_encode_loop` treating the output folder as a remote mount, so tests
/// can cover the copy-back path without one.
#[doc(hidden)]
pub async fn run_encode_loop_with_remote_output(
    sink: &dyn EventSink,
    batch_control: &dyn BatchControl,
    queue: &mut [QueueItem],
    settings: &BatchSettings,
    detected_encoders: &[EncoderInfo],
    wave_plan: Option<Vec<WaveItem>>,
) -> (u32, u32, u32, bool) {
    run_encode_loop_impl(
        sink,
        batch_control,
        queue,
        settings,
        detected_encoders,
        wave_plan,
        None,
        true,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn run_encode_loop_impl(
    sink: &dyn EventSink,
    batch_control: &dyn BatchControl,
    queue: &mut [QueueItem],
    settings: &BatchSettings,
    detected_encoders: &[EncoderInfo],
    wave_plan: Option<Vec<WaveItem>>,
    disk_monitor: Option<&crate::disk_monitor::DiskMonitor>,
    output_is_remote: bool,
) -> (u32, u32, u32, bool) {
    let qi_str = settings.qp_i.to_string();
    let qp_str = settings.qp_p.to_string();
    let crf_str = settings.crf_val.to_string();

    // ── Pre-loop invariant computation (#2, #3, #4) ──
    let preserve_hdr = settings.pix_fmt == "p010le";
    let cached_ram_gb = get_system_ram_gb();

    // Collect pending indices
    let pending_indices: Vec<usize> = queue
        .iter()
        .enumerate()
        .filter(|(_, item)| item.status == QueueItemStatus::Pending)
        .map(|(i, _)| i)
        .collect();

    let total = pending_indices.len();
    // Taken before staging rewrites any path.
    let sources: Vec<String> = queue.iter().map(|item| item.full_path.clone()).collect();
    let mut done_count: u32 = 0;
    let mut fail_count: u32 = 0;
    let mut skip_count: u32 = 0;
    let save_log = settings.save_log;
    let output_dir = std::path::Path::new(&settings.output_folder);
    let batch_start = std::time::Instant::now();
    let mut file_counter: u32 = 0;
    let mut was_cancelled = false;

    // ── Folder-mode remote-output staging (politeness) ──
    // When output mode is "folder" and the configured output folder lives on a
    // remote mount, folder-mode encodes inside a staging wave write to a local
    // override dir and are bulk-copied back afterwards, exactly like the
    // replace/beside back-copy. Computed once: a single mount lookup.
    let stage_folder_output = settings.output_mode == "folder" && {
        let mut mc = crate::remote::MountCache::new();
        output_is_remote || mc.is_remote(std::path::Path::new(&settings.output_folder))
    };

    // ── Incremental log file (#7) ──
    // Open the log file at batch start and append each line as it's produced,
    // instead of buffering all lines in a Vec<String>.
    let mut log_writer: Option<std::io::BufWriter<std::fs::File>> = if save_log {
        let log_filename = format!(
            "encode_log_{}.txt",
            chrono::Local::now().format("%Y%m%d_%H%M%S")
        );
        let log_path = std::path::Path::new(&settings.output_folder).join(&log_filename);
        match std::fs::File::create(&log_path) {
            Ok(f) => {
                sink.log(&format!("  Log file: {}", log_path.display()));
                Some(std::io::BufWriter::new(f))
            }
            Err(e) => {
                sink.log(&format!("  WARNING: Could not create log file: {e}"));
                None
            }
        }
    } else {
        None
    };

    // Helper closure: append a line to the log file if open
    let write_log = |writer: &mut Option<std::io::BufWriter<std::fs::File>>, line: &str| {
        if let Some(ref mut w) = writer {
            use std::io::Write;
            let _ = writeln!(w, "{}", line);
        }
    };

    // ── Per-batch ffmpeg stderr log ──
    // One shared log file for all ffmpeg invocations in this batch.
    let batch_stderr_log: Option<SharedStderrLog> = open_stderr_log(output_dir);
    // Remember the log filename so we can check if it's empty after the batch
    let stderr_log_filename: Option<std::path::PathBuf> = {
        let log_dir = output_dir.join("ffmpeg_logs");
        // The file was just created by open_stderr_log — find the newest .log
        std::fs::read_dir(&log_dir).ok().and_then(|entries| {
            entries
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.path()
                        .extension()
                        .map(|ext| ext == "log")
                        .unwrap_or(false)
                })
                .max_by_key(|e| {
                    e.metadata()
                        .ok()
                        .and_then(|m| m.modified().ok())
                        .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
                })
                .map(|e| e.path())
        })
    };

    sink.batch_started();

    let mut sole_copies: Vec<std::path::PathBuf> = Vec::new();

    // ── Wave-aware iteration (Phase 3) ────────────────────────
    //
    // Build work units from the wave plan. Each unit is either a single
    // local file or a wave of remote files to stage together.
    let work_units: Vec<WaveWork> = if let Some(plan) = wave_plan {
        let total_waves = plan
            .iter()
            .filter(|item| matches!(item, WaveItem::Wave { .. }))
            .count() as u32;
        let mut wave_num: u32 = 0;
        plan.into_iter()
            .map(|item| match item {
                WaveItem::Local { queue_index } => WaveWork {
                    indices: vec![queue_index],
                    staging_dir: None,
                    total_stage_bytes: 0,
                    wave_number: 0,
                    total_waves,
                },
                WaveItem::Wave {
                    indices,
                    total_stage_bytes,
                } => {
                    wave_num += 1;
                    WaveWork {
                        indices,
                        staging_dir: Some(crate::staging::resolve_staging_dir(None)),
                        total_stage_bytes,
                        wave_number: wave_num,
                        total_waves,
                    }
                }
            })
            .collect()
    } else {
        // No wave plan: flat iteration (backward compat for GUI)
        pending_indices
            .iter()
            .map(|&idx| WaveWork {
                indices: vec![idx],
                staging_dir: None,
                total_stage_bytes: 0,
                wave_number: 0,
                total_waves: 0,
            })
            .collect()
    };

    // Declared outside the loop so cleanup runs even if `break 'outer` exits early.
    let mut wave_staging_contexts: Vec<(usize, StagingContext, String)> = Vec::new();

    // The answer to the offer of a software encoder.
    let mut fallback_accepted = false;

    'outer: for work in &work_units {
        // ── Wave staging: stage all files before encoding ──────
        wave_staging_contexts.clear();

        if let Some(ref staging_dir) = work.staging_dir {
            let wave_size = work.indices.len();
            sink.wave_status(&format!(
                "Staging wave {}/{} ({} file{}, {})",
                work.wave_number,
                work.total_waves,
                wave_size,
                if wave_size == 1 { "" } else { "s" },
                crate::disk_monitor::format_bytes(work.total_stage_bytes),
            ));

            for (file_in_wave, &idx) in work.indices.iter().enumerate() {
                if batch_control.should_cancel_all() {
                    was_cancelled = true;
                    break 'outer;
                }

                sink.wave_progress(
                    work.wave_number,
                    work.total_waves,
                    (file_in_wave + 1) as u32,
                    wave_size as u32,
                );

                let original_path = queue[idx].full_path.clone();
                if let Some(ctx) = StagingContext::stage_file(
                    std::path::Path::new(&queue[idx].full_path),
                    staging_dir,
                    idx,
                    sink,
                )
                .await
                {
                    // Rewrite queue item path to the staged local copy
                    queue[idx].full_path = ctx.local_path().to_string_lossy().to_string();
                    wave_staging_contexts.push((idx, ctx, original_path));
                }
                // If staging fails, the file keeps its remote path and will be encoded in-place
            }
        }

        // Each staged file writes its output into its own local folder
        // (replace and beside modes, and folder mode when the output folder is
        // remote), so same-named files stay apart; the wave cleanup copies it
        // to its destination. A file whose staging failed writes in place.
        let needs_local_output = settings.output_mode != "folder" || stage_folder_output;
        // (index, local folder, destination existed before the encode)
        let mut awaiting_delivery = Vec::new();
        let mut wave_out_dirs: Vec<std::path::PathBuf> = Vec::new();

        // ── Encode each file in this work unit ────────────────
        // Cancel leaves this loop with `break`, not `break 'outer`, so the
        // wave cleanup still delivers the files that already finished.
        for &idx in &work.indices {
            // Pause / cancel check - wait while paused before starting next file
            while batch_control.is_paused() {
                if batch_control.should_cancel_all() {
                    break;
                }
                tokio::time::sleep(std::time::Duration::from_millis(200)).await;
            }
            if batch_control.should_cancel_all() {
                was_cancelled = true;
                break;
            }
            batch_control.clear_cancel_current();

            // Disk-aware mode: check partition usage and wait if over the limit
            if let Some(dm) = disk_monitor {
                if !dm.check_and_wait(sink, batch_control).await {
                    was_cancelled = true;
                    break;
                }
            }

            file_counter += 1;
            sink.batch_progress(file_counter, total);

            let input_staged = wave_staging_contexts.iter().any(|(i, _, _)| *i == idx);
            let item_out_dir = match work.staging_dir.as_ref() {
                Some(sd) if needs_local_output && input_staged => {
                    let d = sd.join(crate::output_install::unique_name("histv-out"));
                    if let Err(e) = tokio::fs::create_dir_all(&d).await {
                        let msg = format!(
                            "  ERROR: Could not create a local output folder in {}: {e}",
                            sd.display()
                        );
                        sink.log(&msg);
                        write_log(&mut log_writer, &msg);
                        queue[idx].status = QueueItemStatus::Failed;
                        sink.queue_item_updated(idx, "Failed");
                        fail_count += 1;
                        continue;
                    }
                    wave_out_dirs.push(d.clone());
                    Some(d)
                }
                _ => None,
            };
            // Delete source keeps a staged file, so it is not looked at unless
            // the answer for the batch is to transcode such files.
            let looked = !input_staged
                || settings.output_mode == "replace"
                || settings.choice == CopyChoice::Transcode;
            let fault = match looked {
                true => {
                    crate::copy_faults::planned(&queue[idx].full_path, &queue[idx].probe, settings)
                        .await
                }
                false => None,
            };
            let file_settings = BatchSettings {
                fault,
                ..settings.clone()
            };
            let mut original = queue[idx].clone();
            original.full_path.clone_from(&sources[idx]);
            let mut loss = MetadataLoss::default();
            let destination = destination_path(&original, &file_settings);
            let dest_existed = destination.exists();

            let result = encode_single_file(
                idx,
                queue,
                &file_settings,
                item_out_dir.as_deref(),
                detected_encoders,
                preserve_hdr,
                cached_ram_gb,
                &qi_str,
                &qp_str,
                &crf_str,
                file_counter,
                total,
                &mut log_writer,
                &write_log,
                sink,
                batch_control,
                batch_stderr_log.clone(),
                &sources,
                &sole_copies,
                input_staged,
                &mut fallback_accepted,
                &mut loss,
            )
            .await;

            match result {
                // Counted once it has been delivered.
                EncodeFileResult::Done if item_out_dir.is_some() => {
                    awaiting_delivery
                        .extend(item_out_dir.map(|d| (idx, d, dest_existed, loss, file_settings)));
                }
                EncodeFileResult::Done => {
                    done_count += 1;
                    let source = std::path::Path::new(&sources[idx]);
                    if !source.exists() || may_be_same_file(source, &destination) {
                        sole_copies.push(destination);
                    }
                }
                EncodeFileResult::Failed => fail_count += 1,
                EncodeFileResult::Skipped => skip_count += 1,
                EncodeFileResult::CancelledCurrent => {}
                EncodeFileResult::CancelledAll => {
                    was_cancelled = true;
                    break;
                }
            }
        } // end per-file loop

        // ── Wave cleanup: deliver finished outputs, restore original paths
        // and clean up staged files ──
        for (idx, mut ctx, original_path) in wave_staging_contexts.drain(..) {
            queue[idx].full_path = original_path;
            if let Some(pos) = awaiting_delivery.iter().position(|a| a.0 == idx) {
                let (_, out_dir, dest_existed, loss, settings) = awaiting_delivery.swap_remove(pos);
                let destination = destination_path(&queue[idx], &settings);
                let local_output = out_dir.join(destination.file_name().unwrap_or_default());
                // An output not known to be whole goes beside whatever is
                // there, and removes nothing.
                let destination = match loss.incomplete {
                    Some(_) if settings.replaces() || destination.exists() => {
                        crate::output_install::unverified_path(&destination)
                    }
                    _ => destination,
                };
                let dest_existed = loss.incomplete.is_none() && dest_existed;
                let source = std::path::Path::new(&queue[idx].full_path);
                let other_sources: Vec<&String> = sources
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| *i != idx)
                    .map(|(_, s)| s)
                    .collect();
                let delivery = deliver_staged_output(
                    &local_output,
                    source,
                    &destination,
                    dest_existed,
                    settings.replaces() && loss.incomplete.is_none(),
                    &other_sources,
                    &sole_copies,
                    batch_control,
                    was_cancelled,
                    sink,
                )
                .await;
                let status = match delivery {
                    Delivery::Delivered if loss.incomplete.is_some() => {
                        fail_count += 1;
                        let why = loss.incomplete.as_deref().unwrap_or_default();
                        let msg = incomplete_message(&queue[idx].file_name, why, &destination);
                        for line in msg.lines() {
                            sink.log(line);
                            write_log(&mut log_writer, line);
                        }
                        QueueItemStatus::OriginalKept
                    }
                    Delivery::Delivered => {
                        match settings.unread() {
                            true => fail_count += 1,
                            false => done_count += 1,
                        }
                        let sole_copy_name = destination.to_string_lossy().into_owned();
                        let kept =
                            kept_by_choice_message(&queue[idx].file_name, &settings, &destination);
                        if !source.exists() || may_be_same_file(source, &destination) {
                            sole_copies.push(destination);
                        }
                        if loss.is_empty() && settings.keeps_original() {
                            for line in kept.lines() {
                                sink.log(line);
                                write_log(&mut log_writer, line);
                            }
                            QueueItemStatus::OriginalKept
                        } else if loss.is_empty() {
                            QueueItemStatus::Done
                        } else {
                            let msg = loss.kept_message(
                                &queue[idx].file_name,
                                &sole_copy_name,
                                settings.delete_source,
                            );
                            sink.log(&msg);
                            write_log(&mut log_writer, &msg);
                            QueueItemStatus::MetadataLost
                        }
                    }
                    Delivery::Declined => {
                        skip_count += 1;
                        QueueItemStatus::Skipped
                    }
                    Delivery::Cancelled => {
                        was_cancelled = true;
                        QueueItemStatus::Cancelled
                    }
                    Delivery::Failed => {
                        fail_count += 1;
                        QueueItemStatus::Failed
                    }
                };
                sink.queue_item_updated(idx, &status.to_string());
                queue[idx].status = status;
            }
            // Clean up the staged input copy
            ctx.cleanup(sink);
        }
        // Remove the per-file output folders; one that still holds an encode
        // that was not delivered is kept.
        for d in wave_out_dirs.drain(..) {
            let _ = std::fs::remove_dir(&d);
        }

        if was_cancelled {
            break;
        }
    } // end 'outer wave loop

    // Clean up any wave staging contexts orphaned by `break 'outer`.
    // On normal loop exit these are already drained, so this is a no-op.
    for (idx, mut ctx, original_path) in wave_staging_contexts.drain(..) {
        queue[idx].full_path = original_path;
        ctx.cleanup(sink);
    }

    // Batch completion
    let batch_duration = batch_start.elapsed();
    let dur_string = format!(
        "{:02}:{:02}:{:02}",
        batch_duration.as_secs() / 3600,
        (batch_duration.as_secs() % 3600) / 60,
        batch_duration.as_secs() % 60
    );

    let status_msg = if was_cancelled { "cancelled" } else { "done" };
    let summary = format!(
        "Batch {}. Done: {}, Failed: {}, Skipped: {}. Duration: {}",
        status_msg, done_count, fail_count, skip_count, dur_string
    );
    sink.log("");
    sink.log(&summary);
    write_log(&mut log_writer, "");
    write_log(&mut log_writer, &summary);

    // Flush and close the log file (#7)
    if let Some(ref mut w) = log_writer {
        use std::io::Write;
        let _ = w.flush();
    }
    // Log file path was already printed at batch start; no need to repeat here.

    // Post-command
    if let Some(ref cmd) = settings.post_command {
        if was_cancelled || batch_control.should_cancel_all() {
            sink.log("Post-command not run: the batch was cancelled");
        } else if !cmd.is_empty() {
            sink.log(&format!("Running post-command: {}", cmd));
            #[cfg(unix)]
            {
                let _ = tokio::process::Command::new("sh")
                    .args(["-c", cmd])
                    .status()
                    .await;
            }
            #[cfg(windows)]
            {
                let mut proc = tokio::process::Command::new("cmd");
                proc.args(["/C", cmd]);
                ffbin::hide_window(&mut proc);
                let _ = proc.status().await;
            }
        }
    }

    sink.batch_finished(done_count, fail_count, skip_count, &dur_string);

    // ── Stderr log cleanup ──
    // Drop the shared handle so the file is fully flushed/closed.
    drop(batch_stderr_log);
    // Delete if empty, and enforce the 10-file cap.
    cleanup_stderr_logs(output_dir, stderr_log_filename.as_deref(), 10);

    (done_count, fail_count, skip_count, was_cancelled)
}

// ── Shared helpers ──────────────────────────────────────────────

/// Null device path for two-pass first-pass output.
#[cfg(windows)]
const NULL_DEVICE: &str = "NUL";
#[cfg(not(windows))]
const NULL_DEVICE: &str = "/dev/null";

/// Result from running an ffmpeg child with progress tracking.
struct FfmpegRunResult {
    exit_code: i32,
    was_cancelled_current: bool,
    was_cancelled_all: bool,
    frame_count: u64,
}

/// Build two-pass argument lists directly from components (#5).
/// Instead of cloning the base args and inserting at arbitrary positions,
/// this reconstructs the arg list with pass flags in the correct place.
///
/// For pass 1: strips the output path and replaces it with -f <fmt> NUL,
/// adds -an -sn (no audio/subs for analysis pass), and inserts -pass 1.
/// For pass 2: inserts -pass 2 and -passlogfile before the output path.
fn build_two_pass_args(
    base_args: &[String],
    pass_num: u8,
    passlog_prefix: &str,
    container_fmt: &str,
) -> Vec<String> {
    // The output path is always the last element in the base args
    let output_path = base_args.last().map(|s| s.as_str()).unwrap_or("");
    let args_without_output = &base_args[..base_args.len().saturating_sub(1)];

    let mut args: Vec<String> = Vec::with_capacity(base_args.len() + 8);
    args.extend(args_without_output.iter().cloned());

    // Insert pass flags before the output
    args.extend([
        "-pass".into(),
        pass_num.to_string(),
        "-passlogfile".into(),
        passlog_prefix.to_string(),
    ]);

    if pass_num == 1 {
        // Pass 1: analysis only - no audio/subs, output to null device
        args.extend([
            "-an".into(),
            "-sn".into(),
            "-f".into(),
            container_fmt.into(),
            NULL_DEVICE.into(),
        ]);
    } else {
        // Pass 2: full encode to the real output path
        args.push(output_path.to_string());
    }

    args
}

/// Context for a single `run_ffmpeg_with_progress` invocation, grouping
/// the fields that stay constant across passes within one file.
struct FfmpegRunContext<'a> {
    low_priority: bool,
    stderr_log: Option<SharedStderrLog>,
    stderr_label: &'a str,
    sink: &'a dyn EventSink,
    batch_control: &'a dyn BatchControl,
}

/// How long an encode may show no progress before it is taken to be stuck.
/// `HISTV_STALL_SECS` shortens it for tests.
fn stall_limit() -> std::time::Duration {
    let secs = std::env::var("HISTV_STALL_SECS")
        .ok()
        .and_then(|v| v.parse().ok());
    std::time::Duration::from_secs(secs.unwrap_or(600))
}

/// Spawn ffmpeg with the given args, stream stderr for progress, handle
/// pause/cancel, and return the result. Extracted to avoid duplicating the
/// poll loop for two-pass encoding and software fallback.
///
/// `ctx.stderr_log` is an optional shared batch log file. When provided, all
/// ffmpeg stderr output is appended there. `ctx.stderr_label` is written into
/// the separator header (typically the filename being encoded).
async fn run_ffmpeg_with_progress(
    args: &[String],
    file_duration: f64,
    pass: Option<(u8, u8)>,
    ctx: &FfmpegRunContext<'_>,
) -> Result<FfmpegRunResult, String> {
    let mut cmd = ffbin::ffmpeg_command();
    cmd.args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());

    // Set below-normal priority on the ffmpeg child process
    if ctx.low_priority {
        #[cfg(target_os = "windows")]
        {
            // BELOW_NORMAL_PRIORITY_CLASS | CREATE_NO_WINDOW
            const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x00004000;
            const CREATE_NO_WINDOW: u32 = 0x08000000;
            cmd.creation_flags(BELOW_NORMAL_PRIORITY_CLASS | CREATE_NO_WINDOW);
        }
    }

    let mut child = cmd
        .spawn()
        .map_err(|e| format!("Failed to launch ffmpeg: {e}"))?;

    // On Unix, renice the child after spawn (avoids libc dependency)
    #[cfg(unix)]
    if ctx.low_priority {
        if let Some(pid) = child.id() {
            let _ = std::process::Command::new("renice")
                .args(["-n", "10", "-p", &pid.to_string()])
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status();
        }
    }

    ctx.sink
        .log(&format!("  ffmpeg PID: {}", child.id().unwrap_or(0)));

    // Stream stderr for progress using a blocking thread, with log capture
    let progress = FfmpegProgress::new();
    let stderr_thread = child.stderr.take().map(|stderr| {
        spawn_stderr_reader(stderr, &progress, ctx.stderr_log.clone(), ctx.stderr_label)
    });

    // Poll for cancellation/pause while waiting for ffmpeg, and emit progress
    let mut last_progress_emit = std::time::Instant::now() - std::time::Duration::from_millis(500);
    // A deadlocked ffmpeg can go on reporting the same position, so progress
    // is the position, the frame count or the output file changing.
    let stall = stall_limit();
    let output = args.last().map(std::path::Path::new);
    let written = || {
        output
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| (m.len(), m.modified().ok()))
    };
    let mut mark = (0.0, 0, written());
    let mut idle = crate::stall::Stall::new(stall, std::time::Instant::now());
    loop {
        match child.try_wait() {
            Ok(Some(_)) => break,
            Ok(None) => {}
            Err(_) => break,
        }
        let now_mark = (progress.secs(), progress.frames(), written());
        if now_mark != mark {
            mark = now_mark;
            idle.reset(std::time::Instant::now());
        } else if idle.is_stuck(std::time::Instant::now(), || crate::stall::work(&child)) {
            // SIGKILL: a stuck ffmpeg ignores "q" and SIGTERM.
            let _ = child.kill().await;
            ctx.sink.log(&format!(
                "  ERROR: ffmpeg made no progress for {} seconds and was stopped",
                stall.as_secs()
            ));
            break;
        }
        if ctx.batch_control.should_cancel_current() || ctx.batch_control.should_cancel_all() {
            if let Some(mut stdin) = child.stdin.take() {
                use tokio::io::AsyncWriteExt;
                let _ = stdin.write_all(b"q").await;
                let _ = stdin.flush().await;
            }
            let graceful =
                tokio::time::timeout(std::time::Duration::from_secs(5), child.wait()).await;
            if graceful.is_err() {
                let _ = child.kill().await;
            }
            break;
        }

        // Time spent paused is not a stall.
        if crate::suspend::while_paused(child.id(), ctx.batch_control).await {
            idle.reset(std::time::Instant::now());
        }

        if file_duration > 0.0 {
            let now = std::time::Instant::now();
            if now.duration_since(last_progress_emit).as_millis() >= 250 {
                let secs = progress.secs();
                if secs > 0.0 {
                    let pct = (secs / file_duration * 100.0).min(100.0);
                    ctx.sink.file_progress(pct, secs, file_duration, pass);
                    last_progress_emit = now;
                }
            }
        }

        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    let exit_status = child.wait().await;

    // Join stderr thread and emit final progress
    if let Some(handle) = stderr_thread {
        let _ = handle.join();
    }
    if file_duration > 0.0 {
        ctx.sink
            .file_progress(100.0, file_duration, file_duration, pass);
    }

    let exit_code = exit_status.map(|s| s.code().unwrap_or(-1)).unwrap_or(-1);
    let final_frames = progress.frames();

    Ok(FfmpegRunResult {
        exit_code,
        was_cancelled_current: ctx.batch_control.should_cancel_current(),
        was_cancelled_all: ctx.batch_control.should_cancel_all(),
        frame_count: final_frames,
    })
}

// ── Precision mode helpers ─────────────────────────────────────

/// Detect total system RAM in gigabytes (approximate, zero-dependency).
/// Result is cached after the first call to avoid spawning subprocesses
/// (macOS uses `sysctl`) on every invocation.
pub fn get_system_ram_gb() -> u64 {
    static CACHE: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *CACHE.get_or_init(get_system_ram_gb_inner)
}

fn get_system_ram_gb_inner() -> u64 {
    #[cfg(target_os = "windows")]
    {
        use std::mem;
        #[repr(C)]
        struct MemoryStatusEx {
            dw_length: u32,
            dw_memory_load: u32,
            ull_total_phys: u64,
            ull_avail_phys: u64,
            ull_total_page_file: u64,
            ull_avail_page_file: u64,
            ull_total_virtual: u64,
            ull_avail_virtual: u64,
            ull_avail_extended_virtual: u64,
        }
        extern "system" {
            fn GlobalMemoryStatusEx(lp_buffer: *mut MemoryStatusEx) -> i32;
        }
        // SAFETY: `status` is zero-initialised with the correct `dw_length`,
        // and `GlobalMemoryStatusEx` only writes within that fixed-size struct.
        // Called on the main thread with no concurrent mutation of `status`.
        unsafe {
            let mut status: MemoryStatusEx = mem::zeroed();
            status.dw_length = mem::size_of::<MemoryStatusEx>() as u32;
            if GlobalMemoryStatusEx(&mut status) != 0 {
                return status.ull_total_phys / (1024 * 1024 * 1024);
            }
        }
        0
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(contents) = std::fs::read_to_string("/proc/meminfo") {
            for line in contents.lines() {
                if line.starts_with("MemTotal:") {
                    let kb: u64 = line
                        .split_whitespace()
                        .nth(1)
                        .and_then(|s| s.parse().ok())
                        .unwrap_or(0);
                    return kb / (1024 * 1024);
                }
            }
        }
        0
    }
    #[cfg(target_os = "macos")]
    {
        let output = std::process::Command::new("sysctl")
            .args(["-n", "hw.memsize"])
            .output();
        if let Ok(o) = output {
            let s = String::from_utf8_lossy(&o.stdout);
            let bytes: u64 = s.trim().parse().unwrap_or(0);
            return bytes / (1024 * 1024 * 1024);
        }
        0
    }
    #[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
    {
        0
    }
}

/// Determine the optimal rc-lookahead value based on available system RAM (#3).
/// Accepts a pre-cached RAM value to avoid re-querying the OS.
/// Returns 0 to leave ffmpeg's default, or a value up to 250.
/// Only meaningful for single-pass CRF - two-pass already has full-file data.
pub fn lookahead_for_ram_with_cache(ram_gb: u64) -> u32 {
    if ram_gb >= 16 {
        250
    } else if ram_gb >= 8 {
        120
    } else {
        0 // low RAM - precision mode uses two-pass instead of lookahead
    }
}

/// Returns true if the system has insufficient RAM for extended lookahead (#3).
/// Accepts a pre-cached RAM value.
pub fn precision_needs_two_pass_with_ram(ram_gb: u64) -> bool {
    ram_gb < 8
}

/// Configuration for a CRF viability probe.
pub struct CrfProbeConfig<'a> {
    pub input_path: &'a str,
    pub duration_secs: f64,
    pub video_args: &'a [String],
    pub pix_fmt: &'a str,
    pub threads: u32,
    pub low_priority: bool,
    pub stderr_log: Option<SharedStderrLog>,
}

/// Probe CRF viability by encoding three 10-second samples from 25%, 50%,
/// and 75% through the file and returning the average output bitrate in Mbps.
///
/// The sink receives progress updates as "Probing 1/3", "Probing 2/3", etc.
/// via batch_status. Returns None if the file is too short to sample (<120s)
/// or if any sample encode fails.
pub async fn probe_crf_viability(
    config: &CrfProbeConfig<'_>,
    sink: &dyn EventSink,
    batch_control: &dyn BatchControl,
) -> Option<f64> {
    if config.duration_secs < MIN_PROBE_DURATION_SECS {
        sink.log("  Precision probe: file too short, skipping viability check");
        return None;
    }

    let sample_duration = PROBE_SAMPLE_DURATION_SECS;
    let seek_points = PROBE_SEEK_POINTS;
    let mut total_bits: f64 = 0.0;
    let mut total_sample_secs: f64 = 0.0;

    for (i, &fraction) in seek_points.iter().enumerate() {
        if batch_control.should_cancel_current() || batch_control.should_cancel_all() {
            return None;
        }

        let seek_secs = config.duration_secs * fraction;
        let sample_num = i + 1;
        sink.batch_status(&format!(
            "Probing CRF viability ({}/{})",
            sample_num,
            seek_points.len()
        ));
        sink.file_progress(
            (sample_num as f64 - 1.0) / seek_points.len() as f64 * 100.0,
            0.0,
            0.0,
            Some((sample_num as u8, seek_points.len() as u8)),
        );

        // Build sample encode args: seek, duration limit, video only, temp output.
        // NamedTempFile auto-deletes on drop; we keep it alive for stat then let it drop.
        let tmp_file = match tempfile::Builder::new()
            .prefix("histv_crf_probe_")
            .suffix(".mkv")
            .tempfile()
        {
            Ok(f) => f,
            Err(e) => {
                sink.log(&format!("  Precision probe: temp file error: {e}"));
                return None;
            }
        };
        let tmp_str = tmp_file.path().to_string_lossy().to_string();

        let mut args: Vec<String> = vec![
            "-y".into(),
            "-ss".into(),
            format!("{:.2}", seek_secs),
            "-t".into(),
            format!("{:.2}", sample_duration),
            "-i".into(),
            config.input_path.to_string(),
            "-map".into(),
            "0:v:0".into(),
            "-an".into(),
            "-sn".into(),
        ];
        if config.threads > 0 {
            args.extend(vec!["-threads".into(), config.threads.to_string()]);
        }
        args.extend(config.video_args.iter().cloned());
        args.extend(vec!["-pix_fmt".into(), config.pix_fmt.to_string()]);
        args.push(tmp_str.clone());

        let probe_label = format!("probe_{}", sample_num);
        let probe_ctx = FfmpegRunContext {
            low_priority: config.low_priority,
            stderr_log: config.stderr_log.clone(),
            stderr_label: &probe_label,
            sink,
            batch_control,
        };
        let result = run_ffmpeg_with_progress(
            &args,
            sample_duration,
            Some((sample_num as u8, seek_points.len() as u8)),
            &probe_ctx,
        )
        .await;

        match result {
            Ok(r) if r.was_cancelled_current || r.was_cancelled_all => {
                return None;
            }
            Ok(r) if r.exit_code != 0 => {
                sink.log(&format!(
                    "  Precision probe: sample {} failed (exit code {})",
                    sample_num, r.exit_code
                ));
                return None;
            }
            Err(e) => {
                sink.log(&format!(
                    "  Precision probe: sample {} error: {}",
                    sample_num, e
                ));
                return None;
            }
            _ => {}
        }

        // Stat the sample output to get its size (file auto-cleaned on drop)
        let sample_size = std::fs::metadata(tmp_file.path())
            .map(|m| m.len())
            .unwrap_or(0);

        if sample_size == 0 {
            sink.log(&format!(
                "  Precision probe: sample {} produced empty output",
                sample_num
            ));
            return None;
        }

        total_bits += sample_size as f64 * 8.0;
        total_sample_secs += sample_duration;
    }

    sink.file_progress(100.0, 0.0, 0.0, None);

    if total_sample_secs > 0.0 {
        let avg_bps = total_bits / total_sample_secs;
        let avg_mbps = avg_bps / 1_000_000.0;
        sink.log(&format!(
            "  Precision probe: estimated CRF bitrate {:.2}Mbps",
            avg_mbps
        ));
        Some(avg_mbps)
    } else {
        None
    }
}

/// AVI and MPEG program streams give some pictures no display time, and a copy
/// of those needs ffmpeg to work it out, seen on ffmpeg 4.4 to 8.1.
///
/// MPEG-1, MPEG-2 and MPEG-4 only: on 4.4 to 8.1 H.264 in AVI loses a
/// picture's length of sync with it, and packed B-frames come out of order.
async fn keep_picture_times(args: &mut Vec<String>, source: &str) {
    if !args.windows(2).any(|w| w == ["-c:v", "copy"]) {
        return;
    }
    let path = std::path::Path::new(source);
    let how = ["-show_entries", "format=format_name:stream=codec_name"];
    let Ok(found) = crate::probe::picture_json(path, &how).await else {
        return;
    };
    let format = found["format"]["format_name"].as_str();
    let container = matches!(format, Some("avi" | "mpeg"));
    let codec = match found["streams"][0]["codec_name"].as_str() {
        Some("mpeg1video" | "mpeg2video") => true,
        Some("mpeg4") => !marked_packed(path),
        _ => false,
    };
    let input = args.iter().position(|a| a == "-i");
    if let Some(at) = input.filter(|_| container && codec) {
        args.splice(at..at, ["-fflags".into(), "+genpts".into()]);
    }
}

/// Whether the opening of `path` holds the mark DivX and Xvid leave on packed
/// B-frames: "DivX", a version and build, then "p". A file that cannot be read
/// counts as marked.
pub(crate) fn marked_packed(path: &std::path::Path) -> bool {
    use std::io::Read;
    let mut head = Vec::new();
    let read = std::fs::File::open(path).and_then(|f| f.take(1 << 20).read_to_end(&mut head));
    if read.is_err() {
        return true;
    }
    head.windows(4).enumerate().any(|(at, w)| {
        let mark = head[at..].iter().take_while(|b| b.is_ascii_alphanumeric());
        w == b"DivX" && mark.last() == Some(&b'p')
    })
}

/// The pictures a second ffmpeg times an encode of `source` by.
async fn picture_grid(source: &std::path::Path, control: &dyn BatchControl) -> Option<f64> {
    let mut cmd = ffbin::ffmpeg_command();
    cmd.args(["-v", "error", "-nostdin"]);
    cmd.args(crate::late_tracks::input_args(source));
    cmd.arg("-i").arg(source);
    cmd.args(["-map", "0:V:0", "-frames:v", "1", "-f", "framecrc", "-"]);
    let mut grid = None;
    let read = crate::completeness::run(cmd, false, control, |line| {
        let tick = line.strip_prefix("#tb 0: ").and_then(|t| t.split_once('/'));
        if let Some((num, den)) = tick {
            let parts = (num.parse::<f64>(), den.parse::<f64>());
            if let (Ok(num), Ok(den)) = parts {
                grid = (num > 0.0).then(|| den / num);
            }
        }
    });
    read.await.ok()?;
    grid
}

/// Has ffmpeg time the pictures as finely as they are, instead of dropping
/// those that fall between two of its grid. The encoder still takes its frame
/// rate, not this time base, for rate control. ffmpeg before 5.1 has no
/// `-fps_mode`, and 6.0 still takes `-vsync`. NVENC before ffmpeg 7.1 counts
/// its B-frame delay in ticks of the time base (nvenc.c, fixed by 670ff6c7ce0c),
/// which puts pictures out of order on this one, so it gets no B-frames there.
fn keep_every_picture(args: &mut Vec<String>, major: Option<u32>) {
    if let Some(at) = args.iter().position(|a| a == "-vsync") {
        args.drain(at..at + 2);
    }
    let mode = if major.is_some_and(|m| m < 6) {
        "-vsync"
    } else {
        "-fps_mode"
    };
    let timing = [mode, "vfr", "-enc_time_base:v", "1/90000"].map(String::from);
    insert_before_output(args, &timing);
    let nvenc = args
        .windows(2)
        .any(|w| w[0] == "-c:v" && w[1].ends_with("_nvenc"));
    if nvenc && major.is_none_or(|m| m < 8) {
        match args.iter().position(|a| a == "-bf") {
            Some(at) => args[at + 1] = "0".into(),
            None => insert_before_output(args, &["-bf".into(), "0".into()]),
        }
    }
}

/// The arguments that carry the tags of `source` into an output of `ext`, and
/// for Matroska those that convert its timed text. A source whose tags cannot
/// be read gets none, and the completeness check reads it again.
async fn tag_args(source: &str, ext: &str) -> Vec<String> {
    let Ok(tags) = crate::tags::read(std::path::Path::new(source)).await else {
        return Vec::new();
    };
    let mp4 = ext == "mp4";
    let mut args = crate::tags::carry_args(&tags, mp4);
    if !mp4 {
        args.extend(timed_text_args(&tags));
    } else if tags.late_picture && !tags.hidden_start && writes_timed_text(&tags) {
        // A line timed before the picture would otherwise move every line
        // early. With hidden packets this would show them again.
        args.extend(["-avoid_negative_ts".into(), "make_zero".into()]);
        // With no sound, ffmpeg 4.4 and 6.1 repeat the first picture back to
        // the file's start. ffmpeg 9 refuses `-vsync`.
        if tags.of('a').next().is_none() && ffmpeg_major().await.is_some_and(|m| m < 8) {
            args.extend(["-vsync".into(), "vfr".into()]);
        }
    }
    args
}

/// Whether `tags` has subtitles that MP4 takes, as timed text.
fn writes_timed_text(tags: &crate::tags::Tags) -> bool {
    let bitmap = crate::completeness::BITMAP_SUBTITLES;
    let text = |t: &crate::tags::Track| !bitmap.contains(&t.codec.as_str());
    tags.of('s').any(text)
}

/// Matroska cannot hold MP4 timed text (mov_text): the arguments that convert
/// those subtitle tracks to SRT. A per-track codec wins over "-c:s copy".
fn timed_text_args(tags: &crate::tags::Tags) -> Vec<String> {
    tags.of('s')
        .enumerate()
        .filter(|(_, track)| track.codec == "mov_text")
        .flat_map(|(i, _)| [format!("-c:s:{i}"), "srt".to_string()])
        .collect()
}

/// Keeps the source's Dolby Vision record out of a re-encode that has none of
/// its data. MP4 takes the record only under "-strict unofficial"; Matroska
/// takes it regardless, so it is voided afterwards, which needs no checksums.
fn no_dovi_record_args(args: &mut Vec<String>) {
    if args.last().is_some_and(|o| o.ends_with(".mkv")) {
        insert_before_output(args, &["-write_crc32".into(), "0".into()]);
    } else if let Some(i) = args.iter().position(|a| a == "-strict") {
        args.drain(i..(i + 2).min(args.len()));
    }
}

fn insert_before_output(args: &mut Vec<String>, more: &[String]) {
    let at = args.len().saturating_sub(1);
    args.splice(at..at, more.iter().cloned());
}

/// The options that give `encoder` the source's static HDR values, wherever it
/// takes them.
async fn hdr_static_args(source: &str, encoder: &str, control: &dyn BatchControl) -> Vec<String> {
    let path = std::path::Path::new(source);
    let read = crate::hdr_static::read(path, control);
    match crate::completeness::once(path, "hdr static".into(), control, read).await {
        Ok(had) if !had.is_empty() => takes(encoder, had.encoder_args(encoder), control).await,
        _ => Vec::new(),
    }
}

/// `args`, or nothing for a libsvtav1 too old to know the option, which would
/// refuse the whole encode.
async fn takes(encoder: &str, args: Vec<String>, control: &dyn BatchControl) -> Vec<String> {
    if encoder != "libsvtav1" || args.is_empty() {
        return args;
    }
    let mut cmd = ffbin::ffmpeg_command();
    cmd.args(["-hide_banner", "-h", "encoder=libsvtav1"])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let run = crate::suspend::helper_output(&mut cmd);
    match crate::suspend::scope(control, run).await {
        Ok(help) if String::from_utf8_lossy(&help.stdout).contains("-svtav1-params") => args,
        _ => Vec::new(),
    }
}

/// Component parts for assembling an ffmpeg command line.
struct FfmpegAssemblyParts<'a> {
    input_path: &'a str,
    output_path: &'a str,
    video_args: &'a [&'a str],
    pix_fmt: &'a str,
    audio_map_args: &'a [String],
    audio_codec_args: &'a [String],
    is_image_source: bool,
    threads: u32,
    tonemap_filter: Option<&'a str>,
    codec_family: &'a str,
    /// Explicit colour metadata for VAAPI hwaccel decode which does not
    /// propagate colour primaries/transfer/matrix from input. Only set
    /// for the VAAPI hwaccel decode path; other paths propagate
    /// automatically and explicit flags cause haloing on PQ content.
    colour_args: Option<Vec<String>>,
    /// Size fix for a `hevc_vaapi` encode (`hevc_vaapi_size_fix`). None for
    /// other encoders.
    vaapi_size_fix: Option<&'a HevcVaapiSizeFix>,
    /// Decode in software even where VAAPI could decode on the device.
    software_decode: bool,
    /// The card chosen for this file. `None`: the one detection passed on.
    render_node: Option<&'a str>,
}

/// Whether VAAPI can be trusted to decode a source on the device, for a 10-bit
/// encode. An unknown format is left to the device.
fn vaapi_decodes(codec: &str, pix_fmt: &str) -> bool {
    !crate::probe::is_high_bit_depth(pix_fmt)
        || (matches!(codec, "hevc" | "vp9" | "av1") && pix_fmt == "yuv420p10le")
}

/// Assemble the full ffmpeg argument list from its component parts.
/// Used by both the primary encode and the software-fallback path
/// to avoid duplicating the invocation pattern.
fn assemble_ffmpeg_args(parts: &FfmpegAssemblyParts<'_>) -> Vec<String> {
    // A tonemap filter requires an encode — ffmpeg cannot apply `-vf`
    // when the video stream is being copied (`-c:v copy -vf ...` fails
    // with EINVAL, exit 234). The caller must rewrite the decision to
    // a transcode before assembling. Guarded with debug_assert so
    // future call sites can't reintroduce the contradiction silently.
    debug_assert!(
        !(parts.tonemap_filter.is_some()
            && parts
                .video_args
                .windows(2)
                .any(|w| w[0] == "-c:v" && w[1] == "copy")),
        "assemble_ffmpeg_args: tonemap_filter is incompatible with -c:v copy"
    );

    // Detect encoder type from video_args for hardware device init.
    // video_args layout: ["-c:v", "<encoder_name>", ...]
    let encoder_name = parts
        .video_args
        .windows(2)
        .find(|w| w[0] == "-c:v")
        .map(|w| w[1]);

    let mut hw_device_init: Vec<String> = Vec::new();
    let mut hw_upload_filter: Option<String> = None;
    // When true, decode the input on the VAAPI device and keep frames on
    // the GPU, avoiding the broken software→hwupload path for 10-bit.
    let mut vaapi_hwaccel_decode = false;

    #[cfg(target_os = "linux")]
    let chosen_node = |enc: &str| {
        parts
            .render_node
            .map(str::to_string)
            .or_else(|| render_node_for(enc))
    };

    if let Some(enc) = encoder_name {
        #[cfg(target_os = "linux")]
        if is_vaapi_encoder(enc) {
            if let Some(render_node) = chosen_node(enc) {
                // 10-bit (HDR/DV preservation): the software-decode +
                // format=p010le,hwupload path silently produces green or
                // corrupt frames on AMD VAAPI because hwupload cannot
                // correctly create a P010 VAAPI surface from a software
                // p010le frame. Instead, decode on the VAAPI device with
                // -hwaccel vaapi and keep frames on the GPU throughout.
                // This requires the input codec to be VAAPI-decodable
                // (HEVC Main 10 is supported on AMD).
                //
                // 8-bit (SDR): the format=nv12,hwupload path works
                // correctly because NV12 is the standard VAAPI surface
                // format. Use -vaapi_device + hwupload as before.
                //
                // When a tonemap filter is present, frames must come back
                // to CPU for the tonemap. In that case hwaccel decode
                // can't keep frames on GPU, so use hwupload after the
                // tonemap filter, in the output's bit depth.
                if parts.pix_fmt == "p010le"
                    && parts.tonemap_filter.is_none()
                    && !parts.software_decode
                {
                    hw_device_init = vec![
                        "-hwaccel".into(),
                        "vaapi".into(),
                        "-hwaccel_device".into(),
                        render_node,
                        "-hwaccel_output_format".into(),
                        "vaapi".into(),
                    ];
                    vaapi_hwaccel_decode = true;
                    // AMD VAAPI requires an explicit scale_vaapi filter to
                    // force the P010 surface format between decoder and
                    // encoder. Without it, the encoder may receive surfaces
                    // in an unexpected format and produce green/corrupt
                    // frames despite the container reporting Main 10.
                    hw_upload_filter = Some("scale_vaapi=format=p010".into());
                } else {
                    hw_device_init = vec!["-vaapi_device".into(), render_node];
                    hw_upload_filter = Some(if parts.pix_fmt == "p010le" {
                        "format=p010,hwupload".into()
                    } else {
                        "format=nv12,hwupload".into()
                    });
                    // The size-fix pad runs on software frames, before the upload.
                    if let Some(pad) = parts.vaapi_size_fix.and_then(|f| f.pad.as_deref()) {
                        hw_upload_filter = hw_upload_filter.map(|upload| format!("{pad},{upload}"));
                    }
                }
            } else {
                // No render node found - VAAPI cannot work without one.
                // test_encode() already gates encoder detection on this, so
                // reaching here means the queue was built when a GPU was
                // present but it has since disappeared (hot-unplug, driver
                // reload). Emit an explicit marker so the failure is
                // diagnosable from ffmpeg stderr; ffmpeg will fail quickly
                // because `-c:v hevc_vaapi` without `-vaapi_device` errors
                // out immediately.
                hw_device_init = vec!["-vaapi_device".into(), "/dev/dri/renderD_missing".into()];
            }
        }
        #[cfg(target_os = "linux")]
        if is_qsv_encoder(enc) {
            // The session is derived from the VAAPI device of the node detection
            // passed on: `-qsv_device` after `-init_hw_device` is ignored.
            if let Some(render_node) = chosen_node(enc) {
                hw_device_init = vec![
                    "-init_hw_device".into(),
                    format!("vaapi=va:{render_node}"),
                    "-init_hw_device".into(),
                    "qsv=qs@va".into(),
                    "-filter_hw_device".into(),
                    "qs".into(),
                ];
            } else {
                // No render node - QSV cannot work without an Intel GPU.
                // Emit a sentinel so ffmpeg fails with a clear message.
                hw_device_init = vec![
                    "-init_hw_device".into(),
                    "qsv=qs_child_device_missing".into(),
                ];
            }
            let upload_fmt = if parts.pix_fmt == "p010le" {
                "format=p010le,hwupload=extra_hw_frames=64"
            } else {
                "format=nv12,hwupload=extra_hw_frames=64"
            };
            hw_upload_filter = Some(upload_fmt.into());
        }
    }

    let mut args: Vec<String> = vec![
        "-err_detect".into(),
        "ignore_err".into(),
        "-probesize".into(),
        "100M".into(),
        "-analyzeduration".into(),
        "100M".into(),
        "-y".into(),
    ];

    // Hardware device init must come before -i
    args.extend(hw_device_init);

    // A later option overrides an earlier one.
    args.extend(crate::late_tracks::input_args(std::path::Path::new(
        parts.input_path,
    )));

    args.extend(vec![
        "-i".into(),
        parts.input_path.to_string(),
        "-map".into(),
        "0:v:0".into(),
    ]);

    // Thread limit (0 = ffmpeg default / auto)
    if parts.threads > 0 {
        args.extend(vec!["-threads".into(), parts.threads.to_string()]);
    }

    if parts.is_image_source {
        // GIF/APNG: no audio or subtitle streams, pad odd dimensions,
        // force yuv420p (GIF decodes to rgb24/rgba).
        args.extend(vec!["-an".into(), "-sn".into()]);
        args.extend(parts.video_args.iter().map(|s| s.to_string()));
        args.extend(vec![
            "-vf".into(),
            "pad=ceil(iw/2)*2:ceil(ih/2)*2".into(),
            "-pix_fmt".into(),
            "yuv420p".into(),
        ]);
    } else {
        // Normal video: per-stream audio maps + subtitle passthrough
        args.extend_from_slice(parts.audio_map_args);
        args.extend(parts.video_args.iter().map(|s| s.to_string()));
        // Build the video filter chain. For VAAPI/QSV encoders the frames
        // must be uploaded to the hardware device; chain hwupload after any
        // tonemap filter so the tonemap runs on CPU and hwupload moves the
        // result to the GPU.
        //
        // When VAAPI hwaccel decode is used (10-bit HDR/DV without tonemap),
        // frames are already on the GPU as VAAPI surfaces. An explicit
        // scale_vaapi filter forces P010 surface format between decoder and
        // encoder (AMD VAAPI produces green frames without it). -pix_fmt must
        // not be set (the encoder auto-negotiates from the VAAPI surface).
        if let Some(filter) = parts.tonemap_filter {
            if let Some(hw_filter) = &hw_upload_filter {
                args.extend(vec!["-vf".into(), format!("{filter},{hw_filter}")]);
            } else {
                args.extend(vec!["-vf".into(), filter.to_string()]);
            }
        } else if let Some(hw_filter) = &hw_upload_filter {
            args.extend(vec!["-vf".into(), hw_filter.clone()]);
        }
        if !vaapi_hwaccel_decode {
            // When using hwaccel decode, the encoder receives frames in
            // VAAPI surface format and auto-negotiates; setting -pix_fmt
            // would force an incorrect software→hw format conversion.
            args.extend(vec!["-pix_fmt".into(), parts.pix_fmt.to_string()]);
        }
        args.extend_from_slice(parts.audio_codec_args);
        // Subtitle handling: MP4 only supports mov_text (timed text).
        // Using `-c:s mov_text` converts text-based subs (SRT, ASS) and
        // fails on picture subs (PGS, DVB), which the encode loop leaves
        // out. MKV supports all subtitle codecs as-is.
        if parts.output_path.ends_with(".mp4") {
            args.extend(vec![
                "-map".into(),
                "0:s?".into(),
                "-c:s".into(),
                "mov_text".into(),
            ]);
        } else {
            args.extend(vec![
                "-map".into(),
                "0:s?".into(),
                "-c:s".into(),
                "copy".into(),
                // Keep every subtitle track's flags as in the source. Any
                // -disposition option stops ffmpeg marking the first track
                // "default" when none is, and "+0" changes no flag.
                "-disposition:s:0".into(),
                "+0".into(),
                // Attached files, such as the fonts subtitles use.
                "-map".into(),
                "0:t?".into(),
                "-c:t".into(),
                "copy".into(),
            ]);
        }
    }

    // MP4-specific muxing flags
    if parts.output_path.ends_with(".mp4") {
        args.extend(vec!["-movflags".into(), "+faststart".into()]);
        // HEVC in MP4: force hvc1 tag (parameter sets out-of-band).
        // ffmpeg defaults to hev1 (in-band parameter sets), which many
        // hardware decoders refuse or fallback from: Apple (macOS/iOS/Safari),
        // Android/MediaCodec, NVIDIA Shield, and Chrome on Windows via DXVA.
        // hvc1 is de facto standard for universal hardware compatibility.
        // Only for HEVC: ffmpeg 6.1 never exits when AV1 is given this tag, so
        // the encoder that runs decides too, whatever family was asked for.
        let writes_hevc = parts.video_args.windows(2).any(|a| {
            a[0] == "-c:v" && (matches!(a[1], "copy" | "libx265") || a[1].starts_with("hevc_"))
        });
        if parts.codec_family == "hevc" && writes_hevc {
            args.extend(vec!["-tag:v".into(), "hvc1".into()]);
        }
    }

    // Colour metadata must come before the output path. Only set for
    // VAAPI hwaccel decode, which does not propagate colour
    // primaries/transfer/matrix from the input; without explicit flags
    // the output has "unknown" colour and players misinterpret 10-bit
    // data as BT.709 SDR. For all other paths, ffmpeg propagates colour
    // metadata from the source automatically, and explicit flags cause
    // haloing around high-contrast text on PQ content.
    if let Some(colour) = &parts.colour_args {
        args.extend_from_slice(colour);
    }

    // hevc_vaapi: set the SPS conformance window to the picture.
    if let Some(fix) = parts.vaapi_size_fix {
        args.extend(vec!["-bsf:v".into(), fix.bsf.clone()]);
    }

    args.push(parts.output_path.to_string());
    args
}

/// Returns true if ffmpeg has an encoder for the given audio codec name.
/// Codecs like DTS and TrueHD are decode-only in ffmpeg.
fn has_ffmpeg_encoder(audio_codec: &str) -> bool {
    matches!(
        audio_codec,
        "ac3"
            | "eac3"
            | "aac"
            | "opus"
            | "vorbis"
            | "flac"
            | "mp3"
            | "mp2"
            | "pcm_s16le"
            | "pcm_s24le"
            | "pcm_s32le"
            | "pcm_f32le"
            | "pcm_f64le"
            | "pcm_s16be"
            | "pcm_s24be"
            | "pcm_s32be"
            | "pcm_mulaw"
            | "pcm_alaw"
    )
}

/// Map a codec name to its ffmpeg encoder name and optional max bitrate (kbps).
/// Returns (encoder_name, max_kbps) where max_kbps is None for unlimited.
fn ffmpeg_encoder_for_codec(codec: &str) -> (String, Option<u32>) {
    match codec {
        "opus" => ("libopus".to_string(), Some(512)),
        "vorbis" => ("libvorbis".to_string(), Some(500)),
        other => (other.to_string(), None),
    }
}

/// Returns true if the given audio codec can be muxed into an MP4 container.
fn is_mp4_compatible_audio(codec: &str) -> bool {
    matches!(
        codec,
        "aac" | "ac3" | "eac3" | "mp3" | "mp2" | "alac" | "pcm_s16le" | "pcm_s24le"
    )
}

/// Whether the output takes `stream` as it is.
fn copies_audio(
    stream: &crate::queue::AudioStreamInfo,
    strategy: &AudioStrategy,
    container_ext: &str,
) -> bool {
    stream.resample_to.is_none()
        && !stream.trimmed
        && match strategy {
            AudioStrategy::CopyCapped { cap_kbps } => {
                stream.bitrate_kbps <= *cap_kbps
                    && (container_ext != "mp4" || is_mp4_compatible_audio(&stream.codec))
            }
            AudioStrategy::CompatCapped { cap_kbps } => {
                stream.codec == "aac" && stream.bitrate_kbps <= *cap_kbps
            }
        }
}

/// Build per-stream audio arguments from pre-probed audio stream data (§6.2).
/// Uses AudioStrategy to determine copy/re-encode behaviour per stream.
/// `container_ext` is used to prevent MP4-incompatible codecs from being
/// copied or re-encoded into their original format (e.g. Opus in MP4).
pub(crate) fn build_audio_args_from_probe(
    audio_streams: &[crate::queue::AudioStreamInfo],
    strategy: &AudioStrategy,
    container_ext: &str,
    sink: &dyn EventSink,
) -> (Vec<String>, Vec<String>) {
    if audio_streams.is_empty() {
        sink.log("  WARNING: No audio streams found");
        return (Vec::new(), Vec::new());
    }

    let mut map_args = Vec::new();
    let mut codec_args = Vec::new();
    let mut output_idx: u32 = 0;

    for stream in audio_streams {
        // Unknown codecs can't be decoded or muxed - skip entirely.
        // Do NOT increment output_idx for skipped streams.
        if stream.codec == "unknown" {
            sink.log(&format!(
                "  WARNING: Audio {} has an unrecognised codec and will be excluded from the output",
                stream.index
            ));
            continue;
        }

        map_args.extend(["-map".into(), format!("0:a:{}", stream.index)]);

        // Check if copying this codec into the output container would be valid.
        let copy_safe = container_ext != "mp4" || is_mp4_compatible_audio(&stream.codec);
        let copies = copies_audio(stream, strategy, container_ext);

        match strategy {
            AudioStrategy::CopyCapped { cap_kbps } => {
                if copies {
                    codec_args.extend([format!("-c:a:{output_idx}"), "copy".into()]);
                    sink.log(&format!(
                        "  Audio {} : {} @ {}kbps - copying",
                        stream.index, stream.codec, stream.bitrate_kbps
                    ));
                } else {
                    let (target_codec, target_br) =
                        if copy_safe && has_ffmpeg_encoder(&stream.codec) {
                            let (enc_name, max_kbps) = ffmpeg_encoder_for_codec(&stream.codec);
                            let br = match max_kbps {
                                Some(max) if *cap_kbps > max => max,
                                _ => *cap_kbps,
                            };
                            (enc_name, br)
                        } else {
                            // Codec is either MP4-incompatible or has no ffmpeg encoder.
                            let fallback = "eac3";
                            if !copy_safe {
                                sink.log(&format!(
                                    "  Audio {} : {} is not supported in MP4, falling back to EAC3",
                                    stream.index, stream.codec
                                ));
                            } else {
                                sink.log(&format!(
                                    "  Audio {} : {} has no ffmpeg encoder, falling back to EAC3",
                                    stream.index, stream.codec
                                ));
                            }
                            (fallback.to_string(), *cap_kbps)
                        };
                    // A track encoded for its rate is not raised to the cap.
                    let target_br = match stream.bitrate_kbps {
                        had @ 1.. if stream.resample_to.is_some() || stream.trimmed => {
                            target_br.min(had)
                        }
                        _ => target_br,
                    };
                    codec_args.extend([
                        format!("-c:a:{output_idx}"),
                        target_codec.clone(),
                        format!("-b:a:{output_idx}"),
                        format!("{target_br}k"),
                    ]);
                    sink.log(&format!(
                        "  Audio {} : {} @ {}kbps - encoding to {} @ {}kbps",
                        stream.index, stream.codec, stream.bitrate_kbps, target_codec, target_br
                    ));
                }
            }
            AudioStrategy::CompatCapped { cap_kbps } => {
                if copies {
                    codec_args.extend([format!("-c:a:{output_idx}"), "copy".into()]);
                    sink.log(&format!(
                        "  Audio {} : AAC @ {}kbps - copying",
                        stream.index, stream.bitrate_kbps
                    ));
                } else {
                    let target_br = if stream.bitrate_kbps == 0 {
                        *cap_kbps
                    } else {
                        stream.bitrate_kbps.min(*cap_kbps)
                    };
                    codec_args.extend([
                        format!("-c:a:{output_idx}"),
                        "aac".to_string(),
                        format!("-b:a:{output_idx}"),
                        format!("{target_br}k"),
                    ]);
                    sink.log(&format!(
                        "  Audio {} : {} @ {}kbps - encoding to AAC @ {}kbps",
                        stream.index, stream.codec, stream.bitrate_kbps, target_br
                    ));
                }
            }
        }

        if let Some(rate) = stream.resample_to {
            // AC-3, E-AC-3 and the rest stop at 48 kHz.
            let aac = codec_args.iter().rev().nth(2).is_some_and(|c| c == "aac");
            let rate = if aac { rate } else { rate.min(48_000) };
            codec_args.extend([format!("-ar:a:{output_idx}"), rate.to_string()]);
        }

        // Given more than 5.1, ffmpeg 6.1 writes AC-3 and E-AC-3 as 5.0.
        let holds_51 = codec_args
            .iter()
            .rev()
            .take(6)
            .any(|a| a == "ac3" || a == "eac3");
        if holds_51 && stream.wide_lfe {
            codec_args.extend([format!("-ac:a:{output_idx}"), "6".into()]);
        }

        // Only increment after a stream is actually mapped (not skipped)
        output_idx += 1;
    }

    (map_args, codec_args)
}

/// Whether a finished batch is followed by its post-batch action. None follows
/// a cancelled batch.
pub fn post_batch_wanted(action: &str, cancelled: bool) -> bool {
    action != "None" && !cancelled
}

/// Run the command the user typed, through the system's shell, and log how it
/// ended. `command` must be their text and nothing else: no file names or
/// media metadata.
pub async fn run_custom_command(command: &str, sink: &dyn EventSink, cancel: &tokio::sync::Notify) {
    use tokio::io::AsyncReadExt;
    const TAIL: usize = 4096;
    if command.trim().is_empty() {
        return;
    }
    sink.log(&format!("[post-batch] Running: {command}"));
    #[cfg(unix)]
    let mut proc = {
        let mut proc = Command::new("sh");
        proc.args(["-c", command]);
        proc
    };
    // cmd does not read the quoting Rust would add to an argument.
    #[cfg(windows)]
    let mut proc = {
        let mut proc = Command::new("cmd");
        proc.raw_arg(format!("/S /C \"{command}\""));
        ffbin::hide_window(&mut proc);
        proc
    };
    proc.stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    // Its own group, so that a cancel reaches what the shell started.
    #[cfg(unix)]
    proc.process_group(0);
    let mut child = match proc.spawn() {
        Ok(child) => child,
        Err(e) => return sink.log(&format!("[post-batch] Could not run the command: {e}")),
    };
    let tail = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let reader = child.stderr.take().map(|mut stderr| {
        let tail = tail.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; TAIL];
            while let Ok(n @ 1..) = stderr.read(&mut buf).await {
                if let Ok(mut tail) = tail.lock() {
                    tail.extend_from_slice(&buf[..n]);
                    let excess = tail.len().saturating_sub(TAIL);
                    tail.drain(..excess);
                }
            }
        })
    });
    let status = tokio::select! {
        status = child.wait() => status,
        () = cancel.notified() => {
            kill_tree(child.id()).await;
            let _ = child.kill().await;
            sink.log("[post-batch] Command cancelled");
            return;
        }
    };
    // A program the command left running keeps the pipe open: do not wait.
    if let Some(reader) = reader {
        let _ = tokio::time::timeout(std::time::Duration::from_secs(1), reader).await;
    }
    match status {
        Ok(status) => match status.code() {
            Some(code) => sink.log(&format!("[post-batch] Command ended with exit code {code}")),
            None => sink.log(&format!("[post-batch] Command ended: {status}")),
        },
        Err(e) => sink.log(&format!("[post-batch] Could not wait for the command: {e}")),
    }
    let text = tail
        .lock()
        .map(|t| String::from_utf8_lossy(&t).trim_end().to_string())
        .unwrap_or_default();
    if !text.is_empty() {
        sink.log(&format!("[post-batch] Error output:\n{text}"));
    }
}

/// The app's post-batch commands, so that they can be cancelled or stopped.
#[derive(Default)]
pub struct PostCommand {
    cancel: tokio::sync::Notify,
    /// Read-held by each running command.
    running: tokio::sync::RwLock<()>,
}

impl PostCommand {
    pub async fn run(&self, command: &str, sink: &dyn EventSink) {
        let _running = self.running.read().await;
        run_custom_command(command, sink, &self.cancel).await;
    }

    pub fn cancel(&self) {
        self.cancel.notify_waiters();
    }

    /// Cancel, and return once the commands are dead, as when the app closes.
    pub async fn stop(&self) {
        self.cancel();
        drop(self.running.write().await);
    }
}

/// Kill the process `pid` and everything it started.
async fn kill_tree(pid: Option<u32>) {
    let Some(pid) = pid else { return };
    #[cfg(unix)]
    {
        extern "C" {
            fn kill(pid: i32, signal: i32) -> i32;
        }
        // A negative number is the whole group; 9 is SIGKILL.
        if let Ok(group @ 2..) = i32::try_from(pid) {
            unsafe { kill(-group, 9) };
        }
    }
    #[cfg(windows)]
    {
        let mut proc = Command::new("taskkill");
        proc.args(["/T", "/F", "/PID", &pid.to_string()]);
        ffbin::hide_window(&mut proc);
        let _ = proc.status().await;
    }
}

/// Execute a post-batch action (§7.6).
pub async fn execute_post_action(action: &str) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    let linux_user = std::env::var("USER").unwrap_or_default();

    let (cmd, args): (&str, Vec<&str>) = match action {
        #[cfg(target_os = "windows")]
        "Shutdown" => ("shutdown", vec!["/s", "/t", "0"]),
        #[cfg(target_os = "windows")]
        "Sleep" => ("rundll32", vec!["powrprof.dll,SetSuspendState", "0,1,0"]),
        #[cfg(target_os = "windows")]
        "Log Out" => ("shutdown", vec!["/l"]),

        #[cfg(target_os = "macos")]
        "Shutdown" => (
            "osascript",
            vec!["-e", "tell app \"System Events\" to shut down"],
        ),
        #[cfg(target_os = "macos")]
        "Sleep" => ("pmset", vec!["sleepnow"]),
        #[cfg(target_os = "macos")]
        "Log Out" => (
            "osascript",
            vec!["-e", "tell app \"System Events\" to log out"],
        ),

        #[cfg(target_os = "linux")]
        "Shutdown" => ("systemctl", vec!["poweroff"]),
        #[cfg(target_os = "linux")]
        "Sleep" => ("systemctl", vec!["suspend"]),
        #[cfg(target_os = "linux")]
        "Log Out" => ("loginctl", vec!["terminate-user", &linux_user]),

        _ => return Ok(()),
    };

    let mut proc = Command::new(cmd);
    proc.args(&args);
    ffbin::hide_window(&mut proc);
    proc.spawn()
        .map_err(|e| format!("Failed to execute {}: {}", action, e))?;

    Ok(())
}

// ── Shared ffmpeg stderr progress parser ──────────────────────

/// Atomic counters updated by the stderr reader thread.
/// `progress_secs` stores the bits of an f64 (via `f64::to_bits`).
/// `frame_count` stores the raw frame count.
pub struct FfmpegProgress {
    pub progress_secs: Arc<std::sync::atomic::AtomicU64>,
    pub frame_count: Arc<std::sync::atomic::AtomicU64>,
}

impl Default for FfmpegProgress {
    fn default() -> Self {
        Self::new()
    }
}

impl FfmpegProgress {
    pub fn new() -> Self {
        Self {
            progress_secs: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            frame_count: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        }
    }

    /// Read the current progress as seconds.
    pub fn secs(&self) -> f64 {
        f64::from_bits(
            self.progress_secs
                .load(std::sync::atomic::Ordering::Relaxed),
        )
    }

    /// Read the current frame count.
    pub fn frames(&self) -> u64 {
        self.frame_count.load(std::sync::atomic::Ordering::Relaxed)
    }
}

/// Convert a tokio async stderr to a std blocking stderr.
fn tokio_stderr_to_std(
    tokio_stderr: tokio::process::ChildStderr,
) -> Result<std::process::ChildStderr, String> {
    #[cfg(windows)]
    {
        let owned = tokio_stderr
            .into_owned_handle()
            .map_err(|e| format!("Failed to take stderr handle: {e}"))?;
        Ok(std::process::ChildStderr::from(owned))
    }
    #[cfg(unix)]
    {
        let owned = tokio_stderr
            .into_owned_fd()
            .map_err(|e| format!("Failed to take stderr fd: {e}"))?;
        Ok(std::process::ChildStderr::from(owned))
    }
}

/// Shared type for the per-batch stderr log that multiple stderr reader
/// threads can write to concurrently.
pub type SharedStderrLog = Arc<std::sync::Mutex<std::io::BufWriter<std::fs::File>>>;

/// Open (or create) a single timestamped ffmpeg stderr log file in
/// `output_dir/ffmpeg_logs/`. Intended to be called once per batch and
/// shared across all ffmpeg invocations in that batch via `Arc<Mutex<…>>`.
///
/// Returns `None` if the directory can't be created or the file can't be
/// opened.
pub fn open_stderr_log(output_dir: &std::path::Path) -> Option<SharedStderrLog> {
    let log_dir = output_dir.join("ffmpeg_logs");
    let _ = std::fs::create_dir_all(&log_dir);
    let filename = format!(
        "ffmpeg_stderr_{}.log",
        chrono::Local::now().format("%Y%m%d_%H%M%S")
    );
    let file = std::fs::File::create(log_dir.join(filename)).ok()?;
    Some(Arc::new(std::sync::Mutex::new(std::io::BufWriter::new(
        file,
    ))))
}

/// Clean up the `ffmpeg_logs` directory under `output_dir`:
///   1. Delete the file at `log_path` if it is empty (no stderr was captured).
///   2. Keep at most `max_logs` log files — oldest are deleted first.
pub fn cleanup_stderr_logs(
    output_dir: &std::path::Path,
    log_path: Option<&std::path::Path>,
    max_logs: usize,
) {
    // Remove the file if it is empty
    if let Some(p) = log_path {
        if let Ok(meta) = std::fs::metadata(p) {
            if meta.len() == 0 {
                let _ = std::fs::remove_file(p);
            }
        }
    }

    let log_dir = output_dir.join("ffmpeg_logs");
    if !log_dir.is_dir() {
        return;
    }

    // Collect .log files sorted oldest-first by modified time
    let mut entries: Vec<(std::time::SystemTime, std::path::PathBuf)> = std::fs::read_dir(&log_dir)
        .into_iter()
        .flatten()
        .filter_map(|e| e.ok())
        .filter(|e| {
            e.path()
                .extension()
                .map(|ext| ext == "log")
                .unwrap_or(false)
        })
        .filter_map(|e| {
            let modified = e.metadata().ok()?.modified().ok()?;
            Some((modified, e.path()))
        })
        .collect();
    entries.sort_by_key(|(t, _)| *t);

    // Delete oldest until at most max_logs remain
    while entries.len() > max_logs {
        let (_, path) = entries.remove(0);
        let _ = std::fs::remove_file(path);
    }
}

/// The count on an ffmpeg progress line, which pads it: `frame=  150 fps=`.
fn frame_count(line: &[u8]) -> Option<u64> {
    let at = line.windows(6).position(|w| w == b"frame=")?;
    let value = std::str::from_utf8(&line[at + 6..]).ok()?;
    value.split_whitespace().next()?.parse().ok()
}

/// Spawn a blocking thread that reads ffmpeg stderr, updates the
/// progress counters, and appends all output to the shared batch log
/// file. A separator header is written before the first byte so that
/// each invocation's output is distinguishable in the combined log.
///
/// `label` is included in the separator (typically the filename being
/// encoded).
pub fn spawn_stderr_reader(
    tokio_stderr: tokio::process::ChildStderr,
    progress: &FfmpegProgress,
    stderr_log: Option<SharedStderrLog>,
    label: &str,
) -> std::thread::JoinHandle<()> {
    let std_stderr = match tokio_stderr_to_std(tokio_stderr) {
        Ok(s) => s,
        Err(e) => {
            eprintln!("WARNING: Could not convert stderr for {label}: {e}");
            return std::thread::spawn(|| {});
        }
    };
    let progress_secs = Arc::clone(&progress.progress_secs);
    let frames = Arc::clone(&progress.frame_count);
    let label = label.to_owned();

    std::thread::spawn(move || {
        use std::io::{Read, Write};
        let mut reader = std::io::BufReader::new(std_stderr);
        let mut buf = [0u8; 4096];
        let mut line_buf = Vec::<u8>::with_capacity(256);

        // Write separator header into shared log
        if let Some(ref log) = stderr_log {
            if let Ok(mut w) = log.lock() {
                let _ = writeln!(
                    w,
                    "\n=== ffmpeg stderr [{}] [{}] ===",
                    label,
                    chrono::Local::now().format("%Y-%m-%d %H:%M:%S"),
                );
            }
        }

        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    // Write raw bytes to shared log file
                    if let Some(ref log) = stderr_log {
                        if let Ok(mut w) = log.lock() {
                            let _ = w.write_all(&buf[..n]);
                        }
                    }
                    for &byte in &buf[..n] {
                        if byte == b'\r' || byte == b'\n' {
                            if !line_buf.is_empty() {
                                if let Some(pos) = line_buf.windows(5).position(|w| w == b"time=") {
                                    let start = pos + 5;
                                    let end = line_buf[start..]
                                        .iter()
                                        .position(|&b| b == b' ' || b == b'\t')
                                        .map(|p| start + p)
                                        .unwrap_or(line_buf.len());
                                    if let Ok(s) = std::str::from_utf8(&line_buf[start..end]) {
                                        if let Some(secs) = parse_ffmpeg_time(s) {
                                            progress_secs.store(
                                                secs.to_bits(),
                                                std::sync::atomic::Ordering::Relaxed,
                                            );
                                        }
                                    }
                                }
                                if let Some(fc) = frame_count(&line_buf) {
                                    frames.store(fc, std::sync::atomic::Ordering::Relaxed);
                                }
                                line_buf.clear();
                            }
                        } else {
                            line_buf.push(byte);
                        }
                    }
                }
                Err(_) => break,
            }
        }
        // Flush on exit
        if let Some(ref log) = stderr_log {
            if let Ok(mut w) = log.lock() {
                let _ = w.flush();
            }
        }
    })
}

/// Parse ffmpeg's time= format "HH:MM:SS.ms" or "HH:MM:SS" into seconds.
pub fn parse_ffmpeg_time(s: &str) -> Option<f64> {
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() != 3 {
        return None;
    }
    let h: f64 = parts[0].parse().ok()?;
    let m: f64 = parts[1].parse().ok()?;
    let sec: f64 = parts[2].parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + sec)
}

/// Resolve the base directory for relative output paths.
/// On Linux/macOS: uses $OWD (set by AppImage to the launch directory),
/// then falls back to $HOME, then to the current directory.
/// On Windows: uses the executable's parent directory.
pub fn resolve_base_dir() -> std::path::PathBuf {
    #[cfg(target_os = "windows")]
    {
        // On Windows, CWD is typically the app's folder - but use exe dir to be safe
        if let Ok(exe) = std::env::current_exe() {
            if let Some(parent) = exe.parent() {
                return parent.to_path_buf();
            }
        }
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
    }

    #[cfg(not(target_os = "windows"))]
    {
        // $OWD is set by AppImage to the directory the user launched from
        if let Ok(owd) = std::env::var("OWD") {
            let p = std::path::PathBuf::from(&owd);
            if p.exists() {
                return p;
            }
        }
        // Fall back to $HOME
        if let Ok(home) = std::env::var("HOME") {
            let p = std::path::PathBuf::from(&home);
            if p.exists() {
                return p;
            }
        }
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
    }
}

/// Validate that `path` is usable as an output folder. Creates it if
/// it does not exist, then performs a write/remove round-trip to verify
/// the caller has write permission. Returns a human-readable error on
/// failure; callers translate this to their own error channel (CLI
/// eprintln+exit, GUI Tauri `Result<(), String>`).
///
/// Extracted from the duplicated blocks in `gui_commands::start_batch`
/// and `cli_main::run_batch` (#4c).
pub fn validate_output_folder(path: &std::path::Path) -> Result<(), String> {
    if !path.exists() {
        std::fs::create_dir_all(path)
            .map_err(|e| format!("Could not create output folder '{}': {e}", path.display()))?;
    }
    let test_path = path.join(".histv_write_test");
    std::fs::write(&test_path, b"")
        .map_err(|e| format!("Output folder '{}' is not writable: {e}", path.display()))?;
    let _ = std::fs::remove_file(&test_path);
    Ok(())
}

/// Stop a running batch for good, as when the app closes: ffmpeg is killed
/// and unfinished output removed. Ask the batch to cancel first, so that a
/// pending prompt returns.
pub async fn stop_batch(task: tokio::task::JoinHandle<()>) {
    task.abort();
    let _ = task.await;
}

#[cfg(test)]
mod tests {
    #[test]
    fn the_packed_mark_is_told_from_other_encoder_marks() {
        let file = tempfile::NamedTempFile::new().unwrap();
        for (mark, packed) in [
            ("DivX503b1393p", true),
            ("DivX503Build1393p", true),
            ("DivX503b1393", false),
            ("Lavc62.28.100", false),
        ] {
            std::fs::write(file.path(), format!("\0\0\x01\u{b2}{mark}\0\0")).unwrap();
            assert_eq!(super::marked_packed(file.path()), packed, "{mark}");
        }
    }

    use super::*;
    use crate::queue::AudioStreamInfo;
    use crate::test_helpers::RecordingSink;
    use crate::test_helpers::{default_encoders, default_settings, NoopSink};

    // ══════════════════════════════════════════════════════════════
    //  1. decide_encode_strategy
    // ══════════════════════════════════════════════════════════════

    #[test]
    fn vaapi_hdr10plus_needs_ffmpeg_7() {
        let banner = |v: &str| format!("ffmpeg version {v} Copyright (c) 2000-2026");
        assert_eq!(parse_ffmpeg_major(&banner("6.1.1-3ubuntu5")), Some(6));
        assert_eq!(parse_ffmpeg_major(&banner("n7.1.1-4-gabcdef")), Some(7));
        assert_eq!(parse_ffmpeg_major(&banner("N-117341-g1a2b3c4d5e")), None);
        assert!(vaapi_remux_unsafe("hevc_vaapi", Some(6)));
        assert!(!vaapi_remux_unsafe("hevc_vaapi", Some(7)));
        assert!(!vaapi_remux_unsafe("hevc_vaapi", None));
        assert!(!vaapi_remux_unsafe("hevc_nvenc", Some(6)));
    }

    /// A Dolby Vision file of `profile`, headed for `mode`, with the one row
    /// the pre-flight scan adds without MP4Box.
    fn rows_for(
        compat: Option<u8>,
        mode: &str,
        delete_source: bool,
        sdr: bool,
        missing: bool,
    ) -> Vec<String> {
        let probe = crate::test_helpers::synthetic_probe("hevc", 10.0, 60.0, true);
        let pending = QueueItemStatus::Pending;
        let mut item = crate::test_helpers::make_queue_item("a.mkv", pending, probe);
        item.probe.dovi_profile = Some(8);
        item.probe.dovi_bl_compat_id = compat;
        item.probe.has_hdr10plus = true;
        item.probe.pix_fmt = "yuv420p12le".into();
        let mut settings = default_settings();
        settings.output_mode = mode.into();
        settings.delete_source = delete_source;
        let out = OutputRange {
            compat: false,
            preserve_hdr: !sdr,
        };
        let mut warnings = Vec::new();
        if missing {
            warnings.push(PreflightWarning {
                file_name: "a.mkv".into(),
                source_type: "Dolby Vision Profile 8".into(),
                best_possible: "Full DV preservation".into(),
                actual_outcome: "HDR10 fallback (DV tools not found)".into(),
                missing_tool: Some("MP4Box".into()),
            });
        }
        mark_kept_originals(&mut warnings, &[item], out, &settings);
        warnings.into_iter().map(|w| w.actual_outcome).collect()
    }

    #[test]
    fn preflight_says_which_originals_cannot_be_converted() {
        assert_eq!(
            rows_for(None, "replace", false, false, true),
            ["HDR10 fallback (DV tools not found), not replaced if re-encoded"]
        );
        assert_eq!(
            rows_for(None, "folder", true, true, false),
            ["SDR conversion, original kept if re-encoded"]
        );
        assert!(rows_for(None, "folder", false, true, false).is_empty());
    }

    #[test]
    fn preflight_says_nothing_of_ordinary_losses() {
        // Depth beyond 10 bits, HDR10+ and Dolby Vision with a base that stands.
        for sdr in [false, true] {
            assert!(rows_for(Some(1), "replace", false, sdr, false).is_empty());
        }
        assert_eq!(
            rows_for(Some(1), "replace", false, false, true),
            ["HDR10 fallback (DV tools not found)"]
        );
    }

    #[test]
    fn only_a_base_layer_that_stands_alone_may_lose_dolby_vision() {
        assert!(dovi_base_stands(8, Some(1)));
        assert!(dovi_base_stands(8, Some(4)));
        assert!(dovi_base_stands(7, Some(6)));
        assert!(!dovi_base_stands(5, Some(1)));
        assert!(!dovi_base_stands(10, Some(0)));
        assert!(!dovi_base_stands(8, None));
    }

    #[test]
    fn a_settings_value_that_is_not_one_becomes_the_default() {
        for value in ["", "ask", "nonsense"] {
            let sent = serde_json::json!({"fullColour": value, "interlaced": value});
            let settings = BatchRequest::deserialize(sent)
                .unwrap()
                .into_batch_settings();
            assert_eq!(settings.full_colour, "fast", "{value}");
            assert_eq!(settings.interlaced, "h264", "{value}");
        }
        let sent = serde_json::json!({"fullColour": "preserve", "interlaced": "skip"});
        let settings = BatchRequest::deserialize(sent)
            .unwrap()
            .into_batch_settings();
        assert_eq!(settings.full_colour, "preserve");
        assert_eq!(settings.interlaced, "skip");
    }

    #[cfg(feature = "dovi")]
    #[test]
    fn dolby_vision_in_an_unverified_order_leaves_the_hdr10_encode() {
        let dir = tempfile::tempdir().unwrap();
        let encode = dir.path().join("a.histv-tmp.mp4");
        let packaged = dir.path().join("a.histv-dv.mp4");
        std::fs::write(&encode, b"hdr10 encode").unwrap();
        std::fs::write(&packaged, b"wrong pictures").unwrap();
        let mut loss = MetadataLoss::default();
        let preserved = "Dolby Vision preserved";
        let said = swap_in_dv_output(&packaged, &encode, true, preserved, &mut loss);
        let line = said.unwrap_err();
        assert!(
            line.contains("HDR10 only") && !line.contains(preserved),
            "{line}"
        );
        assert_eq!(std::fs::read(&encode).unwrap(), b"hdr10 encode");
        assert!(!packaged.exists());
        assert!(!loss.is_empty());
    }

    #[cfg(feature = "dovi")]
    #[test]
    fn failed_dv_swap_keeps_the_hdr10_encode() {
        let dir = tempfile::tempdir().unwrap();
        let encode = dir.path().join("a.histv-tmp.mp4");
        std::fs::write(&encode, b"hdr10 encode").unwrap();
        // No staged file, so the rename over the encode fails.
        let mut loss = MetadataLoss::default();
        let missing = dir.path().join("missing.mp4");
        let said = swap_in_dv_output(&missing, &encode, false, "preserved", &mut loss);
        assert!(said.unwrap_err().contains("HDR10 only"));
        assert!(!loss.is_empty(), "a failed swap loses Dolby Vision");
        assert_eq!(std::fs::read(&encode).unwrap(), b"hdr10 encode");
    }

    #[test]
    fn test_decide_strategy_copy_below_threshold() {
        // File at 3.0 Mbps with a 4.0 Mbps threshold → Copy.
        let d = decide_encode_strategy(
            3.0,
            4.0,
            "hevc",
            "hevc",
            &RateControlParams {
                mode: "QP",
                qp_i: 20,
                qp_p: 22,
                crf_val: 20,
            },
            1.5,
        );
        assert!(matches!(d, EncodeDecision::Copy));
    }

    #[test]
    fn test_decide_strategy_copy_at_threshold() {
        // Exactly at the threshold → below-or-equal branch → Copy.
        let d = decide_encode_strategy(
            4.0,
            4.0,
            "hevc",
            "hevc",
            &RateControlParams {
                mode: "QP",
                qp_i: 20,
                qp_p: 22,
                crf_val: 20,
            },
            1.5,
        );
        assert!(matches!(d, EncodeDecision::Copy));
    }

    #[test]
    fn test_decide_strategy_vbr_above_threshold() {
        // 10 Mbps with a 4 Mbps threshold → VBR.
        let d = decide_encode_strategy(
            10.0,
            4.0,
            "hevc",
            "hevc",
            &RateControlParams {
                mode: "QP",
                qp_i: 20,
                qp_p: 22,
                crf_val: 20,
            },
            1.5,
        );
        match d {
            EncodeDecision::Vbr {
                target_bps,
                peak_bps,
            } => {
                assert_eq!(target_bps, 4_000_000);
                assert_eq!(peak_bps, 6_000_000); // 4M * 1.5
            }
            _ => panic!("Expected VBR, got {:?}", d),
        }
    }

    #[test]
    fn test_decide_strategy_vbr_custom_peak_multiplier() {
        let d = decide_encode_strategy(
            10.0,
            4.0,
            "hevc",
            "hevc",
            &RateControlParams {
                mode: "QP",
                qp_i: 20,
                qp_p: 22,
                crf_val: 20,
            },
            2.0,
        );
        match d {
            EncodeDecision::Vbr {
                target_bps,
                peak_bps,
            } => {
                assert_eq!(target_bps, 4_000_000);
                assert_eq!(peak_bps, 8_000_000); // 4M * 2.0
            }
            _ => panic!("Expected VBR, got {:?}", d),
        }
    }

    #[test]
    fn test_decide_strategy_vbr_peak_multiplier_below_one_uses_default() {
        // peak_multiplier <= 1.0 should use the default 1.5.
        let d = decide_encode_strategy(
            10.0,
            4.0,
            "hevc",
            "hevc",
            &RateControlParams {
                mode: "QP",
                qp_i: 20,
                qp_p: 22,
                crf_val: 20,
            },
            0.5,
        );
        match d {
            EncodeDecision::Vbr { peak_bps, .. } => {
                assert_eq!(peak_bps, 6_000_000); // 4M * 1.5 (default)
            }
            _ => panic!("Expected VBR, got {:?}", d),
        }
    }

    #[test]
    fn test_decide_strategy_copy_hysteresis_same_codec() {
        // File at 4.5 Mbps, threshold 4.0 → 4.5 <= 4.0 * 1.15 = 4.6 → Copy.
        let d = decide_encode_strategy(
            4.5,
            4.0,
            "hevc",
            "hevc",
            &RateControlParams {
                mode: "QP",
                qp_i: 20,
                qp_p: 22,
                crf_val: 20,
            },
            1.5,
        );
        assert!(matches!(d, EncodeDecision::Copy));
    }

    #[test]
    fn test_decide_strategy_no_hysteresis_different_codec() {
        // File at 4.5 Mbps, threshold 4.0, but source is h264 and target is hevc.
        // Hysteresis only applies when source == target codec, so this should VBR.
        let d = decide_encode_strategy(
            4.5,
            4.0,
            "h264",
            "hevc",
            &RateControlParams {
                mode: "QP",
                qp_i: 20,
                qp_p: 22,
                crf_val: 20,
            },
            1.5,
        );
        assert!(matches!(d, EncodeDecision::Vbr { .. }));
    }

    #[test]
    fn test_decide_strategy_above_hysteresis_same_codec() {
        // File at 5.0 Mbps, threshold 4.0 → 5.0 > 4.0 * 1.15 = 4.6 → VBR.
        let d = decide_encode_strategy(
            5.0,
            4.0,
            "hevc",
            "hevc",
            &RateControlParams {
                mode: "QP",
                qp_i: 20,
                qp_p: 22,
                crf_val: 20,
            },
            1.5,
        );
        assert!(matches!(d, EncodeDecision::Vbr { .. }));
    }

    #[test]
    fn test_decide_strategy_cqp_zero_bitrate() {
        // bitrate_mbps == 0.0 → falls into below-threshold branch,
        // but bitrate is not > 0.0 so cannot Copy. QP mode → CQP.
        let d = decide_encode_strategy(
            0.0,
            4.0,
            "hevc",
            "hevc",
            &RateControlParams {
                mode: "QP",
                qp_i: 20,
                qp_p: 22,
                crf_val: 20,
            },
            1.5,
        );
        match d {
            EncodeDecision::Cqp { qi, qp } => {
                assert_eq!(qi, 20);
                assert_eq!(qp, 22);
            }
            _ => panic!("Expected CQP for zero bitrate, got {:?}", d),
        }
    }

    #[test]
    fn test_decide_strategy_crf_zero_bitrate() {
        // CRF mode with zero bitrate → CRF decision.
        let d = decide_encode_strategy(
            0.0,
            4.0,
            "hevc",
            "hevc",
            &RateControlParams {
                mode: "CRF",
                qp_i: 20,
                qp_p: 22,
                crf_val: 18,
            },
            1.5,
        );
        match d {
            EncodeDecision::Crf {
                crf,
                qi_fallback,
                qp_fallback,
            } => {
                assert_eq!(crf, 18);
                assert_eq!(qi_fallback, 20);
                assert_eq!(qp_fallback, 22);
            }
            _ => panic!("Expected CRF, got {:?}", d),
        }
    }

    #[test]
    fn test_decide_strategy_crf_lowercase() {
        // "crf" (lowercase) should also trigger CRF mode.
        let d = decide_encode_strategy(
            0.0,
            4.0,
            "hevc",
            "hevc",
            &RateControlParams {
                mode: "crf",
                qp_i: 20,
                qp_p: 22,
                crf_val: 18,
            },
            1.5,
        );
        assert!(matches!(d, EncodeDecision::Crf { .. }));
    }

    #[test]
    fn test_decide_strategy_non_copyable_gif() {
        // GIF cannot be stream-copied even if below threshold.
        let d = decide_encode_strategy(
            1.0,
            4.0,
            "gif",
            "hevc",
            &RateControlParams {
                mode: "QP",
                qp_i: 20,
                qp_p: 22,
                crf_val: 20,
            },
            1.5,
        );
        assert!(matches!(d, EncodeDecision::Cqp { .. }));
    }

    #[test]
    fn test_decide_strategy_non_copyable_webp() {
        let d = decide_encode_strategy(
            2.0,
            4.0,
            "webp",
            "hevc",
            &RateControlParams {
                mode: "QP",
                qp_i: 20,
                qp_p: 22,
                crf_val: 20,
            },
            1.5,
        );
        assert!(matches!(d, EncodeDecision::Cqp { .. }));
    }

    #[test]
    fn test_decide_strategy_non_copyable_apng() {
        let d = decide_encode_strategy(
            2.0,
            4.0,
            "apng",
            "hevc",
            &RateControlParams {
                mode: "QP",
                qp_i: 20,
                qp_p: 22,
                crf_val: 20,
            },
            1.5,
        );
        assert!(matches!(d, EncodeDecision::Cqp { .. }));
    }

    #[test]
    fn test_decide_strategy_non_copyable_mjpeg() {
        let d = decide_encode_strategy(
            2.0,
            4.0,
            "mjpeg",
            "hevc",
            &RateControlParams {
                mode: "QP",
                qp_i: 20,
                qp_p: 22,
                crf_val: 20,
            },
            1.5,
        );
        assert!(matches!(d, EncodeDecision::Cqp { .. }));
    }

    #[test]
    fn test_decide_strategy_copy_below_threshold_different_codec() {
        // Below threshold → Copy, even when source != target.
        // The function copies regardless of codec mismatch when below threshold.
        let d = decide_encode_strategy(
            2.0,
            4.0,
            "h264",
            "hevc",
            &RateControlParams {
                mode: "QP",
                qp_i: 20,
                qp_p: 22,
                crf_val: 20,
            },
            1.5,
        );
        assert!(matches!(d, EncodeDecision::Copy));
    }

    #[test]
    fn test_decide_strategy_negative_bitrate() {
        // Negative bitrate (edge case) → treated as below-or-equal to threshold.
        // Not > 0.0, so goes to CQP.
        let d = decide_encode_strategy(
            -1.0,
            4.0,
            "hevc",
            "hevc",
            &RateControlParams {
                mode: "QP",
                qp_i: 20,
                qp_p: 22,
                crf_val: 20,
            },
            1.5,
        );
        assert!(matches!(d, EncodeDecision::Cqp { .. }));
    }

    // ══════════════════════════════════════════════════════════════
    //  2. build_audio_args_from_probe
    // ══════════════════════════════════════════════════════════════

    #[test]
    fn test_audio_copy_capped_below_cap() {
        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "ac3".to_string(),
            bitrate_kbps: 448,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let strategy = AudioStrategy::CopyCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (map_args, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mkv", &sink);
        assert_eq!(map_args, vec!["-map", "0:a:0"]);
        assert_eq!(codec_args, vec!["-c:a:0", "copy"]);
    }

    #[test]
    fn test_audio_copy_capped_above_cap() {
        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "ac3".to_string(),
            bitrate_kbps: 768,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let strategy = AudioStrategy::CopyCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (map_args, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mkv", &sink);
        assert_eq!(map_args, vec!["-map", "0:a:0"]);
        // ac3 has an ffmpeg encoder, so re-encode to ac3 at cap.
        assert_eq!(codec_args, vec!["-c:a:0", "ac3", "-b:a:0", "640k"]);
    }

    #[test]
    fn test_audio_copy_capped_at_cap() {
        // Exactly at the cap → copy (<=).
        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "eac3".to_string(),
            bitrate_kbps: 640,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let strategy = AudioStrategy::CopyCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (_, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mkv", &sink);
        assert_eq!(codec_args, vec!["-c:a:0", "copy"]);
    }

    #[test]
    fn test_audio_copy_capped_opus_above_cap_respects_max() {
        // Opus has a max of 512 kbps via ffmpeg_encoder_for_codec.
        // With cap at 640, the encoder should use min(640, 512) = 512.
        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "opus".to_string(),
            bitrate_kbps: 768,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let strategy = AudioStrategy::CopyCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (_, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mkv", &sink);
        assert_eq!(codec_args, vec!["-c:a:0", "libopus", "-b:a:0", "512k"]);
    }

    #[test]
    fn test_audio_copy_capped_unknown_codec_no_encoder_fallback_eac3() {
        // A codec without an ffmpeg encoder (e.g. truehd) falls back to EAC3.
        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "truehd".to_string(),
            bitrate_kbps: 4000,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let strategy = AudioStrategy::CopyCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (_, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mkv", &sink);
        assert_eq!(codec_args, vec!["-c:a:0", "eac3", "-b:a:0", "640k"]);
    }

    #[test]
    fn test_audio_compat_capped_aac_below_cap() {
        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "aac".to_string(),
            bitrate_kbps: 256,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let strategy = AudioStrategy::CompatCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (_, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mkv", &sink);
        assert_eq!(codec_args, vec!["-c:a:0", "copy"]);
    }

    #[test]
    fn test_audio_compat_capped_aac_above_cap() {
        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "aac".to_string(),
            bitrate_kbps: 768,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let strategy = AudioStrategy::CompatCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (_, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mkv", &sink);
        // AAC above cap → re-encode to AAC at cap.
        assert_eq!(codec_args, vec!["-c:a:0", "aac", "-b:a:0", "640k"]);
    }

    #[test]
    fn test_audio_compat_capped_non_aac_reencode() {
        // Non-AAC codec in compat mode → always re-encode to AAC.
        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "ac3".to_string(),
            bitrate_kbps: 448,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let strategy = AudioStrategy::CompatCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (_, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mkv", &sink);
        // target_br = min(448, 640) = 448
        assert_eq!(codec_args, vec!["-c:a:0", "aac", "-b:a:0", "448k"]);
    }

    #[test]
    fn test_audio_compat_capped_non_aac_above_cap() {
        // Non-AAC above cap → re-encode to AAC at cap.
        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "eac3".to_string(),
            bitrate_kbps: 768,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let strategy = AudioStrategy::CompatCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (_, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mkv", &sink);
        assert_eq!(codec_args, vec!["-c:a:0", "aac", "-b:a:0", "640k"]);
    }

    #[test]
    fn test_audio_empty_streams() {
        let streams: Vec<AudioStreamInfo> = vec![];
        let strategy = AudioStrategy::CopyCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (map_args, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mkv", &sink);
        assert!(map_args.is_empty());
        assert!(codec_args.is_empty());
    }

    #[test]
    fn test_audio_unknown_codec_skipped() {
        // "unknown" codec streams are skipped entirely.
        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "unknown".to_string(),
            bitrate_kbps: 0,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let strategy = AudioStrategy::CopyCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (map_args, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mkv", &sink);
        assert!(map_args.is_empty());
        assert!(codec_args.is_empty());
    }

    #[test]
    fn test_audio_multiple_streams_mixed() {
        // Two streams: one below cap (copy), one above cap (re-encode).
        let streams = vec![
            AudioStreamInfo {
                index: 0,
                codec: "ac3".to_string(),
                bitrate_kbps: 384,
                wide_lfe: false,
                resample_to: None,
                trimmed: false,
            },
            AudioStreamInfo {
                index: 1,
                codec: "ac3".to_string(),
                bitrate_kbps: 768,
                wide_lfe: false,
                resample_to: None,
                trimmed: false,
            },
        ];
        let strategy = AudioStrategy::CopyCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (map_args, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mkv", &sink);
        assert_eq!(map_args, vec!["-map", "0:a:0", "-map", "0:a:1"]);
        assert_eq!(
            codec_args,
            vec!["-c:a:0", "copy", "-c:a:1", "ac3", "-b:a:1", "640k"]
        );
    }

    // ══════════════════════════════════════════════════════════════
    //  3. resolve_file_settings
    // ══════════════════════════════════════════════════════════════

    #[test]
    fn test_resolve_compatibility_mode() {
        let mut settings = default_settings();
        settings.compatibility_mode = true;
        let encoders = default_encoders();
        let result = resolve_file_settings("hevc", "mkv", &settings, &encoders);
        assert_eq!(result.codec_family, "h264");
        assert_eq!(result.container_ext, "mp4");
        assert!(matches!(
            result.audio_strategy,
            AudioStrategy::CompatCapped { .. }
        ));
    }

    #[test]
    fn test_resolve_source_h264_stays_h264() {
        let settings = default_settings();
        let encoders = default_encoders();
        let result = resolve_file_settings("h264", "mkv", &settings, &encoders);
        assert_eq!(result.codec_family, "h264");
    }

    #[test]
    fn test_resolve_source_hevc_stays_hevc() {
        let settings = default_settings();
        let encoders = default_encoders();
        let result = resolve_file_settings("hevc", "mkv", &settings, &encoders);
        assert_eq!(result.codec_family, "hevc");
    }

    #[test]
    fn test_resolve_source_h265_alias_stays_hevc() {
        // "h265" is an alias for "hevc".
        let settings = default_settings();
        let encoders = default_encoders();
        let result = resolve_file_settings("h265", "mkv", &settings, &encoders);
        assert_eq!(result.codec_family, "hevc");
    }

    #[test]
    fn test_resolve_preserve_av1_with_av1_source() {
        let mut settings = default_settings();
        settings.preserve_av1 = true;
        let encoders = default_encoders();
        let result = resolve_file_settings("av1", "mkv", &settings, &encoders);
        assert_eq!(result.codec_family, "av1");
    }

    #[test]
    fn test_resolve_av1_without_preserve_defaults_hevc() {
        // Without preserve_av1, AV1 source defaults to HEVC.
        let settings = default_settings();
        let encoders = default_encoders();
        let result = resolve_file_settings("av1", "mkv", &settings, &encoders);
        assert_eq!(result.codec_family, "hevc");
    }

    #[test]
    fn test_resolve_mpeg2_defaults_hevc() {
        // Any unrecognised codec defaults to HEVC.
        let settings = default_settings();
        let encoders = default_encoders();
        let result = resolve_file_settings("mpeg2video", "avi", &settings, &encoders);
        assert_eq!(result.codec_family, "hevc");
    }

    #[test]
    fn test_resolve_precision_mode_forces_software() {
        let mut settings = default_settings();
        settings.precision_mode = true;
        let encoders = default_encoders();
        let result = resolve_file_settings("hevc", "mkv", &settings, &encoders);
        assert_eq!(result.encoder_name, "libx265");
    }

    #[test]
    fn test_resolve_hw_encoder_preferred_when_available() {
        let settings = default_settings();
        let encoders = default_encoders();
        let result = resolve_file_settings("hevc", "mkv", &settings, &encoders);
        assert_eq!(result.encoder_name, "hevc_nvenc");
    }

    #[test]
    fn test_resolve_container_auto_from_mp4() {
        let settings = default_settings();
        let encoders = default_encoders();
        let result = resolve_file_settings("hevc", "mp4", &settings, &encoders);
        assert_eq!(result.container_ext, "mp4");
    }

    #[test]
    fn test_resolve_container_auto_from_avi() {
        // AVI → auto → MKV (default for non-mp4/mkv containers).
        let settings = default_settings();
        let encoders = default_encoders();
        let result = resolve_file_settings("hevc", "avi", &settings, &encoders);
        assert_eq!(result.container_ext, "mkv");
    }

    #[test]
    fn test_resolve_audio_strategy_default_copy_capped() {
        let settings = default_settings();
        let encoders = default_encoders();
        let result = resolve_file_settings("hevc", "mkv", &settings, &encoders);
        assert!(matches!(
            result.audio_strategy,
            AudioStrategy::CopyCapped { cap_kbps: 640 }
        ));
    }

    // ══════════════════════════════════════════════════════════════
    //  4. vbr_flags / cqp_flags / crf_flags
    // ══════════════════════════════════════════════════════════════

    #[test]
    fn test_vbr_flags_libx265() {
        let flags = vbr_flags("libx265", "4M", "6M");
        assert!(flags.contains(&"-preset".to_string()));
        assert!(flags.contains(&"slow".to_string()));
        assert!(flags.contains(&"-b:v".to_string()));
        assert!(flags.contains(&"4M".to_string()));
        assert!(flags.contains(&"-maxrate".to_string()));
        assert!(flags.contains(&"6M".to_string()));
    }

    #[test]
    fn test_vbr_flags_libx264() {
        let flags = vbr_flags("libx264", "3M", "4.5M");
        assert!(flags.contains(&"-preset".to_string()));
        assert!(flags.contains(&"slow".to_string()));
        assert!(flags.contains(&"-b:v".to_string()));
        assert!(flags.contains(&"3M".to_string()));
    }

    #[test]
    fn test_vbr_flags_nvenc() {
        let flags = vbr_flags("hevc_nvenc", "4M", "6M");
        assert!(flags.contains(&"-preset".to_string()));
        assert!(flags.contains(&"p7".to_string()));
        assert!(flags.contains(&"-rc".to_string()));
        assert!(flags.contains(&"vbr".to_string()));
    }

    #[test]
    fn test_vbr_flags_amf() {
        let flags = vbr_flags("hevc_amf", "4M", "6M");
        assert!(flags.contains(&"-quality".to_string()));
        assert!(flags.contains(&"quality".to_string()));
        assert!(flags.contains(&"-rc".to_string()));
        assert!(flags.contains(&"vbr_peak".to_string()));
    }

    #[test]
    fn test_vbr_flags_qsv() {
        let flags = vbr_flags("hevc_qsv", "4M", "6M");
        assert!(flags.contains(&"-preset".to_string()));
        assert!(flags.contains(&"veryslow".to_string()));
    }

    #[test]
    fn test_vbr_flags_videotoolbox() {
        let flags = vbr_flags("hevc_videotoolbox", "4M", "6M");
        assert_eq!(flags, vec!["-b:v", "4M", "-maxrate", "6M"]);
    }

    #[test]
    fn test_vbr_flags_vaapi() {
        let flags = vbr_flags("hevc_vaapi", "4M", "6M");
        assert!(flags.contains(&"-rc_mode".to_string()));
        assert!(flags.contains(&"VBR".to_string()));
    }

    #[test]
    fn test_vbr_flags_svtav1() {
        let flags = vbr_flags("libsvtav1", "4M", "6M");
        assert!(flags.contains(&"-preset".to_string()));
        assert!(flags.contains(&"6".to_string()));
        // SVT-AV1 rejects -maxrate in VBR mode
        assert!(!flags.contains(&"-maxrate".to_string()));
    }

    #[test]
    fn test_vbr_flags_av1_nvenc() {
        // AV1 HW encoders use the same flags as their H.264/HEVC counterparts.
        let flags = vbr_flags("av1_nvenc", "4M", "6M");
        assert!(flags.contains(&"p7".to_string()));
    }

    #[test]
    fn test_vbr_flags_unknown_encoder() {
        let flags = vbr_flags("some_unknown", "4M", "6M");
        assert_eq!(flags, vec!["-b:v", "4M", "-maxrate", "6M"]);
    }

    #[test]
    fn test_cqp_flags_libx265() {
        let flags = cqp_flags("libx265", "20", "22");
        assert!(flags.contains(&"-preset".to_string()));
        assert!(flags.contains(&"slow".to_string()));
        assert!(flags.contains(&"-qp".to_string()));
        assert!(flags.contains(&"20".to_string()));
    }

    #[test]
    fn test_cqp_flags_nvenc() {
        let flags = cqp_flags("hevc_nvenc", "20", "22");
        assert!(flags.contains(&"-rc".to_string()));
        assert!(flags.contains(&"constqp".to_string()));
        assert!(flags.contains(&"-qp".to_string()));
        assert!(flags.contains(&"20".to_string()));
    }

    #[test]
    fn test_cqp_flags_amf_uses_qi_and_qp() {
        let flags = cqp_flags("hevc_amf", "20", "22");
        assert!(flags.contains(&"-qp_i".to_string()));
        assert!(flags.contains(&"20".to_string()));
        assert!(flags.contains(&"-qp_p".to_string()));
        assert!(flags.contains(&"22".to_string()));
    }

    #[test]
    fn test_cqp_flags_qsv() {
        let flags = cqp_flags("hevc_qsv", "20", "22");
        assert!(flags.contains(&"-global_quality".to_string()));
        assert!(flags.contains(&"20".to_string()));
    }

    #[test]
    fn test_cqp_flags_videotoolbox() {
        let flags = cqp_flags("hevc_videotoolbox", "20", "22");
        assert_eq!(flags, vec!["-q:v", "20"]);
    }

    #[test]
    fn test_cqp_flags_vaapi() {
        let flags = cqp_flags("hevc_vaapi", "20", "22");
        assert!(flags.contains(&"-rc_mode".to_string()));
        assert!(flags.contains(&"CQP".to_string()));
    }

    #[test]
    fn test_cqp_flags_svtav1() {
        let flags = cqp_flags("libsvtav1", "20", "22");
        assert!(flags.contains(&"-preset".to_string()));
        assert!(flags.contains(&"6".to_string()));
        assert!(flags.contains(&"-rc".to_string()));
        assert!(flags.contains(&"0".to_string()));
        assert!(flags.contains(&"-qp".to_string()));
    }

    #[test]
    fn test_crf_flags_libx265() {
        let flags = crf_flags("libx265", "18", "20", "22");
        assert!(flags.contains(&"-preset".to_string()));
        assert!(flags.contains(&"slow".to_string()));
        assert!(flags.contains(&"-crf".to_string()));
        assert!(flags.contains(&"18".to_string()));
        // Should NOT contain -qp (CRF, not CQP).
        assert!(!flags.contains(&"-qp".to_string()));
    }

    #[test]
    fn test_crf_flags_libx264() {
        let flags = crf_flags("libx264", "22", "20", "22");
        assert!(flags.contains(&"-crf".to_string()));
        assert!(flags.contains(&"22".to_string()));
    }

    #[test]
    fn test_crf_flags_svtav1() {
        let flags = crf_flags("libsvtav1", "30", "20", "22");
        assert!(flags.contains(&"-crf".to_string()));
        assert!(flags.contains(&"30".to_string()));
    }

    #[test]
    fn test_crf_flags_hw_encoder_falls_back_to_cqp() {
        // Hardware encoders do not support CRF; should fall back to CQP flags.
        let flags = crf_flags("hevc_nvenc", "18", "20", "22");
        // Should contain CQP-style flags, not CRF.
        assert!(!flags.contains(&"-crf".to_string()));
        assert!(flags.contains(&"-rc".to_string()));
        assert!(flags.contains(&"constqp".to_string()));
    }

    #[test]
    fn test_crf_flags_amf_falls_back_to_cqp() {
        let flags = crf_flags("hevc_amf", "18", "20", "22");
        assert!(!flags.contains(&"-crf".to_string()));
        assert!(flags.contains(&"-rc".to_string()));
        assert!(flags.contains(&"cqp".to_string()));
    }

    // ══════════════════════════════════════════════════════════════
    //  5. build_audio_args_from_probe — MP4 container
    // ══════════════════════════════════════════════════════════════

    #[test]
    fn test_audio_opus_below_cap_in_mp4_reencodes_eac3() {
        // Opus is not MP4-compatible, so even below the cap it must be
        // re-encoded. The fallback codec for MP4 is EAC3.
        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "opus".to_string(),
            bitrate_kbps: 200,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let strategy = AudioStrategy::CopyCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (map_args, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mp4", &sink);
        assert_eq!(map_args, vec!["-map", "0:a:0"]);
        assert_eq!(codec_args, vec!["-c:a:0", "eac3", "-b:a:0", "640k"]);
    }

    #[test]
    fn test_audio_vorbis_below_cap_in_mp4_reencodes_eac3() {
        // Vorbis is not MP4-compatible, same behaviour as Opus above.
        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "vorbis".to_string(),
            bitrate_kbps: 300,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let strategy = AudioStrategy::CopyCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (map_args, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mp4", &sink);
        assert_eq!(map_args, vec!["-map", "0:a:0"]);
        assert_eq!(codec_args, vec!["-c:a:0", "eac3", "-b:a:0", "640k"]);
    }

    #[test]
    fn test_audio_aac_below_cap_in_mp4_copies() {
        // AAC is MP4-compatible and below cap — should be copied.
        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "aac".to_string(),
            bitrate_kbps: 200,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let strategy = AudioStrategy::CopyCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (map_args, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mp4", &sink);
        assert_eq!(map_args, vec!["-map", "0:a:0"]);
        assert_eq!(codec_args, vec!["-c:a:0", "copy"]);
    }

    #[test]
    fn test_audio_ac3_above_cap_in_mp4_reencodes_ac3() {
        // AC3 is MP4-compatible but above the cap — re-encode to AC3 at cap.
        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "ac3".to_string(),
            bitrate_kbps: 800,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let strategy = AudioStrategy::CopyCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (map_args, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mp4", &sink);
        assert_eq!(map_args, vec!["-map", "0:a:0"]);
        assert_eq!(codec_args, vec!["-c:a:0", "ac3", "-b:a:0", "640k"]);
    }

    // ══════════════════════════════════════════════════════════════
    //  6. assemble_ffmpeg_args
    // ══════════════════════════════════════════════════════════════

    #[test]
    fn test_assemble_hevc_in_mp4_has_hvc1_and_faststart() {
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mp4",
            video_args: &["-c:v", "libx265"],
            pix_fmt: "yuv420p",
            audio_map_args: &[],
            audio_codec_args: &[],
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });
        assert!(args.contains(&"-tag:v".to_string()));
        assert!(args.contains(&"hvc1".to_string()));
        assert!(args.contains(&"-movflags".to_string()));
        assert!(args.contains(&"+faststart".to_string()));
    }

    #[test]
    fn test_assemble_h264_in_mp4_no_hvc1_tag() {
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mp4",
            video_args: &["-c:v", "libx264"],
            pix_fmt: "yuv420p",
            audio_map_args: &[],
            audio_codec_args: &[],
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "h264",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });
        assert!(!args.contains(&"-tag:v".to_string()));
        assert!(!args.contains(&"hvc1".to_string()));
        // Should still have faststart for MP4.
        assert!(args.contains(&"-movflags".to_string()));
        assert!(args.contains(&"+faststart".to_string()));
    }

    #[test]
    fn test_assemble_hevc_in_mkv_no_hvc1_or_movflags() {
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mkv",
            video_args: &["-c:v", "libx265"],
            pix_fmt: "yuv420p",
            audio_map_args: &[],
            audio_codec_args: &[],
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });
        assert!(!args.contains(&"-tag:v".to_string()));
        assert!(!args.contains(&"hvc1".to_string()));
        assert!(!args.contains(&"-movflags".to_string()));
        assert!(!args.contains(&"+faststart".to_string()));
    }

    #[test]
    fn test_only_hevc_is_tagged_hvc1() {
        for (encoder, tagged) in [
            ("copy", true),
            ("libx265", true),
            ("hevc_nvenc", true),
            ("libsvtav1", false),
            ("libx264", false),
            ("av1_vaapi", false),
        ] {
            let video = ["-c:v", encoder];
            let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
                input_path: "input.mkv",
                output_path: "output.mp4",
                video_args: &video,
                pix_fmt: "yuv420p",
                audio_map_args: &[],
                audio_codec_args: &[],
                is_image_source: false,
                threads: 0,
                tonemap_filter: None,
                codec_family: "hevc",
                colour_args: None,
                vaapi_size_fix: None,
                software_decode: true,
                render_node: None,
            });
            assert_eq!(args.contains(&"hvc1".to_string()), tagged, "{encoder}");
        }
    }

    #[test]
    fn test_assemble_mp4_subtitles_use_mov_text() {
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mp4",
            video_args: &["-c:v", "libx265"],
            pix_fmt: "yuv420p",
            audio_map_args: &[],
            audio_codec_args: &[],
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });
        assert!(args.contains(&"-c:s".to_string()));
        assert!(args.contains(&"mov_text".to_string()));
        // The subtitle codec value following -c:s must not be "copy".
        let cs_positions: Vec<usize> = args
            .iter()
            .enumerate()
            .filter(|(_, a)| *a == "-c:s")
            .map(|(i, _)| i)
            .collect();
        for pos in cs_positions {
            assert_ne!(args[pos + 1], "copy");
        }
    }

    #[test]
    fn mkv_converts_mp4_timed_text_and_copies_the_rest() {
        let tags = crate::tags::Tags {
            tracks: [('a', "aac"), ('s', "subrip"), ('s', "mov_text")]
                .map(|(kind, codec)| crate::tags::Track {
                    kind,
                    codec: codec.to_string(),
                    ..Default::default()
                })
                .to_vec(),
            ..Default::default()
        };
        assert_eq!(timed_text_args(&tags), ["-c:s:1", "srt"]);
    }

    #[test]
    fn test_assemble_mkv_subtitles_use_copy() {
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mkv",
            video_args: &["-c:v", "libx265"],
            pix_fmt: "yuv420p",
            audio_map_args: &[],
            audio_codec_args: &[],
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });
        assert!(args.contains(&"-c:s".to_string()));
        assert!(args.contains(&"copy".to_string()));
        // Should not contain "mov_text".
        assert!(!args.contains(&"mov_text".to_string()));
    }

    /// HDR→SDR tonemap must emit a -vf filter before -pix_fmt when
    /// re-encoding. Regression test for the HDR H.264 batch bug where
    /// the tonemap filter was paired with -c:v copy and ffmpeg refused
    /// with EINVAL (exit 234).
    #[test]
    fn test_assemble_tonemap_with_reencode_emits_vf_filter() {
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mkv",
            video_args: &["-c:v", "libx265"],
            pix_fmt: "yuv420p",
            audio_map_args: &[],
            audio_codec_args: &[],
            is_image_source: false,
            threads: 0,
            tonemap_filter: Some(TONEMAP_HABLE),
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });
        assert!(args.contains(&"-vf".to_string()));
        assert!(args.iter().any(|a| a.contains("tonemap=hable")));
        // -vf must precede -pix_fmt so the tonemap runs before format
        // conversion.
        let vf_pos = args.iter().position(|a| a == "-vf").unwrap();
        let pix_pos = args.iter().position(|a| a == "-pix_fmt").unwrap();
        assert!(vf_pos < pix_pos);
    }

    /// The assemble helper must refuse -c:v copy paired with a tonemap
    /// filter. ffmpeg rejects this combination at runtime (EINVAL), so
    /// the debug_assert is a defence-in-depth guard against future
    /// regressions where a caller forgets to override a Copy decision
    /// when tonemapping is required.
    #[test]
    #[should_panic(expected = "tonemap_filter is incompatible with -c:v copy")]
    fn test_assemble_tonemap_with_copy_panics() {
        let _ = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mkv",
            video_args: &["-c:v", "copy"],
            pix_fmt: "yuv420p",
            audio_map_args: &[],
            audio_codec_args: &[],
            is_image_source: false,
            threads: 0,
            tonemap_filter: Some(TONEMAP_HABLE),
            codec_family: "h264",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });
    }

    // ══════════════════════════════════════════════════════════════
    //  6. Compat mode invariants
    // ══════════════════════════════════════════════════════════════

    /// Compat mode MUST produce CompatCapped regardless of audio_encoder setting.
    #[test]
    fn test_compat_mode_forces_compat_capped_for_all_audio_encoders() {
        let audio_values = ["auto", "", "copy", "aac", "ac3", "eac3", "opus", "flac"];
        let encoders = default_encoders();
        for audio in &audio_values {
            let mut settings = default_settings();
            settings.compatibility_mode = true;
            settings.audio_encoder = audio.to_string();
            let result = resolve_file_settings("hevc", "mkv", &settings, &encoders);
            assert!(
                matches!(result.audio_strategy, AudioStrategy::CompatCapped { .. }),
                "audio_encoder={:?} should produce CompatCapped in compat mode, got {:?}",
                audio,
                result.audio_strategy,
            );
        }
    }

    /// Without compat mode, "copy" should produce CopyCapped.
    #[test]
    fn test_no_compat_copy_produces_copy_capped() {
        let mut settings = default_settings();
        settings.audio_encoder = "copy".to_string();
        let encoders = default_encoders();
        let result = resolve_file_settings("hevc", "mkv", &settings, &encoders);
        assert!(matches!(
            result.audio_strategy,
            AudioStrategy::CopyCapped { .. }
        ));
    }

    /// Without compat mode, explicit "aac" should produce CompatCapped.
    #[test]
    fn test_no_compat_explicit_aac_produces_compat_capped() {
        let mut settings = default_settings();
        settings.audio_encoder = "aac".to_string();
        let encoders = default_encoders();
        let result = resolve_file_settings("hevc", "mkv", &settings, &encoders);
        assert!(matches!(
            result.audio_strategy,
            AudioStrategy::CompatCapped { .. }
        ));
    }

    /// Compat mode MUST produce h264 codec and mp4 container regardless of
    /// codec_family, output_container, and source codec settings.
    #[test]
    fn test_compat_mode_forces_h264_mp4_across_settings() {
        let containers = ["auto", "mkv", "mp4"];
        let source_codecs = ["hevc", "h264", "av1", "mpeg2video"];
        let encoders = default_encoders();
        for container in &containers {
            for source in &source_codecs {
                let mut settings = default_settings();
                settings.compatibility_mode = true;
                settings.output_container = container.to_string();
                let result = resolve_file_settings(source, "mkv", &settings, &encoders);
                assert_eq!(
                    result.container_ext, "mp4",
                    "compat mode with container={}, source={} should force mp4",
                    container, source,
                );
                assert_eq!(
                    result.codec_family, "h264",
                    "compat mode with source={} should force h264",
                    source,
                );
            }
        }
    }

    // ══════════════════════════════════════════════════════════════
    //  7. Composed: resolve_file_settings + build_audio_args_from_probe
    // ══════════════════════════════════════════════════════════════

    /// Compat mode with DTS audio and explicit --audio copy: resolve should
    /// still pick CompatCapped, which makes build_audio_args re-encode to AAC.
    #[test]
    fn test_composed_compat_dts_becomes_aac() {
        let mut settings = default_settings();
        settings.compatibility_mode = true;
        settings.audio_encoder = "copy".to_string();
        let encoders = default_encoders();
        let resolved = resolve_file_settings("hevc", "mkv", &settings, &encoders);

        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "dts".to_string(),
            bitrate_kbps: 1509,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let sink = NoopSink;
        let (_, codec_args) = build_audio_args_from_probe(
            &streams,
            &resolved.audio_strategy,
            &resolved.container_ext,
            &sink,
        );
        assert_eq!(codec_args[1], "aac");
    }

    /// Compat mode with TrueHD audio: same pipeline, AAC output.
    #[test]
    fn test_composed_compat_truehd_becomes_aac() {
        let mut settings = default_settings();
        settings.compatibility_mode = true;
        let encoders = default_encoders();
        let resolved = resolve_file_settings("hevc", "mkv", &settings, &encoders);

        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "truehd".to_string(),
            bitrate_kbps: 4000,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let sink = NoopSink;
        let (_, codec_args) = build_audio_args_from_probe(
            &streams,
            &resolved.audio_strategy,
            &resolved.container_ext,
            &sink,
        );
        assert_eq!(codec_args[1], "aac");
    }

    /// Non-compat mode with DTS audio in MKV: CopyCapped, DTS copies
    /// (below cap, MKV-compatible).
    #[test]
    fn test_composed_no_compat_dts_copies_in_mkv() {
        let settings = default_settings();
        let encoders = default_encoders();
        let resolved = resolve_file_settings("hevc", "mkv", &settings, &encoders);

        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "dts".to_string(),
            bitrate_kbps: 448,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let sink = NoopSink;
        let (_, codec_args) = build_audio_args_from_probe(
            &streams,
            &resolved.audio_strategy,
            &resolved.container_ext,
            &sink,
        );
        assert_eq!(codec_args, vec!["-c:a:0", "copy"]);
    }

    // ══════════════════════════════════════════════════════════════
    //  8. Remux fallback audio scenarios
    // ══════════════════════════════════════════════════════════════

    /// Simulate remux fallback in compat mode: DTS source → MP4.
    /// CompatCapped should re-encode to AAC, never copy DTS into MP4.
    #[test]
    fn test_remux_compat_dts_in_mp4_reencodes() {
        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "dts".to_string(),
            bitrate_kbps: 1509,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let strategy = AudioStrategy::CompatCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (map_args, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mp4", &sink);
        assert_eq!(map_args, vec!["-map", "0:a:0"]);
        assert_eq!(codec_args[1], "aac");
        assert!(!codec_args.contains(&"copy".to_string()));
    }

    /// Simulate remux fallback in compat mode: TrueHD source → MP4.
    #[test]
    fn test_remux_compat_truehd_in_mp4_reencodes() {
        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "truehd".to_string(),
            bitrate_kbps: 4000,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let strategy = AudioStrategy::CompatCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (_, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mp4", &sink);
        assert_eq!(codec_args[1], "aac");
    }

    /// Simulate remux fallback with CopyCapped + DTS in MP4.
    /// DTS is not MP4-compatible, so CopyCapped should fall back to EAC3.
    #[test]
    fn test_remux_no_compat_dts_in_mp4_falls_back_to_eac3() {
        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "dts".to_string(),
            bitrate_kbps: 1509,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let strategy = AudioStrategy::CopyCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (_, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mp4", &sink);
        assert_eq!(codec_args[1], "eac3");
    }

    /// Remux with AAC in compat mode: AAC below cap should be copied.
    #[test]
    fn test_remux_compat_aac_below_cap_copies() {
        let streams = vec![AudioStreamInfo {
            index: 0,
            codec: "aac".to_string(),
            bitrate_kbps: 256,
            wide_lfe: false,
            resample_to: None,
            trimmed: false,
        }];
        let strategy = AudioStrategy::CompatCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (_, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mp4", &sink);
        assert_eq!(codec_args, vec!["-c:a:0", "copy"]);
    }

    /// Multi-stream remux: mixed codecs in compat mode + MP4.
    #[test]
    fn test_remux_compat_mixed_streams_mp4() {
        let streams = vec![
            AudioStreamInfo {
                index: 0,
                codec: "aac".to_string(),
                bitrate_kbps: 256,
                wide_lfe: false,
                resample_to: None,
                trimmed: false,
            },
            AudioStreamInfo {
                index: 1,
                codec: "dts".to_string(),
                bitrate_kbps: 1509,
                wide_lfe: false,
                resample_to: None,
                trimmed: false,
            },
        ];
        let strategy = AudioStrategy::CompatCapped { cap_kbps: 640 };
        let sink = NoopSink;
        let (map_args, codec_args) = build_audio_args_from_probe(&streams, &strategy, "mp4", &sink);
        assert_eq!(map_args, vec!["-map", "0:a:0", "-map", "0:a:1"]);
        // Stream 0: AAC below cap → copy
        assert_eq!(codec_args[0], "-c:a:0");
        assert_eq!(codec_args[1], "copy");
        // Stream 1: DTS → AAC re-encode
        assert_eq!(codec_args[2], "-c:a:1");
        assert_eq!(codec_args[3], "aac");
    }

    // ══════════════════════════════════════════════════════════════
    //  validate_output_folder (#4c)
    // ══════════════════════════════════════════════════════════════

    #[test]
    fn test_validate_output_folder_creates_missing_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let nested = tmp.path().join("sub").join("dir");
        assert!(!nested.exists());
        validate_output_folder(&nested).expect("should create and validate");
        assert!(nested.is_dir());
        // Probe file must have been cleaned up.
        assert!(!nested.join(".histv_write_test").exists());
    }

    #[test]
    fn test_validate_output_folder_accepts_existing_writable_dir() {
        let tmp = tempfile::tempdir().unwrap();
        validate_output_folder(tmp.path()).expect("existing writable dir should pass");
        assert!(!tmp.path().join(".histv_write_test").exists());
    }

    // Note: a "read-only dir is rejected" test would be ideal, but
    // filesystem DAC checks are bypassed by root (which CI may run as
    // on some platforms) and by filesystems without permission
    // semantics. The existing Ok-path tests cover the happy path; the
    // writability probe is a simple write-then-remove which any std
    // lib regression would surface broadly.

    // ══════════════════════════════════════════════════════════════
    //  detection on several render nodes (issue #30)
    // ═══════════════════════════════════════════════════════════════

    /// A card like the reporter's: it encodes on renderD129 only and rejects
    /// frames narrower than 384.
    #[cfg(target_os = "linux")]
    const STUB_FFMPEG: &str = r#"
for a; do
    case "$a" in
        color=black:s=*) w=${a#color=black:s=}; w=${w%%x*} ;;
        /dev/dri/*) node=$a ;;
    esac
    out=$a
done
[ "$w" -ge 384 ] || exit 1
case "$node" in *renderD129) : > "$out" ;; *) exit 1 ;; esac
"#;

    /// renderD128 is an older card that writes 8-bit only; renderD129 writes
    /// both. Neither takes a picture narrower than 384.
    #[cfg(target_os = "linux")]
    const TWO_CARDS: &str = r#"
for a; do
    case "$a" in
        color=black:s=*) w=${a#color=black:s=}; w=${w%%x*} ;;
        /dev/dri/*) node=$a ;;
        *p010*) deep=1 ;;
    esac
    out=$a
done
[ "$w" -ge 384 ] || exit 1
case "$node" in
    *renderD128) [ -z "$deep" ] || exit 1 ;;
    *renderD129) ;;
    *) exit 1 ;;
esac
: > "$out"
"#;

    #[cfg(target_os = "linux")]
    async fn picks(nodes: &[&str], size: (u32, u32), pix_fmt: &str) -> (CardChoice, Vec<String>) {
        let dir = tempfile::TempDir::new().unwrap();
        let script = dir.path().join("ffmpeg.sh");
        std::fs::write(&script, TWO_CARDS).unwrap();
        let stub = || {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg(&script);
            cmd
        };
        let nodes: Vec<_> = nodes
            .iter()
            .map(|n| Some(format!("/dev/dri/{n}")))
            .collect();
        let choice = card_for_file(stub, "hevc_vaapi", &nodes, size, pix_fmt).await;
        let logs = match &choice {
            CardChoice::Software(reason) => vec![reason.clone()],
            CardChoice::Card(_) => Vec::new(),
        };
        (choice, logs)
    }

    #[cfg(target_os = "linux")]
    fn card(node: &str) -> CardChoice {
        CardChoice::Card(Some(format!("/dev/dri/{node}")))
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_picture_no_card_takes_is_encoded_in_software() {
        let nodes = ["renderD128", "renderD129"];
        let (choice, logs) = picks(&nodes, (320, 240), "yuv420p").await;
        assert!(matches!(choice, CardChoice::Software(_)), "{choice:?}");
        assert_eq!(logs.len(), 1, "{logs:?}");

        let (choice, logs) = picks(&nodes, (640, 360), "yuv420p").await;
        assert_eq!(choice, card("renderD128"));
        assert!(logs.is_empty());
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_10_bit_file_goes_to_a_card_that_writes_10_bit() {
        let (choice, _) = picks(&["renderD128", "renderD129"], (1920, 1080), "p010le").await;
        assert_eq!(choice, card("renderD129"));

        let (choice, logs) = picks(&["renderD128"], (1920, 1080), "p010le").await;
        assert!(matches!(choice, CardChoice::Software(_)), "{choice:?}");
        assert_eq!(logs.len(), 1, "{logs:?}");
    }

    /// A card that fails every trial is broken, not too small: the encode goes
    /// ahead, so the failure and the software prompt are as they were.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_card_that_fails_every_trial_keeps_the_encoder() {
        let (choice, logs) = picks(&["renderD130"], (320, 240), "yuv420p").await;
        assert_eq!(choice, CardChoice::Card(None));
        assert!(logs.is_empty());
    }

    #[cfg(target_os = "linux")]
    /// The layout of issue #30: an Intel iGPU below an RX 9070 XT.
    #[test]
    fn render_nodes_dedicated_first_for_vaapi_intel_first_for_qsv() {
        let dev = tempfile::tempdir().unwrap();
        let sys = tempfile::tempdir().unwrap();
        let gpu = |node: &str, files: &[(&str, &str)]| {
            std::fs::File::create(dev.path().join(node)).unwrap();
            let device = sys.path().join(node).join("device");
            std::fs::create_dir_all(&device).unwrap();
            for (file, value) in files {
                std::fs::write(device.join(file), value).unwrap();
            }
        };
        let order = |qsv| -> Vec<String> {
            dri_render_nodes(dev.path(), sys.path(), qsv)
                .iter()
                .map(|path| path.rsplit('/').next().unwrap().to_string())
                .collect()
        };
        gpu(
            "renderD128",
            &[("vendor", "0x8086\n"), ("max_link_width", "0\n")],
        );
        gpu(
            "renderD129",
            &[
                ("vendor", "0x1002\n"),
                ("max_link_width", "16\n"),
                ("mem_info_vram_total", "17095983104\n"),
            ],
        );
        assert_eq!(order(false), ["renderD129", "renderD128"]);
        assert_eq!(order(true), ["renderD128", "renderD129"]);

        // Intel Arc reports a PCIe link and no VRAM figure, and the APU beside
        // it reports x16 and its carve-out.
        {
            let dev = tempfile::tempdir().unwrap();
            let sys = tempfile::tempdir().unwrap();
            for (node, files) in [
                (
                    "renderD128",
                    &[
                        ("vendor", "0x1002\n"),
                        ("max_link_width", "16\n"),
                        ("mem_info_vram_total", "2147483648\n"),
                    ][..],
                ),
                (
                    "renderD129",
                    &[("vendor", "0x8086\n"), ("max_link_width", "1\n")][..],
                ),
            ] {
                std::fs::File::create(dev.path().join(node)).unwrap();
                let device = sys.path().join(node).join("device");
                std::fs::create_dir_all(&device).unwrap();
                for (file, value) in files {
                    std::fs::write(device.join(file), value).unwrap();
                }
            }
            let first = || dri_render_nodes(dev.path(), sys.path(), false).remove(0);
            assert!(first().ends_with("renderD129"));
            // A Radeon card, which names its memory maker, stays ahead of both.
            std::fs::write(
                sys.path().join("renderD128/device/mem_info_vram_vendor"),
                "samsung\n",
            )
            .unwrap();
            assert!(first().ends_with("renderD128"));
        }

        // An APU that reports a x16 link ranks below the card with more VRAM.
        gpu(
            "renderD127",
            &[
                ("vendor", "0x1002\n"),
                ("max_link_width", "16\n"),
                ("mem_info_vram_total", "2147483648\n"),
            ],
        );
        assert_eq!(order(false), ["renderD129", "renderD127", "renderD128"]);
    }

    #[tokio::test]
    async fn detection_says_when_no_graphics_card_encoder_works() {
        let line = "[detect] No graphics card encoder works, so the processor will be used";
        let candidates = [("hevc_vaapi", "hevc"), ("h264_nvenc", "h264")];
        let said = |sink: &RecordingSink| sink.take_logs().iter().filter(|l| *l == line).count();

        let sink = RecordingSink::new();
        let working = test_hardware_encoders(&sink, &candidates, |_| async { false }).await;
        assert!(working.is_empty());
        assert_eq!(said(&sink), 1);

        let sink = RecordingSink::new();
        let working =
            test_hardware_encoders(
                &sink,
                &candidates,
                |name| async move { name == "hevc_vaapi" },
            )
            .await;
        assert_eq!(working.len(), 1);
        assert_eq!(said(&sink), 0);

        // Nothing to test, nothing to report.
        let sink = RecordingSink::new();
        test_hardware_encoders(&sink, &[], |_| async { false }).await;
        assert_eq!(said(&sink), 0);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn the_node_that_passes_detection_is_the_one_encodes_use() {
        let dir = tempfile::TempDir::new().unwrap();
        let script = dir.path().join("ffmpeg.sh");
        std::fs::write(&script, STUB_FFMPEG).unwrap();
        let stub = || {
            let mut cmd = tokio::process::Command::new("sh");
            cmd.arg(&script);
            cmd
        };
        let nodes = ["/dev/dri/renderD128", "/dev/dri/renderD129"].map(|n| Some(n.to_string()));
        // Its own name, so the remembered node reaches no other test.
        let encoder = "stubcard_vaapi";

        assert!(detect_on_nodes(stub, encoder, &nodes).await);

        assert_eq!(
            render_node_for(encoder).as_deref(),
            Some("/dev/dri/renderD129")
        );
        let empty: &[String] = &[];
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mkv",
            video_args: &["-c:v", encoder],
            pix_fmt: "nv12",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });
        assert!(args
            .windows(2)
            .any(|w| w[0] == "-vaapi_device" && w[1] == "/dev/dri/renderD129"));
    }

    // ═══════════════════════════════════════════════════════════════
    //  dri_render_nodes (hardware device detection)
    // ══════════════════════════════════════════════════════════════

    /// The first node in `dir`, which has no sysfs entries: node number order.
    #[cfg(target_os = "linux")]
    fn first_node(dir: &std::path::Path) -> Option<String> {
        dri_render_nodes(dir, dir, false).into_iter().next()
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_render_nodes_found() {
        let tmp = tempfile::tempdir().unwrap();
        // Create a fake render node entry
        std::fs::File::create(tmp.path().join("renderD128")).unwrap();
        let result = first_node(tmp.path());
        assert_eq!(result, Some(format!("{}/renderD128", tmp.path().display())));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_render_nodes_picks_first_numeric() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::File::create(tmp.path().join("renderD129")).unwrap();
        std::fs::File::create(tmp.path().join("renderD128")).unwrap();
        let result = first_node(tmp.path());
        assert!(result.is_some());
        let path = result.unwrap();
        assert!(path.ends_with("renderD128"));
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_render_nodes_skips_card_nodes() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::File::create(tmp.path().join("card0")).unwrap();
        std::fs::File::create(tmp.path().join("controlD64")).unwrap();
        let result = first_node(tmp.path());
        assert_eq!(
            result, None,
            "card/control entries must not be treated as render nodes"
        );
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_render_nodes_empty_dir() {
        let tmp = tempfile::tempdir().unwrap();
        let result = first_node(tmp.path());
        assert_eq!(result, None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_render_nodes_nonexistent_dir() {
        let result = first_node(std::path::Path::new(
            "/nonexistent/path/that/does/not/exist",
        ));
        assert_eq!(result, None);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_render_nodes_mixed_entries() {
        let tmp = tempfile::tempdir().unwrap();
        std::fs::File::create(tmp.path().join("card0")).unwrap();
        std::fs::File::create(tmp.path().join("renderD128")).unwrap();
        std::fs::File::create(tmp.path().join("controlD64")).unwrap();
        let result = first_node(tmp.path());
        assert!(result.is_some());
        assert!(result.unwrap().ends_with("renderD128"));
    }

    // ══════════════════════════════════════════════════════════════
    //  hw_device_init / hw_upload_filter in assemble_ffmpeg_args
    // ══════════════════════════════════════════════════════════════

    /// QSV encoder must emit `-init_hw_device qsv=qs@va` and
    /// `-filter_hw_device qs` before `-i`, and the hwupload filter
    /// must appear in `-vf`. Skipped when no DRI render node exists
    /// (e.g. CI without a GPU); the no-render-node path is covered
    /// by `test_assemble_qsv_missing_render_node_emits_sentinel`.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_assemble_qsv_emits_hw_device_init_and_upload() {
        if dri_render_nodes_for("hevc_vaapi").is_empty() {
            eprintln!("skipping: no /dev/dri/renderD* available");
            return;
        }
        let empty: &[String] = &[];
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mkv",
            video_args: &["-c:v", "hevc_qsv"],
            pix_fmt: "nv12",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });

        // hw_device_init args must precede -i
        let hw_init_pos = args.iter().position(|a| a == "-init_hw_device").unwrap();
        let input_pos = args.iter().position(|a| a == "-i").unwrap();
        assert!(
            hw_init_pos < input_pos,
            "-init_hw_device must come before -i"
        );

        // Verify full QSV init chain
        assert!(args[hw_init_pos + 1].starts_with("vaapi=va:/dev/dri/renderD"));
        assert_eq!(args[hw_init_pos + 3], "qsv=qs@va");
        let filter_hw_pos = args.iter().position(|a| a == "-filter_hw_device").unwrap();
        assert_eq!(args[filter_hw_pos + 1], "qs");

        // hwupload filter must be present in -vf
        let vf_pos = args.iter().position(|a| a == "-vf").unwrap();
        assert!(args[vf_pos + 1].contains("hwupload=extra_hw_frames=64"));
    }

    /// QSV must always emit `-init_hw_device`. When no render node exists the
    /// value is a sentinel so ffmpeg fails loudly rather than silently.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_assemble_qsv_missing_render_node_emits_sentinel() {
        let empty: &[String] = &[];
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mkv",
            video_args: &["-c:v", "hevc_qsv"],
            pix_fmt: "nv12",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });
        assert!(
            args.iter().any(|a| a == "-init_hw_device"),
            "QSV encode must always include -init_hw_device"
        );
        let hw_init_pos = args.iter().position(|a| a == "-init_hw_device").unwrap();
        let init_value = &args[hw_init_pos + 1];
        assert!(
            init_value.starts_with("vaapi=va:") || init_value == "qsv=qs_child_device_missing",
            "unexpected QSV init device value: {init_value}"
        );
    }

    /// VAAPI encoder must emit `-vaapi_device` before `-i` and
    /// `format=nv12,hwupload` as `-vf`. This test only runs on
    /// systems where `/dev/dri` exists (i.e. Linux with a GPU);
    /// the no-render-node path is covered separately below.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_assemble_vaapi_emits_hw_device_init_and_upload() {
        // Skip if no DRI render node available (e.g. CI without GPU)
        if dri_render_nodes_for("hevc_vaapi").is_empty() {
            eprintln!("skipping: no /dev/dri/renderD* available");
            return;
        }

        let empty: &[String] = &[];
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mkv",
            video_args: &["-c:v", "hevc_vaapi"],
            pix_fmt: "nv12",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });

        // -vaapi_device must precede -i
        let vaapi_dev_pos = args.iter().position(|a| a == "-vaapi_device").unwrap();
        let input_pos = args.iter().position(|a| a == "-i").unwrap();
        assert!(
            vaapi_dev_pos < input_pos,
            "-vaapi_device must come before -i"
        );

        // hwupload filter in -vf
        let vf_pos = args.iter().position(|a| a == "-vf").unwrap();
        assert!(args[vf_pos + 1].contains("hwupload"));
    }

    /// When no render node exists for VAAPI, the args must still
    /// contain `-vaapi_device` (with a clearly-missing path) so
    /// ffmpeg fails fast rather than silently producing broken output.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_assemble_vaapi_missing_render_node_still_emits_vaapi_device() {
        // This test verifies the fallback path where no render node is found
        // returns None. We cannot control the real /dev/dri from a test, so
        // we verify the *invariant*: if the encoder is _vaapi, the args must
        // contain -vaapi_device regardless of whether a real node exists.
        let empty: &[String] = &[];
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mkv",
            video_args: &["-c:v", "hevc_vaapi"],
            pix_fmt: "nv12",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });

        // VAAPI must always have -vaapi_device in args. If the render
        // node is missing, we emit a sentinel path so ffmpeg fails
        // loudly instead of silently producing broken output.
        assert!(
            args.iter().any(|a| a == "-vaapi_device"),
            "VAAPI encode must always include -vaapi_device (even with missing render node)"
        );
    }

    /// VAAPI with 10-bit + tonemap: tonemap forces frames back to CPU,
    /// so hwaccel decode can't be used. Falls back to -vaapi_device +
    /// format=nv12,hwupload (tonemap output is 8-bit yuv420p anyway).
    #[cfg(target_os = "linux")]
    #[test]
    fn test_assemble_vaapi_10bit_tonemap_uses_vaapi_device() {
        if dri_render_nodes_for("hevc_vaapi").is_empty() {
            eprintln!("skipping: no /dev/dri/renderD* available");
            return;
        }

        let empty: &[String] = &[];
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mkv",
            video_args: &["-c:v", "hevc_vaapi"],
            pix_fmt: "p010le",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: Some(TONEMAP_HABLE),
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });

        // When tonemap is present, can't use hwaccel decode (tonemap is CPU)
        assert!(
            !args.iter().any(|a| a == "-hwaccel"),
            "VAAPI with tonemap must not use hwaccel decode"
        );
        // Must use -vaapi_device instead
        assert!(
            args.iter().any(|a| a == "-vaapi_device"),
            "VAAPI with tonemap must use -vaapi_device"
        );
        // Must have hwupload after tonemap
        let vf_pos = args.iter().position(|a| a == "-vf").unwrap();
        let vf_value = &args[vf_pos + 1];
        assert!(vf_value.contains("hwupload"));
        assert!(vf_value.contains("tonemap"));
    }

    /// Software encoder must NOT emit any hw_device_init or hwupload.
    #[test]
    fn test_assemble_software_encoder_no_hw_init() {
        let empty: &[String] = &[];
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mkv",
            video_args: &["-c:v", "libx265"],
            pix_fmt: "yuv420p",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });

        assert!(!args.iter().any(|a| a == "-vaapi_device"));
        assert!(!args.iter().any(|a| a == "-init_hw_device"));
        assert!(!args.iter().any(|a| a == "-filter_hw_device"));
        assert!(!args.iter().any(|a| a == "hwupload"));
    }

    /// NVENC must NOT emit hw_device_init (it auto-detects) and
    /// must NOT emit hwupload filter.
    #[test]
    fn test_assemble_nvenc_no_hw_init() {
        let empty: &[String] = &[];
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mkv",
            video_args: &["-c:v", "hevc_nvenc"],
            pix_fmt: "yuv420p",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });

        assert!(!args.iter().any(|a| a == "-vaapi_device"));
        assert!(!args.iter().any(|a| a == "-init_hw_device"));
        assert!(!args.iter().any(|a| a == "hwupload"));
    }

    /// QSV encoder with tonemap: the hwupload filter must be chained
    /// after the tonemap filter, not replace it. QSV hwupload is emitted
    /// only by the Linux `assemble_ffmpeg_args` branch and requires a DRI
    /// render node, so the test is gated accordingly.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_assemble_qsv_tonemap_chains_hwupload() {
        if dri_render_nodes_for("hevc_vaapi").is_empty() {
            eprintln!("skipping: no /dev/dri/renderD* available");
            return;
        }
        let empty: &[String] = &[];
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mkv",
            video_args: &["-c:v", "hevc_qsv"],
            pix_fmt: "nv12",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: Some(TONEMAP_HABLE),
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });

        let vf_pos = args.iter().position(|a| a == "-vf").unwrap();
        let vf_value = &args[vf_pos + 1];

        assert!(
            vf_value.contains("tonemap=hable"),
            "tonemap must be present"
        );
        assert!(vf_value.contains("hwupload"), "hwupload must be present");
        let tonemap_idx = vf_value.find("tonemap").unwrap();
        let hwupload_idx = vf_value.find("hwupload").unwrap();
        assert!(
            tonemap_idx < hwupload_idx,
            "tonemap must come before hwupload so it runs on CPU first"
        );
    }

    /// VAAPI encoder with tonemap: the hwupload filter must be
    /// chained after the tonemap filter. Skipped if no /dev/dri.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_assemble_vaapi_tonemap_chains_hwupload() {
        if dri_render_nodes_for("hevc_vaapi").is_empty() {
            eprintln!("skipping: no /dev/dri/renderD* available");
            return;
        }

        let empty: &[String] = &[];
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mkv",
            video_args: &["-c:v", "hevc_vaapi"],
            pix_fmt: "nv12",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: Some(TONEMAP_HABLE),
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });

        let vf_pos = args.iter().position(|a| a == "-vf").unwrap();
        let vf_value = &args[vf_pos + 1];

        assert!(vf_value.contains("tonemap=hable"));
        assert!(vf_value.contains("hwupload"));
        let tonemap_idx = vf_value.find("tonemap").unwrap();
        let hwupload_idx = vf_value.find("hwupload").unwrap();
        assert!(tonemap_idx < hwupload_idx);
    }

    // ══════════════════════════════════════════════════════════════
    //  10-bit (HDR/DV) hwupload format: p010le instead of nv12
    // ══════════════════════════════════════════════════════════════

    /// VAAPI with 10-bit HDR/DV source (no tonemap) must use hwaccel
    /// decode instead of format=p010le,hwupload, because the hwupload
    /// path silently produces green frames on AMD VAAPI. The args must
    /// contain -hwaccel vaapi, -hwaccel_device, and -hwaccel_output_format,
    /// must use scale_vaapi=format=p010 to force P010 surface format, and must
    /// NOT contain hwupload or -pix_fmt.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_assemble_vaapi_10bit_uses_hwaccel_decode() {
        if dri_render_nodes_for("hevc_vaapi").is_empty() {
            eprintln!("skipping: no /dev/dri/renderD* available");
            return;
        }

        let empty: &[String] = &[];
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mkv",
            video_args: &["-c:v", "hevc_vaapi"],
            pix_fmt: "p010le",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });

        // Must use hwaccel decode for 10-bit VAAPI
        let hwaccel_pos = args.iter().position(|a| a == "-hwaccel").unwrap();
        assert_eq!(args[hwaccel_pos + 1], "vaapi");
        let hwaccel_dev_pos = args.iter().position(|a| a == "-hwaccel_device").unwrap();
        assert!(args[hwaccel_dev_pos + 1].contains("renderD"));
        let hwaccel_fmt_pos = args
            .iter()
            .position(|a| a == "-hwaccel_output_format")
            .unwrap();
        assert_eq!(args[hwaccel_fmt_pos + 1], "vaapi");

        // Must use scale_vaapi to force P010 surface format
        let vf_pos = args.iter().position(|a| a == "-vf").unwrap();
        assert!(
            args[vf_pos + 1].contains("scale_vaapi=format=p010"),
            "10-bit VAAPI hwaccel must use scale_vaapi=format=p010, got: {}",
            args[vf_pos + 1]
        );

        // Must NOT use hwupload or -pix_fmt (encoder auto-negotiates)
        assert!(
            !args.iter().any(|a| a == "hwupload"),
            "10-bit VAAPI hwaccel must not use hwupload"
        );
        assert!(
            !args.iter().any(|a| a == "-pix_fmt"),
            "10-bit VAAPI hwaccel must not set -pix_fmt (encoder auto-negotiates)"
        );

        // Must NOT use old -vaapi_device approach
        assert!(
            !args.iter().any(|a| a == "-vaapi_device"),
            "10-bit VAAPI must use -hwaccel vaapi, not -vaapi_device"
        );
    }

    /// VAAPI with 8-bit SDR source must use format=nv12,hwupload.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_assemble_vaapi_8bit_uses_nv12() {
        if dri_render_nodes_for("hevc_vaapi").is_empty() {
            eprintln!("skipping: no /dev/dri/renderD* available");
            return;
        }

        let empty: &[String] = &[];
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mkv",
            video_args: &["-c:v", "hevc_vaapi"],
            pix_fmt: "nv12",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });

        let vf_pos = args.iter().position(|a| a == "-vf").unwrap();
        let vf_value = &args[vf_pos + 1];
        assert!(
            vf_value.contains("nv12"),
            "8-bit VAAPI must use format=nv12,hwupload, got: {vf_value}"
        );
    }

    /// QSV with 10-bit HDR/DV source must use format=p010le,hwupload.
    /// QSV args are emitted only by the Linux branch of
    /// `assemble_ffmpeg_args` and require a DRI render node.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_assemble_qsv_10bit_uses_p010le() {
        if dri_render_nodes_for("hevc_vaapi").is_empty() {
            eprintln!("skipping: no /dev/dri/renderD* available");
            return;
        }
        let empty: &[String] = &[];
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mkv",
            video_args: &["-c:v", "hevc_qsv"],
            pix_fmt: "p010le",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });

        let vf_pos = args.iter().position(|a| a == "-vf").unwrap();
        let vf_value = &args[vf_pos + 1];
        assert!(
            vf_value.contains("p010le"),
            "10-bit QSV must use format=p010le,hwupload, got: {vf_value}"
        );
        assert!(
            !vf_value.contains("nv12"),
            "10-bit QSV must not use format=nv12, got: {vf_value}"
        );
    }

    /// QSV with 8-bit SDR source must use format=nv12,hwupload.
    /// QSV args are emitted only by the Linux branch of
    /// `assemble_ffmpeg_args` and require a DRI render node.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_assemble_qsv_8bit_uses_nv12() {
        if dri_render_nodes_for("hevc_vaapi").is_empty() {
            eprintln!("skipping: no /dev/dri/renderD* available");
            return;
        }
        let empty: &[String] = &[];
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mkv",
            video_args: &["-c:v", "hevc_qsv"],
            pix_fmt: "nv12",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });

        let vf_pos = args.iter().position(|a| a == "-vf").unwrap();
        let vf_value = &args[vf_pos + 1];
        assert!(
            vf_value.contains("nv12"),
            "8-bit QSV must use format=nv12,hwupload, got: {vf_value}"
        );
    }

    // ── Colour metadata tests ─────────────────────────────────────

    /// Colour metadata flags must appear when VAAPI hwaccel decode is
    /// used (10-bit, no tonemap) because hwaccel decode does not
    /// propagate colour primaries/transfer/matrix from the input.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_colour_metadata_present_for_vaapi_hwaccel_decode() {
        if dri_render_nodes_for("hevc_vaapi").is_empty() {
            eprintln!("skipping: no /dev/dri/renderD* available");
            return;
        }

        let empty: &[String] = &[];
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mp4",
            video_args: &["-c:v", "hevc_vaapi"],
            pix_fmt: "p010le",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: Some(vec![
                "-color_primaries".into(),
                "bt2020".into(),
                "-color_trc".into(),
                "smpte2084".into(),
            ]),
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });

        assert!(
            args.iter().any(|a| a == "-color_primaries"),
            "colour metadata must include -color_primaries for VAAPI hwaccel decode"
        );
        assert!(
            args.iter().any(|a| a == "-color_trc"),
            "colour metadata must include -color_trc for VAAPI hwaccel decode"
        );
        // Colour flags must come before the output path
        let colour_pos = args.iter().position(|a| a == "-color_primaries").unwrap();
        let output_pos = args.iter().rposition(|a| a == "output.mp4").unwrap();
        assert!(
            colour_pos < output_pos,
            "colour metadata must come before output path"
        );
    }

    /// Software encode (libx265) should NOT have explicit colour
    /// metadata flags. ffmpeg propagates colour info from the input
    /// automatically; explicit flags cause haloing around text on PQ
    /// content.
    #[test]
    fn test_colour_metadata_absent_for_software_encode() {
        let empty: &[String] = &[];
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mp4",
            video_args: &["-c:v", "libx265"],
            pix_fmt: "p010le",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });

        assert!(
            !args.iter().any(|a| a == "-color_primaries"),
            "software encode must not have explicit colour metadata flags"
        );
        assert!(
            !args.iter().any(|a| a == "-color_trc"),
            "software encode must not have explicit colour metadata flags"
        );
        assert!(
            !args.iter().any(|a| a == "-color_range"),
            "software encode must not have explicit colour metadata flags"
        );
    }

    /// 8-bit VAAPI uses hwupload (not hwaccel decode), so colour
    /// metadata should not be needed even for VAAPI.
    #[cfg(target_os = "linux")]
    #[test]
    fn test_colour_metadata_absent_for_vaapi_8bit() {
        if dri_render_nodes_for("hevc_vaapi").is_empty() {
            eprintln!("skipping: no /dev/dri/renderD* available");
            return;
        }

        let empty: &[String] = &[];
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mp4",
            video_args: &["-c:v", "hevc_vaapi"],
            pix_fmt: "nv12",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });

        assert!(
            !args.iter().any(|a| a == "-color_primaries"),
            "8-bit VAAPI uses hwupload, not hwaccel decode - no colour metadata needed"
        );
    }

    /// With the size options the size is declared; without them the frames
    /// are padded to 64 multiples and the padding cropped. Never a fixed crop.
    #[test]
    fn hevc_vaapi_size_fix_decision() {
        let fix = |w, h, has| hevc_vaapi_size_fix(w, h, has).map(|f| (f.pad, f.bsf));
        let new = |bsf: &str| Some((None, bsf.to_string()));
        let old = |pad: &str, bsf: &str| Some((Some(pad.to_string()), bsf.to_string()));
        assert_eq!(
            fix(1280, 720, true),
            new("hevc_metadata=width=1280:height=720")
        );
        assert_eq!(
            fix(1920, 1080, false),
            old("pad=1920:1088", "hevc_metadata=crop_right=0:crop_bottom=8")
        );
        assert_eq!(
            fix(1000, 562, false),
            old("pad=1024:576", "hevc_metadata=crop_right=24:crop_bottom=14")
        );
        assert_eq!(fix(1280, 640, false), None);
        for has in [true, false] {
            assert_eq!(fix(1279, 720, has), None);
            assert_eq!(fix(1280, 0, has), None);
        }
        assert!(bsf_help_has_size("  -width <int>\n  -height <int>\n"));
        assert!(!bsf_help_has_size("  -crop_bottom <int>\n"));
    }

    #[test]
    fn vaapi_hevc_keeps_parameter_sets_in_the_stream_from_ffmpeg_8() {
        assert_eq!(vaapi_hevc_tag(Some(4)), "hvc1");
        assert_eq!(vaapi_hevc_tag(Some(7)), "hvc1");
        assert_eq!(vaapi_hevc_tag(Some(8)), "hev1");
        assert_eq!(vaapi_hevc_tag(None), "hev1");
    }

    #[test]
    fn output_must_be_turned_as_the_source_is() {
        use crate::probe::{Orientation, VideoLayout};
        let source = crate::probe::ProbeResult {
            video_width: 1920,
            video_height: 1080,
            orientation: Orientation([0, -1, 1, 0]),
            ..Default::default()
        };
        let out = |width, height, orientation| VideoLayout {
            width,
            height,
            orientation,
        };
        let upright = Orientation::default();
        assert!(shows_as_source(&source, out(1080, 1920, upright), false));
        assert!(shows_as_source(&source, out(1088, 1920, upright), false));
        // The matrix was dropped with the pixels unturned.
        assert!(!shows_as_source(&source, out(1920, 1080, upright), false));
        assert!(!shows_as_source(&source, out(1920, 1080, upright), true));
        // A copy keeps the matrix; a re-encode that kept it turns twice.
        assert!(shows_as_source(
            &source,
            out(1920, 1080, source.orientation),
            true
        ));
        assert!(!shows_as_source(
            &source,
            out(1080, 1920, source.orientation),
            false
        ));
    }

    #[test]
    fn pictures_ffmpeg_cannot_turn_are_not_encoded() {
        use crate::probe::Orientation;
        let mirrored = Orientation([-1, 0, 0, 1]);
        assert!(cannot_turn(mirrored, Some(4)).is_some());
        assert!(cannot_turn(mirrored, Some(6)).is_none());
        assert!(cannot_turn(Orientation([0, -1, 1, 0]), Some(4)).is_none());
        assert!(cannot_turn(Orientation([1, -1, 1, 1]), Some(8)).is_some());
    }

    /// The size filter reaches the command line.
    #[cfg(target_os = "linux")]
    #[test]
    fn vaapi_size_fix_reaches_the_command_line() {
        let empty: &[String] = &[];
        let fix = hevc_vaapi_size_fix(1920, 1080, true);
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mp4",
            video_args: &["-c:v", "hevc_vaapi"],
            pix_fmt: "p010le",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: fix.as_ref(),
            software_decode: false,
            render_node: None,
        });

        assert!(
            args.iter().any(|a| a == "-bsf:v"),
            "VAAPI 10-bit HEVC must include -bsf:v for the picture size"
        );
        assert!(
            args.windows(2)
                .any(|w| w[0] == "-bsf:v" && w[1] == "hevc_metadata=width=1920:height=1080"),
            "VAAPI 10-bit HEVC BSF must be passed as given"
        );
    }

    /// Non-VAAPI encoders must NOT include the VAAPI crop BSF.
    #[test]
    fn test_no_vaapi_bsf_for_software_encode() {
        let empty: &[String] = &[];
        let args = assemble_ffmpeg_args(&FfmpegAssemblyParts {
            input_path: "input.mkv",
            output_path: "output.mp4",
            video_args: &["-c:v", "libx265"],
            pix_fmt: "p010le",
            audio_map_args: empty,
            audio_codec_args: empty,
            is_image_source: false,
            threads: 0,
            tonemap_filter: None,
            codec_family: "hevc",
            colour_args: None,
            vaapi_size_fix: None,
            software_decode: false,
            render_node: None,
        });

        assert!(
            !args.iter().any(|a| a == "-bsf:v"),
            "software encode must not include VAAPI crop BSF"
        );
    }

    #[test]
    fn a_padded_frame_count_is_read() {
        assert_eq!(frame_count(b"frame=  150 fps= 25 q=28.0"), Some(150));
        assert_eq!(frame_count(b"frame=123456 fps=25"), Some(123456));
        assert_eq!(frame_count(b"size=  0KiB time=00:00:01.00"), None);
    }
    #[test]
    fn a_vaapi_conversion_of_p3_is_not_labelled_bt2020() {
        let mut probe = crate::test_helpers::synthetic_probe("hevc", 8.0, 10.0, true);
        probe.label = crate::probe::Label {
            primaries: Some("smpte432".into()),
            transfer: Some("smpte2084".into()),
            matrix: Some("bt2020nc".into()),
            ..Default::default()
        };
        let args = vaapi_colour_args(&probe, false);
        assert_eq!(args[..2], ["-color_primaries", "smpte432"]);
        // A copy keeps the stream, which already says so.
        assert!(label_copy_args(&probe).is_empty());
        probe.label.from_header = true;
        assert_eq!(label_copy_args(&probe), probe.label.options());
        assert_eq!(label_copy_args(&probe)[1], "smpte432");
    }

    #[test]
    fn dolby_vision_that_states_no_label_is_given_its_base_layers() {
        let mut probe = crate::test_helpers::synthetic_probe("hevc", 8.0, 10.0, true);
        probe.label = Default::default();
        for (compat, transfer) in [(1, "smpte2084"), (2, "bt709"), (4, "arib-std-b67")] {
            probe.dovi_bl_compat_id = Some(compat);
            let args = vaapi_colour_args(&probe, true);
            assert!(
                args.windows(2).any(|a| a == ["-color_trc", transfer]),
                "{args:?}"
            );
        }
    }

    /// NVENC before ffmpeg 7.1 puts B-frames out of order on the fine time
    /// base, so it is given none there.
    #[test]
    fn keeping_every_picture_gives_old_nvenc_no_b_frames() {
        let command = |encoder: &str, more: &[&str], major| {
            let mut args: Vec<String> = ["-i", "in", "-vsync", "cfr", "-c:v", encoder]
                .iter()
                .chain(more)
                .chain(&["out"])
                .map(|a| a.to_string())
                .collect();
            keep_every_picture(&mut args, major);
            args.join(" ")
        };
        let timed = "-fps_mode vfr -enc_time_base:v 1/90000";
        for encoder in ["h264_nvenc", "hevc_nvenc", "av1_nvenc"] {
            for major in [Some(6), Some(7), None] {
                assert_eq!(
                    command(encoder, &[], major),
                    format!("-i in -c:v {encoder} {timed} -bf 0 out")
                );
                assert_eq!(
                    command(encoder, &["-bf", "3"], major),
                    format!("-i in -c:v {encoder} -bf 0 {timed} out")
                );
                assert_eq!(
                    command(encoder, &["-bf", "0"], major),
                    format!("-i in -c:v {encoder} -bf 0 {timed} out")
                );
            }
            assert_eq!(
                command(encoder, &[], Some(4)),
                format!("-i in -c:v {encoder} -vsync vfr -enc_time_base:v 1/90000 -bf 0 out")
            );
            assert_eq!(
                command(encoder, &["-bf", "3"], Some(8)),
                format!("-i in -c:v {encoder} -bf 3 {timed} out")
            );
            assert_eq!(
                command(encoder, &[], Some(8)),
                format!("-i in -c:v {encoder} {timed} out")
            );
        }
        for encoder in [
            "libx264",
            "libx265",
            "libsvtav1",
            "h264_vaapi",
            "hevc_qsv",
            "h264_amf",
        ] {
            for major in [Some(6), Some(8), None] {
                assert_eq!(
                    command(encoder, &[], major),
                    format!("-i in -c:v {encoder} {timed} out")
                );
                assert_eq!(
                    command(encoder, &["-bf", "3"], major),
                    format!("-i in -c:v {encoder} -bf 3 {timed} out")
                );
            }
        }
    }
}
