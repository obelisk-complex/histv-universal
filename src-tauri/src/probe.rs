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

    /// The picture is shown with its width and height exchanged.
    pub fn swaps_axes(self) -> bool {
        let [a, _, _, d] = self.0;
        a == 0 && d == 0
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

/// What a file says its colours are: what its first frame states, each value
/// the frame leaves out taken from the header.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Label {
    pub primaries: Option<String>,
    pub transfer: Option<String>,
    pub matrix: Option<String>,
    /// Whether the header supplied any of them.
    pub from_header: bool,
    /// The transfer the header states.
    pub header_transfer: Option<String>,
    /// The label could not be read when the file was added.
    pub unread: bool,
    /// The size of RGB pictures; `None` for any other.
    pub rgb: Option<(u32, u32)>,
    /// Pictures that are not RGB are labelled as if they were.
    pub false_rgb: bool,
}

/// The matrix HISTV converts RGB pictures of `size` to YUV with: BT.2020 for
/// those primaries, else what players assume for the size.
pub(crate) fn rgb_matrix((width, height): (u32, u32), primaries: Option<&str>) -> &'static str {
    if primaries == Some("bt2020") {
        "bt2020nc"
    } else if width >= 1280 || height > 576 {
        "bt709"
    } else {
        "smpte170m"
    }
}

impl Label {
    /// The matrix an encode of these pictures converts them with, for RGB ones.
    pub(crate) fn yuv_matrix(&self) -> Option<&'static str> {
        Some(rgb_matrix(self.rgb?, self.primaries.as_deref()))
    }

    fn stated(&self) -> impl Iterator<Item = (&'static str, &'static str, &str)> {
        [
            ("-color_primaries", "color_primaries", &self.primaries),
            ("-color_trc", "color_trc", &self.transfer),
            ("-colorspace", "colorspace", &self.matrix),
        ]
        .into_iter()
        .filter_map(|(option, key, value)| Some((option, key, value.as_deref()?)))
    }

    /// The filter that puts the label on decoded pictures, for the encoder and
    /// the tonemap to read.
    pub fn filter(&self) -> Option<String> {
        let mut values: Vec<String> = self.stated().map(|(_, k, v)| format!("{k}={v}")).collect();
        if self.false_rgb && self.matrix.is_none() {
            values.push("colorspace=unknown".into());
        }
        (!values.is_empty()).then(|| format!("setparams={}", values.join(":")))
    }

    /// The output options that write the label. A copy takes them into its
    /// header.
    pub fn options(&self) -> Vec<String> {
        // ffmpeg's options spell some of ffprobe's names otherwise. ffmpeg 6.1
        // refuses ffprobe's names for the two gamma curves.
        let spelt = |option: &str, value: &str| {
            match (option, value) {
                ("-colorspace", "gbr") => "rgb",
                ("-color_trc", "bt470bg") => "gamma28",
                ("-color_trc", "bt470m") => "gamma22",
                _ => value,
            }
            .to_string()
        };
        let values = self.stated().map(|(o, _, v)| [o.to_string(), spelt(o, v)]);
        let mut options: Vec<String> = values.flatten().collect();
        // ffmpeg 8.1 would copy `gbr` into the new header.
        if self.false_rgb && self.matrix.is_none() {
            options.extend(["-colorspace".into(), "unknown".into()]);
        }
        options
    }
}

/// ffprobe's names for transport, program and raw streams, whose headers hold
/// no colour label. ffprobe 6.1 and 8.1 cannot open VC-1 in one without
/// decoding it, so their headers are not read.
const NO_HEADER_LABEL: [&str; 17] = [
    "mpegts",
    "mpeg",
    "mpegvideo",
    "h264",
    "hevc",
    "vc1",
    "m4v",
    "av1",
    "obu",
    "vvc",
    "evc",
    "cavsvideo",
    "avs2",
    "avs3",
    "dirac",
    "h261",
    "h263",
];

/// One ffprobe run over the first picture track of `path`, as JSON.
pub(crate) async fn picture_json(
    path: &std::path::Path,
    how: &[&str],
) -> Result<serde_json::Value, String> {
    let mut cmd = ffmpeg::ffprobe_command();
    cmd.args(["-v", "error", "-select_streams", "V:0", "-of", "json"])
        .args(how)
        .args(crate::late_tracks::input_args(path))
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let out = crate::encoder::output_with_timeout(cmd, std::time::Duration::from_secs(60))
        .await
        .ok_or("ffprobe did not finish")?;
    if !out.status.success() {
        return Err(format!("ffprobe failed ({})", out.status));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| format!("ffprobe's answer was not read: {e}"))
}

