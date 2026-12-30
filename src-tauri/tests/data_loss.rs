//! Extra data a conversion drops does not keep an original, while a file whose
//! picture cannot be converted is never replaced. Run against the real CLI and
//! ffmpeg.
#![cfg(all(unix, feature = "cli"))]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

fn ffmpeg(args: &[&str], out: &Path) {
    let done = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y"])
        .args(args)
        .arg(out)
        .output()
        .unwrap();
    assert!(
        done.status.success(),
        "{}",
        String::from_utf8_lossy(&done.stderr)
    );
}

fn replace(home: &Path, src: &Path, flags: &[&str]) -> String {
    run(home, src, &[&["--output-mode", "replace"], flags].concat())
}

/// Converts into a folder beside the source, then deletes the original.
fn delete_source(home: &Path, src: &Path, flags: &[&str]) -> String {
    let folder = src.parent().unwrap().join("converted");
    let into = [
        "--output-mode",
        "folder",
        "-o",
        folder.to_str().unwrap(),
        "--delete-source",
    ];
    run(home, src, &[&into[..], flags].concat())
}

fn run(home: &Path, src: &Path, flags: &[&str]) -> String {
    let bitrate: &[&str] = if flags.contains(&"-b") {
        &[]
    } else {
        &["-b", "0.5"]
    };
    let out = Command::new(env!("CARGO_BIN_EXE_histv-cli"))
        .args(["--overwrite", "yes"])
        .args(["--fallback", "yes"])
        .args(bitrate)
        .args(flags)
        .arg(src)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .current_dir(home)
        .output()
        .unwrap();
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// A half transparent video, which no encoder here keeps transparent.
fn transparent(dir: &Path) -> PathBuf {
    let src = dir.join("film.mkv");
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=25:duration=1",
            "-vf",
            "format=yuva420p,colorchannelmixer=aa=0.5",
            "-c:v",
            "ffv1",
        ],
        &src,
    );
    src
}

fn case() -> Option<(tempfile::TempDir, tempfile::TempDir)> {
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return None;
    }
    Some((tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()))
}

#[test]
fn an_ordinary_loss_does_not_keep_the_original() {
    let Some((home, dir)) = case() else { return };
    let src = transparent(dir.path());
    let before = std::fs::read(&src).unwrap();
    let out = replace(home.path(), &src, &[]);
    assert_ne!(std::fs::read(&src).unwrap(), before, "{out}");
    assert!(!dir.path().join("film.unverified.mkv").exists(), "{out}");

    std::fs::write(&src, &before).unwrap();
    let out = delete_source(home.path(), &src, &[]);
    assert!(!src.exists(), "{out}");
    assert!(dir.path().join("converted/film.mkv").is_file(), "{out}");
}

#[test]
fn an_ordinary_file_is_not_said_to_lose_anything() {
    let Some((home, dir)) = case() else { return };
    let src = dir.path().join("film.mkv");
    ffmpeg(
        &[
            "-f",
            "lavfi",
            "-i",
            "testsrc=size=320x240:rate=25:duration=1",
            "-f",
            "lavfi",
            "-i",
            "sine=duration=1",
            "-c:v",
            "libx264",
            "-b:v",
            "8M",
            "-c:a",
            "aac",
            "-metadata:s:a:0",
            "title=Commentary",
            "-metadata:s:a:0",
            "language=eng",
        ],
        &src,
    );
    let out = replace(home.path(), &src, &[]);
    assert!(!out.contains("would lose"), "{out}");
    assert!(out.contains("Done: 1"), "{out}");
}

/// Profile 5 has no picture without its Dolby Vision layer.
const P5: &[u8] = include_bytes!("fixtures/dv_p5.mkv");

/// `P5` with its record saying 8.1, whose HDR10 base stands alone.
fn p81() -> Vec<u8> {
    let mut data = P5.to_vec();
    let kind = data.windows(4).position(|w| w == b"dvcC").unwrap();
    data[kind..kind + 4].copy_from_slice(b"dvvC");
    let extra = kind
        + data[kind..]
            .windows(2)
            .position(|w| w == [0x41, 0xed])
            .unwrap();
    // Element id, a size, two version bytes, then profile, level, flags, id.
    let record = extra + 2 + data[extra + 2].leading_zeros() as usize + 1;
    let at = record + 2;
    let bits = u32::from_be_bytes([0, data[at], data[at + 1], data[at + 2]]);
    let bits = (bits & 0x01_ff0f) | (8 << 17) | (1 << 4);
    data[at..at + 3].copy_from_slice(&bits.to_be_bytes()[1..]);
    data
}

/// The video's Dolby Vision profile, or "". Asked of HISTV: ffprobe 4.4 does
/// not read Matroska's record.
fn dovi_profile(video: &Path) -> String {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let (profile, _) = runtime.block_on(histv_lib::probe::dovi_record_of(video));
    profile.map_or(String::new(), |p| p.to_string())
}

/// Profile 5 with an RPU on every picture, which packaging accepts.
const P5_RPU: &[u8] = include_bytes!("fixtures/dv_p5_rpu.mp4");

#[test]
fn a_profile_5_re_encode_is_never_written() {
    let modes: [&[&str]; 3] = [&[], &["--no-hdr"], &["--compat"]];
    for mode in modes {
        let flags = [mode, &["-b", "0.05", "-e", "libx265"]].concat();
        let Some((home, dir)) = case() else { return };
        let src = dir.path().join("film.mp4");
        std::fs::write(&src, P5_RPU).unwrap();
        for out in [
            replace(home.path(), &src, &flags),
            delete_source(home.path(), &src, &flags),
        ] {
            assert!(std::fs::read(&src).unwrap() == P5_RPU, "{mode:?}: {out}");
            assert!(out.contains("Dolby Vision profile 5 colours"), "{out}");
        }
        for written in ["converted/film.mp4", "converted/film.mkv"] {
            assert!(!dir.path().join(written).exists(), "{mode:?}");
        }
    }
}

