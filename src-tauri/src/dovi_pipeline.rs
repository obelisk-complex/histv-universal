//! Dolby Vision RPU extract/inject pipeline.
//!
//! Tier 1 (full DV preservation) flow:
//! 1. Pre-encode: demux source to raw HEVC, extract RPU NALUs via `dolby_vision` crate
//! 2. Normal ffmpeg encode (unchanged)
//! 3. Post-encode: demux encoded output to raw HEVC, inject RPUs back, mux with MP4Box
//!
//! All bitstream processing uses streaming I/O via `hevc_utils::NalReader`
//! to avoid loading multi-gigabyte files into memory.

#[cfg(feature = "dovi")]
use dolby_vision::rpu::dovi_rpu::DoviRpu;
#[cfg(feature = "dovi")]
use dolby_vision::rpu::ConversionMode;

use std::path::{Path, PathBuf};

use crate::events::EventSink;
use crate::ffmpeg as ffbin;
use crate::hevc_utils;

/// Extracted RPU data from a source file, ready for injection after re-encode.
pub struct ExtractedRpus {
    /// One RPU per frame, in decode order. Only the RPU payload is stored
    /// (a few hundred bytes each), not the full video bitstream.
    pub rpus: Vec<Vec<u8>>,
    /// DV profile of the source.
    pub source_profile: u8,
    /// Whether profile conversion to 8.1 was applied.
    pub converted_to_81: bool,
    /// Base-layer compatibility id of the source (8.1 PQ, 8.2 SDR, 8.4 HLG).
    pub source_compat: Option<u8>,
    /// Some RPUs were not read, converted or matched to their pictures.
    pub incomplete: bool,
}

/// Result of the full DV pipeline (inject + MP4Box packaging).
pub struct DoviPipelineResult {
    pub output_path: PathBuf,
    pub success: bool,
    /// RPUs were injected in decode order without a check against the
    /// pictures.
    pub order_unverified: bool,
    pub message: String,
}

// ── RPU Extraction ────────────────────────────────────────────────

