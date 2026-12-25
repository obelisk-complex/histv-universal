//! Text subtitles as lines on screen: whether an output shows all of them, and
//! for Compatibility mode, rewriting lines that overlap, which MP4 cannot hold.

use std::ffi::OsString;
use std::path::Path;

use crate::completeness::{run, BITMAP_SUBTITLES};
use crate::encoder::RemoveOnDrop;
use crate::events::BatchControl;

/// How far a line may move and still be shown at the same time.
const TOLERANCE_MS: u64 = 200;

/// Text on screen from one time to another, in milliseconds.
#[derive(Debug, Clone, PartialEq)]
pub struct Cue {
    from: u64,
    to: u64,
    text: String,
}

/// "00:01:02,500".
fn time(value: &str) -> Option<u64> {
    let (clock, ms) = value.trim().split_once(',')?;
    let secs = clock.split(':').try_fold(0, |total, part| {
        Some(total * 60 + part.parse::<u64>().ok()?)
    })?;
    Some(secs * 1000 + ms.parse::<u64>().ok()?)
}

fn stamp(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1000 % 60,
        ms % 1000
    )
}

fn parse_srt(srt: &str) -> Vec<Cue> {
    let mut cues: Vec<Cue> = Vec::new();
    let mut lines: Vec<&str> = Vec::new();
    let close = |cues: &mut Vec<Cue>, lines: &mut Vec<&str>| {
        if let Some(cue) = cues.last_mut() {
            cue.text = lines.join("\n");
        }
        lines.clear();
    };
    for line in srt.lines().map(str::trim_end).filter(|l| !l.is_empty()) {
        let times = line
            .split_once(" --> ")
            .and_then(|(a, b)| Some((time(a)?, time(b)?)));
        let Some((from, to)) = times else {
            lines.push(line);
            continue;
        };
        // The line before a time is the next cue's number.
        if lines.last().is_some_and(|l| l.parse::<u64>().is_ok()) {
            lines.pop();
        }
        close(&mut cues, &mut lines);
        cues.push(Cue {
            from,
            to,
            text: String::new(),
        });
    }
    close(&mut cues, &mut lines);
    cues
}

/// The words of each line, without the markup SRT carries.
fn words(text: &str) -> Vec<String> {
    let mut plain = String::new();
    let mut rest = text;
    while let Some(at) = rest.find(['<', '{']) {
        plain.push_str(&rest[..at]);
        rest = &rest[at..];
        let tag = if rest.starts_with('{') {
            rest.starts_with("{\\").then(|| rest.find('}')).flatten()
        } else {
            let name = rest[1..].trim_start_matches('/');
            ["i>", "b>", "u>", "s>", "font"]
                .iter()
                .any(|t| name.starts_with(t))
                .then(|| rest.find('>'))
                .flatten()
        };
        match tag {
            Some(end) => rest = &rest[end + 1..],
            None => {
                plain.push_str(&rest[..1]);
                rest = &rest[1..];
            }
        }
    }
    plain.push_str(rest);
    plain
        .lines()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .filter(|l| !l.is_empty())
        .collect()
}

/// Every line of `source` is on screen in `output` for all of its own time.
pub fn every_line_shown(source: &[Cue], output: &[Cue]) -> Result<(), String> {
    let mut output: Vec<(&Cue, Vec<String>)> = output.iter().map(|c| (c, words(&c.text))).collect();
    output.sort_by_key(|(c, _)| c.from);
    for cue in source {
        for line in words(&cue.text) {
            let mut shown_to = cue.from;
            for (other, lines) in &output {
                if other.from <= shown_to + TOLERANCE_MS && lines.contains(&line) {
                    shown_to = shown_to.max(other.to);
                }
            }
            if shown_to + TOLERANCE_MS < cue.to {
                return Err(format!(
                    "the output drops or cuts short the subtitle line at {:.1}s-{:.1}s",
                    cue.from as f64 / 1000.0,
                    cue.to as f64 / 1000.0
                ));
            }
        }
    }
    Ok(())
}

fn overlap(cues: &[Cue]) -> bool {
    let mut spans: Vec<(u64, u64)> = cues.iter().map(|c| (c.from, c.to)).collect();
    spans.sort_unstable();
    let mut end = 0;
    spans.iter().any(|&(from, to)| {
        let over = from < end;
        end = end.max(to);
        over
    })
}

