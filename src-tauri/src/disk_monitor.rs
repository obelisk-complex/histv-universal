//! Disk-space estimation and monitoring for batch encoding.
//!
//! Provides pre-batch disk-space estimates and runtime partition monitoring.
//! The pre-batch estimate uses probed file metadata and encoding decisions to
//! predict peak disk usage without any additional I/O.

use std::path::{Path, PathBuf};

use crate::encoder::EncodeDecision;
use crate::queue::QueueItem;

/// Per-file disk-space estimate.
#[derive(Debug, Clone)]
pub struct FileEstimate {
    pub source_bytes: u64,
    pub estimated_output_bytes: u64,
    /// Peak transient bytes: source + output coexisting before source deletion.
    pub peak_transient_bytes: u64,
    /// Net bytes added if --delete-source is active (output - source, clamped to 0).
    pub net_with_delete: i64,
}

/// Batch-level disk-space estimate.
#[derive(Debug, Clone)]
pub struct BatchEstimate {
    /// Total estimated output bytes across all files.
    pub total_output_bytes: u64,
    /// Peak additional bytes needed on the output partition (without --delete-source).
    pub peak_additional_bytes: u64,
    /// Peak additional bytes with --delete-source active.
    pub peak_additional_bytes_with_delete: u64,
    /// Net change in disk usage after the entire batch (with --delete-source).
    pub net_change_with_delete: i64,
    /// Net change without --delete-source.
    pub net_change_without_delete: i64,
}

/// The most a VBR encode should write: the video target bitrate plus the
/// source's audio bitrate, over the duration. Encoders aim at the target as
/// an average and hardware ones often fall short, so the file is usually
/// smaller. `None` without a duration.
pub fn vbr_budget_bytes(item: &QueueItem, target_bps: u64) -> Option<u64> {
    if item.probe.duration_secs <= 0.0 {
        return None;
    }
    let audio_bps: u64 = item
        .probe
        .audio_streams
        .iter()
        .map(|s| s.bitrate_kbps as u64 * 1000)
        .sum();
    Some(((target_bps + audio_bps) as f64 * item.probe.duration_secs / 8.0) as u64)
}

/// Estimate disk-space impact for a single file given its encoding decision.
pub fn estimate_file(item: &QueueItem, decision: &EncodeDecision) -> FileEstimate {
    let source_bytes = item.source_bytes;

    let estimated_output_bytes = match decision {
        EncodeDecision::Copy => {
            // Remux: output ~= source size
            source_bytes
        }
        // Can't estimate without duration: assume the source size.
        EncodeDecision::Vbr { target_bps, .. } => {
            vbr_budget_bytes(item, *target_bps).unwrap_or(source_bytes)
        }
        EncodeDecision::Cqp { .. } | EncodeDecision::Crf { .. } => {
            // Quality-based: output is unpredictable. Use source size as
            // worst case (the post-encode size check remuxes if output
            // exceeds source, so output <= source in the final result).
            source_bytes
        }
    };

    let peak_transient_bytes = source_bytes + estimated_output_bytes;
    let net_with_delete = estimated_output_bytes as i64 - source_bytes as i64;

    FileEstimate {
        source_bytes,
        estimated_output_bytes,
        peak_transient_bytes,
        net_with_delete,
    }
}

/// Estimate total disk-space impact for a batch of files.
pub fn estimate_batch(items: &[&QueueItem], decisions: &[EncodeDecision]) -> BatchEstimate {
    let mut total_output_bytes: u64 = 0;
    let mut peak_additional: u64 = 0;
    let mut peak_additional_delete: u64 = 0;
    let mut net_delete: i64 = 0;
    let mut net_no_delete: i64 = 0;

    for (item, decision) in items.iter().zip(decisions.iter()) {
        let est = estimate_file(item, decision);

        total_output_bytes += est.estimated_output_bytes;

        // Without --delete-source, every output file is additional space
        peak_additional += est.estimated_output_bytes;
        net_no_delete += est.estimated_output_bytes as i64;

        // With --delete-source, the peak transient is one file's worth
        // (source + output coexist briefly), but after deletion only the
        // output remains. The worst case is the single largest transient.
        if est.peak_transient_bytes > peak_additional_delete {
            peak_additional_delete = est.peak_transient_bytes;
        }
        net_delete += est.net_with_delete;
    }

    BatchEstimate {
        total_output_bytes,
        peak_additional_bytes: peak_additional,
        peak_additional_bytes_with_delete: peak_additional_delete,
        net_change_with_delete: net_delete,
        net_change_without_delete: net_no_delete,
    }
}

