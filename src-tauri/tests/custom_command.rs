//! The post-batch Custom Command runs as typed, and reports how it ended.

#![cfg(unix)]

use histv_lib::encoder::{post_batch_wanted, run_custom_command, PostCommand};
use histv_lib::events::EventSink;
use histv_lib::queue::QueueItem;
use std::sync::Mutex;
use tokio::sync::Notify;

#[derive(Default)]
struct Sink(Mutex<Vec<String>>);

impl EventSink for Sink {
    fn log(&self, m: &str) {
        self.0.lock().unwrap().push(m.to_string());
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

async fn log_of(command: &str) -> String {
    let sink = Sink::default();
    run_custom_command(command, &sink, &Notify::new()).await;
    let log = sink.0.lock().unwrap().join("\n");
    log
}

#[tokio::test]
async fn the_command_runs_in_a_shell_and_its_end_is_logged() {
    let dir = tempfile::tempdir().unwrap();
    let made = dir.path().join("made");
    let command = format!("touch '{}' && echo oh no >&2; exit 3", made.display());
    let log = log_of(&command).await;
    assert!(made.exists(), "{log}");
    assert!(log.contains(&command), "{log}");
    assert!(log.contains("exit code 3"), "{log}");
    assert!(log.contains("oh no"), "{log}");
}

#[tokio::test]
async fn only_the_end_of_a_long_stderr_is_logged() {
    let log = log_of("i=0; while [ $i -lt 2000 ]; do echo line$i >&2; i=$((i+1)); done").await;
    assert!(log.contains("line1999"), "{log}");
    assert!(!log.contains("line0\n"), "{log}");
    assert!(log.len() < 6000, "{}", log.len());
}

#[tokio::test]
async fn a_program_left_running_does_not_hold_up_the_report() {
    let start = std::time::Instant::now();
    let log = log_of("sleep 5 &").await;
    assert!(start.elapsed().as_secs() < 4, "{log}");
    assert!(log.contains("exit code 0"), "{log}");
}

#[test]
fn nothing_runs_after_a_cancelled_batch() {
    assert!(post_batch_wanted("Custom Command", false));
    for action in ["Shutdown", "Sleep", "Log Out", "Custom Command"] {
        assert!(post_batch_wanted(action, false), "{action}");
        assert!(!post_batch_wanted(action, true), "{action}");
    }
    assert!(!post_batch_wanted("None", false));
}

#[tokio::test]
async fn a_cancel_stops_the_command_and_what_it_started() {
    let dir = tempfile::tempdir().unwrap();
    let command = format!(
        "cd '{}' && (sleep 2; touch child) & sleep 2; touch '{}/shell'",
        dir.path().display(),
        dir.path().display()
    );
    let (sink, cancel) = (Sink::default(), Notify::new());
    let start = std::time::Instant::now();
    tokio::join!(run_custom_command(&command, &sink, &cancel), async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        cancel.notify_waiters();
    });
    assert!(start.elapsed().as_millis() < 1500);
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    let log = sink.0.lock().unwrap().join("\n");
    assert!(log.contains("Command cancelled"), "{log}");
}

#[tokio::test]
async fn closing_the_app_leaves_no_command_running() {
    let dir = tempfile::tempdir().unwrap();
    let command = format!("sleep 2; touch '{}/shell'", dir.path().display());
    let (sink, post) = (Sink::default(), PostCommand::default());
    let start = std::time::Instant::now();
    tokio::join!(post.run(&command, &sink), async {
        tokio::time::sleep(std::time::Duration::from_millis(300)).await;
        post.stop().await;
        // Back only once the command is dead.
        assert!(sink
            .0
            .lock()
            .unwrap()
            .join("\n")
            .contains("Command cancelled"));
    });
    assert!(start.elapsed().as_millis() < 1500);
    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
}
