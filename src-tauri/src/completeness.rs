//! Whether an output carries all of its source, asked before the source is
//! removed or overwritten.
//!
//! The encode runs with `-err_detect ignore_err` and exits 0 for a source cut
//! short or with a hole in it, so its exit code says nothing about this. The
//! source is replaced only when all of these hold:
//!
//! - the whole source decodes without an error, copied streams included;
//! - its packets reach the length its container declares;
//! - the output has as many video, audio and subtitle tracks, sound tracks
//!   with no packets aside;
//! - each forced subtitle track is forced in the output (`subtitles::keep_forced`);
//! - each video and audio track of the output is as long as the source's;
//! - each picture runs as long as the source's, with the same longest gap;
//! - an encode, or any output where the source's clock jumps, has as many
//!   pictures;
//! - an encode that was to keep every picture's time has each at its time;
//! - each text subtitle line is shown;
//! - the output states the source's HDR curve, gamut and matrix;
//! - the picture keeps its size, shape, field order and changes of HDR curve;
//! - copied AAC keeps its sample rates;
//! - the AAC of an MPEG transport or program stream is coded at one sample rate;
//! - AAC that changes sample rate keeps all of its sound when encoded;
//! - the output decodes.
//!
//! Anything that cannot be read or measured keeps the source. What a conversion
//! ordinarily drops, such as tags or colour detail, is not looked for.

use std::any::Any;
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, BufReader};

use crate::events::{BatchControl, EventSink};
use crate::probe::Label;

/// Seconds a length may fall short before it counts.
const TOLERANCE_SECS: f64 = 0.5;

/// What an animated WebP transcode reports: ffmpeg cannot read the source, so
/// the pipeline that decoded it vouches for it instead.
pub struct WebpDecode<'a> {
    pub damaged: Option<&'a str>,
    pub duration_secs: f64,
}

pub struct Check<'a> {
    pub source: &'a Path,
    pub output: &'a Path,
    pub threads: u32,
    pub low_priority: bool,
    pub webp: Option<WebpDecode<'a>>,
    /// This encode converted the picture from HDR to standard range.
    pub tonemapped: bool,
    /// The user chose a codec that drops the interlacing.
    pub may_lose_fields: bool,
    /// The user chose a copy that shows what the source hides.
    pub shows_hidden: bool,
    /// The picture was encoded and not copied.
    pub encoded_video: bool,
    /// The encode was to keep the time of every picture, which ffmpeg's grid
    /// would not hold.
    pub keeps_times: bool,
    /// The output was rebuilt from raw HEVC, at an even rate, to carry its
    /// Dolby Vision or HDR10+.
    pub rebuilt: bool,
    /// The audio tracks of the source that were encoded and not copied.
    pub encoded_audio: &'a [usize],
    /// The source's length as probed, for progress. Zero when not known.
    pub duration_secs: f64,
}

/// How far one step of the check is through its file.
struct Meter<'a> {
    sink: &'a dyn EventSink,
    step: &'a str,
    total: f64,
    /// The first timestamp seen: files need not start at zero.
    origin: Option<f64>,
    shown: f64,
}

impl<'a> Meter<'a> {
    fn new(check: &Check<'_>, sink: &'a dyn EventSink, step: &'a str) -> Self {
        sink.check_progress(step, 0.0);
        Self {
            sink,
            step,
            total: check.duration_secs,
            origin: None,
            shown: 0.0,
        }
    }

    /// The step has reached the timestamp `secs`.
    fn at(&mut self, secs: f64) {
        if self.total <= 0.0 {
            return;
        }
        let done = secs - *self.origin.get_or_insert(secs);
        let percent = (done / self.total * 100.0).clamp(0.0, 100.0).floor();
        if percent > self.shown {
            self.shown = percent;
            self.sink.check_progress(self.step, percent);
        }
    }

    /// A line of ffprobe's `-of compact` output.
    fn frame(&mut self, line: &str) {
        if let Some(secs) = field(line, "best_effort_timestamp_time").and_then(seconds) {
            self.at(secs);
        }
    }

    /// A line of ffmpeg's `-progress` output, which counts from zero.
    fn progress(&mut self, line: &str) {
        let done = line
            .strip_prefix("out_time_us=")
            .and_then(|v| v.parse::<f64>().ok());
        if let Some(done) = done {
            self.origin = Some(0.0);
            self.at(done / 1_000_000.0);
        }
    }
}

/// The value of `key` on a line of ffprobe's `-of compact` output.
fn field<'a>(line: &'a str, key: &str) -> Option<&'a str> {
    crate::probe::compact_fields(line).find_map(|(k, v)| (k == key).then_some(v))
}

/// What has been read from a source, kept until the file changes: an answer
/// given since, or the encode itself, does not read the file again. A read that
/// failed or was stopped is not kept.
pub(crate) async fn once<T: Clone + Send + 'static>(
    path: &Path,
    what: String,
    control: &dyn BatchControl,
    read: impl std::future::Future<Output = Result<T, String>>,
) -> Result<T, String> {
    type Key = (PathBuf, u64, SystemTime, String);
    static READ: Mutex<BTreeMap<Key, Box<dyn Any + Send>>> = Mutex::new(BTreeMap::new());
    let key = std::fs::metadata(path)
        .ok()
        .and_then(|m| Some((path.to_path_buf(), m.len(), m.modified().ok()?, what)));
    let known = key.as_ref().and_then(|key| {
        let kept = READ.lock().unwrap_or_else(|e| e.into_inner());
        kept.get(key)?.downcast_ref::<T>().cloned()
    });
    if let Some(known) = known {
        return Ok(known);
    }
    let found = read.await?;
    let stopped = control.should_cancel_current() || control.should_cancel_all();
    if let Some(key) = key.filter(|_| !stopped) {
        let mut kept = READ.lock().unwrap_or_else(|e| e.into_inner());
        kept.insert(key, Box::new(found.clone()));
    }
    Ok(found)
}

/// `Ok` when the output carries all of the source. `Err` says why the source
/// has to be kept.
pub async fn verify(
    check: &Check<'_>,
    control: &dyn BatchControl,
    sink: &dyn EventSink,
) -> Result<(), String> {
    if !is_whole(check.source).await.map_err(could_not_run)? {
        return Err("the original is cut short".into());
    }
    if let Some(webp) = &check.webp {
        if let Some(why) = webp.damaged {
            return Err(format!("read errors in the original: {why}"));
        }
        let meter = Meter::new(check, sink, "Reading the new file");
        let output = scan(check.output, control, meter).await?;
        let length = output
            .kind("video")
            .next()
            .map_or(0.0, |s| output.length(s));
        reaches("output video", length, webp.duration_secs)?;
        runs_no_longer(&output, webp.duration_secs)?;
        output_decodes(check, control, sink).await?;
        return Ok(());
    }

    let meter = Meter::new(check, sink, "Reading the original");
    let source = scan(check.source, control, meter).await?;
    // A transport stream declares no length, so a cut one shows only here.
    if source.format.contains("mpegts") {
        let whole = whole_packets(check.source).await.map_err(could_not_run)?;
        match whole {
            Some(true) => {}
            Some(false) => return Err("the original ends partway through a packet".into()),
            None => return Err("the packets of the original could not be found".into()),
        }
    }
    if let Some(error) = &source.error {
        return Err(format!("read errors in the original: {error}"));
    }
    source.reaches_declared_length()?;
    every_sound_track_has_data(&source)?;
    let meter = Meter::new(check, sink, "Reading the new file");
    let output = scan(check.output, control, meter).await?;
    // Ahead of the decode, which fails on a track ffmpeg cannot read and would
    // not say which was lost.
    holds(&output, "audio", source.sound().count())?;
    let (had_pictures, had_times) = decode(check, &source, &output, control, sink).await?;
    compare(&source, &output, check.encoded_video, check.encoded_audio)?;
    let all = crate::late_tracks::all_tracks(check.source, control).await;
    if let Some(all) = all.map_err(|e| format!("the check could not run: {e}"))? {
        every_track(all, &output)?;
    }
    let unread = |e: String| format!("the check could not run: {e}");
    let had = crate::probe::label(check.source).await.map_err(unread)?;
    let has = crate::probe::label(check.output).await.map_err(unread)?;
    label_kept(check.tonemapped, check.encoded_video, &had, &has)?;
    let tags = crate::tags::read(check.source).await?;
    crate::tags::survive(&tags, &crate::tags::read(check.output).await?)?;
    let animation = source
        .kind("video")
        .next()
        .is_some_and(|s| matches!(s.codec.as_str(), "gif" | "apng" | "mjpeg" | "webp"));
    // A copy into Matroska shows what a cut file hides, so one that hides
    // more than `FIRST` covers keeps its original, unless the user chose it.
    let past_hidden = check.encoded_video
        || check.shows_hidden
        || check.output.extension().is_some_and(|e| e == "mp4");
    same_picture_size(check.source, check.output, animation, past_hidden, control).await?;
    // An MP4 header states one curve for the whole file.
    let one_curve =
        check.output.extension().is_some_and(|e| e == "mp4") && has.header_transfer.is_some();
    same_picture_changes(check, &source, one_curve, control, sink).await?;
    same_sample_rates(check, &source, &output, control, sink).await?;
    // After the checks that name what else is wrong with such a picture.
    same_timings(&source, &output, check.encoded_video, check.encoded_audio)?;
    let has_pictures = output_decodes(check, control, sink).await?;
    let video = source.kind("video").next();
    let jumps = video.map_or(0, |s| timing(&s.timed, source.clock_jumps()).jumps);
    // The pictures of an animation are timed by its own delays.
    let moving = video.is_some_and(|s| matches!(s.codec.as_str(), "gif" | "apng" | "webp"));
    if check.encoded_video && !moving || jumps > 0 {
        same_picture_count(jumps, had_pictures, has_pictures)?;
    }
    if check.keeps_times {
        let shown = output.kind("video").next().map(|s| s.timed.as_slice());
        let has_times = shown.unwrap_or_default().iter().map(|p| p.at).collect();
        same_times(had_times, has_times, check.rebuilt)?;
    }
    let converted = converted_text_subtitles(&source, &output);
    if converted.is_empty() {
        return Ok(());
    }
    sink.check_progress("Checking the subtitles", 0.0);
    let (from, to): (Vec<usize>, Vec<usize>) = converted.into_iter().unzip();
    let shift = film_shift(&source, &output, check.encoded_video, check.encoded_audio);
    let had = crate::subtitles::extract_with_lead(check.source, &from, control).await?;
    let has = crate::subtitles::extract_with_lead(check.output, &to, control).await?;
    for (had, has) in had.iter().zip(&has) {
        crate::subtitles::shown_from(crate::subtitles::LEAD_MS, shift, had, has)?;
    }
    Ok(())
}

/// The seconds every line of the film has to have moved by: as far as the first
/// sound did, or the picture of a silent film. A copy shows the packets an MP4
/// marks as hidden, and an encode drops them.
fn film_shift(source: &Scan, output: &Scan, encoded_video: bool, encoded_audio: &[usize]) -> f64 {
    let moved = |had: &Stream, has: &Stream, encoded: bool| {
        let from = if encoded { had.first_shown } else { had.first };
        Some((has.first? - output.start_time) - (from? - source.start_time))
    };
    let mut sound = source.sound().zip(output.sound());
    let mut picture = source.kind("video").zip(output.kind("video"));
    sound
        .find_map(|((n, had), (_, has))| moved(had, has, encoded_audio.contains(&n)))
        .or_else(|| picture.find_map(|(had, has)| moved(had, has, encoded_video)))
        .unwrap_or(0.0)
}

/// Whether `transfer` is one of the two HDR curves, PQ and HLG.
pub(crate) fn is_hdr_transfer(transfer: &str) -> bool {
    matches!(transfer, "smpte2084" | "arib-std-b67")
}