/// The label of `path`, and ffprobe's JSON for the frames it was read from.
async fn read_label(path: &std::path::Path) -> Result<(Label, serde_json::Value), String> {
    // A cut file's first packets can be hidden, and a recording can start
    // between keyframes: neither gives a picture at once. Decoding keyframes
    // alone finds a late one in one quick pass; the last read is for a stream
    // that marks none.
    let mut frames = serde_json::Value::Null;
    for how in [
        &["-read_intervals", "%+#1"][..],
        &["-read_intervals", "%+#1500", "-skip_frame", "nokey"],
        &["-read_intervals", "%+#1500"],
    ] {
        let how = [how, &["-show_frames", "-show_format"]].concat();
        frames = picture_json(path, &how).await?;
        if frames["frames"].get(0).is_some() {
            break;
        }
    }
    let frame = frames["frames"]
        .get(0)
        .ok_or("no picture could be decoded")?;
    // ffmpeg 4.4 to 8.1: this leaves the header's values as they are. A file
    // whose header lists no track states none.
    let format = frames["format"]["format_name"].as_str().unwrap_or_default();
    let header = if NO_HEADER_LABEL.contains(&format) {
        serde_json::Value::Null
    } else {
        picture_json(path, &["-nofind_stream_info", "-show_streams"]).await?
    };
    let header = &header["streams"][0];
    let rgb = frame["pix_fmt"]
        .as_str()
        .is_some_and(crate::fidelity::is_rgb);
    // `gbr` says the pictures are RGB. ffprobe also gives it for ProRes colour
    // code 0 over YUV, which ffmpeg's prores_metadata filter calls unknown.
    let mut false_rgb = false;
    let mut value = |entry: &serde_json::Value, key: &str| {
        let value = entry[key].as_str()?;
        if value == "gbr" && !rgb {
            false_rgb = true;
            return None;
        }
        (!matches!(value, "" | "unknown" | "reserved")).then(|| value.to_string())
    };
    let mut from_header = false;
    let mut merged = |key: &str| {
        value(frame, key).or_else(|| {
            let held = value(header, key);
            from_header |= held.is_some();
            held
        })
    };
    let label = Label {
        primaries: merged("color_primaries"),
        transfer: merged("color_transfer"),
        matrix: merged("color_space"),
        header_transfer: value(header, "color_transfer"),
        from_header,
        unread: false,
        rgb: size_of(frame).filter(|_| rgb),
        false_rgb: false,
    };
    // Both closures have finished with it.
    let label = Label { false_rgb, ..label };
    Ok((label, frames))
}

