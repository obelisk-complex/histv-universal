//! Whether an output carries all of its source, asked before the source is
//! removed or overwritten.
//!
//! The encode runs with `-err_detect ignore_err` and exits 0 for a source cut
//! short or with a hole in it, so its exit code says nothing about this. The
//! source is replaced only when all of these hold:
//!
//! - the whole source decodes without an error, copied streams included;
//! - its packets reach the length its container declares;
//! - the output has as many video, audio and subtitle tracks;
//! - each forced subtitle track is forced in the output (`subtitles::keep_forced`);
//! - each video and audio track of the output is as long as the source's.
//!
//! Anything that cannot be read or measured keeps the source.

use crate::losses::{Loss, Losses};
use std::any::Any;
use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Mutex;
use std::time::{Duration, SystemTime};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncSeekExt, BufReader};

use crate::events::{BatchControl, EventSink};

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
    /// Compatibility mode: subtitle styling and fonts are not carried, by choice.
    pub compat: bool,
    /// The user chose speed over full colour for this file.
    pub may_lose_colour: bool,
    /// The user chose a codec that drops the interlacing.
    pub may_lose_fields: bool,
    /// Extra data the user accepted losing for this file. Nothing else is
    /// excused by it.
    pub accepted: crate::losses::Losses,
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

/// How many channels an encoder holds of a source with or without a bass
/// channel: AC-3 has one place for it beside five others.
fn channel_limit(codec: &str, lfe: bool) -> u64 {
    match codec {
        "ac3" | "eac3" if lfe => 6,
        "ac3" | "eac3" => 5,
        "mp3" | "mp2" => 2,
        _ => u64::MAX,
    }
}

/// The channels a transcode still owes a track once fewer were accepted: what
/// the encoder is set up with from the first sound, as far as it holds them.
fn channels_owed(first: u64, most: u64, codec: &str, lfe: bool) -> u64 {
    most.min(first).min(channel_limit(codec, lfe))
}

/// Whether accepting fewer colour steps covers an output of `has` bits for a
/// source of `had`: only what is deeper than any output is given up, which in
/// compatibility mode is anything past 8 bits.
fn depth_excused(had: u32, has: u32, compat: bool) -> bool {
    let deepest = if compat { 8 } else { 10 };
    had > deepest && has >= deepest
}

/// One audio track of a source and how it is to be written.
pub(crate) struct Track {
    /// Among the audio tracks.
    pub n: usize,
    pub index: u64,
    pub channels: u64,
    pub lfe: bool,
    pub aac: bool,
    /// The ffmpeg encoder, or "copy".
    pub to: String,
}

/// A look through a source, before it is converted, for what the encode would
/// lose. The same reads as the check afterwards makes.
pub(crate) struct Foresee<'a> {
    pub path: &'a Path,
    /// The pictures are encoded, not copied.
    pub picture: bool,
    /// H.264 or MPEG-2 in a container that states one pixel aspect over them.
    pub restated: bool,
    pub compat: bool,
    pub audio: &'a [Track],
    pub threads: u32,
    pub low_priority: bool,
    /// What the progress of the reading is called.
    pub step: &'a str,
    pub duration_secs: f64,
}