/// `Err` when a player would show the output's colours by another label than
/// the source's: another HDR curve, gamut or matrix.
fn label_kept(
    tonemapped: bool,
    encoded: bool,
    source: &Label,
    output: &Label,
) -> Result<(), String> {
    if encoded && output.false_rgb {
        return Err("the new file's picture is YUV and labelled RGB".into());
    }
    let hdr = |transfer: &Option<String>| transfer.as_deref().is_some_and(is_hdr_transfer);
    if !tonemapped && hdr(&source.transfer) {
        if output.transfer != source.transfer {
            return Err("the output is not in HDR".into());
        }
    } else {
        // A header the source has too changes nothing.
        let header_kept = !tonemapped && output.header_transfer == source.header_transfer;
        if hdr(&output.transfer) || (hdr(&output.header_transfer) && !header_kept) {
            return Err(if tonemapped {
                "the output is still labelled HDR after tonemapping".into()
            } else {
                "the output is labelled HDR and the original is not".into()
            });
        }
    }
    if tonemapped {
        return Ok(());
    }
    named_alike(
        "colour primaries",
        &source.primaries,
        &output.primaries,
        &["bt2020", "smpte431", "smpte432"],
    )?;
    if let Some(chosen) = source.yuv_matrix().filter(|_| encoded) {
        if output.matrix.as_deref() != Some(chosen) {
            let has = output.matrix.as_deref().unwrap_or("not stated");
            return Err(format!(
                "the output's colour matrix is {has} and the RGB original was converted with {chosen}"
            ));
        }
        return Ok(());
    }
    named_alike(
        "colour matrix",
        &source.matrix,
        &output.matrix,
        &["bt2020nc", "bt2020c", "ictcp"],
    )
}

/// `Err` when the output states another value than the source does, or none
/// where the source's is one of `wide`, which a player does not assume.
fn named_alike(
    what: &str,
    source: &Option<String>,
    output: &Option<String>,
    wide: &[&str],
) -> Result<(), String> {
    let Some(had) = source.as_deref() else {
        return Ok(());
    };
    match output.as_deref() {
        Some(has) if has != had => Err(format!(
            "the output's {what} is {has} and the original's is {had}"
        )),
        None if wide.contains(&had) => Err(format!(
            "the output's {what} is not stated and the original's is {had}"
        )),
        _ => Ok(()),
    }
}

fn could_not_run(e: std::io::Error) -> String {
    format!("the check could not run: {e}")
}

fn reaches(what: &str, length: f64, wanted: f64) -> Result<(), String> {
    if length + TOLERANCE_SECS < wanted {
        return Err(format!("the {what} ends at {length:.1}s of {wanted:.1}s"));
    }
    Ok(())
}

/// False for a GIF, APNG or WebP without its end: ffmpeg reads one cut between
/// two frames without complaint, and none of them declares a length.
async fn is_whole(path: &Path) -> std::io::Result<bool> {
    let ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if !matches!(ext.as_str(), "gif" | "apng" | "webp") {
        return Ok(true);
    }
    let mut file = tokio::fs::File::open(path).await?;
    let len = file.metadata().await?.len();
    let mut head = [0u8; 8];
    file.read_exact(&mut head).await?;
    if ext == "webp" {
        let declared = u32::from_le_bytes([head[4], head[5], head[6], head[7]]);
        return Ok(len >= u64::from(declared) + 8);
    }
    file.seek(std::io::SeekFrom::End(-(len.min(12) as i64)))
        .await?;
    let mut tail = Vec::new();
    file.read_to_end(&mut tail).await?;
    Ok(match ext.as_str() {
        "gif" => tail.last() == Some(&0x3B),
        _ => tail.windows(4).any(|w| w == b"IEND"),
    })
}

/// Whether an MPEG-TS file ends where one of its packets does. `None` when no
/// packets are found. The size is read from the spacing of the sync bytes: 188
/// bytes, 192 with a timestamp before each (M2TS), or 204 with a code after.
async fn whole_packets(path: &Path) -> std::io::Result<Option<bool>> {
    let file = tokio::fs::File::open(path).await?;
    let len = file.metadata().await?.len();
    let mut head = Vec::new();
    file.take(64 * 1024).read_to_end(&mut head).await?;
    Ok(first_packet(&head).map(|(sync, size)| {
        let before_sync = if size == 192 { 4 } else { 0 };
        (len + before_sync - sync as u64).is_multiple_of(size as u64)
    }))
}

/// Where the first sync byte of a run of packets is, and their size.
pub(crate) fn first_packet(head: &[u8]) -> Option<(usize, usize)> {
    const RUN: usize = 8;
    (0..head.len()).find_map(|at| {
        [188, 192, 204]
            .into_iter()
            .find(|size| (0..RUN).all(|n| head.get(at + n * size) == Some(&0x47)))
            .map(|size| (at, size))
    })
}

#[derive(Debug, Default)]
struct Stream {
    index: u64,
    kind: String,
    cover_art: bool,
    codec: String,
    interlaced: bool,
    declared: Option<f64>,
    /// Where the header says the track starts.
    start_time: Option<f64>,
    first: Option<f64>,
    /// Whether any packet was read, timed or not.
    packets: bool,
    /// The first packet a player shows: MP4 marks those it does not with `D`.
    first_shown: Option<f64>,
    /// The first packet that holds more than MP4's two-byte empty subtitle
    /// sample, at zero if it is timed before that.
    cue: Option<f64>,
    end: f64,
    /// The end of the last packet a player shows.
    end_shown: f64,
    /// The timed packets, in the file's order.
    timed: Vec<Packet>,
}

#[derive(Debug, Clone, Copy)]
struct Packet {
    /// When it is shown.
    at: f64,
    /// When it is decoded, which runs forward until the clock jumps.
    clock: f64,
    length: f64,
    keyframe: bool,
    hidden: bool,
    size: u64,
}

#[derive(Debug, Default)]
struct Scan {
    format: String,
    declared: Option<f64>,
    /// Where the header says the file starts.
    start_time: f64,
    streams: Vec<Stream>,
    error: Option<String>,
}

/// "8.5" or "00:00:08.500000000".
fn seconds(value: &str) -> Option<f64> {
    value
        .split(':')
        .try_fold(0.0, |total, part| {
            Some(total * 60.0 + part.parse::<f64>().ok()?)
        })
        .filter(|v| v.is_finite())
}

impl Scan {
    /// One line of ffprobe's `-of compact` output.
    fn read(&mut self, line: &str) {
        let mut fields = line.split('|');
        let section = fields.next().unwrap_or_default();
        let field = |key: &str| field(line, key);
        let index = |key: &str| field(key).and_then(|v| v.parse::<u64>().ok());
        match section {
            "packet" => {
                if let Some(i) = index("stream_index") {
                    self.stream(i).packets = true;
                }
                let Some(at) = field("pts_time")
                    .and_then(seconds)
                    .or_else(|| field("dts_time").and_then(seconds))
                else {
                    return;
                };
                let Some(i) = index("stream_index") else {
                    return;
                };
                let length = field("duration_time").and_then(seconds).unwrap_or(0.0);
                let end = at + length;
                let hidden = field("flags").is_some_and(|f| f.contains('D'));
                let keyframe = field("flags").is_some_and(|f| f.contains('K'));
                let clock = field("dts_time").and_then(seconds).unwrap_or(at);
                let stream = self.stream(i);
                stream.timed.push(Packet {
                    at,
                    clock,
                    length,
                    keyframe,
                    hidden,
                    size: index("size").unwrap_or(0),
                });
                stream.first = Some(stream.first.map_or(at, |f| f.min(at)));
                if !hidden {
                    stream.first_shown = Some(stream.first_shown.map_or(at, |f| f.min(at)));
                    stream.end_shown = stream.end_shown.max(end);
                }
                stream.end = stream.end.max(end);
                if index("size").is_some_and(|size| size > 2) {
                    let at = at.max(0.0);
                    stream.cue = Some(stream.cue.map_or(at, |c| c.min(at)));
                }
            }
            "stream" => {
                let Some(i) = index("index") else {
                    return;
                };
                let kind = field("codec_type").unwrap_or_default().to_string();
                let cover_art = field("disposition:attached_pic") == Some("1");
                let declared = field("duration")
                    .and_then(seconds)
                    .or_else(|| field("tag:DURATION").and_then(seconds));
                let codec = field("codec_name").unwrap_or_default().to_string();
                let stream = self.stream(i);
                stream.codec = codec;
                stream.kind = kind;
                stream.cover_art = cover_art;
                stream.declared = declared;
                stream.start_time = field("start_time").and_then(seconds);
                stream.interlaced = matches!(field("field_order"), Some("tt" | "bb" | "tb" | "bt"));
            }
            "format" => {
                self.format = field("format_name").unwrap_or_default().to_string();
                self.declared = field("duration").and_then(seconds);
                self.start_time = field("start_time").and_then(seconds).unwrap_or(0.0);
            }
            _ => {}
        }
    }

    /// For a container whose clock can jump, which ffmpeg closes up: how far
    /// the clock may run on between two pictures. MPEG transport and program
    /// streams restart or skip it. In FLV ffmpeg leaves a skip ahead as it is,
    /// so only a step back is a jump.
    fn clock_jumps(&self) -> Option<f64> {
        self.format.split(',').find_map(|name| match name {
            "mpegts" | "mpeg" => Some(LONGEST_WAIT_SECS),
            "flv" => Some(f64::INFINITY),
            _ => None,
        })
    }

    fn stream(&mut self, index: u64) -> &mut Stream {
        let at = match self.streams.iter().position(|s| s.index == index) {
            Some(at) => at,
            None => {
                self.streams.push(Stream {
                    index,
                    ..Stream::default()
                });
                self.streams.len() - 1
            }
        };
        &mut self.streams[at]
    }

    /// The tracks of one kind, in order, without cover art.
    fn kind<'a>(&'a self, kind: &'a str) -> impl Iterator<Item = &'a Stream> {
        self.streams
            .iter()
            .filter(move |s| s.kind == kind && !s.cover_art)
    }

    fn media(&self) -> impl Iterator<Item = &Stream> {
        ["video", "audio", "subtitle"]
            .into_iter()
            .flat_map(|k| self.kind(k))
    }

    /// The sound tracks that hold anything, each with its number among all of
    /// them.
    fn sound(&self) -> impl Iterator<Item = (usize, &Stream)> {
        self.kind("audio").enumerate().filter(|(_, s)| s.packets)
    }

    /// The subtitle tracks in the order ffmpeg numbers them.
    fn subtitles(&self) -> Vec<&Stream> {
        self.kind("subtitle").collect()
    }

    fn start(&self) -> f64 {
        let first = self.media().filter_map(|s| s.first).reduce(f64::min);
        first.unwrap_or(0.0)
    }

    /// From the first picture, sound or subtitle line to the end of `stream`.
    /// MP4 fills the time before a text track's first line with an empty
    /// sample from zero, however late the film starts, and the output has no
    /// such sample, so that does not count. A line timed before the film does:
    /// ffmpeg moves it, and stretches the lines after it.
    fn length(&self, stream: &Stream) -> f64 {
        let firsts = self.kind("video").chain(self.kind("audio"));
        let start = self.start_of_film(firsts.map(|s| s.first));
        stream.first.map_or(0.0, |_| stream.end - start)
    }

    /// The earliest of `firsts`, one for each picture and sound track, and of
    /// the subtitle lines.
    fn start_of_film(&self, firsts: impl Iterator<Item = Option<f64>>) -> f64 {
        let cues = self.kind("subtitle").filter_map(|s| s.cue);
        let start = firsts.flatten().chain(cues).reduce(f64::min);
        start.unwrap_or(0.0)
    }

    /// The longest length the headers give, if they give one.
    fn declared(&self) -> Option<f64> {
        let tracks = self.media().filter_map(|s| s.declared).reduce(f64::max);
        let mut file = self.declared;
        // ffprobe 4.4 gives where an MP4 that starts late ends, not how long
        // it is: its duration is then where the last track ends. Left alone
        // unless every track says where that is.
        let last_end = self.media().try_fold(0.0, |last: f64, s| {
            Some(last.max(s.start_time? + s.declared?))
        });
        if let (Some(end), Some(last_end)) = (file, last_end) {
            if self.format.contains("mp4") && self.start_time > 0.0 && (end - last_end).abs() < 0.05
            {
                file = Some(end - self.start_time);
            }
        }
        tracks.into_iter().chain(file).reduce(f64::max)
    }

