//! Stream copies that are known beforehand to come out wrong, and what the
//! user chose to do about them.

use std::path::Path;

use crate::encoder::BatchSettings;
use crate::probe::ProbeResult;

/// Sound an MP4 may hide before it counts as trimmed. Encoders hide their own
/// start-up delay: 5 to 23 ms measured for AAC, AC-3, MP3 and Opus. Published
/// figures are 48 ms for Apple's AAC and about 115 ms for HE-AAC.
pub const SOUND_DELAY_SECS: f64 = 0.15;

/// Sound hidden beyond this is encoded again when the file is transcoded.
const SOUND_REENCODE_SECS: f64 = 0.03;

#[derive(Debug, Clone, PartialEq)]
pub enum CopyFault {
    /// H.264 or packed B-frames, from AVI or a program stream into MP4.
    OutOfOrder,
    /// An edit list hides the start, and a copy into Matroska shows it.
    HiddenFootage {
        secs: f64,
        /// The sound tracks that hide some, by their number among them.
        sound: Vec<u32>,
    },
    /// The file could not be looked at.
    Unread(String),
}

impl std::fmt::Display for CopyFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::OutOfOrder => write!(f, "Frames play out of order"),
            Self::HiddenFootage { secs, .. } => {
                let places = if *secs < 0.995 { 2 } else { 1 };
                write!(f, "{secs:.places$} s of trimmed footage returns")
            }
            Self::Unread(why) => write!(f, "Could not be checked: {why}"),
        }
    }
}

/// What to do with a file that does not copy cleanly.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub enum CopyChoice {
    /// Nobody was asked and none was given: the settings are carried out.
    #[default]
    Unasked,
    Keep,
    Copy,
    Transcode,
}

impl CopyChoice {
    /// A saved, sent or typed value. `None` for "ask" and anything unknown.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "keep" => Some(Self::Keep),
            "copy" => Some(Self::Copy),
            "transcode" => Some(Self::Transcode),
            _ => None,
        }
    }
}

impl std::fmt::Display for CopyChoice {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unasked => "copy and remove the original (no choice given)",
            Self::Keep => "keep the original",
            Self::Copy => "copy and remove the original",
            Self::Transcode => "fix by transcoding",
        })
    }
}

/// The fault of a copy of `path` into `ext`.
pub async fn of(path: &Path, ext: &str) -> Result<Option<CopyFault>, String> {
    let how = [
        "-show_entries",
        "format=format_name:stream=index,codec_type,codec_name,has_b_frames\
         :stream_disposition=attached_pic",
    ];
    let found = probe(path, &how).await?;
    let format = found["format"]["format_name"].as_str().unwrap_or_default();
    let streams = found["streams"].as_array().cloned().unwrap_or_default();
    let is = |s: &serde_json::Value, kind: &str| {
        s["codec_type"] == kind && s["disposition"]["attached_pic"] != 1
    };
    let Some(picture) = streams.iter().find(|s| is(s, "video")) else {
        return Ok(None);
    };
    if ext == "mp4" && matches!(format, "avi" | "mpeg") {
        let disordered = match picture["codec_name"].as_str() {
            Some("h264") => {
                picture["has_b_frames"].as_u64().unwrap_or(0) > 0 || has_b_pictures(path).await?
            }
            Some("mpeg4") => format == "avi" && crate::encoder::marked_packed(path),
            _ => false,
        };
        return Ok(disordered.then_some(CopyFault::OutOfOrder));
    }
    if ext != "mkv" || !format.contains("mov") {
        return Ok(None);
    }
    // Read only now: most files cannot have either fault.
    let how = [
        "-show_entries",
        "packet=stream_index,pts_time,flags",
        // As far as the first shown picture of a long hidden start.
        "-read_intervals",
        "%+#4000",
    ];
    let packets = probe(path, &how).await?;
    let packets = packets["packets"].as_array().cloned().unwrap_or_default();
    let mut longest: f64 = 0.0;
    let mut sound = Vec::new();
    let mut sounds = 0;
    for stream in &streams {
        let audio = is(stream, "audio");
        let number = sounds;
        sounds += u32::from(audio);
        if !(audio || is(stream, "video")) {
            continue;
        }
        let secs = hidden_at_start(
            packets
                .iter()
                .filter(|p| p["stream_index"] == stream["index"]),
        );
        let Some(secs) = secs else { continue };
        if audio && secs > SOUND_REENCODE_SECS {
            sound.push(number);
        }
        // Any hidden picture counts: no encoder hides one of its own.
        if !audio || secs > SOUND_DELAY_SECS {
            longest = longest.max(secs);
        }
    }
    Ok((longest > 0.0).then_some(CopyFault::HiddenFootage {
        secs: longest,
        sound,
    }))
}

/// How long the packets of one stream marked not to be shown run before its
/// first shown one.
fn hidden_at_start<'a>(packets: impl Iterator<Item = &'a serde_json::Value>) -> Option<f64> {
    let (hidden, shown): (Vec<_>, Vec<_>) = packets
        .filter_map(|p| {
            let at: f64 = p["pts_time"].as_str()?.parse().ok()?;
            Some((at, p["flags"].as_str()?.contains('D')))
        })
        .partition(|p| p.1);
    let first = hidden.iter().map(|p| p.0).reduce(f64::min)?;
    // With none shown among those read, at least as far as they reach.
    let until = shown.iter().map(|p| p.0).reduce(f64::min);
    let until = until.or_else(|| hidden.iter().map(|p| p.0).reduce(f64::max))?;
    (until > first).then_some(until - first)
}

/// For H.264 whose header does not say that pictures are reordered.
async fn has_b_pictures(path: &Path) -> Result<bool, String> {
    let how = [
        "-select_streams",
        "V:0",
        "-show_entries",
        "frame=pict_type",
        "-read_intervals",
        "%+#300",
    ];
    let found = probe(path, &how).await?;
    let frames = found["frames"].as_array();
    Ok(frames.is_some_and(|f| f.iter().any(|f| f["pict_type"] == "B")))
}

pub(crate) async fn probe(path: &Path, how: &[&str]) -> Result<serde_json::Value, String> {
    let unread = |e: String| format!("ffprobe could not read it ({e})");
    let mut probe = crate::ffmpeg::ffprobe_command();
    probe
        .args(["-v", "error", "-of", "json"])
        .args(how)
        .args(crate::late_tracks::input_args(path))
        .arg(path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let out = crate::suspend::helper_output(&mut probe)
        .await
        .map_err(|e| unread(e.to_string()))?;
    if !out.status.success() {
        return Err(unread(out.status.to_string()));
    }
    serde_json::from_slice(&out.stdout).map_err(|e| unread(e.to_string()))
}

/// The fault a file would have, when the settings copy it and then remove it.
pub async fn planned(
    path: &str,
    probe: &ProbeResult,
    settings: &BatchSettings,
) -> Option<CopyFault> {
    if !settings.removes_originals() {
        return None;
    }
    let ext = crate::encoder::planned_copy(path, probe, settings)?;
    of(Path::new(path), ext)
        .await
        .unwrap_or_else(|why| Some(CopyFault::Unread(why)))
}
