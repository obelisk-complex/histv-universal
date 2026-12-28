//! CLI entry point for histv-cli.
//!
//! Parses arguments, resolves ffmpeg, detects encoders, collects files,
//! probes them, and either prints a dry-run plan or encodes them.
//!
//! `main()` is the thin orchestrator; heavy lifting is delegated to:
//!  - `collect_and_probe_files` — glob/walk + parallel ffprobe + MKV tag repair
//!  - `print_dry_run_plan`      — decision table, DV/HDR10+ warnings, disk est.
//!  - `run_batch`               — wave-based staging, encode loop, exit code

mod batch_control;
mod cli;
mod cli_sink;
mod cli_term;

use clap::Parser;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::Semaphore;

use histv_lib::encoder::{self, EncodeDecision, EncoderInfo};
use histv_lib::events::EventSink;
use histv_lib::queue::{self, QueueItem, QueueItemStatus};

fn main() {
    let mut args = cli::CliArgs::parse();
    let is_tty = std::io::IsTerminal::is_terminal(&std::io::stderr());

    // Handle --export-job: write job file and exit
    if let Some(ref path) = args.export_job {
        match cli::export_job_file(&args, path) {
            Ok(()) => {
                eprintln!("Job file written to {}", path.display());
                std::process::exit(0);
            }
            Err(e) => {
                eprintln!("ERROR: {e}");
                std::process::exit(4);
            }
        }
    }

    // Load job file if specified (merges into args)
    if let Some(ref job_path) = args.job {
        match cli::load_job_file(job_path) {
            Ok(job) => {
                merge_job_into_args(&mut args, &job);
            }
            Err(e) => {
                eprintln!("ERROR: {e}");
                std::process::exit(4);
            }
        }
    }

    args.output = histv_lib::ffmpeg::file_arg(&args.output);

    if args.list_devices {
        for card in encoder::graphics_cards() {
            println!("{}  {}  {}", card.id, card.node, card.name);
        }
        std::process::exit(0);
    }
    if args.device.is_some() && !cfg!(target_os = "linux") {
        eprintln!("ERROR: --device works on Linux only.");
        std::process::exit(4);
    }

    // Create the CLI event sink (Arc-wrapped for sharing across probe tasks)
    let sink = Arc::new(cli_sink::CliSink::new(args.log_level.clone()));

    // Resolve ffmpeg/ffprobe binary paths (no resource dir for CLI)
    histv_lib::ffmpeg::init(None, None, &*sink);
    #[cfg(feature = "dovi")]
    histv_lib::dovi_tools::init(None, &*sink);

    // Check ffmpeg availability
    let rt = tokio::runtime::Runtime::new().expect("Could not create tokio runtime");

    if !rt.block_on(histv_lib::ffmpeg::is_available()) {
        eprintln!("ERROR: ffmpeg not found. Install ffmpeg and ensure it is on your PATH.");
        std::process::exit(4);
    }

    // Run encoder detection
    let options = encoder::DetectOptions {
        device: args.device.clone(),
        speed_test: true,
        cache: histv_lib::gpu::default_cache_path(),
    };
    let found = rt.block_on(encoder::detect_encoders_with(&*sink, &options));
    let video_encoders = found.video;
    // A card named on the command line is used or nothing is: a script must
    // not end up on another card unnoticed. Tag repair encodes nothing.
    if !(args.repair_tags || args.deep_repair) {
        if let Some(error) = device_error(&args, found.device_problem.as_ref(), &video_encoders) {
            eprintln!("ERROR: {error}");
            std::process::exit(4);
        }
    }

    // Resolve which video encoder to use
    let video_encoder = resolve_encoder(&args, &video_encoders);
    let is_hw_encoder = video_encoders
        .iter()
        .find(|e| e.name == video_encoder)
        .map(|e| e.is_hardware)
        .unwrap_or(false);

    // ── File collection + probing ─────────────────────────────
    let mut queue_items = collect_and_probe_files(&args, &rt, &sink, is_tty);

    // ── Repair tags mode (early exit) ─────────────────────────
    if args.repair_tags || args.deep_repair {
        run_repair_tags(&args, &rt, &queue_items, &sink, is_tty);
        std::process::exit(0);
    }

    // ── Dry-run plan display ──────────────────────────────────
    let disk_info = {
        let output_path = match args.output_mode {
            cli::OutputMode::Beside | cli::OutputMode::Replace => queue_items
                .iter()
                .find(|item| item.status == QueueItemStatus::Pending)
                .and_then(|item| std::path::Path::new(&item.full_path).parent())
                .unwrap_or(std::path::Path::new("."))
                .to_path_buf(),
            cli::OutputMode::Folder => args.output.clone(),
        };
        histv_lib::disk_monitor::partition_free_space(&output_path)
    };

    print_dry_run_plan(
        &queue_items,
        &args,
        &video_encoders,
        &video_encoder,
        is_hw_encoder,
        disk_info,
        is_tty,
    );

    if args.dry_run {
        eprintln!();
        eprintln!("Dry run complete. No files were encoded.");
        std::process::exit(0);
    }

    // ── Batch execution ───────────────────────────────────────
    let exit_code = run_batch(&args, &rt, &mut queue_items, &video_encoders, &sink);

    std::process::exit(exit_code);
}

// ── Extracted orchestration functions ─────────────────────────

/// Collect input files (glob / directory walk), probe each one in parallel,
/// and apply lightweight MKV tag repair. Returns the full queue — callers
/// filter by `QueueItemStatus::Pending` as needed.
fn collect_and_probe_files(
    args: &cli::CliArgs,
    rt: &tokio::runtime::Runtime,
    sink: &Arc<cli_sink::CliSink>,
    is_tty: bool,
) -> Vec<QueueItem> {
    if args.inputs.is_empty() {
        eprintln!("No input files specified. Use histv-cli --help for usage.");
        std::process::exit(3);
    }

    let input_paths: Vec<String> = args
        .inputs
        .iter()
        .map(|p| p.to_string_lossy().to_string())
        .collect();

    let mut queue_items: Vec<QueueItem> = Vec::new();
    // Earlier runs' encodes are not sources.
    let skip = match args.output_mode {
        _ if args.repair_tags || args.deep_repair => queue::WalkSkip::Nothing,
        cli::OutputMode::Folder => queue::WalkSkip::Folder(&args.output),
        cli::OutputMode::Beside => queue::WalkSkip::BesideEncodes,
        cli::OutputMode::Replace => queue::WalkSkip::Nothing,
    };
    let (add_result, excluded) =
        queue::add_paths_to_queue_excluding(&mut queue_items, &input_paths, skip);
    for path in excluded {
        let what = if path.is_dir() {
            "Not searching the output folder"
        } else {
            "Not queueing an earlier encode"
        };
        sink.log(&format!("{what}: {}", path.display()));
    }

    if add_result.count == 0 {
        eprintln!("No supported video files found in the given inputs.");
        std::process::exit(3);
    }

    sink.log(&format!(
        "Collected {} file{} from {} input{}",
        add_result.count,
        if add_result.count == 1 { "" } else { "s" },
        args.inputs.len(),
        if args.inputs.len() == 1 { "" } else { "s" },
    ));

    // ── Batch probe (parallel, up to 8 concurrent) ────────────
    let total_files = queue_items.len();

    let semaphore = Arc::new(Semaphore::new(8));
    let mut handles = Vec::with_capacity(total_files);

    for (i, item) in queue_items.iter().enumerate() {
        let file_path = item.full_path.clone();
        let sem = semaphore.clone();
        let sink_ref = sink.clone();
        handles.push(rt.spawn(async move {
            let _permit = sem.acquire().await.unwrap();
            let result = histv_lib::probe::probe_file(&file_path, &*sink_ref).await;
            (i, file_path, result)
        }));
    }

    let mut probed_count: usize = 0;
    for handle in handles {
        let (i, file_path, result) = rt.block_on(handle).expect("probe task panicked");
        probed_count += 1;

        if !matches!(args.log_level, cli::LogLevel::Quiet) {
            if is_tty {
                eprint!("\rProbing {}/{}...", probed_count, total_files);
            } else {
                eprintln!("Probing {}/{}...", probed_count, total_files);
            }
        }

        match result {
            Ok(pr) => {
                // Show the real bitrate even when the MKV's statistics
                // tags are stale, without writing to the source. Tag
                // repair is the explicit --repair-tags command.
                let repair = histv_lib::mkv_tags::estimate_bitrate_after_probe(
                    &file_path,
                    pr.duration_secs,
                    &pr.audio_streams,
                );
                queue_items[i].probe = pr;
                queue_items[i].status = QueueItemStatus::Pending;

                if let Some(bps) = repair {
                    let corrected_mbps = bps as f64 / 1_000_000.0;
                    queue_items[i].probe.video_bitrate_bps = bps as f64;
                    queue_items[i].probe.video_bitrate_mbps = corrected_mbps;
                }
            }
            Err(e) => {
                sink.log(&format!(
                    "  WARNING: Probe failed for {}: {e}",
                    queue_items[i].file_name
                ));
                queue_items[i].status = QueueItemStatus::Failed;
            }
        }
    }

    // Clear the probing line in TTY mode
    if !matches!(args.log_level, cli::LogLevel::Quiet) && is_tty {
        eprint!("\r\x1b[2K"); // Clear line
    }

    // Report probe failures
    let pending_count = queue_items
        .iter()
        .filter(|item| item.status == QueueItemStatus::Pending)
        .count();

    if pending_count == 0 {
        eprintln!("All files failed to probe. Nothing to encode.");
        std::process::exit(3);
    }

    let failed_count = total_files - pending_count;
    if failed_count > 0 {
        sink.log(&format!(
            "{} file{} failed to probe and will be skipped.",
            failed_count,
            if failed_count == 1 { "" } else { "s" },
        ));
    }

    queue_items
}

