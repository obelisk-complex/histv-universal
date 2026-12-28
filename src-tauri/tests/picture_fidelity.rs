//! The output of a real encode shows the picture its source shows, or the
//! source is kept. Sources carry a display matrix (rotation or mirroring) over
//! four flat grey quadrants, so a turned, padded or garbled output is visible
//! in one decoded frame.
//!
//! The software tests need only ffmpeg with libx265. The VAAPI tests skip when
//! no `hevc_vaapi` device answers.

#![cfg(unix)]

mod common;

use histv_lib::encoder::{detect_encoders, run_encode_loop, BatchSettings, EncoderInfo};
use histv_lib::events::{BatchControl, EventSink};
use histv_lib::probe::probe_file;
use histv_lib::queue::{QueueItem, QueueItemStatus};
use std::path::Path;
use std::process::Command;
use std::sync::Mutex;

/// Grey levels of the stored quadrants: top left, top right, bottom left,
/// bottom right.
const QUADRANTS: [u8; 4] = [40, 100, 160, 220];

const UPRIGHT: [i32; 4] = [1, 0, 0, 1];
/// `[a, b, c, d]` of the display matrix: x' = ax + cy, y' = bx + dy.
const TURNED: [(&str, [i32; 4]); 4] = [
    ("ccw90", [0, -1, 1, 0]),
    ("cw90", [0, 1, -1, 0]),
    ("half", [-1, 0, 0, -1]),
    ("mirrored", [-1, 0, 0, 1]),
];

#[derive(Default)]
struct Sink {
    logs: Mutex<Vec<String>>,
}

impl EventSink for Sink {
    fn log(&self, m: &str) {
        self.logs.lock().unwrap().push(m.to_string());
    }
    fn file_progress(&self, _: f64, _: f64, _: f64, _: Option<(u8, u8)>) {}
    fn batch_progress(&self, _: u32, _: usize) {}
    fn batch_status(&self, _: &str) {}
    fn queue_item_updated(&self, _: usize, _: &str) {}
    fn queue_item_probed(&self, _: usize, _: &QueueItem) {}
    fn batch_started(&self) {}
    fn batch_finished(&self, _: u32, _: u32, _: u32, _: &str) {}
    fn ffmpeg_stderr(&self, _: &str) {}
    fn batch_command(&self, _: &str) {}
    fn ffmpeg_download_progress(&self, _: &str) {}
    fn toast(&self, _: &str) {}
    fn post_batch(&self, _: &str, _: u32) {}
}

struct Control;

impl BatchControl for Control {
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
        "yes".to_string()
    }
    fn hw_fallback_offered(&self) -> bool {
        false
    }
    fn set_hw_fallback_offered(&self) {}
    fn fallback_prompt(&self, _: &str) -> String {
        "yes".to_string()
    }
}

fn settings(encoder: &str, case: &Case) -> BatchSettings {
    BatchSettings {
        output_folder: String::new(),
        output_mode: "replace".into(),
        threshold: match case.route {
            Route::Encode => 0.000_001,
            Route::Copy => 100_000.0,
        },
        qp_i: 20,
        qp_p: 22,
        crf_val: 20,
        rate_control_mode: "QP".into(),
        // "p010le" is the Preserve HDR setting.
        pix_fmt: if case.ten_bit { "p010le" } else { "yuv420p" }.into(),
        delete_source: false,
        save_log: false,
        post_command: None,
        peak_multiplier: 1.5,
        threads: 0,
        low_priority: false,
        precision_mode: false,
        compatibility_mode: false,
        preserve_av1: false,
        force_local: false,
        full_colour: String::new(),
        interlaced: String::new(),
        data_loss: "ask".into(),
        listed_losses: None,
        local_tmp: None,
        video_encoder: encoder.into(),
        codec_family: "hevc".into(),
        audio_encoder: "auto".into(),
        audio_cap: 640,
        output_container: case.container.into(),
    }
}

