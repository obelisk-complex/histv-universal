//! Output event abstraction layer.
//!
//! The `EventSink` trait decouples core modules (encoder, probe, ffmpeg) from
//! any specific UI framework. The GUI implements it via `TauriSink` (wrapping
//! `app.emit`); the CLI will implement it as terminal output. All methods are
//! fire-and-forget — they never return data to the caller.

use crate::queue::QueueItem;

/// One-way output channel for logging, progress, and status events.
///
/// Every place the core modules previously called `app.emit(...)` now calls
/// a method on this trait instead. Prompts (overwrite, fallback) are excluded
/// — they are bidirectional and belong on the `BatchControl` trait (Phase 3).
pub trait EventSink: Send + Sync {
    fn log(&self, message: &str);
    fn file_progress(&self, percent: f64, time_secs: f64, total_secs: f64, pass: Option<(u8, u8)>);
    fn batch_progress(&self, current: u32, total: usize);
    fn batch_status(&self, message: &str);
    fn queue_item_updated(&self, index: usize, status: &str);
    /// Emitted after a queue item's probe (or repair) completes. The full
    /// post-probe `QueueItem` snapshot travels with the event so the frontend
    /// can patch a single row without refetching the whole queue (#3c).
    fn queue_item_probed(&self, index: usize, item: &QueueItem);
    fn batch_started(&self);
    fn batch_finished(&self, done: u32, failed: u32, skipped: u32, duration: &str);
    fn ffmpeg_stderr(&self, line: &str);
    fn batch_command(&self, cmd: &str);
    fn ffmpeg_download_progress(&self, message: &str);
    fn toast(&self, message: &str);
    fn post_batch(&self, action: &str, countdown: u32);

    /// How far one step of the check of an output against its source is.
    fn check_progress(&self, _step: &str, _percent: f64) {}

    // ── Wave-based staging events (Phase 3) ───────────────────
    fn wave_progress(&self, _wave: u32, _total_waves: u32, _file_in_wave: u32, _wave_size: u32) {}
    fn wave_status(&self, _message: &str) {}
    fn batch_time_estimate(&self, _elapsed_secs: f64, _remaining_secs: f64) {}
    fn wave_time_estimate(&self, _elapsed_secs: f64, _remaining_secs: f64) {}
}

/// Wraps an `EventSink` and translates local (compact) queue indices back to
/// original queue positions for `queue_item_updated` / `queue_item_probed`,
/// so the frontend sees the right rows.
pub struct IndexMappingSink {
    pub inner: std::sync::Arc<dyn EventSink>,
    /// `index_map[local_idx] == original_queue_idx`
    pub index_map: Vec<usize>,
}

impl IndexMappingSink {
    fn original(&self, index: usize) -> usize {
        self.index_map.get(index).copied().unwrap_or(index)
    }
}

// A wrapper that inherits a trait default drops that event.
#[deny(clippy::missing_trait_methods)]
impl EventSink for IndexMappingSink {
    fn log(&self, message: &str) {
        self.inner.log(message)
    }
    fn file_progress(&self, p: f64, t: f64, d: f64, pass: Option<(u8, u8)>) {
        self.inner.file_progress(p, t, d, pass)
    }
    fn batch_progress(&self, current: u32, total: usize) {
        self.inner.batch_progress(current, total)
    }
    fn batch_status(&self, message: &str) {
        self.inner.batch_status(message)
    }
    fn queue_item_updated(&self, index: usize, status: &str) {
        self.inner.queue_item_updated(self.original(index), status)
    }
    fn queue_item_probed(&self, index: usize, item: &QueueItem) {
        self.inner.queue_item_probed(self.original(index), item)
    }
    fn batch_started(&self) {
        self.inner.batch_started()
    }
    fn batch_finished(&self, d: u32, f: u32, s: u32, dur: &str) {
        self.inner.batch_finished(d, f, s, dur)
    }
    fn ffmpeg_stderr(&self, line: &str) {
        self.inner.ffmpeg_stderr(line)
    }
    fn batch_command(&self, cmd: &str) {
        self.inner.batch_command(cmd)
    }
    fn ffmpeg_download_progress(&self, message: &str) {
        self.inner.ffmpeg_download_progress(message)
    }
    fn toast(&self, message: &str) {
        self.inner.toast(message)
    }
    fn post_batch(&self, action: &str, countdown: u32) {
        self.inner.post_batch(action, countdown)
    }
    fn check_progress(&self, step: &str, percent: f64) {
        self.inner.check_progress(step, percent)
    }
    fn wave_progress(&self, w: u32, tw: u32, f: u32, ws: u32) {
        self.inner.wave_progress(w, tw, f, ws)
    }
    fn wave_status(&self, message: &str) {
        self.inner.wave_status(message)
    }
    fn batch_time_estimate(&self, e: f64, r: f64) {
        self.inner.batch_time_estimate(e, r)
    }
    fn wave_time_estimate(&self, e: f64, r: f64) {
        self.inner.wave_time_estimate(e, r)
    }
}