    fn reaches_declared_length(&self) -> Result<(), String> {
        let Some(declared) = self.declared() else {
            return Ok(());
        };
        let end = self.media().map(|s| s.end).fold(0.0, f64::max);
        // Matroska declares the last timestamp; the others a length.
        let length = if self.format.contains("matroska") {
            end
        } else {
            end - self.start()
        };
        // Declared lengths are rounded and estimated more loosely on long files.
        let slack = declared * 0.001;
        reaches("original", length, declared - slack)
    }
}

/// How long reading the first picture may take.
pub(crate) const FIRST_PICTURE_LIMIT: Duration = Duration::from_secs(60);

/// The ffprobe run that lists each picture's size and pixel aspect, `how`
/// saying which pictures or how to decode them.
fn size_probe(path: &Path, how: [&str; 2]) -> tokio::process::Command {
    let mut cmd = crate::ffmpeg::ffprobe_command();
    cmd.args(["-v", "error", "-select_streams", "V:0"])
        .args(how)
        .args(["-show_entries", "frame=width,height,sample_aspect_ratio"])
        .args(["-of", "csv=p=0"])
        .args(crate::late_tracks::input_args(path))
        .arg(path);
    cmd
}

fn size(line: &str) -> Option<(u32, u32)> {
    let mut sides = line.split(',').map(|side| side.trim().parse().ok());
    Some((sides.next()??, sides.next()??))
}

/// The first two seconds' pictures.
const FIRST: [&str; 2] = ["-read_intervals", "%+2"];

/// For a cut file that hides more than that: as many packets as the colour
/// label is read from.
const PAST_HIDDEN: [&str; 2] = ["-read_intervals", "%+#1500"];

/// The size of the first picture `path` decodes to. A container can report
/// another: a padded encode keeps the source's size there.
pub(crate) async fn decoded_size(path: &Path) -> Option<(u32, u32)> {
    let cmd = size_probe(path, FIRST);
    let out = crate::encoder::output_with_timeout(cmd, FIRST_PICTURE_LIMIT).await?;
    String::from_utf8_lossy(&out.stdout).lines().find_map(size)
}

/// A decoded picture: width, height, pixel aspect, for an interlaced one its
/// field order, and the transfer, primaries and matrix it states, each empty
/// for none.
type Picture = (
    u32,
    u32,
    (u32, u32),
    crate::fidelity::Fields,
    String,
    String,
    String,
);

/// A frame on a line of ffprobe's `-of compact` output. An aspect that is not
/// given is square.
fn picture(line: &str) -> Option<Picture> {
    let width = field(line, "width")?.parse().ok()?;
    let height = field(line, "height")?.parse().ok()?;
    let aspect = field(line, "sample_aspect_ratio").and_then(|a| {
        let (x, y) = a.split_once(':')?;
        Some((x.parse().ok()?, y.parse().ok()?)).filter(|&(x, y)| x > 0 && y > 0)
    });
    let order = (field(line, "interlaced_frame") == Some("1")).then(|| {
        if field(line, "top_field_first") == Some("1") {
            "tff"
        } else {
            "bff"
        }
    });
    let stated = |key| {
        let value = field(line, key).filter(|v| !matches!(*v, "unknown" | "reserved"));
        value.unwrap_or_default()
    };
    let transfer = stated("color_transfer").to_string();
    // SMPTE 170M and 240M name one set of primaries, and BT.470BG and SMPTE
    // 170M one matrix.
    let primaries = match stated("color_primaries") {
        "smpte240m" => "smpte170m",
        other => other,
    };
    // `gbr` is RGB, or ProRes colour code 0: no matrix for YUV.
    let matrix = match stated("color_space") {
        "bt470bg" => "smpte170m",
        "gbr" => "",
        other => other,
    };
    let aspect = aspect.unwrap_or((1, 1));
    let (primaries, matrix) = (primaries.into(), matrix.into());
    Some((width, height, aspect, order, transfer, primaries, matrix))
}

/// Each field order among the interlaced pictures of `pictures`.
fn orders(pictures: &[Picture]) -> Vec<&'static str> {
    let mut found: Vec<&str> = pictures.iter().filter_map(|p| p.3).collect();
    found.sort_unstable();
    found.dedup();
    found
}

/// Each field order `path`'s pictures have. Every frame is read, once.
pub(crate) async fn field_orders(
    path: &Path,
    threads: u32,
    low_priority: bool,
    duration_secs: f64,
    step: &str,
    control: &dyn BatchControl,
    sink: &dyn EventSink,
) -> Result<Vec<&'static str>, String> {
    let check = Check {
        source: path,
        output: path,
        threads,
        low_priority,
        webp: None,
        tonemapped: false,
        may_lose_fields: false,
        shows_hidden: false,
        encoded_video: false,
        keeps_times: false,
        rebuilt: false,
        encoded_audio: &[],
        duration_secs,
    };
    let read = async { pictures(&check, path, control, Meter::new(&check, sink, step)).await };
    let found = once(path, "pictures".into(), control, read).await?;
    Ok(orders(&found))
}

/// Each picture `path` decodes to, listed once. Every frame is read: a new size
/// need not start on a keyframe.
async fn pictures(
    check: &Check<'_>,
    path: &Path,
    control: &dyn BatchControl,
    mut meter: Meter<'_>,
) -> Result<Vec<Picture>, String> {
    let mut cmd = crate::ffmpeg::ffprobe_command();
    cmd.args(["-v", "error", "-select_streams", "V:0"])
        .args(["-threads", &check.threads.to_string()])
        // ffprobe 4.4 has no `frame_side_data` section.
        .args([
            "-show_entries",
            "frame=width,height,sample_aspect_ratio,best_effort_timestamp_time,\
             interlaced_frame,top_field_first,color_transfer,color_primaries,color_space",
        ])
        .args(["-of", "compact"])
        // ffprobe 4.4 crashes reading the frames of a track that starts after
        // the tracks were listed.
        .args(crate::late_tracks::input_args(path))
        .arg(path);
    below_normal(&mut cmd, check.low_priority);
    let mut found = Vec::new();
    run(cmd, check.low_priority, control, |line| {
        meter.frame(line);
        if let Some(picture) = picture(line).filter(|p| !found.contains(p)) {
            found.push(picture);
        }
    })
    .await?;
    Ok(found)
}

/// How far two shapes may differ and still be one picture: sizes and pixel
/// aspects are rounded.
const SHAPE_TOLERANCE: f64 = 0.01;

/// Width to height as shown.
fn shape(width: u32, height: u32, (x, y): (u32, u32)) -> f64 {
    f64::from(width) * f64::from(x) / (f64::from(height) * f64::from(y))
}

fn same_shape(a: f64, b: f64) -> bool {
    (a - b).abs() <= a * SHAPE_TOLERANCE
}

/// Each shape among `all`, once.
fn distinct(all: impl Iterator<Item = f64>) -> Vec<f64> {
    let mut found: Vec<f64> = Vec::new();
    for one in all {
        if !found.iter().any(|&s| same_shape(s, one)) {
            found.push(one);
        }
    }
    found
}

/// Whether each shape of `of` is among those of `in_`.
fn covers(of: &[f64], in_: &[f64]) -> bool {
    of.iter().all(|&a| in_.iter().any(|&b| same_shape(a, b)))
}

/// Each HDR curve among `pictures`, with standard range ones, named or not, all
/// as "".
fn curves(pictures: &[Picture]) -> BTreeSet<&str> {
    let names = pictures.iter().map(|p| p.4.as_str());
    names
        .map(|name| if is_hdr_transfer(name) { name } else { "" })
        .collect()
}

/// Each set of primaries and each matrix `pictures` state.
fn gamuts(pictures: &[Picture]) -> [BTreeSet<&str>; 2] {
    let stated = |of: fn(&Picture) -> &str| {
        let all = pictures.iter().map(of);
        all.filter(|name| !name.is_empty()).collect()
    };
    [stated(|p| &p.5), stated(|p| &p.6)]
}

