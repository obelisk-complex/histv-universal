//! Stream copies that are known beforehand to come out wrong, and what the
//! user chose to do about them.

use std::path::Path;

use crate::encoder::BatchSettings;
use crate::probe::ProbeResult;
use crate::queue::{QueueItem, QueueItemStatus};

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
    /// An edit list hides footage, and the copy shows it.
    HiddenFootage {
        secs: f64,
        /// Hidden pictures that would play at the time of others.
        overlapping: u32,
        /// The sound tracks that hide some, by their number among them.
        sound: Vec<u32>,
    },
    /// The file could not be looked at.
    Unread(String),
}

impl CopyFault {
    /// What is wrong, to follow a comma. `copy` is "a copy" or "the copy".
    pub fn phrase(&self, copy: &str) -> String {
        match self {
            Self::OutOfOrder => format!("frames play out of order in {copy}"),
            Self::HiddenFootage {
                secs, overlapping, ..
            } => {
                let places = if *secs < 0.995 { 2 } else { 1 };
                let hidden = format!("{secs:.places$} s of trimmed footage");
                match overlapping {
                    0 => format!("{hidden} plays in {copy}"),
                    1 => format!("{hidden} and 1 overlapping picture play in {copy}"),
                    n => format!("{hidden} and {n} overlapping pictures play in {copy}"),
                }
            }
            Self::Unread(why) => format!("copy faults not checked ({why})"),
        }
    }
}

/// The phrase about "a copy", to start a line.
impl std::fmt::Display for CopyFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let phrase = self.phrase("a copy");
        let mut rest = phrase.chars();
        let first = rest.next().into_iter().flat_map(char::to_uppercase);
        f.write_str(&first.chain(rest).collect::<String>())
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
    /// The window could have asked and did not: the original is kept.
    NoAnswer,
    /// The window could not look for faults to ask about: likewise.
    Unchecked,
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

    /// The button naming the choice in use. `None` when there is none.
    pub fn button(&self) -> Option<&'static str> {
        match self {
            Self::Unasked | Self::Copy => Some("Copy and remove originals"),
            Self::Keep => Some("Keep originals"),
            Self::Transcode => Some("Fix by transcoding"),
            Self::NoAnswer | Self::Unchecked => None,
        }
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
    if !matches!(ext, "mkv" | "mp4") || !format.contains("mov") {
        return Ok(None);
    }
    // An MP4 copy hides a trimmed start again, and nothing else.
    let start_returns = ext == "mkv";
    // Read only now: most files cannot have either fault.
    let past_start = edits_may_hide(path);
    let how = [
        "-show_entries",
        "packet=stream_index,pts_time,duration_time,flags",
        // As far as the first shown picture of a long hidden start.
        "-read_intervals",
        "%+#4000",
    ];
    if !past_start {
        if !start_returns {
            return Ok(None);
        }
        let opening = probe(path, &how).await?;
        if returning(&streams, &opening, start_returns).is_none() {
            return Ok(None);
        }
    }
    let all = probe(path, &how[..2]).await?;
    Ok(returning(&streams, &all, start_returns))
}

/// What a copy of the packets `found` lists would show of the hidden ones.
fn returning(
    streams: &[serde_json::Value],
    found: &serde_json::Value,
    start_returns: bool,
) -> Option<CopyFault> {
    let packets = found["packets"].as_array()?;
    let (mut longest, mut overlapping): (f64, u32) = (0.0, 0);
    let mut sound = Vec::new();
    let mut sounds = 0;
    for stream in streams {
        let audio = stream["codec_type"] == "audio";
        let picture = stream["codec_type"] == "video" && stream["disposition"]["attached_pic"] != 1;
        let number = sounds;
        sounds += u32::from(audio);
        if !(audio || picture) {
            continue;
        }
        let own = packets
            .iter()
            .filter(|p| p["stream_index"] == stream["index"]);
        let hidden = hidden(own, start_returns);
        if audio && hidden.secs > SOUND_REENCODE_SECS {
            sound.push(number);
        }
        // Any hidden picture counts: no encoder hides one of its own.
        if picture && hidden.packets > 0 || hidden.run > SOUND_DELAY_SECS {
            longest = longest.max(hidden.secs);
        }
        if picture {
            overlapping += hidden.overlapping;
        }
    }
    (longest > 0.0).then_some(CopyFault::HiddenFootage {
        secs: longest,
        overlapping,
        sound,
    })
}

/// The hidden packets of one stream that a copy shows.
#[derive(Default)]
struct Hidden {
    packets: u32,
    /// How long they play, together and in the longest unbroken run.
    secs: f64,
    run: f64,
    /// Those timed within what is shown anyway.
    overlapping: u32,
}

