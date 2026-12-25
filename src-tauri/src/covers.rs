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
            line.split('|')
                .filter_map(|f| f.split_once('='))
                .find_map(|(k, v)| k.eq_ignore_ascii_case(key).then(|| v.to_string()))
        };
        if field("codec_type").as_deref() == Some("attachment") {
            found.attachments += 1;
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
async fn ffmpeg(args: Vec<OsString>, control: &dyn BatchControl) -> Result<(), String> {
    let mut cmd = crate::ffmpeg::ffmpeg_command();
    cmd.args(["-v", "error", "-nostdin", "-y"]).args(args);
    run(cmd, false, control, |_| {}).await.map(|_| ())
}

/// A file of our own next to `output`, never queued and removed on drop.
fn scratch(output: &Path, ext: &str) -> (PathBuf, RemoveOnDrop) {
    let path = crate::output_install::staged_output_path(&output.with_extension(ext));
    (path.clone(), RemoveOnDrop(Some(path)))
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
    if !had.covers.is_empty() || ext != "mkv" {
        return Ok(());
    }

    let mut args: Vec<OsString> = vec!["-i".into(), output.into()];
    args.extend(["-map", "0", "-c", "copy"].map(OsString::from));
    let mut images = Vec::new();
    for (n, cover) in wanted.covers.iter().enumerate() {
        let (suffix, mimetype) = match cover.codec.as_str() {
            "mjpeg" => ("jpg", "image/jpeg".to_string()),
            other => (other, format!("image/{other}")),
        };
        let (image, guard) = scratch(output, suffix);
        let mut extract: Vec<OsString> = vec!["-i".into(), source.into()];
        extract.extend(
            [
                "-map",
                &format!("0:{}", cover.stream),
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
        extract.push(image.as_os_str().into());
        ffmpeg(extract, control).await?;

        let at = had.attachments + n;
        let name = cover
            .filename
            .clone()
            .unwrap_or_else(|| format!("cover.{suffix}"));
        args.extend(["-attach".into(), image.into_os_string()]);
        args.extend([
            format!("-metadata:s:t:{at}").into(),
            format!("mimetype={}", cover.mimetype.as_ref().unwrap_or(&mimetype)).into(),
            format!("-metadata:s:t:{at}").into(),
            format!("filename={name}").into(),
        ]);
        images.push(guard);
    }

    let (rebuilt, _rebuilt_guard) = scratch(output, &ext);
    args.push(rebuilt.as_os_str().into());
    ffmpeg(args, control).await?;
    std::fs::rename(&rebuilt, output).map_err(|e| format!("could not replace the encode: {e}"))
}