#[test]
fn a_dolby_vision_file_with_no_base_picture_is_never_replaced() {
    for flags in [["--no-hdr", "-b"], ["--compat", "-b"]] {
        let Some((home, dir)) = case() else { return };
        let src = dir.path().join("film.mkv");
        std::fs::write(&src, P5).unwrap();
        let [mode, b] = flags;
        let out = replace(home.path(), &src, &[mode, b, "0.05", "-e", "libx265"]);
        let kept = std::fs::read(&src).unwrap() == P5;
        // Replaced only by an output that still is Dolby Vision.
        let dolby = src.with_extension("mp4");
        assert!(
            kept || (dolby.is_file() && !dovi_profile(&dolby).is_empty()),
            "{mode}: {out}"
        );
        assert!(out.contains("Done:"), "{out}");
        if kept {
            let out = delete_source(home.path(), &src, &[mode, b, "0.05", "-e", "libx265"]);
            assert!(std::fs::read(&src).unwrap() == P5, "{mode}: {out}");
        }
    }
}

#[test]
fn dolby_vision_over_an_hdr10_base_does_not_keep_the_original() {
    for delete in [false, true] {
        let Some((home, dir)) = case() else { return };
        let src = dir.path().join("film.mkv");
        std::fs::write(&src, p81()).unwrap();
        // Below the bitrate, so only the tonemap makes this an encode.
        let flags = ["--no-hdr", "-b", "50"];
        let out = if delete {
            delete_source(home.path(), &src, &flags)
        } else {
            replace(home.path(), &src, &flags)
        };
        assert!(out.contains("Done: 1"), "{out}");
        assert_eq!(src.exists(), !delete, "{out}");
        assert!(delete || std::fs::read(&src).unwrap() != p81(), "{out}");
    }
}

#[test]
fn an_output_without_dolby_vision_carries_no_record_of_it() {
    for container in ["mkv", "mp4"] {
        let Some((home, dir)) = case() else { return };
        let src = dir.path().join("film.mkv");
        std::fs::write(&src, p81()).unwrap();
        assert_eq!(dovi_profile(&src), "8");
        let flags = ["--no-hdr", "--container", container];
        let out = replace(home.path(), &src, &flags);
        let new = src.with_extension(container);
        assert!(std::fs::read(&new).unwrap() != p81(), "{out}");
        assert_eq!(dovi_profile(&new), "", "{container}: {out}");
    }
}

/// The cover pictures of `video`, and where its chapter "One" starts.
fn cover_and_chapter(video: &Path) -> (usize, Option<String>) {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-of", "compact", "-show_entries"])
        .arg("stream_disposition=attached_pic:chapter=start_time:chapter_tags=title")
        .arg(video)
        .output()
        .unwrap();
    let out = String::from_utf8_lossy(&out.stdout);
    let chapter = out.lines().find(|l| l.contains("tag:title=One"));
    let start = chapter.and_then(|l| l.split('|').find_map(|f| f.strip_prefix("start_time=")));
    (
        out.matches("attached_pic=1").count(),
        start.map(str::to_string),
    )
}

/// Each way a Dolby Vision file can be converted: packaged by MP4Box, encoded
/// without the Dolby Vision, and copied.
#[test]
fn a_dolby_vision_file_keeps_its_cover_and_late_chapter() {
    for (flags, container, packaged) in [
        (&["-e", "libx265", "-b", "0.05"][..], "mp4", true),
        (&["--compat", "-b", "0.05"], "mp4", false),
        (
            &["--no-hdr", "-b", "50", "--container", "mkv"],
            "mkv",
            false,
        ),
        (&["-b", "50", "--container", "mkv"], "mkv", false),
    ] {
        cover_and_late_chapter(flags, container, packaged);
    }
}

fn cover_and_late_chapter(flags: &[&str], container: &str, packaged: bool) {
    let Some((home, dir)) = case() else { return };
    let plain = dir.path().join("plain.mkv");
    std::fs::write(&plain, include_bytes!("fixtures/dovi81.mkv")).unwrap();
    let cover = dir.path().join("cover.jpg");
    ffmpeg(
        &["-f", "lavfi", "-i", "color=red:s=64x64", "-frames:v", "1"],
        &cover,
    );
    let chapters = dir.path().join("chapters.txt");
    std::fs::write(
        &chapters,
        ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=200\nEND=900\ntitle=One\n",
    )
    .unwrap();
    let src = dir.path().join("film.mkv");
    let (plain, chapters, cover) = (
        plain.to_str().unwrap(),
        chapters.to_str().unwrap(),
        cover.to_str().unwrap(),
    );
    ffmpeg(
        &[
            "-i",
            plain,
            "-f",
            "ffmetadata",
            "-i",
            chapters,
            // A package holds one video and one AAC track.
            "-map",
            "0:v",
            "-map",
            "0:a",
            "-map_chapters",
            "1",
            "-c:v",
            "copy",
            "-c:a",
            "aac",
            "-attach",
            cover,
            "-metadata:s:t",
            "mimetype=image/jpeg",
            "-metadata:s:t",
            "filename=cover.jpg",
        ],
        &src,
    );
    if dovi_profile(&src).is_empty() {
        return common::skipped("this ffmpeg drops the Dolby Vision record on a remux");
    }
    let before = std::fs::read(&src).unwrap();
    let out = replace(home.path(), &src, flags);
    let tools = Command::new("MP4Box").arg("-version").output().is_ok();
    // Dolby Vision needs MP4 only where MP4Box can package it.
    let container = if packaged && !tools { "mkv" } else { container };
    let new = src.with_extension(container);
    assert!(std::fs::read(&new).unwrap() != before, "{out}");
    assert!(out.contains("Done: 1"), "{out}");
    if packaged && tools {
        assert!(out.contains("Dolby Vision preserved"), "{out}");
        assert_eq!(dovi_profile(&new), "8", "{out}");
    }
    let (covers, chapter) = cover_and_chapter(&new);
    assert_eq!(covers, 1, "{flags:?}: {out}");
    let chapter: f64 = chapter.expect(&out).parse().unwrap();
    // The source starts a few milliseconds late, on its AAC priming.
    assert!((chapter - 0.2).abs() < 0.05, "{flags:?} {chapter}: {out}");
}

