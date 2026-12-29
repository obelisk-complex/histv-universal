//! What a re-encode can lose without saying so: colour detail, interlacing,
//! transparency and 3D or spherical layout.

use std::path::Path;

use crate::encoder::BatchSettings;
use crate::events::{BatchControl, EventSink};
use crate::queue::QueueItem;

/// Whether every pixel has its own colour: 4:4:4, RGB and palette formats.
pub fn full_colour(pix_fmt: &str) -> bool {
    [
        "yuv444", "yuvj444", "yuva444", "gbr", "rgb", "bgr", "argb", "abgr", "0rgb", "0bgr",
        "x2rgb", "x2bgr", "nv24", "nv42", "p410", "p412", "p416", "xv30", "xv36", "vuy", "ayuv",
        "xyz", "pal8", "bayer", "v30x", "uyva", "vyu444", "xv48",
    ]
    .iter()
    .any(|p| pix_fmt.starts_with(p))
}

/// How many pixels share one colour sample, across and down: (2, 2) is 4:2:0.
/// A format with no colour, or one not listed, counts as 4:2:0.
pub fn chroma(pix_fmt: &str) -> (u8, u8) {
    let is = |names: &[&str]| names.iter().any(|p| pix_fmt.starts_with(p));
    if full_colour(pix_fmt) {
        (1, 1)
    } else if is(&[
        "yuv422", "yuvj422", "yuva422", "yuyv422", "uyvy422", "yvyu422", "y210", "y212", "y216",
        "nv16", "nv20", "p210", "p212", "p216",
    ]) {
        (2, 1)
    } else if is(&["yuv440", "yuvj440"]) {
        (1, 2)
    } else if is(&["yuv411", "yuvj411", "uyyvyy411"]) {
        (4, 1)
    } else {
        (2, 2)
    }
}

/// Whether 4:2:0 would drop colour the format has.
pub fn more_colour_than_420(pix_fmt: &str) -> bool {
    let (across, down) = chroma(pix_fmt);
    across < 2 || down < 2
}

/// Whether writing `has` for a source of `had` drops colour, across or down.
pub fn colour_reduced(had: &str, has: &str) -> bool {
    let ((across, down), (has_across, has_down)) = (chroma(had), chroma(has));
    has_across > across || has_down > down
}

/// The share of the colour data that writing 4:2:0 drops.
pub fn colour_share_lost(pix_fmt: &str) -> &'static str {
    if full_colour(pix_fmt) {
        "75%"
    } else {
        "half"
    }
}

/// The pixel format that keeps all the colour of `source` at the depth of
/// `written`, which is "yuv420p" or "p010le"; `written` itself where 4:2:0
/// already does.
pub(crate) fn keeping_colour(source: &str, written: &'static str) -> &'static str {
    let ten = written == "p010le" || written.ends_with("p10le");
    match chroma(source) {
        (across, down) if across >= 2 && down >= 2 => written,
        // 4:1:1 has as many lines of colour as 4:2:2, which holds it.
        (across, 1) if across >= 2 => {
            if ten {
                "yuv422p10le"
            } else {
                "yuv422p"
            }
        }
        _ => {
            if ten {
                "yuv444p10le"
            } else {
                "yuv444p"
            }
        }
    }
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
        "rgba", "bgra", "argb", "abgr", "yuva", "ya8", "ya16", "pal8", "gbrap", "vuya", "ayuv",
    ]
    .iter()
    .any(|p| pix_fmt.starts_with(p))
}

/// ffprobe reads only the headers and the first pictures for these; one that
/// takes longer is stuck.
pub(crate) const PROBE_LIMIT: std::time::Duration = std::time::Duration::from_secs(30);

/// An `Err` says nothing about the file: it must never read as "has none".
async fn probe(path: &Path, args: &[&str]) -> Result<String, String> {
    let mut cmd = crate::ffmpeg::ffprobe_command();
    cmd.args(["-v", "error", "-select_streams", "V:0"])
        .args(args)
        .args(["-of", "compact"])
        .arg(path)
        .kill_on_drop(true);
    let why = match tokio::time::timeout(PROBE_LIMIT, cmd.output()).await {
        Ok(Ok(out)) if out.status.success() => {
            return Ok(String::from_utf8_lossy(&out.stdout).into_owned());
        }
        Ok(Ok(out)) => format!("ffprobe failed: {}", out.status),
        Ok(Err(e)) => format!("ffprobe did not start: {e}"),
        Err(_) => format!("ffprobe took over {} s", PROBE_LIMIT.as_secs()),
    };
    Err(format!("the video's details could not be read ({why})"))
}

/// The field order of an interlaced source, "tff" or "bff": `None` for a
/// progressive one. The decoder's word goes before the file's.
pub type Fields = Option<&'static str>;