/// Each shape the bitstream of the picture states at a keyframe. ffprobe gives
/// an MP4's or MKV's own pixel aspect for every frame, so the track is read as
/// a transport stream, which has none. HEVC does not show a change this way:
/// its conversion restates the first aspect.
async fn coded_shapes(
    check: &Check<'_>,
    path: &Path,
    control: &dyn BatchControl,
    mut meter: Meter<'_>,
) -> Result<Vec<f64>, String> {
    let mut demux = crate::ffmpeg::ffmpeg_command();
    demux
        .args(["-v", "error", "-nostdin", "-i"])
        .arg(path)
        .args(["-map", "0:V:0", "-c", "copy", "-f", "mpegts", "-"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    below_normal(&mut demux, check.low_priority);
    let mut demux = demux.spawn().map_err(could_not_run)?;
    let stream = demux
        .stdout
        .take()
        .ok_or("the check could not run: no output pipe")?;
    let stream: Stdio = stream.try_into().map_err(could_not_run)?;

    let mut cmd = crate::ffmpeg::ffprobe_command();
    cmd.args(["-v", "error", "-skip_frame", "nokey", "-f", "mpegts"])
        .args([
            "-show_entries",
            "frame=width,height,sample_aspect_ratio,best_effort_timestamp_time",
        ])
        .args(["-of", "compact", "-i", "-"]);
    below_normal(&mut cmd, check.low_priority);
    let mut found = Vec::new();
    run_fed(cmd, stream, check.low_priority, control, |line| {
        meter.frame(line);
        if let Some((w, h, aspect, ..)) = picture(line) {
            let one = shape(w, h, aspect);
            if !found.iter().any(|&s| same_shape(s, one)) {
                found.push(one);
            }
        }
    })
    .await?;
    if !demux.wait().await.map_err(could_not_run)?.success() {
        return Err("the check could not run: the picture could not be read".into());
    }
    Ok(found)
}

/// `Err` when the source's picture changes shape, HDR curve, gamut or matrix
/// partway and the output's does not: ffmpeg fits the later pictures to the first and exits
/// 0. A new size in the same shape on screen is only resized.
async fn same_picture_changes(
    check: &Check<'_>,
    source: &Scan,
    one_curve: bool,
    control: &dyn BatchControl,
    sink: &dyn EventSink,
) -> Result<(), String> {
    let lost = || Err("the original changes picture shape partway and the output does not".into());
    let shapes = |all: &[Picture]| distinct(all.iter().map(|p| shape(p.0, p.1, p.2)));
    let meter = Meter::new(check, sink, "Checking the original's picture");
    let had = pictures(check, check.source, control, meter).await?;
    let (had_shapes, had_orders) = (shapes(&had), orders(&had));
    let had_curves = curves(&had);
    let had_gamuts = gamuts(&had);
    let regraded = had_gamuts.iter().any(|g| g.len() > 1);
    if had_shapes.len() > 1 || !had_orders.is_empty() || had_curves.len() > 1 || regraded {
        let meter = Meter::new(check, sink, "Checking the new file's picture");
        let has = pictures(check, check.output, control, meter).await?;
        let has_orders = orders(&has);
        // A source of both orders is written as one, so there it is only
        // required that the output is still interlaced.
        let lacks = match had_orders[..] {
            [_, _, ..] => has_orders.is_empty(),
            _ => had_orders.iter().any(|o| !has_orders.contains(o)),
        };
        if !check.may_lose_fields && lacks {
            return Err("the output loses the interlacing or its field order".into());
        }
        if had_curves.len() > 1 && (one_curve || curves(&has) != had_curves) {
            return Err("the original changes HDR curve partway and the output does not".into());
        }
        // After a tonemap the output states BT.709 throughout, which says
        // nothing of how each part was read.
        if regraded && (check.tonemapped || gamuts(&has) != had_gamuts) {
            return Err(
                "the original changes colour gamut or matrix partway and the output does not"
                    .into(),
            );
        }
        let has_shapes = shapes(&has);
        let alike = |has: &[f64]| covers(&had_shapes, has) && covers(has, &had_shapes);
        if had_shapes.len() > 1 && !alike(&has_shapes) {
            // A quarter turn may have been made into pixels.
            let turned = crate::probe::read_layout(check.source)
                .await
                .is_some_and(|layout| layout.orientation.swaps_axes());
            let upright: Vec<f64> = has_shapes.iter().map(|s| s.recip()).collect();
            if !(turned && alike(&upright)) {
                return lost();
            }
        }
    }
    // These containers state one aspect over whatever the bitstream says.
    let overrides = ["mp4", "matroska"]
        .iter()
        .any(|f| source.format.contains(f));
    let restates = source
        .kind("video")
        .next()
        .is_some_and(|s| matches!(s.codec.as_str(), "h264" | "mpeg2video"));
    if overrides && restates {
        let meter = Meter::new(check, sink, "Checking the original's pixel shape");
        let had = coded_shapes(check, check.source, control, meter).await?;
        if had.len() > 1 {
            let meter = Meter::new(check, sink, "Checking the new file's pixel shape");
            let has = coded_shapes(check, check.output, control, meter).await?;
            if !covers(&had, &has) {
                return lost();
            }
        }
    }
    Ok(())
}

/// What an audio track decodes to: each sample rate, and the seconds of sound.
#[derive(Debug, Default, Clone)]
struct Sound {
    rates: Vec<u32>,
    /// Each rate the AAC is coded at: half the decoded rate for HE-AAC, whose
    /// frames hold twice the samples.
    coded: Vec<u32>,
    secs: f64,
}

/// What audio track `n` of `path` decodes to.
async fn sample_rates(
    check: &Check<'_>,
    path: &Path,
    n: usize,
    control: &dyn BatchControl,
    mut meter: Meter<'_>,
) -> Result<Sound, String> {
    let mut cmd = crate::ffmpeg::ffmpeg_command();
    cmd.args(["-v", "info", "-nostdin", "-nostats", "-progress", "pipe:1"]);
    if check.threads > 0 {
        cmd.args(["-threads", &check.threads.to_string()]);
    }
    cmd.args(crate::late_tracks::input_args(path));
    cmd.arg("-i")
        .arg(path)
        .args(["-map", &format!("0:a:{n}"), "-af", "ashowinfo"])
        .args(["-f", "null", "-"]);
    below_normal(&mut cmd, check.low_priority);
    // ffprobe gives no rate for a frame; this filter logs it.
    let note = |found: &mut Sound, line: &str| {
        if !line.starts_with("[Parsed_ashowinfo") {
            return;
        }
        let value = |key| {
            let mut words = line.split_whitespace();
            words.find_map(|w| w.strip_prefix(key)?.parse::<u32>().ok())
        };
        let Some(rate) = value("rate:").filter(|r| *r > 0) else {
            return;
        };
        if !found.rates.contains(&rate) {
            found.rates.push(rate);
        }
        let samples = value("nb_samples:").unwrap_or(0);
        let coded = if samples >= 1920 { rate / 2 } else { rate };
        if !found.coded.contains(&coded) {
            found.coded.push(coded);
        }
        found.secs += f64::from(samples) / f64::from(rate);
    };
    let each = |line: &str| meter.progress(line);
    let (status, found) =
        watch(cmd, Stdio::null(), check.low_priority, control, each, note).await?;
    if !status.success() {
        return Err(format!("the check could not run: {status}"));
    }
    Ok(found)
}

/// Each sample rate audio track `n` of `path` decodes to, read once.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn audio_rates(
    path: &Path,
    n: usize,
    threads: u32,
    low_priority: bool,
    duration_secs: f64,
    step: &str,
    control: &dyn BatchControl,
    sink: &dyn EventSink,
) -> Result<Vec<u32>, String> {
    let check = reading(path, threads, low_priority, duration_secs);
    let read =
        async { sample_rates(&check, path, n, control, Meter::new(&check, sink, step)).await };
    let found = once(path, format!("rates {n}"), control, read).await?;
    Ok(found.rates)
}

/// A check of a file on its own, for what is read ahead of an encode.
fn reading(path: &Path, threads: u32, low_priority: bool, duration_secs: f64) -> Check<'_> {
    Check {
        source: path,
        output: path,
        threads,
        low_priority,
        webp: None,
        tonemapped: false,
        may_lose_fields: false,
        shows_hidden: false,
        encoded_video: false,
        keeps_times: false,
        rebuilt: false,
        encoded_audio: &[],
        duration_secs,
    }
}

/// `Err` when a track of AAC changes sample rate partway and its copy does not,
/// or its encode holds less sound. The copy keeps every packet but states one
/// rate over them all, and between close rates such as 48 and 44.1 kHz it
/// decodes without an error.
async fn same_sample_rates(
    check: &Check<'_>,
    source: &Scan,
    output: &Scan,
    control: &dyn BatchControl,
    sink: &dyn EventSink,
) -> Result<(), String> {
    // A track left out shifts the numbers of those after it in the output.
    let tracks = source.sound().zip(output.sound());
    for ((n, a), (m, b)) in tracks {
        let copied = !check.encoded_audio.contains(&n);
        if !a.codec.starts_with("aac") || copied && a.codec != b.codec {
            continue;
        }
        let meter = Meter::new(check, sink, "Checking the original's sample rate");
        let read = sample_rates(check, check.source, n, control, meter);
        let had = once(check.source, format!("rates {n}"), control, read).await?;
        // MPEG transport and program streams.
        if matches!(source.format.as_str(), "mpegts" | "mpeg") && had.coded.len() > 1 {
            return Err("AAC sound changes sample rate partway".into());
        }
        if had.rates.len() < 2 {
            continue;
        }
        let meter = Meter::new(check, sink, "Checking the new file's sample rate");
        let has = sample_rates(check, check.output, m, control, meter).await?;
        if copied && had.rates.iter().any(|r| !has.rates.contains(r)) {
            return Err("the original changes sample rate partway and the output does not".into());
        }
        if !copied && has.secs + TOLERANCE_SECS < had.secs {
            return Err(format!(
                "sound is {:.1} s long (original {:.1} s)",
                has.secs, had.secs
            ));
        }
    }
    Ok(())
}

/// `Err` when the output's picture or sound does not decode. A file can hold
/// every packet and still be unreadable, as copied AAC is after its channel
/// layout changes. Returns how many pictures it decodes to.
async fn output_decodes(
    check: &Check<'_>,
    control: &dyn BatchControl,
    sink: &dyn EventSink,
) -> Result<u64, String> {
    let mut meter = Meter::new(check, sink, "Decoding the new file");
    let mut cmd = crate::ffmpeg::ffmpeg_command();
    cmd.args(["-v", "error", "-nostdin", "-nostats", "-progress", "pipe:1"]);
    if check.threads > 0 {
        cmd.args(["-threads", &check.threads.to_string()]);
    }
    cmd.arg("-i")
        .arg(check.output)
        .args(["-map", "0:V", "-map", "0:a?", "-f", "null", "-"]);
    below_normal(&mut cmd, check.low_priority);
    let mut pictures = 0;
    let each = |line: &str| {
        pictures = count(line).unwrap_or(pictures);
        meter.progress(line);
    };
    let (status, error) = watch(
        cmd,
        Stdio::null(),
        check.low_priority,
        control,
        each,
        first_error,
    )
    .await?;
    match error {
        Some(error) => Err(format!("the new file does not decode: {error}")),
        None if !status.success() => Err(format!("the check could not run: {status}")),
        None => Ok(pictures),
    }
}

/// `work`, given up on after `limit`. Time the batch is paused does not count:
/// `work`'s process is suspended for it.
pub(crate) async fn within_unpaused<T>(
    limit: Duration,
    control: &dyn BatchControl,
    work: impl std::future::Future<Output = T>,
) -> Option<T> {
    const TICK: Duration = Duration::from_millis(200);
    tokio::pin!(work);
    let mut left = limit;
    while !left.is_zero() {
        tokio::select! {
            output = &mut work => return Some(output),
            _ = tokio::time::sleep(TICK) => {
                if !control.is_paused() {
                    left = left.saturating_sub(TICK);
                }
            }
        }
    }
    None
}

/// A pixel aspect on a line of `size_probe`'s output; one not given is square.
fn aspect(line: &str) -> (u32, u32) {
    let given = line.split(',').nth(2).and_then(|a| a.split_once(':'));
    given
        .and_then(|(x, y)| Some((x.parse().ok()?, y.trim().parse().ok()?)))
        .filter(|&(x, y)| x > 0 && y > 0)
        .unwrap_or((1, 1))
}

/// `Err` unless the output's picture is the size and shape of the source's. A
/// quarter turn may have been made into pixels, and animations are padded to
/// even.
async fn same_picture_size(
    source: &Path,
    output: &Path,
    animation: bool,
    past_hidden: bool,
    control: &dyn BatchControl,
) -> Result<(), String> {
    let unreadable = || "the check could not run: no picture could be decoded".to_string();
    let first = |path| async move {
        let mut found = None;
        for how in [FIRST, PAST_HIDDEN]
            .iter()
            .take(1 + usize::from(past_hidden))
        {
            let read = run(size_probe(path, *how), false, control, |line| {
                found = found.or_else(|| size(line).map(|(w, h)| (w, h, aspect(line))));
            });
            let read = within_unpaused(FIRST_PICTURE_LIMIT, control, read);
            read.await.ok_or_else(unreadable)??;
            if found.is_some() {
                break;
            }
        }
        found.ok_or_else(unreadable)
    };
    let (w, h, had_aspect) = first(source).await?;
    let (ow, oh, has_aspect) = first(output).await?;
    let turned = crate::probe::read_layout(source)
        .await
        .is_some_and(|layout| layout.orientation.swaps_axes());
    // 4:2:2 pads an odd width and not an odd height.
    let side = |out: u32, had: u32| out == had || animation && out == had.next_multiple_of(2);
    let fits = |w: u32, h: u32| side(ow, w) && side(oh, h);
    if !(fits(w, h) || turned && fits(h, w)) {
        return Err(format!(
            "the output's picture is {ow}x{oh} and the original's is {w}x{h}"
        ));
    }
    // An animation's padding moves its shape.
    let (had, has) = (shape(w, h, had_aspect), shape(ow, oh, has_aspect));
    if animation || same_shape(had, has) || turned && same_shape(had, has.recip()) {
        Ok(())
    } else {
        Err("the new file's pixel shape differs from the original's".into())
    }
}

/// Why the output's picture is the wrong size, for an output that leaves its
/// source in place. A picture that cannot be read says nothing here.
pub(crate) async fn wrong_picture_size(
    source: &Path,
    output: &Path,
    animation: bool,
    control: &dyn BatchControl,
) -> Option<String> {
    let why = same_picture_size(source, output, animation, true, control).await;
    why.err()
        .filter(|why| why.starts_with("the output's picture"))
}

/// `Err` when a sound track of the source lists no packet. A transport stream
/// can announce a track and never fill it, but ffprobe lists none for a
/// scrambled one either.
fn every_sound_track_has_data(source: &Scan) -> Result<(), String> {
    let mut tracks = source.kind("audio").enumerate();
    match tracks.find(|(_, s)| !s.packets) {
        Some((n, _)) => Err(format!(
            "audio {n} has no data that can be read (it is empty or scrambled)"
        )),
        None => Ok(()),
    }
}

/// `Err` when the output has fewer tracks than the whole of the source.
fn every_track(all: crate::late_tracks::Counts, output: &Scan) -> Result<(), String> {
    let [video, audio, subtitle] = all;
    for (kind, had) in [("video", video), ("audio", audio), ("subtitle", subtitle)] {
        holds(output, kind, had)?;
    }
    Ok(())
}

/// `Err` when the output has fewer than `had` tracks of `kind`. A sound track
/// has to hold something to count.
fn holds(output: &Scan, kind: &str, had: usize) -> Result<(), String> {
    let has = match kind {
        "audio" => output.sound().count(),
        _ => output.kind(kind).count(),
    };
    if has < had {
        return Err(format!("the output has {has} of {had} {kind} tracks"));
    }
    Ok(())
}