/// Run the `--repair-tags` / `--deep-repair` mode and print results.
fn run_repair_tags(
    args: &cli::CliArgs,
    rt: &tokio::runtime::Runtime,
    queue_items: &[QueueItem],
    sink: &cli_sink::CliSink,
    is_tty: bool,
) {
    let probed_items: Vec<&QueueItem> = queue_items
        .iter()
        .filter(|item| item.status == QueueItemStatus::Pending)
        .collect();

    let is_deep = args.deep_repair;
    let dry_run = args.dry_run;
    let mode_label = match (dry_run, is_deep) {
        (true, _) => "Checking",
        (false, true) => "Deep repairing",
        (false, false) => "Repairing",
    };
    eprintln!();
    eprintln!("{} MKV stream statistics tags...", mode_label);
    eprintln!();

    let mut repaired: u32 = 0;
    let mut skipped: u32 = 0;
    let total = probed_items.len();

    for (i, item) in probed_items.iter().enumerate() {
        let path = std::path::Path::new(&item.full_path);
        let ext = path
            .extension()
            .map(|e| e.to_string_lossy().to_lowercase())
            .unwrap_or_default();

        if ext != "mkv" {
            eprintln!(
                "  ({}/{}) {} - skipped (not MKV)",
                i + 1,
                total,
                item.file_name
            );
            skipped += 1;
            continue;
        }

        if is_tty {
            eprint!("\r\x1b[2K  ({}/{}) {}...", i + 1, total, item.file_name);
        }

        let result = if is_deep {
            rt.block_on(histv_lib::mkv_tags::deep_repair(path, dry_run, sink))
        } else {
            rt.block_on(histv_lib::mkv_tags::repair_file_tags(path, dry_run, sink))
        };

        if is_tty {
            eprint!("\r\x1b[2K");
        }

        match result {
            Ok((n, bps)) if n > 0 => {
                let mbps = bps as f64 / 1_000_000.0;
                eprintln!(
                    "  ({}/{}) {} - {} {} tag{} (video: {:.2}Mbps)",
                    i + 1,
                    total,
                    item.file_name,
                    if dry_run { "would update" } else { "updated" },
                    n,
                    if n == 1 { "" } else { "s" },
                    mbps
                );
                repaired += 1;
            }
            Ok(_) => {
                eprintln!(
                    "  ({}/{}) {} - no statistics tags to update",
                    i + 1,
                    total,
                    item.file_name
                );
                skipped += 1;
            }
            Err(e) => {
                eprintln!("  ({}/{}) {} - ERROR: {}", i + 1, total, item.file_name, e);
                skipped += 1;
            }
        }
    }

    eprintln!();
    let plural = if repaired == 1 { "" } else { "s" };
    if dry_run {
        eprintln!(
            "Dry run complete. {repaired} file{plural} would be updated, {skipped} skipped. No files were modified."
        );
    } else {
        eprintln!("Repair complete. {repaired} file{plural} updated, {skipped} skipped.");
    }
}

/// The settings the plan is worked out from.
fn decision_settings(args: &cli::CliArgs) -> encoder::BatchSettings {
    encoder::BatchSettings {
        compatibility_mode: args.compat,
        preserve_av1: args.preserve_av1,
        full_colour: args.full_colour.clone(),
        interlaced: args.interlaced.clone(),
        data_loss: args.data_loss.clone(),
        listed_losses: None,
        precision_mode: args.precision_mode,
        output_folder: String::new(),
        output_mode: String::new(),
        threshold: args.bitrate,
        qp_i: args.qp_i,
        qp_p: args.qp_p,
        crf_val: args.crf,
        rate_control_mode: args.rc.to_string().to_uppercase(),
        pix_fmt: String::new(),
        delete_source: false,
        save_log: false,
        post_command: None,
        peak_multiplier: args.peak_multiplier,
        threads: 0,
        low_priority: false,
        force_local: false,
        local_tmp: None,
        video_encoder: batch_video_encoder(args),
        codec_family: args.codec.to_string(),
        audio_encoder: args.audio.to_string(),
        audio_cap: args.audio_cap,
        output_container: args.container.to_string(),
    }
}

/// Compute encoding decisions for a set of pending queue items.
/// Shared between `print_dry_run_plan` and `run_batch` (for live display init).
fn compute_decisions(
    items: &[&QueueItem],
    args: &cli::CliArgs,
    detected_encoders: &[EncoderInfo],
) -> Vec<EncodeDecision> {
    let rate_control_mode = args.rc.to_string().to_uppercase();
    let settings = decision_settings(args);
    items
        .iter()
        .map(|item| {
            let source_ext = std::path::Path::new(&item.full_path)
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let resolved = encoder::resolve_file_settings(
                &item.probe.video_codec,
                &source_ext,
                &settings,
                detected_encoders,
            );
            let rc = encoder::RateControlParams {
                mode: &rate_control_mode,
                qp_i: args.qp_i,
                qp_p: args.qp_p,
                crf_val: args.crf,
            };
            let decision = encoder::decide_encode_strategy(
                item.probe.video_bitrate_mbps,
                args.bitrate,
                &item.probe.video_codec,
                &resolved.source_family,
                &rc,
                args.peak_multiplier,
            );
            // As in a real run, a tonemap or compatibility mode cannot copy.
            let tonemaps = item.probe.is_hdr && (args.no_hdr || args.compat);
            let not_compat = args.compat
                && !histv_lib::probe::is_compat_video(std::path::Path::new(&item.full_path));
            if tonemaps || not_compat {
                encoder::reencode_instead_of_copy(decision, &rc)
            } else {
                decision
            }
        })
        .collect()
}

/// Replace-mode files in the plan whose extension will change while sidecar
/// files sit beside them.
fn sidecar_warning_lines(
    items: &[&QueueItem],
    args: &cli::CliArgs,
    detected_encoders: &[EncoderInfo],
) -> Vec<String> {
    if !matches!(args.output_mode, cli::OutputMode::Replace) {
        return Vec::new();
    }
    let settings = decision_settings(args);
    items
        .iter()
        .filter_map(|item| {
            let ext = encoder::resolve_output_ext(
                &item.full_path,
                &item.probe,
                &settings,
                !args.no_hdr,
                detected_encoders,
            );
            histv_lib::sidecars::extension_change(std::path::Path::new(&item.full_path), ext)
        })
        .map(|change| format!("WARNING: {}", change.warning()))
        .collect()
}

/// Dry-run lines for audio choices that cannot be followed.
fn audio_note_lines(
    items: &[&QueueItem],
    args: &cli::CliArgs,
    detected_encoders: &[EncoderInfo],
) -> Vec<String> {
    let settings = decision_settings(args);
    if let Some(note) = encoder::compat_audio_note(&settings) {
        return vec![format!("NOTE: {note}")];
    }
    items
        .iter()
        .flat_map(|item| {
            let ext = encoder::resolve_output_ext(
                &item.full_path,
                &item.probe,
                &settings,
                !args.no_hdr,
                detected_encoders,
            );
            let source_ext = std::path::Path::new(&item.full_path)
                .extension()
                .map(|e| e.to_string_lossy().to_lowercase())
                .unwrap_or_default();
            let resolved = encoder::resolve_file_settings(
                &item.probe.video_codec,
                &source_ext,
                &settings,
                detected_encoders,
            );
            encoder::audio_fallback_notes(&item.probe.audio_streams, &resolved.audio_strategy, ext)
                .into_iter()
                .map(|note| format!("NOTE: {}: {note}", item.file_name))
        })
        .collect()
}

/// Replace-mode files in the plan whose encode will land on an existing file
/// that is not the source. Only `--overwrite yes` replaces it unasked.
fn replaced_file_warning_lines(
    items: &[&QueueItem],
    args: &cli::CliArgs,
    detected_encoders: &[EncoderInfo],
) -> Vec<String> {
    if !matches!(args.output_mode, cli::OutputMode::Replace)
        || !matches!(args.overwrite, cli::OverwritePolicy::Yes)
    {
        return Vec::new();
    }
    let settings = decision_settings(args);
    items
        .iter()
        .filter_map(|item| {
            let ext = encoder::resolve_output_ext(
                &item.full_path,
                &item.probe,
                &settings,
                !args.no_hdr,
                detected_encoders,
            );
            let source = std::path::Path::new(&item.full_path);
            let name = format!("{}.{}", item.base_name, ext);
            let target = source.with_file_name(&name);
            // Another queued file's source is refused, not replaced.
            let replaced = target.exists()
                && !std::iter::once(source)
                    .chain(items.iter().map(|i| std::path::Path::new(&i.full_path)))
                    .any(|p| histv_lib::output_install::is_same_file(&target, p));
            replaced.then(|| {
                format!(
                    "WARNING: {}: {name} already exists and will be replaced",
                    item.file_name
                )
            })
        })
        .collect()
}