impl Foresee<'_> {
    /// A read that fails names nothing: the check after the encode still
    /// refuses whatever is missing.
    pub(crate) async fn changes(
        &self,
        control: &dyn BatchControl,
        sink: &dyn EventSink,
        found: &mut Losses,
    ) {
        let check = Check {
            source: self.path,
            output: self.path,
            threads: self.threads,
            low_priority: self.low_priority,
            webp: None,
            compat: self.compat,
            may_lose_colour: false,
            may_lose_fields: false,
            accepted: Losses::new(),
            duration_secs: self.duration_secs,
        };
        let meter = || Meter::new(&check, sink, self.step);
        if self.picture {
            self.picture_changes(&check, control, &meter, found).await;
            if self.restated {
                let read = async { coded_aspects(&check, self.path, control, meter()).await };
                let aspects = once(self.path, "aspects".into(), control, read).await;
                if aspects.is_ok_and(|a| a.len() > 1) {
                    found.insert(Loss::PictureShape);
                }
            }
        }
        let transcoded = |t: &&Track| t.to != "copy";
        // More channels than the encoder holds are lost whatever follows.
        let over = |t: &Track| t.channels > channel_limit(&t.to, t.lfe);
        if self.audio.iter().filter(transcoded).any(over) {
            found.insert(Loss::Channels);
        } else if self.audio.iter().any(|t| transcoded(&t)) {
            let read = async { most_channels(&check, self.path, control, meter()).await };
            if let Ok(most) = once(self.path, "channels".into(), control, read).await {
                let fewer = self.audio.iter().filter(transcoded).any(|t| {
                    let (first, most) = most.get(&t.index).copied().unwrap_or_default();
                    most.max(t.channels) > channels_owed(first, most.max(t.channels), &t.to, t.lfe)
                });
                if fewer {
                    found.insert(Loss::Channels);
                }
            }
        }
        for track in self.audio.iter().filter(|t| t.aac) {
            let read = async { sample_rates(&check, self.path, track.n, control, meter()).await };
            let rates = once(self.path, format!("rates {}", track.n), control, read).await;
            if rates.is_ok_and(|r| r.len() > 1) {
                found.insert(match track.to.as_str() {
                    "copy" => Loss::SampleRate,
                    _ => Loss::Resampled,
                });
            }
        }
    }

    async fn picture_changes<'m>(
        &self,
        check: &Check<'_>,
        control: &dyn BatchControl,
        meter: &(dyn Fn() -> Meter<'m> + Sync),
        found: &mut Losses,
    ) {
        let read = async { pictures(check, self.path, control, meter()).await };
        let Ok((had, _)) = once(self.path, "pictures".into(), control, read).await else {
            return;
        };
        let Some(first) = had.first() else {
            return;
        };
        if had.iter().any(|p| (p.0, p.1) != (first.0, first.1)) {
            found.insert(Loss::PictureSize);
        }
        if had.iter().any(|p| p.2 != first.2) {
            found.insert(Loss::PictureShape);
        }
        // The output is 10-bit at most, and as deep as the first picture.
        // Compatibility mode writes 8-bit.
        let written = if !self.compat && first.3 > 8 { 10 } else { 8 };
        if had.iter().any(|p| p.3 > written) {
            found.insert(Loss::BitDepth);
        }
    }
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
        return reaches("output video", length, webp.duration_secs);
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
    let meter = Meter::new(check, sink, "Reading the new file");
    let output = scan(check.output, control, meter).await?;
    decode(check, &source, &output, control, sink).await?;
    compare(&source, &output, check.compat, &check.accepted)?;
    picture_kept(check, &source, &output, control).await?;
    let tags = crate::tags::read(check.source).await?;
    let wanted = tags.accepting(&check.accepted);
    crate::tags::survive(&wanted, &crate::tags::read(check.output).await?)?;
    if tags.mp4 && !check.accepted.contains(&Loss::Tags) {
        crate::atoms::survive(check.source, check.output)?;
    }
    let animation = source
        .kind("video")
        .next()
        .is_some_and(|s| matches!(s.codec.as_str(), "gif" | "apng" | "mjpeg" | "webp"));
    same_picture_size(check.source, check.output, animation, control).await?;
    same_picture_changes(check, &source, control, sink).await?;
    same_channel_changes(check, &source, &output, control, sink).await?;
    same_sample_rates(check, &source, &output, control, sink).await?;
    output_sound_decodes(check, &source, control, sink).await?;
    let converted = converted_text_subtitles(&source, &output);
    if converted.is_empty() {
        return Ok(());
    }
    sink.check_progress("Checking the subtitles", 0.0);
    if !check.accepted.contains(&Loss::SubtitleStyle) {
        let codecs = source.subtitles();
        let tracks: Vec<(usize, String)> = converted
            .iter()
            .map(|&(n, _)| (n, codecs[n].codec.clone()))
            .collect();
        let into_mp4 = output.format.contains("mp4");
        if into_mp4 && crate::subtitles::styled(check.source, &tracks, control).await? {
            return Err("MP4 cannot keep the styling and positioning of the subtitles".into());
        }
    }
    let (from, to): (Vec<usize>, Vec<usize>) = converted.into_iter().unzip();
    let had = crate::subtitles::extract(check.source, &from, control).await?;
    let has = crate::subtitles::extract(check.output, &to, control).await?;
    let covered = check.accepted.contains(&Loss::SubtitleLines);
    for (had, has) in had.iter().zip(&has) {
        // Accepting cut lines excuses the ones another line starts over.
        let owed = covered.then(|| crate::subtitles::uncovered(had));
        crate::subtitles::every_line_shown(owed.as_deref().unwrap_or(had), has)?;
    }
    Ok(())
}

/// Whether `transfer` is one of the two HDR curves, PQ and HLG.
pub(crate) fn is_hdr_transfer(transfer: &str) -> bool {
    matches!(transfer, "smpte2084" | "arib-std-b67")
}