fn hidden<'a>(packets: impl Iterator<Item = &'a serde_json::Value>, start_returns: bool) -> Hidden {
    let number = |v: &serde_json::Value| v.as_str().and_then(|v| v.parse::<f64>().ok());
    let packets: Vec<(f64, f64, bool)> = packets
        .filter_map(|p| {
            let hidden = p["flags"].as_str()?.contains('D');
            let length = number(&p["duration_time"]).unwrap_or(0.0);
            Some((number(&p["pts_time"])?, length, hidden))
        })
        .collect();
    let shown = || packets.iter().filter(|p| !p.2).map(|p| p.0);
    let first = shown().fold(f64::INFINITY, f64::min);
    let last = shown().fold(f64::NEG_INFINITY, f64::max);
    let mut found = Hidden::default();
    let mut run = 0.0;
    for &(at, length, hidden) in &packets {
        if !hidden || !start_returns && at < first {
            run = 0.0;
            continue;
        }
        found.packets += 1;
        found.secs += length;
        run += length;
        found.run = found.run.max(run);
        if at > first - length / 2.0 && at < last + length / 2.0 {
            found.overlapping += 1;
        }
    }
    found
}

/// Whether an edit list of `path` could hide anything other than the start of
/// a track. A file that cannot be followed counts as one that could.
fn edits_may_hide(path: &Path) -> bool {
    movie_header(path)
        .ok()
        .and_then(|moov| may_hide(&moov))
        .unwrap_or(true)
}

/// The contents of the `moov` box of `path`.
fn movie_header(path: &Path) -> std::io::Result<Vec<u8>> {
    use std::io::{Error, Read, Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    loop {
        let mut head = [0u8; 8];
        file.read_exact(&mut head)?;
        let mut size = u64::from(u32::from_be_bytes([head[0], head[1], head[2], head[3]]));
        let mut taken = 8;
        if size == 1 {
            let mut long = [0u8; 8];
            file.read_exact(&mut long)?;
            size = u64::from_be_bytes(long);
            taken = 16;
        }
        let body = size
            .checked_sub(taken)
            .ok_or_else(|| Error::other("a box without a size"))?;
        if &head[4..] == b"moov" {
            // Hours of sample tables fit well within this.
            let mut moov = Vec::new();
            file.take(body.min(1 << 28)).read_to_end(&mut moov)?;
            return Ok(moov);
        }
        file.seek(SeekFrom::Current(body as i64))?;
    }
}

/// The boxes of kind `kind` in `data`.
fn boxes<'a>(data: &'a [u8], kind: &'a [u8]) -> impl Iterator<Item = &'a [u8]> {
    let mut rest = data;
    std::iter::from_fn(move || {
        let size = u32::from_be_bytes(rest.get(..4)?.try_into().ok()?) as usize;
        let one = rest.get(..size).filter(|_| size >= 8)?;
        rest = &rest[size..];
        Some(one)
    })
    .filter(move |b| &b[4..8] == kind)
    .map(|b| &b[8..])
}

/// The number of `width` bytes at `at`.
fn read(data: &[u8], at: usize, width: usize) -> Option<i64> {
    let bytes = data.get(at..at + width)?;
    let value = bytes.iter().fold(0u64, |v, &b| v << 8 | u64::from(b));
    Some(value as i64)
}

/// The same for a number that may be negative.
fn read_signed(data: &[u8], at: usize, width: usize) -> Option<i64> {
    let spare = 64 - 8 * width as u32;
    Some(read(data, at, width)? << spare >> spare)
}

fn may_hide(moov: &[u8]) -> Option<bool> {
    // In fragments, the header does not say how long the tracks are.
    if boxes(moov, b"mvex").next().is_some() {
        return Some(true);
    }
    let mvhd = boxes(moov, b"mvhd").next()?;
    let movie = read(mvhd, if mvhd.first()? == &1 { 20 } else { 12 }, 4)? as f64;
    let mut tracks = 0;
    for trak in boxes(moov, b"trak") {
        tracks += 1;
        let mdia = boxes(trak, b"mdia").next()?;
        let slack = match boxes(mdia, b"hdlr").next()?.get(8..12)? {
            // Rounding to a millisecond.
            b"vide" => 0.002,
            b"soun" => SOUND_DELAY_SECS,
            _ => continue,
        };
        let Some(elst) = boxes(trak, b"edts")
            .next()
            .and_then(|edts| boxes(edts, b"elst").next())
        else {
            continue;
        };
        let mdhd = boxes(mdia, b"mdhd").next()?;
        let (scale, length, width) = match mdhd.first()? {
            1 => (20, 24, 8),
            _ => (12, 16, 4),
        };
        let scale = read(mdhd, scale, 4)? as f64;
        let length = read(mdhd, length, width)? as f64 / scale;
        let width = if elst.first()? == &1 { 8 } else { 4 };
        let mut edits = Vec::new();
        for n in 0..read(elst, 4, 4)? as usize {
            let at = 8 + n * (2 * width + 4);
            // An empty edit starts at -1.
            let edit = (
                read(elst, at, width)?,
                read_signed(elst, at + width, width)?,
            );
            if edit.1 >= 0 {
                edits.push(edit);
            }
        }
        match edits[..] {
            [] => {}
            [(plays, from)] => {
                let end = from as f64 / scale + plays as f64 / movie;
                if plays > 0 && end + slack < length {
                    return Some(true);
                }
            }
            _ => return Some(true),
        }
    }
    Some(tracks == 0)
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
    let unread = |e: String| format!("ffprobe failed: {e}");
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

/// The pending files to ask about: those with a fault whose original the batch
/// would remove. `staged` says whether an item is copied from a share to be
/// encoded, which delete source never removes. A file that cannot be read is
/// kept, so there is nothing to ask about it.
pub async fn to_ask<'a>(
    items: &'a [QueueItem],
    settings: &BatchSettings,
    mut staged: impl FnMut(&QueueItem) -> bool,
) -> Vec<(&'a QueueItem, CopyFault)> {
    let mut found = Vec::new();
    let pending = items
        .iter()
        .filter(|i| i.status == QueueItemStatus::Pending);
    for item in pending {
        if settings.output_mode != "replace" && staged(item) {
            continue;
        }
        let fault = planned(&item.full_path, &item.probe, settings).await;
        if let Some(fault) = fault.filter(|f| !matches!(f, CopyFault::Unread(_))) {
            found.push((item, fault));
        }
    }
    found
}

/// The places in `items` of the pending files to start while nobody can be
/// asked: one that `to_ask` would list waits.
pub async fn to_start(
    items: &[QueueItem],
    settings: &BatchSettings,
    staged: impl FnMut(&QueueItem) -> bool,
) -> Vec<usize> {
    let waiting = if settings.choice == CopyChoice::NoAnswer && settings.removes_originals() {
        to_ask(items, settings, staged).await
    } else {
        Vec::new()
    };
    items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.status == QueueItemStatus::Pending)
        .filter(|(_, item)| !waiting.iter().any(|(w, _)| std::ptr::eq(*w, *item)))
        .map(|(at, _)| at)
        .collect()
}

