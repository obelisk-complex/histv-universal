use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::Path;

use crate::probe::ProbeResult;

/// Supported video file extensions (§5.2).
const SUPPORTED_EXTENSIONS: &[&str] = &[
    "mkv", "mp4", "avi", "ts", "m2ts", "mts", "wmv", "mov", "webm", "m4v", "mpg", "mpeg", "vob",
    "flv", "3gp", "3g2", "ogv", "rmvb", "rm", "asf", "f4v", "y4m", "gif", "apng", "webp",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "PascalCase")]
pub enum QueueItemStatus {
    Pending,
    Probing,
    Encoding,
    Done,
    Failed,
    Skipped,
    Cancelled,
    /// Replace mode: the output would not keep the source's Dolby Vision or
    /// HDR10+ metadata, so nothing was replaced.
    NotConverted,
    /// The output was written without all of the source's Dolby Vision or
    /// HDR10+ metadata. The source is kept.
    MetadataLost,
    /// The output could not be shown to carry all of the source, so the
    /// source is kept and the output saved beside it or elsewhere.
    OriginalKept,
    /// Not encoded: an earlier run left an unverified output for it.
    UnverifiedExists,
}

impl std::fmt::Display for QueueItemStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Pending => write!(f, "Pending"),
            Self::Probing => write!(f, "Probing"),
            Self::Encoding => write!(f, "Encoding"),
            Self::Done => write!(f, "Done"),
            Self::Failed => write!(f, "Failed"),
            Self::Skipped => write!(f, "Skipped"),
            Self::Cancelled => write!(f, "Cancelled"),
            Self::NotConverted => write!(f, "NotConverted"),
            Self::MetadataLost => write!(f, "MetadataLost"),
            Self::OriginalKept => write!(f, "OriginalKept"),
            Self::UnverifiedExists => write!(f, "UnverifiedExists"),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueueItem {
    pub full_path: String,
    pub file_name: String,
    pub base_name: String,
    pub status: QueueItemStatus,
    pub source_bytes: u64,
    #[serde(flatten)]
    pub probe: ProbeResult,
}

/// Per-stream audio metadata collected during probing.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AudioStreamInfo {
    pub index: u32,
    pub codec: String,
    pub bitrate_kbps: u32,
    /// More than six channels, a bass channel among them.
    #[serde(default)]
    pub wide_lfe: bool,
    /// The highest rate of an AAC track that changes sample rate partway. A
    /// copy states one rate over all of it, so it is encoded at this one.
    #[serde(default)]
    pub resample_to: Option<u32>,
    /// Encoded so that sound an edit list hides stays out. Set per run.
    #[serde(default)]
    pub trimmed: bool,
}

/// Batch control state, shared between the UI thread and the encoding task.
#[derive(Debug, Default)]
pub struct BatchState {
    pub running: bool,
    pub cancel_current: bool,
    pub cancel_all: bool,
    pub paused: bool,
    pub overwrite_always: bool,
    pub hw_fallback_offered: bool,
    pub overwrite_response: Option<String>,
    pub fallback_response: Option<String>,
    /// The "Delete source" box was unticked. Follows the box, so it is not
    /// reset when a batch starts.
    pub delete_source_unticked: bool,
}

impl BatchState {
    /// Mark a batch as running and reset what the last one left behind. A
    /// second batch is refused, leaving the running one's flags alone.
    pub fn start(&mut self, overwrite: bool) -> Result<(), String> {
        if self.running {
            return Err("A batch is already running.".into());
        }
        *self = BatchState {
            running: true,
            overwrite_always: overwrite,
            delete_source_unticked: self.delete_source_unticked,
            ..Default::default()
        };
        Ok(())
    }
}

/// Held by the batch task, so that a panic in it does not leave `running` set,
/// which would refuse every later batch. `then` tells the interface.
pub struct ReleaseOnPanic<'a, F: FnMut()> {
    pub batch: &'a tokio::sync::Mutex<BatchState>,
    pub then: F,
}

impl<F: FnMut()> Drop for ReleaseOnPanic<'_, F> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        // Commands hold the lock only to set a field, and waiting for it here
        // would mean blocking a runtime thread.
        for _ in 0..1000 {
            if let Ok(mut batch) = self.batch.try_lock() {
                batch.running = false;
                break;
            }
            std::thread::yield_now();
        }
        (self.then)();
    }
}

