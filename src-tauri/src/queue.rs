use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::Path;

use crate::probe::ProbeResult;

/// Supported video file extensions (§5.2).
pub(crate) const SUPPORTED_EXTENSIONS: &[&str] = &[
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
    /// 0 when ffprobe does not report it.
    #[serde(default)]
    pub channels: u32,
    /// ffprobe's name, e.g. "5.1(side)"; empty when it does not report one.
    #[serde(default)]
    pub channel_layout: String,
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

/// Held by the batch task: if it panics, the batch stops counting as running,
/// so that another can be started, and `then` runs.
pub struct ReleaseOnPanic<T: Send + Sync + 'static, F: Fn()> {
    pub owner: std::sync::Arc<T>,
    pub batch: fn(&T) -> &tokio::sync::Mutex<BatchState>,
    pub then: F,
}

impl<T: Send + Sync + 'static, F: Fn()> Drop for ReleaseOnPanic<T, F> {
    fn drop(&mut self) {
        if !std::thread::panicking() {
            return;
        }
        let batch = self.batch;
        match batch(&self.owner).try_lock() {
            Ok(mut b) => b.running = false,
            Err(_) => {
                let owner = self.owner.clone();
                tokio::spawn(async move { batch(&owner).lock().await.running = false });
            }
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
    // An unfinished output left beside a source, or one that could not be
    // verified, is not a video to encode. A staging folder named by the user
    // is still taken: a finished encode that could not be installed is there.
    let in_staging = p
        .parent()
        .and_then(Path::file_name)
        .is_some_and(crate::output_install::is_staging_dir);
    if p.file_name().is_some_and(|n| {
        let n = n.to_string_lossy();
        (!in_staging && crate::output_install::is_staged_name(&n))
            || crate::output_install::is_unverified_name(&n)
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
            let source_stems = match skip {
                WalkSkip::BesideEncodes
                    if walked
                        && path.file_name().is_some_and(|n| {
                            is_output_folder_name(n, FOLDER_NAMES_IGNORE_CASE)
                        }) =>
                {
                    path.parent().map(video_stems).unwrap_or_default()
                }
                _ => HashSet::new(),
            };
            if let Ok(entries) = std::fs::read_dir(&path) {
                for entry in entries.flatten() {
                    // Use entry.file_type() which avoids an extra stat() on
                    // most platforms - critical on network mounts where each
                    // stat is a round-trip.
                    match entry.file_type() {
                        // Unfinished or undelivered encodes are not sources.
                        // Naming the folder itself still queues them.
                        Ok(ft) if ft.is_dir() => {
                            if crate::output_install::is_staging_dir(&entry.file_name()) {
                                continue;
                            }
                            let dir = entry.path();
                            if matches!(skip, WalkSkip::Folder(x) if crate::output_install::is_same_file(&dir, x))
                            {
                                excluded.push(dir);
                            } else {
                                work.push_back((dir, true));
                            }
                        }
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

/// Earlier encodes a folder walk leaves out. Naming the folder or the file
/// still queues it.
#[derive(Clone, Copy)]
pub enum WalkSkip<'a> {
    Nothing,
    /// The output folder.
    Folder(&'a Path),
    /// Files in an `output` subfolder whose parent folder holds a video with
    /// the same stem (beside mode).
    BesideEncodes,
}

/// `add_paths_to_queue` with `skip`. Also returns the paths left out.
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

/// The files of the rows a batch does not encode: those it did not start
/// with, `batch` being the paths it did. They are still originals that no
/// output may replace.
pub fn originals_outside_batch(
    queue: &[QueueItem],
    batch: &HashSet<String>,
) -> Vec<std::path::PathBuf> {
    queue
        .iter()
        .filter(|item| !batch.contains(&item.full_path))
        .map(|item| std::path::PathBuf::from(&item.full_path))
        .collect()
}

/// Remember the folders among `paths`, the ones the user added. They are
/// forgotten once the queue has been emptied (`queue_was_empty`).
pub fn record_input_folders(
    folders: &mut Vec<std::path::PathBuf>,
    queue_was_empty: bool,
    paths: &[String],
) {
    if queue_was_empty {
        folders.clear();
    }
    let added = paths.iter().map(std::path::PathBuf::from);
    folders.extend(added.filter(|p| p.is_dir()));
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

/// Index of the row whose `full_path` is `path`. Paths are unique in the
/// queue (`add_paths_to_queue` deduplicates), so this identifies a row
/// across removals and reorders, unlike an index captured earlier.
pub fn find_by_path(queue: &[QueueItem], path: &str) -> Option<usize> {
    queue.iter().position(|item| item.full_path == path)
}

/// Store a finished probe on the row for `path`. `result` is `None` when the
/// probe failed. `bitrate_bps` replaces the probed video bitrate (MKV tag
/// repair). Returns the row's current index, or `None` when the row has been
/// removed since the probe started, in which case the queue is unchanged.
pub fn apply_probe(
    queue: &mut [QueueItem],
    path: &str,
    result: Option<&ProbeResult>,
    bitrate_bps: Option<u64>,
) -> Option<usize> {
    let idx = find_by_path(queue, path)?;
    match result {
        Some(pr) => {
            queue[idx].probe = pr.clone();
            queue[idx].status = QueueItemStatus::Pending;
            if let Some(bps) = bitrate_bps {
                queue[idx].probe.video_bitrate_bps = bps as f64;
                queue[idx].probe.video_bitrate_mbps = bps as f64 / 1_000_000.0;
            }
        }
        None => queue[idx].status = QueueItemStatus::Failed,
    }
    Some(idx)
}

/// Set the video bitrate on the row for `path` (MKV tag repair). Returns the
/// row's current index, or `None` when the row is gone.
pub fn apply_bitrate(queue: &mut [QueueItem], path: &str, bitrate_bps: u64) -> Option<usize> {
    let idx = find_by_path(queue, path)?;
    queue[idx].probe.video_bitrate_bps = bitrate_bps as f64;
    queue[idx].probe.video_bitrate_mbps = bitrate_bps as f64 / 1_000_000.0;
    Some(idx)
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
    fn folder_walk_skips_the_staging_folder_but_takes_it_when_named() {
        let dir = tempfile::tempdir().unwrap();
        let staging = dir.path().join(".histv-tmp");
        std::fs::create_dir(&staging).unwrap();
        std::fs::write(dir.path().join("film.mkv"), b"x").unwrap();
        let left = staging.join("film.histv-tmp-1-0.mkv");
        std::fs::write(&left, b"x").unwrap();
        let fallback = dir.path().join(".histv-tmp-00ff");
        std::fs::create_dir(&fallback).unwrap();
        std::fs::write(fallback.join("film.histv-tmp-1-1.mkv"), b"x").unwrap();

        let mut q = Vec::new();
        add_paths_to_queue(&mut q, &[dir.path().to_string_lossy().into_owned()]);
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].file_name, "film.mkv");

        add_paths_to_queue(&mut q, &[staging.to_string_lossy().into_owned()]);
        assert_eq!(q.len(), 2);
    }

    #[tokio::test]
    async fn a_batch_task_that_panics_does_not_block_the_next() {
        let batch = std::sync::Arc::new(tokio::sync::Mutex::new(BatchState::default()));
        for panics in [false, true] {
            batch.lock().await.start(false).unwrap();
            let held = batch.clone();
            let task = tokio::spawn(async move {
                let _release = ReleaseOnPanic {
                    owner: held,
                    batch: |b| b,
                    then: || {},
                };
                assert!(!panics, "the batch task panics");
            });
            assert_eq!(task.await.is_err(), panics);
            // A task that ends well releases the flag itself.
            assert_eq!(batch.lock().await.running, !panics);
            batch.lock().await.running = false;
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

    fn probed(codec: &str) -> ProbeResult {
        ProbeResult {
            video_codec: codec.to_string(),
            ..ProbeResult::default()
        }
    }

    #[test]
    fn apply_probe_follows_the_path_after_a_removal() {
        // The probe for "c" starts while "c" is at index 2. Row "a" is
        // removed before the result arrives, so "c" is now at index 1.
        let mut q = vec![
            make_item("a", QueueItemStatus::Pending),
            make_item("b", QueueItemStatus::Pending),
            make_item("c", QueueItemStatus::Probing),
        ];
        let started_path = q[2].full_path.clone();
        remove_items(&mut q, &mut [0]);

        let idx = apply_probe(&mut q, &started_path, Some(&probed("hevc")), None);

        assert_eq!(idx, Some(1));
        assert_eq!(q[1].file_name, "c");
        assert_eq!(q[1].probe.video_codec, "hevc");
        assert_eq!(q[1].status, QueueItemStatus::Pending);
        assert_eq!(q[0].probe.video_codec, "", "row b must be untouched");
    }

    #[test]
    fn apply_probe_follows_the_path_after_a_reorder() {
        let mut q = vec![
            make_item("a", QueueItemStatus::Probing),
            make_item("b", QueueItemStatus::Pending),
        ];
        let started_path = q[0].full_path.clone();
        move_item(&mut q, 0, 1);

        let idx = apply_probe(&mut q, &started_path, Some(&probed("av1")), None);

        assert_eq!(idx, Some(1));
        assert_eq!(q[1].file_name, "a");
        assert_eq!(q[1].probe.video_codec, "av1");
        assert_eq!(q[0].probe.video_codec, "");
    }

    #[test]
    fn apply_probe_drops_the_result_when_the_row_is_gone() {
        let mut q = vec![
            make_item("a", QueueItemStatus::Probing),
            make_item("b", QueueItemStatus::Pending),
        ];
        let started_path = q[0].full_path.clone();
        remove_items(&mut q, &mut [0]);

        let idx = apply_probe(&mut q, &started_path, Some(&probed("hevc")), None);

        assert_eq!(idx, None);
        assert_eq!(q.len(), 1);
        assert_eq!(q[0].file_name, "b");
        assert_eq!(q[0].probe.video_codec, "", "row b must be untouched");
        assert_eq!(q[0].status, QueueItemStatus::Pending);
    }

    #[test]
    fn apply_probe_failure_marks_only_the_matching_row() {
        let mut q = vec![
            make_item("a", QueueItemStatus::Pending),
            make_item("b", QueueItemStatus::Probing),
        ];
        let started_path = q[1].full_path.clone();
        move_item(&mut q, 1, 0);

        let idx = apply_probe(&mut q, &started_path, None, None);

        assert_eq!(idx, Some(0));
        assert_eq!(q[0].status, QueueItemStatus::Failed);
        assert_eq!(q[1].status, QueueItemStatus::Pending);
    }

    #[test]
    fn apply_probe_applies_the_repaired_bitrate() {
        let mut q = vec![make_item("a", QueueItemStatus::Probing)];
        let path = q[0].full_path.clone();

        apply_probe(&mut q, &path, Some(&probed("h264")), Some(4_000_000));

        assert_eq!(q[0].probe.video_bitrate_bps, 4_000_000.0);
        assert_eq!(q[0].probe.video_bitrate_mbps, 4.0);
    }

    #[test]
    fn apply_bitrate_follows_the_path() {
        let mut q = vec![
            make_item("a", QueueItemStatus::Pending),
            make_item("b", QueueItemStatus::Pending),
        ];
        let path = q[1].full_path.clone();
        remove_items(&mut q, &mut [0]);

        assert_eq!(apply_bitrate(&mut q, &path, 2_500_000), Some(0));
        assert_eq!(q[0].probe.video_bitrate_mbps, 2.5);
        assert_eq!(apply_bitrate(&mut q, "/tmp/gone", 1), None);
    }

    #[test]
    fn every_row_outside_the_batch_stays_an_original() {
        let queue = vec![
            make_item("batch", QueueItemStatus::Pending),
            make_item("added-since", QueueItemStatus::Pending),
            make_item("failed", QueueItemStatus::Failed),
            make_item("skipped", QueueItemStatus::Skipped),
        ];
        let paths: Vec<_> = queue[1..]
            .iter()
            .map(|i| std::path::PathBuf::from(&i.full_path))
            .collect();
        let batch = HashSet::from([queue[0].full_path.clone()]);
        assert_eq!(originals_outside_batch(&queue, &batch), paths);
    }

    #[test]
    fn added_folders_are_remembered_until_the_queue_is_emptied() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a.mkv");
        std::fs::write(&file, b"x").unwrap();
        let text = |p: &std::path::Path| p.to_string_lossy().into_owned();
        let mut folders = Vec::new();
        record_input_folders(&mut folders, true, &[text(dir.path()), text(&file)]);
        assert_eq!(folders, [dir.path().to_path_buf()]);
        record_input_folders(&mut folders, false, &[text(&file)]);
        assert_eq!(folders.len(), 1);
        record_input_folders(&mut folders, true, &[text(&file)]);
        assert!(folders.is_empty());
    }
}