/// Blanket impl: `Arc<T>` delegates to the inner `T`, allowing shared
/// ownership of sinks across async tasks without trait-object indirection.
#[deny(clippy::missing_trait_methods)]
impl<T: EventSink> EventSink for std::sync::Arc<T> {
    fn log(&self, message: &str) {
        (**self).log(message)
    }
    fn file_progress(&self, p: f64, t: f64, d: f64, pass: Option<(u8, u8)>) {
        (**self).file_progress(p, t, d, pass)
    }
    fn batch_progress(&self, current: u32, total: usize) {
        (**self).batch_progress(current, total)
    }
    fn batch_status(&self, message: &str) {
        (**self).batch_status(message)
    }
    fn queue_item_updated(&self, index: usize, status: &str) {
        (**self).queue_item_updated(index, status)
    }
    fn queue_item_probed(&self, index: usize, item: &QueueItem) {
        (**self).queue_item_probed(index, item)
    }
    fn batch_started(&self) {
        (**self).batch_started()
    }
    fn batch_finished(&self, d: u32, f: u32, s: u32, dur: &str) {
        (**self).batch_finished(d, f, s, dur)
    }
    fn ffmpeg_stderr(&self, line: &str) {
        (**self).ffmpeg_stderr(line)
    }
    fn batch_command(&self, cmd: &str) {
        (**self).batch_command(cmd)
    }
    fn ffmpeg_download_progress(&self, message: &str) {
        (**self).ffmpeg_download_progress(message)
    }
    fn toast(&self, message: &str) {
        (**self).toast(message)
    }
    fn post_batch(&self, action: &str, countdown: u32) {
        (**self).post_batch(action, countdown)
    }
    fn check_progress(&self, step: &str, percent: f64) {
        (**self).check_progress(step, percent)
    }
    fn wave_progress(&self, w: u32, tw: u32, f: u32, ws: u32) {
        (**self).wave_progress(w, tw, f, ws)
    }
    fn wave_status(&self, message: &str) {
        (**self).wave_status(message)
    }
    fn batch_time_estimate(&self, e: f64, r: f64) {
        (**self).batch_time_estimate(e, r)
    }
    fn wave_time_estimate(&self, e: f64, r: f64) {
        (**self).wave_time_estimate(e, r)
    }
}

/// Bidirectional batch control interface for cancellation, overwrite policy,
/// and HW fallback policy. Unlike `EventSink` (one-way output), this trait
/// handles interactive decisions and mutable state.
///
/// The GUI implements this by locking `Mutex<BatchState>` and using the
/// existing emit-and-poll pattern for prompts. The CLI implements it with
/// `AtomicBool` fields (signal-handler-safe) and TTY prompts or flag-based
/// defaults.
pub trait BatchControl: Send + Sync {
    // ── Cancellation / pause ───────────────────────────────────
    fn should_cancel_current(&self) -> bool;
    fn should_cancel_all(&self) -> bool;
    fn is_paused(&self) -> bool;
    fn clear_cancel_current(&self);

    /// False once the user unticks "Delete source" while the batch runs.
    /// It can only withhold a deletion the batch was started with.
    fn delete_source_allowed(&self) -> bool {
        true
    }

    // ── Overwrite policy ───────────────────────────────────────
    fn overwrite_always(&self) -> bool;
    fn set_overwrite_always(&self);
    /// Prompt the user about an overwrite conflict.
    /// Returns "yes" | "no" | "always" | "cancel".
    fn overwrite_prompt(&self, path: &str) -> String;

    /// True for an existing output no encode may replace, whatever the
    /// overwrite answer (see `output_install::in_input_folder`). Not asked in
    /// replace mode, which has no output folder.
    fn keeps(&self, _path: &std::path::Path) -> bool {
        false
    }

    /// True when `path` is a queued original that is not in the list handed
    /// to the encode loop, which no output may replace either. Asked at each
    /// check, so it covers files queued while the batch runs.
    fn holds_original(&self, _path: &std::path::Path) -> bool {
        false
    }

