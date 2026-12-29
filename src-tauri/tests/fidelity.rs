//! What a re-encode could silently lose: it is carried, or replace mode leaves
//! the file alone. Runs the real CLI with the ffmpeg on PATH.

#![cfg(all(unix, feature = "cli"))]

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

fn ffmpeg(args: &[&str], out: &Path) {
    let mut all = vec!["-nostdin", "-v", "error", "-y"];
    all.extend(args);
    all.push(text(out));
    run("ffmpeg", &all);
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
    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    fn replace(&self, src: &Path, flags: &[&str]) -> String {
        self.run(src, &[&["--output-mode", "replace"][..], flags].concat())
    }

    fn run(&self, src: &Path, flags: &[&str]) -> String {
        let out = Command::new(env!("CARGO_BIN_EXE_histv-cli"))
            .args(["--overwrite", "yes"])
            .args(if flags.contains(&"-b") {
                &[][..]
            } else {
                &["-b", "0.001"][..]
            })
            .args(flags)
            .arg(src)
            .env("HOME", self.home.path())
            .env("XDG_DATA_HOME", self.home.path())
            .env("XDG_CONFIG_HOME", self.home.path())
            .current_dir(self.home.path())
            .output()
            .unwrap();
        String::from_utf8_lossy(&out.stderr).into_owned()
    }

    /// Replace `src`: it must be converted to `container`.
    fn converts(&self, src: &Path, flags: &[&str], container: &str) -> (PathBuf, String) {
        let original = std::fs::read(src).unwrap();
        let log = self.replace(src, flags);
        let out = src.with_extension(container);
        assert!(std::fs::read(&out).is_ok_and(|o| o != original), "{log}");
        (out, log)
    }

    /// Replace `src`: it must be left as it was, for the reason `why`.
    fn keeps(&self, src: &Path, flags: &[&str], why: &str) {
        let original = std::fs::read(src).unwrap();
        let log = self.replace(src, flags);
        assert!(std::fs::read(src).unwrap() == original, "{log}");
        // Named ahead of the encode, or by the check after it.
        let ahead = log.contains("Some track names, languages or file details are gone")
            || why.contains("transparency") && log.contains("See-through areas turn solid");
        assert!(ahead || log.contains(why), "{why}: {log}");
    }
}

/// How many frames of `video` have a line of ffprobe's output holding `what`.
fn frames_with(video: &Path, what: &str) -> usize {
    #[rustfmt::skip]
    let out = run("ffprobe", &[
        "-v", "error", "-select_streams", "v:0", "-show_entries",
        "frame=interlaced_frame,top_field_first:frame_side_data_list",
        "-of", "compact", text(video),
    ]);
    out.lines().filter(|l| l.contains(what)).count()
}

/// An H.264 stream with a CEA-608 caption pair ahead of every picture.
fn captioned(c: &Case) -> PathBuf {
    let plain = c.path("plain.h264");
    #[rustfmt::skip]
    ffmpeg(&[
        "-f", "lavfi", "-i", "testsrc2=s=320x240:r=25:d=2", "-pix_fmt", "yuv420p",
        "-c:v", "libx264", "-bf", "0", "-f", "h264",
    ], &plain);
    let data = std::fs::read(&plain).unwrap();
    // A user data SEI (ITU-T T.35, ATSC "GA94") holding one caption triplet.
    let payload = [
        0xB5, 0x00, 0x31, b'G', b'A', b'9', b'4', 0x03, 0x41, 0xFF, 0xFC, 0x94, 0x2C, 0xFF,
    ];
    let mut sei = vec![0, 0, 0, 1, 0x06, 0x04, payload.len() as u8];
    sei.extend(payload);
    sei.push(0x80);
    let mut out = Vec::new();
    let mut done = 0;
    for i in 0..data.len().saturating_sub(3) {
        // Ahead of each coded slice.
        if data[i..i + 3] == [0, 0, 1] && matches!(data[i + 3] & 0x1F, 1 | 5) {
            let at = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
            out.extend(&data[done..at]);
            out.extend(&sei);
            done = at;
        }
    }
    out.extend(&data[done..]);
    let stream = c.path("captioned.h264");
    std::fs::write(&stream, out).unwrap();
    let src = c.path("film.mkv");
    ffmpeg(&["-r", "25", "-i", text(&stream), "-c", "copy"], &src);
    assert_eq!(frames_with(&src, "Closed Captions"), 50);
    src
}