/// Query free space on the partition containing the given path.
/// Returns (total_bytes, free_bytes) or None if the query fails.
pub fn partition_free_space(path: &Path) -> Option<(u64, u64)> {
    // Ensure the path exists (or use its parent) for the query
    let query_path = if path.exists() {
        path.to_path_buf()
    } else if let Some(parent) = path.parent() {
        if parent.exists() {
            parent.to_path_buf()
        } else {
            return None;
        }
    } else {
        return None;
    };

    #[cfg(unix)]
    {
        partition_free_space_unix(&query_path)
    }

    #[cfg(windows)]
    {
        partition_free_space_windows(&query_path)
    }

    #[cfg(not(any(unix, windows)))]
    {
        let _ = query_path;
        None
    }
}

// Linux x86_64: all statvfs fields are `unsigned long` (u64).
#[cfg(target_os = "linux")]
fn partition_free_space_unix(path: &Path) -> Option<(u64, u64)> {
    use std::ffi::CString;
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;

    extern "C" {
        fn statvfs(path: *const std::ffi::c_char, buf: *mut Statvfs) -> std::ffi::c_int;
    }

    #[repr(C)]
    struct Statvfs {
        f_bsize: u64,  // unsigned long
        f_frsize: u64, // unsigned long
        f_blocks: u64, // fsblkcnt_t = unsigned long on Linux x86_64
        f_bfree: u64,  // fsblkcnt_t
        f_bavail: u64, // fsblkcnt_t
        _rest: [u8; 256],
    }

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut buf = MaybeUninit::<Statvfs>::zeroed();

    // Safety: `statvfs` is a well-defined POSIX syscall. We pass a valid
    // NUL-terminated path and a properly-aligned buffer.
    let ret = unsafe { statvfs(c_path.as_ptr(), buf.as_mut_ptr()) };
    if ret != 0 {
        return None;
    }

    let stat = unsafe { buf.assume_init() };
    let block_size = if stat.f_frsize > 0 {
        stat.f_frsize
    } else {
        stat.f_bsize
    };
    let total = stat.f_blocks * block_size;
    let avail = stat.f_bavail * block_size;

    Some((total, avail))
}

// macOS: f_bsize/f_frsize are c_ulong (u64 on 64-bit), but
// f_blocks/f_bfree/f_bavail are fsblkcnt_t = c_uint (u32).
#[cfg(target_os = "macos")]
fn partition_free_space_unix(path: &Path) -> Option<(u64, u64)> {
    use std::ffi::CString;
    use std::mem::MaybeUninit;
    use std::os::unix::ffi::OsStrExt;

    extern "C" {
        fn statvfs(path: *const std::ffi::c_char, buf: *mut Statvfs) -> std::ffi::c_int;
    }

    // macOS statvfs layout (from <sys/statvfs.h>):
    //   unsigned long  f_bsize
    //   unsigned long  f_frsize
    //   fsblkcnt_t     f_blocks   (unsigned int on macOS)
    //   fsblkcnt_t     f_bfree    (unsigned int)
    //   fsblkcnt_t     f_bavail   (unsigned int)
    #[repr(C)]
    struct Statvfs {
        f_bsize: std::ffi::c_ulong, // 64-bit on 64-bit macOS
        f_frsize: std::ffi::c_ulong,
        f_blocks: u32, // fsblkcnt_t = unsigned int
        f_bfree: u32,
        f_bavail: u32,
        _rest: [u8; 256],
    }

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut buf = MaybeUninit::<Statvfs>::zeroed();

    // Safety: `statvfs` is a well-defined POSIX syscall. We pass a valid
    // NUL-terminated path and a properly-aligned buffer.
    let ret = unsafe { statvfs(c_path.as_ptr(), buf.as_mut_ptr()) };
    if ret != 0 {
        return None;
    }

    let stat = unsafe { buf.assume_init() };
    let block_size = if stat.f_frsize > 0 {
        stat.f_frsize as u64
    } else {
        stat.f_bsize as u64
    };
    let total = stat.f_blocks as u64 * block_size;
    let avail = stat.f_bavail as u64 * block_size;

    Some((total, avail))
}