/// The packaged Dolby Vision file holds one video and one audio track, so a
/// file with subtitles is converted without it.
#[test]
fn dolby_vision_that_cannot_be_packaged_does_not_keep_the_original() {
    let Some((home, dir)) = case() else { return };
    let src = dir.path().join("film.mkv");
    let before: &[u8] = include_bytes!("fixtures/dovi81.mkv");
    std::fs::write(&src, before).unwrap();
    let out = replace(home.path(), &src, &["-e", "libx265", "-b", "0.05"]);
    let mp4 = src.with_extension("mp4");
    assert!(
        mp4.is_file() || std::fs::read(&src).unwrap() != before,
        "{out}"
    );
    assert!(out.contains("Done: 1"), "{out}");
    assert!(!out.contains("Not converted"), "{out}");
}

/// Dolby Vision over a standard range picture: the 8.1 fixture's video with
/// its stream saying BT.709 and its record saying profile 4.
#[test]
fn a_standard_range_dolby_vision_base_is_not_labelled_pq() {
    let Some((home, dir)) = case() else { return };
    let plain = dir.path().join("plain.mkv");
    std::fs::write(&plain, include_bytes!("fixtures/dovi81.mkv")).unwrap();
    let src = dir.path().join("film.mkv");
    let bt709 = "hevc_metadata=colour_primaries=1:transfer_characteristics=1\
                 :matrix_coefficients=1";
    let from = plain.to_str().unwrap().to_string();
    let args = ["-i", &from, "-map", "0:v", "-c", "copy", "-bsf:v", bt709];
    ffmpeg(&[&args[..], &["-strict", "unofficial"]].concat(), &src);
    if dovi_profile(&src).is_empty() {
        return common::skipped("this ffmpeg drops the Dolby Vision record on a remux");
    }
    let mut data = std::fs::read(&src).unwrap();
    // BlockAddIDExtraData: a size, two version bytes, then profile, level,
    // flags and compatibility id.
    let element = data.windows(2).position(|w| w == [0x41, 0xed]).unwrap();
    let at = element + 3;
    let level = ((data[at + 2] & 1) << 5) | (data[at + 3] >> 3);
    data[at + 2] = (4 << 1) | (level >> 5);
    data[at + 3] = ((level & 31) << 3) | (data[at + 3] & 7);
    data[at + 4] = 2 << 4;
    std::fs::write(&src, data).unwrap();
    assert_eq!(dovi_profile(&src), "4");

    let out = replace(home.path(), &src, &["-e", "libx265", "-b", "0.05"]);
    assert!(out.contains("Done: 1"), "{out}");
    let new = std::fs::read_dir(dir.path())
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.file_stem().unwrap() == "film")
        .unwrap();
    // The picture's own label, then the container's.
    assert_eq!(frame_value(&new, "color_transfer"), "bt709", "{out}");
    let header = header_value(&new, "color_transfer");
    assert_ne!(header, "smpte2084", "{out}");
}

/// A film between two adverts: the second sound track is only in the middle.
fn late_track(dir: &Path, ext: &str, muxer: &str) -> PathBuf {
    let mut joined = Vec::new();
    for (start, seconds, tracks) in [("0", "8", 1), ("8", "2", 2), ("10", "8", 1)] {
        let part = dir.join(format!("part.{ext}"));
        let video = format!("testsrc=size=320x240:rate=25:duration={seconds}");
        let sound = format!("sine=duration={seconds}");
        let mut args = vec!["-f", "lavfi", "-i", &video, "-f", "lavfi", "-i", &sound];
        args.extend(["-map", "0:v", "-map", "1:a"]);
        if tracks == 2 {
            args.extend(["-map", "1:a"]);
        }
        args.extend(["-c:v", "mpeg2video", "-b:v", "8M", "-c:a", "mp2"]);
        args.extend(["-output_ts_offset", start, "-f", muxer]);
        ffmpeg(&args, &part);
        joined.extend(std::fs::read(&part).unwrap());
        std::fs::remove_file(&part).unwrap();
    }
    let film = dir.join(format!("film.{ext}"));
    std::fs::write(&film, joined).unwrap();
    film
}