/// ffmpeg 4.4's libx265 accepts `-a53cc` and writes no captions.
fn x265_writes_captions(c: &Case, src: &Path) -> bool {
    let trial = c.path("trial.mkv");
    ffmpeg(&["-i", text(src), "-c:v", "libx265", "-a53cc", "1"], &trial);
    frames_with(&trial, "Closed Captions") > 0
}

#[test]
fn captions_go_into_hevc_and_h264() {
    for encoder in ["libx265", "libx264"] {
        let Some(c) = case() else { return };
        let src = captioned(&c);
        if encoder == "libx265" && !x265_writes_captions(&c, &src) {
            c.keeps(&src, &["-e", encoder], "closed captions");
            continue;
        }
        let (out, log) = c.converts(&src, &["-e", encoder], "mkv");
        assert_eq!(frames_with(&out, "Closed Captions"), 50, "{log}");
    }
}

#[test]
fn captions_an_encoder_cannot_carry_keep_the_original() {
    if !common::has_encoder("libsvtav1") {
        return common::skipped("no libsvtav1");
    }
    let Some(c) = case() else { return };
    let src = captioned(&c);
    c.keeps(&src, &["-e", "libsvtav1"], "closed captions");
}

#[test]
fn transparency_keeps_the_original() {
    let shapes = "color=red:s=64x64:d=1:r=10,format=rgba,colorchannelmixer=aa=0.5";
    for (name, codec) in [("film.mov", "png"), ("film.mov", "qtrle")] {
        let Some(c) = case() else { return };
        let src = c.path(name);
        ffmpeg(&["-f", "lavfi", "-i", shapes, "-c:v", codec], &src);
        c.keeps(&src, &["-e", "libx265"], "transparency");
    }
    let Some(c) = case() else { return };
    let src = c.path("film.gif");
    #[rustfmt::skip]
    ffmpeg(&[
        "-f", "lavfi", "-i",
        "color=red:s=64x64:d=1:r=10,format=rgba,geq=r=255:g=0:b=0:a='if(lt(X,32),0,255)',\
         split[a][b];[a]palettegen=reserve_transparent=1[p];[b][p]paletteuse",
    ], &src);
    c.keeps(&src, &["-e", "libx265"], "transparency");
}

/// An alpha channel that hides nothing is no loss.
#[test]
fn an_opaque_alpha_channel_does_not_keep_the_original() {
    let Some(c) = case() else { return };
    let src = c.path("film.mov");
    #[rustfmt::skip]
    ffmpeg(&[
        "-f", "lavfi", "-i", "testsrc2=s=64x64:d=1:r=10,format=rgba", "-c:v", "png",
    ], &src);
    c.converts(&src, &["-e", "libx265", "--container", "mkv"], "mkv");
}

#[test]
fn a_transparent_animated_webp_keeps_the_original() {
    if !common::has_encoder("libwebp_anim") {
        return common::skipped("no libwebp_anim");
    }
    let Some(c) = case() else { return };
    let src = c.path("film.webp");
    #[rustfmt::skip]
    ffmpeg(&[
        "-f", "lavfi", "-i",
        "testsrc2=s=64x64:d=1:r=10,format=rgba,colorchannelmixer=aa=0.5",
        "-c:v", "libwebp_anim",
    ], &src);
    c.keeps(&src, &["-e", "libx265"], "transparency");
}

fn has_stereo(video: &Path) -> bool {
    #[rustfmt::skip]
    let out = run("ffprobe", &[
        "-v", "error", "-show_entries", "stream_side_data_list", "-of", "compact",
        text(video),
    ]);
    out.contains("Stereo 3D")
}