#[cfg(windows)]
fn partition_free_space_windows(path: &Path) -> Option<(u64, u64)> {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    let wide_path: Vec<u16> = OsStr::new(path)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect();

    let mut free_bytes_available: u64 = 0;
    let mut total_bytes: u64 = 0;
    let mut total_free_bytes: u64 = 0;

    #[link(name = "kernel32")]
    extern "system" {
        fn GetDiskFreeSpaceExW(
            lpDirectoryName: *const u16,
            lpFreeBytesAvailableToCaller: *mut u64,
            lpTotalNumberOfBytes: *mut u64,
            lpTotalNumberOfFreeBytes: *mut u64,
        ) -> i32;
    }

    // Safety: GetDiskFreeSpaceExW is a well-defined Windows API call.
    let success = unsafe {
        GetDiskFreeSpaceExW(
            wide_path.as_ptr(),
            &mut free_bytes_available,
            &mut total_bytes,
            &mut total_free_bytes,
        )
    };

    if success != 0 {
        Some((total_bytes, free_bytes_available))
    } else {
        None
    }
}

/// `partition_free_space` for a folder that may not be created yet: it is on
/// the drive of its nearest existing parent (the current folder for a relative
/// path with none).
pub fn staging_free_space(dir: &Path) -> Option<(u64, u64)> {
    let existing = dir.ancestors().find(|p| p.exists());
    partition_free_space(existing.unwrap_or(Path::new(".")))
}

/// Format a byte count as a human-readable string (e.g. "23.4GB").
pub fn format_bytes(bytes: u64) -> String {
    const GB: f64 = 1_000_000_000.0;
    const MB: f64 = 1_000_000.0;
    let b = bytes as f64;
    if b >= GB {
        format!("{:.1}GB", b / GB)
    } else {
        format!("{:.1}MB", b / MB)
    }
}

// ── Runtime disk monitoring ────────────────────────────────────

/// Runtime disk monitor for the encoding loop. Checks partition usage
/// between files and pauses when the limit is exceeded.
pub struct DiskMonitor {
    output_path: PathBuf,
    staging_path: Option<PathBuf>,
    limit_pct: u8,
    resume_bytes: u64,
    baseline_free: u64,
}

impl DiskMonitor {
    /// Create a new disk monitor. Records the current free space as the
    /// baseline for the resume threshold.
    ///
    /// Returns `None` if disk-aware mode is off (disk_limit is "off").
    pub fn new(
        disk_limit: &str,
        disk_resume: Option<u8>,
        output_path: &Path,
        staging_path: Option<&Path>,
    ) -> Option<Self> {
        if disk_limit == "off" || disk_limit.is_empty() {
            return None;
        }

        let limit_pct: u8 = match disk_limit.parse() {
            Ok(v) if (50..=99).contains(&v) => v,
            _ => {
                eprintln!("WARNING: Invalid --disk-limit '{}', ignoring", disk_limit);
                return None;
            }
        };

        let (total, free) = partition_free_space(output_path)?;

        let resume_bytes = if let Some(pct) = disk_resume {
            // Resume when free space reaches this percentage of total
            (total as f64 * (pct as f64 / 100.0)) as u64
        } else {
            // Default: resume when free space returns to baseline
            free
        };

        Some(Self {
            output_path: output_path.to_path_buf(),
            staging_path: staging_path.map(|p| p.to_path_buf()),
            limit_pct,
            resume_bytes,
            baseline_free: free,
        })
    }