/// Result from add_paths_to_queue - includes the starting index so the
/// frontend can probe by index range without O(N*M) path lookups (#2).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AddResult {
    pub start_index: usize,
    pub count: usize,
}

/// Check if a file path has a supported video extension (#11).
/// Uses `eq_ignore_ascii_case` against each entry in the constant array
/// instead of allocating a lowercase String per path.
fn is_supported_extension(path: &str) -> bool {
    let p = Path::new(path);
    // An unfinished output left behind, or one that could not be verified,
    // is not a video to encode.
    if p.file_name().is_some_and(|n| {
        let n = n.to_string_lossy();
        crate::output_install::is_staged_name(&n) || crate::output_install::is_unverified_name(&n)
    }) {
        return false;
    }
    if let Some(ext) = p.extension() {
        let ext_os = ext.to_string_lossy();
        SUPPORTED_EXTENSIONS
            .iter()
            .any(|&supported| ext_os.eq_ignore_ascii_case(supported))
    } else {
        false
    }
}

/// Stems of the video files directly in `dir`.
fn video_stems(dir: &Path) -> HashSet<std::ffi::OsString> {
    std::fs::read_dir(dir)
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.is_file() && is_supported_extension(&p.to_string_lossy()))
        .filter_map(|p| p.file_stem().map(|s| s.to_os_string()))
        .collect()
}

/// Whether a folder's name is that of Beside mode's `output` folder.
fn is_output_folder_name(name: &std::ffi::OsStr, ignore_case: bool) -> bool {
    name == "output" || (ignore_case && name.eq_ignore_ascii_case("output"))
}

/// Windows and macOS filesystems ignore case by default, so Beside mode
/// writes into an existing `Output` folder.
const FOLDER_NAMES_IGNORE_CASE: bool = cfg!(any(windows, target_os = "macos"));

/// Earlier encodes a folder walk leaves out. Naming the folder or the file
/// still queues it.
#[derive(Clone, Copy)]
pub enum WalkSkip<'a> {
    Nothing,
    /// Folder mode: the run's output folder, when it is named `output`.
    Folder(&'a Path),
    /// Beside mode: any `output` subfolder.
    BesideEncodes,
}

impl WalkSkip<'_> {
    /// Stems that mark a file in the walked folder `dir` as an earlier encode:
    /// those of the videos directly above this run's own output location.
    fn earlier_stems(self, dir: &Path) -> HashSet<std::ffi::OsString> {
        let own_output = dir
            .file_name()
            .is_some_and(|n| is_output_folder_name(n, FOLDER_NAMES_IGNORE_CASE))
            && match self {
                Self::Nothing => false,
                Self::Folder(out) => {
                    std::fs::canonicalize(dir).ok() == std::fs::canonicalize(out).ok()
                }
                Self::BesideEncodes => true,
            };
        match dir.parent() {
            Some(parent) if own_output => video_stems(parent),
            _ => HashSet::new(),
        }
    }
}