#[test]
fn stereo_3d_survives_mp4_and_matroska() {
    for container in ["mp4", "mkv"] {
        let Some(c) = case() else { return };
        let src = c.path("film.mkv");
        #[rustfmt::skip]
        ffmpeg(&[
            "-f", "lavfi", "-i", "testsrc2=s=320x240:d=1", "-c:v", "libx264",
            "-metadata:s:v:0", "stereo_mode=left_right",
        ], &src);
        assert!(has_stereo(&src));
        let (out, log) = c.converts(
            &src,
            &["-e", "libx265", "--container", container],
            container,
        );
        assert!(has_stereo(&out), "{log}");
    }
}

#[tokio::test]
async fn a_lost_3d_layout_is_caught() {
    let Some(c) = case() else { return };
    let (stereo, flat) = (c.path("stereo.mkv"), c.path("flat.mkv"));
    let picture = ["-f", "lavfi", "-i", "testsrc2=s=64x64:d=1", "-c:v", "mpeg4"];
    ffmpeg(&picture, &flat);
    ffmpeg(
        &[&picture[..], &["-metadata:s:v:0", "stereo_mode=left_right"]].concat(),
        &stereo,
    );
    assert_eq!(
        histv_lib::fidelity::layout_lost(&stereo, &flat).await,
        Err("the output loses the 3D layout".to_string())
    );
    assert_eq!(
        histv_lib::fidelity::layout_lost(&stereo, &stereo).await,
        Ok(())
    );
}

#[test]
fn libx264_keeps_interlaced_video_interlaced() {
    for (order, top) in [("tff", "1"), ("bff", "0")] {
        for container in ["mp4", "mkv"] {
            let Some(c) = case() else { return };
            let src = c.path("film.ts");
            let filter = format!("setfield={order}");
            #[rustfmt::skip]
            ffmpeg(&[
                "-f", "lavfi", "-i", "testsrc2=s=320x240:r=25:d=2", "-vf", &filter,
                "-c:v", "mpeg2video", "-flags", "+ildct+ilme", "-b:v", "4M",
            ], &src);
            let wanted = format!("interlaced_frame=1|top_field_first={top}");
            assert_eq!(frames_with(&src, &wanted), 50);
            let flags = ["-e", "libx264", "-c", "h264", "--container", container];
            let (out, log) = c.converts(&src, &flags, container);
            assert_eq!(frames_with(&out, &wanted), 50, "{log}");
        }
    }
}

/// An MKV whose sound has `metadata` set on it.
fn with_track(c: &Case, metadata: &[&str]) -> PathBuf {
    let src = c.path("film.mkv");
    #[rustfmt::skip]
    let mut args = vec![
        "-f", "lavfi", "-i", "testsrc2=s=320x240:d=1", "-f", "lavfi", "-i", "sine=d=1",
        "-c:v", "libx264", "-c:a", "aac",
    ];
    args.extend(metadata);
    ffmpeg(&args, &src);
    src
}

#[test]
fn a_flag_or_track_tag_mp4_cannot_hold_keeps_the_original() {
    for (metadata, why) in [
        (["-disposition:a:0", "original"], "original flag"),
        (["-metadata:s:a:0", "MYTAG=mine"], "MYTAG tag"),
        (["-metadata:s:v:0", "MYVTAG=mine"], "MYVTAG tag"),
    ] {
        let Some(c) = case() else { return };
        let src = with_track(&c, &metadata);
        c.keeps(&src, &["-e", "libx265", "--container", "mp4"], why);
        let Some(c) = case() else { return };
        let src = with_track(&c, &metadata);
        c.converts(&src, &["-e", "libx265", "--container", "mkv"], "mkv");
    }
}

