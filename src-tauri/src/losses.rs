//! Extra data a conversion can be known to drop before it runs. Replacing or
//! deleting an original that would lose some is the user's choice. Broken
//! output is never listed here: it always keeps the original.

use crate::encoder::{BatchSettings, EncoderInfo};
use crate::events::BatchControl;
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
    DolbyVision,
    Hdr10Plus,
    Layout,
    DataTracks,
    Attachments,
}

impl Loss {
    pub fn name(self) -> &'static str {
        match self {
            Loss::Colour => "colour detail",
            Loss::Captions => "closed captions",
            Loss::Transparency => "transparency",
            Loss::SubtitleStyle => "subtitle styling",
            Loss::ForcedMarks => "forced subtitle marks",
            Loss::PictureSubtitles => "picture subtitles",
            Loss::Tags => "track names and tags",
            Loss::DolbyVision => "Dolby Vision",
            Loss::Hdr10Plus => "HDR10+",
            Loss::Layout => "3D or spherical layout",
            Loss::DataTracks => "data tracks",
            Loss::Attachments => "attached files",
        }
    }
}

pub type Losses = BTreeSet<Loss>;

pub fn list(losses: &Losses) -> String {
    let names: Vec<&str> = losses.iter().map(|l| l.name()).collect();
    names.join(", ")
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
) -> Losses {
    let mut found = Losses::new();
    let probe = &item.probe;
    let path = Path::new(&item.full_path);
    if matches!(probe.video_codec.as_str(), "gif" | "apng" | "webp") {
        return found;
    }
    let source_ext = path
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let resolved =
        crate::encoder::resolve_file_settings(&probe.video_codec, &source_ext, settings, encoders);
    let preserve_hdr = settings.pix_fmt == "p010le";
    let ext = crate::encoder::resolve_output_ext(
        &item.full_path,
        probe,
        settings,
        preserve_hdr,
        encoders,
    );
    let mp4 = ext == "mp4";
    let compat = settings.compatibility_mode;
    let encodes = compat || !crate::encoder::copies_video(probe, &resolved.source_family, settings);
    let codec = resolved.codec_family.as_str();

    if encodes {
        let caps = crate::dovi_tools::capabilities();
        let sdr = !preserve_hdr || compat;
        let encoder = resolved.encoder_name.as_str();
        if let Some(profile) = probe.dovi_profile {
            let route = crate::encoder::dovi_route_for_encoder(
                profile,
                encoder,
                codec,
                encoders,
                &crate::encoder::ffmpeg_caps_for(probe.x265_refuses_dovi),
                caps.can_process_dovi && caps.can_package_dovi_mp4,
                !sdr,
                crate::encoder::vaapi_dv_env_allowed(),
            );
            if sdr || !route.keeps_dovi() {
                found.insert(Loss::DolbyVision);
            }
        }
        if probe.has_hdr10plus
            && (sdr || crate::encoder::hdr10plus_preflight_issue(probe, encoder).is_some())
        {
            found.insert(Loss::Hdr10Plus);
        }
    }

    let streams = streams(path).await;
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
                if mp4 && !compat && matches!(of("codec_name"), "ass" | "ssa") {
                    found.insert(Loss::SubtitleStyle);
                }
                let caps = crate::dovi_tools::capabilities();
                if mp4 && !bitmap && set("forced") && !caps.can_package_dovi_mp4 {
                    found.insert(Loss::ForcedMarks);
                }
            }
            "data" if !matches!(of("codec_tag_string"), "tmcd" | "text") => {
                found.insert(Loss::DataTracks);
            }
            "attachment" if mp4 && !compat => {
                found.insert(Loss::Attachments);
            }
            _ => {}
        }
    }

    if !encodes {
        trial(path, &streams, ext, &mut found).await;
        return found;
    }
    // No processor encoder here keeps full colour in AV1.
    if !compat && codec == "av1" && crate::fidelity::full_colour(&probe.pix_fmt) {
        found.insert(Loss::Colour);
    }
    if crate::fidelity::transparency_source(path, &probe.pix_fmt, &Uninterrupted).await {
        found.insert(Loss::Transparency);
    }
    trial(path, &streams, ext, &mut found).await;
    found
}

async fn streams(path: &Path) -> Vec<serde_json::Value> {
    let mut cmd = crate::ffmpeg::ffprobe_command();
    cmd.args(["-v", "error", "-of", "json", "-show_entries"])
        .arg(
            "stream=codec_type,codec_name,codec_tag_string,closed_captions\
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
    let _cleanup = crate::output_install::RemoveOnDrop(Some(out.clone()));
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

/// The look ahead of a batch has no batch to cancel or pause.
struct Uninterrupted;

impl BatchControl for Uninterrupted {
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
        "no".into()
    }
    fn hw_fallback_offered(&self) -> bool {
        false
    }
    fn set_hw_fallback_offered(&self) {}
    fn fallback_prompt(&self, _: &str) -> String {
        "no".into()
    }
}