pub async fn fields(path: &Path) -> Result<Fields, String> {
    let out = probe(
        path,
        &[
            "-read_intervals",
            "%+#5",
            "-show_entries",
            "stream=field_order:frame=interlaced_frame,top_field_first",
        ],
    )
    .await?;
    if let Some(frame) = out.lines().find(|l| l.contains("interlaced_frame=1")) {
        let top = frame.contains("top_field_first=1");
        return Ok(Some(if top { "tff" } else { "bff" }));
    }
    let stated = |orders: [&str; 2]| {
        orders
            .iter()
            .any(|o| out.contains(&format!("field_order={o}")))
    };
    Ok(if stated(["tt", "tb"]) {
        Some("tff")
    } else if stated(["bb", "bt"]) {
        Some("bff")
    } else {
        None
    })
}

/// `fields`, going by every frame as well: interlacing can begin, or its field
/// order change, after the opening ones. Reads the whole file, once.
pub(crate) async fn fields_throughout(
    path: &Path,
    threads: u32,
    low_priority: bool,
    duration_secs: f64,
    step: &str,
    control: &dyn BatchControl,
    sink: &dyn EventSink,
) -> Result<Fields, String> {
    let opening = fields(path).await?;
    let orders = crate::completeness::field_orders(
        path,
        threads,
        low_priority,
        duration_secs,
        step,
        control,
        sink,
    )
    .await?;
    Ok(match orders[..] {
        // Only the file's header says it is interlaced, if anything does.
        [] => opening,
        [only] => Some(only),
        // One order is written throughout: `Loss::FieldOrder`.
        _ => opening.or(Some("tff")),
    })
}

/// Whether any pixel of the video lets something behind it show.
async fn see_through(
    path: &Path,
    pix_fmt: &str,
    low_priority: bool,
    control: &dyn BatchControl,
) -> Result<bool, String> {
    // alphaextract cannot read a palette.
    let palette = if pix_fmt == "pal8" {
        "format=rgba,"
    } else {
        ""
    };
    let mut cmd = crate::ffmpeg::ffmpeg_command();
    cmd.args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-map", "0:V:0", "-vf"])
        .arg(format!(
            "{palette}alphaextract,format=gray,signalstats,\
             metadata=mode=print:key=lavfi.signalstats.YMIN:file=-"
        ))
        .args(["-f", "null", "-"]);
    let mut found = false;
    crate::completeness::run(cmd, low_priority, control, |line| {
        let lowest = line.strip_prefix("lavfi.signalstats.YMIN=");
        found |= lowest.is_some_and(|v| v.trim() != "255");
    })
    .await?;
    Ok(found)
}

/// Whether the source is transparent somewhere. False when it cannot be read.
pub(crate) async fn transparency_source(
    source: &Path,
    pix_fmt: &str,
    control: &dyn BatchControl,
) -> bool {
    let webm = probe(source, &["-show_entries", "stream_tags=alpha_mode"]).await;
    webm.is_ok_and(|p| p.contains("alpha_mode=1"))
        || (has_alpha_plane(pix_fmt)
            && matches!(see_through(source, pix_fmt, true, control).await, Ok(true)))
}

/// Why the output may not stand for a source with transparency.
pub async fn transparency_lost(
    source: &Path,
    source_pix_fmt: &str,
    output: &Path,
    output_pix_fmt: &str,
    low_priority: bool,
    control: &dyn BatchControl,
) -> Result<(), String> {
    let lost = || Err("the output loses the transparency".to_string());
    // ffmpeg's VP8 and VP9 decoders pass over a WebM alpha channel.
    let webm_alpha = probe(source, &["-show_entries", "stream_tags=alpha_mode"])
        .await?
        .contains("alpha_mode=1");
    if webm_alpha {
        return lost();
    }
    if !has_alpha_plane(source_pix_fmt)
        || !see_through(source, source_pix_fmt, low_priority, control).await?
    {
        return Ok(());
    }
    if has_alpha_plane(output_pix_fmt)
        && see_through(output, output_pix_fmt, low_priority, control).await?
    {
        return Ok(());
    }
    lost()
}

