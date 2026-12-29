//! Replace mode leaves a file with its tags and track names, or leaves it
//! alone. Runs the real CLI with the system ffmpeg.

#![cfg(all(unix, feature = "cli", feature = "dovi"))]

mod common;

use std::path::{Path, PathBuf};
use std::process::Command;

fn run(program: &str, args: &[&str]) -> String {
    let out = Command::new(program).args(args).output().unwrap();
    assert!(
        out.status.success(),
        "{program} {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn text(path: &Path) -> &str {
    path.to_str().unwrap()
}

/// Run histv-cli on `src` with a private HOME; returns its log.
fn cli(home: &Path, mode: &str, flags: &[&str], src: &Path) -> String {
    let out = Command::new(env!("CARGO_BIN_EXE_histv-cli"))
        .args(["--output-mode", mode, "--overwrite", "yes"])
        .args(flags)
        .arg(src)
        .env("HOME", home)
        .env("XDG_DATA_HOME", home)
        .env("XDG_CONFIG_HOME", home)
        .current_dir(home)
        .output()
        .unwrap();
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The tags someone put on the file: everything but what a muxer writes.
/// MP4 holds a track's name as its handler name.
fn tags(video: &Path) -> Vec<String> {
    let out = run(
        "ffprobe",
        &[
            "-v",
            "error",
            "-show_entries",
            "format_tags:stream=codec_type:stream_tags:chapter_tags",
            "-of",
            "flat",
            text(video),
        ],
    );
    let mut kept: Vec<String> = out
        .lines()
        .filter_map(|line| {
            let (key, value) = line.split_once('=')?;
            let (at, name) = key.rsplit_once(".tags.")?;
            let name = name.to_lowercase().replace("handler_name", "title");
            let generated = ["Handler", "Lavc", "@GPAC", "und\"", "\"eng\"", "Core Media"];
            let wanted = match name.as_str() {
                "title" | "language" | "comment" | "artist" | "imdb" | "date" | "grouping"
                | "description" | "synopsis" | "show" | "season_number" | "episode_sort"
                | "episode_id" | "network" | "track" | "disc" | "compilation" => {
                    !generated.iter().any(|g| value.contains(g))
                }
                _ => false,
            };
            // A file's time is wanted; MP4Box gives its tracks their own.
            let wanted = wanted || (name == "creation_time" && at == "format");
            wanted.then(|| format!("{at} {name}={value}"))
        })
        .collect();
    kept.sort();
    kept.dedup();
    kept
}

const TAGS: &str = ";FFMETADATA1\ntitle=The Film\nartist=A Director\ncomment=my notes\n";

/// `video` with a title and language on every track, and file tags; `custom`
/// is a tag no MP4 tool has a standard place for.
fn tagged(dir: &Path, video: &Path, name: &str, custom: &str, audio: u32) -> PathBuf {
    with_metadata(dir, video, name, &format!("{TAGS}{custom}"), audio)
}

/// As `tagged`, with these file tags and no others.
fn with_metadata(dir: &Path, video: &Path, name: &str, file_tags: &str, audio: u32) -> PathBuf {
    let metadata = dir.join("tags.txt");
    std::fs::write(&metadata, file_tags).unwrap();
    let out = dir.join(name);
    #[rustfmt::skip]
    let mut args = vec![
        "-v", "error", "-y", "-i", text(video), "-f", "lavfi", "-i", "sine=d=1",
        "-f", "ffmetadata", "-i", text(&metadata),
        "-map", "0:v:0",
    ];
    for _ in 0..audio {
        args.extend(["-map", "1"]);
    }
    #[rustfmt::skip]
    args.extend([
        "-map_metadata", "2", "-c:v", "copy", "-c:a", "aac",
        "-strict", "unofficial",
        "-metadata:s:v:0", "title=Main picture", "-metadata:s:v:0", "language=fre",
        "-metadata:s:a:0", "title=Surround", "-metadata:s:a:0", "language=jpn",
    ]);
    if audio > 1 {
        args.extend(["-metadata:s:a:1", "title=Commentary: Director"]);
    }
    if name.ends_with(".mp4") {
        #[rustfmt::skip]
        args.extend([
            "-movflags", "use_metadata_tags",
            "-metadata:s:v:0", "handler_name=Main picture",
            "-metadata:s:a:0", "handler_name=Surround",
        ]);
    }
    args.push(text(&out));
    run("ffmpeg", &args);
    out
}

fn sdr(dir: &Path) -> PathBuf {
    let video = dir.join("video.mp4");
    #[rustfmt::skip]
    run("ffmpeg", &[
        "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=320x240:r=24:d=1",
        "-c:v", "libx264", text(&video),
    ]);
    video
}

/// An HEVC stream with HDR10+ on every picture, in MP4.
fn hdr10plus(dir: &Path) -> PathBuf {
    let plain = dir.join("plain.h265");
    #[rustfmt::skip]
    run("ffmpeg", &[
        "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=d=1:r=25:s=320x240",
        "-pix_fmt", "yuv420p10le", "-c:v", "libx265", "-x265-params",
        "log-level=error:bframes=0:colorprim=bt2020:transfer=smpte2084:colormatrix=bt2020nc",
        text(&plain),
    ]);
    let meta = hdr10plus::metadata::Hdr10PlusMetadata {
        itu_t_t35_country_code: 0xB5,
        itu_t_t35_terminal_provider_code: 0x3C,
        itu_t_t35_terminal_provider_oriented_code: 1,
        application_identifier: 4,
        application_version: 1,
        num_windows: 1,
        profile: "A".into(),
        ..Default::default()
    };
    let nal = hdr10plus::hevc::encode_hdr10plus_nal(&meta, false).unwrap();
    let stream = std::fs::read(&plain).unwrap();
    let starts: Vec<usize> = (0..stream.len().saturating_sub(2))
        .filter(|&i| stream[i..i + 3] == [0, 0, 1])
        .collect();
    let mut with = stream[..starts[0]].to_vec();
    for (n, &start) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(stream.len());
        let body = &stream[start + 3..end];
        if (body[0] >> 1) & 0x3f < 32 && body.len() > 2 && body[2] & 0x80 != 0 {
            with.extend([0, 0, 0, 1]);
            with.extend_from_slice(&nal);
        }
        with.extend_from_slice(&stream[start..end]);
    }
    let h265 = dir.join("hdr.h265");
    std::fs::write(&h265, with).unwrap();
    let mp4 = dir.join("hdr.mp4");
    #[rustfmt::skip]
    run("ffmpeg", &["-v", "error", "-y", "-r", "25", "-i", text(&h265), "-c", "copy", text(&mp4)]);
    mp4
}

struct Case {
    home: tempfile::TempDir,
    dir: tempfile::TempDir,
}

fn case() -> Option<Case> {
    if !common::require_ffmpeg() {
        common::skipped("ffmpeg not found");
        return None;
    }
    Some(Case {
        home: tempfile::tempdir().unwrap(),
        dir: tempfile::tempdir().unwrap(),
    })
}

impl Case {
    /// Replace `src`: it must be converted, to `container`, with every tag.
    fn converts(&self, src: &Path, flags: &[&str], container: &str) {
        let before = tags(src);
        let original = std::fs::read(src).unwrap();
        let log = cli(self.home.path(), "replace", flags, src);
        let out = src.with_extension(container);
        assert!(out.exists(), "{log}");
        assert!(std::fs::read(&out).ok() != Some(original), "{log}");
        let mut after = tags(&out);
        // A new file may gain a time of its own.
        if !before.iter().any(|t| t.contains("creation_time")) {
            after.retain(|t| !t.contains("creation_time"));
        }
        assert_eq!(after, before, "{log}");
    }

    /// Replace `src`: it must be left as it was.
    fn keeps(&self, src: &Path, flags: &[&str]) {
        let original = std::fs::read(src).unwrap();
        let log = cli(self.home.path(), "replace", flags, src);
        assert!(std::fs::read(src).unwrap() == original, "{log}");
        // Named ahead of the encode, or by the check after it.
        assert!(
            log.contains("Some track names, languages or file details are gone")
                || log.contains("the output loses the"),
            "{log}"
        );
    }
}

/// The names of the atoms in an MP4's iTunes list, which is what players read.
fn ilst(video: &Path) -> Vec<String> {
    fn walk(data: &[u8], path: &[&[u8]], found: &mut Vec<String>) {
        let mut at = 0;
        while at + 8 <= data.len() {
            let size = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
            let (header, size) = match size {
                1 => (
                    16,
                    u64::from_be_bytes(data[at + 8..at + 16].try_into().unwrap()) as usize,
                ),
                0 => (8, data.len() - at),
                size => (8, size),
            };
            assert!(size >= header && at + size <= data.len(), "broken MP4");
            let kind = &data[at + 4..at + 8];
            let body = &data[at + header..at + size];
            match path.split_first() {
                None => found.push(kind.iter().map(|&b| b as char).collect()),
                // "meta" has a version ahead of its boxes.
                Some((&first, rest)) if first == kind => {
                    walk(&body[if kind == b"meta" { 4 } else { 0 }..], rest, found)
                }
                _ => {}
            }
            at += size;
        }
    }
    let mut found = Vec::new();
    walk(
        &std::fs::read(video).unwrap(),
        &[b"moov", b"udta", b"meta", b"ilst"],
        &mut found,
    );
    found
}

/// Convert into an output folder, which checks nothing; returns the MP4.
fn into_folder(c: &Case, flags: &[&str], src: &Path) -> PathBuf {
    let out = c.dir.path().join("out");
    let mut flags = flags.to_vec();
    flags.extend(["--output", text(&out)]);
    let log = cli(c.home.path(), "folder", &flags, src);
    let video = out.join(src.with_extension("mp4").file_name().unwrap());
    assert!(video.exists(), "{log}");
    video
}

fn with_cover(dir: &Path, video: &Path) -> PathBuf {
    let cover = dir.join("cover.jpg");
    #[rustfmt::skip]
    run("ffmpeg", &[
        "-v", "error", "-y", "-f", "lavfi", "-i", "color=red:s=64x64", "-frames:v", "1",
        text(&cover),
    ]);
    let out = dir.join("film.mkv");
    #[rustfmt::skip]
    run("ffmpeg", &[
        "-v", "error", "-y", "-i", text(video), "-map", "0", "-c", "copy",
        "-attach", text(&cover), "-metadata:s:t:0", "mimetype=image/jpeg",
        "-metadata:s:t:0", "filename=cover.jpg", text(&out),
    ]);
    out
}

const ENCODE: &[&str] = &["-b", "0.001", "-e", "libx265"];
const TO_MP4: &[&str] = &["-b", "0.001", "-e", "libx265", "--container", "mp4"];
const TO_MKV: &[&str] = &["-b", "0.001", "-e", "libx265", "--container", "mkv"];
const IMDB: &str = "IMDB=tt000\n";

#[test]
fn hdr10plus_reinjection_keeps_the_tags_in_matroska() {
    let Some(c) = case() else { return };
    let video = hdr10plus(c.dir.path());
    let src = tagged(c.dir.path(), &video, "film.mkv", IMDB, 2);
    c.converts(&src, ENCODE, "mkv");
}

/// MP4 has no place of its own for a track's title.
#[test]
fn an_mp4_output_keeps_tags_and_track_names() {
    let Some(c) = case() else { return };
    let src = tagged(c.dir.path(), &sdr(c.dir.path()), "film.mkv", "", 2);
    c.converts(&src, TO_MP4, "mp4");
}

#[test]
fn a_copy_into_mp4_keeps_tags_and_track_names() {
    let Some(c) = case() else { return };
    let src = tagged(c.dir.path(), &sdr(c.dir.path()), "film.mkv", "", 2);
    c.converts(&src, &["-b", "900", "--container", "mp4"], "mp4");
}

#[test]
fn custom_tags_alone_are_written_to_mp4() {
    let Some(c) = case() else { return };
    let video = sdr(c.dir.path());
    let src = with_metadata(
        c.dir.path(),
        &video,
        "film.mkv",
        ";FFMETADATA1\nIMDB=tt000\n",
        1,
    );
    c.converts(&src, TO_MP4, "mp4");
}

/// Whether this ffmpeg writes a custom tag to MP4 as a "----" atom, beside the
/// cover and the atoms players read: HISTV's own does from n8.1.4.
fn writes_freeform(dir: &Path) -> bool {
    let probe = dir.join("freeform.mp4");
    #[rustfmt::skip]
    run("ffmpeg", &[
        "-v", "error", "-y", "-f", "lavfi", "-i", "sine=d=0.1",
        "-metadata", "IMDB=tt000", text(&probe),
    ]);
    ilst(&probe).contains(&"----".into())
}

/// Any other ffmpeg writes a custom tag to MP4 only by moving every tag out of
/// the atoms players read.
#[test]
fn standard_tags_stay_where_players_read_them() {
    let Some(c) = case() else { return };
    let src = tagged(c.dir.path(), &sdr(c.dir.path()), "film.mkv", IMDB, 1);
    let atoms = ilst(&into_folder(&c, TO_MP4, &src));
    assert!(atoms.contains(&"\u{a9}nam".into()), "{atoms:?}");
    assert!(atoms.contains(&"\u{a9}ART".into()), "{atoms:?}");
    if !writes_freeform(c.dir.path()) {
        return c.keeps(&src, TO_MP4);
    }
    assert!(atoms.contains(&"----".into()), "{atoms:?}");
    c.converts(&src, TO_MP4, "mp4");
    let atoms = ilst(&src.with_extension("mp4"));
    for atom in ["\u{a9}nam", "\u{a9}ART", "----"] {
        assert!(atoms.contains(&atom.into()), "{atoms:?}");
    }
}

#[test]
fn a_cover_outlives_a_custom_tag() {
    let Some(c) = case() else { return };
    let video = sdr(c.dir.path());
    let video = with_metadata(
        c.dir.path(),
        &video,
        "plain.mkv",
        ";FFMETADATA1\nIMDB=tt000\n",
        1,
    );
    let src = with_cover(c.dir.path(), &video);
    let atoms = ilst(&into_folder(&c, TO_MP4, &src));
    assert!(atoms.contains(&"covr".into()), "{atoms:?}");
    if !writes_freeform(c.dir.path()) {
        return c.keeps(&src, TO_MP4);
    }
    assert!(atoms.contains(&"----".into()), "{atoms:?}");
    c.converts(&src, TO_MP4, "mp4");
    let atoms = ilst(&src.with_extension("mp4"));
    for atom in ["covr", "----"] {
        assert!(atoms.contains(&atom.into()), "{atoms:?}");
    }
}

/// The MP4Box route writes standard tags and track names.
#[test]
fn a_dolby_vision_encode_keeps_the_tags() {
    let Some(c) = case() else { return };
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dovi81.mkv");
    let src = tagged(c.dir.path(), &fixture, "film.mp4", "", 1);
    if !has_mp4box() {
        return;
    }
    c.converts(&src, ENCODE, "mp4");
}

/// MP4Box has other names than ffmpeg's for some of them.
#[test]
fn a_dolby_vision_encode_keeps_a_date_and_the_like() {
    let Some(c) = case() else { return };
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dovi81.mkv");
    let more = "date=2024-03-02\ngrouping=G\ndescription=D\nsynopsis=S\nshow=Sh\n\
                season_number=2\nepisode_sort=5\nepisode_id=E5\nnetwork=N\ntrack=3\n\
                disc=1\ncompilation=1\n";
    let src = tagged(c.dir.path(), &fixture, "film.mp4", more, 1);
    if !has_mp4box() {
        return;
    }
    c.converts(&src, ENCODE, "mp4");
}

/// It has no place for a custom tag, so the original stays.
#[test]
fn a_dolby_vision_file_with_a_custom_tag_is_kept() {
    let Some(c) = case() else { return };
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dovi81.mkv");
    let src = tagged(c.dir.path(), &fixture, "film.mp4", IMDB, 1);
    // ffmpeg 4.4 cannot make the fixture: it loses the Dolby Vision record,
    // and the file then takes the ordinary route, which holds the tag.
    if !has_mp4box() || !has_dovi_record(&src) {
        return;
    }
    c.keeps(&src, ENCODE);
}

const RECORDED: &str = "creation_time=2024-05-06T07:08:09.000000Z\n";

/// A camera's MP4 says when it was recorded; ffmpeg drops that unasked.
#[test]
fn a_reencode_keeps_the_recording_time() {
    let Some(c) = case() else { return };
    let src = tagged(c.dir.path(), &sdr(c.dir.path()), "film.mp4", RECORDED, 1);
    assert!(tags(&src).iter().any(|t| t.contains("creation_time")));
    c.converts(&src, ENCODE, "mp4");
}

#[test]
fn a_dolby_vision_encode_keeps_the_recording_time() {
    let Some(c) = case() else { return };
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/dovi81.mkv");
    let src = tagged(c.dir.path(), &fixture, "film.mp4", RECORDED, 1);
    if !has_mp4box() {
        return;
    }
    c.converts(&src, ENCODE, "mp4");
}

/// movenc writes some values another way than the camera or tagger did.
#[test]
fn a_location_and_a_padded_track_number_are_not_lost() {
    let Some(c) = case() else { return };
    let more = "location=+51.5074-000.1278+012.345/\ntrack=03\n";
    let src = tagged(c.dir.path(), &sdr(c.dir.path()), "film.mp4", more, 1);
    let original = std::fs::read(&src).unwrap();
    let log = cli(c.home.path(), "replace", ENCODE, &src);
    assert!(std::fs::read(&src).unwrap() != original, "{log}");
}

/// A two-track file with `video` and `audio` as its language codes.
fn in_languages(c: &Case, video: &str, audio: &str) -> PathBuf {
    let plain = sdr(c.dir.path());
    let src = c.dir.path().join("film.mkv");
    let (video, audio) = (format!("language={video}"), format!("language={audio}"));
    #[rustfmt::skip]
    run("ffmpeg", &[
        "-v", "error", "-y", "-i", text(&plain), "-f", "lavfi", "-i", "sine=d=1",
        "-map", "0:v", "-map", "1", "-c:v", "copy", "-c:a", "aac",
        "-metadata:s:v:0", &video, "-metadata:s:a:0", &audio, text(&src),
    ]);
    src
}

fn languages(video: &Path) -> String {
    #[rustfmt::skip]
    let out = run("ffprobe", &[
        "-v", "error", "-show_entries", "stream_tags=language", "-of", "csv=p=0", text(video),
    ]);
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// MP4 holds three letters: "fr" and "GER" say the same as "fre" and "ger".
#[test]
fn a_short_language_code_is_written_to_mp4_in_full() {
    let Some(c) = case() else { return };
    let src = in_languages(&c, "fr", "GER");
    let log = cli(c.home.path(), "replace", TO_MP4, &src);
    assert!(!src.exists(), "{log}");
    assert_eq!(languages(&src.with_extension("mp4")), "fre ger", "{log}");
}

/// MP4 as ffmpeg writes it cannot say which English, or two languages.
#[test]
fn a_region_or_a_second_language_keeps_the_original() {
    for code in ["en-US", "eng,fre"] {
        let Some(c) = case() else { return };
        let src = in_languages(&c, "eng", code);
        c.keeps(&src, TO_MP4);
    }
}

/// Overlapping lines have the MP4 rewritten once more.
#[test]
fn rewritten_subtitles_leave_the_other_tracks_their_tags() {
    let Some(c) = case() else { return };
    let subtitles = c.dir.path().join("a.srt");
    std::fs::write(
        &subtitles,
        "1\n00:00:00,100 --> 00:00:00,800\none\n\n2\n00:00:00,400 --> 00:00:00,900\ntwo\n",
    )
    .unwrap();
    let plain = tagged(c.dir.path(), &sdr(c.dir.path()), "plain.mkv", "", 2);
    let src = c.dir.path().join("film.mkv");
    #[rustfmt::skip]
    run("ffmpeg", &[
        "-v", "error", "-y", "-i", text(&plain), "-i", text(&subtitles),
        "-map", "0", "-map", "1", "-c", "copy",
        "-metadata:s:s:0", "title=Signs", "-metadata:s:s:0", "language=spa",
        text(&src),
    ]);
    c.converts(&src, &["--compat"], "mp4");
}

/// Matroska cannot hold MP4 timed text, whether the video is encoded or copied.
#[test]
fn mp4_timed_text_goes_into_matroska_as_srt() {
    for bitrate in ["0.001", "900"] {
        let Some(c) = case() else { return };
        let subtitles = c.dir.path().join("a.srt");
        std::fs::write(&subtitles, "1\n00:00:00,100 --> 00:00:00,800\none line\n").unwrap();
        let src = c.dir.path().join("film.mp4");
        #[rustfmt::skip]
        run("ffmpeg", &[
            "-v", "error", "-y", "-i", text(&sdr(c.dir.path())), "-i", text(&subtitles),
            "-map", "0", "-map", "1", "-c:v", "copy", "-c:s", "mov_text",
            "-metadata:s:s:0", "language=spa", text(&src),
        ]);
        c.converts(
            &src,
            &["-b", bitrate, "-e", "libx265", "--container", "mkv"],
            "mkv",
        );
        let out = src.with_extension("mkv");
        #[rustfmt::skip]
        let codec = run("ffprobe", &[
            "-v", "error", "-select_streams", "s", "-show_entries", "stream=codec_name",
            "-of", "csv=p=0", text(&out),
        ]);
        assert_eq!(codec.trim(), "subrip");
        let cues = run(
            "ffmpeg",
            &["-v", "error", "-i", text(&out), "-f", "srt", "-"],
        );
        assert!(cues.contains("one line"), "{cues}");
    }
}

fn has_dovi_record(video: &Path) -> bool {
    let out = run(
        "ffprobe",
        &["-v", "error", "-show_streams", "-of", "flat", text(video)],
    );
    out.contains("DOVI configuration record")
}

fn has_mp4box() -> bool {
    let found = Command::new("MP4Box")
        .arg("-version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !found {
        common::skipped("MP4Box not found");
    }
    found
}

/// The codec of the first video track.
fn codec(video: &Path) -> String {
    #[rustfmt::skip]
    let out = run("ffprobe", &[
        "-v", "error", "-select_streams", "v:0", "-show_entries", "stream=codec_name",
        "-of", "csv=p=0", text(video),
    ]);
    out.trim().trim_end_matches(',').to_string()
}

/// `--codec auto`, the default, keeps H.264 as H.264, and the plan names the
/// encoder that does it.
#[test]
fn auto_codec_follows_each_file() {
    let Some(c) = case() else { return };
    let video = sdr(c.dir.path());
    let src = c.dir.path().join("film.mkv");
    run(
        "ffmpeg",
        &[
            "-v",
            "error",
            "-y",
            "-i",
            text(&video),
            "-c",
            "copy",
            text(&src),
        ],
    );
    let log = cli(c.home.path(), "replace", &["-b", "0.001"], &src);
    assert_eq!(codec(&src), "h264", "{log}");
    let plan = log.lines().find(|l| l.contains("Encoding plan")).unwrap();
    assert!(plan.contains("264") && !plan.contains("hevc"), "{plan}");
}

/// Compatibility mode is H.264 whatever `--codec` says.
#[test]
fn compatibility_mode_overrides_the_codec() {
    let Some(c) = case() else { return };
    let src = sdr(c.dir.path());
    let out = c.dir.path().join("out");
    let flags = ["--compat", "--codec", "hevc", "--output", text(&out)];
    let log = cli(c.home.path(), "folder", &flags, &src);
    assert_eq!(codec(&out.join("video.mp4")), "h264", "{log}");
}

/// Start and title of each chapter.
fn chapters(video: &Path) -> Vec<(f64, String)> {
    #[rustfmt::skip]
    let out = run("ffprobe", &[
        "-v", "error", "-show_entries", "chapter=start_time:chapter_tags=title",
        "-of", "json", text(video),
    ]);
    let found: serde_json::Value = serde_json::from_str(&out).unwrap();
    found["chapters"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| {
            let start: f64 = c["start_time"].as_str().unwrap().parse().unwrap();
            let title = c["tags"]["title"].as_str().unwrap_or_default();
            (start, title.to_string())
        })
        .collect()
}

/// Chapters at 2-3s and 4-6s, with a gap before, between and after.
fn late_chapters(dir: &Path) -> PathBuf {
    let list = dir.join("chapters.txt");
    std::fs::write(
        &list,
        ";FFMETADATA1\n\
         [CHAPTER]\nTIMEBASE=1/1000\nSTART=2000\nEND=3000\ntitle=One\n\
         [CHAPTER]\nTIMEBASE=1/1000\nSTART=4000\nEND=6000\ntitle=Two \\= half\n",
    )
    .unwrap();
    let src = dir.join("film.mkv");
    #[rustfmt::skip]
    run("ffmpeg", &[
        "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc2=s=320x240:r=24:d=8",
        "-f", "lavfi", "-i", "sine=d=8", "-f", "ffmetadata", "-i", text(&list),
        "-map", "0", "-map", "1", "-map_chapters", "2", "-c:v", "libx264", "-c:a", "aac",
        text(&src),
    ]);
    src
}

fn assert_chapters(video: &Path, wanted: &[(f64, &str)], log: &str) {
    let found = chapters(video);
    assert_eq!(found.len(), wanted.len(), "{found:?}\n{log}");
    for ((start, title), (at, name)) in found.iter().zip(wanted) {
        assert!((start - at).abs() < 0.1, "{found:?}\n{log}");
        assert_eq!(title, name, "{log}");
    }
}

/// MP4 moves a first chapter to zero unless a blank one leads to it.
#[test]
fn a_late_first_chapter_stays_where_it_was_in_mp4() {
    for flags in [TO_MP4, &["-b", "900", "--container", "mp4"]] {
        let Some(c) = case() else { return };
        let src = late_chapters(c.dir.path());
        let original = std::fs::read(&src).unwrap();
        let log = cli(c.home.path(), "replace", flags, &src);
        let out = src.with_extension("mp4");
        assert!(std::fs::read(&out).is_ok_and(|o| o != original), "{log}");
        assert_chapters(&out, &[(0.0, ""), (2.0, "One"), (4.0, "Two = half")], &log);
    }
}

#[test]
fn matroska_needs_no_blank_chapter() {
    let Some(c) = case() else { return };
    let src = late_chapters(c.dir.path());
    let log = cli(c.home.path(), "replace", ENCODE, &src);
    assert_chapters(&src, &[(2.0, "One"), (4.0, "Two = half")], &log);
}

fn mp4_box(kind: &[u8], body: &[u8]) -> Vec<u8> {
    let size = u32::try_from(body.len() + 8).unwrap().to_be_bytes();
    [&size[..], kind, body].concat()
}

/// An iTunes atom holding one value of the given type.
fn atom(name: &[u8; 4], kind: u32, value: &[u8]) -> Vec<u8> {
    let data = [&kind.to_be_bytes()[..], &[0; 4], value].concat();
    mp4_box(name, &mp4_box(b"data", &data))
}

fn freeform(name: &str, value: &str) -> Vec<u8> {
    let label = |kind: &[u8], s: &str| mp4_box(kind, &[&[0; 4][..], s.as_bytes()].concat());
    let data = [&1u32.to_be_bytes()[..], &[0; 4], value.as_bytes()].concat();
    let body = [
        label(b"mean", "com.apple.iTunes"),
        label(b"name", name),
        mp4_box(b"data", &data),
    ];
    mp4_box(b"----", &body.concat())
}

/// An H.264 MP4 whose iTunes list holds `atoms`.
fn with_atoms(dir: &Path, atoms: &[Vec<u8>]) -> PathBuf {
    let plain = std::fs::read(sdr(dir)).unwrap();
    let mut out = Vec::new();
    let mut at = 0;
    while at < plain.len() {
        let size = u32::from_be_bytes(plain[at..at + 4].try_into().unwrap()) as usize;
        let body = &plain[at + 8..at + size];
        if &plain[at + 4..at + 8] != b"moov" {
            out.extend_from_slice(&plain[at..at + size]);
            at += size;
            continue;
        }
        // Last in the file, so no offset into the data moves.
        assert_eq!(at + size, plain.len());
        let mut moov = Vec::new();
        let mut child = 0;
        while child < body.len() {
            let size = u32::from_be_bytes(body[child..child + 4].try_into().unwrap()) as usize;
            if &body[child + 4..child + 8] != b"udta" {
                moov.extend_from_slice(&body[child..child + size]);
            }
            child += size;
        }
        let hdlr = mp4_box(b"hdlr", &[&[0; 8][..], b"mdirappl", &[0; 9]].concat());
        let ilst = mp4_box(b"ilst", &atoms.concat());
        let meta = mp4_box(b"meta", &[&[0; 4][..], &hdlr, &ilst].concat());
        moov.extend(mp4_box(b"udta", &meta));
        out.extend(mp4_box(b"moov", &moov));
        at = plain.len();
    }
    let src = dir.join("film.mp4");
    std::fs::write(&src, out).unwrap();
    src
}

/// ffmpeg never reads these, so no check of what ffprobe lists misses them.
#[test]
fn an_atom_ffmpeg_cannot_read_keeps_the_original() {
    let unread: [(&[u8; 4], u32, &[u8]); 5] = [
        (b"tmpo", 21, &[0, 120]),
        (b"purl", 0, b"http://example.org/feed"),
        (b"\xa9wrk", 1, b"Work"),
        (b"\xa9mvn", 1, b"Movement"),
        (b"shwm", 21, &[1]),
    ];
    for (name, kind, value) in unread {
        for flags in [TO_MKV, TO_MP4] {
            let Some(c) = case() else { return };
            let atoms = [atom(b"\xa9nam", 1, b"The Film"), atom(name, kind, value)];
            let src = with_atoms(c.dir.path(), &atoms);
            let original = std::fs::read(&src).unwrap();
            let log = cli(c.home.path(), "replace", flags, &src);
            assert!(std::fs::read(&src).unwrap() == original, "{log}");
            let name: String = name.iter().map(|&b| char::from(b)).collect();
            assert!(
                log.contains("Some track names, languages or file details are gone"),
                "{name}: {log}"
            );
        }
    }
}

/// The atoms that are carried today, some under another name.
#[test]
fn atoms_ffmpeg_carries_do_not_keep_the_original() {
    let strings: [&[u8; 4]; 14] = [
        b"\xa9nam", b"\xa9ART", b"aART", b"\xa9alb", b"\xa9day", b"\xa9com", b"\xa9inf",
        b"\xa9cpy", b"\xa9grp", b"\xa9lyr", b"desc", b"ldes", b"tvsh", b"keyw",
    ];
    for flags in [TO_MKV, TO_MP4] {
        let Some(c) = case() else { return };
        let mut atoms: Vec<Vec<u8>> = strings.iter().map(|n| atom(n, 1, b"2020")).collect();
        atoms.extend([
            atom(b"gnre", 0, &[0, 9]),
            atom(b"trkn", 0, &[0, 0, 0, 3, 0, 9, 0, 0]),
            atom(b"disk", 0, &[0, 0, 0, 1, 0, 2]),
            atom(b"cpil", 21, &[1]),
            atom(b"tvsn", 21, &[0, 0, 0, 2]),
            atom(b"\xa9xyz", 1, b"+51.5000-000.1000/"),
        ]);
        if writes_freeform(c.dir.path()) {
            atoms.push(freeform("MyTag", "mine"));
        }
        let src = with_atoms(c.dir.path(), &atoms);
        let original = std::fs::read(&src).unwrap();
        let log = cli(c.home.path(), "replace", flags, &src);
        let out = src.with_extension(if flags == TO_MKV { "mkv" } else { "mp4" });
        assert!(std::fs::read(&out).is_ok_and(|o| o != original), "{log}");
    }
}

/// MP4 writes custom tags as keys where there is nothing else to write.
#[test]
fn a_freeform_atom_alone_is_carried_into_mp4() {
    let Some(c) = case() else { return };
    let src = with_atoms(c.dir.path(), &[freeform("MyTag", "mine")]);
    let original = std::fs::read(&src).unwrap();
    let log = cli(c.home.path(), "replace", TO_MP4, &src);
    assert!(std::fs::read(&src).unwrap() != original, "{log}");
}