/// The colour label of `path`.
pub(crate) async fn label(path: &std::path::Path) -> Result<Label, String> {
    read_label(path).await.map(|(label, _)| label)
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

/// The `key=value` fields of a line of ffprobe's `-of compact`. ffprobe 4.4
/// runs a side data section into the line with no separator
/// (`channels=6side_data|`), so that word is cut from the end of a value.
pub(crate) fn compact_fields(line: &str) -> impl Iterator<Item = (&str, &str)> {
    line.split('|')
        .filter_map(|f| f.split_once('='))
        .map(|(key, value)| (key, value.strip_suffix("side_data").unwrap_or(value)))
}

/// Bits per sample of ffmpeg's pixel format `pix_fmt`, counting 8 for
/// anything shallower or unknown.
pub fn bit_depth(pix_fmt: &str) -> u32 {
    let name = pix_fmt.trim_end_matches("le").trim_end_matches("be");
    let name = name.trim_end_matches("msb");
    // Names that do not end in their depth.
    match name {
        "nv20" | "x2rgb10" | "x2bgr10" | "xv30" | "v30x" => return 10,
        "xyz12" | "xv36" => return 12,
        "xv48" | "ya16" | "ayuv64" | "rgb48" | "bgr48" | "rgba64" | "bgra64" => return 16,
        "rgb96" | "rgba128" => return 32,
        _ => {}
    }
    // Semi-planar p010, p216 and packed y210: the last two digits.
    let packed = ["p0", "p2", "p4", "y2"]
        .iter()
        .any(|start| name.len() == 4 && name.starts_with(start));
    if packed {
        return name[2..].parse().unwrap_or(8);
    }
    // Planar, grey and float formats: yuv420p10, gray12, gbrpf32, rgbaf16.
    let planar = ["p9", "p10", "p12", "p14", "p16", "p32"];
    let other = [
        "gray", "ya", "grayf", "yaf", "rgbf", "rgbaf", "gbrpf", "gbrapf",
    ];
    let digits = name.len() - name.trim_end_matches(|c: char| c.is_ascii_digit()).len();
    let (stem, depth) = name.split_at(name.len() - digits);
    let depth = depth.parse().unwrap_or(8);
    if planar.iter().any(|end| name.ends_with(end)) || other.contains(&stem) {
        depth.max(8)
    } else {
        8
    }
}

/// Whether ffmpeg's pixel format `pix_fmt` holds more than 8 bits per sample.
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

/// The size of `path`'s first decoded picture, which can differ from the size
/// its header declares.
pub async fn decoded_size(path: &std::path::Path) -> Option<(u32, u32)> {
    let args = ["-read_intervals", "%+#1", "-show_frames"];
    size_of(&first_video_entry(path, &args, "frames").await?)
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
    #[serde(skip)]
    pub label: Label,
    pub audio_streams: Vec<AudioStreamInfo>,
    pub duration_secs: f64,
    pub dovi_profile: Option<u8>,
    pub dovi_bl_compat_id: Option<u8>,
    pub has_hdr10plus: bool,
    pub video_fps: f64,
    pub subtitle_stream_count: u32,
    #[serde(default)]
    pub orientation: Orientation,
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
                label: Label::default(),
                audio_streams: Vec::new(),
                duration_secs: duration,
                dovi_profile: None,
                dovi_bl_compat_id: None,
                has_hdr10plus: false,
                video_fps: if duration > 0.0 {
                    info.frame_count as f64 / duration
                } else {
                    30.0
                },
                subtitle_stream_count: 0,
                orientation: Orientation::default(),
            });
        }
        // Fall through to normal probe if RIFF parse fails
        // (might be a static WebP, which ffprobe can handle)
    }

    // ── Single-pass probe: all streams + format in one call ──
    let window = crate::late_tracks::input_args(std::path::Path::new(file_path));
    let mut args = vec![
        "-v",
        "error",
        "-show_streams",
        "-show_format",
        "-of",
        "json",
    ];
    args.extend(window.iter().map(String::as_str));
    args.push(file_path);
    let json_raw = run_ffprobe(&args).await.unwrap_or_default();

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
    let mut tag_bytes: Option<f64> = None;
    let mut tag_duration: Option<f64> = None;
    let mut audio_streams: Vec<AudioStreamInfo> = Vec::new();
    let mut audio_index: u32 = 0;
    let mut dovi_profile: Option<u8> = None;
    let mut dovi_bl_compat_id: Option<u8> = None;
    let mut has_hdr10plus = false;
    let mut video_fps: f64 = 0.0;
    let mut subtitle_stream_count: u32 = 0;
    let mut orientation = Orientation::default();

    if let Some(streams_arr) = streams {
        for s in streams_arr {
            let codec_type = s["codec_type"].as_str().unwrap_or("");
            if codec_type == "subtitle" {
                subtitle_stream_count += 1;
            }

            if codec_type == "video" && video_codec.is_empty() {
                // First video stream

                // ── Dolby Vision / HDR10+ side data detection ──
                if let Some(side_data_list) = s["side_data_list"].as_array() {
                    (dovi_profile, dovi_bl_compat_id) = dovi_record(s);
                    for sd in side_data_list {
                        let sd_type = sd["side_data_type"].as_str().unwrap_or("");
                        if sd_type.contains("HDR10+")
                            || sd_type.contains("SMPTE2094-40")
                            || sd_type.contains("HDR Dynamic Metadata")
                        {
                            has_hdr10plus = true;
                        }
                    }
                }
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
                let mut codec = s["codec_name"].as_str().unwrap_or("unknown").to_string();
                // A track these announce and never fill: nothing to convert,
                // and ffmpeg fails on it.
                let announced = matches!(
                    format["format_name"].as_str(),
                    Some("mpegts" | "mpeg" | "flv")
                );
                if announced && is_silent_announcement(s) {
                    codec = "unknown".into();
                }
                let br_kbps: u32 = s["bit_rate"]
                    .as_str()
                    .and_then(|v| v.parse::<u64>().ok())
                    .and_then(|v| u32::try_from(v / 1000).ok())
                    .unwrap_or(0);

                let channels = s["channels"].as_u64().unwrap_or(0);
                let layout = s["channel_layout"].as_str().unwrap_or("");
                let wide_lfe = channels > 6 && has_lfe(layout, channels);

                audio_streams.push(AudioStreamInfo {
                    index: audio_index,
                    codec,
                    bitrate_kbps: br_kbps,
                    wide_lfe,
                    resample_to: None,
                    trimmed: false,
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

    let (label, first_frames) = read_label(std::path::Path::new(file_path))
        .await
        .unwrap_or_else(|e| {
            sink.log(&format!(
                "  WARNING: {file_path}: the colour label could not be read ({e}), so it \
                 is converted as unlabelled and the original is kept"
            ));
            let label = Label {
                unread: true,
                ..Label::default()
            };
            (label, serde_json::Value::Null)
        });
    let hdr = label.transfer.as_deref();
    let hdr = hdr.filter(|t| crate::completeness::is_hdr_transfer(t));
    let is_hdr = hdr.is_some();
    let color_transfer = hdr.unwrap_or_default().to_string();

    // HDR10+ is per-frame side data, which -show_streams never reports.
    if !has_hdr10plus && video_codec == "hevc" && color_transfer == "smpte2084" {
        has_hdr10plus = frames_json_has_hdr10plus(&first_frames.to_string());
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

    // ffprobe 4.4 sees no Dolby Vision record in Matroska, and a file taken
    // for plain HDR would be copied or encoded without it.
    if dovi_profile.is_none() && matches!(video_codec.as_str(), "hevc" | "av1") {
        (dovi_profile, dovi_bl_compat_id) = matroska_dovi_record(std::path::Path::new(file_path));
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
        label,
        audio_streams,
        duration_secs,
        dovi_profile,
        dovi_bl_compat_id,
        has_hdr10plus,
        video_fps,
        subtitle_stream_count,
        orientation,
    })
}

/// Whether ffprobe's JSON for a sound track gives neither channels nor a
/// sample rate.
fn is_silent_announcement(stream: &serde_json::Value) -> bool {
    let rate = stream["sample_rate"].as_str().unwrap_or("0");
    stream["channels"].as_u64().unwrap_or(0) == 0 && rate == "0"
}

/// Whether any frame in ffprobe `-show_frames -of json`
/// output carries HDR10+ (SMPTE ST 2094-40) side data.
fn frames_json_has_hdr10plus(json: &str) -> bool {
    let v: serde_json::Value = serde_json::from_str(json).unwrap_or(serde_json::Value::Null);
    v["frames"].as_array().into_iter().flatten().any(|f| {
        f["side_data_list"]
            .as_array()
            .into_iter()
            .flatten()
            .any(|sd| {
                sd["side_data_type"]
                    .as_str()
                    .is_some_and(|t| t.contains("SMPTE2094-40") || t.contains("HDR10+"))
            })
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
    }
    dur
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
        assert!(stream(quarter).swaps_axes());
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

    #[test]
    fn bit_depth_is_read_from_the_pixel_format() {
        use super::bit_depth;
        for (name, depth) in [
            ("yuv420p", 8),
            ("yuvj420p", 8),
            ("yuv410p", 8),
            ("nv12", 8),
            ("rgb565le", 8),
            ("pal8", 8),
            ("", 8),
            ("yuv420p9le", 9),
            ("yuv422p10le", 10),
            ("p010le", 10),
            ("nv20le", 10),
            ("y210le", 10),
            ("x2rgb10le", 10),
            ("yuv444p12le", 12),
            ("p012le", 12),
            ("xyz12le", 12),
            ("gray14le", 14),
            ("ya16be", 16),
            ("ayuv64le", 16),
            ("p416le", 16),
            ("rgbaf16le", 16),
            ("grayf32le", 32),
            ("rgbf32be", 32),
        ] {
            assert_eq!(bit_depth(name), depth, "{name}");
        }
    }

    /// Every format the installed ffprobe knows, against its own description.
    #[test]
    fn bit_depth_agrees_with_ffprobe() {
        let Ok(out) = std::process::Command::new("ffprobe")
            .args(["-v", "error", "-show_pixel_formats", "-of", "json"])
            .output()
        else {
            return eprintln!("skipped: no ffprobe");
        };
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).expect("JSON");
        let formats = json["pixel_formats"].as_array().expect("pixel_formats");
        let wrong: Vec<String> = formats
            .iter()
            .filter(|f| f["flags"]["hwaccel"] != 1)
            .filter_map(|f| {
                let name = f["name"].as_str()?;
                let parts = f["components"].as_array()?;
                let real = parts.iter().filter_map(|c| c["bit_depth"].as_u64()).max()?;
                let real = real.max(8) as u32;
                let ours = super::bit_depth(name);
                (ours != real).then(|| format!("{name}: {ours}, not {real}"))
            })
            .collect();
        assert!(wrong.is_empty(), "{wrong:?}");
    }
}
