pub mod atoms;
pub mod chapters;
pub mod completeness;
pub mod covers;
pub mod disk_monitor;
#[cfg(feature = "dovi")]
pub mod dovi_pipeline;
pub mod dovi_tools;
pub mod encoder;
pub mod events;
pub mod ffmpeg;
pub mod fidelity;
pub mod gpu;
#[cfg(feature = "dovi")]
pub mod hdr10plus_pipeline;
pub mod hevc_utils;
pub mod local_time;
pub mod losses;
pub mod mkv_tags;
pub mod mp4_entry;
pub mod output_install;
pub mod probe;
pub mod queue;
pub mod remote;
pub mod sidecars;
pub mod staging;
pub mod stall;
pub mod subtitles;
pub mod suspend;
pub mod tags;
pub mod webp_decode;

#[cfg(test)]
pub mod test_helpers;

#[cfg(feature = "custom-protocol")]
mod config;
#[cfg(feature = "custom-protocol")]
mod tauri_batch_control;
#[cfg(feature = "custom-protocol")]
mod tauri_sink;
#[cfg(feature = "custom-protocol")]
mod themes;

use std::sync::atomic::AtomicBool;
#[cfg(feature = "custom-protocol")]
use std::sync::{atomic::Ordering, Arc};
use tokio::sync::{Mutex, RwLock};

pub use encoder::EncoderInfo;
pub use events::{BatchControl, EventSink};
pub use probe::ProbeResult;
pub use queue::{AddResult, BatchState, QueueItem, QueueItemStatus};

#[cfg(feature = "custom-protocol")]
pub use config::AppConfig;
#[cfg(feature = "custom-protocol")]
pub use themes::Theme;

/// Shared application state accessible from all Tauri commands.
pub struct AppState {
    pub queue: RwLock<Vec<QueueItem>>,
    /// Folders added to the queue since it was last empty.
    pub input_folders: RwLock<Vec<std::path::PathBuf>>,
    pub batch: Mutex<BatchState>,
    pub detected_video_encoders: RwLock<Vec<EncoderInfo>>,
    pub detected_audio_encoders: RwLock<Vec<String>>,
    #[cfg(feature = "custom-protocol")]
    pub config: RwLock<AppConfig>,
    pub encoder_detection_done: AtomicBool,
    pub ffmpeg_missing: AtomicBool,
    #[cfg(feature = "custom-protocol")]
    pub themes: RwLock<Vec<Theme>>,
    /// The running batch, to stop it when the app closes.
    #[cfg(feature = "custom-protocol")]
    pub batch_task: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    #[cfg(feature = "custom-protocol")]
    pub post_command: encoder::PostCommand,
}

impl AppState {
    /// Add files and folders to the queue, during a batch too.
    pub async fn add_paths(&self, paths: &[String]) -> AddResult {
        let mut q = self.queue.write().await;
        let mut folders = self.input_folders.write().await;
        queue::record_input_folders(&mut folders, q.is_empty(), paths);
        queue::add_paths_to_queue(&mut q, paths)
    }

    /// `BatchControl::keeps` against the folders added so far.
    pub async fn folder_keeps(&self, path: &std::path::Path) -> bool {
        let folders = self.input_folders.read().await.clone();
        output_install::in_input_folder(path, &folders)
    }

    /// `BatchControl::holds_original` against the queue as it is now, for a
    /// batch that started with the paths in `batch`.
    pub async fn holds_original(
        &self,
        path: &std::path::Path,
        batch: &std::collections::HashSet<String>,
    ) -> bool {
        let originals = queue::originals_outside_batch(&self.queue.read().await, batch);
        originals
            .iter()
            .any(|o| output_install::may_be_same_file(path, o))
    }
}

// ── Tauri commands ──────────────────────────────────────────────
//
// All commands below are GUI-only and gated behind the custom-protocol feature.

#[cfg(feature = "custom-protocol")]
mod gui_commands {
    use super::*;
    use crate::events::IndexMappingSink;
    use tauri::Emitter;

    #[tauri::command]
    pub fn is_flatpak() -> bool {
        std::env::var("FLATPAK_ID").is_ok()
    }

    #[tauri::command]
    pub async fn get_themes(state: tauri::State<'_, Arc<AppState>>) -> Result<Vec<Theme>, String> {
        let t = state.themes.read().await;
        Ok(t.clone())
    }

    #[tauri::command]
    pub async fn load_themes(
        app: tauri::AppHandle,
        state: tauri::State<'_, Arc<AppState>>,
    ) -> Result<Vec<Theme>, String> {
        let loaded = themes::scan_themes_folder(&app);
        let mut t = state.themes.write().await;
        *t = loaded.clone();
        Ok(loaded)
    }

    #[tauri::command]
    pub async fn get_config(state: tauri::State<'_, Arc<AppState>>) -> Result<AppConfig, String> {
        let c = state.config.read().await;
        Ok(c.clone())
    }

    #[tauri::command]
    pub async fn save_config(
        app: tauri::AppHandle,
        state: tauri::State<'_, Arc<AppState>>,
        config: AppConfig,
    ) -> Result<(), String> {
        let mut c = state.config.write().await;
        *c = config.clone();
        config::save_config(&app, &config).map_err(|e| e.to_string())
    }

    /// Called by the frontend once its `log` listener is attached; replays
    /// the lines logged during start-up.
    #[tauri::command]
    pub fn attach_log_listener(
        app: tauri::AppHandle,
        buf: tauri::State<'_, Arc<crate::events::LogBuffer>>,
    ) {
        buf.attach(|m| {
            let _ = app.emit("log", m);
        });
    }

