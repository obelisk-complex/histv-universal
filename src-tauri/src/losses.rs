//! Extra data a conversion can be known to drop before it runs. Replacing or
//! deleting an original that would lose some is the user's choice. Broken
//! output is never listed here: it always keeps the original.

use crate::encoder::{BatchSettings, EncoderInfo};
use crate::events::{BatchControl, EventSink};
use crate::queue::QueueItem;
use std::collections::BTreeSet;
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Loss {
    Colour,
    Captions,
    Transparency,
    SubtitleStyle,
    ForcedMarks,
    PictureSubtitles,
    Tags,
    Hdr,
    HdrStatic,
    ObjectAudio,
    AudioRate,
    DolbyVision,
    Hdr10Plus,
    Layout,
    DataTracks,
    Attachments,
    Cover,
    Chapters,
    Channels,
    PictureSize,
    PictureShape,
    SampleRate,
    Resampled,
    BitDepth,
    SubtitleLines,
    FieldOrder,
}

impl Loss {
    /// What is seen or heard in the new file.
    pub fn name(self) -> &'static str {
        match self {
            Loss::Colour => "Coloured text and sharp coloured edges look blurred",
            Loss::Captions => "Closed captions are gone",
            Loss::Transparency => "See-through areas turn solid",
            Loss::SubtitleStyle => "Subtitles lose their fonts, colours and positions",
            Loss::ForcedMarks => "Subtitles for foreign speech no longer show on their own",
            Loss::PictureSubtitles => "Picture subtitles are gone",
            Loss::Tags => "Some track names, languages or file details are gone",
            Loss::Hdr => "HDR brightness and colour are converted to standard range",
            Loss::HdrStatic => "The HDR brightness limits that screens adjust to are gone",
            Loss::ObjectAudio => "Dolby Atmos or DTS:X sound placement, such as overhead, is gone",
            Loss::AudioRate => "High-resolution sound is converted to a lower sample rate",
            Loss::DolbyVision => "Dolby Vision brightness and colour adjustments are gone",
            Loss::Hdr10Plus => "HDR10+ scene-by-scene brightness is gone",
            Loss::Layout => "Players no longer show it as 3D or 360-degree",
            Loss::DataTracks => "Extra data, such as camera position records, is gone",
            Loss::Attachments => "Attached files, such as fonts, are gone",
            Loss::Cover => "The cover picture is gone",
            Loss::Chapters => "Chapter marks are gone or move",
            Loss::Channels => "Surround sound plays on fewer speakers",
            Loss::PictureSize => {
                "Where the picture size changes, later parts are resized to the first size"
            }
            Loss::PictureShape => {
                "Where the picture shape changes, later parts look stretched or squashed"
            }
            Loss::SampleRate => {
                "After the sound's sample rate changes, it plays at the wrong speed and pitch"
            }
            Loss::Resampled => {
                "Where the sound's sample rate changes, later parts are converted to the first rate"
            }
            Loss::BitDepth => "Smooth colour gradients may show bands",
            Loss::SubtitleLines => "Some subtitle lines disappear early or do not show",
            Loss::FieldOrder => "Where the field order changes, movement judders",
        }
    }
}

pub type Losses = BTreeSet<Loss>;

pub fn list(losses: &Losses) -> String {
    let names: Vec<&str> = losses.iter().map(|l| l.name()).collect();
    names.join("; ")
}

/// Whether the base layer of a Dolby Vision file is a picture on its own.
/// Without one, dropping Dolby Vision breaks the output, which is never a
/// choice: profile 5, and any stream whose record names no compatible base.
pub fn dovi_base_stands(profile: u8, compat: Option<u8>) -> bool {
    profile != 5 && matches!(compat, Some(1 | 2 | 4 | 6))
}