/// HDR, colour detail, transparency and 3D layout.
async fn picture_kept(
    check: &Check<'_>,
    source: &Scan,
    output: &Scan,
    control: &dyn BatchControl,
) -> Result<(), String> {
    let pix_fmt = |scan: &Scan| {
        let video = scan.kind("video").find(|s| !s.cover_art);
        video.map_or_else(String::new, |s| s.pix_fmt.clone())
    };
    let transfer = |scan: &Scan| {
        let video = scan.kind("video").find(|s| !s.cover_art);
        video.map_or_else(String::new, |s| s.transfer.clone())
    };
    let curve = transfer(source);
    if is_hdr_transfer(&curve) && transfer(output) != curve && !check.accepted.contains(&Loss::Hdr)
    {
        return Err("the output is not in HDR".into());
    }
    let hdr_excused =
        check.accepted.contains(&Loss::Hdr) || check.accepted.contains(&Loss::HdrStatic);
    if is_hdr_transfer(&curve) && !hdr_excused {
        let had = crate::hdr_static::read(check.source, control).await?;
        if !had.is_empty() && !had.kept_in(&crate::hdr_static::read(check.output, control).await?) {
            return Err("the output loses the HDR brightness limits".into());
        }
    }
    let (had, has) = (pix_fmt(source), pix_fmt(output));
    // A GIF, APNG or WebP animation is made into ordinary 4:2:0 video.
    let animation = source
        .kind("video")
        .next()
        .is_some_and(|s| matches!(s.codec.as_str(), "gif" | "apng" | "webp"));
    if crate::fidelity::colour_reduced(&had, &has)
        && !animation
        && !check.may_lose_colour
        && !check.accepted.contains(&Loss::Colour)
    {
        let share = crate::fidelity::colour_share_lost(&had);
        return Err(format!("the output loses {share} of the colour data"));
    }
    if !check.accepted.contains(&Loss::Transparency) {
        crate::fidelity::transparency_lost(
            check.source,
            &had,
            check.output,
            &has,
            check.low_priority,
            control,
        )
        .await?;
    }
    if check.accepted.contains(&Loss::Layout) {
        return Ok(());
    }
    crate::fidelity::layout_lost(check.source, check.output).await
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
fn first_packet(head: &[u8]) -> Option<(usize, usize)> {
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
    pix_fmt: String,
    transfer: String,
    profile: String,
    sample_rate: u64,
    channels: u64,
    lfe: bool,
    /// Of an attached file.
    mimetype: String,
    /// The container's four-letter code, such as "tmcd".
    tag: String,
    timecode: Option<String>,
    declared: Option<f64>,
    /// Where the header says the track starts.
    start_time: Option<f64>,
    first: Option<f64>,
    /// The first packet that holds more than MP4's two-byte empty subtitle
    /// sample, at zero if it is timed before that.
    cue: Option<f64>,
    end: f64,
}

#[derive(Debug, Default)]
struct Scan {
    format: String,
    declared: Option<f64>,
    /// Where the header says the file starts.
    start_time: f64,
    streams: Vec<Stream>,
    chapters: usize,
    timecode: Option<String>,
    error: Option<String>,
}

/// The timecode tag on a line of ffprobe's output, however it is capitalised.
fn timecode(line: &str) -> Option<String> {
    crate::probe::compact_fields(line).find_map(|(k, v)| {
        k.eq_ignore_ascii_case("tag:timecode")
            .then(|| v.to_string())
    })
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
                let Some(at) = field("pts_time")
                    .and_then(seconds)
                    .or_else(|| field("dts_time").and_then(seconds))
                else {
                    return;
                };
                let Some(i) = index("stream_index") else {
                    return;
                };
                let end = at + field("duration_time").and_then(seconds).unwrap_or(0.0);
                let stream = self.stream(i);
                stream.first = Some(stream.first.map_or(at, |f| f.min(at)));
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
                let pix_fmt = field("pix_fmt").unwrap_or_default().to_string();
                let channels = index("channels").unwrap_or(0);
                let layout = field("channel_layout").unwrap_or_default();
                let lfe = crate::probe::has_lfe(layout, channels);
                let tag = field("codec_tag_string").unwrap_or_default().to_string();
                let timecode = timecode(line);
                let mimetype = field("tag:mimetype").unwrap_or_default().to_string();
                let stream = self.stream(i);
                stream.channels = channels;
                stream.lfe = lfe;
                stream.tag = tag;
                stream.timecode = timecode;
                stream.mimetype = mimetype;
                stream.codec = codec;
                stream.pix_fmt = pix_fmt;
                stream.transfer = field("color_transfer").unwrap_or_default().to_string();
                stream.profile = field("profile").unwrap_or_default().to_string();
                stream.sample_rate = index("sample_rate").unwrap_or(0);
                stream.kind = kind;
                stream.cover_art = cover_art;
                stream.declared = declared;
                stream.start_time = field("start_time").and_then(seconds);
            }
            "chapter" => self.chapters += 1,
            "format" => {
                self.timecode = timecode(line);
                self.format = field("format_name").unwrap_or_default().to_string();
                self.declared = field("duration").and_then(seconds);
                self.start_time = field("start_time").and_then(seconds).unwrap_or(0.0);
            }
            _ => {}
        }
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
        let cues = self.kind("subtitle").filter_map(|s| s.cue);
        let start = firsts.filter_map(|s| s.first).chain(cues).reduce(f64::min);
        match stream.first {
            Some(_) => stream.end - start.unwrap_or(0.0),
            None => 0.0,
        }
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
const FIRST_PICTURE_LIMIT: Duration = Duration::from_secs(60);

/// The ffprobe run that lists each picture's size and pixel aspect, `how`
/// saying which pictures or how to decode them.
fn size_probe(path: &Path, how: [&str; 2]) -> tokio::process::Command {
    let mut cmd = crate::ffmpeg::ffprobe_command();
    cmd.args(["-v", "error", "-select_streams", "V:0"])
        .args(how)
        .args(["-show_entries", "frame=width,height,sample_aspect_ratio"])
        .args(["-of", "csv=p=0"])
        .arg(path);
    cmd
}

fn size(line: &str) -> Option<(u32, u32)> {
    let mut sides = line.split(',').map(|side| side.trim().parse().ok());
    Some((sides.next()??, sides.next()??))
}

/// The first two seconds' pictures.
const FIRST: [&str; 2] = ["-read_intervals", "%+2"];

/// The size of the first picture `path` decodes to. A container can report
/// another: a padded encode keeps the source's size there.
pub(crate) async fn decoded_size(path: &Path) -> Option<(u32, u32)> {
    let cmd = size_probe(path, FIRST);
    let out = crate::encoder::output_with_timeout(cmd, FIRST_PICTURE_LIMIT).await?;
    String::from_utf8_lossy(&out.stdout).lines().find_map(size)
}