    #[tauri::command]
    pub async fn get_encoder_detection_status(
        state: tauri::State<'_, Arc<AppState>>,
    ) -> Result<bool, String> {
        Ok(state.encoder_detection_done.load(Ordering::Acquire))
    }

    #[tauri::command]
    pub async fn get_ffmpeg_missing_status(
        state: tauri::State<'_, Arc<AppState>>,
    ) -> Result<bool, String> {
        Ok(state.ffmpeg_missing.load(Ordering::Acquire))
    }

    #[tauri::command]
    pub async fn get_detected_encoders(
        state: tauri::State<'_, Arc<AppState>>,
    ) -> Result<(Vec<EncoderInfo>, Vec<String>), String> {
        let ve = state.detected_video_encoders.read().await;
        let ae = state.detected_audio_encoders.read().await;
        Ok((ve.clone(), ae.clone()))
    }

    #[tauri::command]
    pub async fn add_files_to_queue(
        state: tauri::State<'_, Arc<AppState>>,
        paths: Vec<String>,
    ) -> Result<AddResult, String> {
        Ok(state.add_paths(&paths).await)
    }

    #[tauri::command]
    pub async fn remove_queue_items(
        state: tauri::State<'_, Arc<AppState>>,
        mut indices: Vec<usize>,
    ) -> Result<(), String> {
        let mut q = state.queue.write().await;
        queue::remove_items(&mut q, &mut indices);
        Ok(())
    }

    #[tauri::command]
    pub async fn clear_completed(state: tauri::State<'_, Arc<AppState>>) -> Result<(), String> {
        let mut q = state.queue.write().await;
        q.retain(|item| item.status != QueueItemStatus::Done);
        Ok(())
    }

    #[tauri::command]
    pub async fn clear_non_pending(state: tauri::State<'_, Arc<AppState>>) -> Result<(), String> {
        let mut q = state.queue.write().await;
        queue::clear_non_pending(&mut q);
        Ok(())
    }

    #[tauri::command]
    pub async fn clear_all_queue(state: tauri::State<'_, Arc<AppState>>) -> Result<(), String> {
        let mut q = state.queue.write().await;
        q.clear();
        Ok(())
    }

    #[tauri::command]
    pub async fn requeue_items(
        state: tauri::State<'_, Arc<AppState>>,
        indices: Vec<usize>,
    ) -> Result<(), String> {
        let mut q = state.queue.write().await;
        queue::requeue_items(&mut q, &indices);
        Ok(())
    }

    #[tauri::command]
    pub async fn requeue_all(state: tauri::State<'_, Arc<AppState>>) -> Result<(), String> {
        let mut q = state.queue.write().await;
        queue::requeue_all(&mut q);
        Ok(())
    }

    #[tauri::command]
    pub async fn move_queue_item(
        state: tauri::State<'_, Arc<AppState>>,
        from: usize,
        to: usize,
    ) -> Result<(), String> {
        let mut q = state.queue.write().await;
        queue::move_item(&mut q, from, to);
        Ok(())
    }

    #[tauri::command]
    pub async fn reveal_file(path: String) -> Result<(), String> {
        let p = std::path::Path::new(&path);
        if !p.exists() {
            return Err(format!("Path does not exist: {path}"));
        }
        // Reject UNC paths on Windows to prevent NTLM relay attacks.
        #[cfg(target_os = "windows")]
        if path.starts_with("\\\\") {
            return Err("UNC paths are not supported".to_string());
        }
        #[cfg(target_os = "windows")]
        {
            // Use explorer.exe directly with /select, — safe because explorer
            // treats the argument as a file path, not a shell command.
            tokio::process::Command::new("explorer")
                .args(["/select,", &path])
                .spawn()
                .map_err(|e| format!("Could not reveal file: {e}"))?;
        }
        #[cfg(target_os = "macos")]
        {
            tokio::process::Command::new("open")
                .args(["-R", &path])
                .spawn()
                .map_err(|e| format!("Could not reveal file: {e}"))?;
        }
        #[cfg(target_os = "linux")]
        {
            if let Some(parent) = p.parent() {
                tokio::process::Command::new("xdg-open")
                    .arg(parent.to_string_lossy().as_ref())
                    .spawn()
                    .map_err(|e| format!("Could not reveal file: {e}"))?;
            }
        }
        Ok(())
    }

    #[tauri::command]
    pub async fn open_file(path: String) -> Result<(), String> {
        let p = std::path::Path::new(&path);
        if !p.exists() {
            return Err(format!("Path does not exist: {path}"));
        }
        // Reject UNC paths on Windows to prevent NTLM relay attacks.
        #[cfg(target_os = "windows")]
        if path.starts_with("\\\\") {
            return Err("UNC paths are not supported".to_string());
        }
        #[cfg(target_os = "windows")]
        {
            // Use ShellExecuteW semantics via explorer — avoids cmd.exe shell
            // parsing which is vulnerable to argument injection.
            tokio::process::Command::new("explorer")
                .arg(&path)
                .spawn()
                .map_err(|e| format!("Could not open file: {e}"))?;
        }
        #[cfg(target_os = "macos")]
        {
            tokio::process::Command::new("open")
                .arg(&path)
                .spawn()
                .map_err(|e| format!("Could not open file: {e}"))?;
        }
        #[cfg(target_os = "linux")]
        {
            tokio::process::Command::new("xdg-open")
                .arg(&path)
                .spawn()
                .map_err(|e| format!("Could not open file: {e}"))?;
        }
        Ok(())
    }