/// How many sound tracks ffprobe finds when it reads all of `path`.
fn audio_tracks(path: &Path) -> usize {
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-probesize",
            "200M",
            "-analyzeduration",
            "200M",
        ])
        .args(["-select_streams", "a", "-show_entries", "stream=index"])
        .args(["-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    // A transport stream's tracks are listed under its programme too.
    let listed = String::from_utf8_lossy(&out.stdout).into_owned();
    let tracks = listed.lines().map(|l| l.trim_end_matches(','));
    tracks
        .filter(|l| !l.is_empty())
        .collect::<std::collections::BTreeSet<_>>()
        .len()
}

#[test]
fn a_track_that_starts_partway_is_carried_over() {
    for (ext, muxer) in [("ts", "mpegts"), ("vob", "vob")] {
        let Some((home, dir)) = case() else { return };
        let src = late_track(dir.path(), ext, muxer);
        assert_eq!(audio_tracks(&src), 2, "{ext}");
        let out = replace(home.path(), &src, &["-e", "libx265", "-b", "0.05"]);
        assert!(!src.exists(), "{ext}: {out}");
        assert_eq!(audio_tracks(&src.with_extension("mkv")), 2, "{ext}: {out}");
    }
}

/// The `field` the header of `path` states, without reading the stream.
fn header_value(path: &Path, field: &str) -> String {
    first_value(path, &["-nofind_stream_info", "-show_streams"], field)
}

/// The `field` the first frame of `path` states. The stream entry is the
/// frame's on ffmpeg 6.1 and the header's on 8.1.
fn frame_value(path: &Path, field: &str) -> String {
    first_value(path, &["-read_intervals", "%+#1", "-show_frames"], field)
}

fn first_value(path: &Path, how: &[&str], field: &str) -> String {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0", "-of", "compact"])
        .args(how)
        .arg(path)
        .output()
        .unwrap();
    let found = String::from_utf8_lossy(&out.stdout);
    let value = |entry: &str| {
        let value = entry.strip_prefix(field)?.strip_prefix('=')?;
        // ffprobe 4.4 runs a side data section into the line.
        Some(value.trim_end().trim_end_matches("side_data").to_string())
    };
    let found = found.split('|').find_map(value).unwrap_or_default();
    match found.as_str() {
        "unknown" => String::new(),
        _ => found,
    }
}

/// What a player reads `path` by: the frames' value, or the header's where
/// they state none.
fn said(path: &Path, field: &str) -> String {
    Some(frame_value(path, field))
        .filter(|v| !v.is_empty())
        .unwrap_or_else(|| header_value(path, field))
}

/// A second of HEVC whose picture and header state these colours.
fn coloured(path: &Path, primaries: &str, transfer: &str, matrix: &str, more: &[&str]) {
    let label =
        format!("setparams=color_primaries={primaries}:color_trc={transfer}:colorspace={matrix}");
    let source = "testsrc=size=320x240:rate=25:duration=1";
    let args = ["-f", "lavfi", "-i", source, "-vf", &label];
    // Large, so that a re-encode comes out smaller and is kept.
    let codec = ["-c:v", "libx265", "-crf", "4", "-pix_fmt", "yuv420p10le"];
    ffmpeg(&[&args[..], &codec, more].concat(), path);
}

/// A stream that states no colours, under a header that states these.
fn header_only(dir: &Path, ext: &str, primaries: &str, transfer: &str, matrix: &str) -> PathBuf {
    let labelled = dir.join("labelled.mkv");
    coloured(&labelled, "bt2020", transfer, "bt2020nc", &[]);
    let src = dir.join(format!("film.{ext}"));
    let unsaid = "hevc_metadata=colour_primaries=2:transfer_characteristics=2\
                  :matrix_coefficients=2";
    let from = labelled.to_str().unwrap().to_string();
    let args = ["-i", &from, "-c", "copy", "-bsf:v", unsaid];
    let header = ["-color_primaries", primaries, "-color_trc", transfer];
    ffmpeg(
        &[&args[..], &header, &["-colorspace", matrix]].concat(),
        &src,
    );
    std::fs::remove_file(labelled).unwrap();
    src
}

/// Replaces `src` and returns the log. The file there afterwards is the new one.
fn replaced(home: &Path, src: &Path, flags: &[&str]) -> String {
    let before = std::fs::read(src).unwrap();
    let out = replace(home, src, flags);
    let new = std::fs::read(src).unwrap();
    assert!(new != before, "{flags:?}: {out}");
    out
}

const ENCODE: &[&str] = &["-e", "libx265", "-b", "0.05"];
const COPY: &[&str] = &["-b", "100"];
const SDR: &[&str] = &["-e", "libx265", "-b", "50", "--no-hdr"];

/// HDR10 whose label only the container holds, as a label added to a finished
/// file is.
#[test]
fn a_label_only_the_container_holds_is_honoured() {
    for ext in ["mkv", "mp4"] {
        for (flags, wanted) in [(ENCODE, "smpte2084"), (COPY, "smpte2084"), (SDR, "bt709")] {
            let Some((home, dir)) = case() else { return };
            let src = header_only(dir.path(), ext, "bt2020", "smpte2084", "bt2020nc");
            assert_eq!(frame_value(&src, "color_transfer"), "", "{ext}");
            let out = replaced(home.path(), &src, flags);
            assert_eq!(
                said(&src, "color_transfer"),
                wanted,
                "{ext} {flags:?}: {out}"
            );
        }
    }
}

#[test]
fn a_wide_gamut_only_the_container_holds_is_not_renamed() {
    for (primaries, matrix) in [("smpte432", "bt2020nc"), ("bt2020", "ictcp")] {
        for flags in [ENCODE, COPY] {
            let Some((home, dir)) = case() else { return };
            let src = header_only(dir.path(), "mkv", primaries, "smpte2084", matrix);
            let before = std::fs::read(&src).unwrap();
            let out = replace(home.path(), &src, flags);
            let replaced = std::fs::read(&src).unwrap() != before;
            let what = format!("{primaries} {matrix} {flags:?}: {out}");
            // ffmpeg 8.1 gives libx265 no ICtCp picture, so that encode may
            // fail; the original then stays.
            assert!(replaced || matrix == "ictcp" && flags == ENCODE, "{what}");
            assert_eq!(said(&src, "color_primaries"), primaries, "{what}");
            assert_eq!(said(&src, "color_space"), matrix, "{what}");
        }
    }
}

#[test]
fn a_standard_range_wide_gamut_only_the_container_holds_is_kept() {
    for flags in [ENCODE, COPY] {
        let Some((home, dir)) = case() else { return };
        let src = header_only(dir.path(), "mkv", "bt2020", "bt2020-10", "bt2020nc");
        let out = replaced(home.path(), &src, flags);
        assert_eq!(said(&src, "color_primaries"), "bt2020", "{flags:?}: {out}");
    }
}

/// PAL and NTSC-M curves, which ffmpeg's options name otherwise than ffprobe.
#[test]
fn a_gamma_curve_only_the_container_holds_survives_a_copy() {
    for (curve, option) in [("bt470bg", "gamma28"), ("bt470m", "gamma22")] {
        let Some((home, dir)) = case() else { return };
        let labelled = dir.path().join("labelled.mkv");
        coloured(&labelled, "bt470bg", "bt709", "bt470bg", &[]);
        let src = dir.path().join("film.mkv");
        let from = labelled.to_str().unwrap().to_string();
        let unsaid = "hevc_metadata=colour_primaries=2:transfer_characteristics=2\
                      :matrix_coefficients=2";
        let args = ["-i", &from, "-c", "copy", "-bsf:v", unsaid];
        ffmpeg(&[&args[..], &["-color_trc", option]].concat(), &src);
        std::fs::remove_file(labelled).unwrap();
        assert_eq!(header_value(&src, "color_transfer"), curve);
        let out = replaced(home.path(), &src, COPY);
        assert_eq!(said(&src, "color_transfer"), curve, "{out}");
    }
}

/// HLG as broadcasts carry it: the header says BT.2020 standard range and the
/// picture says HLG.
fn broadcast_hlg(path: &Path) {
    let atc = "atc-sei=18:colorprim=bt2020:transfer=bt2020-10:colormatrix=bt2020nc";
    let more = ["-x265-params", atc];
    coloured(path, "bt2020", "bt2020-10", "bt2020nc", &more);
}

#[test]
fn broadcast_hlg_converts_as_hdr() {
    for (flags, wanted) in [(ENCODE, "arib-std-b67"), (SDR, "bt709")] {
        let Some((home, dir)) = case() else { return };
        let src = dir.path().join("film.mkv");
        broadcast_hlg(&src);
        assert_eq!(frame_value(&src, "color_transfer"), "arib-std-b67");
        let out = replaced(home.path(), &src, flags);
        assert_eq!(said(&src, "color_transfer"), wanted, "{flags:?}: {out}");
    }
}

#[test]
fn broadcast_hlg_copied_from_a_transport_stream_stays_hlg() {
    let Some((home, dir)) = case() else { return };
    let src = dir.path().join("film.ts");
    broadcast_hlg(&src);
    let out = replace(home.path(), &src, COPY);
    let new = dir.path().join("film.mkv");
    assert!(!src.exists() && new.exists(), "{out}");
    assert_eq!(said(&new, "color_transfer"), "arib-std-b67", "{out}");
}

#[test]
fn a_header_that_disagrees_with_the_picture_does_not_keep_a_good_conversion() {
    let pq = ("bt2020", "smpte2084", "bt2020nc");
    let bt709 = ("bt709", "bt709", "bt709");
    for (header, picture) in [(pq, bt709), (bt709, pq)] {
        for flags in [ENCODE, COPY] {
            let Some((home, dir)) = case() else { return };
            let plain = dir.path().join("plain.mkv");
            coloured(&plain, picture.0, picture.1, picture.2, &[]);
            let src = dir.path().join("film.mkv");
            let from = plain.to_str().unwrap().to_string();
            let args = ["-i", &from, "-c", "copy", "-color_primaries", header.0];
            let rest = ["-color_trc", header.1, "-colorspace", header.2];
            ffmpeg(&[&args[..], &rest].concat(), &src);
            std::fs::remove_file(plain).unwrap();
            assert_eq!(header_value(&src, "color_transfer"), header.1);
            assert_eq!(frame_value(&src, "color_transfer"), picture.1);
            let out = replaced(home.path(), &src, flags);
            let what = format!("header {} {flags:?}: {out}", header.1);
            assert_eq!(said(&src, "color_transfer"), picture.1, "{what}");
        }
    }
}

/// A recording that goes from one colour label to another partway.
fn label_change(dir: &Path, first: [&str; 3], second: [&str; 3]) -> PathBuf {
    let mut joined = Vec::new();
    for (start, label) in [("0", first), ("2", second)] {
        let part = dir.join("part.ts");
        let more = ["-output_ts_offset", start];
        coloured(&part, label[0], label[1], label[2], &more);
        joined.extend(std::fs::read(&part).unwrap());
        std::fs::remove_file(&part).unwrap();
    }
    let film = dir.join("film.ts");
    std::fs::write(&film, joined).unwrap();
    film
}

/// Each transfer the frames of `path` state.
fn frame_transfers(path: &Path) -> std::collections::BTreeSet<String> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v:0"])
        .args([
            "-show_entries",
            "frame=color_transfer",
            "-of",
            "default=nk=1:nw=1",
        ])
        .arg(path)
        .output()
        .unwrap();
    let found = String::from_utf8_lossy(&out.stdout).into_owned();
    let known = |l: &&str| l.starts_with("smpte") || l.starts_with("bt");
    found.lines().filter(known).map(String::from).collect()
}