/// The same text at the same times, as cues that follow one another: each
/// holds every line that is up during it.
fn merge(cues: &[Cue]) -> Vec<Cue> {
    let mut cues: Vec<&Cue> = cues.iter().filter(|c| c.from < c.to).collect();
    cues.sort_by_key(|c| c.from);
    let mut times: Vec<u64> = cues.iter().flat_map(|c| [c.from, c.to]).collect();
    times.sort_unstable();
    times.dedup();
    let mut merged: Vec<Cue> = Vec::new();
    let mut next = 0;
    let mut up: Vec<&Cue> = Vec::new();
    for span in times.windows(2) {
        let (from, to) = (span[0], span[1]);
        while next < cues.len() && cues[next].from <= from {
            up.push(cues[next]);
            next += 1;
        }
        up.retain(|c| c.to > from);
        if up.is_empty() {
            continue;
        }
        let text = up
            .iter()
            .map(|c| c.text.as_str())
            .collect::<Vec<_>>()
            .join("\n");
        match merged.last_mut() {
            Some(last) if last.to == from && last.text == text => last.to = to,
            _ => merged.push(Cue { from, to, text }),
        }
    }
    merged
}

/// The subtitle tracks of `path` numbered `tracks`, as ffmpeg writes them in
/// SRT. Times count from the start of the file.
pub async fn extract(
    path: &Path,
    tracks: &[usize],
    control: &dyn BatchControl,
) -> Result<Vec<Vec<Cue>>, String> {
    let dir = tempfile::tempdir().map_err(|e| format!("the check could not run: {e}"))?;
    let file = |n: usize| dir.path().join(format!("{n}.srt"));
    let mut cmd = crate::ffmpeg::ffmpeg_command();
    cmd.args(["-v", "error", "-nostdin", "-y", "-i"]).arg(path);
    for &n in tracks {
        cmd.args(["-map", &format!("0:s:{n}"), "-c:s", "srt", "-f", "srt"])
            .arg(file(n));
    }
    if let Some(error) = run(cmd, false, control, |_| {}).await? {
        return Err(format!("read errors in the subtitles: {error}"));
    }
    tracks
        .iter()
        .map(|&n| {
            let bytes =
                std::fs::read(file(n)).map_err(|e| format!("the check could not run: {e}"))?;
            Ok(parse_srt(&String::from_utf8_lossy(&bytes)))
        })
        .collect()
}

struct Track {
    codec: String,
    /// What ffmpeg's `-disposition` takes.
    disposition: String,
}

async fn subtitle_tracks(path: &Path, control: &dyn BatchControl) -> Result<Vec<Track>, String> {
    let mut cmd = crate::ffmpeg::ffprobe_command();
    cmd.args(["-v", "error", "-select_streams", "s", "-of", "compact"])
        .args(["-show_entries", "stream=codec_name:stream_disposition"])
        .arg(path);
    let mut tracks = Vec::new();
    run(cmd, false, control, |line| {
        if !line.starts_with("stream|") {
            return;
        }
        let mut codec = String::new();
        let mut flags = Vec::new();
        for (key, value) in line.split('|').filter_map(|f| f.split_once('=')) {
            if key == "codec_name" {
                codec = value.to_string();
            } else if let (Some(flag), "1") = (key.strip_prefix("disposition:"), value) {
                flags.push(flag);
            }
        }
        let disposition = if flags.is_empty() {
            "0".to_string()
        } else {
            flags.join("+")
        };
        tracks.push(Track { codec, disposition });
    })
    .await?;
    Ok(tracks)
}

/// The subtitle tracks of `path` made of pictures, numbered among its
/// subtitle tracks. MP4 cannot take them as text, and ffmpeg fails on them.
pub(crate) async fn picture_tracks(
    path: &Path,
    control: &dyn BatchControl,
) -> Result<Vec<usize>, String> {
    let tracks = subtitle_tracks(path, control).await?;
    Ok((0..tracks.len())
        .filter(|&n| BITMAP_SUBTITLES.contains(&tracks[n].codec.as_str()))
        .collect())
}