    #[tauri::command]
    pub async fn get_queue(
        state: tauri::State<'_, Arc<AppState>>,
    ) -> Result<Vec<QueueItem>, String> {
        let q = state.queue.read().await;
        Ok(q.clone())
    }

    #[tauri::command]
    pub async fn probe_file(
        app: tauri::AppHandle,
        state: tauri::State<'_, Arc<AppState>>,
        index: usize,
    ) -> Result<ProbeResult, String> {
        let sink = tauri_sink::TauriSink::new(app.clone());

        // Read the path and mark the row Probing under one lock. The result
        // is stored by path, not by `index`: the user can delete or reorder
        // rows while the probe runs, which would move this row.
        let file_path = {
            let mut q = state.queue.write().await;
            if index >= q.len() {
                return Err("Index out of range".to_string());
            }
            q[index].status = QueueItemStatus::Probing;
            q[index].full_path.clone()
        };
        sink.queue_item_updated(index, "Probing");

        let result = probe::probe_file(&file_path, &sink).await;

        // Show the real bitrate even when the MKV's statistics tags are
        // stale, without writing to the source. Tag repair is an explicit
        // command.
        let repair = match &result {
            Ok(pr) => crate::mkv_tags::estimate_bitrate_after_probe(
                &file_path,
                pr.duration_secs,
                &pr.audio_streams,
            ),
            Err(_) => None,
        };

        // Update the queue item with probe results and capture a snapshot
        // for the delta event (#3c). A row removed in the meantime drops
        // the result.
        let item_snapshot: Option<(usize, queue::QueueItem)> = {
            let mut q = state.queue.write().await;
            queue::apply_probe(&mut q, &file_path, result.as_ref().ok(), repair)
                .map(|i| (i, q[i].clone()))
        };
        if let Some((i, ref item)) = item_snapshot {
            sink.queue_item_probed(i, item);
        }

        result
    }

    /// Repair stale MKV stream statistics tags on queued files.
    /// Probes each file, computes correct values, and patches in-place.
    /// Returns the number of files that were updated.
    #[tauri::command]
    pub async fn repair_tags(
        app: tauri::AppHandle,
        state: tauri::State<'_, Arc<AppState>>,
        indices: Vec<usize>,
    ) -> Result<u32, String> {
        let sink = tauri_sink::TauriSink::new(app.clone());
        let mut repaired: u32 = 0;
        let total = indices.len();

        for (i, &index) in indices.iter().enumerate() {
            let file_path = {
                let q = state.queue.read().await;
                if index >= q.len() {
                    continue;
                }
                q[index].full_path.clone()
            };

            let path = std::path::Path::new(&file_path);
            let fname = path.file_name().unwrap_or_default().to_string_lossy();
            sink.log(&format!("[repair] ({}/{}) {}", i + 1, total, fname));

            match crate::mkv_tags::repair_file_tags(path, false, &sink).await {
                Ok((n, bps)) if n > 0 => {
                    let mbps = bps as f64 / 1_000_000.0;
                    sink.log(&format!(
                        "[repair] Updated {} tag{} (video: {:.2}Mbps)",
                        n,
                        if n == 1 { "" } else { "s" },
                        mbps
                    ));
                    // By path: the row may have moved during the repair.
                    let item_snapshot: Option<(usize, queue::QueueItem)> = {
                        let mut q = state.queue.write().await;
                        queue::apply_bitrate(&mut q, &file_path, bps).map(|i| (i, q[i].clone()))
                    };
                    if let Some((i, ref item)) = item_snapshot {
                        sink.queue_item_probed(i, item);
                    }
                    repaired += 1;
                }
                Ok(_) => {
                    sink.log("[repair] No statistics tags to update");
                }
                Err(e) => {
                    sink.log(&format!("[repair] ERROR: {}", e));
                }
            }
        }

        sink.log(&format!(
            "[repair] Complete: {} of {} file{} updated",
            repaired,
            total,
            if total == 1 { "" } else { "s" }
        ));

        Ok(repaired)
    }

    /// Deep repair: scan every packet to compute exact statistics,
    /// then patch all MKV tags with byte-accurate values.
    /// Returns the number of files updated.
    #[tauri::command]
    pub async fn deep_repair_tags(
        app: tauri::AppHandle,
        state: tauri::State<'_, Arc<AppState>>,
        indices: Vec<usize>,
    ) -> Result<u32, String> {
        let sink = tauri_sink::TauriSink::new(app.clone());
        let mut repaired: u32 = 0;
        let total = indices.len();

        for (i, &index) in indices.iter().enumerate() {
            let file_path = {
                let q = state.queue.read().await;
                if index >= q.len() {
                    continue;
                }
                q[index].full_path.clone()
            };

            let path = std::path::Path::new(&file_path);
            let fname = path.file_name().unwrap_or_default().to_string_lossy();
            sink.log(&format!("[deep-repair] ({}/{}) {}", i + 1, total, fname));

            match crate::mkv_tags::deep_repair(path, false, &sink).await {
                Ok((n, bps)) if n > 0 => {
                    let mbps = bps as f64 / 1_000_000.0;
                    sink.log(&format!(
                        "[deep-repair] Updated {} tag{} (video: {:.2}Mbps)",
                        n,
                        if n == 1 { "" } else { "s" },
                        mbps
                    ));
                    // By path: the row may have moved during the repair.
                    let item_snapshot: Option<(usize, queue::QueueItem)> = {
                        let mut q = state.queue.write().await;
                        queue::apply_bitrate(&mut q, &file_path, bps).map(|i| (i, q[i].clone()))
                    };
                    if let Some((i, ref item)) = item_snapshot {
                        sink.queue_item_probed(i, item);
                    }
                    repaired += 1;
                }
                Ok(_) => {
                    sink.log("[deep-repair] No statistics tags to update");
                }
                Err(e) => {
                    sink.log(&format!("[deep-repair] ERROR: {}", e));
                }
            }
        }

        sink.log(&format!(
            "[deep-repair] Complete: {} of {} file{} updated",
            repaired,
            total,
            if total == 1 { "" } else { "s" }
        ));

        Ok(repaired)
    }

