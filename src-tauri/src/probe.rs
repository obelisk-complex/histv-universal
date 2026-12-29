use serde::{Deserialize, Serialize};

use crate::events::EventSink;
use crate::ffmpeg;
use crate::queue::AudioStreamInfo;

/// How a video stream asks to be shown: the signs of the 2x2 part of its
/// display matrix, `[a, b, c, d]`, with x' = ax + cy and y' = bx + dy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Orientation(pub [i8; 4]);

impl Default for Orientation {
    fn default() -> Self {
        Self([1, 0, 0, 1])
    }
}

impl Orientation {
    pub fn is_upright(self) -> bool {
        self == Self::default()
    }

    pub fn is_mirrored(self) -> bool {
        let [a, b, c, d] = self.0;
        a * d - b * c < 0
    }

    /// Turned by a multiple of 90 degrees, mirrored or not.
    pub fn is_right_angled(self) -> bool {
        let [a, b, c, d] = self.0;
        (b == 0 && c == 0) || (a == 0 && d == 0)
    }

    /// The display matrix of one ffprobe `-of json` stream; upright without
    /// one.
    fn from_stream(stream: &serde_json::Value) -> Self {
        stream["side_data_list"]
            .as_array()
            .into_iter()
            .flatten()
            .find_map(|sd| Self::parse(sd["displaymatrix"].as_str()?))
            .unwrap_or_default()
    }

    /// ffprobe prints the matrix as three "offset: x y z" rows.
    fn parse(dump: &str) -> Option<Self> {
        let mut rows = dump.lines().filter_map(|line| {
            let mut values = line.split_once(':')?.1.split_whitespace();
            let mut next = || Some(values.next()?.parse::<i64>().ok()?.signum() as i8);
            Some([next()?, next()?])
        });
        let ([a, b], [c, d]) = (rows.next()?, rows.next()?);
        Some(Self([a, b, c, d]))
    }
}

/// The stored size of a video stream and how it is to be shown.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoLayout {
    pub width: u32,
    pub height: u32,
    pub orientation: Orientation,
}

/// Run ffprobe on the first video stream of `path` and return the first entry
/// of the JSON list `key`.
async fn first_video_entry(
    path: &std::path::Path,
    extra: &[&str],
    key: &str,
) -> Option<serde_json::Value> {
    let mut cmd = ffmpeg::ffprobe_command();
    cmd.args(["-v", "error", "-select_streams", "v:0", "-of", "json"])
        .args(extra)
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let out = crate::encoder::output_with_timeout(cmd, std::time::Duration::from_secs(60)).await?;
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    json[key].get(0).cloned()
}

fn size_of(entry: &serde_json::Value) -> Option<(u32, u32)> {
    let side = |key: &str| u32::try_from(entry[key].as_u64()?).ok();
    Some((side("width")?, side("height")?))
}

/// The layout `path`'s header declares.
pub async fn read_layout(path: &std::path::Path) -> Option<VideoLayout> {
    let stream = first_video_entry(path, &["-show_streams"], "streams").await?;
    let (width, height) = size_of(&stream)?;
    Some(VideoLayout {
        width,
        height,
        orientation: Orientation::from_stream(&stream),
    })
}