/// Iteratively collect supported files from a list of paths (files and folders).
/// Uses a VecDeque work queue instead of recursive allocation (#13).
fn collect_files(
    paths: &[String],
    skip: WalkSkip,
    excluded: &mut Vec<std::path::PathBuf>,
) -> Vec<String> {
    let mut result = Vec::new();
    // Each path, and whether the walk found it (rather than the caller).
    let mut work: VecDeque<(std::path::PathBuf, bool)> = paths
        .iter()
        .map(|p| (std::path::PathBuf::from(p), false))
        .collect();

    while let Some((path, walked)) = work.pop_front() {
        if path.is_dir() {
            let source_stems = if walked {
                skip.earlier_stems(&path)
            } else {
                HashSet::new()
            };
            if let Ok(entries) = std::fs::read_dir(&path) {
                for entry in entries.flatten() {
                    // Use entry.file_type() which avoids an extra stat() on
                    // most platforms - critical on network mounts where each
                    // stat is a round-trip.
                    match entry.file_type() {
                        Ok(ft) if ft.is_dir() => work.push_back((entry.path(), true)),
                        Ok(ft) if ft.is_file() => {
                            let p = entry.path();
                            // Reject non-UTF-8 paths on Unix rather than
                            // silently mangling them via to_string_lossy.
                            #[cfg(unix)]
                            if p.to_str().is_none() {
                                continue;
                            }
                            let path_str = p.to_string_lossy().to_string();
                            if is_supported_extension(&path_str) {
                                if p.file_stem().is_some_and(|s| source_stems.contains(s)) {
                                    excluded.push(p);
                                } else {
                                    result.push(path_str);
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        } else if path.is_file() {
            // Reject non-UTF-8 paths on Unix rather than silently
            // mangling them via to_string_lossy.
            #[cfg(unix)]
            if path.to_str().is_none() {
                continue;
            }
            let path_str = path.to_string_lossy().to_string();
            if is_supported_extension(&path_str) {
                result.push(path_str);
            }
        }
    }
    result
}

/// Add files/folders to the queue, filtering by extension and deduplicating.
/// Returns an AddResult with the starting index and count of added items,
/// so the frontend can probe by index range without path lookups (#1, #2).
pub fn add_paths_to_queue(queue: &mut Vec<QueueItem>, paths: &[String]) -> AddResult {
    add_paths_to_queue_excluding(queue, paths, WalkSkip::Nothing).0
}

/// `add_paths_to_queue` with `skip`. Also returns the files left out.
pub fn add_paths_to_queue_excluding(
    queue: &mut Vec<QueueItem>,
    paths: &[String],
    skip: WalkSkip,
) -> (AddResult, Vec<std::path::PathBuf>) {
    let mut excluded = Vec::new();
    let files = collect_files(paths, skip, &mut excluded);

    // Build a HashSet of existing paths for O(1) dedup lookups (#1)
    let existing: HashSet<String> = queue.iter().map(|item| item.full_path.clone()).collect();
    let start_index = queue.len();

    for file_path in files {
        let file_path = crate::ffmpeg::file_arg(Path::new(&file_path))
            .to_string_lossy()
            .into_owned();
        if existing.contains(&file_path) {
            continue;
        }

        let p = Path::new(&file_path);
        let file_name = p
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();
        let base_name = p
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .to_string();

        let source_bytes = std::fs::metadata(&file_path).map(|m| m.len()).unwrap_or(0);

        let item = QueueItem {
            full_path: file_path,
            file_name,
            base_name,
            status: QueueItemStatus::Pending,
            source_bytes,
            probe: ProbeResult::default(),
        };
        queue.push(item);
    }

    let added = AddResult {
        start_index,
        count: queue.len() - start_index,
    };
    (added, excluded)
}

/// Remove queue items by indices (#12 - sort in place via mutable slice).
pub fn remove_items(queue: &mut Vec<QueueItem>, indices: &mut [usize]) {
    indices.sort_unstable();
    let mut prev = None;
    for &idx in indices.iter().rev() {
        // Skip duplicates
        if prev == Some(idx) {
            continue;
        }
        prev = Some(idx);
        if idx < queue.len() {
            queue.remove(idx);
        }
    }
}

/// Reset selected items back to Pending (re-queue).
/// Only resets items in a terminal state (Done, Failed, Skipped, Cancelled).
pub fn requeue_items(queue: &mut [QueueItem], indices: &[usize]) {
    for &idx in indices {
        if idx < queue.len() {
            match queue[idx].status {
                QueueItemStatus::Done
                | QueueItemStatus::Failed
                | QueueItemStatus::Skipped
                | QueueItemStatus::Cancelled
                | QueueItemStatus::NotConverted
                | QueueItemStatus::MetadataLost
                | QueueItemStatus::OriginalKept
                | QueueItemStatus::UnverifiedExists => {
                    queue[idx].status = QueueItemStatus::Pending;
                }
                _ => {}
            }
        }
    }
}

/// Reset all items in a terminal state back to Pending.
pub fn requeue_all(queue: &mut [QueueItem]) {
    for item in queue.iter_mut() {
        match item.status {
            QueueItemStatus::Done
            | QueueItemStatus::Failed
            | QueueItemStatus::Skipped
            | QueueItemStatus::Cancelled
            | QueueItemStatus::NotConverted
            | QueueItemStatus::MetadataLost
            | QueueItemStatus::OriginalKept
            | QueueItemStatus::UnverifiedExists => {
                item.status = QueueItemStatus::Pending;
            }
            _ => {}
        }
    }
}

/// Clear all non-pending items (Done, Failed, Skipped, Cancelled).
pub fn clear_non_pending(queue: &mut Vec<QueueItem>) {
    queue.retain(|item| {
        item.status == QueueItemStatus::Pending
            || item.status == QueueItemStatus::Probing
            || item.status == QueueItemStatus::Encoding
    });
}

/// Move a queue item from one index to another.
pub fn move_item(queue: &mut Vec<QueueItem>, from: usize, to: usize) {
    if from >= queue.len() || to >= queue.len() || from == to {
        return;
    }
    let item = queue.remove(from);
    queue.insert(to, item);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn output_folder_name_ignores_case_only_where_the_filesystem_does() {
        let is = |n: &str, ignore| is_output_folder_name(n.as_ref(), ignore);
        assert!(is("Output", true) && is("OUTPUT", true) && is("output", true));
        assert!(is("output", false) && !is("Output", false));
        assert!(!is("outputs", true));
    }

    fn make_item(name: &str, status: QueueItemStatus) -> QueueItem {
        QueueItem {
            full_path: format!("/tmp/{name}"),
            file_name: name.to_string(),
            base_name: name.to_string(),
            status,
            source_bytes: 0,
            probe: ProbeResult::default(),
        }
    }

    #[test]
    fn a_second_batch_is_refused_until_the_first_ends() {
        let mut b = BatchState::default();
        b.start(false).unwrap();
        b.cancel_all = true;
        assert!(b.start(true).is_err());
        assert!(b.cancel_all && !b.overwrite_always);

        b.running = false;
        b.start(true).unwrap();
        assert!(b.running && b.overwrite_always && !b.cancel_all);
    }

    #[test]
    fn staging_files_are_never_queued() {
        let dir = tempfile::tempdir().unwrap();
        // This version's names, its DV and HDR10+ steps', and 2.6.0's.
        let staged = [
            "a.histv-tmp-0123456789abcdef-1-0.mkv",
            "a.histv-tmp-0123456789abcdef-1-0.histv-dv.mp4",
            "a.histv-tmp.mkv",
        ];
        for name in staged.iter().chain(&["a.mkv"]) {
            std::fs::write(dir.path().join(name), b"x").unwrap();
        }
        let mut queue = Vec::new();
        let folder = dir.path().to_string_lossy().into_owned();
        add_paths_to_queue(&mut queue, &[folder]);
        for name in staged {
            let file = dir.path().join(name).to_string_lossy().into_owned();
            add_paths_to_queue(&mut queue, &[file]);
        }
        let names: Vec<&str> = queue.iter().map(|i| i.file_name.as_str()).collect();
        assert_eq!(names, ["a.mkv"]);
    }

    #[test]
    fn is_supported_extension_known() {
        assert!(is_supported_extension("video.mkv"));
        assert!(is_supported_extension("video.mp4"));
        assert!(is_supported_extension("video.avi"));
        assert!(is_supported_extension("video.webm"));
    }

    #[test]
    fn is_supported_extension_unsupported() {
        assert!(!is_supported_extension("doc.txt"));
        assert!(!is_supported_extension("pic.jpg"));
        assert!(!is_supported_extension("doc.pdf"));
    }

    #[test]
    fn is_supported_extension_case_insensitive() {
        assert!(is_supported_extension("video.MKV"));
        assert!(is_supported_extension("video.Mp4"));
    }

    #[test]
    fn is_supported_extension_none() {
        assert!(!is_supported_extension("noext"));
    }

    #[test]
    fn remove_items_middle() {
        let mut queue = vec![
            make_item("A", QueueItemStatus::Pending),
            make_item("B", QueueItemStatus::Pending),
            make_item("C", QueueItemStatus::Pending),
            make_item("D", QueueItemStatus::Pending),
            make_item("E", QueueItemStatus::Pending),
        ];
        remove_items(&mut queue, &mut [1, 3]);
        let names: Vec<&str> = queue.iter().map(|i| i.file_name.as_str()).collect();
        assert_eq!(names, vec!["A", "C", "E"]);
    }

    #[test]
    fn remove_items_empty_indices() {
        let mut queue = vec![
            make_item("A", QueueItemStatus::Pending),
            make_item("B", QueueItemStatus::Pending),
            make_item("C", QueueItemStatus::Pending),
        ];
        remove_items(&mut queue, &mut []);
        assert_eq!(queue.len(), 3);
    }

    #[test]
    fn requeue_done_and_failed() {
        let mut queue = vec![
            make_item("A", QueueItemStatus::Done),
            make_item("B", QueueItemStatus::Failed),
            make_item("C", QueueItemStatus::Cancelled),
        ];
        requeue_items(&mut queue, &[0, 1, 2]);
        assert_eq!(queue[0].status, QueueItemStatus::Pending);
        assert_eq!(queue[1].status, QueueItemStatus::Pending);
        assert_eq!(queue[2].status, QueueItemStatus::Pending);
    }

    #[test]
    fn requeue_leaves_pending_alone() {
        let mut queue = vec![make_item("A", QueueItemStatus::Pending)];
        requeue_items(&mut queue, &[0]);
        assert_eq!(queue[0].status, QueueItemStatus::Pending);
    }

    #[test]
    fn requeue_all_mixed() {
        let mut queue = vec![
            make_item("A", QueueItemStatus::Pending),
            make_item("B", QueueItemStatus::Probing),
            make_item("C", QueueItemStatus::Encoding),
            make_item("D", QueueItemStatus::Done),
            make_item("E", QueueItemStatus::Failed),
            make_item("F", QueueItemStatus::Skipped),
            make_item("G", QueueItemStatus::Cancelled),
        ];
        requeue_all(&mut queue);
        assert_eq!(queue[0].status, QueueItemStatus::Pending);
        assert_eq!(queue[1].status, QueueItemStatus::Probing);
        assert_eq!(queue[2].status, QueueItemStatus::Encoding);
        assert_eq!(queue[3].status, QueueItemStatus::Pending);
        assert_eq!(queue[4].status, QueueItemStatus::Pending);
        assert_eq!(queue[5].status, QueueItemStatus::Pending);
        assert_eq!(queue[6].status, QueueItemStatus::Pending);
    }

    #[test]
    fn clear_non_pending_retains_active() {
        let mut queue = vec![
            make_item("A", QueueItemStatus::Pending),
            make_item("B", QueueItemStatus::Probing),
            make_item("C", QueueItemStatus::Encoding),
            make_item("D", QueueItemStatus::Done),
            make_item("E", QueueItemStatus::Failed),
            make_item("F", QueueItemStatus::Skipped),
            make_item("G", QueueItemStatus::Cancelled),
        ];
        clear_non_pending(&mut queue);
        assert_eq!(queue.len(), 3);
        let names: Vec<&str> = queue.iter().map(|i| i.file_name.as_str()).collect();
        assert_eq!(names, vec!["A", "B", "C"]);
    }

    #[test]
    fn move_item_forward() {
        let mut queue = vec![
            make_item("A", QueueItemStatus::Pending),
            make_item("B", QueueItemStatus::Pending),
            make_item("C", QueueItemStatus::Pending),
            make_item("D", QueueItemStatus::Pending),
        ];
        move_item(&mut queue, 0, 2);
        let names: Vec<&str> = queue.iter().map(|i| i.file_name.as_str()).collect();
        assert_eq!(names, vec!["B", "C", "A", "D"]);
    }

    #[test]
    fn move_item_backward() {
        let mut queue = vec![
            make_item("A", QueueItemStatus::Pending),
            make_item("B", QueueItemStatus::Pending),
            make_item("C", QueueItemStatus::Pending),
            make_item("D", QueueItemStatus::Pending),
        ];
        move_item(&mut queue, 3, 1);
        let names: Vec<&str> = queue.iter().map(|i| i.file_name.as_str()).collect();
        assert_eq!(names, vec!["A", "D", "B", "C"]);
    }
}

#[cfg(test)]
mod release_tests {
    use super::*;

    #[tokio::test]
    async fn a_batch_task_that_panics_lets_the_next_batch_start() {
        let state = std::sync::Arc::new(tokio::sync::Mutex::new(BatchState::default()));
        state.lock().await.start(false).unwrap();
        let held = state.clone();
        let task = tokio::spawn(async move {
            let _release = ReleaseOnPanic {
                batch: &held,
                then: || {},
            };
            panic!("in the batch");
        });
        assert!(task.await.is_err());
        state.lock().await.start(false).unwrap();
    }
}