/// ffmpeg 4.4's MP4 muxer drops the commentary and hearing impaired marks.
fn mp4_takes_commentary_marks(c: &Case, src: &Path) -> bool {
    let trial = c.path("trial.mp4");
    ffmpeg(&["-i", text(src), "-map", "0", "-c", "copy"], &trial);
    #[rustfmt::skip]
    let marks = run("ffprobe", &[
        "-v", "error", "-select_streams", "a:0", "-show_entries",
        "stream_disposition=comment,hearing_impaired", "-of", "csv=p=0", text(&trial),
    ]);
    marks.trim() == "1,1"
}

#[test]
fn a_commentary_flag_goes_into_mp4() {
    let Some(c) = case() else { return };
    let src = with_track(&c, &["-disposition:a:0", "comment+hearing_impaired"]);
    let flags = ["-e", "libx265", "--container", "mp4"];
    if mp4_takes_commentary_marks(&c, &src) {
        c.converts(&src, &flags, "mp4");
    } else {
        c.keeps(&src, &flags, "track names");
    }
}

fn probed(video: &Path, field: &str) -> String {
    let entries = format!("stream={field}");
    #[rustfmt::skip]
    let out = run("ffprobe", &[
        "-v", "error", "-select_streams", "v:0", "-show_entries", &entries,
        "-of", "csv=p=0", text(video),
    ]);
    out.lines()
        .next()
        .unwrap_or_default()
        .trim_matches(',')
        .to_string()
}

fn full_colour_source(c: &Case) -> PathBuf {
    let src = c.path("film.mkv");
    #[rustfmt::skip]
    ffmpeg(&[
        "-f", "lavfi", "-i", "testsrc2=s=320x240:d=1", "-pix_fmt", "yuv444p", "-c:v", "libx264",
    ], &src);
    assert_eq!(probed(&src, "pix_fmt"), "yuv444p");
    src
}

/// A graphics card encoder is not used where it would drop colour, so none is
/// needed for this.
#[test]
fn full_colour_is_kept_on_the_processor_by_default() {
    for (encoder, codec) in [
        ("libx265", "hevc"),
        ("hevc_nvenc", "hevc"),
        ("h264_nvenc", "h264"),
    ] {
        let Some(c) = case() else { return };
        let src = full_colour_source(&c);
        let (out, log) = c.converts(&src, &["-e", encoder, "-c", codec], "mkv");
        assert_eq!(probed(&out, "pix_fmt"), "yuv444p", "{log}");
        assert_eq!(probed(&out, "codec_name"), codec, "{log}");
        assert_eq!(log.contains("on the CPU"), encoder != "libx265", "{log}");
    }
}

#[test]
fn full_colour_av1_cannot_keep_leaves_the_original() {
    if !common::has_encoder("libsvtav1") {
        return common::skipped("no libsvtav1");
    }
    let Some(c) = case() else { return };
    let src = full_colour_source(&c);
    c.keeps(&src, &["-e", "libsvtav1"], "colour data");
}

fn interlaced_source(c: &Case) -> PathBuf {
    let src = c.path("film.ts");
    #[rustfmt::skip]
    ffmpeg(&[
        "-f", "lavfi", "-i", "testsrc2=s=320x240:r=25:d=2", "-vf", "setfield=tff",
        "-c:v", "mpeg2video", "-flags", "+ildct+ilme", "-b:v", "4M",
    ], &src);
    src
}

#[test]
fn interlaced_video_headed_for_hevc_becomes_interlaced_h264() {
    let Some(c) = case() else { return };
    let src = interlaced_source(&c);
    let flags = ["-e", "libx265", "-c", "hevc", "--container", "mkv"];
    let (out, log) = c.converts(&src, &flags, "mkv");
    assert_eq!(probed(&out, "codec_name"), "h264", "{log}");
    assert_eq!(
        frames_with(&out, "interlaced_frame=1|top_field_first=1"),
        50,
        "{log}"
    );
}