/// Whether every one of `lost` was accepted for the source at `path`.
pub fn listed(settings: &BatchSettings, path: &str, lost: &Losses) -> bool {
    let Some(listed) = &settings.listed_losses else {
        return true;
    };
    listed
        .get(path)
        .is_some_and(|names| lost.iter().all(|l| names.iter().any(|n| n == l.name())))
}

/// Whether the batch would remove or write over originals.
pub fn originals_at_stake(settings: &BatchSettings) -> bool {
    settings.output_mode == "replace" || settings.delete_source
}

/// What converting `item` is known to drop. A probe that fails names nothing,
/// and the check after the encode still refuses whatever is missing.
pub async fn predict(
    item: &QueueItem,
    settings: &BatchSettings,
    encoders: &[EncoderInfo],
    step: &str,
    control: &dyn BatchControl,
    sink: &dyn EventSink,
) -> Losses {
    let mut found = Losses::new();
    let mut probe = item.probe.clone();
    crate::encoder::repair_bitrate(&item.full_path, &mut probe);
    let probe = &probe;
    let path = Path::new(&item.full_path);
    if matches!(probe.video_codec.as_str(), "gif" | "apng" | "webp") {
        return found;
    }
    let source_ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let mut resolved =
        crate::encoder::resolve_file_settings(&probe.video_codec, &source_ext, settings, encoders);
    let preserve_hdr = settings.pix_fmt == "p010le";
    let ext = crate::encoder::resolve_output_ext(&item.full_path, probe, settings, preserve_hdr);
    let mp4 = ext == "mp4";
    let compat = settings.compatibility_mode;
    let tonemaps = probe.is_hdr && (!preserve_hdr || compat);
    // The Dolby Vision pipeline keeps HDR whatever else is set, and writes
    // HEVC.
    let caps = crate::dovi_tools::capabilities();
    let dovi_pipeline = probe.dovi_profile.is_some()
        && caps.can_process_dovi
        && caps.can_package_dovi_mp4
        && preserve_hdr
        && !compat;
    let family = if dovi_pipeline {
        "hevc"
    } else {
        &resolved.source_family
    };
    let encodes = !crate::encoder::copies_video(&item.full_path, probe, family, settings);

    // The answers about interlaced and full colour files change the encoder.
    let interlaced = encodes
        && matches!(
            crate::fidelity::fields_throughout(
                path,
                settings.threads,
                settings.low_priority,
                probe.duration_secs,
                step,
                control,
                sink,
            )
            .await,
            Ok(Some(_))
        );
    if interlaced && resolved.codec_family != "h264" && settings.interlaced != "keep-codec" {
        if settings.interlaced == "skip" {
            return found;
        }
        resolved.codec_family = "h264".into();
        resolved.encoder_name = crate::encoder::software_fallback("h264").into();
    }
    if settings.full_colour == "preserve"
        && crate::fidelity::more_colour_than_420(&probe.pix_fmt)
        && resolved.codec_family != "av1"
    {
        resolved.encoder_name = crate::encoder::software_fallback(&resolved.codec_family).into();
    }
    let codec = resolved.codec_family.as_str();

    // The encode writes one field order throughout. A codec that drops the
    // interlacing altogether has been chosen over that.
    if interlaced && (codec == "h264" || settings.interlaced != "keep-codec") {
        let orders = crate::completeness::field_orders(
            path,
            settings.threads,
            settings.low_priority,
            probe.duration_secs,
            step,
            control,
            sink,
        )
        .await;
        if orders.is_ok_and(|o| o.len() > 1) {
            found.insert(Loss::FieldOrder);
        }
    }

    if tonemaps && !dovi_pipeline {
        found.insert(Loss::Hdr);
    }

    if encodes {
        let sdr = !preserve_hdr || compat;
        let tier1 = probe.dovi_profile.is_some()
            && caps.can_process_dovi
            && caps.can_package_dovi_mp4
            && !sdr;
        // The packaged file holds one video and one audio track.
        let packaged = tier1 && !extra_tracks(path).await;
        if probe
            .dovi_profile
            .is_some_and(|p| !packaged && dovi_base_stands(p, probe.dovi_bl_compat_id))
        {
            found.insert(Loss::DolbyVision);
        }
        if probe.has_hdr10plus && (sdr || tier1 || codec != "hevc" || !caps.can_process_hdr10plus) {
            found.insert(Loss::Hdr10Plus);
        }
    }

    if probe.is_hdr && !tonemaps && encodes {
        let (mut encoder, pix_fmt) =
            crate::encoder::hdr_encode_as(probe, &resolved, &settings.full_colour);
        // The Dolby Vision pipeline writes HEVC.
        if dovi_pipeline && codec != "hevc" {
            encoder = "libx265".into();
        }
        let how = crate::encoder::HdrTrial {
            encoder: &encoder,
            ext,
            pix_fmt,
            threads: settings.threads,
            low_priority: settings.low_priority,
        };
        let plan = crate::encoder::hdr_static_plan(&item.full_path, &how, control).await;
        if !plan.kept {
            found.insert(Loss::HdrStatic);
        }
    }

    let streams = streams(path).await;
    foresee_sound(probe, &resolved.audio_strategy, ext, &streams, &mut found);
    foresee_dovi(path, probe, ext, &streams, &mut found).await;
    let audio = audio_plan(probe, &resolved.audio_strategy, ext, &streams);
    if mp4 {
        if !compat {
            subtitle_lines(path, &streams, control, &mut found).await;
        }
        subtitle_styles(path, &streams, control, &mut found).await;
    }
    let scan = crate::completeness::Foresee {
        path,
        // A copy keeps every picture as it is.
        picture: encodes,
        restated: matches!(probe.video_codec.as_str(), "h264" | "mpeg2video")
            && matches!(source_ext.as_str(), "mp4" | "mov" | "m4v" | "mkv" | "webm"),
        compat,
        audio: &audio,
        threads: settings.threads,
        low_priority: settings.low_priority,
        step,
        duration_secs: probe.duration_secs,
    };
    scan.changes(control, sink, &mut found).await;
    for stream in &streams {
        let of = |key: &str| stream[key].as_str().unwrap_or_default();
        let set = |key: &str| stream["disposition"][key].as_u64() == Some(1);
        match of("codec_type") {
            "video" if !set("attached_pic") => {
                if encodes && codec == "av1" && stream["closed_captions"].as_u64() == Some(1) {
                    found.insert(Loss::Captions);
                }
            }
            "subtitle" => {
                let bitmap = crate::completeness::BITMAP_SUBTITLES.contains(&of("codec_name"));
                if mp4 && bitmap {
                    found.insert(Loss::PictureSubtitles);
                }
                if mp4 && matches!(of("codec_name"), "ass" | "ssa") {
                    found.insert(Loss::SubtitleStyle);
                }
                let caps = crate::dovi_tools::capabilities();
                if mp4
                    && !bitmap
                    && set("forced")
                    && !caps.can_package_dovi_mp4
                    && !crate::subtitles::ffmpeg_writes_forced_mark().await
                {
                    found.insert(Loss::ForcedMarks);
                }
            }
            "data" if !matches!(of("codec_tag_string"), "tmcd" | "text") => {
                found.insert(Loss::DataTracks);
            }
            "attachment" if mp4 => {
                found.insert(Loss::Attachments);
            }
            _ => {}
        }
    }

    if !encodes {
        trial(path, &streams, ext, &mut found).await;
        return found;
    }
    // Compatibility mode writes 4:2:0, and no processor encoder here keeps
    // full colour in AV1.
    if (compat || codec == "av1") && crate::fidelity::more_colour_than_420(&probe.pix_fmt) {
        found.insert(Loss::Colour);
    }
    let see_through =
        async { Ok(crate::fidelity::transparency_source(path, &probe.pix_fmt, control).await) };
    let see_through = crate::completeness::once(path, "alpha".into(), control, see_through);
    if see_through.await.unwrap_or(false) {
        found.insert(Loss::Transparency);
    }
    trial(path, &streams, ext, &mut found).await;
    found
}