    #[tauri::command]
    pub async fn preflight_check(
        state: tauri::State<'_, Arc<AppState>>,
        settings: encoder::BatchRequest,
    ) -> Result<Vec<encoder::PreflightWarning>, String> {
        let settings = settings.into_batch_settings();
        let q = state.queue.read().await;
        let encoders = state.detected_video_encoders.read().await;
        let out = encoder::OutputRange {
            compat: settings.compatibility_mode,
            preserve_hdr: settings.pix_fmt == "p010le",
        };
        let mut warnings = encoder::preflight_scan(&q, &encoders, out);
        encoder::mark_kept_originals(&mut warnings, &q, out, &settings);
        warnings.extend(encoder::sidecar_preflight(&q, &settings, &encoders));
        Ok(warnings)
    }

    /// For the encoder line: whether `encoder` writes this size itself.
    #[tauri::command]
    pub async fn encoder_writes_size(encoder: String, width: u32, height: u32) -> bool {
        encoder::encoder_writes_size(&encoder, width, height).await
    }

    /// What the pending files would lose that the user can choose about.
    #[tauri::command]
    pub async fn encode_questions(
        app: tauri::AppHandle,
        state: tauri::State<'_, Arc<AppState>>,
        settings: encoder::BatchRequest,
    ) -> Result<fidelity::Questions, String> {
        let settings = settings.into_batch_settings();
        // Copies: probing a slow share must not hold up the queue.
        let queue = state.queue.read().await.clone();
        let detected = state.detected_video_encoders.read().await.clone();
        STOP_READING.store(false, Ordering::SeqCst);
        let sink = tauri_sink::TauriSink::new(app);
        let control = Stoppable(&STOP_READING);
        Ok(fidelity::questions(&queue, &settings, &detected, &control, &sink).await)
    }

    /// Stop the reading `encode_questions` does.
    #[tauri::command]
    pub async fn cancel_questions() -> Result<(), String> {
        STOP_READING.store(true, Ordering::SeqCst);
        Ok(())
    }

    /// Set by the Cancel button while files are read ahead of a batch.
    static STOP_READING: AtomicBool = AtomicBool::new(false);