#[test]
fn interlaced_video_can_keep_its_codec_or_be_skipped() {
    let flags = ["-e", "libx265", "-c", "hevc", "--container", "mkv"];
    let Some(c) = case() else { return };
    let src = interlaced_source(&c);
    let kept = [&flags[..], &["--interlaced", "keep-codec"]].concat();
    let (out, log) = c.converts(&src, &kept, "mkv");
    assert_eq!(probed(&out, "codec_name"), "hevc", "{log}");
    assert!(log.contains("comb-shaped"), "{log}");

    let Some(c) = case() else { return };
    let src = interlaced_source(&c);
    let skipped = [&flags[..], &["--interlaced", "skip"]].concat();
    c.keeps(&src, &skipped, "Skipped (interlaced)");
    assert!(!c.path("film.mkv").exists());
}

/// RGB has a colour sample for every pixel, as 4:4:4 does.
#[test]
fn rgb_sources_keep_full_colour() {
    for (name, codec, pix_fmt) in [
        ("film.mkv", "ffv1", "bgr0"),
        ("film.mov", "qtrle", "rgb24"),
        ("film.avi", "rawvideo", "pal8"),
    ] {
        let Some(c) = case() else { return };
        let src = c.path(name);
        #[rustfmt::skip]
        ffmpeg(&[
            "-f", "lavfi", "-i", "testsrc2=s=320x240:d=1", "-pix_fmt", pix_fmt, "-c:v", codec,
        ], &src);
        assert_eq!(probed(&src, "pix_fmt"), pix_fmt);
        let (out, log) = c.converts(&src, &["-e", "libx265", "--container", "mp4"], "mp4");
        assert_eq!(probed(&out, "pix_fmt"), "yuv444p", "{log}");
    }
}

/// Motion JPEG in a video container is video, not a still picture.
#[test]
fn full_colour_motion_jpeg_converts() {
    let Some(c) = case() else { return };
    let src = c.path("film.avi");
    #[rustfmt::skip]
    ffmpeg(&[
        "-f", "lavfi", "-i", "testsrc2=s=320x240:d=1", "-f", "lavfi", "-i", "sine=d=1",
        "-pix_fmt", "yuvj444p", "-c:v", "mjpeg", "-c:a", "aac",
    ], &src);
    let (out, log) = c.converts(&src, &["-e", "libx265", "--container", "mkv"], "mkv");
    assert_eq!(probed(&out, "pix_fmt"), "yuv444p", "{log}");
}

#[test]
fn interlaced_motion_jpeg_stays_interlaced() {
    let Some(c) = case() else { return };
    let src = c.path("film.mov");
    #[rustfmt::skip]
    ffmpeg(&[
        "-f", "lavfi", "-i", "testsrc2=s=320x240:r=25:d=2", "-vf", "setfield=tff",
        "-pix_fmt", "yuvj422p", "-c:v", "mjpeg", "-field_order", "tt",
    ], &src);
    assert_eq!(probed(&src, "field_order"), "tt");
    let flags = ["-e", "libx265", "-c", "hevc", "--container", "mkv"];
    let (out, log) = c.converts(&src, &flags, "mkv");
    assert_eq!(probed(&out, "codec_name"), "h264", "{log}");
    assert_eq!(
        frames_with(&out, "interlaced_frame=1|top_field_first=1"),
        50,
        "{log}"
    );
}

/// The mean blue-difference of each field of the first frame.
fn field_colour(video: &Path) -> Vec<f64> {
    #[rustfmt::skip]
    let out = run("ffmpeg", &[
        "-nostdin", "-v", "error", "-i", text(video), "-vf",
        "setfield=tff,separatefields,signalstats,metadata=mode=print:key=lavfi.signalstats.UAVG:file=-",
        "-frames:v", "2", "-f", "null", "-",
    ]);
    out.lines()
        .filter_map(|l| l.strip_prefix("lavfi.signalstats.UAVG="))
        .map(|v| v.parse().unwrap())
        .collect()
}