/// Print the full dry-run plan: decision table, DV/HDR10+ warnings,
/// disk-space estimate, and staging plan for remote mounts.
#[allow(clippy::too_many_arguments)]
fn print_dry_run_plan(
    queue_items: &[QueueItem],
    args: &cli::CliArgs,
    detected_encoders: &[EncoderInfo],
    video_encoder: &str,
    is_hw_encoder: bool,
    disk_info: Option<(u64, u64)>,
    is_tty: bool,
) {
    let probed_items: Vec<&QueueItem> = queue_items
        .iter()
        .filter(|item| item.status == QueueItemStatus::Pending)
        .collect();

    // ── Compute encoding decisions ────────────────────────────
    let decisions = compute_decisions(&probed_items, args, detected_encoders);

    // ── Remote mount detection ────────────────────────────────
    let mut mount_cache = histv_lib::remote::MountCache::new();
    let remote_annotations: Vec<Option<String>> = probed_items
        .iter()
        .map(|item| match args.remote {
            cli::RemotePolicy::Never => None,
            cli::RemotePolicy::Always => Some("stage (--remote always)".to_string()),
            cli::RemotePolicy::Auto => {
                let path = std::path::Path::new(&item.full_path);
                if let Some(info) = mount_cache.mount_info(path) {
                    if info.is_remote {
                        Some(format!("{} - stage", info.fs_type))
                    } else {
                        None
                    }
                } else {
                    None
                }
            }
        })
        .collect();

    // ── Disk-space estimate ───────────────────────────────────
    let batch_estimate = histv_lib::disk_monitor::estimate_batch(&probed_items, &decisions);

    // ── Encoder label ─────────────────────────────────────────
    let encoder_label = if is_hw_encoder {
        format!("{} (HW)", video_encoder)
    } else {
        format!("{} (SW)", video_encoder)
    };

    let codec_display = match args.codec {
        cli::CodecFamily::Hevc => "HEVC",
        cli::CodecFamily::H264 => "H.264",
        cli::CodecFamily::Auto => "auto",
    };

    // Count decisions by type
    let copy_count = decisions
        .iter()
        .filter(|d| matches!(d, EncodeDecision::Copy))
        .count();
    let vbr_count = decisions
        .iter()
        .filter(|d| matches!(d, EncodeDecision::Vbr { .. }))
        .count();
    let quality_count = decisions
        .iter()
        .filter(|d| matches!(d, EncodeDecision::Cqp { .. } | EncodeDecision::Crf { .. }))
        .count();
    let remote_count = remote_annotations.iter().filter(|a| a.is_some()).count();

    // ANSI colour helpers — no-ops when not a TTY
    let dim = if is_tty { "\x1b[2m" } else { "" };
    let reset = if is_tty { "\x1b[0m" } else { "" };
    let bold = if is_tty { "\x1b[1m" } else { "" };
    let cyan = if is_tty { "\x1b[36m" } else { "" };
    let green = if is_tty { "\x1b[32m" } else { "" };
    let magenta = if is_tty { "\x1b[35m" } else { "" };

    eprintln!();
    eprintln!(
        "{}Encoding plan{} ({} files, target {}Mbps {} via {}):",
        bold,
        reset,
        probed_items.len(),
        args.bitrate,
        codec_display,
        encoder_label,
    );
    eprintln!();

    // Column headers (matching GUI: File, From Size, To Size, Resolution, HDR, From B/R, To B/R)
    eprintln!(
        "  {dim}{:<30}  {:>9}  {:>10}  {:>10}  {:<6}  {:>10}  {:<20}{reset}",
        "File", "From", "To (est.)", "Resolution", "HDR", "From B/R", "To B/R",
    );
    eprintln!("  {dim}{}{reset}", "-".repeat(103));

    // Print per-file plan
    for (item, decision) in probed_items.iter().zip(decisions.iter()) {
        let resolution = format!("{}x{}", item.probe.video_width, item.probe.video_height);
        let hdr_label = hdr_type_label(item);
        let from_size = histv_lib::disk_monitor::format_bytes(item.source_bytes);
        let to_size = format_estimated_size(item, decision);

        let from_br = source_bitrate_label(item);

        // Colour the target bitrate based on decision type
        let to_br = target_bitrate_label(decision);
        let coloured_to_br = match decision {
            EncodeDecision::Copy => format!("{green}{:<20}{reset}", to_br),
            EncodeDecision::Vbr { .. } => format!("{cyan}{:<20}{reset}", to_br),
            EncodeDecision::Cqp { .. } | EncodeDecision::Crf { .. } => {
                format!("{magenta}{:<20}{reset}", to_br)
            }
        };

        eprintln!(
            "  {:<30}  {:>9}  {:>10}  {:>10}  {:<6}  {:>10}  {}",
            truncate_filename(&item.file_name, 30),
            from_size,
            to_size,
            resolution,
            hdr_label,
            from_br,
            coloured_to_br,
        );
    }

    // Summary line
    eprintln!();
    let mut summary_parts: Vec<String> = Vec::new();
    if vbr_count > 0 {
        summary_parts.push(format!("{cyan}{} to encode (VBR){reset}", vbr_count));
    }
    if quality_count > 0 {
        summary_parts.push(format!(
            "{magenta}{} to transcode (quality){reset}",
            quality_count
        ));
    }
    if copy_count > 0 {
        summary_parts.push(format!("{green}{} to copy{reset}", copy_count));
    }
    eprintln!("{}Summary:{} {}", bold, reset, summary_parts.join(", "));
    if remote_count > 0 {
        eprintln!(
            "         {} on remote mount (will stage locally)",
            remote_count
        );
    }

    for line in audio_note_lines(&probed_items, args, detected_encoders)
        .into_iter()
        .chain(replaced_file_warning_lines(
            &probed_items,
            args,
            detected_encoders,
        ))
        .chain(sidecar_warning_lines(
            &probed_items,
            args,
            detected_encoders,
        ))
    {
        eprintln!("         {line}");
    }

    // DV/HDR10+ pre-flight warnings
    {
        let caps = histv_lib::dovi_tools::capabilities();
        let ff_caps = encoder::ffmpeg_caps();
        let settings = decision_settings(args);
        let refused = |item: &QueueItem| {
            encoder::x265_refusal_applies(
                &item.full_path,
                &item.probe,
                &settings,
                !args.no_hdr,
                detected_encoders,
            )
        };
        let dv_items: Vec<(u8, bool, bool)> = probed_items
            .iter()
            .zip(decisions.iter())
            .filter_map(|(item, d)| {
                Some((
                    item.probe.dovi_profile?,
                    matches!(d, EncodeDecision::Copy),
                    refused(item),
                ))
            })
            .collect();
        let dv_lines = dovi_warning_lines(
            &dv_items,
            &ff_caps,
            caps.can_process_dovi,
            caps.can_package_dovi_mp4,
            encoder::OutputRange {
                compat: args.compat,
                preserve_hdr: !args.no_hdr,
            },
        );
        // A copied video stream keeps its HDR10+ metadata.
        let mut hdr10plus_lost: Vec<&str> = probed_items
            .iter()
            .zip(decisions.iter())
            .filter(|(_, d)| !matches!(d, EncodeDecision::Copy))
            .filter_map(|(item, _)| encoder::hdr10plus_preflight_issue(&item.probe, video_encoder))
            .collect();
        hdr10plus_lost.sort_unstable();

        let yellow = if is_tty { "\x1b[33m" } else { "" };

        for line in &dv_lines {
            eprintln!("  {yellow}{}WARNING:{reset} {}", bold, line);
        }
        for (reason, n) in hdr10plus_lost
            .chunk_by(|a, b| a == b)
            .map(|g| (g[0], g.len()))
        {
            eprintln!(
                "  {yellow}{}WARNING:{reset} {} HDR10+ file{} will lose dynamic metadata ({})",
                bold,
                n,
                if n == 1 { "" } else { "s" },
                reason,
            );
        }

        let sdr = args.compat || args.no_hdr;
        let losing: Vec<_> = probed_items
            .iter()
            .zip(decisions.iter())
            .filter(|(_, d)| !matches!(d, EncodeDecision::Copy))
            .filter(|(item, _)| {
                let dovi = item.probe.dovi_profile.is_some_and(|p| {
                    sdr || encoder::dovi_preflight_issue(
                        p,
                        &encoder::ffmpeg_caps_for(refused(item)),
                        caps.can_process_dovi,
                        caps.can_package_dovi_mp4,
                    )
                    .is_some()
                });
                let hdr10p = item.probe.has_hdr10plus
                    && (sdr
                        || encoder::hdr10plus_preflight_issue(&item.probe, video_encoder)
                            .is_some());
                dovi || hdr10p
            })
            .collect();
        let replace = matches!(args.output_mode, cli::OutputMode::Replace);
        let blocked = losing
            .iter()
            .filter(|(item, _)| {
                item.probe.dovi_profile.is_some_and(|p| {
                    !histv_lib::losses::dovi_base_stands(p, item.probe.dovi_bl_compat_id)
                })
            })
            .count();
        for (files, choice) in [
            (blocked, ""),
            (losing.len() - blocked, args.data_loss.as_str()),
        ] {
            if let Some(line) = kept_originals_line(files, replace, args.delete_source, choice) {
                eprintln!("  {yellow}{}WARNING:{reset} {line}", bold);
            }
        }
    }

    // Disk-space estimate
    if let Some((total_bytes, free_bytes)) = disk_info {
        let used_pct = if total_bytes > 0 {
            ((total_bytes - free_bytes) as f64 / total_bytes as f64 * 100.0) as u32
        } else {
            0
        };

        let red = if is_tty { "\x1b[31m" } else { "" };

        eprintln!();
        eprintln!("{}Disk-space estimate:{}", bold, reset);
        eprintln!(
            "  Output partition:  {} total, {} free, {}% used",
            histv_lib::disk_monitor::format_bytes(total_bytes),
            histv_lib::disk_monitor::format_bytes(free_bytes),
            used_pct,
        );

        let peak_with_delete = batch_estimate.peak_additional_bytes_with_delete;
        let peak_without_delete = batch_estimate.peak_additional_bytes;

        let projected_used_no_delete = total_bytes - free_bytes + peak_without_delete;
        let projected_pct_no_delete = if total_bytes > 0 {
            (projected_used_no_delete as f64 / total_bytes as f64 * 100.0) as u32
        } else {
            0
        };

        if args.delete_source {
            let net = batch_estimate.net_change_with_delete;
            let net_desc = if net < 0 {
                format!(
                    "{} freed after batch",
                    histv_lib::disk_monitor::format_bytes(net.unsigned_abs())
                )
            } else {
                format!(
                    "{} additional after batch",
                    histv_lib::disk_monitor::format_bytes(net as u64)
                )
            };
            eprintln!(
                "  With --delete-source:  up to {} needed during encoding, {}",
                histv_lib::disk_monitor::format_bytes(peak_with_delete),
                net_desc,
            );
        } else {
            let warning = if projected_pct_no_delete > 75 {
                format!(" {red}{bold}— WARNING{reset}")
            } else {
                String::new()
            };
            eprintln!(
                "  Estimated output:    {} additional space needed, would reach {}%{}",
                histv_lib::disk_monitor::format_bytes(peak_without_delete),
                projected_pct_no_delete,
                warning,
            );
            // Also show what it would look like with --delete-source
            let net_delete = batch_estimate.net_change_with_delete;
            let net_desc = if net_delete < 0 {
                format!(
                    "{} freed after batch",
                    histv_lib::disk_monitor::format_bytes(net_delete.unsigned_abs())
                )
            } else {
                format!(
                    "{} additional after batch",
                    histv_lib::disk_monitor::format_bytes(net_delete as u64)
                )
            };
            eprintln!(
                "  With --delete-source:  up to {} needed during encoding, {}",
                histv_lib::disk_monitor::format_bytes(peak_with_delete),
                net_desc,
            );
        }
    }

    // ── Dry-run staging plan ──────────────────────────────────
    if remote_count > 0 {
        // Build a dry-run wave plan to show grouping
        let dry_pending: Vec<usize> = probed_items.iter().enumerate().map(|(i, _)| i).collect();
        let staging_dir = histv_lib::staging::resolve_staging_dir(args.local_tmp.as_deref());
        let remote_never = matches!(args.remote, cli::RemotePolicy::Never);

        let dry_plan = if matches!(args.remote, cli::RemotePolicy::Always) {
            // All files as one big set of waves
            use histv_lib::staging::WaveItem;
            let budget: u64 = histv_lib::disk_monitor::staging_free_space(&staging_dir)
                .map(|(_, free)| (free as f64 * 0.9) as u64)
                .unwrap_or(u64::MAX);
            let mut plan: Vec<WaveItem> = Vec::new();
            let mut wave_indices: Vec<usize> = Vec::new();
            let mut wave_bytes: u64 = 0;
            for &idx in &dry_pending {
                let file_bytes = queue_items[idx].source_bytes;
                if file_bytes >= budget {
                    if !wave_indices.is_empty() {
                        plan.push(WaveItem::Wave {
                            indices: std::mem::take(&mut wave_indices),
                            total_stage_bytes: wave_bytes,
                        });
                        wave_bytes = 0;
                    }
                    plan.push(WaveItem::Wave {
                        indices: vec![idx],
                        total_stage_bytes: file_bytes,
                    });
                    continue;
                }
                if wave_bytes + file_bytes > budget && !wave_indices.is_empty() {
                    plan.push(WaveItem::Wave {
                        indices: std::mem::take(&mut wave_indices),
                        total_stage_bytes: wave_bytes,
                    });
                    wave_bytes = 0;
                }
                wave_indices.push(idx);
                wave_bytes += file_bytes;
            }
            if !wave_indices.is_empty() {
                plan.push(WaveItem::Wave {
                    indices: wave_indices,
                    total_stage_bytes: wave_bytes,
                });
            }
            plan
        } else {
            histv_lib::staging::WavePlanner::plan(
                queue_items,
                &dry_pending,
                &mut mount_cache,
                &staging_dir,
                false,
                remote_never,
            )
        };

        let wave_count = dry_plan
            .iter()
            .filter(|item| matches!(item, histv_lib::staging::WaveItem::Wave { .. }))
            .count();
        let local_count = dry_plan
            .iter()
            .filter(|item| matches!(item, histv_lib::staging::WaveItem::Local { .. }))
            .count();

        if wave_count > 0 {
            eprintln!();
            eprintln!(
                "{}Staging plan:{} {} wave{} ({} remote file{}, {} local file{})",
                bold,
                reset,
                wave_count,
                if wave_count == 1 { "" } else { "s" },
                remote_count,
                if remote_count == 1 { "" } else { "s" },
                local_count,
                if local_count == 1 { "" } else { "s" },
            );
            let mut wave_num = 0u32;
            for item in &dry_plan {
                match item {
                    histv_lib::staging::WaveItem::Wave {
                        indices,
                        total_stage_bytes,
                    } => {
                        wave_num += 1;
                        eprintln!(
                            "  Wave {}: {} file{}, {} staged",
                            wave_num,
                            indices.len(),
                            if indices.len() == 1 { "" } else { "s" },
                            histv_lib::disk_monitor::format_bytes(*total_stage_bytes),
                        );
                    }
                    histv_lib::staging::WaveItem::Local { .. } => {}
                }
            }
            if local_count > 0 {
                eprintln!(
                    "  Local:  {} file{} (no staging)",
                    local_count,
                    if local_count == 1 { "" } else { "s" },
                );
            }
        }
    }
}