    /// The reading ahead of a batch, which can only be cancelled.
    struct Stoppable(&'static AtomicBool);

    impl BatchControl for Stoppable {
        fn should_cancel_current(&self) -> bool {
            false
        }
        fn should_cancel_all(&self) -> bool {
            self.0.load(Ordering::SeqCst)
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

    #[tauri::command]
    pub async fn start_batch(
        app: tauri::AppHandle,
        state: tauri::State<'_, Arc<AppState>>,
        settings: encoder::BatchRequest,
    ) -> Result<(), String> {
        let state_arc = state.inner().clone();
        let sink = Arc::new(tauri_sink::TauriSink::new(app.clone()));

        // Extract GUI-only fields before converting to BatchSettings
        let show_toast = settings.show_toast;
        let post_action = settings.post_action.clone();
        let post_countdown = settings.post_countdown;
        let overwrite = settings.overwrite;

        // Convert the validated request into BatchSettings (applies clamping)
        let mut batch_settings = settings.into_batch_settings();

        // Resolve relative output paths (AppImage fix)
        if std::path::Path::new(&batch_settings.output_folder).is_relative() {
            let base = encoder::resolve_base_dir();
            let resolved = base.join(&batch_settings.output_folder);
            sink.log(&format!(
                "[batch] Resolved relative output '{}' to '{}'",
                batch_settings.output_folder,
                resolved.display()
            ));
            batch_settings.output_folder = resolved.to_string_lossy().to_string();
        }

        // Validate output folder (only in folder mode). Shared helper (#4c)
        // covers both create-if-missing and writable-probe.
        if batch_settings.output_mode == "folder" {
            let out_path = std::path::Path::new(&batch_settings.output_folder);
            encoder::validate_output_folder(out_path)?;
        }

        // Reset batch state and set running
        {
            let mut batch = state_arc.batch.lock().await;
            if !state_arc.encoder_detection_done.load(Ordering::Acquire) {
                return Err("Still checking the graphics card. Try again in a moment.".into());
            }
            batch.start(overwrite)?;
        }

        // Clone only the pending items for the encoding loop.
        // Previously the entire queue was cloned; now we build a compact
        // vec of just the pending items plus an index map so the encoder
        // works with local indices 0..N while the sink translates them
        // back to original queue positions for the frontend.
        let (mut pending_items, index_map): (Vec<queue::QueueItem>, Vec<usize>) = {
            let q = state_arc.queue.read().await;
            let mut items = Vec::new();
            let mut map = Vec::new();
            for (i, item) in q.iter().enumerate() {
                if item.status == queue::QueueItemStatus::Pending {
                    items.push(item.clone());
                    map.push(i); // map[local_idx] == original_queue_idx
                }
            }
            (items, map)
        };

        if pending_items.is_empty() {
            let mut b = state_arc.batch.lock().await;
            b.running = false;
            return Err("No pending files".into());
        }

        // Create batch control wrapping the GUI's shared state
        let batch_ctrl = Arc::new(tauri_batch_control::GuiBatchControl::new(
            state_arc.clone(),
            app.clone(),
            pending_items.iter().map(|i| i.full_path.clone()).collect(),
        ));

        // Build wave plan for remote file staging.
        // The planner receives the compact pending_items vec and local
        // indices (0..N). Its output (WaveItem queue_index values) will
        // therefore also be local indices, which is what run_encode_loop
        // expects when iterating over the compact vec.
        let local_indices: Vec<usize> = (0..pending_items.len()).collect();
        let wave_plan = {
            let staging_dir = staging::resolve_staging_dir(None);
            let mut mount_cache = remote::MountCache::new();
            staging::WavePlanner::plan(
                &pending_items,
                &local_indices,
                &mut mount_cache,
                &staging_dir,
                batch_settings.force_local,
                false, // remote_never: GUI always uses auto detection
            )
        };

        // Spawn the encoding loop in the background
        let state_for_task = state_arc.clone();
        let app_for_task = app.clone();
        let detected_encoders_for_task = {
            let ve = state_arc.detected_video_encoders.read().await;
            ve.clone()
        };

        // Wrap the sink so queue_item_updated / queue_item_probed calls
        // translate local (compact) indices back to original queue positions.
        let mapping_sink = Arc::new(IndexMappingSink {
            inner: sink.clone() as Arc<dyn EventSink>,
            index_map: index_map.clone(),
        });

        let task = tokio::spawn(async move {
            // A panic must not leave the app unable to start a batch again.
            let _release = queue::ReleaseOnPanic {
                owner: state_for_task.clone(),
                batch: |s: &AppState| &s.batch,
                then: || {
                    mapping_sink.batch_finished(0, 0, 0, "");
                    let _ = app_for_task.emit("queue-sync-complete", true);
                },
            };
            let (done, failed, skipped, was_stopped) = encoder::run_encode_loop(
                mapping_sink.as_ref(),
                batch_ctrl.as_ref(),
                &mut pending_items,
                &batch_settings,
                &detected_encoders_for_task,
                Some(wave_plan),
                None, // GUI does not use disk monitoring
            )
            .await;

            // Sync statuses from the compact pending_items vec back to
            // the shared queue using the index map.
            {
                let mut q = state_for_task.queue.write().await;
                for (local_idx, item) in pending_items.iter().enumerate() {
                    if let Some(&orig_idx) = index_map.get(local_idx) {
                        if orig_idx < q.len() {
                            q[orig_idx].status = item.status.clone();
                        }
                    }
                }
            }
            // Read before `running` is released: the next batch resets it.
            let stopped = was_stopped || batch_ctrl.should_cancel_all();
            // Released before the event that makes the frontend start a batch
            // for files added during this one.
            state_for_task.batch.lock().await.running = false;
            // The payload tells the frontend the batch was cancelled or
            // stopped by an encoder failure, so it must not auto-continue.
            let _ = app_for_task.emit("queue-sync-complete", was_stopped);

            // GUI-specific post-batch actions
            if show_toast {
                // Use the inner sink for toast/post-batch (no index translation needed)
                mapping_sink.toast(&format!(
                    "Done: {}  Failed: {}  Skipped: {}",
                    done, failed, skipped
                ));
            }

            // A cancelled or stopped batch did not finish: no shutdown/sleep.
            if encoder::post_batch_wanted(&post_action, stopped) {
                mapping_sink.post_batch(&post_action, post_countdown);
            }
        });
        if let Ok(mut slot) = state_arc.batch_task.lock() {
            *slot = Some(task);
        }

        Ok(())
    }

    #[tauri::command]
    pub async fn cancel_current(state: tauri::State<'_, Arc<AppState>>) -> Result<(), String> {
        let mut b = state.batch.lock().await;
        b.cancel_current = true;
        Ok(())
    }

    #[tauri::command]
    pub async fn cancel_all(state: tauri::State<'_, Arc<AppState>>) -> Result<(), String> {
        let mut b = state.batch.lock().await;
        b.cancel_all = true;
        Ok(())
    }

    #[tauri::command]
    pub async fn toggle_pause(state: tauri::State<'_, Arc<AppState>>) -> Result<bool, String> {
        let mut b = state.batch.lock().await;
        b.paused = !b.paused;
        Ok(b.paused)
    }

    /// The "Delete source" box, so that unticking it mid-batch counts.
    #[tauri::command]
    pub async fn set_delete_source(
        state: tauri::State<'_, Arc<AppState>>,
        enabled: bool,
    ) -> Result<(), String> {
        let mut b = state.batch.lock().await;
        b.delete_source_unticked = !enabled;
        Ok(())
    }

    #[tauri::command]
    pub async fn is_batch_running(state: tauri::State<'_, Arc<AppState>>) -> Result<bool, String> {
        let b = state.batch.lock().await;
        Ok(b.running)
    }

    #[tauri::command]
    pub async fn respond_overwrite(
        state: tauri::State<'_, Arc<AppState>>,
        response: String,
    ) -> Result<(), String> {
        let mut b = state.batch.lock().await;
        b.overwrite_response = Some(response);
        Ok(())
    }

    #[tauri::command]
    pub async fn respond_fallback(
        state: tauri::State<'_, Arc<AppState>>,
        response: String,
    ) -> Result<(), String> {
        let mut b = state.batch.lock().await;
        b.fallback_response = Some(response);
        Ok(())
    }

    #[tauri::command]
    pub async fn execute_post_batch_action(action: String) -> Result<(), String> {
        encoder::execute_post_action(&action).await
    }

    #[tauri::command]
    pub async fn run_custom_command(
        app: tauri::AppHandle,
        state: tauri::State<'_, Arc<AppState>>,
        command: String,
    ) -> Result<(), String> {
        let sink = tauri_sink::TauriSink::new(app);
        state.post_command.run(&command, &sink).await;
        Ok(())
    }

    #[tauri::command]
    pub async fn cancel_custom_command(
        state: tauri::State<'_, Arc<AppState>>,
    ) -> Result<(), String> {
        state.post_command.cancel();
        Ok(())
    }

    #[tauri::command]
    pub async fn check_ffmpeg_available() -> Result<bool, String> {
        Ok(ffmpeg::is_available().await)
    }

    /// Why the chosen card was not used by the last detection.
    static DEVICE_NOTE: std::sync::Mutex<Option<&'static str>> = std::sync::Mutex::new(None);
    /// Which detection is the newest, so that only it reports.
    pub static DETECTIONS: Detections = Detections(std::sync::Mutex::new(0));
    static DETECTING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Tickets for detections. Starting one and reporting one take the same
    /// lock, so an older detection cannot report after a newer one started.
    pub struct Detections(std::sync::Mutex<u64>);

    impl Detections {
        fn latest(&self) -> std::sync::MutexGuard<'_, u64> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
        }

        /// Clear `done` and take the ticket to run with.
        pub fn begin(&self, done: &AtomicBool) -> u64 {
            let mut latest = self.latest();
            done.store(false, Ordering::Release);
            *latest += 1;
            *latest
        }

        fn is_stale(&self, ticket: u64) -> bool {
            *self.latest() != ticket
        }

        /// Set `done`, unless a newer detection has started.
        fn finish(&self, ticket: u64, done: &AtomicBool) -> bool {
            let latest = self.latest();
            if *latest == ticket {
                done.store(true, Ordering::Release);
            }
            *latest == ticket
        }
    }

    /// Detect the encoders for the configured card, then tell the window.
    /// `ticket` is from `DETECTIONS.begin`, taken when the need arose.
    pub async fn run_detection(app: tauri::AppHandle, state: Arc<AppState>, ticket: u64) {
        let sink = tauri_sink::TauriSink::new(app.clone());
        let _one_at_a_time = DETECTING.lock().await;
        if DETECTIONS.is_stale(ticket) {
            return;
        }
        let options = encoder::DetectOptions {
            device: Some(state.config.read().await.gpu_device.clone()),
            speed_test: true,
            cache: gpu::default_cache_path(),
        };
        let found = encoder::detect_encoders_with(&sink, &options).await;
        let note = found.device_problem.map(|p| p.message());
        if let Some(note) = note {
            sink.log(&format!("[detect] {note}"));
        }
        *DEVICE_NOTE
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = note;
        *state.detected_video_encoders.write().await = found.video;
        *state.detected_audio_encoders.write().await = found.audio;
        // A newer choice of card is waiting: it reports instead.
        if DETECTIONS.finish(ticket, &state.encoder_detection_done) {
            let _ = app.emit("encoder-detection-done", ());
        }
    }

    #[derive(serde::Serialize)]
    pub struct GpuDevices {
        devices: Vec<gpu::Card>,
        note: Option<&'static str>,
    }

    #[tauri::command]
    pub fn get_gpu_devices() -> GpuDevices {
        GpuDevices {
            devices: encoder::graphics_cards(),
            note: *DEVICE_NOTE
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        }
    }

    /// Encode on `device` (empty: automatic) and detect the encoders again.
    #[tauri::command]
    pub async fn set_gpu_device(
        app: tauri::AppHandle,
        state: tauri::State<'_, Arc<AppState>>,
        device: String,
    ) -> Result<bool, String> {
        let ticket = {
            // Held so that no batch starts between the two.
            let batch = state.batch.lock().await;
            if batch.running {
                return Err("The graphics card cannot change while files are encoding.".into());
            }
            DETECTIONS.begin(&state.encoder_detection_done)
        };
        state.config.write().await.gpu_device = device;
        let detect = !state.ffmpeg_missing.load(Ordering::Acquire);
        if detect {
            tauri::async_runtime::spawn(run_detection(app, state.inner().clone(), ticket));
        }
        Ok(detect)
    }

    #[tauri::command]
    pub fn get_ffmpeg_dir() -> Result<String, String> {
        ffmpeg::exe_dir()
            .map(|d| d.to_string_lossy().to_string())
            .ok_or_else(|| "Could not determine executable directory".to_string())
    }

    #[cfg(feature = "downloader")]
    #[tauri::command]
    pub async fn download_ffmpeg(
        app: tauri::AppHandle,
        state: tauri::State<'_, Arc<AppState>>,
    ) -> Result<(), String> {
        use tauri::Manager;

        let sink = tauri_sink::TauriSink::new(app.clone());

        let target_dir = ffmpeg::app_data_bin_dir()
            .ok_or_else(|| "Could not determine app data directory".to_string())?;

        // Create the directory if it doesn't exist
        std::fs::create_dir_all(&target_dir)
            .map_err(|e| format!("Could not create directory {}: {e}", target_dir.display()))?;

        ffmpeg::download_to_dir(&target_dir, &sink).await?;

        // Re-resolve binary paths now that ffmpeg is in app-data
        let resource_dir = app.path().resource_dir().ok();
        ffmpeg::reinit(resource_dir.as_deref(), &sink);

        // Re-run encoder detection now that ffmpeg is available
        sink.log("[detect] ffmpeg downloaded, re-running encoder detection...");
        state.ffmpeg_missing.store(false, Ordering::Release);
        let ticket = DETECTIONS.begin(&state.encoder_detection_done);
        run_detection(app, state.inner().clone(), ticket).await;
        Ok(())
    }

    #[cfg(not(feature = "downloader"))]
    #[tauri::command]
    pub async fn download_ffmpeg(
        _app: tauri::AppHandle,
        _state: tauri::State<'_, Arc<AppState>>,
    ) -> Result<(), String> {
        Err("Download feature not available in this build.".to_string())
    }

    #[cfg(feature = "downloader")]
    #[tauri::command]
    pub async fn download_mp4box(app: tauri::AppHandle) -> Result<(), String> {
        use tauri::Manager;
        let sink = tauri_sink::TauriSink::new(app.clone());
        dovi_tools::download_mp4box(&sink).await?;

        // Re-resolve MP4Box path now that it's installed
        let resource_dir = app.path().resource_dir().ok();
        dovi_tools::reinit(resource_dir.as_deref(), &sink);

        // Restore encoder summary in case it was overwritten by any
        // download-progress events that leaked into the wrong UI element.
        let _ = app.emit("encoder-detection-done", ());
        Ok(())
    }

    #[cfg(not(feature = "downloader"))]
    #[tauri::command]
    pub async fn download_mp4box(_app: tauri::AppHandle) -> Result<(), String> {
        Err("Download feature not available in this build.".to_string())
    }

    #[cfg(test)]
    mod detection_tests {
        use super::*;

        #[test]
        fn a_detection_overtaken_by_a_card_change_does_not_report() {
            let (detections, done) = (Detections(Default::default()), AtomicBool::new(false));
            let older = detections.begin(&done);
            // The card changes; the newer detection has yet to run.
            let newer = detections.begin(&done);
            assert!(!detections.finish(older, &done));
            assert!(!done.load(Ordering::Acquire));
            assert!(detections.finish(newer, &done));
            assert!(done.load(Ordering::Acquire));
        }
    }
}

// ── App entry ───────────────────────────────────────────────────

/// GTK 3 reports `g_get_prgname()` to Wayland compositors as the window's
/// app id, and tao does not set it, so the id is the executable name
/// (`histv`). The Flatpak's desktop entry is named and keyed
/// `com.histv.encoder`, so inside the Flatpak the program name is set to that
/// identifier. Elsewhere it is left alone: the AppImage's desktop entry
/// declares `StartupWMClass=histv`. Must run before GTK initialises.
#[cfg(all(target_os = "linux", feature = "custom-protocol"))]
fn set_gtk_program_name(flatpak_id: Option<&str>, identifier: &str) {
    if flatpak_id == Some(identifier) {
        glib::set_prgname(Some(identifier));
    }
}

#[cfg(feature = "custom-protocol")]
#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    use gui_commands::*;
    use tauri::{Emitter, Manager};

    let context = tauri::generate_context!();
    #[cfg(target_os = "linux")]
    set_gtk_program_name(
        std::env::var("FLATPAK_ID").ok().as_deref(),
        &context.config().identifier,
    );

    let app_state = Arc::new(AppState {
        queue: RwLock::new(Vec::new()),
        input_folders: RwLock::new(Vec::new()),
        batch: Mutex::new(BatchState::default()),
        detected_video_encoders: RwLock::new(Vec::new()),
        detected_audio_encoders: RwLock::new(Vec::new()),
        config: RwLock::new(AppConfig::default()),
        encoder_detection_done: AtomicBool::new(false),
        ffmpeg_missing: AtomicBool::new(false),
        themes: RwLock::new(Vec::new()),
        batch_task: std::sync::Mutex::new(None),
        post_command: Default::default(),
    });
    let state_for_exit = app_state.clone();

    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_clipboard_manager::init())
        .manage(app_state.clone())
        .manage(Arc::new(events::LogBuffer::new()))
        .invoke_handler(tauri::generate_handler![
            encoder_writes_size,
            is_flatpak,
            get_themes,
            load_themes,
            get_config,
            save_config,
            attach_log_listener,
            get_encoder_detection_status,
            get_ffmpeg_missing_status,
            get_detected_encoders,
            get_gpu_devices,
            set_gpu_device,
            add_files_to_queue,
            remove_queue_items,
            clear_completed,
            clear_non_pending,
            clear_all_queue,
            requeue_items,
            requeue_all,
            move_queue_item,
            get_queue,
            probe_file,
            repair_tags,
            deep_repair_tags,
            preflight_check,
            encode_questions,
            cancel_questions,
            start_batch,
            cancel_current,
            cancel_all,
            toggle_pause,
            set_delete_source,
            is_batch_running,
            respond_overwrite,
            respond_fallback,
            execute_post_batch_action,
            run_custom_command,
            cancel_custom_command,
            check_ffmpeg_available,
            get_ffmpeg_dir,
            download_ffmpeg,
            download_mp4box,
            reveal_file,
            open_file,
        ])
        .setup(move |app| {
            let sink = tauri_sink::TauriSink::new(app.handle().clone());

            // Resolve ffmpeg/ffprobe binary paths (sidecar or PATH)
            let resource_dir = app.path().resource_dir().ok();
            ffmpeg::init(resource_dir.as_deref(), None, &sink);

            // Resolve DV tool paths (MP4Box)
            dovi_tools::init(resource_dir.as_deref(), &sink);

            // Load config
            let loaded_config = config::load_config(app.handle());
            let themes_loaded = themes::scan_themes_folder(app.handle());

            let state = app_state.clone();
            let app_handle = app.handle().clone();

            // Set config and themes synchronously via blocking
            tauri::async_runtime::block_on(async {
                {
                    let mut c = state.config.write().await;
                    *c = loaded_config;
                }
                {
                    let mut t = state.themes.write().await;
                    *t = themes_loaded;
                }
            });

            // Spawn background encoder detection (with ffmpeg availability check)
            let state_for_detect = app_state.clone();
            let handle_for_detect = app_handle.clone();
            tauri::async_runtime::spawn(async move {
                let detect_sink = tauri_sink::TauriSink::new(handle_for_detect.clone());

                // Check if ffmpeg is reachable first
                if !ffmpeg::is_available().await {
                    state_for_detect
                        .ffmpeg_missing
                        .store(true, Ordering::Relaxed);
                    let _ = handle_for_detect.emit("ffmpeg-missing", ());
                    detect_sink.log(
                        "[detect] ffmpeg not found - waiting for user to install or download it",
                    );
                    return;
                }

                let ticket = DETECTIONS.begin(&state_for_detect.encoder_detection_done);
                run_detection(handle_for_detect, state_for_detect, ticket).await;
            });

            Ok(())
        })
        .build(context)
        .expect("error while running tauri application")
        .run(move |_, event| {
            // Closing the window or quitting must not leave ffmpeg, or the
            // user's post-batch command, running.
            if let tauri::RunEvent::Exit = event {
                stop_running_batch(&state_for_exit);
                tauri::async_runtime::block_on(async {
                    let _ = tokio::time::timeout(
                        std::time::Duration::from_secs(5),
                        state_for_exit.post_command.stop(),
                    )
                    .await;
                });
            }
        });
}

