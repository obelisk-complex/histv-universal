//! Shared helpers for integration tests.

use std::path::PathBuf;
use std::process::Stdio;

/// Check whether ffmpeg is available on the system PATH.
/// Integration tests that require ffmpeg should call this at the top
/// and return early if it returns false.
#[allow(dead_code)]
pub fn require_ffmpeg() -> bool {
    std::process::Command::new("ffmpeg")
        .arg("-version")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Say that a test did not run. Written to stderr directly: libtest shows
/// what `eprintln!` writes only for a failed test.
#[allow(dead_code)]
pub fn skipped(why: &str) {
    use std::io::Write;
    let thread = std::thread::current();
    let test = thread.name().unwrap_or("?");
    let _ = writeln!(std::io::stderr(), "skipped {test}: {why}");
}

/// Whether ffmpeg was built with `encoder`: 4.4 has no libsvtav1.
#[allow(dead_code)]
pub fn has_encoder(encoder: &str) -> bool {
    std::process::Command::new("ffmpeg")
        .args(["-hide_banner", "-encoders"])
        .output()
        .is_ok_and(|out| {
            String::from_utf8_lossy(&out.stdout)
                .lines()
                .any(|l| l.split_whitespace().nth(1) == Some(encoder))
        })
}

/// Copy the MP4 `stored` to `turned`, to be shown a quarter turn round.
#[allow(dead_code)]
pub fn quarter_turn(stored: &std::path::Path, turned: &std::path::Path) {
    let copy = |input: &[&str], output: &[&str]| {
        std::process::Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-y"])
            .args(input)
            .arg("-i")
            .arg(stored)
            .args(["-c", "copy"])
            .args(output)
            .arg(turned)
            .status()
            .is_ok_and(|s| s.success())
    };
    // `-display_rotation` is new in ffmpeg 6.0; before it the MP4 muxer
    // reads the `rotate` tag.
    assert!(
        copy(&["-display_rotation", "90"], &[]) || copy(&[], &["-metadata:s:v:0", "rotate=90"]),
        "could not turn {}",
        stored.display()
    );
}

/// Generate a synthetic test video using ffmpeg's built-in test source.
/// Returns the path to the generated file. The caller is responsible for
/// cleanup (use a tempdir).
///
/// Returns `None` if ffmpeg is unavailable or the generation fails.
#[allow(dead_code)]
pub fn create_test_source(dir: &std::path::Path, duration_secs: u32) -> Option<PathBuf> {
    let output = dir.join("test_source.mkv");
    let status = std::process::Command::new("ffmpeg")
        .args([
            "-y",
            "-f",
            "lavfi",
            "-i",
            &format!("testsrc2=d={duration_secs}:r=25:s=320x240"),
            "-f",
            "lavfi",
            "-i",
            &format!("sine=f=440:d={duration_secs}:r=44100"),
            "-c:v",
            "libx264",
            "-preset",
            "ultrafast",
            "-crf",
            "28",
            "-c:a",
            "aac",
            "-b:a",
            "64k",
        ])
        .arg(&output)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .ok()?;

    if status.success() && output.exists() {
        Some(output)
    } else {
        None
    }
}

/// The stub's sources are filler bytes: answer the completeness check for
/// them as for a whole one-second file, and pass the rest to the real ffprobe.
#[allow(dead_code)]
pub fn write_stub_ffprobe(bin: &std::path::Path) {
    let real = std::env::var_os("PATH")
        .and_then(|p| {
            std::env::split_paths(&p)
                .map(|d| d.join("ffprobe"))
                .find(|p| p.is_file())
        })
        .unwrap_or_else(|| PathBuf::from("/bin/false"));
    let script = format!(
        r#"#!/bin/sh
case "$*" in *frame=width,height*STUBSRC*) echo 320,240; exit 0 ;; esac
case "$*" in *-show_streams*STUBSRC-dvcopy*)
  echo '{{"streams":[{{"side_data_list":[{{"side_data_type":"DOVI configuration record","dv_profile":8,"dv_bl_signal_compatibility_id":1}}]}}]}}'; exit 0 ;; esac
case "$*" in *-show_frames*STUBSRC*) echo '{{"frames":[{{}}]}}'; exit 0 ;; esac
case "$*" in *"-of json"*STUBSRC*) echo '{{}}'; exit 0 ;; esac
case "$*" in *frame=stream_index,channels*STUBSRC*) exit 0 ;; esac
case "$*" in *compact*STUBSRC*) ;; *) exec "{}" "$@" ;; esac
echo 'stream|index=0|codec_type=video'
echo 'packet|stream_index=0|pts_time=0|duration_time=1'
echo 'stream|index=1|codec_type=audio'
echo 'packet|stream_index=1|pts_time=0|duration_time=1'
echo 'format|format_name=mp4|duration=1'
"#,
        real.display()
    );
    let path = bin.join("ffprobe");
    std::fs::write(&path, script).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}
