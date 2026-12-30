//! Cover images: ffmpeg's stream mapping does not carry them into an output as
//! cover images, so they are added to a finished encode in a second pass.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use crate::completeness::run;
use crate::encoder::RemoveOnDrop;
use crate::events::BatchControl;

struct Cover {
    stream: u64,
    codec: String,
    filename: Option<String>,
    mimetype: Option<String>,
}

#[derive(Default)]
struct Pictures {
    covers: Vec<Cover>,
    /// Attached files that are not pictures, such as fonts.
    attachments: usize,
    /// Video tracks, cover images among them.
    videos: usize,
}

async fn pictures(path: &Path, control: &dyn BatchControl) -> Result<Pictures, String> {
    let mut cmd = crate::ffmpeg::ffprobe_command();
    cmd.args(["-v", "error", "-of", "compact", "-show_entries"])
        .arg(
            "stream=index,codec_name,codec_type:stream_disposition=attached_pic\
             :stream_tags=filename,mimetype",
        )
        .arg(path);
    let mut found = Pictures::default();
    run(cmd, false, control, |line| {
        let field = |key: &str| {
            crate::probe::compact_fields(line)
                .find_map(|(k, v)| k.eq_ignore_ascii_case(key).then(|| v.to_string()))
        };
        match field("codec_type").as_deref() {
            Some("attachment") => found.attachments += 1,
            Some("video") => found.videos += 1,
            _ => {}
        }
        if field("disposition:attached_pic").as_deref() != Some("1") {
            return;
        }
        if let Some(stream) = field("index").and_then(|v| v.parse().ok()) {
            found.covers.push(Cover {
                stream,
                codec: field("codec_name").unwrap_or_default(),
                filename: field("tag:filename"),
                mimetype: field("tag:mimetype"),
            });
        }
    })
    .await?;
    Ok(found)
}

/// Run ffmpeg to completion, or say why it could not.
pub(crate) async fn ffmpeg(args: Vec<OsString>, control: &dyn BatchControl) -> Result<(), String> {
    let mut cmd = crate::ffmpeg::ffmpeg_command();
    cmd.args(["-v", "error", "-nostdin", "-y"]).args(args);
    run(cmd, false, control, |_| {}).await.map(|_| ())
}

/// A file of our own next to `output`, never queued and removed on drop.
pub(crate) fn scratch(output: &Path, ext: &str) -> (PathBuf, RemoveOnDrop) {
    let path = crate::output_install::staged_output_path(&output.with_extension(ext));
    (path.clone(), RemoveOnDrop(Some(path)))
}

/// The image in `stream` of `source`, in a scratch file next to `near`.
async fn extract(
    source: &Path,
    stream: u64,
    near: &Path,
    suffix: &str,
    control: &dyn BatchControl,
) -> Result<(PathBuf, RemoveOnDrop), String> {
    let (image, guard) = scratch(near, suffix);
    let mut args: Vec<OsString> = vec!["-i".into(), source.into()];
    args.extend(
        [
            "-map",
            &format!("0:{stream}"),
            "-c",
            "copy",
            "-frames:v",
            "1",
            "-f",
            "image2",
            "-update",
            "1",
        ]
        .map(OsString::from),
    );
    args.push(image.as_os_str().into());
    ffmpeg(args, control).await?;
    Ok((image, guard))
}

/// The first JPEG or PNG cover of `source`, the only kinds MP4Box takes.
#[cfg(feature = "dovi")]
pub(crate) async fn first_image(
    source: &Path,
    near: &Path,
    control: &dyn BatchControl,
) -> Result<Option<(PathBuf, RemoveOnDrop)>, String> {
    for cover in pictures(source, control).await?.covers {
        let suffix = match cover.codec.as_str() {
            "mjpeg" => "jpg",
            "png" => "png",
            _ => continue,
        };
        return extract(source, cover.stream, near, suffix, control)
            .await
            .map(Some);
    }
    Ok(None)
}

/// Attach `source`'s cover images to the finished encode at `output`.
pub async fn carry(source: &Path, output: &Path, control: &dyn BatchControl) -> Result<(), String> {
    let wanted = pictures(source, control).await?;
    if wanted.covers.is_empty() {
        return Ok(());
    }
    let had = pictures(output, control).await?;
    let ext = output
        .extension()
        .map(|e| e.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let mkv = ext == "mkv";
    if !had.covers.is_empty() || !(mkv || ext == "mp4") {
        return Ok(());
    }

    // MKV takes each image as an attached file, MP4 as one more video track
    // marked as a picture.
    let mut args: Vec<OsString> = vec!["-i".into(), output.into()];
    let mut settings: Vec<OsString> = Vec::new();
    let mut images = Vec::new();
    for (n, cover) in wanted.covers.iter().enumerate() {
        let (suffix, mimetype) = match cover.codec.as_str() {
            "mjpeg" => ("jpg", "image/jpeg".to_string()),
            other => (other, format!("image/{other}")),
        };
        let (image, guard) = extract(source, cover.stream, output, suffix, control).await?;
        images.push(guard);
        if !mkv {
            args.extend(["-i".into(), image.into_os_string()]);
            settings.extend([
                format!("-disposition:v:{}", had.videos + n).into(),
                "attached_pic".into(),
            ]);
            continue;
        }
        let at = had.attachments + n;
        let name = cover
            .filename
            .clone()
            .unwrap_or_else(|| format!("cover.{suffix}"));
        settings.extend(["-attach".into(), image.into_os_string()]);
        settings.extend([
            format!("-metadata:s:t:{at}").into(),
            format!("mimetype={}", cover.mimetype.as_ref().unwrap_or(&mimetype)).into(),
            format!("-metadata:s:t:{at}").into(),
            format!("filename={name}").into(),
        ]);
    }
    if mkv {
        args.extend(["-map", "0"].map(OsString::from));
    } else {
        // Not MP4's chapter and timecode tracks: ffmpeg writes those again
        // from the chapters and tags.
        args.extend(["-map", "0:v", "-map", "0:a?", "-map", "0:s?"].map(OsString::from));
        for n in 0..images.len() {
            args.extend(["-map".into(), format!("{}:v", n + 1).into()]);
        }
        // Keeps a Dolby Vision record, and the index at the front.
        args.extend(["-strict", "unofficial", "-movflags", "+faststart"].map(OsString::from));
    }
    args.extend(["-c", "copy"].map(OsString::from));
    args.append(&mut settings);
    if !mkv {
        let mut tags = crate::tags::read(output).await?;
        // The output has no cover until this pass writes it, and
        // "use_metadata_tags" would write none.
        tags.cover = true;
        args.extend(
            crate::tags::carry_args(&tags, true)
                .into_iter()
                .map(OsString::from),
        );
    }

    let (rebuilt, _rebuilt_guard) = scratch(output, &ext);
    args.push(rebuilt.as_os_str().into());
    ffmpeg(args, control).await?;
    std::fs::rename(&rebuilt, output).map_err(|e| format!("could not replace the encode: {e}"))
}