/// What a Dolby Vision file loses because no second pass is made over it.
async fn foresee_dovi(
    path: &Path,
    probe: &crate::probe::ProbeResult,
    ext: &str,
    streams: &[serde_json::Value],
    found: &mut Losses,
) {
    if probe.dovi_profile.is_none() {
        return;
    }
    let cover = |s: &serde_json::Value| s["disposition"]["attached_pic"].as_u64() == Some(1);
    if streams.iter().any(cover) {
        found.insert(Loss::Cover);
    }
    let late = crate::tags::read(path).await.is_ok_and(|tags| {
        tags.chapters
            .first()
            .is_some_and(|c| c.start > crate::tags::CHAPTER_TOLERANCE_SECS)
    });
    if ext == "mp4" && late {
        found.insert(Loss::Chapters);
    }
}

/// The highest sample rate an audio encoder writes, where it has a limit.
fn highest_rate(encoder: &str) -> Option<u64> {
    match encoder {
        "aac" => Some(96_000),
        "ac3" | "eac3" | "libopus" | "opus" | "mp3" | "libmp3lame" | "mp2" => Some(48_000),
        _ => None,
    }
}

/// Whether ffprobe's profile names sound placed by object: Dolby Atmos or
/// DTS:X. ffmpeg before 6.1 names neither.
pub(crate) fn object_audio(profile: &str) -> bool {
    profile.contains("Atmos") || profile.contains("DTS:X")
}