/// Keep the subtitle tracks numbered `tracks` out of ffmpeg's `args`, which
/// end with the output path.
pub(crate) fn leave_out(args: &mut Vec<String>, tracks: &[usize]) {
    let at = args.len().saturating_sub(1);
    let maps = tracks
        .iter()
        .flat_map(|n| ["-map".to_string(), format!("-0:s:{n}")]);
    args.splice(at..at, maps);
}

/// Mark as default in the MP4 at `output` only the subtitle tracks that are so
/// in `source`. ffmpeg's muxer also marks the first one when none is, and has
/// no option against it.
pub(crate) async fn keep_defaults(
    source: &Path,
    output: &Path,
    control: &dyn BatchControl,
) -> Result<(), String> {
    let wanted: Vec<bool> = subtitle_tracks(source, control)
        .await?
        .iter()
        .filter(|t| !BITMAP_SUBTITLES.contains(&t.codec.as_str()))
        .map(|t| t.disposition.split('+').any(|flag| flag == "default"))
        .collect();
    if wanted.iter().all(|&default| default) {
        return Ok(());
    }
    disable_tracks(output, &wanted).map_err(|e| e.to_string())
}

/// The type and body of each box in `data`.
fn boxes(data: &[u8]) -> impl Iterator<Item = (&[u8], std::ops::Range<usize>)> {
    let mut at = 0;
    std::iter::from_fn(move || {
        let header = data.get(at..at + 8)?;
        let size = u32::from_be_bytes(header[..4].try_into().ok()?) as usize;
        let body = at + 8..at.checked_add(size)?;
        if size < 8 || body.end > data.len() {
            return None;
        }
        at = body.end;
        Some((&header[4..], body))
    })
}

fn child(data: &[u8], name: &[u8]) -> Option<std::ops::Range<usize>> {
    boxes(data).find(|(n, _)| *n == name).map(|(_, body)| body)
}

/// Clear the "enabled" flag, which a player reads as default, of each subtitle
/// track of the MP4 whose entry in `wanted` is false. The file is left alone
/// unless it holds as many subtitle tracks as `wanted`.
fn disable_tracks(path: &Path, wanted: &[bool]) -> std::io::Result<()> {
    use std::io::{Read, Seek, SeekFrom, Write};
    let mut file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)?;
    let len = file.metadata()?.len();
    let mut at = 0;
    while at + 8 <= len {
        file.seek(SeekFrom::Start(at))?;
        let mut header = [0u8; 16];
        file.read_exact(&mut header[..8])?;
        let mut size = u64::from(u32::from_be_bytes([
            header[0], header[1], header[2], header[3],
        ]));
        let mut head = 8;
        if size == 1 {
            file.read_exact(&mut header[8..])?;
            let mut large = [0u8; 8];
            large.copy_from_slice(&header[8..]);
            size = u64::from_be_bytes(large);
            head = 16;
        }
        if size < head || size > len - at {
            break;
        }
        if &header[4..8] != b"moov" {
            at += size;
            continue;
        }
        let mut moov = vec![0; (size - head) as usize];
        file.read_exact(&mut moov)?;
        if clear_enabled(&mut moov, wanted) {
            file.seek(SeekFrom::Start(at + head))?;
            file.write_all(&moov)?;
        }
        break;
    }
    Ok(())
}

/// `disable_tracks` on the body of a `moov` box. False when nothing changes.
fn clear_enabled(moov: &mut [u8], wanted: &[bool]) -> bool {
    // Where each subtitle track's flags end. A chapter list is "text", not
    // "sbtl".
    let flags: Vec<usize> = boxes(moov)
        .filter(|(name, _)| *name == b"trak")
        .filter_map(|(_, trak)| {
            let body = &moov[trak.clone()];
            let mdia = child(body, b"mdia")?;
            let hdlr = child(&body[mdia.clone()], b"hdlr")?;
            let handler = body[mdia][hdlr].get(8..12)?;
            let tkhd = child(body, b"tkhd")?;
            (handler == b"sbtl" && tkhd.len() > 3).then(|| trak.start + tkhd.start + 3)
        })
        .collect();
    if flags.len() != wanted.len() {
        return false;
    }
    let mut changed = false;
    for (at, &default) in flags.into_iter().zip(wanted) {
        if !default && moov[at] & 1 != 0 {
            moov[at] &= !1;
            changed = true;
        }
    }
    changed
}