#[test]
fn a_picture_that_changes_label_partway_is_not_converted_under_one() {
    let pq = ["bt2020", "smpte2084", "bt2020nc"];
    let bt709 = ["bt709", "bt709", "bt709"];
    for (first, second) in [(pq, bt709), (bt709, pq)] {
        let Some((home, dir)) = case() else { return };
        let src = label_change(dir.path(), first, second);
        assert_eq!(frame_transfers(&src).len(), 2);
        let before = std::fs::read(&src).unwrap();
        let out = replace(home.path(), &src, ENCODE);
        assert_eq!(std::fs::read(&src).unwrap(), before, "{out}");

        // A copy keeps both labels.
        std::fs::remove_file(dir.path().join("film.unverified.mkv")).unwrap();
        let out = replace(home.path(), &src, COPY);
        let new = dir.path().join("film.mkv");
        assert!(!src.exists(), "{out}");
        assert_eq!(frame_transfers(&new).len(), 2, "{out}");
    }
}

/// Advertisements and programmes often name different standard range curves,
/// which players show alike.
#[test]
fn a_change_between_standard_range_labels_does_not_keep_the_original() {
    let bt709 = ["bt709", "bt709", "bt709"];
    for other in [
        ["bt709", "smpte170m", "bt709"],
        ["bt709", "unknown", "bt709"],
    ] {
        let Some((home, dir)) = case() else { return };
        let src = label_change(dir.path(), other, bt709);
        let out = replace(home.path(), &src, ENCODE);
        assert!(!src.exists(), "{other:?}: {out}");
        assert!(dir.path().join("film.mkv").exists(), "{other:?}: {out}");
    }
}

/// Seconds of a film with `tracks` sound tracks, starting at `start`.
fn part(dir: &Path, start: &str, seconds: &str, tracks: usize) -> Vec<u8> {
    let video = format!("testsrc=size=320x240:rate=25:duration={seconds}");
    let picture = ["-c:v", "mpeg2video", "-b:v", "6M"];
    part_of(dir, &video, &picture, start, seconds, tracks)
}

fn part_of(
    dir: &Path,
    video: &str,
    picture: &[&str],
    start: &str,
    seconds: &str,
    tracks: usize,
) -> Vec<u8> {
    let part = dir.join("part.ts");
    let sound = format!("sine=duration={seconds}");
    let mut args = vec!["-f", "lavfi", "-i", video, "-f", "lavfi", "-i", &sound];
    args.extend(["-map", "0:v", "-map", "1:a"]);
    if tracks == 2 {
        args.extend(["-map", "1:a"]);
    }
    args.extend(picture);
    args.extend(["-c:a", "mp2", "-output_ts_offset", start, "-f", "mpegts"]);
    ffmpeg(&args, &part);
    let bytes = std::fs::read(&part).unwrap();
    std::fs::remove_file(&part).unwrap();
    bytes
}