// Note: Window close confirmation during a batch (§16.4) is handled in the
// frontend via the beforeunload event combined with checking is_batch_running.
// Tauri v2's on_window_event with CloseRequested can be added here if the
// frontend approach proves insufficient on a particular platform.

#[cfg(feature = "custom-protocol")]
fn stop_running_batch(state: &AppState) {
    let Some(task) = state.batch_task.lock().ok().and_then(|mut t| t.take()) else {
        return;
    };
    tauri::async_runtime::block_on(async {
        // Releases a batch waiting on an overwrite or fallback prompt.
        state.batch.lock().await.cancel_all = true;
        // A step that cannot be interrupted must not keep the app open.
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(30),
            encoder::stop_batch(task),
        )
        .await;
    });
}

#[cfg(test)]
mod desktop_identity_tests {
    /// The reverse-DNS id every packaging format and the running window must
    /// agree on.
    fn config_identifier() -> String {
        let conf: serde_json::Value =
            serde_json::from_str(include_str!("../tauri.conf.json")).unwrap();
        conf["identifier"].as_str().unwrap().to_string()
    }

    #[test]
    fn packaging_files_use_the_config_identifier() {
        let id = config_identifier();
        let desktop = include_str!("../../com.histv.encoder.desktop");
        assert!(desktop.contains(&format!("\nStartupWMClass={id}\n")));
        assert!(desktop.contains(&format!("\nIcon={id}\n")));
        let metainfo = include_str!("../../com.histv.encoder.metainfo.xml");
        assert!(metainfo.contains(&format!("<id>{id}</id>")));
        let flatpak = include_str!("../../com.histv.encoder.yml");
        assert!(flatpak.starts_with(&format!("id: {id}\n")));
    }