/// Execute the batch: set up output folder, disk monitor, wave plan,
/// run the encode loop, and return an appropriate exit code.
#[allow(clippy::too_many_arguments)]
fn run_batch(
    args: &cli::CliArgs,
    rt: &tokio::runtime::Runtime,
    queue_items: &mut [QueueItem],
    detected_encoders: &[EncoderInfo],
    sink: &cli_sink::CliSink,
) -> i32 {
    // ── Pre-batch setup ───────────────────────────────────────

    // Create the output folder (only in "folder" mode). One that exists is not
    // probed here: a run whose outputs are all there only skips, and the
    // encode loop reports any file it cannot write.
    if matches!(args.output_mode, cli::OutputMode::Folder) && !args.output.is_dir() {
        if let Err(e) = histv_lib::encoder::validate_output_folder(&args.output) {
            eprintln!("ERROR: {e}");
            std::process::exit(4);
        }
    }

    // Disk-aware mode
    let mut delete_source = args.delete_source;
    if args.disk_limit != "off" && !args.disk_limit.is_empty() && !delete_source {
        sink.log("--disk-limit implies --delete-source. Enabling for this batch.");
        delete_source = true;
    }

    // Staging directory
    let staging_dir = histv_lib::staging::resolve_staging_dir(args.local_tmp.as_deref());

    // Disk monitor
    let disk_monitor = histv_lib::disk_monitor::DiskMonitor::new(
        &args.disk_limit,
        args.disk_resume,
        &args.output,
        match args.remote {
            cli::RemotePolicy::Never => None,
            _ => Some(staging_dir.as_path()),
        },
    );

    if let Some(ref dm) = disk_monitor {
        sink.log(&format!(
            "Disk-aware mode enabled: pause at {}% usage, resume at {} free.",
            args.disk_limit,
            histv_lib::disk_monitor::format_bytes(dm.baseline_free()),
        ));
    }

    // Create batch control with signal handling
    let input_folders = args.inputs.iter().filter(|p| p.is_dir()).cloned().collect();
    let batch_control = batch_control::CliBatchControl::new(
        args.overwrite.clone(),
        args.fallback.clone(),
        input_folders,
    );

    // Build settings struct
    let output_folder_str = args.output.to_string_lossy().to_string();
    let batch_settings = encoder::BatchSettings {
        output_folder: output_folder_str.clone(),
        output_container: args.container.to_string(),
        output_mode: args.output_mode.to_string(),
        threshold: args.bitrate,
        qp_i: args.qp_i,
        qp_p: args.qp_p,
        crf_val: args.crf,
        rate_control_mode: args.rc.to_string().to_uppercase(),
        video_encoder: batch_video_encoder(args),
        codec_family: args.codec.to_string(),
        audio_encoder: args.audio.to_string(),
        audio_cap: args.audio_cap,
        pix_fmt: if args.no_hdr {
            "yuv420p".to_string()
        } else {
            "p010le".to_string()
        },
        delete_source,
        save_log: args.save_log,
        post_command: args.post_command.clone(),
        peak_multiplier: args.peak_multiplier,
        threads: args.threads,
        low_priority: args.low_priority,
        precision_mode: args.precision_mode,
        compatibility_mode: args.compat,
        preserve_av1: args.preserve_av1,
        full_colour: args.full_colour.clone(),
        interlaced: args.interlaced.clone(),
        data_loss: args.data_loss.clone(),
        listed_losses: None,
        force_local: false,
        local_tmp: args.local_tmp.clone(),
    };

    // ── Wave-based remote staging + encoding loop ─────────────

    // Build wave plan: groups consecutive remote files into staging waves.
    let pending_indices: Vec<usize> = queue_items
        .iter()
        .enumerate()
        .filter(|(_, item)| item.status == QueueItemStatus::Pending)
        .map(|(i, _)| i)
        .collect();

    let remote_never = matches!(args.remote, cli::RemotePolicy::Never);
    let force_local = batch_settings.force_local;

    let mut mount_cache = histv_lib::remote::MountCache::new();

    let wave_plan = if matches!(args.remote, cli::RemotePolicy::Always) {
        // All files treated as remote - put them all in waves
        use histv_lib::staging::WaveItem;
        let budget: u64 = histv_lib::disk_monitor::staging_free_space(&staging_dir)
            .map(|(_, free)| (free as f64 * 0.9) as u64)
            .unwrap_or(u64::MAX);

        let mut plan: Vec<WaveItem> = Vec::new();
        let mut wave_indices: Vec<usize> = Vec::new();
        let mut wave_bytes: u64 = 0;

        for &idx in &pending_indices {
            let file_bytes = queue_items[idx].source_bytes;
            if file_bytes >= budget {
                if !wave_indices.is_empty() {
                    plan.push(WaveItem::Wave {
                        indices: std::mem::take(&mut wave_indices),
                        total_stage_bytes: wave_bytes,
                    });
                    wave_bytes = 0;
                }
                plan.push(WaveItem::Wave {
                    indices: vec![idx],
                    total_stage_bytes: file_bytes,
                });
                continue;
            }
            if wave_bytes + file_bytes > budget && !wave_indices.is_empty() {
                plan.push(WaveItem::Wave {
                    indices: std::mem::take(&mut wave_indices),
                    total_stage_bytes: wave_bytes,
                });
                wave_bytes = 0;
            }
            wave_indices.push(idx);
            wave_bytes += file_bytes;
        }
        if !wave_indices.is_empty() {
            plan.push(WaveItem::Wave {
                indices: wave_indices,
                total_stage_bytes: wave_bytes,
            });
        }
        plan
    } else {
        histv_lib::staging::WavePlanner::plan(
            queue_items,
            &pending_indices,
            &mut mount_cache,
            &staging_dir,
            force_local,
            remote_never,
        )
    };

    eprintln!();

    // ── Initialize live display ──────────────────────────────
    {
        let probed_items: Vec<&QueueItem> = queue_items
            .iter()
            .filter(|item| item.status == QueueItemStatus::Pending)
            .collect();
        let decisions = compute_decisions(&probed_items, args, detected_encoders);

        let display_items: Vec<cli_sink::DisplayItem> = probed_items
            .iter()
            .zip(decisions.iter())
            .map(|(item, decision)| {
                let from_br = if item.probe.video_bitrate_mbps > 0.0 {
                    format!("{:.2}Mbps", item.probe.video_bitrate_mbps)
                } else {
                    "-".to_string()
                };
                cli_sink::DisplayItem {
                    file_name: item.file_name.clone(),
                    source_size: histv_lib::disk_monitor::format_bytes(item.source_bytes),
                    estimated_size: format_estimated_size(item, decision),
                    resolution: format!("{}x{}", item.probe.video_width, item.probe.video_height),
                    hdr_label: hdr_type_label(item),
                    source_br: from_br,
                    target_br: target_bitrate_label(decision),
                    status: cli_sink::DisplayStatus::Pending,
                }
            })
            .collect();

        sink.init_live_display(display_items);
    }

    // Run the encoding loop with the wave plan
    let (done, failed, _skipped, was_cancelled) = rt.block_on(encoder::run_encode_loop(
        sink,
        batch_control.as_ref(),
        queue_items,
        &batch_settings,
        detected_encoders,
        Some(wave_plan),
        disk_monitor.as_ref(),
    ));

    // ── Exit code ─────────────────────────────────────────────
    if was_cancelled {
        2
    } else if failed > 0 {
        1
    } else if done == 0 {
        3
    } else {
        0
    }
}