/// The size the first frame of video stream `n` of `path` decodes to, turned as
/// it is shown. A header can declare another size: AMD's AV1 encoder pads the
/// picture and the container still says the source's. The caller limits how
/// long this may take.
pub async fn decoded_picture(path: &std::path::Path, n: usize) -> Option<(u32, u32)> {
    let mut cmd = ffmpeg::ffprobe_command();
    cmd.args(["-v", "error", "-select_streams", &format!("V:{n}")])
        .args(["-read_intervals", "%+#64", "-of", "json"])
        // The rotation comes with the whole stream: ffprobe 4.4 rejects a
        // `stream_side_data` entry, and the command with it.
        .args(["-show_entries", "frame=width,height", "-show_streams"])
        .arg(path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let out = crate::suspend::helper_output(&mut cmd).await.ok()?;
    let json: serde_json::Value = serde_json::from_slice(&out.stdout).ok()?;
    let (width, height) = size_of(json["frames"].get(0)?)?;
    let rotation = json["streams"][0]["side_data_list"]
        .as_array()
        .into_iter()
        .flatten()
        .find_map(|sd| sd["rotation"].as_f64())
        .map_or(0, |r| r.round() as i32);
    Some(displayed_size(width, height, rotation))
}

/// The `key=value` fields of a line of ffprobe's `-of compact`. ffprobe 4.4
/// runs a side data section into the line with no separator
/// (`channels=6side_data|`), so that word is cut from the end of a value.
pub(crate) fn compact_fields(line: &str) -> impl Iterator<Item = (&str, &str)> {
    line.split('|')
        .filter_map(|f| f.split_once('='))
        .map(|(key, value)| (key, value.strip_suffix("side_data").unwrap_or(value)))
}

/// Bits per sample of ffmpeg's pixel format `pix_fmt`. Anything of 8 bits or
/// fewer, and any name not recognised, counts as 8.
pub fn bit_depth(pix_fmt: &str) -> u8 {
    let name = pix_fmt.trim_end_matches("le").trim_end_matches("be");
    let name = name.trim_end_matches("msb");
    // Planar formats end in "p" and their depth, floats in "f" and theirs.
    for (suffix, depth) in [
        ("p9", 9),
        ("p10", 10),
        ("p12", 12),
        ("p14", 14),
        ("p16", 16),
        ("p32", 32),
        ("f16", 16),
        ("f32", 32),
    ] {
        if name.ends_with(suffix) {
            return depth;
        }
    }
    // Grey, with or without alpha: gray12, ya16.
    if let Some(digits) = name
        .strip_prefix("gray")
        .or_else(|| name.strip_prefix("ya"))
    {
        return digits.parse().map_or(8, |depth: u8| depth.max(8));
    }
    for (prefix, depth) in [
        ("p010", 10),
        ("p210", 10),
        ("p410", 10),
        ("y210", 10),
        ("nv20", 10),
        ("xv30", 10),
        ("v30x", 10),
        ("x2rgb10", 10),
        ("x2bgr10", 10),
        ("p012", 12),
        ("p212", 12),
        ("p412", 12),
        ("y212", 12),
        ("xv36", 12),
        ("xyz12", 12),
        ("p016", 16),
        ("p216", 16),
        ("p416", 16),
        ("y216", 16),
        ("xv48", 16),
        ("ayuv64", 16),
        ("rgb48", 16),
        ("bgr48", 16),
        ("rgba64", 16),
        ("bgra64", 16),
        ("rgb96", 32),
        ("bgr96", 32),
        ("rgba128", 32),
    ] {
        if name.starts_with(prefix) {
            return depth;
        }
    }
    if name.starts_with("bayer_") && name.ends_with("16") {
        return 16;
    }
    8
}

/// Whether `pix_fmt` holds more than 8 bits per sample.
pub fn is_high_bit_depth(pix_fmt: &str) -> bool {
    bit_depth(pix_fmt) > 8
}

/// Whether `path`'s video is what Compatibility mode puts out: H.264 in 8-bit
/// 4:2:0. `false` when that cannot be read.
pub fn is_compat_video(path: &std::path::Path) -> bool {
    let mut cmd = crate::ffmpeg::ffprobe_command();
    let output = cmd
        .as_std_mut()
        .args(["-v", "error", "-select_streams", "V:0"])
        .args([
            "-show_entries",
            "stream=codec_name,pix_fmt",
            "-of",
            "csv=p=0",
        ])
        .arg(path)
        .output();
    output.is_ok_and(|o| shows_compat_video(&String::from_utf8_lossy(&o.stdout)))
}

/// ffprobe's "codec,pix_fmt". A transport stream lists the track once more
/// under its programme, and a rotated one can leave a comma at the end.
fn shows_compat_video(shown: &str) -> bool {
    let line = shown.lines().find(|l| !l.is_empty()).unwrap_or_default();
    let mut fields = line.trim().split(',');
    fields.next() == Some("h264") && matches!(fields.next(), Some("yuv420p" | "yuvj420p"))
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProbeResult {
    pub video_codec: String,
    #[serde(default)]
    pub pix_fmt: String,
    pub video_width: u32,
    pub video_height: u32,
    pub video_bitrate_bps: f64,
    pub video_bitrate_mbps: f64,
    pub is_hdr: bool,
    pub color_transfer: String,
    pub audio_streams: Vec<AudioStreamInfo>,
    pub duration_secs: f64,
    pub dovi_profile: Option<u8>,
    pub dovi_bl_compat_id: Option<u8>,
    pub has_hdr10plus: bool,
    /// HDR10+ profile of the first frame: "A", "B", "N/A" (neither), or
    /// empty when unknown.
    #[serde(default)]
    pub hdr10plus_profile: String,
    /// Display-matrix rotation of the video stream in degrees (0 when
    /// none). ffmpeg rotates on decode, so 90/270 swap the output size.
    #[serde(default)]
    pub video_rotation: i32,
    /// The stream's display matrix, which also says whether it is mirrored.
    #[serde(default)]
    pub orientation: Orientation,
    pub video_fps: f64,
    pub subtitle_stream_count: u32,
    /// Codec of each subtitle stream, in stream order (`hdmv_pgs_subtitle`,
    /// `subrip`, ...).
    #[serde(default)]
    pub subtitle_codecs: Vec<String>,
    /// Dolby Vision that libx265 cannot code natively: the output would be
    /// profile 8.1, for which x265 requires mastering display metadata, and
    /// the source has none.
    #[serde(default)]
    pub x265_refuses_dovi: bool,
}

/// The start of an HDR10+ (SMPTE ST 2094-40) ITU-T T.35 message: country,
/// provider, provider-oriented code and application identifier. HEVC SEIs,
/// AV1 metadata OBUs and Matroska block additions all carry these bytes as
/// they are (no zero pair, so no emulation prevention byte among them).
const HDR10PLUS_T35: [u8; 6] = [0xB5, 0x00, 0x3C, 0x00, 0x01, 0x04];

/// How far into a file the queue probe looks for HDR10+. The encode reads the
/// whole file, so this only decides what the queue shows beforehand.
const HDR10PLUS_PROBE_BYTES: u64 = 32 * 1024 * 1024;

/// Read `path`, up to `limit` bytes, for HDR10+ metadata anywhere in it.
/// `Ok(None)` when `stop` asked for the read to end.
///
/// The file's own bytes are searched, so no codec or ffmpeg version is
/// needed. A compressed video track (Matroska zlib) hides the bytes.
pub async fn scan_for_hdr10plus(
    path: &std::path::Path,
    limit: Option<u64>,
    stop: impl Fn() -> bool,
) -> std::io::Result<Option<bool>> {
    use tokio::io::AsyncReadExt;
    let mut file = tokio::fs::File::open(path)
        .await?
        .take(limit.unwrap_or(u64::MAX));
    // The last bytes of each read are kept for a match across the boundary.
    const KEEP: usize = HDR10PLUS_T35.len() - 1;
    let mut buf = vec![0u8; KEEP + 4 * 1024 * 1024];
    let mut held = 0;
    loop {
        if stop() {
            return Ok(None);
        }
        let n = file.read(&mut buf[held..]).await?;
        if n == 0 {
            return Ok(Some(false));
        }
        let end = held + n;
        if has_hdr10plus_bytes(&buf[..end]) {
            return Ok(Some(true));
        }
        held = end.min(KEEP);
        buf.copy_within(end - held..end, 0);
    }
}

fn has_hdr10plus_bytes(data: &[u8]) -> bool {
    data.iter()
        .enumerate()
        .any(|(i, &b)| b == HDR10PLUS_T35[0] && data[i..].starts_with(&HDR10PLUS_T35))
}

/// Run ffprobe with the given arguments and return trimmed stdout.
async fn run_ffprobe(args: &[&str]) -> Result<String, String> {
    let output = ffmpeg::ffprobe_command()
        .args(args)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .map_err(|e| format!("Failed to spawn ffprobe: {e}"))?
        .wait_with_output()
        .await
        .map_err(|e| format!("ffprobe wait failed: {e}"))?;

    Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

/// Public ffprobe runner for use by other modules (e.g. mkv_tags deep repair).
pub async fn run_ffprobe_public(args: &[&str]) -> Result<String, String> {
    run_ffprobe(args).await
}

/// Parse a duration tag like "01:23:45.678" into seconds (#10).
/// Splits on ':' only so that the seconds part retains its fractional
/// component (e.g. "45.678" parses as 45.678 via f64::parse).
fn parse_duration_tag(s: &str) -> Option<f64> {
    if !s.contains(':') {
        return None;
    }
    let parts: Vec<&str> = s.split(':').collect();
    if parts.len() < 3 {
        return None;
    }
    let h: f64 = parts[0].parse().ok()?;
    let m: f64 = parts[1].parse().ok()?;
    let sec: f64 = parts[2].parse().ok()?;
    Some(h * 3600.0 + m * 60.0 + sec)
}

/// Attempt to parse a non-empty, non-"N/A" numeric string.
fn parse_numeric(s: &str) -> Option<f64> {
    let trimmed = s.trim();
    if trimmed.is_empty() || trimmed == "N/A" {
        return None;
    }
    trimmed.parse::<f64>().ok().filter(|v| *v > 0.0)
}

/// Full file probe: codec, dimensions, bitrate, HDR, and audio streams -
/// all gathered in a single ffprobe invocation where possible.
///
/// Previously this spawned 3-6 separate ffprobe processes per file.
/// Now the primary call requests all video/audio stream data plus format
/// metadata in one go. Only the packet-counting bitrate fallback (tier 4)
/// requires a second invocation, and that's rare.
pub async fn probe_file(file_path: &str, sink: &dyn EventSink) -> Result<ProbeResult, String> {
    // Animated WebP: ffprobe can't extract metadata, use RIFF parser
    if file_path.to_lowercase().ends_with(".webp") {
        if let Ok(Some(info)) = crate::webp_decode::probe_webp(std::path::Path::new(file_path)) {
            let duration = info.total_duration_ms as f64 / 1000.0;
            let file_size = std::fs::metadata(file_path).map(|m| m.len()).unwrap_or(0);
            let bitrate_bps = if duration > 0.0 {
                (file_size as f64 * 8.0) / duration
            } else {
                0.0
            };
            return Ok(ProbeResult {
                video_codec: "webp".to_string(),
                pix_fmt: String::new(),
                video_width: info.width,
                video_height: info.height,
                video_bitrate_bps: bitrate_bps,
                video_bitrate_mbps: bitrate_bps / 1_000_000.0,
                is_hdr: false,
                color_transfer: String::new(),
                audio_streams: Vec::new(),
                duration_secs: duration,
                dovi_profile: None,
                dovi_bl_compat_id: None,
                has_hdr10plus: false,
                hdr10plus_profile: String::new(),
                video_rotation: 0,
                orientation: Orientation::default(),
                video_fps: if duration > 0.0 {
                    info.frame_count as f64 / duration
                } else {
                    30.0
                },
                subtitle_stream_count: 0,
                subtitle_codecs: Vec::new(),
                x265_refuses_dovi: false,
            });
        }
        // Fall through to normal probe if RIFF parse fails
        // (might be a static WebP, which ffprobe can handle)
    }

    // ── Single-pass probe: all streams + format in one call ──
    let json_raw = run_ffprobe(&[
        "-v",
        "error",
        "-show_streams",
        "-show_format",
        "-of",
        "json",
        file_path,
    ])
    .await
    .unwrap_or_default();

    let json: serde_json::Value =
        serde_json::from_str(&json_raw).unwrap_or(serde_json::Value::Null);

    let streams = json["streams"].as_array();
    let format = &json["format"];

    // ── Single-pass stream extraction (#9) ──
    // Extract both video and audio stream info in one iteration.
    let mut video_codec = String::new();
    let mut pix_fmt = String::new();
    let mut video_width: u32 = 0;
    let mut video_height: u32 = 0;
    let mut stream_bitrate: Option<f64> = None;
    let mut is_hdr = false;
    let mut color_transfer = String::new();
    let mut tag_bytes: Option<f64> = None;
    let mut tag_duration: Option<f64> = None;
    let mut audio_streams: Vec<AudioStreamInfo> = Vec::new();
    let mut audio_index: u32 = 0;
    let mut dovi_profile: Option<u8> = None;
    let mut dovi_bl_compat_id: Option<u8> = None;
    let mut has_mastering_display = false;
    let mut has_hdr10plus = false;
    let mut hdr10plus_profile = String::new();
    let mut video_rotation: i32 = 0;
    let mut orientation = Orientation::default();
    let mut video_fps: f64 = 0.0;
    let mut subtitle_stream_count: u32 = 0;
    let mut subtitle_codecs: Vec<String> = Vec::new();

    if let Some(streams_arr) = streams {
        for s in streams_arr {
            let codec_type = s["codec_type"].as_str().unwrap_or("");
            if codec_type == "subtitle" {
                subtitle_stream_count += 1;
                subtitle_codecs.push(s["codec_name"].as_str().unwrap_or("").to_string());
            }

            if codec_type == "video" && video_codec.is_empty() {
                // First video stream

                // ── Dolby Vision / HDR10+ side data detection ──
                if let Some(side_data_list) = s["side_data_list"].as_array() {
                    (dovi_profile, dovi_bl_compat_id) = dovi_record(s);
                    for sd in side_data_list {
                        let sd_type = sd["side_data_type"].as_str().unwrap_or("");
                        has_mastering_display |= sd_type == MASTERING_DISPLAY;
                        if sd_type.contains("HDR10+")
                            || sd_type.contains("SMPTE2094-40")
                            || sd_type.contains("HDR Dynamic Metadata")
                        {
                            has_hdr10plus = true;
                        }
                    }
                }
                video_rotation = stream_rotation(s);
                orientation = Orientation::from_stream(s);
                video_codec = s["codec_name"].as_str().unwrap_or("").to_string();
                pix_fmt = s["pix_fmt"].as_str().unwrap_or("").to_string();
                video_width = s["width"].as_u64().unwrap_or(0) as u32;
                video_height = s["height"].as_u64().unwrap_or(0) as u32;

                // Tier 1: stream-level bit_rate
                if let Some(br_str) = s["bit_rate"].as_str() {
                    stream_bitrate = parse_numeric(br_str);
                }

                // MKV stream tags - always extract for duration even if bitrate is found
                let tags = &s["tags"];
                if stream_bitrate.is_none() {
                    // Tier 2: NUMBER_OF_BYTES for bitrate calculation
                    for key in &["NUMBER_OF_BYTES", "number_of_bytes", "Number_Of_Bytes"] {
                        if let Some(v) = tags[*key].as_str() {
                            tag_bytes = parse_numeric(v);
                            if tag_bytes.is_some() {
                                break;
                            }
                        }
                    }
                }
                // Always try to extract DURATION tag (needed for duration_secs)
                if tag_duration.is_none() {
                    for key in &["DURATION", "duration", "Duration"] {
                        if let Some(v) = tags[*key].as_str() {
                            tag_duration = parse_duration_tag(v);
                            if tag_duration.is_some() {
                                break;
                            }
                        }
                    }
                }

                // HDR detection via colour metadata
                let ct = s["color_transfer"].as_str().unwrap_or("");
                if ct == "smpte2084" || ct == "arib-std-b67" {
                    is_hdr = true;
                    color_transfer = ct.to_string();
                }

                // Frame rate: parse "N/D" fraction from r_frame_rate,
                // fall back to avg_frame_rate. Conservative 30fps default
                // if both are missing (used only for container overhead
                // estimation in the post-encode size deadband).
                video_fps = s["r_frame_rate"]
                    .as_str()
                    .or_else(|| s["avg_frame_rate"].as_str())
                    .and_then(|frac| {
                        let parts: Vec<&str> = frac.split('/').collect();
                        if parts.len() == 2 {
                            let num: f64 = parts[0].parse().ok()?;
                            let den: f64 = parts[1].parse().ok()?;
                            if den > 0.0 {
                                Some(num / den)
                            } else {
                                None
                            }
                        } else {
                            None
                        }
                    })
                    .unwrap_or(30.0);
            } else if codec_type == "audio" {
                // Audio stream - extract in the same pass (#9)
                let codec = s["codec_name"].as_str().unwrap_or("unknown").to_string();
                let br_kbps: u32 = s["bit_rate"]
                    .as_str()
                    .and_then(|v| v.parse::<u64>().ok())
                    .and_then(|v| u32::try_from(v / 1000).ok())
                    .unwrap_or(0);

                audio_streams.push(AudioStreamInfo {
                    index: audio_index,
                    codec,
                    bitrate_kbps: br_kbps,
                    channels: s["channels"]
                        .as_u64()
                        .and_then(|v| u32::try_from(v).ok())
                        .unwrap_or(0),
                    channel_layout: s["channel_layout"].as_str().unwrap_or("").to_string(),
                });
                audio_index += 1;
            }
        }
    }

    // ── Resolve video bitrate ──
    // Compute from file size and duration rather than trusting stream/format
    // metadata, which can report nominal or max rates instead of actual
    // averages (e.g. MPEG1 streams report the sequence header's declared
    // rate, not the real average).
    let file_size = std::fs::metadata(file_path).map(|m| m.len()).unwrap_or(0);
    let audio_total_bps: f64 = audio_streams
        .iter()
        .map(|s| s.bitrate_kbps as f64 * 1000.0)
        .sum();

    // Duration: resolve early so we can use it for bitrate computation.
    // Reuses the same six-tier waterfall that was previously below.

    // ── Extract duration ──
    // Six-tier waterfall: format duration → video stream duration →
    // video stream MKV tags → audio stream duration → audio stream
    // MKV tags → packet-scan fallback.
    let duration_secs = format["duration"]
        .as_str()
        .and_then(parse_numeric)
        .or_else(|| {
            // Tier 2: video stream "duration" field
            streams.and_then(|arr| {
                arr.iter().find_map(|s| {
                    if s["codec_type"].as_str().unwrap_or("") == "video" {
                        s["duration"].as_str().and_then(parse_numeric)
                    } else {
                        None
                    }
                })
            })
        })
        .or(tag_duration) // Tier 3: video stream MKV DURATION tag
        .or_else(|| {
            // Tier 4: audio stream "duration" field
            streams.and_then(|arr| {
                arr.iter().find_map(|s| {
                    if s["codec_type"].as_str().unwrap_or("") == "audio" {
                        s["duration"].as_str().and_then(parse_numeric)
                    } else {
                        None
                    }
                })
            })
        })
        .or_else(|| {
            // Tier 5: audio stream MKV DURATION tags
            streams.and_then(|arr| {
                arr.iter().find_map(|s| {
                    if s["codec_type"].as_str().unwrap_or("") == "audio" {
                        let tags = &s["tags"];
                        for key in &["DURATION", "duration", "Duration"] {
                            if let Some(v) = tags[*key].as_str() {
                                let parsed = parse_duration_tag(v);
                                if parsed.is_some() {
                                    return parsed;
                                }
                            }
                        }
                    }
                    None
                })
            })
        })
        .unwrap_or(0.0);

    // Tier 6: if all metadata-based approaches failed, ask ffprobe to
    // calculate duration by scanning the file. This is slower but
    // reliable for containers with missing or corrupt duration headers.
    let duration_secs = if duration_secs > 0.0 {
        duration_secs
    } else {
        let scanned = packet_scan_duration(file_path, sink).await;
        if scanned <= 0.0 {
            return Err(format!(
                "Could not determine duration for '{}' — all six tiers failed",
                file_path
            ));
        }
        scanned
    };

    let video_bitrate_bps = if file_size > 0 && duration_secs > 0.0 {
        let total_bps = (file_size as f64 * 8.0) / duration_secs;
        (total_bps - audio_total_bps).max(0.0)
    } else if let Some(bps) = stream_bitrate {
        bps
    } else if let (Some(bytes), Some(dur)) = (tag_bytes, tag_duration) {
        if dur > 0.0 {
            (bytes * 8.0) / dur
        } else {
            0.0
        }
    } else if let Some(bps) = format["bit_rate"].as_str().and_then(parse_numeric) {
        bps
    } else {
        packet_count_bitrate(file_path, sink).await
    };

    // If no video stream was found, the file is not a valid video
    if video_codec.is_empty() {
        return Err("No video stream found".to_string());
    }

    // HDR10+ is per-frame side data, which -show_streams never reports.
    // Read the first frame of PQ HEVC sources to find it. The same frame
    // shows the mastering display metadata libx265 needs for DV 8.1.
    let find_hdr10plus = !has_hdr10plus && video_codec == "hevc" && color_transfer == "smpte2084";
    // ffprobe 4.4 sees no Dolby Vision record in Matroska, and a file taken
    // for plain HDR would be copied or encoded without it.
    if dovi_profile.is_none() && matches!(video_codec.as_str(), "hevc" | "av1") {
        (dovi_profile, dovi_bl_compat_id) = matroska_dovi_record(std::path::Path::new(file_path));
    }

    let makes_dovi_81 = matches!(dovi_profile, Some(8 | 10))
        && (dovi_bl_compat_id == Some(1) || color_transfer == "smpte2084");
    if find_hdr10plus || (makes_dovi_81 && !has_mastering_display) {
        let mut cmd = ffmpeg::ffprobe_command();
        cmd.args([
            "-v",
            "error",
            "-select_streams",
            "v:0",
            "-read_intervals",
            "%+#1",
            // Not -show_entries: ffprobe 4.4 has no frame_side_data section.
            "-show_frames",
            "-of",
            "json",
            file_path,
        ])
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
        // Decodes one frame; the limit guards against a stuck decoder.
        let frame_json =
            crate::encoder::output_with_timeout(cmd, std::time::Duration::from_secs(30))
                .await
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();
        has_mastering_display |= frames_json_has_mastering_display(&frame_json);
        if let Some(profile) = frames_json_hdr10plus_profile(&frame_json).filter(|_| find_hdr10plus)
        {
            has_hdr10plus = true;
            hdr10plus_profile = profile.to_string();
        }
    }

    // HDR10+ can start after the first picture, and ffprobe reports it for
    // HEVC only here. A failed read is left to the encode, which reads again.
    if !has_hdr10plus
        && matches!(video_codec.as_str(), "hevc" | "av1" | "vp9")
        && color_transfer == "smpte2084"
    {
        let found = scan_for_hdr10plus(
            std::path::Path::new(file_path),
            Some(HDR10PLUS_PROBE_BYTES),
            || false,
        )
        .await;
        has_hdr10plus = matches!(found, Ok(Some(true)));
    }

    let video_bitrate_mbps = video_bitrate_bps / 1_000_000.0;

    Ok(ProbeResult {
        video_codec,
        pix_fmt,
        video_width,
        video_height,
        video_bitrate_bps,
        video_bitrate_mbps,
        is_hdr,
        color_transfer,
        audio_streams,
        duration_secs,
        dovi_profile,
        dovi_bl_compat_id,
        has_hdr10plus,
        hdr10plus_profile,
        video_rotation,
        orientation,
        video_fps,
        subtitle_stream_count,
        subtitle_codecs,
        x265_refuses_dovi: makes_dovi_81 && !has_mastering_display,
    })
}

/// HDR10+ profile of the first frame carrying HDR10+ (SMPTE ST 2094-40)
/// side data in ffprobe `-show_frames -of json` output, or
/// `None` when no frame has any. Mirrors the hdr10plus crate: "A" has no
/// target display luminance and no tone mapping, "B" has both a target and
/// a Bezier curve, anything else is "N/A".
/// Profile and base-layer compatibility id of an ffprobe stream object's
/// Dolby Vision configuration record.
fn dovi_record(stream: &serde_json::Value) -> (Option<u8>, Option<u8>) {
    let record = stream["side_data_list"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|sd| sd["side_data_type"] == "DOVI configuration record");
    let field = |name: &str| {
        record
            .and_then(|r| r[name].as_u64())
            .and_then(|v| u8::try_from(v).ok())
    };
    (field("dv_profile"), field("dv_bl_signal_compatibility_id"))
}

/// `dovi_record` of the file's first video stream. `(None, None)` when
/// ffprobe cannot read one.
pub async fn dovi_record_of(path: &std::path::Path) -> (Option<u8>, Option<u8>) {
    let output = crate::ffmpeg::ffprobe_command()
        .args(["-v", "error", "-select_streams", "v:0", "-show_streams"])
        .args(["-of", "json"])
        .arg(path)
        .output()
        .await;
    let json: serde_json::Value = output
        .ok()
        .and_then(|o| serde_json::from_slice(&o.stdout).ok())
        .unwrap_or_default();
    match dovi_record(&json["streams"][0]) {
        (None, _) => matroska_dovi_record(path),
        record => record,
    }
}

fn matroska_dovi_record(path: &std::path::Path) -> (Option<u8>, Option<u8>) {
    crate::mkv_tags::dovi_record(path).map_or((None, None), |(p, c)| (Some(p), Some(c)))
}

/// Display-matrix rotation of an ffprobe stream object, in degrees.
pub fn stream_rotation(stream: &serde_json::Value) -> i32 {
    // "DisplayMatrix" in ffprobe 8, "Display Matrix" in older releases.
    stream["side_data_list"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|sd| {
            sd["side_data_type"]
                .as_str()
                .is_some_and(|t| t.replace(' ', "") == "DisplayMatrix")
        })
        .and_then(|sd| sd["rotation"].as_f64())
        .map(|r| r.round() as i32)
        .unwrap_or(0)
}

/// Picture size after ffmpeg's automatic rotation.
pub fn displayed_size(width: u32, height: u32, rotation: i32) -> (u32, u32) {
    if rotation.rem_euclid(180) == 90 {
        (height, width)
    } else {
        (width, height)
    }
}

/// ffprobe's `side_data_type` for SMPTE ST 2086 mastering display metadata.
const MASTERING_DISPLAY: &str = "Mastering display metadata";

/// Whether a frame in ffprobe `-show_frames -of json` output carries
/// mastering display metadata.
fn frames_json_has_mastering_display(json: &str) -> bool {
    let v: serde_json::Value = serde_json::from_str(json).unwrap_or_default();
    v["frames"].as_array().into_iter().flatten().any(|f| {
        f["side_data_list"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|sd| sd["side_data_type"] == MASTERING_DISPLAY)
    })
}

pub fn frames_json_hdr10plus_profile(json: &str) -> Option<&'static str> {
    let v: serde_json::Value = serde_json::from_str(json).unwrap_or(serde_json::Value::Null);
    let sd = v["frames"].as_array()?.iter().find_map(|f| {
        f["side_data_list"].as_array()?.iter().find(|sd| {
            sd["side_data_type"]
                .as_str()
                .is_some_and(|t| t.contains("SMPTE2094-40") || t.contains("HDR10+"))
        })
    })?;
    // ffprobe prints rationals as "400/1"; a missing field reads as zero.
    let num = |k: &str| match &sd[k] {
        serde_json::Value::Number(n) => n.as_f64().unwrap_or(0.0),
        serde_json::Value::String(s) => {
            let mut it = s.split('/');
            let n: f64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(0.0);
            let d: f64 = it.next().and_then(|x| x.parse().ok()).unwrap_or(1.0);
            if d == 0.0 {
                0.0
            } else {
                n / d
            }
        }
        _ => 0.0,
    };
    let target = num("targeted_system_display_maximum_luminance");
    let tone_mapping = !sd["knee_point_x"].is_null();
    let anchors = num("num_bezier_curve_anchors");
    Some(match (tone_mapping, target > 0.0) {
        (false, false) => "A",
        (true, true) if anchors > 0.0 => "B",
        _ => "N/A",
    })
}

/// Tier 6 duration fallback: determine duration by reading the last
/// video packet's PTS from the file. This handles containers where the
/// duration header is missing or corrupt (e.g. some MKV muxing tools).
///
/// Uses `-read_intervals 99999%+#1` to seek near the end and read one
/// packet, extracting its pts_time as an approximation of total duration.
/// Falls back to a full `-count_packets` scan if the seek approach fails.
async fn packet_scan_duration(file_path: &str, sink: &dyn EventSink) -> f64 {
    sink.log("[probe] Duration missing from metadata, scanning file...");

    // Approach 1: seek near the end and read the last packet's PTS.
    // This is fast even on large files since ffprobe seeks by percentage.
    let raw = run_ffprobe(&[
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-read_intervals",
        "99999%+#1",
        "-show_entries",
        "packet=pts_time",
        "-of",
        "default=noprint_wrappers=1:nokey=1",
        file_path,
    ])
    .await
    .unwrap_or_default();

    if let Some(dur) = parse_numeric(raw.lines().last().unwrap_or("")) {
        sink.log(&format!("[probe] Duration from packet scan: {:.2}s", dur));
        return dur;
    }

    // Approach 2: force ffprobe to calculate duration via the demuxer
    // by requesting format duration with -count_packets.
    let raw2 = run_ffprobe(&[
        "-v",
        "error",
        "-count_packets",
        "-show_entries",
        "format=duration",
        "-of",
        "default=noprint_wrappers=1:nokey=1",
        file_path,
    ])
    .await
    .unwrap_or_default();

    let dur = parse_numeric(&raw2).unwrap_or(0.0);
    if dur > 0.0 {
        sink.log(&format!("[probe] Duration from packet count: {:.2}s", dur));
        return dur;
    }

    // Approach 3: read every video packet and take the end of the last one.
    // APNG has no duration field anywhere and cannot be seeked, so the seek
    // in approach 1 lands on the first packet (pts 0). The files this reaches
    // are small, and the output is two numbers per frame.
    let raw3 = run_ffprobe(&[
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "packet=pts_time,duration_time",
        "-of",
        "csv=p=0",
        file_path,
    ])
    .await
    .unwrap_or_default();

    let dur = packet_span_end(&raw3).unwrap_or(0.0);
    if dur > 0.0 {
        sink.log(&format!("[probe] Duration from packet span: {:.2}s", dur));
    }
    dur
}

/// End time of the last packet in `pts_time,duration_time` CSV lines: the
/// largest `pts + duration`. A missing duration counts as zero, so a stream
/// without packet durations still yields its last PTS.
fn packet_span_end(csv: &str) -> Option<f64> {
    csv.lines()
        .filter_map(|line| {
            let mut fields = line.split(',');
            let pts: f64 = fields.next()?.trim().parse().ok()?;
            let dur: f64 = fields
                .next()
                .and_then(|d| d.trim().parse().ok())
                .unwrap_or(0.0);
            Some(pts + dur)
        })
        .fold(None, |max: Option<f64>, end| {
            Some(max.map_or(end, |m| m.max(end)))
        })
        .filter(|end| *end > 0.0)
}

/// Tier 4 bitrate fallback: sum all video packet sizes and divide by duration.
/// This is the only case that requires a second ffprobe invocation - it's
/// needed for files where neither stream headers, MKV tags, nor format
/// metadata contain a usable bitrate (e.g. some older AVI files).
///
/// Uses two lightweight ffprobe calls with CSV output to avoid building a
/// multi-hundred-MB JSON DOM for large files.
async fn packet_count_bitrate(file_path: &str, sink: &dyn EventSink) -> f64 {
    sink.log(&format!(
        "[probe] Scanning packets for bitrate (this may take a moment)... {}",
        file_path
    ));

    // Sum packet sizes using CSV output (one size per line).
    let raw = match run_ffprobe(&[
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "packet=size",
        "-of",
        "csv=p=0",
        file_path,
    ])
    .await
    {
        Ok(r) => r,
        Err(_) => return 0.0,
    };

    let total_bytes: f64 = raw
        .lines()
        .filter_map(|line| line.trim().parse::<f64>().ok())
        .sum();

    if total_bytes <= 0.0 {
        return 0.0;
    }

    // Fetch duration separately (tiny response, no DOM needed).
    let dur_raw = match run_ffprobe(&[
        "-v",
        "error",
        "-select_streams",
        "v:0",
        "-show_entries",
        "stream=duration",
        "-show_entries",
        "format=duration",
        "-of",
        "default=noprint_wrappers=1:nokey=1",
        file_path,
    ])
    .await
    {
        Ok(r) => r,
        Err(_) => return 0.0,
    };

    // The output contains one or two lines (stream duration, format duration).
    // Take the first valid numeric value.
    let duration = dur_raw
        .lines()
        .filter_map(|line| parse_numeric(line.trim()))
        .find(|&v| v > 0.0)
        .unwrap_or(0.0);

    if duration > 0.0 {
        (total_bytes * 8.0) / duration
    } else {
        0.0
    }
}

/// Whether a layout ffprobe names has a bass channel. An unnamed one is taken
/// as ffmpeg's default for its count, which has one from six channels up.
pub(crate) fn has_lfe(layout: &str, channels: u64) -> bool {
    match layout {
        "" | "unknown" => channels >= 6,
        _ => layout.contains(".1") || layout.contains("LFE") || layout == "22.2",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compact_fields_read_the_value_before_a_glued_side_data_section() {
        // ffprobe 4.4.2 on a transport stream.
        let line = "frame|stream_index=1|channels=6side_data|";
        assert_eq!(
            compact_fields(line).collect::<Vec<_>>(),
            [("stream_index", "1"), ("channels", "6")]
        );
    }

    #[test]
    fn packet_span_end_apng_ten_frames() {
        // ffprobe output for a 10 fps, 1 s APNG (time base 1/100000): no
        // format or stream duration exists, only per-packet times.
        let csv: String = (0..10)
            .map(|i| format!("{:.6},0.100000\n", i as f64 * 0.1))
            .collect();
        let end = packet_span_end(&csv).unwrap();
        assert!((end - 1.0).abs() < 1e-9, "got {end}");
    }

    #[test]
    fn packet_span_end_uses_largest_end_not_last_line() {
        let end = packet_span_end("0.0,0.5\n0.5,0.1\n0.2,0.1\n").unwrap();
        assert!((end - 0.6).abs() < 1e-9, "got {end}");
    }

    #[test]
    fn packet_span_end_missing_duration_falls_back_to_pts() {
        let end = packet_span_end("0.000000,\n1.500000,N/A\n2.000000\n").unwrap();
        assert!((end - 2.0).abs() < 1e-9, "got {end}");
    }

    #[test]
    fn packet_span_end_rejects_empty_and_zero() {
        assert_eq!(packet_span_end(""), None);
        assert_eq!(packet_span_end("0.000000,0.000000\n"), None);
        assert_eq!(packet_span_end("N/A,N/A\n"), None);
    }

    #[test]
    fn rotation_from_display_matrix() {
        let s: serde_json::Value = serde_json::from_str(
            r#"{"width":640,"height":360,"side_data_list":[{"side_data_type":"DisplayMatrix","rotation":90}]}"#,
        )
        .unwrap();
        assert_eq!(stream_rotation(&s), 90);
        let old: serde_json::Value = serde_json::from_str(
            r#"{"side_data_list":[{"side_data_type":"Display Matrix","rotation":-90}]}"#,
        )
        .unwrap();
        assert_eq!(stream_rotation(&old), -90);
        assert_eq!(stream_rotation(&serde_json::json!({"width": 1})), 0);
        assert_eq!(displayed_size(640, 360, 90), (360, 640));
        assert_eq!(displayed_size(640, 360, -90), (360, 640));
        assert_eq!(displayed_size(640, 360, 270), (360, 640));
        assert_eq!(displayed_size(640, 360, 180), (640, 360));
        assert_eq!(displayed_size(640, 360, 0), (640, 360));
    }

    #[test]
    fn frames_json_detects_hdr10plus_profile() {
        let frame = |sd: &str| {
            format!(
                r#"{{"frames":[{{"side_data_list":[{{"side_data_type":"Mastering display metadata"}},{sd}]}}]}}"#
            )
        };
        let t = r#""side_data_type":"HDR Dynamic Metadata SMPTE2094-40 (HDR10+)""#;
        // The supplied sample: a target luminance but no tone mapping.
        let na = frame(&format!(
            r#"{{{t},"targeted_system_display_maximum_luminance":"400/1"}}"#
        ));
        assert_eq!(frames_json_hdr10plus_profile(&na), Some("N/A"));
        let b = frame(&format!(
            r#"{{{t},"targeted_system_display_maximum_luminance":"400/1","knee_point_x":"10/4095","num_bezier_curve_anchors":9}}"#
        ));
        assert_eq!(frames_json_hdr10plus_profile(&b), Some("B"));
        let a = frame(&format!(
            r#"{{{t},"targeted_system_display_maximum_luminance":"0/1"}}"#
        ));
        assert_eq!(frames_json_hdr10plus_profile(&a), Some("A"));
        let none =
            r#"{"frames":[{"side_data_list":[{"side_data_type":"Mastering display metadata"}]}]}"#;
        assert_eq!(frames_json_hdr10plus_profile(none), None);
        assert_eq!(frames_json_hdr10plus_profile(r#"{"frames":[{}]}"#), None);
        assert_eq!(frames_json_hdr10plus_profile(""), None);
    }

    // ── parse_duration_tag ────────────────────────────────────────

    #[test]
    fn test_parse_duration_standard_format() {
        // 1 hour 30 minutes 45.5 seconds = 5445.5
        let result = parse_duration_tag("01:30:45.500").unwrap();
        assert!((result - 5445.5).abs() < 0.001);
    }

    #[test]
    fn test_parse_duration_zero() {
        let result = parse_duration_tag("00:00:00.000").unwrap();
        assert!((result - 0.0).abs() < 0.001);
    }

    #[test]
    fn test_parse_duration_whole_seconds() {
        // No fractional component: "01:00:30" = 3630.0
        let result = parse_duration_tag("01:00:30").unwrap();
        assert!((result - 3630.0).abs() < 0.001);
    }

    #[test]
    fn test_parse_duration_nanosecond_precision() {
        // MKV tags often use "00:42:17.123456789"
        let result = parse_duration_tag("00:42:17.123456789").unwrap();
        let expected = 42.0 * 60.0 + 17.123456789;
        assert!((result - expected).abs() < 1e-6);
    }

    #[test]
    fn test_parse_duration_no_colons() {
        // Just a plain number with no colons should return None.
        assert!(parse_duration_tag("12345").is_none());
    }

    #[test]
    fn test_parse_duration_only_two_parts() {
        // "MM:SS" format — fewer than three colon-separated parts.
        assert!(parse_duration_tag("30:45").is_none());
    }

    #[test]
    fn test_parse_duration_non_numeric() {
        assert!(parse_duration_tag("ab:cd:ef").is_none());
    }

    #[test]
    fn test_parse_duration_empty_string() {
        assert!(parse_duration_tag("").is_none());
    }

    #[test]
    fn test_parse_duration_extra_parts_ignored() {
        // Four colon-separated parts — only the first three are used.
        // "01:02:03:04" → h=1, m=2, s=3 → 3723.0 (the ":04" is ignored)
        let result = parse_duration_tag("01:02:03:04").unwrap();
        assert!((result - 3723.0).abs() < 0.001);
    }

    // ── parse_numeric ─────────────────────────────────────────────

    #[test]
    fn test_parse_numeric_valid() {
        assert_eq!(parse_numeric("12345.67"), Some(12345.67));
    }

    #[test]
    fn test_parse_numeric_whitespace() {
        assert_eq!(parse_numeric("  100  "), Some(100.0));
    }

    #[test]
    fn test_parse_numeric_empty() {
        assert!(parse_numeric("").is_none());
    }

    #[test]
    fn test_parse_numeric_na() {
        assert!(parse_numeric("N/A").is_none());
    }

    #[test]
    fn test_parse_numeric_zero() {
        // Zero is filtered out (must be > 0.0).
        assert!(parse_numeric("0").is_none());
    }

    #[test]
    fn test_parse_numeric_negative() {
        // Negative values are filtered out (must be > 0.0).
        assert!(parse_numeric("-5.0").is_none());
    }

    #[test]
    fn test_parse_numeric_non_numeric() {
        assert!(parse_numeric("abc").is_none());
    }

    #[test]
    fn test_parse_duration_mkv_90_seconds() {
        let result = parse_duration_tag("00:01:30.000000000").unwrap();
        assert!((result - 90.0).abs() < 0.001);
    }

    #[test]
    fn test_parse_duration_large_hours() {
        let result = parse_duration_tag("100:00:00.000").unwrap();
        assert!((result - 360000.0).abs() < 0.001);
    }

    #[test]
    fn test_parse_duration_fractional_only() {
        let result = parse_duration_tag("0:0:0.5").unwrap();
        assert!((result - 0.5).abs() < 0.001);
    }

    #[test]
    fn test_parse_numeric_large_value() {
        assert_eq!(parse_numeric("1000000000"), Some(1000000000.0));
    }

    #[test]
    fn test_parse_numeric_decimal() {
        assert_eq!(parse_numeric("2.71"), Some(2.71));
    }

    #[test]
    fn test_parse_numeric_negative_returns_none() {
        assert!(parse_numeric("-100").is_none());
    }

    // ── scan_for_hdr10plus ────────────────────────────────────────

    async fn scan(bytes: &[u8], limit: Option<u64>) -> Option<bool> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.bin");
        std::fs::write(&path, bytes).unwrap();
        scan_for_hdr10plus(&path, limit, || false).await.unwrap()
    }

    #[tokio::test]
    async fn scan_finds_hdr10plus_anywhere_in_the_file() {
        // Across the 4 MiB read boundary, and at the very end.
        for at in [0, 4 * 1024 * 1024 - 3, 4 * 1024 * 1024 + 2, 9_000_000] {
            let mut bytes = vec![0xB5u8; at];
            bytes.extend(HDR10PLUS_T35);
            assert_eq!(scan(&bytes, None).await, Some(true), "at {at}");
        }
    }

    #[tokio::test]
    async fn scan_reports_none_and_stops_at_the_limit() {
        let mut bytes = vec![0u8; 100];
        // Every byte but the application identifier.
        bytes.extend([0xB5, 0x00, 0x3C, 0x00, 0x01, 0x05]);
        assert_eq!(scan(&bytes, None).await, Some(false));
        bytes.extend(HDR10PLUS_T35);
        assert_eq!(scan(&bytes, Some(111)).await, Some(false));
        assert_eq!(scan(&bytes, Some(112)).await, Some(true));
    }

    #[tokio::test]
    async fn scan_errors_and_stops_are_not_a_no() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("missing");
        assert!(scan_for_hdr10plus(&missing, None, || false).await.is_err());
        assert!(scan_for_hdr10plus(dir.path(), None, || false)
            .await
            .is_err());
        let file = dir.path().join("a.bin");
        std::fs::write(&file, b"x").unwrap();
        assert_eq!(
            scan_for_hdr10plus(&file, None, || true).await.unwrap(),
            None
        );
    }

    /// ffprobe 4.4 to 8 print the display matrix this way.
    #[test]
    fn orientation_is_read_from_the_display_matrix() {
        let stream = |dump: &str| {
            Orientation::from_stream(&serde_json::json!({
                "side_data_list": [{ "displaymatrix": dump }]
            }))
        };
        let quarter = "\n00000000:            0      -65536           0\n\
                       00000001:        65536           0           0\n\
                       00000002:            0    70778880  1073741824\n";
        assert_eq!(stream(quarter), Orientation([0, -1, 1, 0]));
        assert!(!stream(quarter).is_mirrored());
        let mirrored = "\n00000000:       -65536           0           0\n\
                        00000001:            0       65536           0\n";
        assert_eq!(stream(mirrored), Orientation([-1, 0, 0, 1]));
        assert!(stream(mirrored).is_mirrored());
        assert!(Orientation::from_stream(&serde_json::json!({})).is_upright());
    }
}

#[cfg(test)]
mod compat_tests {
    use super::shows_compat_video;

    #[test]
    fn compatible_video_however_ffprobe_lists_it() {
        for shown in [
            "h264,yuv420p\n",
            "h264,yuv420p,\n",
            "h264,yuvj420p\n\nh264,yuvj420p\n",
        ] {
            assert!(shows_compat_video(shown), "{shown:?}");
        }
        for shown in ["", "hevc,yuv420p\n", "h264,yuv420p10le,\n"] {
            assert!(!shows_compat_video(shown), "{shown:?}");
        }
    }

    /// Every format this machine's ffmpeg knows, against its own component
    /// depths. Anything of 8 bits or fewer counts as 8.
    #[test]
    fn bit_depth_is_read_from_the_pixel_format() {
        use super::bit_depth;
        let out = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_pixel_formats", "-of", "compact"])
            .output()
            .expect("ffprobe");
        let listed = String::from_utf8_lossy(&out.stdout).into_owned();
        let mut wrong = Vec::new();
        let mut checked = 0;
        for format in listed.split("pixel_format|").skip(1) {
            // A hardware surface has no components of its own, and ffmpeg
            // describes 16-bit Bayer as 8-bit.
            if format.contains("flags:hwaccel=1") || format.starts_with("name=bayer_") {
                continue;
            }
            let name = format
                .split('|')
                .find_map(|f| f.strip_prefix("name="))
                .expect("name");
            let depth = format
                .split(['|', '\n'])
                .filter_map(|f| f.trim().strip_prefix("bit_depth="))
                .map(|d| d.parse::<u8>().expect("depth"))
                .max()
                .expect("component");
            checked += 1;
            if bit_depth(name) != depth.max(8) {
                wrong.push(format!("{name}: {} for {depth}", bit_depth(name)));
            }
        }
        assert!(checked > 100, "{checked} formats listed");
        assert!(wrong.is_empty(), "{wrong:#?}");
    }

    #[test]
    fn bit_depth_of_formats_newer_than_the_local_ffmpeg() {
        use super::bit_depth;
        for (name, depth) in [
            ("yuv444p10msble", 10),
            ("v30xle", 10),
            ("y216le", 16),
            ("p412be", 12),
            ("rgb96le", 32),
            ("rgba128be", 32),
            ("yaf16le", 16),
            ("", 8),
        ] {
            assert_eq!(bit_depth(name), depth, "{name}");
        }
    }
}