/// `Err` when a track is missing or short. A copy carries the packets an MP4
/// marks as hidden and an encode drops them, so the source is measured from
/// the first packet the output takes.
fn compare(
    source: &Scan,
    output: &Scan,
    encoded_video: bool,
    encoded_audio: &[usize],
) -> Result<(), String> {
    holds(output, "video", source.kind("video").count())?;
    holds(output, "audio", source.sound().count())?;
    holds(output, "subtitle", source.kind("subtitle").count())?;
    let video = source.kind("video").zip(output.kind("video"));
    let video = video.map(|(a, b)| ("video", a, b, encoded_video));
    let sound = source.sound().zip(output.sound());
    let sound = sound.map(|((n, a), (_, b))| ("audio", a, b, encoded_audio.contains(&n)));
    let taken = |s: &Stream, encoded| if encoded { s.first_shown } else { s.first };
    let pictures = source.kind("video").map(|s| taken(s, encoded_video));
    let sounds = source.kind("audio").enumerate();
    let sounds = sounds.map(|(n, s)| taken(s, encoded_audio.contains(&n)));
    let start = source.start_of_film(pictures.chain(sounds));
    for (kind, a, b, encoded) in video.chain(sound) {
        let end = if encoded { a.end_shown } else { a.end };
        let wanted = a.first.map_or(0.0, |_| end - start);
        reaches(&format!("output {kind}"), output.length(b), wanted)?;
    }
    Ok(())
}

/// How far an MPEG clock may run on between two pictures. A longer wait may be a hole
/// in the recording or a clock that skipped: ffmpeg closes it up.
const LONGEST_WAIT_SECS: f64 = 10.0;

/// Pictures each jump of the clock may cost: a constant frame rate drops one
/// that lands on another's time.
const PICTURES_PER_JUMP: u64 = 2;

/// The picture count on a line of ffmpeg's `-progress` output.
fn count(line: &str) -> Option<u64> {
    line.strip_prefix("frame=")?.trim().parse().ok()
}

/// `Err` when the source decodes to more pictures than the output does: its
/// length and gaps do not show a few lost here and there.
fn same_picture_count(jumps: usize, had: u64, has: u64) -> Result<(), String> {
    if has + jumps as u64 * PICTURES_PER_JUMP < had {
        return Err(format!("video has {has} pictures (original {had})"));
    }
    Ok(())
}

/// An MPEG-4 packet this small is a picture marked not coded, as AVI from Xvid
/// holds for a still scene: it says to show the one before, and a decoder gives
/// none for it.
const NOT_CODED_BYTES: u64 = 8;

/// Seconds a picture may run longer or shorter than the source's.
const SPAN_TOLERANCE_SECS: f64 = 0.5;

/// Seconds its longest gap may differ.
const GAP_TOLERANCE_SECS: f64 = 0.1;

/// Seconds more where parts of a recording are joined: sound that runs on past
/// the picture of its part.
const JOIN_SECS: f64 = 0.2;

/// How long the pictures play and the longest wait from one to the next.
#[derive(Debug, Default)]
struct Timing {
    /// From the first picture to the last. Where the clock jumps, the next
    /// picture may follow at once or as far off as the clock says.
    least: f64,
    most: f64,
    /// How long the last picture stays.
    last: f64,
    wait: f64,
    jumps: usize,
}

/// Whether the clock jumps between two packets, for a container whose clock
/// may run on `longest` seconds.
fn jumped(a: &Packet, b: &Packet, longest: Option<f64>) -> bool {
    longest.is_some_and(|longest| b.clock < a.clock || b.clock > a.clock + longest)
}

/// Slots a picture may come ahead of its turn before ffmpeg drops one. A lone
/// repeated timestamp is one slot.
const CROWDED_SLOTS: f64 = 1.05;

/// Whether ffmpeg, placing pictures on a grid of `rate` slots a second, finds
/// too many for the slots and drops some.
fn crowded(packets: &[Packet], rate: f64, jumps: Option<f64>) -> bool {
    let mut stretches = packets.chunk_by(|a, b| !jumped(a, b, jumps));
    stretches.any(|stretch| {
        let mut times: Vec<f64> = stretch.iter().map(|p| p.at).collect();
        times.sort_by(f64::total_cmp);
        let mut turn = 0.0;
        times.iter().any(|at| {
            let slot = (at - times[0]) * rate;
            if slot - turn <= -CROWDED_SLOTS {
                return true;
            }
            if slot - turn > 0.6 {
                turn = slot.round();
            }
            turn += 1.0;
            false
        })
    })
}

/// The pictures an encode is given to time.
pub(crate) struct Pictures {
    shown: Vec<Packet>,
    jumps: Option<f64>,
}

impl Pictures {
    /// Whether an encode on a grid of `rate` pictures a second drops some.
    pub(crate) fn crowd(&self, rate: f64) -> bool {
        crowded(&self.shown, rate, self.jumps)
    }
}

/// The pictures of `path`, read from its packets. `None` for interlaced video,
/// which lists a packet for each field, and where there is nothing to crowd.
pub(crate) async fn encode_pictures(
    path: &Path,
    threads: u32,
    low_priority: bool,
    duration_secs: f64,
    step: &str,
    control: &dyn BatchControl,
    sink: &dyn EventSink,
) -> Result<Option<Pictures>, String> {
    let check = reading(path, threads, low_priority, duration_secs);
    let source = scan(path, control, Meter::new(&check, sink, step)).await?;
    let Some(video) = source.kind("video").next().filter(|v| !v.interlaced) else {
        return Ok(None);
    };
    // What an encode gets no picture from: hidden packets, those before
    // the first keyframe, and ones marked not coded.
    let first = video.timed.iter().position(|p| p.keyframe).unwrap_or(0);
    let shown: Vec<Packet> = video.timed[first..]
        .iter()
        .filter(|p| !(p.hidden || video.codec == "mpeg4" && p.size <= NOT_CODED_BYTES))
        .copied()
        .collect();
    Ok((shown.len() > 1).then(|| Pictures {
        shown,
        jumps: source.clock_jumps(),
    }))
}

fn timing(packets: &[Packet], jumps: Option<f64>) -> Timing {
    let mut timing = Timing::default();
    let mut before: Option<Packet> = None;
    for stretch in packets.chunk_by(|a, b| !jumped(a, b, jumps)) {
        if let Some(a) = before {
            let step = (stretch[0].clock - a.clock).max(-1.0);
            timing.least += step.min(a.length);
            timing.most += step.max(a.length);
            timing.jumps += 1;
        }
        before = stretch.last().copied();
        let mut shown: Vec<&Packet> = stretch.iter().collect();
        shown.sort_by(|a, b| a.at.total_cmp(&b.at));
        if let (Some(first), Some(last)) = (shown.first(), shown.last()) {
            timing.least += last.at - first.at;
            timing.most += last.at - first.at;
            timing.last = last.length;
        }
        let waits = shown.windows(2).map(|w| w[1].at - w[0].at);
        timing.wait = waits.fold(timing.wait, f64::max);
    }
    timing
}

/// `Err` when the output's pictures are spread over more than the `secs` an
/// animation ffmpeg cannot read plays for.
fn runs_no_longer(output: &Scan, secs: f64) -> Result<(), String> {
    for stream in output.kind("video") {
        let span = timing(&stream.timed, None).most;
        if span > secs + SPAN_TOLERANCE_SECS {
            return Err(format!("video is {span:.1} s long (original {secs:.1} s)"));
        }
    }
    Ok(())
}

/// `Err` when a picture of the output runs longer or shorter than the source's,
/// or its longest gap differs: the file plays without an error when ffmpeg has
/// moved its timestamps.
fn same_timings(
    source: &Scan,
    output: &Scan,
    encoded_video: bool,
    encoded_audio: &[usize],
) -> Result<(), String> {
    // An encode drops the packets an MP4 marks as hidden.
    let taken = |s: &Stream, encoded| if encoded { s.first_shown } else { s.first };
    let pictures = source.kind("video").map(|s| taken(s, encoded_video));
    let sounds = source.kind("audio").enumerate();
    let sounds = sounds.map(|(n, s)| taken(s, encoded_audio.contains(&n)));
    let start = source.start_of_film(pictures.chain(sounds));
    let firsts = output.kind("video").chain(output.kind("audio"));
    let made_start = output.start_of_film(firsts.map(|s| s.first));
    for (had, has) in source.kind("video").zip(output.kind("video")) {
        // A constant frame rate repeats a late first picture back to the start
        // of the film.
        let late = |from: Option<f64>, start| from.map_or(0.0, |from| from - start);
        let filled = late(taken(had, encoded_video), start) - late(has.first, made_start);
        same_timing(source, had, has, encoded_video, filled.max(0.0))?;
    }
    Ok(())
}

fn same_timing(
    source: &Scan,
    had: &Stream,
    has: &Stream,
    encoded: bool,
    filled: f64,
) -> Result<(), String> {
    if !had.packets {
        return Ok(());
    }
    let taken: Vec<Packet> = had
        .timed
        .iter()
        .filter(|p| !(encoded && p.hidden))
        .copied()
        .collect();
    if taken.is_empty() || has.timed.is_empty() {
        return Err("video not checked (pictures have no timestamps)".into());
    }
    // A recording that starts mid-picture loses what comes before its first
    // keyframe.
    let keyed = taken.iter().position(|p| p.keyframe).unwrap_or(0);
    let all = timing(&taken, source.clock_jumps());
    let mut least = timing(&taken[keyed..], source.clock_jumps());
    // An encode of a not-coded picture has a gap where it was, and shows the
    // last picture at the very end.
    let mut longest = all.wait;
    if encoded && had.codec == "mpeg4" {
        let is_coded = |p: &&Packet| p.size > NOT_CODED_BYTES;
        let coded: Vec<Packet> = taken[keyed..].iter().filter(is_coded).copied().collect();
        let end = |packets: &[Packet]| packets.iter().map(|p| p.at).fold(f64::MIN, f64::max);
        let still = end(&taken) - end(&coded);
        let coded = timing(&coded, source.clock_jumps());
        longest = longest.max(coded.wait).max(still);
        least.least = least.least.min(coded.least);
    }
    let made = timing(&has.timed, None);
    if made.most > all.most + all.last + filled + SPAN_TOLERANCE_SECS
        || made.most + SPAN_TOLERANCE_SECS < least.least
    {
        return Err(format!(
            "video is {:.1} s long (original {:.1} s)",
            made.most, all.most
        ));
    }
    let joined = if all.jumps > 0 { JOIN_SECS } else { 0.0 };
    let gap = GAP_TOLERANCE_SECS + joined;
    // A constant frame rate fills a hole with repeats of the picture before it,
    // which adds pictures.
    let squeezed = has.timed.len() <= taken.len() && made.wait + gap < least.wait;
    if made.wait > longest + gap || squeezed {
        return Err(format!(
            "longest gap between pictures is {:.2} s (original {:.2} s)",
            made.wait, all.wait
        ));
    }
    Ok(())
}

/// Every packet and header of `path`, without decoding.
async fn scan(
    path: &Path,
    control: &dyn BatchControl,
    mut meter: Meter<'_>,
) -> Result<Scan, String> {
    let mut cmd = crate::ffmpeg::ffprobe_command();
    cmd.args(["-v", "error", "-of", "compact", "-show_entries"])
        .arg(
            "format=format_name,duration,start_time:stream=index,codec_name,codec_type,duration,start_time\
             ,field_order:stream_tags=DURATION:stream_disposition=attached_pic\
             :packet=stream_index,pts_time,dts_time,duration_time,size,flags",
        )
        .args(crate::late_tracks::input_args(path))
        .arg(path);
    let mut scan = Scan::default();
    scan.error = run(cmd, false, control, |line| {
        if let Some(secs) = field(line, "pts_time").and_then(seconds) {
            meter.at(secs);
        }
        scan.read(line);
    })
    .await?;
    // Packets came first, so tracks are in the order of their first packet;
    // ffmpeg numbers them by index, and pairs are made by that number.
    scan.streams.sort_by_key(|s| s.index);
    if scan.kind("video").next().is_none() {
        return Err(format!(
            "the check could not run: no video found in {}",
            path.display()
        ));
    }
    Ok(scan)
}