/// Rewrite the finished MP4 at `output` so that none of the lines of `source`
/// that overlap is cut short.
pub async fn merge_overlaps(
    source: &Path,
    output: &Path,
    control: &dyn BatchControl,
) -> Result<(), String> {
    let had = subtitle_tracks(source, control).await?;
    let has = subtitle_tracks(output, control).await?;
    // The source's text tracks, which are the output's tracks in order.
    let text: Vec<usize> = (0..had.len())
        .filter(|&n| !BITMAP_SUBTITLES.contains(&had[n].codec.as_str()))
        .collect();
    if text.is_empty() || text.len() != has.len() {
        return Ok(());
    }
    let cues = extract(source, &text, control).await?;

    let mut inputs: Vec<OsString> = vec!["-i".into(), output.into()];
    let mut maps: Vec<OsString> = ["-map", "0:v", "-map", "0:a?"].map(OsString::from).into();
    let mut settings: Vec<OsString> = Vec::new();
    let mut files = Vec::new();
    for (n, track) in has.iter().enumerate() {
        let cues = &cues[n];
        if !overlap(cues) {
            maps.extend(["-map".into(), format!("0:s:{n}").into()]);
            continue;
        }
        let path = crate::output_install::staged_output_path(&output.with_extension("srt"));
        files.push(RemoveOnDrop(Some(path.clone())));
        let srt: String = merge(cues)
            .iter()
            .enumerate()
            .map(|(i, c)| {
                let (from, to) = (stamp(c.from), stamp(c.to));
                format!("{}\n{from} --> {to}\n{}\n\n", i + 1, c.text)
            })
            .collect();
        std::fs::write(&path, srt).map_err(|e| format!("could not write the lines: {e}"))?;
        inputs.extend(["-i".into(), path.into_os_string()]);
        maps.extend(["-map".into(), format!("{}:s", files.len()).into()]);
        settings.extend([
            format!("-c:s:{n}").into(),
            "mov_text".into(),
            // The new track keeps the old one's language and flags.
            format!("-map_metadata:s:s:{n}").into(),
            format!("0:s:s:{n}").into(),
            format!("-disposition:s:{n}").into(),
            track.disposition.clone().into(),
        ]);
    }
    if files.is_empty() {
        return Ok(());
    }

    let rebuilt = crate::output_install::staged_output_path(output);
    let _rebuilt_guard = RemoveOnDrop(Some(rebuilt.clone()));
    let mut cmd = crate::ffmpeg::ffmpeg_command();
    cmd.args(["-v", "error", "-nostdin", "-y"])
        .args(inputs)
        .args(maps)
        .args(["-c", "copy"])
        .args(settings)
        .args(["-strict", "unofficial", "-movflags", "+faststart"])
        .arg(&rebuilt);
    run(cmd, false, control, |_| {}).await?;
    std::fs::rename(&rebuilt, output).map_err(|e| format!("could not replace the encode: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cue(from: u64, to: u64, text: &str) -> Cue {
        Cue {
            from,
            to,
            text: text.into(),
        }
    }

    #[test]
    fn merged_cues_show_every_line_for_its_whole_time() {
        let source = [
            cue(1000, 5000, "one"),
            cue(2000, 3000, "<i>two</i>"),
            cue(4000, 8000, "three\nfour"),
        ];
        let merged = merge(&source);
        assert!(!overlap(&merged));
        assert_eq!(every_line_shown(&source, &merged), Ok(()));
        assert_eq!(merged[1], cue(2000, 3000, "one\n<i>two</i>"));
    }

    #[test]
    fn a_line_cut_short_or_left_out_is_noticed() {
        let source = [cue(1000, 5000, "one"), cue(2000, 3000, "2")];
        let cut = [cue(1000, 2000, "one"), cue(2000, 3000, "2")];
        assert!(every_line_shown(&source, &cut).is_err());
        assert!(every_line_shown(&source, &source[..1]).is_err());
    }

    #[test]
    fn a_number_for_a_line_is_not_taken_for_the_next_cues_number() {
        let srt = "1\n00:00:01,000 --> 00:00:02,000\n1984\n\n2\n00:00:03,000 --> 00:00:04,000\nb\n";
        assert_eq!(
            parse_srt(srt),
            [cue(1000, 2000, "1984"), cue(3000, 4000, "b")]
        );
    }
}