    /// Create a DiskMonitor with explicit baseline values (for testing).
    pub fn new_with_baseline(
        limit_pct: u8,
        output_path: PathBuf,
        staging_path: Option<PathBuf>,
        baseline_total: u64,
        baseline_free: u64,
        disk_resume: Option<u8>,
    ) -> Self {
        let resume_bytes = if let Some(pct) = disk_resume {
            (baseline_total as f64 * (pct as f64 / 100.0)) as u64
        } else {
            baseline_free
        };
        Self {
            output_path,
            staging_path,
            limit_pct,
            resume_bytes,
            baseline_free,
        }
    }

    /// Check disk usage and wait if over the limit (#18 - now async).
    /// Returns `true` if encoding should continue, `false` if cancelled
    /// during wait.
    pub async fn check_and_wait(
        &self,
        sink: &dyn crate::events::EventSink,
        batch_control: &dyn crate::events::BatchControl,
    ) -> bool {
        // Check output partition
        if self.is_over_limit(&self.output_path, sink)
            && !self
                .wait_for_space(&self.output_path, sink, batch_control)
                .await
        {
            return false;
        }

        // Check staging partition if different
        if let Some(ref staging) = self.staging_path {
            if self.is_over_limit(staging, sink)
                && !self.wait_for_space(staging, sink, batch_control).await
            {
                return false;
            }
        }

        true
    }

    fn is_over_limit(&self, path: &Path, sink: &dyn crate::events::EventSink) -> bool {
        let (total, free) = match staging_free_space(path) {
            Some(v) => v,
            None => return false,
        };

        if total == 0 {
            return false;
        }

        let used_pct = ((total - free) as f64 / total as f64 * 100.0) as u8;
        if used_pct >= self.limit_pct {
            sink.log(&format!(
                "Disk usage at {}% ({} free). Pausing until free space recovers to {}...",
                used_pct,
                format_bytes(free),
                format_bytes(self.resume_bytes),
            ));
            true
        } else {
            false
        }
    }

    /// Wait for disk space to recover (#18).
    /// Uses `tokio::time::sleep` instead of `std::thread::sleep` to avoid
    /// blocking the async runtime's executor thread.
    async fn wait_for_space(
        &self,
        path: &Path,
        sink: &dyn crate::events::EventSink,
        batch_control: &dyn crate::events::BatchControl,
    ) -> bool {
        loop {
            if batch_control.should_cancel_all() {
                return false;
            }

            tokio::time::sleep(std::time::Duration::from_secs(30)).await;

            if batch_control.should_cancel_all() {
                return false;
            }

            if let Some((_, free)) = staging_free_space(path) {
                if free >= self.resume_bytes {
                    sink.log(&format!(
                        "Disk space recovered ({} free). Resuming...",
                        format_bytes(free),
                    ));
                    return true;
                }
            }
        }
    }

