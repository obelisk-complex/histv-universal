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

    /// Delete `src` after converting into a folder, then put it back.
    fn deletes(&self, src: &Path, flags: &[&str]) -> String {
        let original = std::fs::read(src).unwrap();
        let folder = tempfile::tempdir().unwrap();
        let into = ["--output-mode", "folder", "-o", text(folder.path())];
        let log = self.run(src, &[&into[..], &["--delete-source"], flags].concat());
        assert!(!src.exists(), "{log}");
        std::fs::write(src, original).unwrap();
        log
    }

    /// An ordinary loss keeps `src` in neither mode that would remove it.
    fn drops(&self, src: &Path, flags: &[&str], container: &str) -> (PathBuf, String) {
        self.deletes(src, flags);
        self.converts(src, flags, container)
    }

    /// Replace `src`, or delete it after converting: it must be left as it was,
    /// for the reason `why`.
    fn keeps(&self, src: &Path, flags: &[&str], why: &str) {
        let original = std::fs::read(src).unwrap();
        let folder = tempfile::tempdir().unwrap();
        let into = ["--output-mode", "folder", "-o", text(folder.path())];
        for log in [
            self.run(src, &[&into[..], &["--delete-source"], flags].concat()),
            self.replace(src, flags),
        ] {
            assert!(std::fs::read(src).unwrap() == original, "{log}");
            assert!(log.contains(why), "{why}: {log}");
        }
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
            c.drops(&src, &["-e", encoder], "mkv");
            continue;
        }
        let (out, log) = c.converts(&src, &["-e", encoder], "mkv");
        assert_eq!(frames_with(&out, "Closed Captions"), 50, "{log}");
    }
}

#[test]
fn captions_an_encoder_cannot_carry_do_not_keep_the_original() {
    if !common::has_encoder("libsvtav1") {
        return common::skipped("no libsvtav1");
    }
    let Some(c) = case() else { return };
    let src = captioned(&c);
    c.drops(&src, &["-e", "libsvtav1"], "mkv");
}