/// The second sound track of an FFmpeg transport stream.
const SECOND_SOUND: u16 = 0x102;

fn pid(packet: &[u8]) -> u16 {
    u16::from(packet[1] & 0x1f) << 8 | u16::from(packet[2])
}

/// The programme table still announces the second sound track, with no data.
fn announced_only(stream: Vec<u8>) -> Vec<u8> {
    let packets = stream.chunks(188).filter(|p| pid(p) != SECOND_SOUND);
    packets.flatten().copied().collect()
}

/// The second sound track's data cannot be read.
fn unreadable(mut stream: Vec<u8>) -> Vec<u8> {
    for packet in stream.chunks_mut(188) {
        if pid(packet) != SECOND_SOUND {
            continue;
        }
        let mut at = 4;
        if packet[3] & 0x20 != 0 {
            at += 1 + usize::from(packet[4]);
        }
        // Past the header of the elementary packet, where one starts.
        if packet[1] & 0x40 != 0 {
            at += 9 + usize::from(packet[at + 8]);
        }
        packet[at..].fill(0);
    }
    stream
}

#[test]
fn a_late_track_that_runs_to_the_end_is_carried_over() {
    let Some((home, dir)) = case() else { return };
    // 150 MB of noise before the second track starts, more than an encode
    // reads to find tracks.
    let noise = "color=gray:size=1280x720:rate=25:duration=3,noise=alls=100:allf=t";
    let fine = ["-c:v", "mpeg2video", "-q:v", "1", "-qmin", "1"];
    let mut film = part_of(dir.path(), noise, &fine, "0", "3", 1);
    assert!(film.len() > 110_000_000, "{}", film.len());
    let plain = "testsrc=size=1280x720:rate=25:duration=3";
    let rate = ["-c:v", "mpeg2video", "-b:v", "6M"];
    film.extend(part_of(dir.path(), plain, &rate, "3", "3", 2));
    let src = dir.path().join("film.ts");
    std::fs::write(&src, film).unwrap();
    assert_eq!(audio_tracks(&src), 2);
    let out = replace(home.path(), &src, COPY);
    assert!(!src.exists(), "{out}");
    assert_eq!(audio_tracks(&src.with_extension("mkv")), 2, "{out}");
}

/// An empty track cannot be told from a scrambled one.
#[test]
fn a_track_announced_with_no_data_is_converted_and_the_original_kept() {
    for empty in 0..3 {
        for flags in [ENCODE, COPY] {
            let Some((home, dir)) = case() else { return };
            let mut film = Vec::new();
            for (n, start) in ["0", "8", "16"].into_iter().enumerate() {
                let tracks = if n == empty { 2 } else { 1 };
                let bytes = part(dir.path(), start, "8", tracks);
                film.extend(announced_only(bytes));
            }
            let src = dir.path().join("film.ts");
            std::fs::write(&src, &film).unwrap();
            let out = replace(home.path(), &src, flags);
            let what = format!("part {empty} {flags:?}: {out}");
            assert_eq!(std::fs::read(&src).unwrap(), film, "{what}");
            let new = src.with_extension("unverified.mkv");
            assert_eq!(audio_tracks(&new), 1, "{what}");
            assert!(out.contains("audio 1 has no data"), "{what}");
        }
    }
}

#[test]
fn a_track_whose_data_cannot_be_read_keeps_the_original() {
    for flags in [ENCODE, COPY] {
        let Some((home, dir)) = case() else { return };
        let film = unreadable(part(dir.path(), "0", "8", 2));
        let src = dir.path().join("film.ts");
        std::fs::write(&src, &film).unwrap();
        let out = replace(home.path(), &src, flags);
        assert_eq!(std::fs::read(&src).unwrap(), film, "{out}");
        assert!(out.contains("1 of 2 audio tracks"), "{flags:?}: {out}");
    }
}

/// The first picture of `path` as RGB, a YUV one converted by `matrix`, then
/// averaged over blocks, which leaves colour and takes out coding noise.
fn rgb(path: &Path, matrix: &str) -> Vec<u8> {
    let filter = match matrix {
        "" => "format=rgb24".to_string(),
        "bt2020nc" => "scale=in_color_matrix=bt2020:in_range=tv,format=rgb24".to_string(),
        m => format!("scale=in_color_matrix={m}:in_range=tv,format=rgb24"),
    };
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-frames:v", "1", "-vf"])
        .arg(format!("{filter},scale=32:18:flags=area"))
        .args(["-pix_fmt", "rgb24", "-f", "rawvideo", "-"])
        .output()
        .unwrap();
    assert!(!out.stdout.is_empty(), "{}", path.display());
    out.stdout
}

/// The mean difference between two pictures, out of 255.
fn difference(a: &[u8], b: &[u8]) -> f64 {
    assert_eq!(a.len(), b.len());
    let sum: u64 = a
        .iter()
        .zip(b)
        .map(|(a, b)| u64::from(a.abs_diff(*b)))
        .sum();
    sum as f64 / a.len() as f64
}

/// RGB colour bars in `codec`, the header stating `header` as primaries and
/// curve.
fn rgb_bars(dir: &Path, name: &str, size: &str, codec: &[&str], header: Option<&str>) -> PathBuf {
    let bars = format!("rgbtestsrc=s={size}:r=25:d=1");
    let src = dir.join(name);
    let plain = dir.join(format!("plain.{}", name.rsplit('.').next().unwrap()));
    let made = if header.is_some() { &plain } else { &src };
    ffmpeg(&[&["-f", "lavfi", "-i", &bars][..], codec].concat(), made);
    if let Some(primaries) = header {
        let from = plain.to_str().unwrap().to_string();
        let args = ["-i", &from, "-c", "copy", "-color_primaries", primaries];
        ffmpeg(&[&args[..], &["-color_trc", "bt709"]].concat(), &src);
        std::fs::remove_file(plain).unwrap();
    }
    src
}