// ── Helper functions ───────────────────────────────────────────

/// The dry-run line for files whose originals a re-encode would keep.
fn kept_originals_line(
    files: usize,
    replace: bool,
    delete_source: bool,
    choice: &str,
) -> Option<String> {
    let one = files == 1;
    let outcome = match (replace, delete_source, files) {
        (_, _, 0) | (false, false, _) => return None,
        _ if choice == "convert" && replace && one => "--data-loss convert replaces it",
        _ if choice == "convert" && replace => "--data-loss convert replaces them",
        _ if choice == "convert" && one => "--data-loss convert deletes its original",
        _ if choice == "convert" => "--data-loss convert deletes their originals",
        _ if choice == "keep" && one => "--data-loss keep writes a new file and keeps the original",
        _ if choice == "keep" => "--data-loss keep writes new files and keeps the originals",
        _ if choice == "skip" && one => "--data-loss skip leaves it alone",
        _ if choice == "skip" => "--data-loss skip leaves them alone",
        (true, _, 1) => "replace mode does not convert it",
        (true, _, _) => "replace mode does not convert them",
        (false, true, 1) => "--delete-source keeps its original",
        (false, true, _) => "--delete-source keeps their originals",
    };
    Some(format!(
        "{files} file{} would lose Dolby Vision or HDR10+ if re-encoded: {outcome}",
        if files == 1 { "" } else { "s" }
    ))
}

/// The Dolby Vision warnings of the dry-run plan, one line per distinct
/// outcome. `items` holds each Dolby Vision file's profile, whether its video
/// stream is copied (a copy keeps Dolby Vision whatever the settings) and
/// its `x265_refuses_dovi`.
fn dovi_warning_lines(
    items: &[(u8, bool, bool)],
    ff_caps: &encoder::FfmpegCaps,
    rust_dovi: bool,
    mp4box_dvp: bool,
    out: encoder::OutputRange,
) -> Vec<String> {
    use std::collections::BTreeMap;
    let mut outcomes: BTreeMap<String, usize> = BTreeMap::new();
    for &(profile, is_copy, x265_refuses) in items {
        // A copy keeps Dolby Vision, so nothing is converted.
        if is_copy {
            continue;
        }
        let ff_caps = ff_caps.for_source(x265_refuses);
        let outcome = if let Some(issue) = encoder::dovi_sdr_issue(profile, out, true) {
            format!("will be converted to SDR ({issue})")
        } else if let Some((reason, _)) =
            encoder::dovi_preflight_issue(profile, &ff_caps, rust_dovi, mp4box_dvp)
        {
            format!("will fall back to HDR10 ({reason})")
        } else {
            continue;
        };
        *outcomes.entry(outcome).or_default() += 1;
    }
    outcomes
        .into_iter()
        .map(|(outcome, n)| {
            format!(
                "{n} Dolby Vision file{} {outcome}",
                if n == 1 { "" } else { "s" }
            )
        })
        .collect()
}

/// Why `--device` cannot be honoured.
fn device_error(
    args: &cli::CliArgs,
    problem: Option<&encoder::DeviceProblem>,
    working: &[EncoderInfo],
) -> Option<String> {
    let wanted = args.device.as_deref().filter(|d| !d.is_empty())?;
    match problem {
        Some(encoder::DeviceProblem::Absent) => Some(format!(
            "No graphics card matches --device {wanted}. Run histv-cli --list-devices to see them."
        )),
        Some(encoder::DeviceProblem::CannotEncode(name)) => Some(format!(
            "{name} cannot encode video. Leave out --device to choose automatically."
        )),
        None => {
            // av1_vulkan is never tested, so it is not held to the list.
            let forced = args.encoder.as_deref().filter(|e| {
                !e.starts_with("lib") && *e != "av1_vulkan" && !working.iter().any(|w| w.name == *e)
            })?;
            Some(format!(
                "{forced} does not work on the card --device names."
            ))
        }
    }
}

/// The encoder auto mode would pick for the batch's main codec family, for
/// the dry-run plan and the start-up summary.
fn resolve_encoder(args: &cli::CliArgs, video_encoders: &[EncoderInfo]) -> String {
    // If the user forced a specific encoder, use it
    if let Some(ref forced) = args.encoder {
        return forced.clone();
    }

    // Determine the target codec family
    let target_family = if args.compat {
        "h264"
    } else if args.preserve_av1 {
        "av1"
    } else {
        match args.codec {
            cli::CodecFamily::H264 => "h264",
            cli::CodecFamily::Hevc => "hevc",
            cli::CodecFamily::Auto => "hevc", // Auto defaults to HEVC for encoder lookup
        }
    };

    if args.precision_mode {
        return encoder::software_fallback(target_family).to_string();
    }
    encoder::pick_encoder(target_family, video_encoders)
}

/// The `video_encoder` value handed to the batch: the forced encoder, or
/// "auto" so each file resolves its own encoder for its own codec family
/// (the same rule the GUI uses). `resolve_encoder` is for display only.
fn batch_video_encoder(args: &cli::CliArgs) -> String {
    args.encoder.clone().unwrap_or_else(|| "auto".to_string())
}