/// Red in one field and blue in the other must not run into each other when
/// the colour is subsampled.
#[test]
fn interlaced_colour_stays_in_its_field() {
    for (pix_fmt, flags) in [
        ("yuv422p", &["-e", "libx264", "-c", "h264"][..]),
        (
            "yuv422p",
            &["-e", "libx265", "--interlaced", "keep-codec"][..],
        ),
    ] {
        let Some(c) = case() else { return };
        let src = c.path("film.mkv");
        let filter = format!(
            "format={pix_fmt},geq=lum='random(1)*255':cb='if(mod(Y,2),240,90)':cr='if(mod(Y,2),110,240)',\
             setfield=tff"
        );
        #[rustfmt::skip]
        ffmpeg(&[
            "-f", "lavfi", "-i", "nullsrc=s=320x240:r=25:d=1", "-vf", &filter,
            "-c:v", "ffv1",
        ], &src);
        let had = field_colour(&src);
        assert!((had[0] - had[1]).abs() > 100.0, "{had:?}");
        // Enough bitrate that only the scaling can change the colour.
        let flags = [flags, &["--container", "mkv", "-b", "4"]].concat();
        let (out, log) = c.converts(&src, &flags, "mkv");
        assert_eq!(probed(&out, "pix_fmt"), "yuv420p", "{log}");
        let has = field_colour(&out);
        for (had, has) in had.iter().zip(&has) {
            assert!((had - has).abs() < 8.0, "{had} became {has}: {log}");
        }
    }
}