#[test]
fn rgb_video_keeps_its_colours_and_says_how_to_show_them() {
    // Intra only, so the source is large enough to be re-encoded.
    const X264: &[&str] = &[
        "-pix_fmt",
        "rgb24",
        "-c:v",
        "libx264rgb",
        "-qp",
        "0",
        "-g",
        "1",
    ];
    for (name, size, codec, header, matrix) in [
        ("sd.mkv", "320x180", X264, None, "smpte170m"),
        ("hd.mkv", "1280x720", X264, None, "bt709"),
        ("headed.mkv", "320x180", X264, Some("bt709"), "smpte170m"),
        ("wide.mkv", "320x180", X264, Some("bt2020"), "bt2020nc"),
        ("moving.gif", "1280x720", &[][..], None, "bt709"),
    ] {
        for encoder in ["libx265", "libx264"] {
            let Some((home, dir)) = case() else { return };
            let src = rgb_bars(dir.path(), name, size, codec, header);
            let had = rgb(&src, "");
            let kept = dir.path().join("kept");
            std::fs::copy(&src, &kept).unwrap();
            let out = replace(home.path(), &src, &["-e", encoder, "-b", "0.25"]);
            let new = ["mkv", "mp4"].map(|e| src.with_extension(e));
            let new = new.iter().find(|p| p.exists()).expect(&out);
            let what = format!("{name} {encoder}: {out}");
            assert!(
                std::fs::read(new).unwrap() != std::fs::read(&kept).unwrap(),
                "{what}"
            );
            assert_eq!(frame_value(new, "color_space"), matrix, "{what}");
            let off = difference(&had, &rgb(new, matrix));
            assert!(off < 2.5, "{off}: {what}");
        }
    }
}

/// The measure above tells a picture converted by the wrong matrix from a
/// right one.
#[test]
fn a_wrong_matrix_shows_in_the_colours() {
    let Some((_home, dir)) = case() else { return };
    let codec = ["-pix_fmt", "rgb24", "-c:v", "libx264rgb", "-qp", "0"];
    let src = rgb_bars(dir.path(), "src.mkv", "1280x720", &codec, None);
    let wrong = dir.path().join("wrong.mkv");
    let filter = "scale=out_color_matrix=bt601:out_range=tv,format=yuv444p";
    let from = src.to_str().unwrap().to_string();
    let args = ["-i", &from, "-vf", filter, "-c:v", "libx264", "-qp", "0"];
    ffmpeg(&args, &wrong);
    let off = difference(&rgb(&src, ""), &rgb(&wrong, "bt709"));
    assert!(off > 4.0, "{off}");
}

/// ProRes whose frames carry colour code 0, which ffprobe reports as `gbr`.
fn prores_code_0(dir: &Path, header: bool) -> PathBuf {
    let labelled = dir.join("labelled.mov");
    let source = "smptehdbars=s=1280x720:r=25:d=1";
    let label = "format=yuv422p10le,setparams=color_primaries=bt709:color_trc=bt709\
                 :colorspace=bt709:range=tv";
    let args = [
        "-f",
        "lavfi",
        "-i",
        source,
        "-vf",
        label,
        "-c:v",
        "prores_ks",
    ];
    ffmpeg(&args, &labelled);
    let src = dir.join(if header { "film.mov" } else { "film.mkv" });
    let from = labelled.to_str().unwrap().to_string();
    let unsaid = "prores_metadata=color_primaries=unknown:color_trc=unknown:colorspace=unknown";
    let mut args = vec!["-i", &from, "-c", "copy", "-bsf:v", unsaid];
    if !header {
        args.extend(["-color_primaries", "unknown", "-color_trc", "unknown"]);
        args.extend(["-colorspace", "unknown"]);
    }
    ffmpeg(&args, &src);
    std::fs::remove_file(labelled).unwrap();
    assert_eq!(frame_value(&src, "color_space"), "gbr");
    src
}

#[test]
fn yuv_video_is_never_relabelled_rgb() {
    for header in [true, false] {
        for flags in [ENCODE, COPY] {
            let Some((home, dir)) = case() else { return };
            let src = prores_code_0(dir.path(), header);
            let had = header_value(&src, "color_space");
            let out = replace(home.path(), &src, flags);
            let new = ["mov", "mkv"].map(|e| src.with_extension(e));
            let new = new.iter().find(|p| p.exists()).expect(&out);
            let what = format!("header {header} {flags:?}: {out}");
            if header {
                assert_eq!(header_value(new, "color_space"), had, "{what}");
            } else {
                assert_ne!(header_value(new, "color_space"), "gbr", "{what}");
            }
            if flags == ENCODE {
                assert_ne!(frame_value(new, "color_space"), "gbr", "{what}");
            }
        }
    }
}

/// The second sound track is scrambled: the bits are set and the data is not
/// what was sent.
fn scrambled(mut stream: Vec<u8>) -> Vec<u8> {
    for packet in stream.chunks_mut(188) {
        if pid(packet) != SECOND_SOUND {
            continue;
        }
        let mut at = 4;
        if packet[3] & 0x20 != 0 {
            at += 1 + usize::from(packet[4]);
        }
        packet[3] |= 0x80;
        for (n, byte) in packet[at..].iter_mut().enumerate() {
            *byte ^= (n as u8).wrapping_mul(151) | 1;
        }
    }
    stream
}

#[test]
fn a_scrambled_sound_track_keeps_the_original() {
    for flags in [ENCODE, COPY] {
        let Some((home, dir)) = case() else { return };
        let film = scrambled(part(dir.path(), "0", "8", 2));
        let src = dir.path().join("film.ts");
        std::fs::write(&src, &film).unwrap();
        let out = replace(home.path(), &src, flags);
        assert_eq!(std::fs::read(&src).unwrap(), film, "{out}");
        assert!(out.contains("audio 1 has no data"), "{out}");
    }
}