/// Each size `path`'s pictures take, in the order they first appear. Stops
/// when the batch is cancelled.
async fn sizes(
    path: &Path,
    only: [&str; 2],
    control: &dyn BatchControl,
) -> Result<Vec<(u32, u32)>, String> {
    let mut found = Vec::new();
    run(size_probe(path, only), false, control, |line| {
        if let Some(size) = size(line).filter(|s| !found.contains(s)) {
            found.push(size);
        }
    })
    .await?;
    Ok(found)
}

/// A decoded picture: width, height, pixel aspect, bit depth and, for an
/// interlaced one, its field order.
type Picture = (u32, u32, (u32, u32), u32, crate::fidelity::Fields);

/// A frame on a line of ffprobe's `-of compact` output. An aspect that is not
/// given is square.
fn picture(line: &str) -> Option<Picture> {
    let width = field(line, "width")?.parse().ok()?;
    let height = field(line, "height")?.parse().ok()?;
    let aspect = field(line, "sample_aspect_ratio").and_then(|a| {
        let (x, y) = a.split_once(':')?;
        Some((x.parse().ok()?, y.parse().ok()?)).filter(|&(x, y)| x > 0 && y > 0)
    });
    let depth = crate::probe::bit_depth(field(line, "pix_fmt").unwrap_or_default());
    let order = (field(line, "interlaced_frame") == Some("1")).then(|| {
        if field(line, "top_field_first") == Some("1") {
            "tff"
        } else {
            "bff"
        }
    });
    Some((width, height, aspect.unwrap_or((1, 1)), depth, order))
}

/// Each field order among the interlaced pictures of `pictures`.
fn orders(pictures: &[Picture]) -> Vec<&'static str> {
    let mut found: Vec<&str> = pictures.iter().filter_map(|p| p.4).collect();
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
        compat: false,
        may_lose_colour: false,
        may_lose_fields: false,
        accepted: Losses::new(),
        duration_secs,
    };
    let read = async { pictures(&check, path, control, Meter::new(&check, sink, step)).await };
    let (found, _) = once(path, "pictures".into(), control, read).await?;
    Ok(orders(&found))
}

/// Each picture `path` decodes to, listed once. Every frame is read: a new size
/// need not start on a keyframe.
async fn pictures(
    check: &Check<'_>,
    path: &Path,
    control: &dyn BatchControl,
    mut meter: Meter<'_>,
) -> Result<(Vec<Picture>, usize), String> {
    let mut cmd = crate::ffmpeg::ffprobe_command();
    cmd.args(["-v", "error", "-select_streams", "V:0"])
        .args(["-threads", &check.threads.to_string()])
        // ffprobe 4.4 has no `frame_side_data` section.
        .args([
            "-show_entries",
            "frame=width,height,pix_fmt,sample_aspect_ratio,best_effort_timestamp_time,\
             interlaced_frame,top_field_first:frame_side_data_list",
        ])
        .args(["-of", "compact"])
        .arg(path);
    below_normal(&mut cmd, check.low_priority);
    let mut found = Vec::new();
    let mut captioned = 0;
    run(cmd, check.low_priority, control, |line| {
        meter.frame(line);
        captioned += usize::from(line.contains("Closed Captions"));
        if let Some(picture) = picture(line).filter(|p| !found.contains(p)) {
            found.push(picture);
        }
    })
    .await?;
    Ok((found, captioned))
}

/// Each pixel aspect the bitstream of the picture states at a keyframe. ffprobe
/// gives an MP4's or MKV's own aspect for every frame, so the track is read as
/// a transport stream, which has none. HEVC does not show a change this way:
/// its conversion restates the first aspect.
async fn coded_aspects(
    check: &Check<'_>,
    path: &Path,
    control: &dyn BatchControl,
    mut meter: Meter<'_>,
) -> Result<Vec<(u32, u32)>, String> {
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
        if let Some((_, _, aspect, _, _)) = picture(line) {
            if !found.contains(&aspect) {
                found.push(aspect);
            }
        }
    })
    .await?;
    if !demux.wait().await.map_err(could_not_run)?.success() {
        return Err("the check could not run: the picture could not be read".into());
    }
    Ok(found)
}