    // ── HW fallback policy ─────────────────────────────────────
    fn hw_fallback_offered(&self) -> bool;
    fn set_hw_fallback_offered(&self);
    /// Prompt the user about falling back to software encoding.
    /// Returns "yes" | "no".
    fn fallback_prompt(&self, filename: &str) -> String;
    /// True when a software encoder is not to replace a chosen one
    /// (`--fallback no`). Asks nothing.
    fn software_refused(&self) -> bool {
        false
    }
}

/// Holds log lines emitted before the frontend has attached its listener.
///
/// Until [`LogBuffer::attach`] is called, lines are queued. `attach` hands the
/// queue to the caller in order, then later lines pass straight through.
/// Both methods run the emit callback under the lock, so a line logged during
/// the flush cannot overtake the queued ones.
#[derive(Default)]
pub struct LogBuffer {
    state: std::sync::Mutex<LogBufferState>,
}

#[derive(Default)]
struct LogBufferState {
    attached: bool,
    pending: Vec<String>,
}

impl LogBuffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Queue `line` if no listener is attached yet, otherwise pass it to `emit`.
    pub fn log(&self, line: &str, emit: impl FnOnce(&str)) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.attached {
            emit(line);
        } else {
            st.pending.push(line.to_string());
        }
    }

    /// Mark the listener as attached and pass every queued line to `emit`, oldest first.
    pub fn attach(&self, mut emit: impl FnMut(&str)) {
        let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
        st.attached = true;
        for line in st.pending.drain(..) {
            emit(&line);
        }
    }
}