/// Merge job file settings into CLI args. CLI flags take precedence —
/// job file values are only applied where the CLI arg is at its default.
fn merge_job_into_args(args: &mut cli::CliArgs, job: &cli::JobFile) {
    // Add job file inputs to the args inputs
    for file_path in &job.files {
        args.inputs.push(PathBuf::from(file_path));
    }

    // Job file values are applied as defaults — CLI flags override.
    // We can't easily detect "was this flag explicitly set" with clap derive,
    // so job file settings are applied unconditionally for now. Users are
    // expected to use either CLI flags or a job file, not both for the same
    // setting. CLI flags in the help text document this behaviour.
    if let Some(ref codec) = job.codec {
        if let Ok(c) = codec.parse::<cli::CodecFamily>() {
            args.codec = c;
        }
    }
    if let Some(ref device) = job.device {
        args.device = Some(device.clone());
    }
    if let Some(bitrate) = job.bitrate {
        args.bitrate = bitrate;
    }
    if let Some(pm) = job.peak_multiplier {
        args.peak_multiplier = pm;
    }
    if let Some(ref rc) = job.rate_control {
        if let Ok(r) = rc.parse::<cli::RateControl>() {
            args.rc = r;
        }
    }
    if let Some(qi) = job.qp_i {
        args.qp_i = qi.min(51);
    }
    if let Some(qp) = job.qp_p {
        args.qp_p = qp.min(51);
    }
    if let Some(crf) = job.crf {
        args.crf = crf.min(51);
    }
    if let Some(hdr) = job.hdr {
        args.hdr = hdr;
        args.no_hdr = !hdr;
    }
    if let Some(ref audio) = job.audio_codec {
        if let Ok(a) = audio.parse::<cli::AudioCodec>() {
            args.audio = a;
        }
    }
    if let Some(cap) = job.audio_bitrate_cap {
        args.audio_cap = cap;
    }
    if let Some(ref output) = job.output {
        args.output = PathBuf::from(output);
    }
    if let Some(ref om) = job.output_mode {
        if let Ok(m) = om.parse::<cli::OutputMode>() {
            args.output_mode = m;
        }
    }
    if let Some(ref container) = job.container {
        if let Ok(c) = container.parse::<cli::ContainerFormat>() {
            args.container = c;
        }
    }
    if let Some(ref ow) = job.overwrite {
        if let Ok(o) = ow.parse::<cli::OverwritePolicy>() {
            args.overwrite = o;
        }
    }
    if let Some(ds) = job.delete_source {
        args.delete_source = ds;
    }
    if let Some(ref fb) = job.fallback {
        if let Ok(f) = fb.parse::<cli::FallbackPolicy>() {
            args.fallback = f;
        }
    }
    if let Some(ref remote) = job.remote {
        if let Ok(r) = remote.parse::<cli::RemotePolicy>() {
            args.remote = r;
        }
    }
    if let Some(ref lt) = job.local_tmp {
        if !lt.is_empty() {
            args.local_tmp = Some(PathBuf::from(lt));
        }
    }
    if let Some(ref dl) = job.disk_limit {
        args.disk_limit = dl.clone();
    }
    if let Some(ref dr) = job.disk_resume {
        if let Ok(v) = dr.parse::<u8>() {
            args.disk_resume = Some(v);
        }
    }
    if let Some(compat) = job.compat {
        args.compat = compat;
    }
    if let Some(pav1) = job.preserve_av1 {
        args.preserve_av1 = pav1;
    }
    if let Some(choice) = &job.full_colour {
        args.full_colour = choice.clone();
    }
    if let Some(choice) = &job.data_loss {
        args.data_loss = choice.clone();
    }
    if let Some(choice) = &job.interlaced {
        args.interlaced = choice.clone();
    }
    if job.post_command.is_some() {
        eprintln!("Warning: post_command in job files is ignored for security; use --post-command on the CLI instead");
    }
    if let Some(sl) = job.save_log {
        args.save_log = sl;
    }
    if let Some(t) = job.threads {
        args.threads = t.min(64);
    }
    if let Some(lp) = job.low_priority {
        args.low_priority = lp;
    }
    if let Some(pm) = job.precision_mode {
        args.precision_mode = pm;
    }
}

/// HDR type label for a queue item.
fn hdr_type_label(item: &QueueItem) -> &'static str {
    if let Some(p) = item.probe.dovi_profile {
        match p {
            5 => "DV5",
            7 => "DV7",
            8 => "DV8",
            _ => "DV",
        }
    } else if item.probe.has_hdr10plus {
        "HDR10+"
    } else if item.probe.is_hdr {
        if item.probe.color_transfer == "arib-std-b67" {
            "HLG"
        } else {
            "HDR10"
        }
    } else {
        "SDR"
    }
}

/// Truncate a filename to fit a given width in characters, adding "..." if
/// needed. Counts characters, not bytes, so a multi-byte name is never cut
/// inside a character.
pub(crate) fn truncate_filename(name: &str, max_width: usize) -> String {
    if name.chars().count() <= max_width {
        name.to_string()
    } else if max_width > 3 {
        let kept: String = name.chars().take(max_width - 3).collect();
        format!("{kept}...")
    } else {
        name.chars().take(max_width).collect()
    }
}

/// Source bitrate label for display columns.
fn source_bitrate_label(item: &QueueItem) -> String {
    if item.probe.video_bitrate_mbps > 0.0 {
        format!("{:.2}Mbps", item.probe.video_bitrate_mbps)
    } else {
        "-".to_string()
    }
}

/// Target bitrate label matching the GUI's To B/R column.
fn target_bitrate_label(decision: &EncodeDecision) -> String {
    match decision {
        EncodeDecision::Copy => "Copy".to_string(),
        EncodeDecision::Vbr {
            target_bps,
            peak_bps,
        } => {
            let target = *target_bps as f64 / 1_000_000.0;
            let peak = *peak_bps as f64 / 1_000_000.0;
            format!("{:.1}/{:.1}Mbps (VBR)", target, peak)
        }
        EncodeDecision::Cqp { qi, qp } => format!("CQP ({}/{})", qi, qp),
        EncodeDecision::Crf { crf, .. } => format!("CRF {}", crf),
    }
}