/// What re-encoding a sound track drops of it.
fn foresee_sound(
    probe: &crate::probe::ProbeResult,
    strategy: &crate::encoder::AudioStrategy,
    ext: &str,
    streams: &[serde_json::Value],
    found: &mut Losses,
) {
    for track in audio_plan(probe, strategy, ext, streams) {
        if track.to == "copy" {
            continue;
        }
        let stream = streams
            .iter()
            .find(|s| s["index"].as_u64() == Some(track.index));
        let of = |key: &str| stream.and_then(|s| s[key].as_str()).unwrap_or_default();
        if object_audio(of("profile")) {
            found.insert(Loss::ObjectAudio);
        }
        let rate: u64 = of("sample_rate").parse().unwrap_or(0);
        if highest_rate(&track.to).is_some_and(|most| rate > most) {
            found.insert(Loss::AudioRate);
        }
    }
}

/// How each audio track is written, as the encode itself decides it.
fn audio_plan(
    probe: &crate::probe::ProbeResult,
    strategy: &crate::encoder::AudioStrategy,
    ext: &str,
    streams: &[serde_json::Value],
) -> Vec<crate::completeness::Track> {
    let (_, args) =
        crate::encoder::build_audio_args_from_probe(&probe.audio_streams, strategy, ext, &Quiet);
    let written = args.chunks(2).filter(|pair| pair[0].starts_with("-c:a"));
    let had = streams.iter().filter(|s| s["codec_type"] == "audio");
    had.zip(written)
        .enumerate()
        .map(|(n, (stream, pair))| crate::completeness::Track {
            n,
            index: stream["index"].as_u64().unwrap_or_default(),
            channels: stream["channels"].as_u64().unwrap_or_default(),
            lfe: crate::probe::has_lfe(
                stream["channel_layout"].as_str().unwrap_or(""),
                stream["channels"].as_u64().unwrap_or_default(),
            ),
            aac: stream["codec_name"] == "aac",
            to: pair[1].clone(),
        })
        .collect()
}

