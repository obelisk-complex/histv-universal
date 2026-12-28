//! MP4 starts its chapter list at zero: a first chapter that starts later is
//! moved there. A blank chapter ahead of it keeps every start where it was.

use std::ffi::OsString;
use std::path::Path;

use crate::covers::{ffmpeg, scratch};
use crate::events::BatchControl;
use crate::tags::{Chapter, CHAPTER_TOLERANCE_SECS};

/// `chapters` as an ffmpeg metadata file, with a blank one from zero.
fn metadata(chapters: &[Chapter]) -> String {
    let blank = Chapter {
        end: chapters.first().map_or(0.0, |c| c.start),
        ..Chapter::default()
    };
    let mut text = String::from(";FFMETADATA1\n");
    for chapter in std::iter::once(&blank).chain(chapters) {
        let mut title = String::new();
        for c in chapter.title.chars() {
            if matches!(c, '=' | ';' | '#' | '\\' | '\n') {
                title.push('\\');
            }
            title.push(c);
        }
        let ms = |secs: f64| (secs * 1000.0).round() as i64;
        text.push_str(&format!(
            "[CHAPTER]\nTIMEBASE=1/1000\nSTART={}\nEND={}\ntitle={title}\n",
            ms(chapter.start),
            ms(chapter.end.max(chapter.start)),
        ));
    }
    text
}

/// Rewrite the finished MP4 at `output` with a blank chapter ahead of the
/// first of `source`, where that one starts late and was moved to zero.
pub async fn fill_start(
    source: &Path,
    output: &Path,
    control: &dyn BatchControl,
) -> Result<(), String> {
    let had = crate::tags::read(source).await?;
    let late = had
        .chapters
        .first()
        .is_some_and(|c| c.start > CHAPTER_TOLERANCE_SECS);
    if !late {
        return Ok(());
    }
    let has = crate::tags::read(output).await?;
    let moved =
        has.chapters.len() == had.chapters.len() && has.chapters[0].start <= CHAPTER_TOLERANCE_SECS;
    if !has.mp4 || !moved {
        return Ok(());
    }
    let (list, _list_guard) = scratch(output, "txt");
    std::fs::write(&list, metadata(&had.chapters))
        .map_err(|e| format!("could not write the chapter list: {e}"))?;

    let mut args: Vec<OsString> = vec!["-i".into(), output.into()];
    args.extend(["-f".into(), "ffmetadata".into(), "-i".into(), list.into()]);
    // Not MP4's chapter and timecode tracks: ffmpeg writes those again.
    #[rustfmt::skip]
    args.extend([
        "-map", "0:v", "-map", "0:a?", "-map", "0:s?", "-map_chapters", "1", "-c", "copy",
        // Keeps a Dolby Vision record, and the index at the front.
        "-strict", "unofficial", "-movflags", "+faststart",
    ].map(OsString::from));
    args.extend(
        crate::tags::carry_args(&has, true)
            .into_iter()
            .map(OsString::from),
    );
    let (rebuilt, _rebuilt_guard) = scratch(output, "mp4");
    args.push(rebuilt.as_os_str().into());
    ffmpeg(args, control).await?;
    std::fs::rename(&rebuilt, output).map_err(|e| format!("could not replace the encode: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_blank_chapter_leads_to_the_first_and_titles_are_escaped() {
        let chapters = [Chapter {
            start: 2.0,
            end: 3.0,
            title: "a=b;#\\".into(),
        }];
        assert_eq!(
            metadata(&chapters),
            ";FFMETADATA1\n\
             [CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=2000\ntitle=\n\
             [CHAPTER]\nTIMEBASE=1/1000\nSTART=2000\nEND=3000\ntitle=a\\=b\\;\\#\\\\\n"
        );
    }
}