    #[cfg(all(target_os = "linux", feature = "custom-protocol"))]
    #[test]
    fn flatpak_gets_the_identifier_as_wayland_app_id_and_others_are_left_alone() {
        // GTK 3 reports g_get_prgname() to the compositor as the app id.
        let id = config_identifier();
        glib::set_prgname(Some("histv"));

        // AppImage, a terminal run, or a Flatpak with another id: unchanged.
        super::set_gtk_program_name(None, &id);
        assert_eq!(glib::prgname().as_deref(), Some("histv"));
        super::set_gtk_program_name(Some("org.example.other"), &id);
        assert_eq!(glib::prgname().as_deref(), Some("histv"));

        super::set_gtk_program_name(Some(&id), &id);
        assert_eq!(glib::prgname().as_deref(), Some(id.as_str()));
    }
}

#[cfg(all(test, feature = "custom-protocol"))]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[tokio::test]
    async fn files_and_folders_added_during_a_batch_are_protected() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let text = |p: &std::path::Path| p.to_string_lossy().into_owned();
        let (first, later) = (dir.path().join("a.mkv"), out.join("b.mkv"));
        std::fs::write(&first, b"a").unwrap();
        std::fs::write(&later, b"b").unwrap();
        let state = AppState {
            queue: RwLock::new(Vec::new()),
            input_folders: RwLock::new(Vec::new()),
            batch: Mutex::new(BatchState::default()),
            detected_video_encoders: RwLock::new(Vec::new()),
            detected_audio_encoders: RwLock::new(Vec::new()),
            config: RwLock::new(AppConfig::default()),
            encoder_detection_done: AtomicBool::new(false),
            ffmpeg_missing: AtomicBool::new(false),
            themes: RwLock::new(Vec::new()),
            batch_task: std::sync::Mutex::new(None),
            post_command: Default::default(),
        };
        state.add_paths(&[text(&first)]).await;
        let batch = HashSet::from([text(&first)]);
        assert!(!state.holds_original(&first, &batch).await);
        assert!(!state.holds_original(&later, &batch).await);
        assert!(!state.folder_keeps(&later).await);

        state.add_paths(&[text(&later)]).await;
        assert!(state.holds_original(&later, &batch).await);

        state.add_paths(&[text(&out)]).await;
        assert!(state.folder_keeps(&later).await);
    }
}
