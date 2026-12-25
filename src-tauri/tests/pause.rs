//! Pause suspends the encode, resume continues it, and cancel still works while
//! it is suspended. Real encode loop, stub ffmpeg that never finishes.

#![cfg(target_os = "linux")]

use histv_lib::encoder::{run_encode_loop, BatchSettings, EncoderInfo};
use histv_lib::events::{BatchControl, EventSink};
use histv_lib::queue::{add_paths_to_queue, QueueItem};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering::SeqCst};
use std::time::Duration;

struct Sink;

impl EventSink for Sink {
    fn log(&self, _: &str) {}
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

static PAUSED: AtomicBool = AtomicBool::new(false);
static CANCELLED: AtomicBool = AtomicBool::new(false);

struct Control;

impl BatchControl for Control {
    fn should_cancel_current(&self) -> bool {
        false
    }
    fn should_cancel_all(&self) -> bool {
        CANCELLED.load(SeqCst)
    }
    fn is_paused(&self) -> bool {
        PAUSED.load(SeqCst)
    }
    fn clear_cancel_current(&self) {}
    fn overwrite_always(&self) -> bool {
        true
    }
    fn set_overwrite_always(&self) {}
    fn overwrite_prompt(&self, _: &str) -> String {
        "yes".into()
    }
    fn hw_fallback_offered(&self) -> bool {
        true
    }
    fn set_hw_fallback_offered(&self) {}
    fn fallback_prompt(&self, _: &str) -> String {
        "no".into()
    }
}

/// The letter the kernel gives the process's state: `T` is suspended.
fn state(pid: u32) -> Option<char> {
    let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
    stat.rsplit(") ").next()?.chars().next()
}

async fn wait_for(pid: u32, what: &str, is: impl Fn(Option<char>) -> bool) {
    for _ in 0..500 {
        if is(state(pid)) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let found = state(pid);
    let _ = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status();
    panic!("{what}: state {found:?}");
}

fn names(dir: &Path) -> Vec<String> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .filter(|n| n != "ffmpeg_logs")
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_suspends_ffmpeg_and_cancel_works_while_it_is_suspended() {
    let root = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("pause");
    let _ = std::fs::remove_dir_all(&root);
    let (bin, media) = (root.join("bin"), root.join("media"));
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&media).unwrap();
    let pid_file = root.join("pid");
    let stub = bin.join("ffmpeg");
    let script = format!(
        r#"#!/bin/sh
case "$*" in *STUBSRC*) ;; *) exit 0 ;; esac
for last in "$@"; do :; done
case "$*" in *REMUX*libx264*) exec head -c 200000 /dev/zero > "$last" ;; esac
printf partial > "$last"
echo $$ > "{pid}"
exec sleep 60
"#,
        pid = pid_file.display()
    );
    std::fs::write(&stub, script).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();
    histv_lib::ffmpeg::init(Some(&bin), None, &Sink);

    // The second source encodes larger than it is, so the next ffmpeg is the
    // remux of the source. A cancel does not reach that one.
    for (name, remux) in [("STUBSRC.mkv", false), ("STUBSRC-REMUX.mkv", true)] {
        pause_and_resume(&media.join(name), &pid_file, remux).await;
    }
}

async fn pause_and_resume(source: &Path, pid_file: &Path, remux: bool) {
    let media = source.parent().unwrap();
    let _ = std::fs::remove_file(pid_file);
    PAUSED.store(false, SeqCst);
    CANCELLED.store(false, SeqCst);
    std::fs::write(source, b"source").unwrap();
    let mut queue = Vec::new();
    add_paths_to_queue(&mut queue, &[source.to_string_lossy().into_owned()]);
    queue[0].probe.video_codec = "h264".into();
    queue[0].probe.video_bitrate_mbps = 40.0;
    queue[0].probe.duration_secs = 10.0;
    let settings = BatchSettings {
        compatibility_mode: false,
        preserve_av1: false,
        precision_mode: false,
        output_folder: media.to_string_lossy().into_owned(),
        output_mode: "replace".into(),
        threshold: 4.0,
        qp_i: 20,
        qp_p: 22,
        crf_val: 20,
        rate_control_mode: "QP".into(),
        pix_fmt: "yuv420p".into(),
        delete_source: false,
        save_log: false,
        post_command: None,
        peak_multiplier: 1.5,
        threads: 0,
        low_priority: false,
        force_local: false,
        video_encoder: "libx264".into(),
        codec_family: "h264".into(),
        audio_encoder: "auto".into(),
        audio_cap: 640,
        output_container: "auto".into(),
    };
    let task = tokio::spawn(async move {
        let encoders = [EncoderInfo {
            name: "libx264".into(),
            codec_family: "h264".into(),
            is_hardware: false,
            pads_sizes: false,
        }];
        run_encode_loop(
            &Sink, &Control, &mut queue, &settings, &encoders, None, None,
        )
        .await;
    });

    let pid: u32 = 'started: {
        for _ in 0..500 {
            if let Ok(text) = std::fs::read_to_string(pid_file) {
                if let Ok(pid) = text.trim().parse() {
                    break 'started pid;
                }
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the stub never started");
    };

    PAUSED.store(true, SeqCst);
    wait_for(pid, "pause did not suspend ffmpeg", |s| s == Some('T')).await;
    PAUSED.store(false, SeqCst);
    wait_for(pid, "resume did not continue ffmpeg", |s| s == Some('S')).await;

    if remux {
        let _ = std::process::Command::new("kill")
            .args(["-9", &pid.to_string()])
            .status();
        tokio::time::timeout(Duration::from_secs(20), task)
            .await
            .expect("the batch did not end")
            .unwrap();
        return;
    }
    PAUSED.store(true, SeqCst);
    wait_for(pid, "second pause", |s| s == Some('T')).await;
    CANCELLED.store(true, SeqCst);
    tokio::time::timeout(Duration::from_secs(20), task)
        .await
        .expect("cancel did not end a paused batch")
        .unwrap();
    wait_for(pid, "ffmpeg outlived the cancel", |s| {
        matches!(s, None | Some('Z'))
    })
    .await;
    assert_eq!(names(media), vec!["STUBSRC.mkv"]);
}