/// Extract RPU data from a source video file.
///
/// Demuxes the HEVC bitstream via ffmpeg, then streams through NAL units
/// to collect RPU data. Only RPU payloads are held in memory (typically
/// a few hundred bytes per frame), not the full bitstream.
#[cfg(feature = "dovi")]
pub async fn extract_rpus(
    source_path: &Path,
    dovi_profile: u8,
    dovi_bl_compat_id: Option<u8>,
    sink: &dyn EventSink,
) -> Result<ExtractedRpus, String> {
    let temp_dir = hevc_utils::make_tempdir("histv_dovi_", source_path.parent())?;
    let raw_hevc = temp_dir.path().join("source.h265");

    sink.log("  DV: Extracting HEVC bitstream from source...");
    hevc_utils::demux_to_annexb(source_path, &raw_hevc, sink, "DV").await?;

    // Stream through the bitstream, collecting only RPU NAL units
    sink.log("  DV: Parsing RPU data from bitstream (streaming)...");
    let nalu_data = hevc_utils::extract_nalus_filtered(&raw_hevc, |nalu| {
        nalu.nal_type == hevc_utils::HEVC_NAL_UNSPEC62
    })
    .map_err(|e| format!("Failed to read bitstream: {e}"))?;

    // RPUs sit in decode order; the encoder reorders pictures its own way,
    // so they are matched to pictures by display position.
    let source_order = hevc_utils::display_order_guarded(&raw_hevc).await;

    // TempDir dropped here — large demuxed file cleaned up automatically
    drop(temp_dir);

    if nalu_data.is_empty() {
        return Err("No DV RPU NAL units found in bitstream".to_string());
    }

    // Convert profiles without an HDR10 fallback layer to Profile 8.1.
    // Profile 5: single-layer DV, no HDR10 base — non-DV players get nothing.
    // Profile 7 (compat_id=0): dual-layer DV, no HDR10 fallback in base.
    // Converting to 8.1 gives both DV and HDR10 compatibility in the output.
    let needs_conversion = dovi_profile == 5
        || (dovi_profile == 7 && dovi_bl_compat_id.map(|id| id == 0).unwrap_or(true));

    let mut rpu_payloads: Vec<Vec<u8>> = Vec::with_capacity(nalu_data.len());
    let mut conversion_applied = false;
    let mut incomplete = false;

    for (i, nalu) in nalu_data.iter().enumerate() {
        match DoviRpu::parse_unspec62_nalu(nalu) {
            Ok(mut rpu) => {
                if needs_conversion {
                    if let Err(e) = rpu.convert_with_mode(ConversionMode::To81) {
                        incomplete = true;
                        if i == 0 {
                            sink.log(&format!("  DV: Profile conversion warning: {e}"));
                        }
                    } else {
                        conversion_applied = true;
                    }
                }

                match rpu.write_hevc_unspec62_nalu() {
                    Ok(bytes) => rpu_payloads.push(bytes),
                    Err(e) => {
                        incomplete = true;
                        if i == 0 {
                            sink.log(&format!("  DV: RPU write error at frame {i}: {e}"));
                        }
                        rpu_payloads.push(nalu.clone());
                    }
                }
            }
            Err(e) => {
                incomplete = true;
                if i == 0 {
                    sink.log(&format!("  DV: RPU parse error at frame {i}: {e}"));
                }
                rpu_payloads.push(nalu.clone());
            }
        }
    }

    let rpu_payloads = match source_order {
        Ok(order) => hevc_utils::decode_to_display(rpu_payloads, &order).unwrap_or_else(|p| {
            incomplete = true;
            sink.log(&format!(
                "  DV: Warning: {} RPUs for {} pictures - keeping decode order",
                p.len(),
                order.len()
            ));
            p
        }),
        Err(e) => {
            incomplete = true;
            sink.log(&format!(
                "  DV: Warning: could not read picture order ({e}) - keeping decode order"
            ));
            rpu_payloads
        }
    };

    let count = rpu_payloads.len();
    sink.log(&format!(
        "  DV: Extracted {} RPU{} (profile {}{})",
        count,
        if count == 1 { "" } else { "s" },
        dovi_profile,
        if conversion_applied { " → 8.1" } else { "" },
    ));

    Ok(ExtractedRpus {
        rpus: rpu_payloads,
        source_profile: dovi_profile,
        converted_to_81: conversion_applied,
        source_compat: dovi_bl_compat_id,
        incomplete,
    })
}

// ── RPU Injection + MP4Box Packaging ──────────────────────────────