/// A recording that joins SD, HD and wide gamut programmes.
#[test]
fn a_picture_that_changes_gamut_or_matrix_partway_is_not_converted_under_one() {
    let bt709 = ["bt709", "bt709", "bt709"];
    let sd = ["smpte170m", "smpte170m", "smpte170m"];
    let wide = ["bt2020", "bt2020-10", "bt2020nc"];
    let matrix = ["bt709", "bt709", "smpte170m"];
    let gamut = ["bt2020", "bt709", "bt709"];
    for other in [sd, wide, matrix, gamut] {
        for (first, second) in [(bt709, other), (other, bt709)] {
            let Some((home, dir)) = case() else { return };
            let src = label_change(dir.path(), first, second);
            let before = std::fs::read(&src).unwrap();
            let out = replace(home.path(), &src, ENCODE);
            let what = format!("{first:?} {second:?}: {out}");
            assert_eq!(std::fs::read(&src).unwrap(), before, "{what}");
            assert!(out.contains("gamut or matrix partway"), "{what}");

            // A copy keeps both.
            std::fs::remove_file(dir.path().join("film.unverified.mkv")).unwrap();
            let out = replace(home.path(), &src, COPY);
            assert!(!src.exists(), "{first:?} {second:?}: {out}");
        }
    }
}

/// An unlabelled stretch is shown as its neighbours are, and two names for one
/// set of values are no change.
#[test]
fn an_unlabelled_stretch_or_another_name_for_a_matrix_does_not_keep_the_original() {
    let bt709 = ["bt709", "bt709", "bt709"];
    let unsaid = ["unknown", "unknown", "unknown"];
    let pal = ["bt470bg", "bt709", "bt470bg"];
    let same_matrix = ["bt470bg", "bt709", "smpte170m"];
    let ntsc = ["smpte170m", "bt709", "smpte170m"];
    let same_gamut = ["smpte240m", "bt709", "smpte170m"];
    for (first, second) in [
        (bt709, unsaid),
        (unsaid, bt709),
        (pal, same_matrix),
        (ntsc, same_gamut),
    ] {
        let Some((home, dir)) = case() else { return };
        let src = label_change(dir.path(), first, second);
        let out = replace(home.path(), &src, ENCODE);
        assert!(!src.exists(), "{first:?} {second:?}: {out}");
    }
}

/// An MPEG-4 AVI with B-frames, or an MPEG-2 program stream whose sound starts
/// late: neither container gives every picture a display time.
fn untimed(dir: &Path, ext: &str, video: &str) -> PathBuf {
    let src = dir.join(format!("film.{ext}"));
    let sound = if ext == "avi" { "0" } else { "0.7" };
    #[rustfmt::skip]
    ffmpeg(&[
        "-f", "lavfi", "-i", "testsrc2=size=320x240:rate=25:duration=4",
        "-itsoffset", sound, "-f", "lavfi", "-i", "sine=duration=4",
        "-c:v", video, "-bf", if video == "libx264" { "0" } else { "2" },
        "-c:a", "ac3",
    ], &src);
    src
}

/// Each picture's time as a player shows them, in order.
fn picture_times(path: &Path, stream: &str) -> Vec<f64> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", stream, "-show_entries"])
        .args(["frame=best_effort_timestamp_time", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.split(',').next()?.parse().ok())
        .collect()
}

/// The first sound against the first picture, and each picture against the first.
fn timing(path: &Path) -> (f64, Vec<f64>) {
    let pictures = picture_times(path, "v:0");
    let offset = picture_times(path, "a:0")[0] - pictures[0];
    (offset, pictures.iter().map(|t| t - pictures[0]).collect())
}

#[test]
fn a_copy_from_avi_or_a_program_stream_keeps_its_picture_times() {
    for (ext, video) in [
        ("avi", "mpeg4"),
        ("vob", "mpeg2video"),
        ("mpg", "mpeg1video"),
    ] {
        for container in ["mp4", "mkv"] {
            let Some((home, dir)) = case() else { return };
            let src = untimed(dir.path(), ext, video);
            let (offset, _) = timing(&src);
            let log = replace(home.path(), &src, &["-b", "100", "--container", container]);
            assert!(!src.exists() && log.contains("-c:v copy"), "{log}");
            let (has, pictures) = timing(&src.with_extension(container));
            assert_eq!(pictures.len(), 100, "{log}");
            let steps = pictures.windows(2).map(|w| w[1] - w[0]);
            assert!(steps.clone().all(|s| (s - 0.04).abs() < 0.002), "{log}");
            assert!((offset - has).abs() < 0.02, "{offset} {has}: {log}");
        }
    }
}

/// ffmpeg 4.4 to 8.1 do not time these right with the times worked out: H.264
/// loses a picture's length of sync, and packed B-frames come out of order.
#[test]
fn a_copy_that_worked_out_times_would_spoil_is_left_as_it_was() {
    let Some((home, dir)) = case() else { return };
    let src = untimed(dir.path(), "avi", "libx264");
    let (offset, _) = timing(&src);
    let log = replace(home.path(), &src, &["-b", "100", "--container", "mp4"]);
    assert!(!src.exists() && !log.contains("+genpts"), "{log}");
    let (has, _) = timing(&src.with_extension("mp4"));
    assert!((offset - has).abs() < 0.02, "{offset} {has}: {log}");

    // Marked as holding packed B-frames.
    let src = untimed(dir.path(), "avi", "mpeg4");
    let mut file = std::fs::read(&src).unwrap();
    let marks: Vec<usize> = (0..file.len() - 13)
        .filter(|&i| file[i..].starts_with(b"Lavc") && file[i - 4..i] == [0, 0, 1, 0xB2])
        .collect();
    assert!(!marks.is_empty(), "no encoder mark in the pictures");
    for at in marks {
        // "Lavc58.134.100" on ffmpeg 4.4 is one byte longer than the mark.
        let length = file[at..]
            .iter()
            .take_while(|&&b| b.is_ascii_alphanumeric() || b == b'.')
            .count();
        file[at..at + length].fill(0);
        file[at..at + 13].copy_from_slice(b"DivX503b1393p");
    }
    std::fs::write(&src, &file).unwrap();
    let log = replace(home.path(), &src, &["-b", "100", "--container", "mkv"]);
    assert!(
        log.contains("-c:v copy") && !log.contains("+genpts"),
        "{log}"
    );
}