/// Subtitles made of pictures. Every other kind is text.
pub(crate) const BITMAP_SUBTITLES: [&str; 4] =
    ["hdmv_pgs_subtitle", "dvd_subtitle", "dvb_subtitle", "xsub"];

/// The source's text subtitle tracks that the output holds in another format,
/// or in MP4's timed text, which is always written anew, each as its number among the subtitle tracks of the source and the output.
fn converted_text_subtitles(source: &Scan, output: &Scan) -> Vec<(usize, usize)> {
    let bitmap = |s: &Stream| BITMAP_SUBTITLES.contains(&s.codec.as_str());
    // Picture subtitles left out of the output take no place there.
    let left_out = !output.subtitles().into_iter().any(bitmap);
    source
        .subtitles()
        .into_iter()
        .enumerate()
        .filter(|(_, a)| !(left_out && bitmap(a)))
        .zip(output.subtitles().into_iter().enumerate())
        .filter(|((_, a), (_, b))| (a.codec != b.codec || b.codec == "mov_text") && !bitmap(a))
        .map(|((n, _), (m, _))| (n, m))
        .collect()
}

/// Seconds a picture may be off in an encode that keeps every time: Matroska
/// rounds to a millisecond, at the first picture and at this one.
const TIME_TOLERANCE_SECS: f64 = 0.002;

/// `Err` when a picture of the output is not shown when the source's is, each
/// counted from the first. A length and a longest gap stay as they were when
/// pictures move by less than a gap, or change places with their times. A
/// `rebuilt` output is allowed what its rebuild was.
fn same_times(mut had: Vec<f64>, mut has: Vec<f64>, rebuilt: bool) -> Result<(), String> {
    let tolerance = if rebuilt {
        crate::hevc_utils::TIMING_TOLERANCE
    } else {
        TIME_TOLERANCE_SECS
    };
    if had.len() != has.len() {
        let (has, had) = (has.len(), had.len());
        return Err(format!("video has {has} pictures (original {had})"));
    }
    had.sort_by(f64::total_cmp);
    has.sort_by(f64::total_cmp);
    let (Some(&from), Some(&made_from)) = (had.first(), has.first()) else {
        return Ok(());
    };
    let pairs = had.iter().zip(&has);
    let pairs = pairs.map(|(had, has)| (had - from, has - made_from));
    let furthest = pairs.max_by(|a, b| (a.0 - a.1).abs().total_cmp(&(b.0 - b.1).abs()));
    match furthest {
        Some((had, has)) if (had - has).abs() > tolerance => Err(format!(
            "a picture is shown at {has:.3} s (original {had:.3} s)"
        )),
        _ => Ok(()),
    }
}

/// The time of the picture on a line of ffmpeg's `framecrc` output, whose
/// header gives the length of a tick.
fn framecrc_time(line: &str, tick: &mut f64) -> Option<f64> {
    if let Some((num, den)) = line.strip_prefix("#tb 0: ").and_then(|t| t.split_once('/')) {
        *tick = num.parse::<f64>().ok()? / den.parse::<f64>().ok()?;
        return None;
    }
    let ticks = line.strip_prefix("0,")?.split(',').nth(1)?;
    Some(ticks.trim().parse::<f64>().ok()? * *tick)
}

/// Decode the whole source and throw the result away. Gives the number of its
/// pictures and, for an encode that keeps their times, when ffmpeg shows each.
async fn decode(
    check: &Check<'_>,
    source: &Scan,
    output: &Scan,
    control: &dyn BatchControl,
    sink: &dyn EventSink,
) -> Result<(u64, Vec<f64>), String> {
    let mut cmd = crate::ffmpeg::ffmpeg_command();
    cmd.args(["-v", "error", "-nostdin", "-nostats"]);
    // The list of picture times has the pipe to itself.
    if !check.keeps_times {
        cmd.args(["-progress", "pipe:1"]);
    }
    if check.threads > 0 {
        cmd.args(["-threads", &check.threads.to_string()]);
    }
    cmd.args(crate::late_tracks::input_args(check.source));
    cmd.arg("-i").arg(check.source).args([
        "-map", "0:V?", "-map", "0:a?", "-map", "0:s?", "-c:s", "copy",
    ]);
    // Text that was converted for the output is decoded here too: a line
    // ffmpeg cannot read is left out of the output without failing it.
    for (n, _) in converted_text_subtitles(source, output) {
        cmd.args([format!("-c:s:{n}"), "ass".to_string()]);
    }
    cmd.args(["-f", "null", "-"]);
    if check.keeps_times {
        // ffmpeg before 5.1 has no `-fps_mode`.
        let major = crate::encoder::ffmpeg_major().await;
        let mode = if major.is_some_and(|m| m < 6) {
            "-vsync"
        } else {
            "-fps_mode"
        };
        cmd.args(["-map", "0:V:0", mode, "passthrough", "-enc_time_base:v"]);
        cmd.args([
            "1/90000",
            "-c:v",
            "wrapped_avframe",
            "-f",
            "framecrc",
            "pipe:1",
        ]);
    }
    below_normal(&mut cmd, check.low_priority);
    let mut meter = Meter::new(check, sink, "Checking the original");
    let mut pictures = 0;
    let mut times = Vec::new();
    let mut tick = 0.0;
    let error = run(cmd, check.low_priority, control, |line| {
        if !check.keeps_times {
            pictures = count(line).unwrap_or(pictures);
            meter.progress(line);
        } else if let Some(at) = framecrc_time(line, &mut tick) {
            times.push(at);
            meter.at(at);
        }
    })
    .await?;
    if check.keeps_times {
        pictures = times.len() as u64;
    }
    match error {
        Some(error) => Err(format!("read errors in the original: {error}")),
        None => Ok((pictures, times)),
    }
}

/// Lower `cmd`'s priority on Windows. `run` does it elsewhere.
fn below_normal(cmd: &mut tokio::process::Command, low_priority: bool) {
    #[cfg(windows)]
    if low_priority {
        // BELOW_NORMAL_PRIORITY_CLASS | CREATE_NO_WINDOW
        cmd.creation_flags(0x0000_4000 | 0x0800_0000);
    }
    #[cfg(not(windows))]
    let _ = (cmd, low_priority);
}

/// An error line without ffmpeg's "[component @ 0x...]" prefix. `None` for
/// lines that say nothing about the input.
fn input_error(line: &str) -> Option<String> {
    let line = line.trim();
    // The discarding muxer complains of timestamps it was handed.
    if line.is_empty() || line.starts_with("[null @") || line.starts_with("Last message") {
        return None;
    }
    let text = match line.strip_prefix('[').and_then(|l| l.split_once("] ")) {
        Some((_, rest)) => rest,
        None => line,
    };
    Some(text.to_string())
}

/// Keeps the first line of stderr that reports an error.
fn first_error(first: &mut Option<String>, line: &str) {
    if first.is_none() {
        *first = input_error(line);
    }
}

/// Run `cmd`, handing each line of stdout to `each`. Returns the first error
/// it reports, or an `Err` when it could not finish.
pub(crate) async fn run(
    cmd: tokio::process::Command,
    low_priority: bool,
    control: &dyn BatchControl,
    each: impl FnMut(&str),
) -> Result<Option<String>, String> {
    run_fed(cmd, Stdio::null(), low_priority, control, each).await
}

/// `run`, with `input` as the tool's stdin.
async fn run_fed(
    cmd: tokio::process::Command,
    input: Stdio,
    low_priority: bool,
    control: &dyn BatchControl,
    each: impl FnMut(&str),
) -> Result<Option<String>, String> {
    let (status, first) = watch(cmd, input, low_priority, control, each, first_error).await?;
    match (status.success(), first) {
        (true, first) => Ok(first),
        (false, Some(first)) => Err(format!("read errors in the original: {first}")),
        (false, None) => Err(format!("the check could not run: {status}")),
    }
}

