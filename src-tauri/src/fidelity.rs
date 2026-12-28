//! What a re-encode can lose without saying so: colour detail, interlacing,
//! transparency and 3D or spherical layout.

use std::path::Path;
use std::process::Stdio;

use crate::encoder::BatchSettings;
use crate::queue::QueueItem;

/// Whether every pixel has its own colour sample.
pub fn full_colour(pix_fmt: &str) -> bool {
    ["yuv444", "yuvj444", "yuva444", "gbr"]
        .iter()
        .any(|p| pix_fmt.starts_with(p))
}

/// The codec a file will be encoded as. A forced encoder says more than the
/// family, which may still be the source's.
pub fn codec_of(resolved: &crate::encoder::ResolvedFileSettings) -> &'static str {
    let name = &resolved.encoder_name;
    if name.contains("av1") {
        "AV1"
    } else if name.contains("264") {
        "H.264"
    } else {
        "HEVC"
    }
}

/// Whether the pixel format has room for transparency.
fn has_alpha_plane(pix_fmt: &str) -> bool {
    [
        "rgba", "bgra", "argb", "abgr", "yuva", "ya8", "ya16", "pal8", "gbrap",
    ]
    .iter()
    .any(|p| pix_fmt.starts_with(p))
}

async fn probe(path: &Path, entries: &str) -> String {
    let mut cmd = crate::ffmpeg::ffprobe_command();
    cmd.args([
        "-v",
        "error",
        "-select_streams",
        "V:0",
        "-show_entries",
        entries,
    ])
    .args(["-of", "compact"])
    .arg(path);
    match cmd.output().await {
        Ok(out) => String::from_utf8_lossy(&out.stdout).into_owned(),
        Err(_) => String::new(),
    }
}

/// Whether the video is stored as interlaced.
pub async fn interlaced(path: &Path) -> bool {
    let out = probe(path, "stream=field_order").await;
    ["tt", "bb", "tb", "bt"]
        .iter()
        .any(|order| out.contains(&format!("field_order={order}")))
}

/// Whether any pixel of the video lets something behind it show.
async fn see_through(path: &Path) -> Result<bool, String> {
    let mut cmd = crate::ffmpeg::ffmpeg_command();
    cmd.args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-map", "0:V:0", "-vf"])
        .arg(
            "alphaextract,format=gray,signalstats,\
             metadata=mode=print:key=lavfi.signalstats.YMIN:file=-",
        )
        .args(["-f", "null", "-"])
        .stdin(Stdio::null());
    let out = cmd
        .output()
        .await
        .map_err(|e| format!("the check could not run: {e}"))?;
    if !out.status.success() {
        return Err("its transparency could not be checked".into());
    }
    Ok(String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.strip_prefix("lavfi.signalstats.YMIN="))
        .any(|v| v.trim() != "255"))
}

/// Why the output may not stand for a source with transparency.
pub async fn transparency_lost(
    source: &Path,
    source_pix_fmt: &str,
    output: &Path,
    output_pix_fmt: &str,
) -> Result<(), String> {
    let lost = || Err("the output loses the transparency".to_string());
    // ffmpeg's VP8 and VP9 decoders pass over a WebM alpha channel.
    let webm_alpha = probe(source, "stream_tags=alpha_mode")
        .await
        .contains("alpha_mode=1");
    if webm_alpha {
        return lost();
    }
    if !has_alpha_plane(source_pix_fmt) || !see_through(source).await? {
        return Ok(());
    }
    if has_alpha_plane(output_pix_fmt) && see_through(output).await? {
        return Ok(());
    }
    lost()
}

/// Why the output may not stand for a 3D or spherical source.
pub async fn layout_lost(source: &Path, output: &Path) -> Result<(), String> {
    let had = probe(source, "stream_side_data=side_data_type").await;
    let mut has = None;
    for (kind, name) in [("Stereo 3D", "3D"), ("Spherical Mapping", "spherical")] {
        if had.contains(kind) {
            if has.is_none() {
                has = Some(probe(output, "stream_side_data=side_data_type").await);
            }
            if !has.as_deref().unwrap_or_default().contains(kind) {
                return Err(format!("the output loses the {name} layout"));
            }
        }
    }
    Ok(())
}

/// Arguments that stop the encoder or container dropping what the source has.
/// `args` ends with the output path.
pub fn keep_args(args: &mut Vec<String>, interlaced: bool) {
    let has = |args: &[String], value: &str| args.iter().any(|a| a == value);
    let mut add: Vec<&str> = Vec::new();
    // Newer builds of libx265 drop closed captions unless asked.
    if has(args, "libx265") {
        add.extend(["-a53cc", "1"]);
    }
    if interlaced && has(args, "libx264") {
        add.extend(["-flags", "+ildct+ilme"]);
    }
    // MP4 takes the 3D and spherical boxes only when asked.
    if args.last().is_some_and(|o| o.ends_with(".mp4")) && !has(args, "-strict") {
        add.extend(["-strict", "unofficial"]);
    }
    let at = args.len().saturating_sub(1);
    args.splice(at..at, add.into_iter().map(String::from));
}

/// What a batch has to ask about before it starts.
#[derive(Debug, Default, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Questions {
    /// Full colour files a graphics card encoder would reduce.
    pub colour_files: usize,
    /// Interlaced files headed for HEVC or AV1.
    pub interlaced_files: usize,
    /// "HEVC", "AV1" or "HEVC or AV1".
    pub interlaced_codec: String,
}

pub async fn questions(
    queue: &[QueueItem],
    settings: &BatchSettings,
    encoders: &[crate::encoder::EncoderInfo],
) -> Questions {
    let mut found = Questions::default();
    let mut codecs = std::collections::BTreeSet::new();
    for item in queue {
        let probe = &item.probe;
        if !matches!(item.status, crate::queue::QueueItemStatus::Pending)
            || settings.compatibility_mode
            || probe.dovi_profile.is_some()
            || matches!(
                probe.video_codec.as_str(),
                "gif" | "apng" | "mjpeg" | "webp"
            )
        {
            continue;
        }
        let path = Path::new(&item.full_path);
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();
        let resolved =
            crate::encoder::resolve_file_settings(&probe.video_codec, &ext, settings, encoders);
        if crate::encoder::copies_video(probe, &resolved.source_family, settings) {
            continue;
        }
        let codec = codec_of(&resolved);
        if codec != "H.264" && interlaced(path).await {
            found.interlaced_files += 1;
            codecs.insert(codec);
        }
        // No AV1 processor encoder here keeps full colour, so there is no choice.
        if full_colour(&probe.pix_fmt)
            && !resolved.encoder_name.starts_with("lib")
            && codec != "AV1"
        {
            found.colour_files += 1;
        }
    }
    found.interlaced_codec = codecs.into_iter().collect::<Vec<&str>>().join(" or ");
    found
}