/// Estimated output size for the "To (est.)" column: the source size for a
/// stream copy, at most the target budget for VBR (`vbr_budget_bytes`), and
/// "Variable" for quality-based encodes, whose size depends on the picture.
fn format_estimated_size(item: &QueueItem, decision: &EncodeDecision) -> String {
    use histv_lib::disk_monitor::{format_bytes, vbr_budget_bytes};
    if item.source_bytes == 0 {
        return "-".to_string();
    }
    match decision {
        EncodeDecision::Copy => format_bytes(item.source_bytes),
        EncodeDecision::Vbr { target_bps, .. } => match vbr_budget_bytes(item, *target_bps) {
            Some(bytes) => format!("≤ {}", format_bytes(bytes)),
            None => "-".to_string(),
        },
        EncodeDecision::Cqp { .. } | EncodeDecision::Crf { .. } => "Variable".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn synthetic_probe(
        codec: &str,
        bitrate_mbps: f64,
        duration: f64,
        hdr: bool,
    ) -> histv_lib::probe::ProbeResult {
        histv_lib::probe::ProbeResult {
            video_codec: codec.to_string(),
            pix_fmt: "yuv420p".into(),
            video_bitrate_bps: bitrate_mbps * 1_000_000.0,
            video_bitrate_mbps: bitrate_mbps,
            duration_secs: duration,
            is_hdr: hdr,
            color_transfer: if hdr {
                "smpte2084".to_string()
            } else {
                String::new()
            },
            ..Default::default()
        }
    }

    fn make_item(
        path: &str,
        codec: &str,
        bitrate_mbps: f64,
        duration: f64,
        source_bytes: u64,
    ) -> QueueItem {
        let probe = synthetic_probe(codec, bitrate_mbps, duration, false);
        let p = std::path::Path::new(path);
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
        QueueItem {
            full_path: path.to_string(),
            file_name,
            base_name,
            status: QueueItemStatus::Pending,
            probe,
            source_bytes,
        }
    }

    fn make_hdr_item(path: &str, codec: &str, bitrate_mbps: f64, duration: f64) -> QueueItem {
        let source_bytes = (bitrate_mbps * 1_000_000.0 * duration / 8.0) as u64;
        let probe = synthetic_probe(codec, bitrate_mbps, duration, true);
        let p = std::path::Path::new(path);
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
        QueueItem {
            full_path: path.to_string(),
            file_name,
            base_name,
            status: QueueItemStatus::Pending,
            probe,
            source_bytes,
        }
    }

    fn default_encoders() -> Vec<EncoderInfo> {
        vec![
            EncoderInfo {
                name: "libx265".to_string(),
                codec_family: "hevc".to_string(),
                is_hardware: false,
            },
            EncoderInfo {
                name: "libx264".to_string(),
                codec_family: "h264".to_string(),
                is_hardware: false,
            },
        ]
    }

    #[test]
    fn dry_run_warns_about_sidecars_only_in_replace_mode() {
        let dir = tempfile::tempdir().unwrap();
        for n in ["a.mkv", "a.nfo"] {
            std::fs::write(dir.path().join(n), b"x").unwrap();
        }
        let item = make_item(
            &dir.path().join("a.mkv").to_string_lossy(),
            "h264",
            20.0,
            60.0,
            1000,
        );
        let lines = |argv: &[&str]| {
            sidecar_warning_lines(
                &[&item],
                &cli::CliArgs::parse_from(argv),
                &default_encoders(),
            )
        };
        let w = lines(&[
            "histv-cli",
            "--output-mode",
            "replace",
            "--container",
            "mp4",
            "a.mkv",
        ]);
        assert_eq!(w.len(), 1);
        assert!(
            w[0].starts_with("WARNING: a.mkv: extension changes mkv → mp4."),
            "{}",
            w[0]
        );
        assert!(lines(&["histv-cli", "--container", "mp4", "a.mkv"]).is_empty());
        assert!(lines(&["histv-cli", "--output-mode", "replace", "a.mkv"]).is_empty());
    }

    // ── truncate_filename ──────────────────────────────────────

    #[test]
    fn test_truncate_short_name() {
        assert_eq!(truncate_filename("a.mkv", 20), "a.mkv");
    }

    #[test]
    fn test_truncate_exact_width() {
        assert_eq!(truncate_filename("12345", 5), "12345");
    }

    #[test]
    fn test_truncate_long_name() {
        assert_eq!(
            truncate_filename("very_long_filename.mkv", 10),
            "very_lo..."
        );
    }

    #[test]
    fn test_truncate_width_3() {
        assert_eq!(truncate_filename("abcdef", 3), "abc");
    }

    #[test]
    fn test_truncate_width_4() {
        assert_eq!(truncate_filename("abcdef", 4), "a...");
    }

    #[test]
    fn test_truncate_non_ascii_does_not_split_a_character() {
        // 20 two-byte characters: a byte slice at 27 would land mid-character.
        let name = "é".repeat(20);
        assert_eq!(truncate_filename(&name, 30), name);
        assert_eq!(
            truncate_filename(&"é".repeat(40), 30),
            format!("{}...", "é".repeat(27))
        );
        assert_eq!(truncate_filename("日本語のファイル名.mkv", 5), "日本...");
        assert_eq!(truncate_filename("日本語", 2), "日本");
    }

    // ── hdr_type_label ─────────────────────────────────────────

    #[test]
    fn test_hdr_label_sdr() {
        let item = make_item("/a.mkv", "hevc", 8.0, 60.0, 60_000_000);
        assert_eq!(hdr_type_label(&item), "SDR");
    }

    #[test]
    fn test_hdr_label_hdr10() {
        let item = make_hdr_item("/a.mkv", "hevc", 40.0, 60.0);
        assert_eq!(hdr_type_label(&item), "HDR10");
    }

    #[test]
    fn test_hdr_label_dv_profiles() {
        for (profile, expected) in [(5, "DV5"), (7, "DV7"), (8, "DV8")] {
            let mut item = make_hdr_item("/a.mkv", "hevc", 40.0, 60.0);
            item.probe.dovi_profile = Some(profile);
            assert_eq!(hdr_type_label(&item), expected);
        }
    }

    /// A tonemap cannot be applied to a copy, so the plan must not say Copy.
    #[test]
    fn dry_run_re_encodes_hdr_to_sdr() {
        let args = cli::CliArgs::parse_from(["histv-cli", "--dry-run", "--no-hdr", "a.mkv"]);
        let item = make_hdr_item("a.mkv", "hevc", 1.0, 60.0);
        let decisions = compute_decisions(&[&item], &args, &[]);
        assert!(!matches!(decisions[0], EncodeDecision::Copy));
    }

    #[test]
    fn test_hdr_label_hdr10plus() {
        let mut item = make_hdr_item("/a.mkv", "hevc", 40.0, 60.0);
        item.probe.has_hdr10plus = true;
        assert_eq!(hdr_type_label(&item), "HDR10+");
    }

    #[test]
    fn test_hdr_label_hlg() {
        let mut item = make_hdr_item("/a.mkv", "hevc", 40.0, 60.0);
        item.probe.color_transfer = "arib-std-b67".to_string();
        assert_eq!(hdr_type_label(&item), "HLG");
    }

    // ── target_bitrate_label ───────────────────────────────────

    #[test]
    fn test_target_label_copy() {
        assert_eq!(target_bitrate_label(&EncodeDecision::Copy), "Copy");
    }

    #[test]
    fn test_target_label_vbr() {
        let label = target_bitrate_label(&EncodeDecision::Vbr {
            target_bps: 4_000_000,
            peak_bps: 6_000_000,
        });
        assert_eq!(label, "4.0/6.0Mbps (VBR)");
    }

    #[test]
    fn test_target_label_cqp() {
        let label = target_bitrate_label(&EncodeDecision::Cqp { qi: 20, qp: 22 });
        assert_eq!(label, "CQP (20/22)");
    }

    #[test]
    fn test_target_label_crf() {
        let label = target_bitrate_label(&EncodeDecision::Crf {
            crf: 20,
            qi_fallback: 20,
            qp_fallback: 22,
        });
        assert_eq!(label, "CRF 20");
    }

    // ── source_bitrate_label ───────────────────────────────────

    #[test]
    fn test_source_label_normal() {
        let item = make_item("/a.mkv", "hevc", 8.5, 60.0, 60_000_000);
        assert_eq!(source_bitrate_label(&item), "8.50Mbps");
    }

    #[test]
    fn test_source_label_zero() {
        let item = make_item("/a.mkv", "hevc", 0.0, 60.0, 0);
        assert_eq!(source_bitrate_label(&item), "-");
    }

    // ── format_estimated_size ──────────────────────────────────

    #[test]
    fn test_estimate_copy() {
        let item = make_item("/a.mkv", "hevc", 2.0, 60.0, 15_000_000);
        assert_eq!(
            format_estimated_size(&item, &EncodeDecision::Copy),
            "15.0MB"
        );
    }

    #[test]
    fn test_estimate_vbr_is_an_upper_bound() {
        let mut item = make_item("/a.mkv", "hevc", 10.0, 100.0, 125_000_000);
        item.probe.audio_streams = vec![histv_lib::queue::AudioStreamInfo {
            index: 0,
            codec: "aac".into(),
            bitrate_kbps: 160,
            channels: 2,
            channel_layout: String::new(),
        }];
        let vbr = EncodeDecision::Vbr {
            target_bps: 4_000_000,
            peak_bps: 6_000_000,
        };
        // (4_000_000 + 160_000) * 100 / 8 = 52_000_000
        assert_eq!(format_estimated_size(&item, &vbr), "≤ 52.0MB");
        let no_duration = make_item("/a.mkv", "hevc", 10.0, 0.0, 125_000_000);
        assert_eq!(format_estimated_size(&no_duration, &vbr), "-");
    }

    #[test]
    fn test_estimate_quality_based_is_variable() {
        let item = make_item("/a.mkv", "hevc", 10.0, 60.0, 75_000_000);
        assert_eq!(
            format_estimated_size(&item, &EncodeDecision::Cqp { qi: 20, qp: 22 }),
            "Variable"
        );
        let crf = EncodeDecision::Crf {
            crf: 20,
            qi_fallback: 20,
            qp_fallback: 22,
        };
        assert_eq!(format_estimated_size(&item, &crf), "Variable");
    }

    #[test]
    fn test_estimate_zero_source() {
        let item = make_item("/a.mkv", "hevc", 10.0, 60.0, 0);
        assert_eq!(format_estimated_size(&item, &EncodeDecision::Copy), "-");
    }

    // ── merge_job_into_args ────────────────────────────────────

    #[test]
    fn test_merge_job_adds_files() {
        let mut args = cli::CliArgs::parse_from(["histv-cli", "a.mkv"]);
        let job = cli::JobFile {
            files: vec!["b.mkv".into(), "c.mkv".into()],
            ..Default::default()
        };
        merge_job_into_args(&mut args, &job);
        assert_eq!(args.inputs.len(), 3);
    }

    #[test]
    fn test_merge_job_applies_settings() {
        let mut args = cli::CliArgs::parse_from(["histv-cli", "a.mkv"]);
        let job = cli::JobFile {
            bitrate: Some(8.0),
            codec: Some("h264".into()),
            threads: Some(4),
            precision_mode: Some(true),
            ..Default::default()
        };
        merge_job_into_args(&mut args, &job);
        assert_eq!(args.bitrate, 8.0);
        assert!(matches!(args.codec, cli::CodecFamily::H264));
        assert_eq!(args.threads, 4);
        assert!(args.precision_mode);
    }

    #[test]
    fn test_merge_job_clamps_qp() {
        let mut args = cli::CliArgs::parse_from(["histv-cli", "a.mkv"]);
        let job = cli::JobFile {
            qp_i: Some(999),
            qp_p: Some(100),
            crf: Some(200),
            threads: Some(999),
            ..Default::default()
        };
        merge_job_into_args(&mut args, &job);
        assert_eq!(args.qp_i, 51);
        assert_eq!(args.qp_p, 51);
        assert_eq!(args.crf, 51);
        assert_eq!(args.threads, 64);
    }

    #[test]
    fn test_merge_job_empty_no_change() {
        let mut args = cli::CliArgs::parse_from(["histv-cli", "a.mkv"]);
        let original_bitrate = args.bitrate;
        let job = cli::JobFile::default();
        merge_job_into_args(&mut args, &job);
        assert_eq!(args.bitrate, original_bitrate);
    }

    #[test]
    fn test_merge_job_hdr_flag() {
        let mut args = cli::CliArgs::parse_from(["histv-cli", "a.mkv"]);
        let job = cli::JobFile {
            hdr: Some(true),
            ..Default::default()
        };
        merge_job_into_args(&mut args, &job);
        assert!(args.hdr);
        assert!(!args.no_hdr);
    }

    #[test]
    fn test_merge_job_invalid_codec_ignored() {
        let mut args = cli::CliArgs::parse_from(["histv-cli", "a.mkv"]);
        let job = cli::JobFile {
            codec: Some("invalid_codec".into()),
            ..Default::default()
        };
        merge_job_into_args(&mut args, &job);
        // Should remain at default (auto)
        assert!(matches!(args.codec, cli::CodecFamily::Auto));
    }

    #[test]
    fn an_unusable_device_is_an_error() {
        use encoder::DeviceProblem;
        let working = [EncoderInfo {
            name: "hevc_nvenc".into(),
            codec_family: "hevc".into(),
            is_hardware: true,
        }];
        let error = |argv: &[&str], problem: Option<DeviceProblem>| {
            let args = cli::CliArgs::parse_from([&["histv-cli"], argv, &["a.mkv"]].concat());
            device_error(&args, problem.as_ref(), &working)
        };
        assert_eq!(error(&[], None), None);
        let device = ["--device", "13:00.0"];
        assert_eq!(error(&device, None), None);
        assert!(error(&device, Some(DeviceProblem::Absent))
            .unwrap()
            .contains("13:00.0"));
        let card = DeviceProblem::CannotEncode("AMD Raphael".into());
        assert!(error(&device, Some(card)).unwrap().contains("AMD Raphael"));
        let forced = |e| error(&["--device", "13:00.0", "-e", e], None);
        assert_eq!(forced("hevc_nvenc"), None);
        assert_eq!(forced("libx265"), None);
        assert!(forced("av1_vaapi").is_some());
    }

    // ── resolve_encoder ────────────────────────────────────────

    #[test]
    fn test_resolve_encoder_forced() {
        let args = cli::CliArgs::parse_from(["histv-cli", "-e", "hevc_nvenc", "a.mkv"]);
        let encoders = default_encoders();
        assert_eq!(resolve_encoder(&args, &encoders), "hevc_nvenc");
    }

    #[test]
    fn test_resolve_encoder_auto_hevc() {
        let args = cli::CliArgs::parse_from(["histv-cli", "a.mkv"]);
        let encoders = default_encoders();
        let result = resolve_encoder(&args, &encoders);
        // Should find an HEVC encoder from the list or fall back to libx265
        assert!(
            result.contains("hevc") || result.contains("x265") || result.contains("265"),
            "Expected HEVC encoder, got: {result}"
        );
    }

    #[test]
    fn test_resolve_encoder_compat_h264() {
        let args = cli::CliArgs::parse_from(["histv-cli", "--compat", "a.mkv"]);
        let encoders = default_encoders();
        let result = resolve_encoder(&args, &encoders);
        assert!(
            result.contains("264") || result.contains("h264"),
            "Compat mode should select H.264 encoder, got: {result}"
        );
    }

    #[test]
    fn test_resolve_encoder_empty_list_fallback() {
        let args = cli::CliArgs::parse_from(["histv-cli", "a.mkv"]);
        let result = resolve_encoder(&args, &[]);
        // Should fall back to software encoder
        assert_eq!(result, "libx265");
    }
    fn hw_and_sw_encoders() -> Vec<EncoderInfo> {
        let e = |n: &str, f: &str, hw: bool| EncoderInfo {
            name: n.into(),
            codec_family: f.into(),
            is_hardware: hw,
        };
        // Detection order: software inside the table loop, hardware after
        // its test encode, in table order.
        vec![
            e("libx265", "hevc", false),
            e("libx264", "h264", false),
            e("hevc_vaapi", "hevc", true),
            e("hevc_vulkan", "hevc", true),
            e("h264_vaapi", "h264", true),
        ]
    }

    #[test]
    fn test_resolve_encoder_auto_prefers_first_hw() {
        let args = cli::CliArgs::parse_from(["histv-cli", "a.mkv"]);
        assert_eq!(resolve_encoder(&args, &hw_and_sw_encoders()), "hevc_vaapi");
        let compat = cli::CliArgs::parse_from(["histv-cli", "--compat", "a.mkv"]);
        assert_eq!(
            resolve_encoder(&compat, &hw_and_sw_encoders()),
            "h264_vaapi"
        );
    }

    #[test]
    fn test_resolve_encoder_precision_shows_sw() {
        let args = cli::CliArgs::parse_from(["histv-cli", "--precision", "a.mkv"]);
        assert_eq!(resolve_encoder(&args, &hw_and_sw_encoders()), "libx265");
    }

    #[test]
    fn cli_auto_does_not_force_sw() {
        let args = cli::CliArgs::parse_from(["histv-cli", "a.mkv"]);
        assert_eq!(batch_video_encoder(&args), "auto");
        let forced = cli::CliArgs::parse_from(["histv-cli", "-e", "hevc_vulkan", "a.mkv"]);
        assert_eq!(batch_video_encoder(&forced), "hevc_vulkan");
    }
    #[test]
    fn dry_run_says_which_originals_are_kept() {
        assert_eq!(
            kept_originals_line(2, true, false, "").as_deref(),
            Some("2 files would lose Dolby Vision or HDR10+ if re-encoded: replace mode does not convert them")
        );
        assert_eq!(
            kept_originals_line(1, false, true, "").as_deref(),
            Some("1 file would lose Dolby Vision or HDR10+ if re-encoded: --delete-source keeps its original")
        );
        assert_eq!(kept_originals_line(2, false, false, ""), None);
        assert_eq!(kept_originals_line(0, true, true, ""), None);
        let line =
            |replace, delete, choice| kept_originals_line(1, replace, delete, choice).unwrap();
        assert!(line(true, false, "convert").ends_with("--data-loss convert replaces it"));
        assert!(line(false, true, "convert").ends_with("--data-loss convert deletes its original"));
        assert!(line(true, false, "keep")
            .ends_with("--data-loss keep writes a new file and keeps the original"));
        assert!(line(true, false, "skip").ends_with("--data-loss skip leaves it alone"));
    }

    // ── dovi_warning_lines ─────────────────────────────────────

    fn range(compat: bool, preserve_hdr: bool) -> encoder::OutputRange {
        encoder::OutputRange {
            compat,
            preserve_hdr,
        }
    }

    #[test]
    fn dry_run_warns_once_per_reason_for_profile5_converted_to_sdr() {
        let caps = encoder::FfmpegCaps::default();
        let lines = dovi_warning_lines(
            &[(5, false, false), (5, false, false), (8, false, false)],
            &caps,
            true,
            true,
            range(true, true),
        );
        assert_eq!(
            lines,
            vec![
                "2 Dolby Vision files will be converted to SDR (profile 5 has no HDR10 layer, so SDR colours will probably be wrong; drop --compat)"
            ]
        );
    }

    /// x265 cannot code 8.1 without mastering display metadata, so without
    /// MP4Box such a file loses Dolby Vision whatever ffmpeg can do.
    #[test]
    fn dry_run_needs_mp4box_where_x265_refuses() {
        let caps = encoder::FfmpegCaps {
            dovi_x265: true,
            ..Default::default()
        };
        let lines = |refused| {
            dovi_warning_lines(
                &[(8, false, refused)],
                &caps,
                true,
                false,
                range(false, true),
            )
        };
        assert!(lines(false).is_empty());
        assert_eq!(
            lines(true),
            ["1 Dolby Vision file will fall back to HDR10 (MP4Box not found)"]
        );
    }

    #[test]
    fn dry_run_names_no_hdr_and_both_flags() {
        let caps = encoder::FfmpegCaps::default();
        let one = |out| dovi_warning_lines(&[(5, false, false)], &caps, true, true, out);
        assert!(one(range(false, false))[0].ends_with("; drop --no-hdr)"));
        assert!(one(range(true, false))[0].ends_with("; drop --compat and --no-hdr)"));
        assert!(one(range(true, false))[0].starts_with("1 Dolby Vision file will"));
    }

    #[test]
    fn dry_run_has_no_sdr_warning_for_other_profiles_copies_or_kept_hdr() {
        let caps = encoder::FfmpegCaps::default();
        let sdr = |items: &[(u8, bool, bool)], out| {
            dovi_warning_lines(items, &caps, true, true, out)
                .iter()
                .any(|l| l.contains("converted to SDR"))
        };
        assert!(!sdr(
            &[(8, false, false), (7, false, false), (10, false, false)],
            range(true, true)
        ));
        assert!(!sdr(&[(5, true, false)], range(false, false)));
        assert!(!sdr(&[(5, false, false)], range(false, true)));
    }

    #[test]
    fn dry_run_keeps_the_hdr10_fallback_lines() {
        // No native Dolby Vision, HDR kept: profile 5 and 8 fall back.
        let caps = encoder::FfmpegCaps::default();
        let lines = dovi_warning_lines(
            &[(5, false, false), (8, false, false)],
            &caps,
            false,
            false,
            range(false, true),
        );
        assert_eq!(lines.len(), 2);
        assert!(lines
            .iter()
            .all(|l| l.contains("will fall back to HDR10 (")));
        assert!(lines
            .iter()
            .any(|l| l.contains("profile 5 has no HDR10 layer")));
        // Profile 8 under Compatibility mode keeps the line it had.
        let p8 = dovi_warning_lines(&[(8, false, false)], &caps, false, false, range(true, true));
        assert_eq!(
            p8,
            vec!["1 Dolby Vision file will fall back to HDR10 (this ffmpeg has no native Dolby Vision coding)"]
        );
    }
}