/// `Err` when the source's picture changes size or pixel aspect partway and the
/// output's does not: ffmpeg fits the later pictures to the first and exits 0.
async fn same_picture_changes(
    check: &Check<'_>,
    source: &Scan,
    control: &dyn BatchControl,
    sink: &dyn EventSink,
) -> Result<(), String> {
    let accepted = |loss| check.accepted.contains(&loss);
    let lost = |what: &str| {
        Err(format!(
            "the original changes {what} partway and the output does not"
        ))
    };
    let meter = Meter::new(check, sink, "Checking the original's picture");
    let (had, had_captions) = pictures(check, check.source, control, meter).await?;
    let had_orders = orders(&had);
    if had.len() > 1 || had_captions > 0 || !had_orders.is_empty() {
        let meter = Meter::new(check, sink, "Checking the new file's picture");
        let (has, has_captions) = pictures(check, check.output, control, meter).await?;
        if has_captions < had_captions && !accepted(Loss::Captions) {
            return Err("the output loses the closed captions".into());
        }
        if !check.may_lose_fields {
            let has_orders = orders(&has);
            // Accepting one order for both still leaves it interlaced.
            let lost = if accepted(Loss::FieldOrder) {
                !had_orders.is_empty() && has_orders.is_empty()
            } else {
                had_orders.iter().any(|o| !has_orders.contains(o))
            };
            if lost {
                return Err("the output loses the interlacing or its field order".into());
            }
        }
        if !accepted(Loss::PictureSize)
            && had
                .iter()
                .any(|a| !has.iter().any(|b| (a.0, a.1) == (b.0, b.1)))
        {
            return lost("picture size");
        }
        // Sizes that may change are not compared with the aspect.
        let sized = !accepted(Loss::PictureSize);
        let shape = |p: &Picture| (sized.then_some((p.0, p.1)), p.2);
        if !accepted(Loss::PictureShape)
            && had
                .iter()
                .any(|a| !has.iter().any(|b| shape(a) == shape(b)))
        {
            return lost("pixel aspect");
        }
        let first_depth = had.first().map_or(8, |p| p.3);
        // The header gives only the first depth, which a transcode keeps to.
        let deepest = |pictures: &[Picture]| pictures.iter().map(|p| p.3).max().unwrap_or(0);
        let (had, has) = (deepest(&had), deepest(&has));
        // The encode is as deep as the first picture, up to 10 bits, and 8-bit
        // in compatibility mode.
        let written = if !check.compat && first_depth > 8 {
            10
        } else {
            8
        };
        let excused = accepted(Loss::BitDepth) && has >= written;
        if has < had && !excused {
            return Err(format!(
                "the output is {has}-bit and the original is {had}-bit partway"
            ));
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
    if overrides && restates && !accepted(Loss::PictureShape) {
        let meter = Meter::new(check, sink, "Checking the original's pixel shape");
        let had = coded_aspects(check, check.source, control, meter).await?;
        if had.len() > 1 {
            let meter = Meter::new(check, sink, "Checking the new file's pixel shape");
            let has = coded_aspects(check, check.output, control, meter).await?;
            if had.iter().any(|a| !has.contains(a)) {
                return lost("pixel aspect");
            }
        }
    }
    Ok(())
}

/// The channels of each audio track's first frame, and the most of any, by
/// stream index.
type Channels = HashMap<u64, (u64, u64)>;

/// The most channels each of `path`'s audio tracks decodes to, by stream index.
async fn most_channels(
    check: &Check<'_>,
    path: &Path,
    control: &dyn BatchControl,
    mut meter: Meter<'_>,
) -> Result<Channels, String> {
    let mut cmd = crate::ffmpeg::ffprobe_command();
    cmd.args(["-v", "error", "-select_streams", "a"])
        .args([
            "-show_entries",
            "frame=stream_index,channels,best_effort_timestamp_time",
        ])
        .args(["-of", "compact"])
        .arg(path);
    below_normal(&mut cmd, check.low_priority);
    let mut most = Channels::new();
    run(cmd, check.low_priority, control, |line| {
        meter.frame(line);
        let number = |key| field(line, key).and_then(|v| v.parse::<u64>().ok());
        if let (Some(index), Some(channels)) = (number("stream_index"), number("channels")) {
            let seen = most.entry(index).or_insert((channels, 0));
            seen.1 = channels.max(seen.1);
        }
    })
    .await?;
    Ok(most)
}

/// `Err` when a source track has more channels partway than its output track
/// ever does. The header gives only the first layout, and a transcode mixes
/// the rest down to it; a copy keeps them. Where fewer were accepted, a track
/// is still owed what its encoder is set up with.
async fn same_channel_changes(
    check: &Check<'_>,
    source: &Scan,
    output: &Scan,
    control: &dyn BatchControl,
    sink: &dyn EventSink,
) -> Result<(), String> {
    if source.kind("audio").next().is_none() {
        return Ok(());
    }
    let meter = Meter::new(check, sink, "Checking the original's sound");
    let had = most_channels(check, check.source, control, meter).await?;
    let accepted = check.accepted.contains(&Loss::Channels);
    let owed = |a: &Stream, b: &Stream| {
        let (first, most) = had.get(&a.index).copied().unwrap_or_default();
        if accepted {
            channels_owed(first, most.max(a.channels), &b.codec, a.lfe)
        } else {
            most
        }
    };
    let tracks = || source.kind("audio").zip(output.kind("audio"));
    if !tracks().any(|(a, b)| owed(a, b) > b.channels) {
        return Ok(());
    }
    let meter = Meter::new(check, sink, "Checking the new file's channels");
    let has = most_channels(check, check.output, control, meter).await?;
    for (a, b) in tracks() {
        let owed = owed(a, b);
        let has = has.get(&b.index).map_or(0, |c| c.1);
        if has < owed {
            return Err(format!(
                "the original changes audio channels partway and the output keeps {has} of {owed}"
            ));
        }
    }
    Ok(())
}

/// Each sample rate audio track `n` of `path` decodes to.
async fn sample_rates(
    check: &Check<'_>,
    path: &Path,
    n: usize,
    control: &dyn BatchControl,
    mut meter: Meter<'_>,
) -> Result<Vec<u32>, String> {
    let mut cmd = crate::ffmpeg::ffmpeg_command();
    cmd.args(["-v", "info", "-nostdin", "-nostats", "-progress", "pipe:1"]);
    if check.threads > 0 {
        cmd.args(["-threads", &check.threads.to_string()]);
    }
    cmd.arg("-i")
        .arg(path)
        .args(["-map", &format!("0:a:{n}"), "-af", "ashowinfo"])
        .args(["-f", "null", "-"]);
    below_normal(&mut cmd, check.low_priority);
    // ffprobe gives no rate for a frame; this filter logs it.
    let note = |found: &mut Vec<u32>, line: &str| {
        let rate = line
            .starts_with("[Parsed_ashowinfo")
            .then(|| line.split_whitespace())
            .and_then(|mut words| words.find_map(|w| w.strip_prefix("rate:")?.parse().ok()));
        if let Some(rate) = rate.filter(|r| !found.contains(r)) {
            found.push(rate);
        }
    };
    let each = |line: &str| meter.progress(line);
    let (status, found) =
        watch(cmd, Stdio::null(), check.low_priority, control, each, note).await?;
    if !status.success() {
        return Err(format!("the check could not run: {status}"));
    }
    Ok(found)
}

/// `Err` when a track of AAC changes sample rate partway and its copy does not.
/// The copy keeps every packet but states one rate over them all, and between
/// close rates such as 48 and 44.1 kHz it decodes without an error.
async fn same_sample_rates(
    check: &Check<'_>,
    source: &Scan,
    output: &Scan,
    control: &dyn BatchControl,
    sink: &dyn EventSink,
) -> Result<(), String> {
    let accepted = |loss| check.accepted.contains(&loss);
    if accepted(Loss::SampleRate) || accepted(Loss::Resampled) {
        return Ok(());
    }
    let tracks = source.kind("audio").zip(output.kind("audio"));
    for (n, (a, b)) in tracks.enumerate() {
        if !(a.codec.starts_with("aac") && a.codec == b.codec) {
            continue;
        }
        let meter = Meter::new(check, sink, "Checking the original's sample rate");
        let had = sample_rates(check, check.source, n, control, meter).await?;
        if had.len() < 2 {
            continue;
        }
        let meter = Meter::new(check, sink, "Checking the new file's sample rate");
        let has = sample_rates(check, check.output, n, control, meter).await?;
        if had.iter().any(|r| !has.contains(r)) {
            return Err("the original changes sample rate partway and the output does not".into());
        }
    }
    Ok(())
}

/// `Err` when the output's audio does not decode. A copy can hold every packet
/// and still be unreadable, as AAC is after its channel layout changes.
async fn output_sound_decodes(
    check: &Check<'_>,
    source: &Scan,
    control: &dyn BatchControl,
    sink: &dyn EventSink,
) -> Result<(), String> {
    if source.kind("audio").next().is_none() {
        return Ok(());
    }
    let mut meter = Meter::new(check, sink, "Checking the new file's sound");
    let mut cmd = crate::ffmpeg::ffmpeg_command();
    cmd.args(["-v", "error", "-nostdin", "-nostats", "-progress", "pipe:1"]);
    if check.threads > 0 {
        cmd.args(["-threads", &check.threads.to_string()]);
    }
    cmd.arg("-i")
        .arg(check.output)
        .args(["-map", "0:a", "-f", "null", "-"]);
    below_normal(&mut cmd, check.low_priority);
    let each = |line: &str| meter.progress(line);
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
        Some(error) => Err(format!("the new file's sound does not decode: {error}")),
        None if !status.success() => Err(format!("the check could not run: {status}")),
        None => Ok(()),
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

/// `Err` unless the output's picture is the size of the source's. A quarter
/// turn may have been made into pixels, and animations are padded to even.
async fn same_picture_size(
    source: &Path,
    output: &Path,
    animation: bool,
    control: &dyn BatchControl,
) -> Result<(), String> {
    let unreadable = || "the check could not run: no picture could be decoded".to_string();
    let first = |path| async move {
        let read = within_unpaused(FIRST_PICTURE_LIMIT, control, sizes(path, FIRST, control));
        let found = read.await.ok_or_else(unreadable)??;
        found.first().copied().ok_or_else(unreadable)
    };
    let (w, h) = first(source).await?;
    let (ow, oh) = first(output).await?;
    let turned = crate::probe::read_layout(source)
        .await
        .is_some_and(|layout| layout.orientation.swaps_axes());
    // 4:2:2 pads an odd width and not an odd height.
    let side = |out: u32, had: u32| out == had || animation && out == had.next_multiple_of(2);
    let fits = |w: u32, h: u32| side(ow, w) && side(oh, h);
    if fits(w, h) || turned && fits(h, w) {
        Ok(())
    } else {
        Err(format!(
            "the output's picture is {ow}x{oh} and the original's is {w}x{h}"
        ))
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
    let why = same_picture_size(source, output, animation, control).await;
    why.err()
        .filter(|why| why.starts_with("the output's picture"))
}

fn compare(source: &Scan, output: &Scan, compat: bool, accepted: &Losses) -> Result<(), String> {
    let given_up = |s: &&Stream| {
        accepted.contains(&Loss::PictureSubtitles) && BITMAP_SUBTITLES.contains(&s.codec.as_str())
    };
    for kind in ["video", "audio", "subtitle"] {
        let had = source.kind(kind).filter(|s| !given_up(s)).count();
        let has = output.kind(kind).count();
        if has < had {
            return Err(format!("the output has {has} of {had} {kind} tracks"));
        }
    }
    for (a, b) in source.kind("video").zip(output.kind("video")) {
        let had = crate::probe::bit_depth(&a.pix_fmt);
        let has = crate::probe::bit_depth(&b.pix_fmt);
        let excused = accepted.contains(&Loss::BitDepth) && depth_excused(had, has, compat);
        if has < had && !excused {
            return Err(format!(
                "the output is {has}-bit and the original is {had}-bit"
            ));
        }
    }
    // Attached files such as fonts, and cover images in any container.
    let covers = |s: &Scan| s.streams.iter().filter(|s| s.cover_art).count();
    let had = source.kind("attachment").count() + covers(source);
    let has = output.kind("attachment").count() + covers(output);
    // Attached files and the cover image are accepted each on its own.
    let files = !accepted.contains(&Loss::Attachments);
    let cover = !accepted.contains(&Loss::Cover);
    let lost = match (files, cover) {
        (true, true) => has < had,
        (false, true) => covers(output) < covers(source),
        (true, false) => output.kind("attachment").count() < had - covers(source),
        (false, false) => false,
    };
    if lost {
        return Err(format!("the output has {has} of {had} attached files"));
    }
    for kind in ["video", "audio"] {
        for (a, b) in source.kind(kind).zip(output.kind(kind)) {
            reaches(
                &format!("output {kind}"),
                output.length(b),
                source.length(a),
            )?;
        }
    }
    if !accepted.contains(&Loss::DataTracks) {
        data_survives(source, output, accepted)?;
    }
    // Some encoders stop at 5.1. No setting asks for fewer channels.
    for (a, b) in source.kind("audio").zip(output.kind("audio")) {
        if b.channels < a.channels && !accepted.contains(&Loss::Channels) {
            return Err(format!(
                "the output has {} of {} audio channels",
                b.channels, a.channels
            ));
        }
        let fewer_samples = a.sample_rate > 48_000 && b.sample_rate < a.sample_rate;
        if fewer_samples && !accepted.contains(&Loss::AudioRate) {
            return Err(format!(
                "the output's sound is {} Hz, not {} Hz",
                b.sample_rate, a.sample_rate
            ));
        }
        let objects = crate::losses::object_audio(&a.profile);
        if objects && b.profile != a.profile && !accepted.contains(&Loss::ObjectAudio) {
            return Err(format!("the output loses the {}", a.profile));
        }
    }
    let ass_to_text = converted_text_subtitles(source, output)
        .into_iter()
        .any(|(n, _)| matches!(source.subtitles()[n].codec.as_str(), "ass" | "ssa"));
    if ass_to_text && !accepted.contains(&Loss::SubtitleStyle) {
        return Err("MP4 cannot keep the styling and positioning of the subtitles".into());
    }
    Ok(())
}

/// Data tracks that hold something, such as camera telemetry, are in the output
/// too, or what they say is.
fn data_survives(source: &Scan, output: &Scan, accepted: &Losses) -> Result<(), String> {
    let data = |s: &Scan, tag: &str| {
        s.kind("data")
            .filter(|d| d.tag == tag && d.first.is_some())
            .count()
    };
    for track in source.kind("data").filter(|d| d.first.is_some()) {
        let survives = match track.tag.as_str() {
            // Matroska keeps the timecode as a tag instead of a track.
            "tmcd" if track.timecode.is_some() => output
                .streams
                .iter()
                .map(|s| &s.timecode)
                .chain([&output.timecode])
                .any(|t| *t == track.timecode),
            // The track MP4 keeps chapter names in.
            "text" if source.chapters > 0 => {
                output.chapters >= source.chapters || accepted.contains(&Loss::Chapters)
            }
            tag => data(output, tag) >= data(source, tag),
        };
        if !survives {
            // MPEG-TS has numbers where MP4 has four letters.
            let name = if track.tag.starts_with('[') {
                &track.codec
            } else {
                &track.tag
            };
            return Err(format!("the output loses a data track ({name})"));
        }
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
            "format=format_name,duration,start_time:stream=index,codec_name,codec_type,pix_fmt,color_transfer,profile,sample_rate,codec_tag_string,channels,channel_layout,duration,start_time\
             :stream_tags=DURATION,timecode,mimetype:stream_disposition=attached_pic\
             :packet=stream_index,pts_time,dts_time,duration_time,size\
             :format_tags=timecode:chapter=id",
        )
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
/// each as its number among the subtitle tracks of the source and the output.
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
        .filter(|((_, a), (_, b))| a.codec != b.codec && !bitmap(a))
        .map(|((n, _), (m, _))| (n, m))
        .collect()
}

/// Decode the whole source and throw the result away.
async fn decode(
    check: &Check<'_>,
    source: &Scan,
    output: &Scan,
    control: &dyn BatchControl,
    sink: &dyn EventSink,
) -> Result<(), String> {
    let mut cmd = crate::ffmpeg::ffmpeg_command();
    cmd.args(["-v", "error", "-nostdin", "-nostats", "-progress", "pipe:1"]);
    if check.threads > 0 {
        cmd.args(["-threads", &check.threads.to_string()]);
    }
    cmd.arg("-i").arg(check.source).args([
        "-map", "0:V?", "-map", "0:a?", "-map", "0:s?", "-c:s", "copy",
    ]);
    // Text that was converted for the output is decoded here too: a line
    // ffmpeg cannot read is left out of the output without failing it.
    for (n, _) in converted_text_subtitles(source, output) {
        cmd.args([format!("-c:s:{n}"), "ass".to_string()]);
    }
    cmd.args(["-f", "null", "-"]);
    below_normal(&mut cmd, check.low_priority);
    let mut meter = Meter::new(check, sink, "Checking the original");
    let error = run(cmd, check.low_priority, control, |line| {
        meter.progress(line)
    })
    .await?;
    match error {
        Some(error) => Err(format!("read errors in the original: {error}")),
        None => Ok(()),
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
        assert!(compare(&source, &output(6.0), false, &Losses::new()).is_ok());
        assert!(compare(&source, &output(4.0), false, &Losses::new()).is_err());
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
        assert!(compare(&source, &kept, false, &Losses::new()).is_ok());
        // Without its cover the output has every video track, but not every file.
        let lost = compare(
            &source,
            &scan(&["stream|index=0|codec_type=video"]),
            false,
            &Losses::new(),
        );
        assert_eq!(lost.unwrap_err(), "the output has 0 of 1 attached files");
    }

    #[test]
    fn muxer_timestamp_lines_are_not_input_errors() {
        assert_eq!(input_error("[null @ 0x1] non monotonically"), None);
        assert_eq!(
            input_error("[matroska,webm @ 0x1] File ended prematurely").as_deref(),
            Some("File ended prematurely")
        );
    }

    #[test]
    fn an_accepted_loss_excuses_nothing_else() {
        let source = scan(&[
            "stream|index=0|codec_type=video",
            "stream|index=1|codec_type=audio",
            "stream|index=2|codec_type=subtitle|codec_name=hdmv_pgs_subtitle",
        ]);
        let accepted = Losses::from([Loss::PictureSubtitles]);
        let whole = scan(&[
            "stream|index=0|codec_type=video",
            "stream|index=1|codec_type=audio",
        ]);
        assert!(compare(&source, &whole, false, &accepted).is_ok());
        assert!(compare(&source, &whole, false, &Losses::new()).is_err());
        let silent = scan(&["stream|index=0|codec_type=video"]);
        assert!(compare(&source, &silent, false, &accepted).is_err());
    }

    #[test]
    fn object_sound_that_goes_missing_keeps_the_original() {
        let video = "stream|index=0|codec_name=hevc|codec_type=video";
        let atmos = "stream|index=1|codec_name=truehd|codec_type=audio\
                     |profile=Dolby TrueHD + Dolby Atmos|sample_rate=48000|channels=8";
        let plain = "stream|index=1|codec_name=eac3|codec_type=audio\
                     |profile=unknown|sample_rate=48000|channels=8";
        let had = scan(&[video, atmos]);
        assert!(compare(&had, &scan(&[video, atmos]), false, &Losses::new()).is_ok());
        let lost = scan(&[video, plain]);
        assert!(compare(&had, &lost, false, &Losses::new()).is_err());
        let accepted = Losses::from([Loss::ObjectAudio]);
        assert!(compare(&had, &lost, false, &accepted).is_ok());
    }

    #[test]
    fn accepting_the_loss_of_attached_files_keeps_the_cover() {
        let source = scan(&[
            "stream|index=0|codec_type=video",
            "stream|index=1|codec_type=attachment",
            "stream|index=2|codec_type=video|disposition:attached_pic=1",
        ]);
        assert!(source.streams.iter().any(|s| s.cover_art));
        let bare = scan(&["stream|index=0|codec_type=video"]);
        let accepted = Losses::from([Loss::Attachments]);
        assert!(compare(&source, &bare, false, &accepted).is_err());
    }

    #[test]
    fn accepting_fewer_steps_excuses_only_the_depth_that_cannot_be_written() {
        assert!(depth_excused(12, 10, false));
        assert!(depth_excused(16, 10, false));
        assert!(!depth_excused(12, 8, false));
        assert!(!depth_excused(10, 8, false));
        assert!(!depth_excused(8, 8, false));
        assert!(depth_excused(10, 8, true));
        assert!(!depth_excused(8, 8, true));
    }

    #[test]
    fn accepting_fewer_speakers_excuses_only_what_the_encode_cannot_hold() {
        // 7.1 into E-AC-3 keeps the bass channel.
        assert_eq!(channels_owed(8, 8, "eac3", true), 6);
        // Without one, 5.0 is all it holds.
        assert_eq!(channels_owed(6, 6, "eac3", false), 5);
        assert_eq!(channels_owed(6, 6, "eac3", true), 6);
        // Two at the start and six later: the encode is set up for two.
        assert_eq!(channels_owed(2, 6, "aac", true), 2);
        // Nothing to lose.
        assert_eq!(channels_owed(6, 6, "aac", false), 6);
    }
}