/// Inject RPUs into an encoded HEVC file and package as DV-flagged MP4.
///
/// Uses streaming I/O: reads the encoded bitstream through a `NalReader`
/// and writes the injected bitstream through a `NalWriter`, so peak memory
/// is bounded by the largest single NAL unit (typically a few MB) rather
/// than the full file size.
#[cfg(feature = "dovi")]
pub async fn inject_and_package(
    encoded_path: &Path,
    original_source: &Path,
    final_mp4_path: &Path,
    rpus: &ExtractedRpus,
    sink: &dyn EventSink,
) -> Result<DoviPipelineResult, String> {
    // Pre-check: the DV pipeline creates temp files totalling ~2x the encoded
    // video size (demuxed HEVC + injected HEVC). Verify the temp partition
    // has enough space before starting.
    let encoded_size = std::fs::metadata(encoded_path)
        .map(|m| m.len())
        .unwrap_or(0);
    let needed = encoded_size.saturating_mul(3); // 2x video + margin for MP4Box

    // Place temp files near the output (avoids flatpak tmpfs and cross-device copies)
    let near = final_mp4_path.parent().unwrap_or(Path::new("."));
    if let Some((_total, free)) = crate::disk_monitor::partition_free_space(near) {
        if free < needed {
            return Err(format!(
                "Insufficient space for DV packaging: need ~{:.0}MB, \
                 only {:.0}MB free on {}",
                needed as f64 / 1_000_000.0,
                free as f64 / 1_000_000.0,
                near.display(),
            ));
        }
    }

    let temp_dir = hevc_utils::make_tempdir("histv_dovi_inject_", Some(near))?;

    // Step 1: Demux encoded output to raw HEVC
    let encoded_hevc = temp_dir.path().join("encoded.h265");
    sink.log("  DV: Extracting encoded HEVC bitstream...");
    hevc_utils::demux_to_annexb(encoded_path, &encoded_hevc, sink, "DV inject").await?;

    // The encoded picture order maps each output picture to the RPU of the
    // same display position.
    let output_order = match hevc_utils::display_order_guarded(&encoded_hevc).await {
        Ok(o) if o.len() == rpus.rpus.len() => Some(o),
        Ok(o) => {
            sink.log(&format!(
                "  DV: Warning: {} pictures for {} RPUs - injecting in decode order",
                o.len(),
                rpus.rpus.len()
            ));
            None
        }
        Err(e) => {
            sink.log(&format!(
                "  DV: Warning: could not read picture order ({e}) - injecting in decode order"
            ));
            None
        }
    };
    let order_unverified = output_order.is_none();
    let output_order = output_order.as_deref();

    // Step 2: Stream through encoded bitstream, inject RPU NALUs
    //
    // Frame boundaries are detected via `first_slice_segment_in_pic_flag`
    // (not AUDs, which libx265 doesn't emit by default). When we see the
    // start of a new picture — either a VCL NAL with first_slice=1 or a
    // non-VCL NAL after VCL NALs — we inject the RPU for the previous
    // picture before writing the current NAL.
    sink.log("  DV: Injecting RPU data into encoded bitstream (streaming)...");
    let injected_hevc = temp_dir.path().join("injected.h265");
    let rpu_count = rpus.rpus.len();
    let mut rpu_index: usize = 0;
    let mut in_frame = false;
    let rpus_ref = &rpus.rpus;

    // NAL diagnostics to help debug bitstream issues (e.g. VAAPI producing
    // unexpected NAL structure that corrupts on RPU injection).
    let mut nal_diag = hevc_utils::NalDiagnostics::new();

    if let Err(e) =
        hevc_utils::transform_bitstream(&encoded_hevc, &injected_hevc, |nalu, writer| {
            nal_diag.observe(nalu, in_frame);

            let is_new_picture = nalu.is_first_slice_of_picture();
            let is_non_vcl_after_vcl = in_frame && !nalu.is_vcl();

            // Inject RPU at picture boundary (end of previous frame's access unit)
            if (is_new_picture || is_non_vcl_after_vcl) && in_frame && rpu_index < rpus_ref.len() {
                writer.write_nalu(&rpus_ref[hevc_utils::display_index(output_order, rpu_index)])?;
                rpu_index += 1;
                in_frame = false;
            }

            writer.write_nalu(&nalu.data)?;

            if nalu.is_vcl() {
                in_frame = true;
            }
            Ok(())
        })
    {
        return Err(format!("RPU injection failed: {e}"));
    }

    // Inject any remaining RPUs if the stream ends mid-frame
    if in_frame && rpu_index < rpus_ref.len() {
        use std::io::Write;
        let mut f = std::fs::OpenOptions::new()
            .append(true)
            .open(&injected_hevc)
            .map_err(|e| format!("Could not append trailing RPU: {e}"))?;
        while rpu_index < rpus_ref.len() {
            f.write_all(&hevc_utils::START_CODE)
                .and_then(|_| {
                    f.write_all(&rpus_ref[hevc_utils::display_index(output_order, rpu_index)])
                })
                .map_err(|e| format!("Write error: {e}"))?;
            rpu_index += 1;
        }
    }

    // Delete the large intermediate encoded.h265 now that injection is done
    let _ = std::fs::remove_file(&encoded_hevc);

    if rpu_index < rpu_count {
        return Err(format!(
            "RPU count mismatch: {} RPUs extracted but only {} frames in encoded output. \
             DV metadata would be incomplete - falling back to HDR10.",
            rpu_count, rpu_index,
        ));
    }
    sink.log(&format!(
        "  DV: Injected {} RPUs into encoded bitstream ({} NALUs: {} first-slice, {} non-VCL-after-VCL)",
        rpu_index, nal_diag.total(), nal_diag.first_slice_count(), nal_diag.non_vcl_after_vcl_count(),
    ));
    sink.log(&format!("  DV: NAL types: {}", nal_diag.type_summary()));

    // Step 3: Extract audio from original source
    let audio_aac = temp_dir.path().join("audio.aac");
    let mut extract = ffbin::ffmpeg_command();
    extract
        .args([
            "-y",
            "-i",
            &original_source.to_string_lossy(),
            "-vn",
            "-sn",
            "-c:a",
            "copy",
            &audio_aac.to_string_lossy(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let has_audio = match crate::suspend::helper_output(&mut extract).await {
        Ok(o) => {
            if !o.status.success() {
                let stderr = String::from_utf8_lossy(&o.stderr);
                sink.log(&format!("  DV audio extract stderr: {stderr}"));
            }
            o.status.success()
        }
        Err(_) => false,
    };

    // Step 4: Package with MP4Box
    sink.log("  DV: Packaging with MP4Box (DV container flags)...");

    let (dv_profile_num, dv_compat) = dv_profile_mapping(
        rpus.source_profile,
        rpus.source_compat,
        rpus.converted_to_81,
    );

    let dv_profile_str = format!("dvhe.{:02}.{:02}", dv_profile_num, dv_compat);

    // GPAC 26.02 syntax: `:dvp=PROFILE.COMPAT` replaces the old
    // `:dv-profile=` / `:dv-bl-signal-comp-id=` flags.
    // Do NOT set :bitdepth here — GPAC's :bitdepth sets the per-component
    // bit depth in the hvcC box. Using :bitdepth=30 (intended as 10×3
    // channels total) writes 30 bits per channel, causing decoders to
    // misinterpret 10-bit HEVC as 30-bit and render solid green frames.
    // GPAC 26.02 reads the correct profile and bit depth from the SPS in
    // the raw HEVC bitstream, so the override is unnecessary.
    //
    // Set :colr. Without it, MP4Box does not carry the colour information of
    // the SPS VUI to the container, and DV players see "unknown" colour
    // primaries and transfer, producing green or red frames.
    // GPAC :colr syntax: nclc,P,T,M (CICP numeric codes).
    let dv_colour = format!("nclc,{}", dv_colr(dv_compat));
    // MP4Box starts a new file, which has none of the source's tags.
    let tags = crate::tags::read(original_source).await?;
    let video = tags.of('v').next();
    let audio = tags.of('a').next();
    let language = |track: Option<&crate::tags::Track>| {
        track
            .map(|t| t.code())
            .filter(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphabetic()))
            .unwrap_or_else(|| "und".into())
    };
    let mut mp4box_args: Vec<String> = vec![
        "-add".into(),
        format!(
            "{}#video:hdlr=vide:lang={}:group=1:dvp={}.{}:colr={}",
            injected_hevc.display(),
            language(video),
            dv_profile_num,
            dv_compat,
            dv_colour,
        ),
    ];

    if has_audio && audio_aac.exists() {
        mp4box_args.push("-add".into());
        mp4box_args.push(format!(
            "{}#audio:hdlr=soun:lang={}:group=2",
            audio_aac.display(),
            language(audio)
        ));
    }

    // Track IDs in the new file: the video is 1 and the sound 2.
    for (id, track) in [(1, video), (2, audio)] {
        let name = track.map_or("", |t| t.name(tags.mp4));
        if !name.is_empty() {
            mp4box_args.extend(["-name".into(), format!("{id}={name}")]);
        }
    }
    if let Some(time) = tags.recorded().and_then(crate::tags::mp4box_time) {
        mp4box_args.extend(["-time".into(), time]);
    }
    let file_tags = crate::tags::mp4box_tags(&tags);
    if !file_tags.is_empty() {
        let path = temp_dir.path().join("tags.txt");
        std::fs::write(&path, file_tags).map_err(|e| format!("Could not keep the tags: {e}"))?;
        mp4box_args.extend(["-itags".into(), path.to_string_lossy().into_owned()]);
    }

    mp4box_args.push("-brand".into());
    mp4box_args.push("mp42isom".into());
    mp4box_args.push("-ab".into());
    mp4box_args.push("dby1".into());
    mp4box_args.push("-no-iod".into());
    mp4box_args.push("-enable".into());
    mp4box_args.push("1".into());
    mp4box_args.push("-new".into());
    mp4box_args.push(final_mp4_path.to_string_lossy().to_string());

    let mut package = crate::dovi_tools::mp4box_command();
    package
        // "-time" above is read as local time.
        .env("TZ", "UTC")
        .args(&mp4box_args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let mp4box_output = crate::suspend::helper_output(&mut package)
        .await
        .map_err(|e| format!("Failed to launch MP4Box: {e}"))?;

    drop(temp_dir); // clean up temp files before checking result

    if !mp4box_output.status.success() {
        let stderr = String::from_utf8_lossy(&mp4box_output.stderr);
        let err_detail = stderr
            .lines()
            .filter(|l| l.contains("Error") || l.contains("Failure") || l.contains("must indicate"))
            .collect::<Vec<_>>()
            .join("; ");
        let msg = if err_detail.is_empty() {
            "MP4Box packaging failed - falling back to HDR10".to_string()
        } else {
            format!("MP4Box failed: {} - falling back to HDR10", err_detail)
        };
        sink.log(&format!("  DV: {}", msg));
        return Ok(DoviPipelineResult {
            output_path: final_mp4_path.to_path_buf(),
            success: false,
            order_unverified,
            message: msg,
        });
    }

    hevc_utils::check_remux(encoded_path, final_mp4_path).await?;

    sink.log(&format!(
        "  DV: Packaged as {} (profile {})",
        final_mp4_path.display(),
        dv_profile_str,
    ));

    Ok(DoviPipelineResult {
        output_path: final_mp4_path.to_path_buf(),
        success: true,
        order_unverified,
        message: format!("Dolby Vision preserved ({})", dv_profile_str),
    })
}

/// Put `source`'s cover and chapters into the finished package. MP4Box writes
/// them: a pass through ffmpeg can rewrite what it set for Dolby Vision. The
/// package is left as it was if this fails or its record changes.
pub(crate) async fn carry_cover_and_chapters(
    source: &Path,
    package: &Path,
    control: &dyn crate::events::BatchControl,
) -> Result<(), String> {
    let chapters = crate::tags::read(source).await?.chapters;
    let cover = crate::covers::first_image(source, package, control).await?;
    if cover.is_none() && chapters.is_empty() {
        return Ok(());
    }
    let mut args: Vec<std::ffi::OsString> = Vec::new();
    if let Some((image, _)) = &cover {
        let mut tag = std::ffi::OsString::from("cover=");
        tag.push(image);
        args.extend(["-itags".into(), tag]);
    }
    let (list, _list_guard) = crate::covers::scratch(package, "txt");
    if !chapters.is_empty() {
        std::fs::write(&list, mp4box_chapters(&chapters))
            .map_err(|e| format!("could not write the chapter list: {e}"))?;
        args.extend(["-chap".into(), list.clone().into_os_string()]);
    }
    let (rebuilt, _rebuilt_guard) = crate::covers::scratch(package, "mp4");
    let mut cmd = crate::dovi_tools::mp4box_command();
    cmd.args(args)
        .arg(package)
        .arg("-out")
        .arg(&rebuilt)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null());
    let done = crate::suspend::scope(control, crate::suspend::helper_output(&mut cmd))
        .await
        .map_err(|e| format!("MP4Box: {e}"))?;
    if !done.status.success() {
        return Err("MP4Box failed".into());
    }
    let record = crate::probe::dovi_record_of(package).await;
    if crate::probe::dovi_record_of(&rebuilt).await != record {
        return Err("MP4Box changed the Dolby Vision record".into());
    }
    std::fs::rename(&rebuilt, package).map_err(|e| format!("could not replace the package: {e}"))
}

/// `chapters` as a list MP4Box reads.
fn mp4box_chapters(chapters: &[crate::tags::Chapter]) -> String {
    let mut text = String::new();
    for (n, chapter) in chapters.iter().enumerate() {
        let ms = (chapter.start * 1000.0).round().max(0.0) as u64;
        let (h, m, s) = (ms / 3_600_000, ms / 60_000 % 60, ms / 1000 % 60);
        let title = chapter.title.replace(['\r', '\n'], " ");
        let n = n + 1;
        text.push_str(&format!(
            "CHAPTER{n}={h:02}:{m:02}:{s:02}.{:03}\nCHAPTER{n}NAME={title}\n",
            ms % 1000
        ));
    }
    text
}

/// Determine whether a DV profile requires conversion to 8.1.
pub fn needs_profile_conversion(dovi_profile: u8, dovi_bl_compat_id: Option<u8>) -> bool {
    dovi_profile == 5 || (dovi_profile == 7 && dovi_bl_compat_id.map(|id| id == 0).unwrap_or(true))
}

/// Map source profile + conversion state to (profile_num, compat_id) for MP4Box.
///
/// Profile 8 keeps its base-layer compatibility id (1 HDR10, 2 SDR, 4 HLG);
/// labelling an HLG 8.4 stream as 8.1 tells players the base layer is PQ.
pub fn dv_profile_mapping(
    source_profile: u8,
    source_compat: Option<u8>,
    converted_to_81: bool,
) -> (u8, u8) {
    if converted_to_81 {
        (8, 1)
    } else {
        match source_profile {
            5 => (5, 0),
            7 => (7, 6),
            8 => (
                8,
                source_compat
                    .filter(|c| matches!(c, 1 | 2 | 4))
                    .unwrap_or(1),
            ),
            // The base layer keeps its curve: SDR (profile 4) is not PQ.
            _ => (8, source_compat.filter(|c| matches!(c, 2 | 4)).unwrap_or(1)),
        }
    }
}

/// CICP primaries, transfer and matrix for MP4Box `colr=nclc,..`, from the
/// DV compatibility id: HLG for 8.4, BT.709 for 8.2, BT.2020/PQ otherwise.
pub fn dv_colr(compat: u8) -> &'static str {
    match compat {
        4 => "9,18,9",
        2 => "1,1,1",
        _ => "9,16,9",
    }
}

/// Format the DV profile string for MP4Box container flags.
pub fn dv_profile_string(profile_num: u8, compat: u8) -> String {
    format!("dvhe.{:02}.{:02}", profile_num, compat)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The packaged file is labelled with the curve its base layer has.
    #[test]
    fn a_packaged_hlg_or_sdr_base_is_not_labelled_pq() {
        assert_eq!(dv_colr(4), "9,18,9");
        assert_eq!(dv_colr(2), "1,1,1");
        for compat in [0, 1, 6] {
            assert_eq!(dv_colr(compat), "9,16,9", "{compat}");
        }
    }

    // ── needs_profile_conversion ────────────────────────────────

    #[test]
    fn test_profile5_needs_conversion() {
        assert!(needs_profile_conversion(5, None));
        assert!(needs_profile_conversion(5, Some(0)));
        assert!(needs_profile_conversion(5, Some(1)));
    }

    #[test]
    fn test_profile7_compat0_needs_conversion() {
        assert!(needs_profile_conversion(7, Some(0)));
    }

    #[test]
    fn test_profile7_no_compat_needs_conversion() {
        // None defaults to true (no compat info = assume no HDR10 fallback)
        assert!(needs_profile_conversion(7, None));
    }

    #[test]
    fn test_profile7_nonzero_compat_no_conversion() {
        assert!(!needs_profile_conversion(7, Some(1)));
        assert!(!needs_profile_conversion(7, Some(6)));
    }

    #[test]
    fn test_profile8_no_conversion() {
        assert!(!needs_profile_conversion(8, None));
        assert!(!needs_profile_conversion(8, Some(1)));
    }

    #[test]
    fn test_other_profiles_no_conversion() {
        assert!(!needs_profile_conversion(4, None));
        assert!(!needs_profile_conversion(10, Some(0)));
    }

    // ── dv_profile_mapping ─────────────────────────────────────

    #[test]
    fn test_mapping_converted_to_81() {
        assert_eq!(dv_profile_mapping(5, None, true), (8, 1));
        assert_eq!(dv_profile_mapping(7, None, true), (8, 1));
        assert_eq!(dv_profile_mapping(8, None, true), (8, 1));
    }

    #[test]
    fn test_mapping_profile5_not_converted() {
        assert_eq!(dv_profile_mapping(5, None, false), (5, 0));
    }

    #[test]
    fn test_mapping_profile7_not_converted() {
        assert_eq!(dv_profile_mapping(7, None, false), (7, 6));
    }

    #[test]
    fn test_mapping_profile8_not_converted() {
        assert_eq!(dv_profile_mapping(8, None, false), (8, 1));
    }

    #[test]
    fn test_mapping_unknown_profile_fallback() {
        assert_eq!(dv_profile_mapping(10, None, false), (8, 1));
        assert_eq!(dv_profile_mapping(0, None, false), (8, 1));
    }

    #[test]
    fn test_mapping_keeps_the_base_of_profile_8() {
        assert_eq!(dv_profile_mapping(8, Some(2), false), (8, 2));
        assert_eq!(dv_profile_mapping(8, Some(4), false), (8, 4));
        assert_eq!(dv_profile_mapping(4, Some(2), false), (8, 2));
    }

    // ── dv_profile_string ──────────────────────────────────────

    #[test]
    fn test_profile_string_formatting() {
        assert_eq!(dv_profile_string(8, 1), "dvhe.08.01");
        assert_eq!(dv_profile_string(5, 0), "dvhe.05.00");
        assert_eq!(dv_profile_string(7, 6), "dvhe.07.06");
    }

    #[test]
    fn test_profile_string_zero_padded() {
        assert_eq!(dv_profile_string(1, 2), "dvhe.01.02");
    }
}

// ── Stubs for non-dovi builds ─────────────────────────────────────

#[cfg(not(feature = "dovi"))]
pub async fn extract_rpus(
    _source_path: &Path,
    _dovi_profile: u8,
    _dovi_bl_compat_id: Option<u8>,
    _sink: &dyn EventSink,
) -> Result<ExtractedRpus, String> {
    Err("Dolby Vision support not compiled in (missing 'dovi' feature)".to_string())
}

#[cfg(not(feature = "dovi"))]
pub async fn inject_and_package(
    _encoded_path: &Path,
    _original_source: &Path,
    _final_mp4_path: &Path,
    _rpus: &ExtractedRpus,
    _sink: &dyn EventSink,
) -> Result<DoviPipelineResult, String> {
    Err("Dolby Vision support not compiled in (missing 'dovi' feature)".to_string())
}