    /// The baseline free space recorded at monitor creation.
    pub fn baseline_free(&self) -> u64 {
        self.baseline_free
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn free_space_of_a_folder_not_yet_created_is_its_drives() {
        let dir = std::env::temp_dir().join("histv-not-made/nested/staging");
        assert!(super::staging_free_space(&dir).is_some());
        assert!(super::staging_free_space(std::path::Path::new("not-made/here")).is_some());
    }

    use super::*;
    use crate::encoder::EncodeDecision;
    use crate::queue::QueueItemStatus;
    use crate::test_helpers::{make_queue_item_sized, synthetic_probe};

    // ── format_bytes ──────────────────────────────────────────────

    #[test]
    fn test_format_bytes_zero() {
        assert_eq!(format_bytes(0), "0.0MB");
    }

    #[test]
    fn test_format_bytes_mb_range() {
        assert_eq!(format_bytes(500_000_000), "500.0MB");
    }

    #[test]
    fn test_format_bytes_gb_range() {
        assert_eq!(format_bytes(2_500_000_000), "2.5GB");
    }

    #[test]
    fn test_format_bytes_exact_gb() {
        assert_eq!(format_bytes(1_000_000_000), "1.0GB");
    }

    #[test]
    fn test_format_bytes_large() {
        let result = format_bytes(u64::MAX);
        assert!(result.contains("GB"));
    }

    // ── estimate_file ─────────────────────────────────────────────

    fn item_with_size(source_bytes: u64, duration_secs: f64) -> QueueItem {
        make_queue_item_sized(
            "/fake/video.mkv",
            QueueItemStatus::Pending,
            synthetic_probe("hevc", 10.0, duration_secs, false),
            source_bytes,
        )
    }

    #[test]
    fn test_estimate_file_copy() {
        let item = item_with_size(1_000_000_000, 3600.0);
        let est = estimate_file(&item, &EncodeDecision::Copy);
        assert_eq!(est.estimated_output_bytes, 1_000_000_000);
        assert_eq!(est.peak_transient_bytes, 2_000_000_000);
    }

    #[test]
    fn test_estimate_file_vbr() {
        let item = item_with_size(2_000_000_000, 3600.0);
        let decision = EncodeDecision::Vbr {
            target_bps: 4_000_000,
            peak_bps: 6_000_000,
        };
        let est = estimate_file(&item, &decision);
        // (4_000_000 + 128_000 audio) * 3600 / 8
        assert_eq!(est.estimated_output_bytes, 1_857_600_000);
    }

    #[test]
    fn test_estimate_file_vbr_counts_audio() {
        let mut item = item_with_size(2_000_000_000, 3600.0);
        item.probe.audio_streams = vec![crate::queue::AudioStreamInfo {
            index: 0,
            codec: "eac3".into(),
            bitrate_kbps: 640,
            channels: 2,
            channel_layout: String::new(),
        }];
        let decision = EncodeDecision::Vbr {
            target_bps: 4_000_000,
            peak_bps: 6_000_000,
        };
        // (4_000_000 + 640_000) * 3600 / 8
        assert_eq!(
            estimate_file(&item, &decision).estimated_output_bytes,
            2_088_000_000
        );
    }

    #[test]
    fn test_estimate_file_cqp() {
        let item = item_with_size(1_000_000_000, 3600.0);
        let decision = EncodeDecision::Cqp { qi: 20, qp: 22 };
        let est = estimate_file(&item, &decision);
        assert_eq!(est.estimated_output_bytes, 1_000_000_000);
    }

    #[test]
    fn test_estimate_file_crf() {
        let item = item_with_size(1_000_000_000, 3600.0);
        let decision = EncodeDecision::Crf {
            crf: 20,
            qi_fallback: 20,
            qp_fallback: 22,
        };
        let est = estimate_file(&item, &decision);
        assert_eq!(est.estimated_output_bytes, 1_000_000_000);
    }

    #[test]
    fn test_estimate_file_vbr_zero_duration() {
        let item = item_with_size(1_500_000_000, 0.0);
        let decision = EncodeDecision::Vbr {
            target_bps: 4_000_000,
            peak_bps: 6_000_000,
        };
        let est = estimate_file(&item, &decision);
        // Can't estimate with zero duration, falls back to source_bytes
        assert_eq!(est.estimated_output_bytes, 1_500_000_000);
    }

    #[test]
    fn test_estimate_file_zero_source() {
        let item = item_with_size(0, 3600.0);
        let est_copy = estimate_file(&item, &EncodeDecision::Copy);
        assert_eq!(est_copy.estimated_output_bytes, 0);
        assert_eq!(est_copy.peak_transient_bytes, 0);
        assert_eq!(est_copy.source_bytes, 0);

        let decision_vbr = EncodeDecision::Vbr {
            target_bps: 4_000_000,
            peak_bps: 6_000_000,
        };
        let est_vbr = estimate_file(&item, &decision_vbr);
        // VBR with duration estimates from bitrate, not source
        // (4_000_000 * 3600) / 8 = 1_800_000_000 - source_bytes is 0 but
        // the bitrate estimate still produces a value
        assert_eq!(est_vbr.source_bytes, 0);
    }

    // ── estimate_batch ────────────────────────────────────────────

    #[test]
    fn test_estimate_batch_single() {
        let item = item_with_size(1_000_000_000, 3600.0);
        let decision = EncodeDecision::Copy;
        let single = estimate_file(&item, &decision);
        let batch = estimate_batch(&[&item], &[decision]);
        assert_eq!(batch.total_output_bytes, single.estimated_output_bytes);
    }

    #[test]
    fn test_estimate_batch_multiple() {
        let item1 = item_with_size(1_000_000_000, 3600.0);
        let item2 = item_with_size(2_000_000_000, 3600.0);
        let d1 = EncodeDecision::Copy;
        let d2 = EncodeDecision::Vbr {
            target_bps: 4_000_000,
            peak_bps: 6_000_000,
        };
        let est1 = estimate_file(&item1, &d1);
        let est2 = estimate_file(&item2, &d2);
        let batch = estimate_batch(&[&item1, &item2], &[d1, d2]);
        assert_eq!(
            batch.total_output_bytes,
            est1.estimated_output_bytes + est2.estimated_output_bytes
        );
    }

    #[test]
    fn test_estimate_batch_empty() {
        let batch = estimate_batch(&[], &[]);
        assert_eq!(batch.total_output_bytes, 0);
        assert_eq!(batch.peak_additional_bytes, 0);
        assert_eq!(batch.peak_additional_bytes_with_delete, 0);
        assert_eq!(batch.net_change_with_delete, 0);
        assert_eq!(batch.net_change_without_delete, 0);
    }

    // ── partition_free_space ──────────────────────────────────────

    #[cfg(target_os = "linux")]
    #[test]
    fn test_partition_free_space_tmp() {
        let result = partition_free_space(Path::new("/tmp"));
        let (total, free) = result.expect("/tmp should be queryable on Linux");
        assert!(total > 0, "total should be > 0");
        assert!(free <= total, "free should be <= total");
    }

    #[test]
    fn test_partition_free_space_nonexistent() {
        let result = partition_free_space(Path::new("/nonexistent/path/xyz"));
        assert!(result.is_none());
    }

    // ── DiskMonitor::new / new_with_baseline ─────────────────────

    #[test]
    fn test_disk_monitor_off() {
        assert!(DiskMonitor::new("off", None, Path::new("/tmp"), None).is_none());
    }

    #[test]
    fn test_disk_monitor_empty() {
        assert!(DiskMonitor::new("", None, Path::new("/tmp"), None).is_none());
    }

    #[test]
    fn test_disk_monitor_below_min() {
        assert!(DiskMonitor::new("49", None, Path::new("/tmp"), None).is_none());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_disk_monitor_min_valid() {
        assert!(DiskMonitor::new("50", None, Path::new("/tmp"), None).is_some());
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn test_disk_monitor_max_valid() {
        assert!(DiskMonitor::new("99", None, Path::new("/tmp"), None).is_some());
    }

    #[test]
    fn test_disk_monitor_above_max() {
        assert!(DiskMonitor::new("100", None, Path::new("/tmp"), None).is_none());
    }

    #[test]
    fn test_disk_monitor_non_numeric() {
        assert!(DiskMonitor::new("abc", None, Path::new("/tmp"), None).is_none());
    }

    #[test]
    fn test_disk_monitor_baseline_recorded() {
        let monitor = DiskMonitor::new_with_baseline(
            90,
            PathBuf::from("/tmp"),
            None,
            1_000_000_000_000, // 1 TB total
            500_000_000_000,   // 500 GB free
            None,
        );
        assert_eq!(monitor.baseline_free(), 500_000_000_000);
    }
}