#[test]
fn an_unknown_choice_in_a_job_file_is_refused() {
    for job in [r#""interlaced":"keepcodec""#, r#""fullColour":"Fast""#] {
        let Some(c) = case() else { return };
        let path = c.path("job.json");
        std::fs::write(&path, format!(r#"{{"files":[],{job}}}"#)).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_histv-cli"))
            .arg("--job")
            .arg(&path)
            .env("HOME", c.home.path())
            .output()
            .unwrap();
        let log = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(4), "{log}");
        assert!(log.contains("expected one of"), "{log}");
    }
}

/// 4:2:0 needs even sides, and Motion JPEG can have odd ones.
#[test]
fn odd_sized_motion_jpeg_converts() {
    let Some(c) = case() else { return };
    let src = c.path("film.avi");
    #[rustfmt::skip]
    ffmpeg(&[
        "-f", "lavfi", "-i", "color=s=322x242:d=1,format=yuvj420p",
        "-vf", "crop=321:241:0:0:exact=1", "-c:v", "mjpeg",
    ], &src);
    assert_eq!(probed(&src, "width"), "321");
    let (out, log) = c.converts(&src, &["-e", "libx265", "--container", "mkv"], "mkv");
    assert_eq!(probed(&out, "width"), "322", "{log}");
}

/// Tonemapping upsamples the colour, which must happen within each field too.
#[test]
fn interlaced_hdr_is_tonemapped_one_field_at_a_time() {
    let Some(c) = case() else { return };
    let src = c.path("film.mkv");
    #[rustfmt::skip]
    ffmpeg(&[
        "-f", "lavfi", "-i", "nullsrc=s=320x240:r=25:d=1", "-vf",
        "format=yuv420p10le,geq=lum='300+random(1)*200':cb='if(mod(Y,2),640,400)':\
         cr='if(mod(Y,2),440,640)',setfield=tff,\
         setparams=color_primaries=bt2020:color_trc=arib-std-b67:colorspace=bt2020nc",
        "-c:v", "ffv1",
    ], &src);
    let had = field_colour(&src);
    assert!((had[0] - had[1]).abs() > 200.0, "{had:?}");
    let flags = [
        "-e",
        "libx264",
        "-c",
        "h264",
        "--no-hdr",
        // Replacing an HDR original with standard range is a choice.
        "--data-loss",
        "convert",
        "--container",
        "mkv",
        "-b",
        "4",
    ];
    let (out, log) = c.converts(&src, &flags, "mkv");
    assert!(log.contains("tonemap"), "{log}");
    assert_eq!(
        frames_with(&out, "interlaced_frame=1|top_field_first=1"),
        25,
        "{log}"
    );
    let has = field_colour(&out);
    // Ten-bit values; scaled as one picture the fields end up 70 apart.
    assert_eq!(probed(&out, "pix_fmt"), "yuv420p10le", "{log}");
    assert!((has[0] - has[1]).abs() > 200.0, "{has:?}: {log}");
}

/// Motion JPEG of 321x241.
fn odd_motion_jpeg(src: &Path, pix_fmt: &str) {
    let filter = format!("crop=321:241:0:0:exact=1,format={pix_fmt}");
    #[rustfmt::skip]
    ffmpeg(&[
        "-f", "lavfi", "-i", "color=s=322x242:d=1,format=yuvj444p",
        "-vf", &filter, "-c:v", "mjpeg",
    ], src);
}

fn size(video: &Path) -> String {
    format!("{}x{}", probed(video, "width"), probed(video, "height"))
}

/// The card's size fix must work from the size it is given to encode.
#[test]
fn odd_sized_motion_jpeg_keeps_its_size_on_vaapi() {
    let Some(c) = case() else { return };
    let src = c.path("film.avi");
    odd_motion_jpeg(&src, "yuvj420p");
    let flags = [
        "-e",
        "hevc_vaapi",
        "--fallback",
        "no",
        "--output-mode",
        "folder",
        "--container",
        "mkv",
    ];
    let log = c.run(&src, &flags);
    if !log.contains("hevc_vaapi (HW) - works") {
        return common::skipped("no working hevc_vaapi");
    }
    assert!(log.contains("Done: 1, Failed: 0"), "{log}");
    // The stream header can say one size while the pictures decode at another.
    #[rustfmt::skip]
    let decoded = run("ffprobe", &[
        "-v", "error", "-select_streams", "v:0", "-read_intervals", "%+#1",
        "-show_entries", "frame=width,height", "-of", "csv=p=0:s=x",
        text(&c.home.path().join("output/film.mkv")),
    ]);
    assert_eq!(decoded.trim().trim_end_matches('x'), "322x242", "{log}");
}

#[test]
fn odd_sized_full_colour_is_not_padded() {
    let Some(c) = case() else { return };
    let src = c.path("film.avi");
    odd_motion_jpeg(&src, "yuvj444p");
    assert_eq!(size(&src), "321x241");
    let (out, log) = c.converts(&src, &["-e", "libx265", "--container", "mkv"], "mkv");
    assert_eq!(size(&out), "321x241", "{log}");
}

/// NTSC SD: interlaced 4:2:0 H.264 cannot be 486 lines high.
#[test]
fn interlaced_486_lines_keep_422_or_the_original() {
    let Some(c) = case() else { return };
    let src = c.path("film.mkv");
    let make = |pix_fmt: &str, src: &Path| {
        let filter = format!(
            "format={pix_fmt},geq=lum='random(1)*255':cb='if(mod(Y,2),240,90)':\
             cr='if(mod(Y,2),110,240)',setfield=tff"
        );
        #[rustfmt::skip]
        ffmpeg(&[
            "-f", "lavfi", "-i", "nullsrc=s=720x486:r=25:d=1", "-vf", &filter,
            "-c:v", "ffv1",
        ], src);
    };
    make("yuv422p", &src);
    let flags = [
        "-e",
        "libx264",
        "-c",
        "h264",
        "--container",
        "mkv",
        "-b",
        "6",
    ];
    let had = field_colour(&src);
    let (out, log) = c.converts(&src, &flags, "mkv");
    assert_eq!(probed(&out, "pix_fmt"), "yuv422p", "{log}");
    assert_eq!(size(&out), "720x486", "{log}");
    for (had, has) in had.iter().zip(&field_colour(&out)) {
        assert!((had - has).abs() < 8.0, "{had} became {has}: {log}");
    }

    let Some(c) = case() else { return };
    let src = c.path("film.mkv");
    make("yuv420p", &src);
    c.keeps(&src, &flags, "divisible by 4");
}
