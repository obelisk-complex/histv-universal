//! An original that would lose extra data is replaced only when the user
//! accepted that loss. Run against the real CLI and ffmpeg.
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
    let bitrate: &[&str] = if flags.contains(&"-b") {
        &[]
    } else {
        &["-b", "0.5"]
    };
    let out = Command::new(env!("CARGO_BIN_EXE_histv-cli"))
        .args(["--output-mode", "replace", "--overwrite", "yes"])
        .args(["--fallback", "yes", "--save-log", "false"])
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
fn a_predicted_loss_keeps_the_original_and_writes_a_new_file_by_default() {
    let Some((home, dir)) = case() else { return };
    let src = transparent(dir.path());
    let before = std::fs::read(&src).unwrap();
    let out = replace(home.path(), &src, &[]);
    assert!(out.contains("See-through areas turn solid"), "{out}");
    assert_eq!(std::fs::read(&src).unwrap(), before, "{out}");
    assert!(dir.path().join("output/film.mkv").is_file(), "{out}");
}

#[test]
fn an_accepted_loss_replaces_the_original() {
    let Some((home, dir)) = case() else { return };
    let src = transparent(dir.path());
    let before = std::fs::read(&src).unwrap();
    let out = replace(home.path(), &src, &["--data-loss", "convert"]);
    assert!(out.contains("converting anyway"), "{out}");
    assert_ne!(std::fs::read(&src).unwrap(), before, "{out}");
    assert!(!dir.path().join("film.unverified.mkv").exists(), "{out}");
}

#[test]
fn skip_leaves_the_file_alone() {
    let Some((home, dir)) = case() else { return };
    let src = transparent(dir.path());
    let before = std::fs::read(&src).unwrap();
    let out = replace(home.path(), &src, &["--data-loss", "skip"]);
    assert!(out.contains("skipped"), "{out}");
    assert_eq!(std::fs::read(&src).unwrap(), before, "{out}");
    assert!(!dir.path().join("output").exists(), "{out}");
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
    let out = replace(home.path(), &src, &["--data-loss", "skip"]);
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

#[test]
fn a_dolby_vision_file_with_no_base_picture_is_never_replaced() {
    for flags in [["--no-hdr", "-b"], ["--compat", "-b"]] {
        let Some((home, dir)) = case() else { return };
        let src = dir.path().join("film.mkv");
        std::fs::write(&src, P5).unwrap();
        let [mode, b] = flags;
        let out = replace(
            home.path(),
            &src,
            &["--data-loss", "convert", mode, b, "0.05", "-e", "libx265"],
        );
        let kept = std::fs::read(&src).unwrap() == P5;
        // Replaced only by an output that still is Dolby Vision.
        let dolby = src.with_extension("mp4");
        assert!(
            kept || (dolby.is_file() && !dovi_profile(&dolby).is_empty()),
            "{mode}: {out}"
        );
        assert!(out.contains("Done:"), "{out}");
        assert!(!out.contains("loses Dolby Vision"), "{out}");
    }
}

#[test]
fn a_forced_re_encode_to_sdr_is_predicted() {
    let Some((home, dir)) = case() else { return };
    let src = dir.path().join("film.mkv");
    std::fs::write(&src, p81()).unwrap();
    // Below the bitrate, so only the tonemap makes this an encode.
    let out = replace(home.path(), &src, &["--no-hdr", "-b", "50"]);
    assert!(out.contains("would lose Dolby Vision"), "{out}");
    assert!(out.contains("Failed: 0"), "{out}");
    assert!(dir.path().join("output/film.mkv").is_file(), "{out}");
    assert_eq!(std::fs::read(&src).unwrap(), p81(), "{out}");
}

#[test]
fn an_accepted_dolby_vision_loss_leaves_no_record_behind() {
    for container in ["mkv", "mp4"] {
        let Some((home, dir)) = case() else { return };
        let src = dir.path().join("film.mkv");
        std::fs::write(&src, p81()).unwrap();
        assert_eq!(dovi_profile(&src), "8");
        let flags = [
            "--data-loss",
            "convert",
            "--no-hdr",
            "--container",
            container,
        ];
        let out = replace(home.path(), &src, &flags);
        let new = src.with_extension(container);
        assert!(std::fs::read(&new).unwrap() != p81(), "{out}");
        assert_eq!(dovi_profile(&new), "", "{container}: {out}");
    }
}

/// No second pass is made over Dolby Vision output, so neither a cover image
/// nor a late first chapter is put back. Both are said before the batch.
#[test]
fn a_dolby_vision_cover_and_late_chapter_are_predicted() {
    let Some((home, dir)) = case() else { return };
    let plain = dir.path().join("plain.mkv");
    std::fs::write(&plain, p81()).unwrap();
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
            "-map",
            "0",
            "-map_chapters",
            "1",
            "-c",
            "copy",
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
    let out = replace(
        home.path(),
        &src,
        &["--data-loss", "convert", "--compat", "-b", "0.05"],
    );
    assert!(out.contains("The cover picture is gone"), "{out}");
    // A late first chapter is put back, so nothing is said of it.
    assert!(!out.contains("Chapter marks"), "{out}");
    assert!(std::fs::read(&src).ok().as_ref() != Some(&before), "{out}");
    assert!(out.contains("Done: 1"), "{out}");
}

fn packages_dolby_vision() -> bool {
    Command::new("MP4Box")
        .arg("-version")
        .output()
        .is_ok_and(|out| {
            let version = [out.stdout, out.stderr].concat();
            histv_lib::dovi_tools::mp4box_supports_dvp(&String::from_utf8_lossy(&version))
        })
}

/// Subtitles go into the packaged Dolby Vision file, so no loss is said.
#[test]
fn dolby_vision_packaged_with_subtitles_is_not_said_to_be_lost() {
    if !packages_dolby_vision() {
        return common::skipped("no MP4Box that packages Dolby Vision");
    }
    let Some((home, dir)) = case() else { return };
    let src = dir.path().join("film.mkv");
    let before: &[u8] = include_bytes!("fixtures/dovi81.mkv");
    std::fs::write(&src, before).unwrap();
    let out = replace(
        home.path(),
        &src,
        &["--data-loss", "convert", "-e", "libx265", "-b", "0.05"],
    );
    assert!(!out.contains("Dolby Vision brightness"), "{out}");
    let mp4 = src.with_extension("mp4");
    assert!(
        mp4.is_file() || std::fs::read(&src).unwrap() != before,
        "{out}"
    );
    assert!(out.contains("Done: 1"), "{out}");
    assert!(!out.contains("Not converted"), "{out}");
}