/// The places of `start` whose file is named by `only`, or all when it is empty.
pub fn among(mut start: Vec<usize>, items: &[QueueItem], only: &[String]) -> Vec<usize> {
    start.retain(|&at| only.is_empty() || only.contains(&items[at].full_path));
    start
}

#[cfg(test)]
mod tests {
    use super::may_hide;

    fn boxed(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let size = (body.len() as u32 + 8).to_be_bytes();
        [&size[..], &kind[..], body].concat()
    }

    fn words(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_be_bytes()).collect()
    }

    /// A header of one picture track, its single edit playing `plays`
    /// thousandths of a second from the start of `length` millionths.
    fn header(plays: u32, length: u32) -> Vec<u8> {
        let mvhd = boxed(b"mvhd", &words(&[0, 0, 0, 1000, plays]));
        let mdhd = boxed(b"mdhd", &words(&[0, 0, 0, 1_000_000, length]));
        let hdlr = boxed(b"hdlr", &[&words(&[0, 0])[..], b"vide"].concat());
        let elst = boxed(b"elst", &words(&[0, 1, plays, 0, 0x0001_0000]));
        let mdia = boxed(b"mdia", &[mdhd, hdlr].concat());
        let trak = boxed(b"trak", &[boxed(b"edts", &elst), mdia].concat());
        [mvhd, trak].concat()
    }

    #[test]
    fn a_cut_is_seen_past_2_to_the_31_ticks() {
        for (plays, length) in [
            (2_000_000, 2_100_000_000),
            (2_199_000, 2_200_000_000),
            (4_000_000, 4_100_000_000),
        ] {
            assert_eq!(may_hide(&header(plays, length)), Some(true), "{length}");
        }
        // Past 2^31 and played to the end.
        assert_eq!(may_hide(&header(2_200_000, 2_200_000_000)), Some(false));
        // An edit longer than 2^31 thousandths.
        assert_eq!(may_hide(&header(3_000_000_000, 1000)), Some(false));
    }
}