/// Run `cmd` to its end, handing each line of stdout to `each` and gathering
/// from stderr what `note` keeps. Stops when the batch is cancelled.
async fn watch<S: Default + Send + 'static>(
    mut cmd: tokio::process::Command,
    input: Stdio,
    low_priority: bool,
    control: &dyn BatchControl,
    mut each: impl FnMut(&str),
    note: fn(&mut S, &str),
) -> Result<(std::process::ExitStatus, S), String> {
    let mut child = cmd
        .kill_on_drop(true)
        .stdin(input)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(could_not_run)?;
    #[cfg(unix)]
    if let (true, Some(pid)) = (low_priority, child.id()) {
        let _ = std::process::Command::new("renice")
            .args(["-n", "10", "-p", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(unix))]
    let _ = low_priority;
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err("the check could not run: no output pipes".into());
    };
    // Drained as it arrives, so a damaged file cannot fill the pipe and stall.
    let errors = tokio::spawn(async move {
        let mut lines = BufReader::new(stderr).split(b'\n');
        let mut noted = S::default();
        while let Ok(Some(line)) = lines.next_segment().await {
            note(&mut noted, &String::from_utf8_lossy(&line));
        }
        noted
    });
    let mut lines = BufReader::new(stdout).split(b'\n');
    loop {
        if control.should_cancel_current() || control.should_cancel_all() {
            let _ = child.kill().await;
            return Err("the check was cancelled".into());
        }
        crate::suspend::while_paused(child.id(), control).await;
        tokio::select! {
            line = lines.next_segment() => match line.map_err(could_not_run)? {
                Some(line) => each(String::from_utf8_lossy(&line).trim_end()),
                None => break,
            },
            _ = tokio::time::sleep(Duration::from_millis(200)) => {}
        }
    }
    let status = child.wait().await.map_err(could_not_run)?;
    Ok((status, errors.await.unwrap_or_default()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scan(lines: &[&str]) -> Scan {
        let mut scan = Scan::default();
        lines.iter().for_each(|l| scan.read(l));
        scan
    }

    /// A repeated timestamp or a little jitter costs no picture; a burst at
    /// twice the grid's rate does.
    #[test]
    fn only_pictures_too_close_for_the_grid_count_as_crowded() {
        let packets = |times: &[f64]| -> Vec<Packet> {
            times
                .iter()
                .map(|&at| Packet {
                    at,
                    clock: at,
                    length: 0.04,
                    keyframe: true,
                    hidden: false,
                    size: 100,
                })
                .collect()
        };
        assert!(!crowded(
            &packets(&[0.0, 0.04, 0.08, 0.08, 0.12]),
            25.0,
            None
        ));
        assert!(!crowded(
            &packets(&[0.0, 0.037, 0.083, 0.117, 0.163]),
            25.0,
            None
        ));
        let burst: Vec<f64> = (0..8).map(|n| f64::from(n) * 0.02).collect();
        assert!(crowded(&packets(&burst), 25.0, None));
    }

    /// Times are counted from the first picture and listed in any order;
    /// Matroska's rounding is within the tolerance.
    #[test]
    fn picture_times_match_from_the_first_picture() {
        let had = vec![5.0, 5.0167, 5.0333, 5.05];
        assert_eq!(
            same_times(had.clone(), vec![0.0, 0.034, 0.017, 0.051], false),
            Ok(())
        );
        let moved = Err("a picture is shown at 0.033 s (original 0.017 s)".into());
        assert_eq!(
            same_times(had.clone(), vec![0.0, 0.033, 0.033, 0.05], false),
            moved
        );
        let more = Err("video has 5 pictures (original 4)".into());
        let has = vec![0.0, 0.017, 0.033, 0.05, 0.067];
        assert_eq!(same_times(had, has, false), more);
    }

    #[test]
    fn a_rebuilt_output_is_allowed_what_its_rebuild_was() {
        let had = vec![0.0, 0.05, 0.1];
        let off = |by: f64, rebuilt| same_times(had.clone(), vec![0.0, 0.05 + by, 0.1], rebuilt);
        assert!(off(0.0015, false).is_ok());
        assert!(off(0.012, false).is_err());
        assert!(off(0.012, true).is_ok());
        assert!(off(-0.019, true).is_ok());
        assert!(off(0.021, true).is_err());
    }

    /// A track that starts further in than the encode reads.
    #[test]
    fn a_track_left_out_of_the_output_keeps_the_original() {
        let output = scan(&[
            "stream|index=0|codec_type=video",
            "packet|stream_index=1|pts_time=0",
            "stream|index=1|codec_type=audio",
        ]);
        assert!(every_track([1, 1, 0], &output).is_ok());
        assert_eq!(
            every_track([1, 2, 0], &output),
            Err("the output has 1 of 2 audio tracks".into())
        );
    }

    #[tokio::test]
    async fn time_paused_does_not_count_towards_a_limit() {
        use std::sync::atomic::Ordering::SeqCst;
        let control = crate::test_helpers::CancellableBatchControl::new();
        let limit = Duration::from_millis(600);
        let work = || tokio::time::sleep(Duration::from_millis(1600));
        assert!(within_unpaused(limit, &control, work()).await.is_none());
        control.paused.store(true, SeqCst);
        assert!(within_unpaused(limit, &control, work()).await.is_some());
    }

    #[test]
    fn a_sound_track_with_no_packets_keeps_the_original() {
        let film = |second: &[&str]| {
            let mut lines = vec![
                "packet|stream_index=0|pts_time=0|duration_time=1",
                "packet|stream_index=1|pts_time=0|duration_time=1",
                "stream|index=0|codec_type=video",
                "stream|index=1|codec_type=audio",
                "stream|index=2|codec_type=audio",
            ];
            lines.extend(second);
            scan(&lines)
        };
        let why = every_sound_track_has_data(&film(&[])).unwrap_err();
        assert!(why.starts_with("audio 1 "), "{why}");
        // A packet without a time is still data.
        let untimed = film(&["packet|stream_index=2|pts_time=N/A|size=9"]);
        assert_eq!(every_sound_track_has_data(&untimed), Ok(()));
    }

    #[test]
    fn a_hidden_lead_in_is_not_wanted_of_an_encode_and_is_of_a_copy() {
        let film = |video: &str, sound: &str, seconds: f64| {
            let line = |stream: u8, at: f64, length: f64, flags: &str| {
                format!("packet|stream_index={stream}|pts_time={at}|duration_time={length}|flags={flags}")
            };
            let lines = [
                "stream|index=0|codec_type=video".to_string(),
                "stream|index=1|codec_type=audio".to_string(),
                line(0, -2.0, 1.0, video),
                line(1, -2.0, 1.0, sound),
                line(0, 0.0, seconds, "K_"),
                line(1, 0.0, seconds, "K_"),
            ];
            scan(&lines.iter().map(String::as_str).collect::<Vec<_>>())
        };
        let source = film("_D", "_D", 10.0);
        let shown = |seconds: f64| {
            scan(&[
                "stream|index=0|codec_type=video",
                "stream|index=1|codec_type=audio",
                &format!("packet|stream_index=0|pts_time=0|duration_time={seconds}"),
                &format!("packet|stream_index=1|pts_time=0|duration_time={seconds}"),
            ])
        };
        assert_eq!(compare(&source, &shown(10.0), true, &[0]), Ok(()));
        assert!(compare(&source, &shown(8.0), true, &[0]).is_err());
        assert!(compare(&source, &shown(10.0), false, &[]).is_err());
        // One copied track brings the lead-in with it.
        assert!(compare(&source, &shown(10.0), true, &[]).is_err());
    }

    #[test]
    fn a_text_tracks_filler_does_not_lengthen_the_picture() {
        // Film from 10 to 16 s, subtitles from zero.
        let source = scan(&[
            "packet|stream_index=0|pts_time=10.0|duration_time=6.0",
            "packet|stream_index=1|pts_time=0.0|duration_time=10.5|size=2",
            "stream|index=0|codec_type=video",
            "stream|index=1|codec_type=subtitle",
        ]);
        let output = |secs: f64| {
            scan(&[
                &format!("packet|stream_index=0|pts_time=0.0|duration_time={secs}"),
                "packet|stream_index=1|pts_time=0.5|duration_time=0.5",
                "stream|index=0|codec_type=video",
                "stream|index=1|codec_type=subtitle",
            ])
        };
        assert!(compare(&source, &output(6.0), false, &[]).is_ok());
        assert!(compare(&source, &output(4.0), false, &[]).is_err());
    }

    #[test]
    fn a_length_is_declared_from_zero_in_matroska_and_from_the_start_elsewhere() {
        let file = |format: &str| {
            scan(&[
                "packet|stream_index=0|pts_time=10.0|dts_time=10.0|duration_time=6.0",
                "stream|index=0|codec_type=video|duration=N/A",
                &format!("format|format_name={format}|duration=16.0"),
            ])
        };
        assert!(file("matroska,webm").reaches_declared_length().is_ok());
        // Ten seconds late and six long, so ten short of sixteen.
        assert!(file("mpegts").reaches_declared_length().is_err());
    }

    #[test]
    fn an_mp4_duration_that_counts_the_start_offset_is_not_a_length() {
        // As ffprobe 4.4 reads six seconds offset by ten.
        let file = |end: f64| {
            scan(&[
                &format!("packet|stream_index=0|pts_time=10.0|duration_time={}", end - 10.0),
                "stream|index=0|codec_type=video|start_time=10.000000|duration=6.000000",
                "format|format_name=mov,mp4,m4a,3gp,3g2,mj2|start_time=10.000000|duration=16.000000",
            ])
        };
        assert!(file(16.0).reaches_declared_length().is_ok());
        assert!(file(13.0).reaches_declared_length().is_err());
    }

    #[test]
    fn a_true_mp4_length_is_not_reduced() {
        // Audio at 10 to 16 s, video at 20 to 26 s but cut at 21.5: sixteen
        // seconds is the length, and also the start plus the longest track.
        let file = scan(&[
            "packet|stream_index=0|pts_time=20.0|duration_time=1.5",
            "packet|stream_index=1|pts_time=9.976|duration_time=6.024",
            "stream|index=0|codec_type=video|start_time=20.000000|duration=6.000000",
            "stream|index=1|codec_type=audio|start_time=9.976000|duration=6.024000",
            "format|format_name=mov,mp4,m4a,3gp,3g2,mj2|start_time=9.976000|duration=16.024000",
        ]);
        assert!(file.reaches_declared_length().is_err());
    }

    #[test]
    fn packets_with_error_correction_codes_are_204_bytes() {
        let mut head = vec![0u8; 7 + 204 * 8];
        head.iter_mut().skip(7).step_by(204).for_each(|b| *b = 0x47);
        assert_eq!(first_packet(&head), Some((7, 204)));
        assert_eq!(first_packet(&head[..100]), None);
    }

    #[test]
    fn cover_art_is_not_a_video_track() {
        let source = scan(&[
            "stream|index=0|codec_type=video",
            "stream|index=1|codec_type=video|disposition:attached_pic=1",
        ]);
        let kept = scan(&[
            "stream|index=0|codec_type=video",
            "stream|index=1|codec_type=video|disposition:attached_pic=1",
        ]);
        assert!(compare(&source, &kept, false, &[]).is_ok());
        let bare = scan(&["stream|index=0|codec_type=video"]);
        assert!(compare(&source, &bare, false, &[]).is_ok());
    }

    #[test]
    fn muxer_timestamp_lines_are_not_input_errors() {
        assert_eq!(input_error("[null @ 0x1] non monotonically"), None);
        assert_eq!(
            input_error("[matroska,webm @ 0x1] File ended prematurely").as_deref(),
            Some("File ended prematurely")
        );
    }

    const PICTURE: [&str; 3] = [
        "packet|stream_index=0|pts_time=0|duration_time=1|size=9",
        "stream|index=0|codec_type=video",
        "format|format_name=matroska",
    ];

    #[test]
    fn a_missing_subtitle_track_of_pictures_keeps_the_original() {
        let mut had = PICTURE.to_vec();
        had.push("stream|index=1|codec_name=hdmv_pgs_subtitle|codec_type=subtitle");
        let why = compare(&scan(&had), &scan(&PICTURE), false, &[]);
        assert_eq!(why, Err("the output has 0 of 1 subtitle tracks".into()));
    }

    #[test]
    fn covers_fonts_data_and_channels_may_be_left_behind() {
        let mut had = PICTURE.to_vec();
        had.extend([
            "stream|index=1|codec_type=audio|channels=8|sample_rate=96000",
            "stream|index=2|codec_type=attachment",
            "stream|index=3|codec_type=data",
            "packet|stream_index=3|pts_time=0|duration_time=1|size=9",
            "packet|stream_index=1|pts_time=0|duration_time=1|size=9",
        ]);
        let mut has = PICTURE.to_vec();
        has.extend([
            "stream|index=1|codec_type=audio|channels=2|sample_rate=48000",
            "packet|stream_index=1|pts_time=0|duration_time=1|size=9",
        ]);
        assert_eq!(compare(&scan(&had), &scan(&has), false, &[]), Ok(()));
    }

    #[test]
    fn a_picture_labelled_wrongly_for_hdr_keeps_the_original() {
        let with = |curve: &str| Label {
            transfer: (!curve.is_empty()).then(|| curve.to_string()),
            ..Label::default()
        };
        let check = |tonemapped, had: &str, has: &str| {
            label_kept(tonemapped, false, &with(had), &with(has)).is_ok()
        };
        for hdr in ["smpte2084", "arib-std-b67"] {
            assert!(check(false, hdr, hdr));
            assert!(check(true, hdr, "bt709"));
            assert!(check(true, hdr, ""));
            assert!(!check(false, hdr, "bt709"));
            assert!(!check(false, hdr, ""));
            assert!(!check(true, hdr, hdr));
            assert!(!check(false, "bt709", hdr));
            assert!(!check(false, "", hdr));
        }
        assert!(!check(false, "smpte2084", "arib-std-b67"));
        assert!(check(false, "bt709", ""));
        assert!(check(false, "bt2020-10", "bt709"));
    }

    #[test]
    fn a_player_is_not_given_an_hdr_header_the_original_lacks() {
        let headed = |header: &str| Label {
            transfer: Some("bt709".into()),
            header_transfer: Some(header.into()),
            ..Label::default()
        };
        let plain = headed("bt709");
        assert!(label_kept(false, false, &plain, &headed("smpte2084")).is_err());
        assert!(label_kept(true, false, &plain, &headed("smpte2084")).is_err());
        let disagreeing = headed("smpte2084");
        assert!(label_kept(false, false, &disagreeing, &headed("smpte2084")).is_ok());
        assert!(label_kept(true, false, &disagreeing, &headed("smpte2084")).is_err());
    }

    #[test]
    fn an_rgb_original_is_removed_only_for_the_matrix_chosen_for_it() {
        let had = Label {
            matrix: Some("gbr".into()),
            rgb: Some((1920, 1080)),
            ..Label::default()
        };
        let has = |matrix: Option<&str>| Label {
            matrix: matrix.map(Into::into),
            ..Label::default()
        };
        assert!(label_kept(false, true, &had, &has(Some("bt709"))).is_ok());
        for wrong in [None, Some("smpte170m")] {
            assert!(
                label_kept(false, true, &had, &has(wrong)).is_err(),
                "{wrong:?}"
            );
        }
        let relabelled = Label {
            false_rgb: true,
            ..has(Some("bt709"))
        };
        assert!(label_kept(false, true, &had, &relabelled).is_err());
    }

    #[test]
    fn a_gamut_or_matrix_is_not_renamed_or_lost() {
        let with = |primaries: &str, matrix: &str| Label {
            primaries: (!primaries.is_empty()).then(|| primaries.to_string()),
            matrix: (!matrix.is_empty()).then(|| matrix.to_string()),
            ..Label::default()
        };
        let kept = |had: (&str, &str), has: (&str, &str)| {
            label_kept(false, false, &with(had.0, had.1), &with(has.0, has.1)).is_ok()
        };
        assert!(kept(("bt709", "bt709"), ("", "")));
        assert!(kept(("", ""), ("bt2020", "bt2020nc")));
        assert!(!kept(("bt470bg", ""), ("smpte170m", "")));
        assert!(!kept(("smpte432", ""), ("bt2020", "")));
        assert!(!kept(("bt2020", ""), ("", "")));
        assert!(!kept(("", "ictcp"), ("", "bt2020nc")));
        assert!(!kept(("", "bt2020nc"), ("", "")));
        // A copy of RGB pictures stays labelled as RGB.
        assert!(kept(("", "gbr"), ("", "gbr")));
        assert!(!kept(("", "gbr"), ("", "bt709")));
    }

    #[test]
    fn the_same_shape_in_another_size_is_one_shape() {
        let wide = shape(1920, 1080, (1, 1));
        assert!(same_shape(wide, shape(1440, 1080, (4, 3))));
        assert!(same_shape(wide, shape(854, 480, (1, 1))));
        assert!(!same_shape(wide, shape(1440, 1080, (1, 1))));
        assert!(!same_shape(
            shape(720, 576, (16, 15)),
            shape(720, 576, (64, 45))
        ));
    }

    /// A file of the same size and time as the one read before is read again.
    #[tokio::test]
    async fn an_encodes_pictures_are_not_kept() {
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("v.mkv");
        let made = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-f", "lavfi", "-i"])
            .args(["testsrc2=s=64x64:d=1", "-c:v", "mpeg4"])
            .arg(&path)
            .status()
            .unwrap();
        assert!(made.success());
        let control = crate::test_helpers::NoopBatchControl;
        let sink = crate::test_helpers::NoopSink;
        let read = || encode_pictures(&path, 1, false, 1.0, "Reading", &control, &sink);
        assert!(read().await.unwrap().is_some());
        let before = std::fs::metadata(&path).unwrap();
        std::fs::write(&path, vec![0; before.len() as usize]).unwrap();
        let file = std::fs::File::options().write(true).open(&path).unwrap();
        file.set_modified(before.modified().unwrap()).unwrap();
        assert!(read().await.is_err());
    }

    #[tokio::test]
    async fn a_lost_pixel_aspect_keeps_the_original() {
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let make = |name: &str, filter: &str| {
            let path = dir.path().join(name);
            let out = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-nostdin", "-f", "lavfi", "-i"])
                .args(["testsrc2=s=720x576:d=1", "-vf", filter, "-c:v", "libx264"])
                .arg(&path)
                .output()
                .unwrap();
            assert!(out.status.success(), "{out:?}");
            path
        };
        let wide = make("wide.mkv", "setsar=64/45");
        let same = make("same.mp4", "setsar=64/45");
        let square = make("square.mp4", "setsar=1");
        let control = crate::test_helpers::NoopBatchControl;
        assert!(same_picture_size(&wide, &same, false, true, &control)
            .await
            .is_ok());
        let lost = same_picture_size(&wide, &square, false, true, &control).await;
        assert!(lost.is_err_and(|why| why.contains("pixel shape")));
    }

    fn has_ffmpeg() -> bool {
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_ok()
    }

    fn ffmpeg(args: &[&str], out: &Path) {
        let done = std::process::Command::new("ffmpeg")
            .args(["-v", "error", "-nostdin", "-y"])
            .args(args)
            .arg(out)
            .output()
            .unwrap();
        assert!(done.status.success(), "{done:?}");
    }

    async fn verdict(
        source: &Path,
        output: &Path,
        encoded_video: bool,
        encoded_audio: &[usize],
    ) -> Result<(), String> {
        let check = Check {
            source,
            output,
            threads: 0,
            low_priority: false,
            webp: None,
            tonemapped: false,
            may_lose_fields: false,
            shows_hidden: false,
            encoded_video,
            keeps_times: false,
            rebuilt: false,
            encoded_audio,
            duration_secs: 0.0,
        };
        let sink = crate::test_helpers::NoopSink;
        verify(&check, &crate::test_helpers::NoopBatchControl, &sink).await
    }

    /// For each way the film's clock is read, an output as it should be passes,
    /// and one whose lines alone moved 0.4 s does not.
    #[tokio::test]
    async fn a_line_that_really_moved_keeps_the_original() {
        if !has_ffmpeg() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let text = |path: &Path| path.to_str().unwrap().to_string();
        let cues = "1\n00:00:06,000 --> 00:00:07,000\nFIRST\n\n\
                    2\n00:00:08,000 --> 00:00:09,000\nSECOND\n";
        std::fs::write(at("s.srt"), cues).unwrap();
        let subs = text(&at("s.srt"));
        let mut args = vec!["-f", "lavfi", "-i", "testsrc=s=320x240:r=25:d=12"];
        args.extend(["-f", "lavfi", "-i", "sine=d=12", "-i", &subs]);
        args.extend(["-map", "0:v", "-map", "2:s", "-c:s", "mov_text"]);
        args.extend(["-c:v", "libx264", "-g", "125", "-bf", "0"]);
        ffmpeg(&args, &at("silent.mp4"));
        args.extend(["-map", "1:a", "-c:a", "aac"]);
        ffmpeg(&args, &at("sound.mp4"));

        for (name, whole) in [("silent", "silent.mp4"), ("sound", "sound.mp4")] {
            // Cut without re-encoding: 0.32 s is hidden before the start.
            let src = at(&format!("{name}-cut.mp4"));
            let whole = text(&at(whole));
            ffmpeg(
                &["-ss", "5.32", "-i", &whole, "-map", "0", "-c", "copy"],
                &src,
            );
            for encoded in [false, true] {
                let codecs: &[&str] = match encoded {
                    true => &["-c:v", "libx264", "-c:a", "aac", "-c:s", "mov_text"],
                    // Timed text is written anew, as HISTV writes it.
                    false => &["-c:v", "copy", "-c:a", "copy", "-c:s", "mov_text"],
                };
                let from = text(&src);
                let good = at(&format!("{name}-{encoded}.mp4"));
                let args = ["-i", &from, "-map", "0"];
                ffmpeg(&[&args[..], codecs].concat(), &good);
                let moved = at(&format!("{name}-{encoded}-moved.mp4"));
                let late = text(&good);
                let args = ["-i", &late, "-itsoffset", "0.4", "-i", &late];
                let maps = ["-map", "0:v", "-map", "0:a?", "-map", "1:s"];
                let copies = ["-c:v", "copy", "-c:a", "copy", "-c:s", "mov_text"];
                ffmpeg(&[&args[..], &maps, &copies].concat(), &moved);
                let audio: &[usize] = if encoded && name == "sound" {
                    &[0]
                } else {
                    &[]
                };
                let passed = verdict(&src, &good, encoded, audio).await;
                assert_eq!(passed, Ok(()), "{name} {encoded}");
                let refused = verdict(&src, &moved, encoded, audio).await;
                assert!(
                    refused
                        .as_ref()
                        .is_err_and(|why| why.contains("subtitle line")),
                    "{name} {encoded}: {refused:?}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_line_long_before_the_sound_is_still_looked_for() {
        if !has_ffmpeg() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let at = |name: &str| dir.path().join(name);
        let line = |from: &str, to: &str, text: &str| format!("1\n{from} --> {to}\n{text}\n\n");
        let late = line("00:20:00,500", "00:20:01,500", "LATE");
        let both = line("00:00:05,000", "00:00:06,000", "EARLY") + &late.replace("1\n", "2\n");
        let film = |name: &str, cues: &str| {
            std::fs::write(at("s.srt"), cues).unwrap();
            let subs = at("s.srt").to_str().unwrap().to_string();
            let mut args = vec!["-f", "lavfi", "-i", "testsrc=s=64x64:r=1:d=1203"];
            args.extend(["-itsoffset", "1200", "-f", "lavfi", "-i", "sine=d=3"]);
            args.extend(["-i", &subs, "-map", "0:v", "-map", "1:a", "-map", "2:s"]);
            args.extend(["-c:v", "libx264", "-c:a", "aac", "-c:s", "mov_text"]);
            ffmpeg(&args, &at(name));
            at(name)
        };
        let source = film("source.mp4", &both);
        let whole = film("whole.mp4", &both);
        let dropped = film("dropped.mp4", &late);
        assert_eq!(verdict(&source, &whole, false, &[]).await, Ok(()));
        let why = verdict(&source, &dropped, false, &[]).await;
        assert!(
            why.as_ref().is_err_and(|why| why.contains("subtitle line")),
            "{why:?}"
        );
    }

    #[test]
    fn a_picture_is_timed_over_each_stretch_of_one_clock() {
        let film = |times: &[f64]| {
            let lines: Vec<String> = times
                .iter()
                .map(|t| format!("packet|stream_index=0|pts_time={t}|dts_time={t}|duration_time=1"))
                .collect();
            let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
            scan(&lines)
        };
        let of = |film: &Scan, jumps| {
            let t = timing(&film.streams[0].timed, jumps);
            (t.least, t.most, t.wait, t.jumps)
        };
        // The clock starts again, then skips a minute.
        let restarted = film(&[0.0, 1.0, 2.0, 0.0, 1.0, 61.0, 62.0]);
        let mpeg = Some(LONGEST_WAIT_SECS);
        assert_eq!(of(&restarted, mpeg), (4.0, 65.0, 1.0, 2));
        assert_eq!(of(&restarted, None), (62.0, 62.0, 59.0, 0));
        // In FLV only the step back is a jump.
        let flv = scan(&["format|format_name=flv"]).clock_jumps();
        assert_eq!(of(&restarted, flv).2, 60.0);
        assert_eq!(of(&restarted, flv).3, 1);
        // A hole of a few seconds is part of the recording.
        assert_eq!(of(&film(&[0.0, 1.0, 9.0]), mpeg), (9.0, 9.0, 8.0, 0));
    }

    /// A recording joined from two parts, the second clock a second behind.
    #[test]
    fn a_freeze_where_parts_are_joined_is_refused() {
        let film = |lines: &[(f64, f64)]| {
            let mut lines: Vec<String> = lines
                .iter()
                .map(|(at, clock)| {
                    format!("packet|stream_index=0|pts_time={at}|dts_time={clock}|duration_time=0.04|flags=K_")
                })
                .collect();
            lines.push("format|format_name=mpegts".into());
            lines.push("stream|index=0|codec_type=video".into());
            let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
            scan(&lines)
        };
        let part = |from: f64| (0..75).map(move |n| from + f64::from(n) / 25.0);
        let source: Vec<(f64, f64)> = part(0.0).chain(part(2.0)).map(|t| (t, t)).collect();
        let timed = |second: f64| {
            let made: Vec<(f64, f64)> = part(0.0).chain(part(second)).map(|t| (t, t)).collect();
            let (source, made) = (film(&source), film(&made));
            same_timing(&source, &source.streams[0], &made.streams[0], false, 0.0)
        };
        // The second part follows at once, or with a fifth of a second between.
        assert_eq!(timed(3.0), Ok(()));
        assert_eq!(timed(3.2), Ok(()));
        // A second of one picture.
        assert!(timed(4.0).is_err());
    }

    #[test]
    fn pictures_before_the_first_keyframe_may_be_left_out() {
        let film = |first: usize, flags: &str| {
            let mut lines: Vec<String> = (first..100)
                .map(|n| {
                    let key = if n % 50 == 30 { flags } else { "__" };
                    let t = n as f64 / 25.0;
                    format!("packet|stream_index=0|pts_time={t}|duration_time=0.04|flags={key}")
                })
                .collect();
            lines.push("stream|index=0|codec_type=video".into());
            let lines: Vec<&str> = lines.iter().map(String::as_str).collect();
            scan(&lines)
        };
        let timed = |made: Scan| {
            let source = film(0, "K_");
            same_timing(&source, &source.streams[0], &made.streams[0], false, 0.0)
        };
        assert_eq!(timed(film(0, "K_")), Ok(()));
        assert_eq!(timed(film(30, "K_")), Ok(()));
        assert!(timed(film(60, "K_")).is_err());
    }

    #[test]
    fn a_picture_stretched_past_an_animations_length_is_refused() {
        let film = scan(&[
            "packet|stream_index=0|pts_time=0",
            "packet|stream_index=0|pts_time=3",
            "stream|index=0|codec_type=video",
        ]);
        assert_eq!(runs_no_longer(&film, 3.0), Ok(()));
        assert!(runs_no_longer(&film, 2.0).is_err());
    }
}