/// Why the output may not stand for a 3D or spherical source.
pub async fn layout_lost(source: &Path, output: &Path) -> Result<(), String> {
    // ffprobe 4.4 has no `stream_side_data` section.
    let had = probe(source, &["-show_entries", "stream_side_data_list"]).await?;
    let mut has = None;
    for (kind, name) in [("Stereo 3D", "3D"), ("Spherical Mapping", "spherical")] {
        if had.contains(kind) {
            if has.is_none() {
                has = Some(probe(output, &["-show_entries", "stream_side_data_list"]).await?);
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
pub fn keep_args(args: &mut Vec<String>, fields: Fields) {
    let has = |args: &[String], value: &str| args.iter().any(|a| a == value);
    if let Some(order) = fields {
        keep_fields_apart(args, order);
    }
    let mut add: Vec<&str> = Vec::new();
    // Newer builds of libx265 drop closed captions unless asked.
    if has(args, "libx265") {
        add.extend(["-a53cc", "1"]);
    }
    if fields.is_some() && has(args, "libx264") {
        add.extend(["-flags", "+ildct+ilme"]);
    }
    // MP4 takes the 3D and spherical boxes only when asked.
    if args.last().is_some_and(|o| o.ends_with(".mp4")) && !has(args, "-strict") {
        add.extend(["-strict", "unofficial"]);
    }
    let at = args.len().saturating_sub(1);
    args.splice(at..at, add.into_iter().map(String::from));
}

/// Makes odd sides even where the colour sampling needs it, ahead of any upload
/// to the card.
pub fn pad_even(args: &mut Vec<String>) {
    let after = |flag: &str| args.iter().position(|a| a == flag).map(|i| i + 1);
    let written = after("-pix_fmt").and_then(|i| args.get(i));
    let pad = match written.map(|p| chroma(p)) {
        // 4:4:4 and RGB take any size.
        Some((1, 1)) => return,
        Some((_, 1)) => "pad=ceil(iw/2)*2:ih",
        _ => "pad=ceil(iw/2)*2:ceil(ih/2)*2",
    };
    match args.iter().position(|a| a == "-vf") {
        Some(i) => args[i + 1] = format!("{pad},{}", args[i + 1]),
        None => {
            let at = args.len().saturating_sub(1);
            args.splice(at..at, ["-vf", pad].map(String::from));
        }
    }
}

/// Changes the colour sampling of an interlaced picture one field at a time, so
/// that neither field takes colour from the other. Goes ahead of any other
/// filter, which would otherwise be handed an already mixed picture.
fn keep_fields_apart(args: &mut Vec<String>, order: &str) {
    let after = |flag: &str| args.iter().position(|a| a == flag).map(|i| i + 1);
    let pix_fmt = after("-pix_fmt").and_then(|i| args.get(i)).cloned();
    let filter = after("-vf");
    // A CPU filter cannot read pictures already on the card.
    if filter.is_some_and(|i| args[i].contains("scale_vaapi")) {
        return;
    }
    // The tonemap chain converts colour several times over, so each field
    // goes through it as a picture of its own.
    if let Some(i) = filter.filter(|&i| args[i].contains("zscale")) {
        let first = if order == "bff" { "bottom" } else { "top" };
        args[i] = format!(
            "setfield={order},separatefields,{},weave=first_field={first}",
            args[i]
        );
        return;
    }
    let mut first = format!("setfield={order},scale=interl=1");
    // Without it, the scaler converts to what the next filter asks for.
    if let Some(pix_fmt) = &pix_fmt {
        first.push_str(&format!(",format={pix_fmt}"));
    }
    match filter {
        Some(i) => args[i] = format!("{first},{}", args[i]),
        None if pix_fmt.is_some() => {
            let at = args.len().saturating_sub(1);
            args.splice(at..at, ["-vf".to_string(), first]);
        }
        None => {}
    }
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
    /// Files whose original is at stake and would lose something.
    pub losses: Vec<FileLosses>,
    /// Losses are looked for once the other answers are in.
    pub losses_pending: bool,
    /// The reading was stopped, so nothing here is whole.
    pub cancelled: bool,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct FileLosses {
    pub name: String,
    pub path: String,
    pub losses: Vec<&'static str>,
}

pub async fn questions(
    queue: &[QueueItem],
    settings: &BatchSettings,
    encoders: &[crate::encoder::EncoderInfo],
    control: &dyn BatchControl,
    sink: &dyn EventSink,
) -> Questions {
    let mut found = Questions::default();
    let mut codecs = std::collections::BTreeSet::new();
    for item in queue {
        let probe = &item.probe;
        if !matches!(item.status, crate::queue::QueueItemStatus::Pending)
            || settings.compatibility_mode
            || probe.dovi_profile.is_some()
            || matches!(probe.video_codec.as_str(), "gif" | "apng" | "webp")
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
        let family = &resolved.source_family;
        if crate::encoder::copies_video(&item.full_path, probe, family, settings) {
            continue;
        }
        let codec = codec_of(&resolved);
        if codec != "H.264" {
            // Where the original stays, the opening frames are enough to ask on.
            let interlaced =
                if settings.interlaced == "ask" && crate::losses::originals_at_stake(settings) {
                    let step = format!("Reading {}", item.file_name);
                    fields_throughout(
                        path,
                        settings.threads,
                        settings.low_priority,
                        probe.duration_secs,
                        &step,
                        control,
                        sink,
                    )
                    .await
                } else {
                    fields(path).await
                };
            if matches!(interlaced, Ok(Some(_))) {
                found.interlaced_files += 1;
                codecs.insert(codec);
            }
        }
        // No AV1 processor encoder here keeps full colour, so there is no choice.
        if more_colour_than_420(&probe.pix_fmt)
            && !resolved.encoder_name.starts_with("lib")
            && codec != "AV1"
        {
            found.colour_files += 1;
        }
    }
    found.interlaced_codec = codecs.into_iter().collect::<Vec<&str>>().join(" or ");
    // An answer to these changes the encoder, and with it what is lost.
    found.losses_pending = found.colour_files > 0 && settings.full_colour == "ask"
        || found.interlaced_files > 0 && settings.interlaced == "ask";
    // Only an unanswered question about losses is worth reading the files for.
    if settings.data_loss == "ask"
        && !found.losses_pending
        && crate::losses::originals_at_stake(settings)
    {
        let pending: Vec<&QueueItem> = queue
            .iter()
            .filter(|i| matches!(i.status, crate::queue::QueueItemStatus::Pending))
            .collect();
        for (n, item) in pending.iter().enumerate() {
            if control.should_cancel_all() {
                break;
            }
            let step = format!(
                "Reading {} ({} of {})",
                item.file_name,
                n + 1,
                pending.len()
            );
            let lost = crate::losses::predict(item, settings, encoders, &step, control, sink).await;
            if !lost.is_empty() {
                found.losses.push(FileLosses {
                    name: item.file_name.clone(),
                    path: item.full_path.clone(),
                    losses: lost.iter().map(|l| l.name()).collect(),
                });
            }
        }
    }
    found.cancelled = control.should_cancel_all();
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rgb_and_palette_formats_are_full_colour() {
        for name in [
            "yuv444p10le",
            "yuvj444p",
            "yuva444p",
            "gbrp12le",
            "bgr0",
            "0rgb",
            "rgb24",
            "rgb48le",
            "bgra",
            "pal8",
            "x2rgb10le",
            "nv24",
            "p416le",
            "xv36le",
            "vuyx",
            "ayuv64le",
            "xyz12le",
            "bayer_rggb8",
        ] {
            assert!(full_colour(name), "{name}");
        }
        for name in [
            "yuv420p",
            "yuv422p10le",
            "yuvj422p",
            "nv12",
            "p010le",
            "yuyv422",
            "gray",
            "y210le",
        ] {
            assert!(!full_colour(name), "{name}");
        }
    }

    #[test]
    fn interlaced_filters_scale_each_field_ahead_of_the_upload() {
        let mut args: Vec<String> = ["-vf", "format=nv12,hwupload", "out.mkv"]
            .map(String::from)
            .into();
        keep_args(&mut args, Some("tff"));
        assert_eq!(args[1], "setfield=tff,scale=interl=1,format=nv12,hwupload");
    }

    #[tokio::test]
    async fn a_failed_probe_is_an_error_and_not_an_answer() {
        let missing = Path::new("/nonexistent/film.mkv");
        assert!(format!("{:?}", fields(missing).await).starts_with("Err"));
        assert!(layout_lost(missing, missing).await.is_err());
    }

    #[tokio::test]
    async fn a_wrong_size_is_named_even_when_the_original_stays() {
        let dir = tempfile::tempdir().unwrap();
        let clip = |name: &str, size: &str| {
            let path = dir.path().join(name);
            let made = std::process::Command::new("ffmpeg")
                .args(["-v", "error", "-f", "lavfi", "-i"])
                .arg(format!("testsrc2=s={size}:d=0.2"))
                .arg(&path)
                .status()
                .unwrap();
            assert!(made.success());
            path
        };
        let (source, output) = (clip("a.mkv", "320x240"), clip("b.mkv", "384x256"));
        let control = crate::test_helpers::NoopBatchControl;
        let wrong = crate::completeness::wrong_picture_size(&source, &output, false, &control);
        assert!(wrong.await.unwrap().contains("384x256"));
        let same = crate::completeness::wrong_picture_size(&source, &source, false, &control);
        assert_eq!(same.await, None);
    }

    #[tokio::test]
    async fn a_cancelled_batch_stops_the_transparency_decode() {
        let control = crate::test_helpers::CancellableBatchControl::default();
        control
            .cancel_all
            .store(true, std::sync::atomic::Ordering::SeqCst);
        let endless = Path::new("/dev/zero");
        let result = see_through(endless, "yuva420p", false, &control).await;
        assert_eq!(result, Err("the check was cancelled".into()));
    }
}