// ── Unit tests ─────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use crate::queue::{QueueItem, QueueItemStatus};
    use crate::test_helpers::{synthetic_probe, CapturingSink};
    use std::sync::Arc;

    #[test]
    fn log_buffer_holds_lines_until_attach_then_flushes_in_order() {
        let buf = LogBuffer::new();
        let mut out: Vec<String> = Vec::new();
        for l in ["a", "b", "c"] {
            buf.log(l, |m| out.push(m.to_string()));
        }
        assert!(out.is_empty());
        buf.attach(|m| out.push(m.to_string()));
        assert_eq!(out, ["a", "b", "c"]);
    }

    #[test]
    fn log_buffer_passes_lines_through_after_attach() {
        let buf = LogBuffer::new();
        let mut out: Vec<String> = Vec::new();
        buf.attach(|m| out.push(m.to_string()));
        buf.log("late", |m| out.push(m.to_string()));
        assert_eq!(out, ["late"]);
    }

    #[test]
    fn log_buffer_second_attach_does_not_replay() {
        let buf = LogBuffer::new();
        let mut out: Vec<String> = Vec::new();
        buf.log("x", |m| out.push(m.to_string()));
        buf.attach(|m| out.push(m.to_string()));
        buf.attach(|m| out.push(m.to_string()));
        assert_eq!(out, ["x"]);
    }

    fn make_item(path: &str, status: QueueItemStatus) -> QueueItem {
        QueueItem {
            full_path: path.to_string(),
            file_name: "test.mkv".to_string(),
            base_name: "test".to_string(),
            status,
            source_bytes: 0,
            probe: synthetic_probe("hevc", 8.0, 60.0, false),
        }
    }

    /// The name of each method called, with its queue index where it has one.
    #[derive(Default)]
    struct Calls(std::sync::Mutex<Vec<String>>);

    impl Calls {
        fn saw(&self, call: impl Into<String>) {
            self.0.lock().unwrap().push(call.into());
        }
    }

    #[deny(clippy::missing_trait_methods)]
    impl EventSink for Calls {
        fn log(&self, _: &str) {
            self.saw("log");
        }
        fn file_progress(&self, _: f64, _: f64, _: f64, _: Option<(u8, u8)>) {
            self.saw("file_progress");
        }
        fn batch_progress(&self, _: u32, _: usize) {
            self.saw("batch_progress");
        }
        fn batch_status(&self, _: &str) {
            self.saw("batch_status");
        }
        fn queue_item_updated(&self, index: usize, _: &str) {
            self.saw(format!("queue_item_updated {index}"));
        }
        fn queue_item_probed(&self, index: usize, _: &QueueItem) {
            self.saw(format!("queue_item_probed {index}"));
        }
        fn batch_started(&self) {
            self.saw("batch_started");
        }
        fn batch_finished(&self, _: u32, _: u32, _: u32, _: &str) {
            self.saw("batch_finished");
        }
        fn ffmpeg_stderr(&self, _: &str) {
            self.saw("ffmpeg_stderr");
        }
        fn batch_command(&self, _: &str) {
            self.saw("batch_command");
        }
        fn ffmpeg_download_progress(&self, _: &str) {
            self.saw("ffmpeg_download_progress");
        }
        fn toast(&self, _: &str) {
            self.saw("toast");
        }
        fn post_batch(&self, _: &str, _: u32) {
            self.saw("post_batch");
        }
        fn check_progress(&self, _: &str, _: f64) {
            self.saw("check_progress");
        }
        fn wave_progress(&self, _: u32, _: u32, _: u32, _: u32) {
            self.saw("wave_progress");
        }
        fn wave_status(&self, _: &str) {
            self.saw("wave_status");
        }
        fn batch_time_estimate(&self, _: f64, _: f64) {
            self.saw("batch_time_estimate");
        }
        fn wave_time_estimate(&self, _: f64, _: f64) {
            self.saw("wave_time_estimate");
        }
    }

    #[test]
    fn the_wrappers_pass_every_event_on_with_the_original_queue_index() {
        let calls = Arc::new(Calls::default());
        // An `Arc` around the wrapper, so that both forward.
        let sink = Arc::new(IndexMappingSink {
            inner: calls.clone(),
            index_map: vec![4, 7],
        });
        let item = make_item("/videos/a.mkv", QueueItemStatus::Pending);
        fn send(sink: impl EventSink, item: &QueueItem) {
            sink.log("");
            sink.file_progress(0.0, 0.0, 0.0, None);
            sink.batch_progress(0, 0);
            sink.batch_status("");
            sink.queue_item_updated(1, "");
            sink.queue_item_probed(0, item);
            sink.batch_started();
            sink.batch_finished(0, 0, 0, "");
            sink.ffmpeg_stderr("");
            sink.batch_command("");
            sink.ffmpeg_download_progress("");
            sink.toast("");
            sink.post_batch("", 0);
            sink.check_progress("", 0.0);
            sink.wave_progress(0, 0, 0, 0);
            sink.wave_status("");
            sink.batch_time_estimate(0.0, 0.0);
            sink.wave_time_estimate(0.0, 0.0);
        }
        send(sink, &item);
        assert_eq!(
            *calls.0.lock().unwrap(),
            [
                "log",
                "file_progress",
                "batch_progress",
                "batch_status",
                "queue_item_updated 7",
                "queue_item_probed 4",
                "batch_started",
                "batch_finished",
                "ffmpeg_stderr",
                "batch_command",
                "ffmpeg_download_progress",
                "toast",
                "post_batch",
                "check_progress",
                "wave_progress",
                "wave_status",
                "batch_time_estimate",
                "wave_time_estimate",
            ]
        );
    }

    // ── queue_item_probed contract (#3c) ─────────────────────────

    /// The sink receives exactly one call with the correct index and the
    /// post-mutation item state. This pins the #3c contract so that a
    /// revert to the old bare-index payload or wrong index would be caught.
    #[test]
    fn test_queue_item_probed_captures_index_and_item() {
        let sink = CapturingSink::new();
        let item = make_item("/videos/movie.mkv", QueueItemStatus::Pending);

        sink.queue_item_probed(3, &item);

        let captured = sink.take_probed();
        assert_eq!(captured.len(), 1, "expected exactly one probed event");
        let (idx, captured_item) = &captured[0];
        assert_eq!(*idx, 3, "index must be forwarded unchanged");
        assert_eq!(captured_item.full_path, "/videos/movie.mkv");
        assert!(
            matches!(captured_item.status, QueueItemStatus::Pending),
            "item status must reflect post-mutation state"
        );
    }

    /// Arc<CapturingSink> delegates through the blanket impl — verifies
    /// the Arc wrapper does not silently swallow the call.
    #[test]
    fn test_queue_item_probed_arc_delegation() {
        let sink = Arc::new(CapturingSink::new());
        let item = make_item("/videos/arc_test.mkv", QueueItemStatus::Pending);

        sink.queue_item_probed(7, &item);

        let captured = sink.take_probed();
        assert_eq!(captured.len(), 1);
        assert_eq!(captured[0].0, 7);
        assert_eq!(captured[0].1.full_path, "/videos/arc_test.mkv");
    }

    /// Multiple sequential calls all land in the sink in order, preserving
    /// the index for each.
    #[test]
    fn test_queue_item_probed_multiple_calls_ordered() {
        let sink = CapturingSink::new();
        for i in 0..5usize {
            let item = make_item("/videos/file.mkv", QueueItemStatus::Pending);
            sink.queue_item_probed(i, &item);
        }
        let captured = sink.take_probed();
        assert_eq!(captured.len(), 5);
        for (i, (idx, _)) in captured.iter().enumerate() {
            assert_eq!(*idx, i);
        }
    }
}