/// MP4 cuts a text subtitle line short when the next starts over it.
async fn subtitle_lines(
    path: &Path,
    streams: &[serde_json::Value],
    control: &dyn BatchControl,
    found: &mut Losses,
) {
    let text: Vec<usize> = streams
        .iter()
        .filter(|s| s["codec_type"] == "subtitle")
        .enumerate()
        .filter(|(_, s)| {
            let codec = s["codec_name"].as_str().unwrap_or_default();
            codec != "mov_text" && !crate::completeness::BITMAP_SUBTITLES.contains(&codec)
        })
        .map(|(n, _)| n)
        .collect();
    if text.is_empty() {
        return;
    }
    let cut = async {
        let tracks = crate::subtitles::extract(path, &text, control).await?;
        Ok(tracks.iter().any(|cues| crate::subtitles::overlap(cues)))
    };
    let cut = crate::completeness::once(path, "overlap".into(), control, cut);
    if cut.await.unwrap_or(false) {
        found.insert(Loss::SubtitleLines);
    }
}

/// MP4 timed text has no place for where a line goes, or what colour it is.
async fn subtitle_styles(
    path: &Path,
    streams: &[serde_json::Value],
    control: &dyn BatchControl,
    found: &mut Losses,
) {
    let text: Vec<(usize, String)> = streams
        .iter()
        .filter(|s| s["codec_type"] == "subtitle")
        .map(|s| s["codec_name"].as_str().unwrap_or_default().to_string())
        .enumerate()
        .collect();
    let styled = async { crate::subtitles::styled(path, &text, control).await };
    let styled = crate::completeness::once(path, "styled".into(), control, styled);
    if styled.await.unwrap_or(false) {
        found.insert(Loss::SubtitleStyle);
    }
}

/// Whether a source has more than a video and an audio track, or chapters,
/// which an encode keeps in a track of their own.
async fn extra_tracks(path: &Path) -> bool {
    let streams = streams(path).await;
    let of = |kind: &str| streams.iter().filter(|s| s["codec_type"] == kind).count();
    let chapters = || async {
        crate::tags::read(path)
            .await
            .is_ok_and(|t| !t.chapters.is_empty())
    };
    of("audio") > 1 || of("subtitle") > 0 || chapters().await
}

async fn streams(path: &Path) -> Vec<serde_json::Value> {
    let mut cmd = crate::ffmpeg::ffprobe_command();
    cmd.args(["-v", "error", "-of", "json", "-show_entries"])
        .arg(
            "stream=index,codec_type,codec_name,codec_tag_string,closed_captions,channels,channel_layout,profile,sample_rate\
             :stream_disposition=forced,attached_pic",
        )
        .arg(path)
        .kill_on_drop(true);
    let limit = crate::fidelity::PROBE_LIMIT;
    let Ok(Ok(out)) = tokio::time::timeout(limit, cmd.output()).await else {
        return Vec::new();
    };
    serde_json::from_slice::<serde_json::Value>(&out.stdout)
        .ok()
        .and_then(|mut v| v["streams"].as_array_mut().map(std::mem::take))
        .unwrap_or_default()
}