#[test]
fn transparency_does_not_keep_the_original() {
    let shapes = "color=red:s=64x64:d=1:r=10,format=rgba,colorchannelmixer=aa=0.5";
    for (name, codec) in [("film.mov", "png"), ("film.mov", "qtrle")] {
        let Some(c) = case() else { return };
        let src = c.path(name);
        ffmpeg(&["-f", "lavfi", "-i", shapes, "-c:v", codec], &src);
        c.drops(&src, &["-e", "libx265", "--container", "mkv"], "mkv");
    }
    let Some(c) = case() else { return };
    let src = c.path("film.gif");
    #[rustfmt::skip]
    ffmpeg(&[
        "-f", "lavfi", "-i",
        "color=red:s=64x64:d=1:r=10,format=rgba,geq=r=255:g=0:b=0:a='if(lt(X,32),0,255)',\
         split[a][b];[a]palettegen=reserve_transparent=1[p];[b][p]paletteuse",
    ], &src);
    c.drops(&src, &["-e", "libx265", "--container", "mkv"], "mkv");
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
fn a_transparent_animated_webp_is_not_kept() {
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
    c.drops(&src, &["-e", "libx265", "--container", "mkv"], "mkv");
}

/// The width and height of each frame stored in an animated WebP.
fn webp_frames(file: &[u8]) -> Vec<(u32, u32)> {
    let side = |at: usize| u32::from_le_bytes([file[at], file[at + 1], file[at + 2], 0]) + 1;
    (0..file.len() - 4)
        .filter(|&i| &file[i..i + 4] == b"ANMF")
        .map(|i| (side(i + 14), side(i + 17)))
        .collect()
}

/// A square moving over a flat ground, which the encoder stores as frames
/// smaller than the canvas.
fn moving_square(c: &Case) -> (PathBuf, &'static str) {
    let shapes = "color=s=320x240:r=10:d=1,format=rgba,geq=a=255\
        :r='if(between(X,N*24,N*24+79)*between(Y,80,159),230,40)'\
        :g='if(between(X,N*24,N*24+79)*between(Y,80,159),230,40)'\
        :b='if(between(X,N*24,N*24+79)*between(Y,80,159),230,40)'";
    let src = c.path("film.webp");
    #[rustfmt::skip]
    ffmpeg(&["-f", "lavfi", "-i", shapes, "-c:v", "libwebp_anim", "-lossless", "1"], &src);
    let frames = webp_frames(&std::fs::read(&src).unwrap());
    assert!(frames.iter().any(|f| f.0 < 320), "{frames:?}");
    (src, shapes)
}

fn grey_pictures(input: &[&str]) -> Vec<Vec<u8>> {
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error"])
        .args(input)
        .args(["-vf", "fps=10,format=gray", "-f", "rawvideo", "-"])
        .output()
        .unwrap();
    out.stdout.chunks(320 * 240).map(<[u8]>::to_vec).collect()
}

#[test]
fn every_picture_of_an_animated_webp_is_carried() {
    if !common::has_encoder("libwebp_anim") {
        return common::skipped("no libwebp_anim");
    }
    let Some(c) = case() else { return };
    let (src, shapes) = moving_square(&c);
    let had = grey_pictures(&["-f", "lavfi", "-i", shapes]);
    let flags = ["-b", "2", "-e", "libx265", "--container", "mkv"];
    let (new, log) = c.converts(&src, &flags, "mkv");
    let has = grey_pictures(&["-i", text(&new)]);
    assert_eq!((had.len(), has.len()), (10, 10), "{log}");
    for (n, (a, b)) in had.iter().zip(&has).enumerate() {
        let wrong = a
            .iter()
            .zip(b)
            .filter(|(a, b)| a.abs_diff(**b) > 40)
            .count();
        assert!(wrong < a.len() / 100, "picture {n}: {wrong} pixels: {log}");
    }
}

/// A frame stored larger than it is stated to be leaves bytes unread.
#[test]
fn a_webp_that_decodes_to_more_than_it_states_keeps_the_original() {
    if !common::has_encoder("libwebp_anim") {
        return common::skipped("no libwebp_anim");
    }
    let Some(c) = case() else { return };
    let (src, _) = moving_square(&c);
    let mut file = std::fs::read(&src).unwrap();
    let last = file.windows(4).rposition(|w| w == b"ANMF").unwrap();
    // The stated width, less one, is two less.
    file[last + 14] -= 2;
    std::fs::write(&src, file).unwrap();
    c.keeps(
        &src,
        &["-e", "libx265", "--container", "mkv"],
        "read errors in the original: the frames are not the sizes the file states",
    );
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
async fn a_lost_3d_layout_does_not_keep_the_original() {
    let Some(c) = case() else { return };
    let (stereo, flat) = (c.path("stereo.mkv"), c.path("flat.mkv"));
    let picture = ["-f", "lavfi", "-i", "testsrc2=s=64x64:d=1", "-c:v", "mpeg4"];
    ffmpeg(&picture, &flat);
    ffmpeg(
        &[&picture[..], &["-metadata:s:v:0", "stereo_mode=left_right"]].concat(),
        &stereo,
    );
    assert_eq!(verified(&stereo, &flat).await, Ok(()));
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
fn a_flag_or_track_tag_mp4_cannot_hold_does_not_keep_the_original() {
    for metadata in [
        ["-disposition:a:0", "original"],
        ["-metadata:s:a:0", "MYTAG=mine"],
        ["-metadata:s:v:0", "MYVTAG=mine"],
    ] {
        let Some(c) = case() else { return };
        let src = with_track(&c, &metadata);
        c.drops(&src, &["-e", "libx265", "--container", "mp4"], "mp4");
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
fn full_colour_is_kept_on_the_processor_when_asked() {
    for (encoder, codec) in [
        ("libx265", "hevc"),
        ("hevc_nvenc", "hevc"),
        ("h264_nvenc", "h264"),
    ] {
        let Some(c) = case() else { return };
        let src = full_colour_source(&c);
        let flags = ["-e", encoder, "-c", codec, "--full-colour", "preserve"];
        let (out, log) = c.converts(&src, &flags, "mkv");
        assert_eq!(probed(&out, "pix_fmt"), "yuv444p", "{log}");
        assert_eq!(probed(&out, "codec_name"), codec, "{log}");
        assert_eq!(log.contains("on the CPU"), encoder != "libx265", "{log}");
    }
}

#[test]
fn full_colour_av1_cannot_keep_does_not_keep_the_original() {
    if !common::has_encoder("libsvtav1") {
        return common::skipped("no libsvtav1");
    }
    let Some(c) = case() else { return };
    let src = full_colour_source(&c);
    c.drops(&src, &["-e", "libsvtav1"], "mkv");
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
    // Compatibility mode writes 4:2:0; otherwise 4:2:2 stays 4:2:2.
    for (flags, ext, kept) in [
        (&["--compat"][..], "mp4", "yuv420p"),
        (
            &["-e", "libx264", "--container", "mkv"][..],
            "mkv",
            "yuv422p",
        ),
    ] {
        let pix_fmt = "yuv422p";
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
        let flags = [flags, &["-b", "4"]].concat();
        let (out, log) = c.converts(&src, &flags, ext);
        assert_eq!(probed(&out, "pix_fmt"), kept, "{log}");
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

/// Camera and editing footage has a colour sample for every second pixel, or in
/// a layout 4:2:0 cannot hold either.
#[test]
fn colour_beyond_420_is_kept() {
    for (name, codec, pix_fmt, encoder, kept) in [
        (
            "film.mkv",
            "libx264",
            "yuv422p10le",
            "libx264",
            "yuv422p10le",
        ),
        ("film.mkv", "libx264", "yuv422p", "libx265", "yuv422p"),
        (
            "film.mov",
            "prores_ks",
            "yuv422p10le",
            "libx265",
            "yuv422p10le",
        ),
        ("film.mov", "mjpeg", "yuvj422p", "libx265", "yuv422p"),
        ("film.mkv", "ffv1", "yuv440p", "libx265", "yuv444p"),
        ("film.mkv", "ffv1", "yuv411p", "libx265", "yuv422p"),
    ] {
        let Some(c) = case() else { return };
        let src = c.path(name);
        #[rustfmt::skip]
        ffmpeg(&[
            "-f", "lavfi", "-i", "testsrc2=s=320x240:d=1", "-pix_fmt", pix_fmt, "-c:v", codec,
        ], &src);
        assert_eq!(probed(&src, "pix_fmt"), pix_fmt);
        let ext = src.extension().unwrap().to_str().unwrap();
        let original = std::fs::read(&src).unwrap();
        let log = c.replace(&src, &["-e", encoder, "--container", "mkv"]);
        let out = src.with_extension("mkv");
        assert!(
            std::fs::read(&out).is_ok_and(|o| o != original),
            "{ext} {pix_fmt}: {log}"
        );
        assert_eq!(probed(&out, "pix_fmt"), kept, "{log}");
    }
}

/// 4:2:2 of `size`, ten bits.
fn rich_source(c: &Case, size: &str) -> PathBuf {
    let src = c.path("film.mkv");
    let input = format!("testsrc2=s={size}:d=1");
    #[rustfmt::skip]
    ffmpeg(&[
        "-f", "lavfi", "-i", &input, "-pix_fmt", "yuv422p10le", "-c:v", "ffv1",
    ], &src);
    src
}

#[test]
fn colour_an_encode_cannot_keep_does_not_keep_a_422_original() {
    let Some(c) = case() else { return };
    let src = rich_source(&c, "320x240");
    c.drops(&src, &["--compat"], "mp4");
    if !common::has_encoder("libsvtav1") {
        return common::skipped("no libsvtav1");
    }
    let Some(c) = case() else { return };
    let src = rich_source(&c, "320x240");
    c.drops(&src, &["-e", "libsvtav1"], "mkv");
}

/// 4:2:2 needs an even width only.
#[test]
fn a_422_picture_of_odd_height_is_not_padded_down() {
    let Some(c) = case() else { return };
    let src = c.path("film.avi");
    odd_motion_jpeg(&src, "yuvj422p");
    let had = size(&src);
    let (out, log) = c.converts(&src, &["-e", "libx265", "--container", "mkv"], "mkv");
    let even_width = had.replace("321x", "322x");
    assert_eq!(size(&out), even_width, "{log}");
}

#[test]
fn tonemapped_422_stays_422() {
    let Some(c) = case() else { return };
    let src = c.path("film.mkv");
    #[rustfmt::skip]
    ffmpeg(&[
        "-f", "lavfi", "-i", "testsrc2=s=320x240:d=1", "-vf",
        "format=yuv422p10le,setparams=color_primaries=bt2020:color_trc=smpte2084:colorspace=bt2020nc",
        "-c:v", "ffv1",
    ], &src);
    let flags = ["-e", "libx265", "--no-hdr", "--container", "mkv"];
    let (out, log) = c.converts(&src, &flags, "mkv");
    assert!(log.contains("tonemap"), "{log}");
    assert_eq!(probed(&out, "pix_fmt"), "yuv422p10le", "{log}");
}

/// MPEG-2 transport streams one after another: each part is 100 frames,
/// progressive ("prog") or with the given field order.
fn joined_source(c: &Case, parts: &[&str]) -> PathBuf {
    let src = c.path("film.ts");
    let mut all = Vec::new();
    for (n, order) in parts.iter().enumerate() {
        let part = c.path(&format!("part{n}.ts"));
        let filter = format!("setfield={order}");
        let offset = (n * 4).to_string();
        let flags = if *order == "prog" {
            "+low_delay"
        } else {
            "+ildct+ilme"
        };
        #[rustfmt::skip]
        ffmpeg(&[
            "-f", "lavfi", "-i", "testsrc2=s=320x240:r=25:d=4", "-vf", &filter,
            "-c:v", "mpeg2video", "-flags", flags, "-b:v", "4M", "-bf", "0",
            "-output_ts_offset", &offset,
        ], &part);
        all.extend(std::fs::read(&part).unwrap());
        std::fs::remove_file(part).unwrap();
    }
    std::fs::write(&src, all).unwrap();
    src
}

fn field_counts(video: &Path) -> (usize, usize) {
    (
        frames_with(video, "interlaced_frame=1|top_field_first=1"),
        frames_with(video, "interlaced_frame=1|top_field_first=0"),
    )
}

#[test]
fn interlacing_that_begins_late_is_kept() {
    for (encoder, order) in [("libx264", "tff"), ("libx265", "tff"), ("libx265", "bff")] {
        let Some(c) = case() else { return };
        let src = joined_source(&c, &["prog", order]);
        let (tff, bff) = field_counts(&src);
        assert_eq!(tff + bff, 100);
        let (out, log) = c.converts(&src, &["-e", encoder, "--container", "mkv"], "mkv");
        assert_eq!(probed(&out, "codec_name"), "h264", "{log}");
        let (has_tff, has_bff) = field_counts(&out);
        let has = if order == "tff" { has_tff } else { has_bff };
        assert!(has >= 100, "{order}: {has_tff} {has_bff}: {log}");
    }
}

/// Lossless FFV1 pictures, 40 frames to a part, each part interlaced "tff" or
/// "bff" or progressive ("prog"). Every field is one flat shade, rising with
/// time, and its colour alternates with it. The HLG one is labelled HDR. They
/// are stored because ffmpeg 4.4's FFV1 records no field order.
fn timed_fields(c: &Case, fixture: &[u8]) -> PathBuf {
    let src = c.path("film.mkv");
    std::fs::write(&src, fixture).unwrap();
    src
}

macro_rules! fields {
    ($name:literal) => {
        &include_bytes!(concat!("fixtures/fields_", $name, ".mkv"))[..]
    };
}

/// The brightness and the two colour means of each field, in the order the
/// frames say they are shown.
fn field_means(video: &Path) -> Vec<[f64; 3]> {
    field_means_after(video, "separatefields")
}

fn field_means_after(video: &Path, filter: &str) -> Vec<[f64; 3]> {
    let filter = format!("{filter},signalstats,metadata=mode=print:file=-");
    #[rustfmt::skip]
    let out = run("ffmpeg", &[
        "-nostdin", "-v", "error", "-i", text(video), "-vf", &filter, "-f", "null", "-",
    ]);
    let of = |key: &str| -> Vec<f64> {
        let key = format!("lavfi.signalstats.{key}=");
        out.lines()
            .filter_map(|l| l.strip_prefix(&key)?.parse().ok())
            .collect()
    };
    let (y, u, v) = (of("YAVG"), of("UAVG"), of("VAVG"));
    y.iter()
        .zip(u)
        .zip(v)
        .map(|((&y, u), v)| [y, u, v])
        .collect()
}

#[test]
fn a_field_order_that_changes_is_written_as_one_order() {
    // HEVC is asked for so that the H.264 source is not copied.
    let flags = [
        "-e",
        "libx264",
        "-c",
        "hevc",
        "--container",
        "mkv",
        // Under every fixture's bitrate, so that none is copied.
        "-b",
        "0.03",
    ];
    for (pix_fmt, parts, fixture) in [
        ("yuv420p", 2, fields!("420_tff_bff")),
        ("yuv420p", 3, fields!("420_bff_prog_tff")),
        ("yuv422p", 3, fields!("422_tff_prog_bff")),
        ("yuv420p10le", 3, fields!("420p10_tff_prog_bff")),
        ("yuv444p", 2, fields!("444_bff_tff")),
    ] {
        let Some(c) = case() else { return };
        let src = timed_fields(&c, fixture);
        let had = field_means(&src);
        assert_eq!(had.len(), 80 * parts, "{pix_fmt}");
        assert_eq!(field_counts(&src).1, 40, "{pix_fmt}");
        let (out, log) = c.converts(&src, &flags, "mkv");
        assert!(log.contains("-c:v libx264"), "{log}");
        assert_eq!(probed(&out, "pix_fmt"), pix_fmt, "{log}");
        assert_eq!(field_counts(&out), (40 * parts, 0), "{log}");
        let has = field_means(&out);
        assert_eq!(has.len(), had.len(), "{log}");
        for (n, (had, has)) in had.iter().zip(&has).enumerate() {
            // The same field at the same moment, colour and all.
            assert!(
                had.iter().zip(has).all(|(a, b)| (a - b).abs() < 8.0),
                "{pix_fmt} {parts} parts, field {n}: {had:?} became {has:?}: {log}"
            );
        }
    }
}

#[test]
fn a_field_order_that_changes_is_tonemapped_in_time_order() {
    let Some(c) = case() else { return };
    let src = timed_fields(&c, fields!("hlg_tff_prog_bff"));
    let flags = [
        "-e",
        "libx264",
        "--no-hdr",
        "--container",
        "mkv",
        // Under every fixture's bitrate, so that none is copied.
        "-b",
        "0.03",
    ];
    // What each source field tonemaps to on its own, in time order.
    let wanted = field_means_after(
        &src,
        // ffmpeg 4.4 gives these frames no colour of their own.
        "setparams=color_primaries=bt2020:color_trc=arib-std-b67:colorspace=bt2020nc,\
         separatefields,zscale=t=linear,tonemap=hable:desat=0,\
         zscale=t=bt709:p=bt709:m=bt709:r=tv,format=yuv420p10le",
    );
    let (out, log) = c.converts(&src, &flags, "mkv");
    assert!(log.contains("tonemap"), "{log}");
    assert_eq!(field_counts(&out), (120, 0), "{log}");
    let has = field_means(&out);
    assert_eq!((wanted.len(), has.len()), (240, 240), "{log}");
    for (n, (a, b)) in wanted.iter().zip(&has).enumerate() {
        assert!(
            a.iter().zip(b).all(|(a, b)| (a - b).abs() < 8.0),
            "field {n}: {a:?} became {b:?}: {log}"
        );
    }
}

#[test]
fn late_interlacing_follows_the_interlaced_choice() {
    let Some(c) = case() else { return };
    let src = joined_source(&c, &["prog", "tff"]);
    c.keeps(
        &src,
        &["-e", "libx265", "--interlaced", "skip"],
        "Skipped (interlaced)",
    );
    let Some(c) = case() else { return };
    let src = joined_source(&c, &["prog", "tff"]);
    let flags = [
        "-e",
        "libx265",
        "--interlaced",
        "keep-codec",
        "--container",
        "mkv",
    ];
    let (out, log) = c.converts(&src, &flags, "mkv");
    assert_eq!(probed(&out, "codec_name"), "hevc", "{log}");
    assert!(log.contains("comb-shaped"), "{log}");
}

/// The check after the encode, on its own.
#[tokio::test]
async fn an_output_without_the_interlacing_is_refused() {
    let Some(c) = case() else { return };
    let src = joined_source(&c, &["prog", "tff"]);
    let out = c.path("out.mkv");
    ffmpeg(
        &["-i", text(&src), "-vf", "setfield=prog", "-c:v", "libx264"],
        &out,
    );
    let why = verified(&src, &out).await;
    assert_eq!(
        why,
        Err("the output loses the interlacing or its field order".to_string())
    );
    let src = joined_source(&c, &["tff", "bff"]);
    ffmpeg(
        &["-i", text(&src), "-vf", "setfield=prog", "-c:v", "libx264"],
        &out,
    );
    assert_eq!(
        verified(&src, &out).await,
        Err("the output loses the interlacing or its field order".to_string())
    );
}

async fn verified(source: &Path, output: &Path) -> Result<(), String> {
    let check = histv_lib::completeness::Check {
        source,
        output,
        threads: 0,
        low_priority: false,
        tonemapped: false,
        may_lose_fields: false,
        shows_hidden: false,
        encoded_video: false,
        keeps_times: false,
        rebuilt: false,
        encoded_audio: &[],
        duration_secs: 0.0,
        webp: None,
    };
    histv_lib::completeness::verify(&check, &Quiet, &Quiet).await
}

/// A batch nothing stops, and whose log nobody reads.
struct Quiet;

impl histv_lib::events::BatchControl for Quiet {
    fn should_cancel_current(&self) -> bool {
        false
    }
    fn should_cancel_all(&self) -> bool {
        false
    }
    fn is_paused(&self) -> bool {
        false
    }
    fn clear_cancel_current(&self) {}
    fn overwrite_always(&self) -> bool {
        false
    }
    fn set_overwrite_always(&self) {}
    fn overwrite_prompt(&self, _: &str) -> String {
        "no".into()
    }
    fn hw_fallback_offered(&self) -> bool {
        false
    }
    fn set_hw_fallback_offered(&self) {}
    fn fallback_prompt(&self, _: &str) -> String {
        "no".into()
    }
}

impl histv_lib::events::EventSink for Quiet {
    fn log(&self, _: &str) {}
    fn file_progress(&self, _: f64, _: f64, _: f64, _: Option<(u8, u8)>) {}
    fn batch_progress(&self, _: u32, _: usize) {}
    fn batch_status(&self, _: &str) {}
    fn queue_item_updated(&self, _: usize, _: &str) {}
    fn queue_item_probed(&self, _: usize, _: &histv_lib::queue::QueueItem) {}
    fn batch_started(&self) {}
    fn batch_finished(&self, _: u32, _: u32, _: u32, _: &str) {}
    fn ffmpeg_stderr(&self, _: &str) {}
    fn batch_command(&self, _: &str) {}
    fn ffmpeg_download_progress(&self, _: &str) {}
    fn toast(&self, _: &str) {}
    fn post_batch(&self, _: &str, _: u32) {}
}

/// An MKV with one SubRip track of `lines`.
fn subtitled(c: &Case, lines: &str) -> PathBuf {
    let srt = c.path("lines.srt");
    std::fs::write(&srt, format!("1\n00:00:00,000 --> 00:00:00,900\n{lines}\n")).unwrap();
    let src = c.path("film.mkv");
    #[rustfmt::skip]
    ffmpeg(&[
        "-f", "lavfi", "-i", "testsrc2=s=320x240:d=1", "-i", text(&srt),
        "-c:v", "libx264", "-c:s", "copy",
    ], &src);
    std::fs::remove_file(srt).unwrap();
    src
}

#[test]
fn positioned_or_coloured_subtitles_do_not_keep_the_original() {
    for lines in [
        "{\\an8}Top",
        "{\\pos(10,20)}Placed",
        "{\\move(1,2,3,4)}Moving",
        "{\\a6}Top",
        "<font color=\"#ff0000\">Red</font>",
    ] {
        let Some(c) = case() else { return };
        let src = subtitled(&c, lines);
        c.drops(&src, &["-e", "libx265", "--container", "mp4"], "mp4");
    }
}

/// ffmpeg 4 crashes writing a named font into MP4: the original stays then,
/// and the log says why.
#[test]
fn a_named_font_is_converted_or_the_failure_is_explained() {
    let Some(c) = case() else { return };
    let src = subtitled(&c, "<font face=\"Courier\">Typed</font>");
    let original = std::fs::read(&src).unwrap();
    let log = c.replace(&src, &["-e", "libx265", "--container", "mp4"]);
    if src.exists() {
        assert!(std::fs::read(&src).unwrap() == original, "{log}");
        assert!(!src.with_extension("mp4").exists(), "{log}");
        assert!(log.contains("The subtitles name a font"), "{log}");
    } else {
        assert!(src.with_extension("mp4").is_file(), "{log}");
    }
}

#[test]
fn plain_and_italic_subtitles_go_into_mp4() {
    for lines in [
        "Plain",
        "<i>it</i> <b>b</b>",
        "{\\an2}Bottom",
        "X {brace} <3",
    ] {
        let Some(c) = case() else { return };
        let src = subtitled(&c, lines);
        c.converts(&src, &["-e", "libx265", "--container", "mp4"], "mp4");
    }
}

/// A WebVTT cue's settings and classes say where and how it shows.
#[test]
fn positioned_or_coloured_webvtt_does_not_keep_the_original() {
    for (cue, settings) in [("Top", " line:0"), ("<c.yellow>Yellow</c>", "")] {
        let Some(c) = case() else { return };
        let vtt = c.path("lines.vtt");
        let text_of = format!("WEBVTT\n\n00:00.000 --> 00:00.900{settings}\n{cue}\n");
        std::fs::write(&vtt, text_of).unwrap();
        let src = c.path("film.mkv");
        #[rustfmt::skip]
        ffmpeg(&[
            "-f", "lavfi", "-i", "testsrc2=s=320x240:d=1", "-i", text(&vtt),
            "-c:v", "libx264", "-c:s", "copy",
        ], &src);
        // ffmpeg 6.1 and older write WebVTT into Matroska without its settings,
        // or cannot write it readably.
        #[rustfmt::skip]
        let had = Command::new("ffprobe")
            .args([
                "-v", "error", "-select_streams", "s:0", "-show_entries",
                "packet_side_data_list:stream=codec_name", "-of", "compact", text(&src),
            ])
            .output()
            .unwrap();
        let had = String::from_utf8_lossy(&had.stdout).into_owned();
        if !had.contains("codec_name=webvtt") || !settings.is_empty() && !had.contains("WebVTT") {
            common::skipped("this ffmpeg does not write WebVTT into Matroska");
            continue;
        }
        c.drops(&src, &["-e", "libx265", "--container", "mp4"], "mp4");
    }
}

/// Many early Blu-rays hold VC-1, which ffprobe cannot open in a transport
/// stream without decoding it.
#[test]
fn a_vc1_transport_stream_is_added_and_converted() {
    let Some(c) = case() else { return };
    let src = c.path("disc.m2ts");
    std::fs::copy(
        concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/vc1.m2ts"),
        &src,
    )
    .unwrap();
    // Kept beside the original: the made-up pictures do not decode cleanly.
    let folder = c.path("out");
    let into = [
        "--output-mode",
        "folder",
        "-o",
        text(&folder),
        "-e",
        "libx265",
    ];
    let log = c.run(&src, &into);
    assert!(folder.join("disc.mkv").is_file(), "{log}");
}