fn ffmpeg(args: &[&str]) -> Vec<u8> {
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error"])
        .args(args)
        .output()
        .expect("ffmpeg");
    assert!(
        out.status.success(),
        "ffmpeg {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    out.stdout
}

/// Write `matrix` into the video track header of an MP4. ffmpeg 4.4 and 6+
/// share no option for this, and neither can write a mirrored matrix on 4.4.
fn set_display_matrix(path: &Path, [a, b, c, d]: [i32; 4]) {
    let mut bytes = std::fs::read(path).unwrap();
    let at = bytes
        .windows(4)
        .position(|w| w == b"tkhd")
        .expect("track header");
    assert_eq!(bytes[at + 4], 0, "version 0 track header");
    let matrix = [
        a * 65536,
        b * 65536,
        0,
        c * 65536,
        d * 65536,
        0,
        0,
        0,
        1 << 30,
    ];
    for (i, value) in matrix.iter().enumerate() {
        let from = at + 44 + i * 4;
        bytes[from..from + 4].copy_from_slice(&value.to_be_bytes());
    }
    std::fs::write(path, bytes).unwrap();
}

/// A lossless (so a re-encode is smaller) HEVC source of `w`x`h`.
fn make_source(path: &Path, (w, h): (u32, u32), ten_bit: bool, matrix: [i32; 4]) {
    let (hw, hh) = (w / 2, h / 2);
    let [tl, tr, bl, br] = QUADRANTS.map(|v| format!("0x{v:02x}{v:02x}{v:02x}"));
    // ffmpeg 8 takes colour tags from the frames, 4.4 from the output options.
    let tags = if ten_bit {
        ",setparams=color_trc=smpte2084:color_primaries=bt2020:colorspace=bt2020nc"
    } else {
        ""
    };
    let graph = format!(
        "color=c={tl}:s={w}x{h}:d=1:r=10,\
         drawbox=x={hw}:y=0:w={hw}:h={hh}:color={tr}:t=fill,\
         drawbox=x=0:y={hh}:w={hw}:h={hh}:color={bl}:t=fill,\
         drawbox=x={hw}:y={hh}:w={hw}:h={hh}:color={br}:t=fill,\
         noise=alls=8:allf=t{tags}"
    );
    let pix_fmt = if ten_bit { "yuv420p10le" } else { "yuv420p" };
    let mut args = vec![
        "-f",
        "lavfi",
        "-i",
        &graph,
        "-c:v",
        "libx265",
        "-x265-params",
        "lossless=1:log-level=error",
        "-pix_fmt",
        pix_fmt,
    ];
    if ten_bit {
        args.extend(["-color_trc", "smpte2084", "-color_primaries", "bt2020"]);
        args.extend(["-colorspace", "bt2020nc"]);
    }
    args.push(path.to_str().unwrap());
    ffmpeg(&args);
    if matrix != UPRIGHT {
        set_display_matrix(path, matrix);
    }
}

/// What a player shows: the frame size and each quadrant's grey level.
#[derive(Debug)]
struct Shown {
    size: (u32, u32),
    quadrants: [u8; 4],
}

/// Turn the stored picture by `matrix`.
fn turned(stored: Shown, [a, b, c, d]: [i32; 4]) -> Shown {
    let mut quadrants = [0; 4];
    for (i, value) in stored.quadrants.iter().enumerate() {
        let x = if i % 2 == 0 { -1 } else { 1 };
        let y = if i < 2 { -1 } else { 1 };
        let (tx, ty) = (a * x + c * y, b * x + d * y);
        quadrants[usize::from(tx > 0) + 2 * usize::from(ty > 0)] = *value;
    }
    let (w, h) = stored.size;
    let size = if a == 0 { (h, w) } else { (w, h) };
    Shown { size, quadrants }
}

/// Decode the first frame without ffmpeg's own rotation, which 4.4 gets wrong
/// for mirrored pictures, then apply the file's matrix here.
async fn shown(path: &Path) -> Shown {
    let p = path.to_str().unwrap();
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-noautorotate", "-i", p, "-frames:v", "1"])
        .args([
            "-vf",
            "showinfo,setrange=full,extractplanes=y,scale=2:2:flags=area,format=gray",
        ])
        .args(["-f", "rawvideo", "-"])
        .output()
        .expect("ffmpeg");
    let log = String::from_utf8_lossy(&out.stderr);
    let size = log
        .split(" s:")
        .nth(1)
        .and_then(|s| s.split_whitespace().next())
        .and_then(|s| s.split_once('x'))
        .unwrap_or_else(|| panic!("no frame from {p}: {log}"));
    let stored = Shown {
        size: (size.0.parse().unwrap(), size.1.parse().unwrap()),
        quadrants: out.stdout[..4].try_into().unwrap(),
    };
    let item = probe_file(p, &Sink::default()).await.expect("probe");
    turned(stored, item.orientation.0.map(i32::from))
}

fn same_picture(a: &Shown, b: &Shown) -> bool {
    a.size == b.size
        && a.quadrants
            .iter()
            .zip(b.quadrants)
            .all(|(x, y)| x.abs_diff(y) < 25)
}

#[derive(Clone, Copy, PartialEq)]
enum Route {
    Encode,
    Copy,
}

struct Case {
    name: String,
    matrix: [i32; 4],
    size: (u32, u32),
    ten_bit: bool,
    container: &'static str,
    route: Route,
    /// A refusal that keeps the source is not enough: it must convert.
    must_convert: bool,
}

/// Replace a source through the real encode loop, then require that the output
/// shows the source's picture, or that the source is untouched.
async fn check(case: &Case, encoder: &str, encoders: &[EncoderInfo]) -> Result<(), String> {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("clip.mp4");
    make_source(&src, case.size, case.ten_bit, case.matrix);
    let original = std::fs::read(&src).unwrap();
    let expected = shown(&src).await;

    let sink = Sink::default();
    let probe = probe_file(src.to_str().unwrap(), &sink)
        .await
        .expect("probe");
    assert_eq!(probe.is_hdr, case.ten_bit, "{}: source tags", case.name);
    let mut queue = vec![QueueItem {
        full_path: src.to_string_lossy().into_owned(),
        file_name: "clip.mp4".into(),
        base_name: "clip".into(),
        status: QueueItemStatus::Pending,
        source_bytes: original.len() as u64,
        probe,
    }];
    let settings = settings(encoder, case);
    run_encode_loop(&sink, &Control, &mut queue, &settings, encoders, None, None).await;

    let output = dir.path().join(format!("clip.{}", case.container));
    let log = || sink.logs.lock().unwrap().join("\n");
    if queue[0].status != QueueItemStatus::Done {
        if std::fs::read(&src).ok().as_deref() != Some(&original[..]) {
            return Err(format!("{}: failed and lost the source", case.name));
        }
        return if case.must_convert {
            Err(format!("{}: not converted\n{}", case.name, log()))
        } else {
            Ok(())
        };
    }
    let tags = probe_file(output.to_str().unwrap(), &sink)
        .await
        .expect("probe of the output");
    if case.ten_bit && tags.color_transfer != "smpte2084" {
        return Err(format!("{}: the output is not tagged PQ", case.name));
    }
    let got = shown(&output).await;
    if same_picture(&expected, &got) {
        Ok(())
    } else {
        Err(format!(
            "{}: source shows {expected:?}, output shows {got:?}",
            case.name
        ))
    }
}

async fn check_all(cases: Vec<Case>, encoder: &str, encoders: &[EncoderInfo]) {
    let mut failures = Vec::new();
    for case in &cases {
        if let Err(e) = check(case, encoder, encoders).await {
            failures.push(e);
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn turned_cases(route: Route, ten_bit: bool) -> Vec<Case> {
    let mut cases = Vec::new();
    for (turn, matrix) in TURNED {
        for container in ["mp4", "mkv"] {
            cases.push(Case {
                name: format!(
                    "{turn} {} to {container}",
                    if ten_bit { "10-bit" } else { "8-bit" }
                ),
                matrix,
                size: (640, 360),
                ten_bit,
                container,
                route,
                // Every supported ffmpeg can turn these into pixels, or
                // copy them into MP4.
                must_convert: turn != "mirrored" && (route == Route::Encode || container == "mp4"),
            });
        }
    }
    cases
}

fn software() -> Vec<EncoderInfo> {
    vec![EncoderInfo {
        name: "libx265".into(),
        codec_family: "hevc".into(),
        is_hardware: false,
    }]
}

#[tokio::test]
async fn software_encode_of_a_turned_source_shows_the_same_picture() {
    if !common::require_ffmpeg() {
        return;
    }
    check_all(turned_cases(Route::Encode, true), "libx265", &software()).await;
}

#[tokio::test]
async fn copy_of_a_turned_source_shows_the_same_picture_or_keeps_it() {
    if !common::require_ffmpeg() {
        return;
    }
    check_all(turned_cases(Route::Copy, true), "libx265", &software()).await;
}

async fn hardware(name: &str) -> Option<Vec<EncoderInfo>> {
    if !common::require_ffmpeg() {
        return None;
    }
    let (encoders, _) = detect_encoders(&Sink::default()).await;
    if encoders.iter().any(|e| e.name == name) {
        Some(encoders)
    } else {
        eprintln!("skipped: no {name} device");
        None
    }
}

#[tokio::test]
async fn vulkan_hevc_output_shows_the_same_picture() {
    let Some(encoders) = hardware("hevc_vulkan").await else {
        return;
    };
    let mut cases = turned_cases(Route::Encode, true);
    for size in [(1440, 1080), (1920, 1080)] {
        for container in ["mp4", "mkv"] {
            for ten_bit in [true, false] {
                cases.push(Case {
                    name: format!("{size:?} ten_bit={ten_bit} to {container}"),
                    matrix: UPRIGHT,
                    size,
                    ten_bit,
                    container,
                    route: Route::Encode,
                    must_convert: true,
                });
            }
        }
    }
    check_all(cases, "hevc_vulkan", &encoders).await;
}

#[tokio::test]
async fn vaapi_encode_of_a_turned_source_shows_the_same_picture() {
    let Some(encoders) = hardware("hevc_vaapi").await else {
        return;
    };
    let mut cases = turned_cases(Route::Encode, true);
    cases.extend(turned_cases(Route::Encode, false));
    check_all(cases, "hevc_vaapi", &encoders).await;
}

/// Sizes the driver pads (1440x1080, 640x360, 1920x1080) and one it does not.
#[tokio::test]
async fn vaapi_hevc_output_is_the_whole_picture_and_nothing_more() {
    let Some(encoders) = hardware("hevc_vaapi").await else {
        return;
    };
    let mut cases = Vec::new();
    for size in [(640, 360), (1280, 720), (1440, 1080), (1920, 1080)] {
        for container in ["mp4", "mkv"] {
            for ten_bit in [true, false] {
                cases.push(Case {
                    name: format!("{size:?} ten_bit={ten_bit} to {container}"),
                    matrix: UPRIGHT,
                    size,
                    ten_bit,
                    container,
                    route: Route::Encode,
                    must_convert: true,
                });
            }
        }
    }
    check_all(cases, "hevc_vaapi", &encoders).await;
}