/// Copies the first second into the output's container, and names the tags and
/// layout that did not come through.
async fn trial(path: &Path, streams: &[serde_json::Value], ext: &str, found: &mut Losses) {
    let mp4 = ext == "mp4";
    let Ok(source) = crate::tags::read(path).await else {
        return;
    };
    let out = std::env::temp_dir().join(format!(
        "{}.{ext}",
        crate::output_install::unique_name("histv-trial")
    ));
    let _cleanup = crate::encoder::RemoveOnDrop(Some(out.clone()));
    let mut cmd = crate::ffmpeg::ffmpeg_command();
    cmd.args(["-nostdin", "-v", "error", "-y", "-i"])
        .arg(path)
        .args(["-map", "0:V:0", "-map", "0:a?", "-map", "0:s?"]);
    let subtitles = streams.iter().filter(|s| s["codec_type"] == "subtitle");
    for (n, stream) in subtitles.enumerate() {
        let codec = stream["codec_name"].as_str().unwrap_or_default();
        if mp4 && crate::completeness::BITMAP_SUBTITLES.contains(&codec) {
            cmd.args(["-map".to_string(), format!("-0:s:{n}")]);
        }
    }
    cmd.args(["-c:v", "copy", "-c:a", "aac", "-t", "1"]);
    cmd.args(["-c:s", if mp4 { "mov_text" } else { "copy" }]);
    cmd.args(crate::tags::carry_args(&source, mp4));
    cmd.args(["-strict", "unofficial"]).arg(&out);
    cmd.kill_on_drop(true);
    let limit = crate::fidelity::PROBE_LIMIT;
    let Ok(Ok(done)) = tokio::time::timeout(limit, cmd.output()).await else {
        return;
    };
    if !done.status.success() {
        return;
    }
    let Ok(copy) = crate::tags::read(&out).await else {
        return;
    };
    // Chapters are cut by the trial, and forced marks are set after the encode.
    let mut wanted = source.accepting(&Losses::from([Loss::ForcedMarks, Loss::PictureSubtitles]));
    wanted.chapters.clear();
    if crate::tags::survive(&wanted, &copy).is_err()
        || (source.mp4 && crate::atoms::survive(path, &out).is_err())
    {
        found.insert(Loss::Tags);
    }
    if crate::fidelity::layout_lost(path, &out).await.is_err() {
        found.insert(Loss::Layout);
    }
}

/// Choosing the audio arguments here logs nothing.
struct Quiet;

impl EventSink for Quiet {
    fn log(&self, _: &str) {}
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_covers_the_listed_files_and_losses_only() {
        let mut settings = crate::test_helpers::default_settings();
        let lost = Losses::from([Loss::Tags, Loss::Captions]);
        assert!(listed(&settings, "/v/a.mkv", &lost));
        let names = vec![Loss::Tags.name().to_string()];
        settings.listed_losses = Some([("/v/a.mkv".to_string(), names)].into());
        assert!(listed(&settings, "/v/a.mkv", &Losses::from([Loss::Tags])));
        assert!(!listed(&settings, "/v/a.mkv", &lost));
        assert!(!listed(
            &settings,
            "/v/added.mkv",
            &Losses::from([Loss::Tags])
        ));
    }

    #[test]
    fn object_sound_is_lost_only_where_the_track_is_re_encoded() {
        let mut probe = crate::test_helpers::synthetic_probe("hevc", 10.0, 60.0, false);
        probe.audio_streams = vec![crate::queue::AudioStreamInfo {
            index: 0,
            codec: "eac3".into(),
            bitrate_kbps: 768,
            wide_lfe: false,
        }];
        let found = |cap_kbps, profile: &str| {
            let streams = [serde_json::json!({
                "index": 1, "codec_type": "audio", "codec_name": "eac3",
                "profile": profile, "sample_rate": "48000", "channels": 8
            })];
            let strategy = crate::encoder::AudioStrategy::CopyCapped { cap_kbps };
            let mut found = Losses::new();
            foresee_sound(&probe, &strategy, "mkv", &streams, &mut found);
            found
        };
        let atmos = "Dolby Digital Plus + Dolby Atmos";
        assert_eq!(found(640, atmos), Losses::from([Loss::ObjectAudio]));
        assert!(found(1024, atmos).is_empty());
        assert!(found(640, "unknown").is_empty());
        assert!(object_audio("DTS-HD MA + DTS:X") && !object_audio("DTS-HD MA"));
    }

    #[test]
    fn only_a_base_that_stands_alone_makes_dolby_vision_a_choice() {
        assert!(dovi_base_stands(8, Some(1)));
        assert!(dovi_base_stands(8, Some(4)));
        assert!(dovi_base_stands(7, Some(6)));
        assert!(!dovi_base_stands(5, Some(1)));
        assert!(!dovi_base_stands(10, Some(0)));
        assert!(!dovi_base_stands(8, None));
    }
}
