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
    /// One RPU per frame, in display order. Only the RPU payload is stored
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

    let needs_conversion = needs_profile_conversion(dovi_profile);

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

    // Step 3: Find the encoded MP4's audio and subtitle tracks. MP4Box imports
    // them straight from it by track ID, so every track and codec survives
    // (an ADTS side file accepted only AAC and kept only the first track).
    // Not `stream=id`: ffprobe 4.4 prints it as "N/A" for MP4.
    let mut list = ffbin::ffprobe_command();
    list.args([
        "-v",
        "error",
        "-show_entries",
        "stream=index,codec_type,codec_tag_string",
        "-of",
        "csv=p=0",
        &encoded_path.to_string_lossy(),
    ])
    .stdout(std::process::Stdio::piped())
    .stderr(std::process::Stdio::null());
    let probe = crate::suspend::helper_output(&mut list).await;
    let extra_tracks = match probe {
        Ok(o) if o.status.success() => non_video_track_ids(&String::from_utf8_lossy(&o.stdout)),
        _ => {
            sink.log("  DV: could not list the encoded file's tracks - packaging video only");
            Vec::new()
        }
    };

    // Step 4: Package with MP4Box
    sink.log("  DV: Packaging with MP4Box (DV container flags)...");

    let (dv_profile_num, dv_compat) = dv_profile_mapping(
        rpus.source_profile,
        rpus.source_compat,
        rpus.converted_to_81,
    );
    let dv_profile_str = dv_profile_string(dv_profile_num, dv_compat);
    // MP4Box starts a new file, which has no tags; it takes the other tracks'
    // names from the encode itself.
    let kept = crate::tags::read(encoded_path).await?;
    let video = kept.of('v').next();
    let language = video
        .map(|t| t.language.as_str())
        .filter(|l| !l.is_empty() && l.chars().all(|c| c.is_ascii_alphabetic()))
        .unwrap_or("und");
    let mut mp4box_args = mp4box_args(
        &injected_hevc,
        encoded_path,
        &extra_tracks,
        dv_profile_num,
        dv_compat,
        final_mp4_path,
        language,
    );
    let mut extra = Vec::new();
    let name = video.map_or("", |t| t.name(kept.mp4));
    if !name.is_empty() {
        extra.extend(["-name".into(), format!("1={name}")]);
    }
    if let Some(time) = kept.recorded().and_then(crate::tags::mp4box_time) {
        extra.extend(["-time".into(), time]);
    }
    let file_tags = crate::tags::mp4box_tags(&kept);
    if !file_tags.is_empty() {
        let path = temp_dir.path().join("tags.txt");
        std::fs::write(&path, file_tags).map_err(|e| format!("Could not keep the tags: {e}"))?;
        extra.extend(["-itags".into(), path.to_string_lossy().into_owned()]);
    }
    let brand = mp4box_args.iter().position(|a| a == "-brand").unwrap_or(0);
    mp4box_args.splice(brand..brand, extra);

    let mut package = crate::dovi_tools::mp4box_command();
    package
        // "-time" above is read as local time.
        .env("TZ", "UTC")
        .args(&mp4box_args)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let mp4box_output = crate::suspend::helper_output(&mut package)
        .await
        .map_err(|e| format!("Failed to run MP4Box: {e}"))?;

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

    // Where this fails, the completeness check names what is missing.
    if let Err(e) = restore_metadata(final_mp4_path, encoded_path, &kept).await {
        sink.log(&format!(
            "  DV: could not put back the tags and chapters: {e}"
        ));
    }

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

/// MP4Box writes few tags and no chapters. A stream copy puts back what the
/// encode holds: the video from the package, everything else and
/// its metadata from the encode.
async fn restore_metadata(
    packaged: &Path,
    encoded: &Path,
    kept: &crate::tags::Tags,
) -> Result<(), String> {
    let restored = crate::output_install::scratch_path(packaged, "mp4");
    let mut cmd = ffbin::ffmpeg_command();
    cmd.args(["-nostdin", "-v", "error", "-y", "-i"])
        .arg(packaged)
        .arg("-i")
        .arg(encoded)
        .args(["-map", "0:v", "-map", "1:a?", "-map", "1:s?", "-c", "copy"])
        .args(["-map_metadata", "1", "-map_chapters", "1"]);
    // Naming one track's source stops ffmpeg copying the rest unasked.
    for kind in ['v', 'a', 's'] {
        for n in 0..kept.of(kind).count() {
            cmd.arg(format!("-map_metadata:s:{kind}:{n}"))
                .arg(format!("1:s:{kind}:{n}"));
        }
    }
    let flags = kept.of('v').next().map(|t| t.flags.join("+"));
    if let Some(flags) = flags.filter(|f| !f.is_empty()) {
        cmd.args(["-disposition:v:0", &flags]);
    }
    // The tags' own `-movflags` comes last, so that it is the one that holds.
    cmd.args(["-strict", "unofficial", "-movflags", "+faststart"])
        .args(crate::tags::carry_args(kept, true))
        .arg(&restored)
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let result = match crate::suspend::helper_output(&mut cmd).await {
        Ok(out) if out.status.success() => Ok(()),
        Ok(out) => Err(String::from_utf8_lossy(&out.stderr).trim().to_string()),
        Err(e) => Err(e.to_string()),
    };
    // The record is what makes it Dolby Vision: without it the package stays.
    let record = crate::probe::dovi_record_of(packaged).await;
    let result = match result {
        Ok(()) if crate::probe::dovi_record_of(&restored).await != record => {
            Err("the copy lost the Dolby Vision record".to_string())
        }
        Ok(()) => std::fs::rename(&restored, packaged).map_err(|e| e.to_string()),
        failed => failed,
    };
    let _ = std::fs::remove_file(&restored);
    result
}

/// What MP4Box is to import of the non-video streams in ffprobe
/// `-show_entries stream=index,codec_type,codec_tag_string -of csv=p=0`
/// output (`1,audio,mp4a`) for an MP4 that ffmpeg wrote: each track ID
/// (stream index + 1), with `:chap` on the text track ffmpeg keeps the
/// chapters in. Imported without it, that track comes out as subtitles.
pub fn non_video_track_ids(csv: &str) -> Vec<String> {
    csv.lines()
        .filter_map(|line| {
            // Lines can carry trailing empty fields ("1,audio,").
            let mut fields = line.trim().split(',');
            let index: u32 = fields.next()?.parse().ok()?;
            let kind = fields.next()?;
            let chapters = kind == "data" && fields.next() == Some("text");
            let mark = if chapters { ":chap" } else { "" };
            (kind != "video").then(|| format!("{}{mark}", index + 1))
        })
        .collect()
}

/// MP4Box arguments that package the RPU-injected HEVC as Dolby Vision and
/// import `extra_track_ids` (audio, subtitles) from the encoded MP4.
///
/// GPAC syntax `:dvp=PROFILE.COMPAT` (GPAC >= 2.2). No `:bitdepth`: it sets
/// the per-component depth in hvcC, and `30` (meant as 10x3) made decoders
/// render green frames; GPAC reads the depth from the SPS. `:colr` carries
/// BT.2020/PQ (CICP 9,16,9), which MP4Box does not copy from the VUI;
/// without it DV players see unknown colour and show green or red frames.
pub fn mp4box_args(
    injected_hevc: &Path,
    encoded_mp4: &Path,
    extra_track_ids: &[String],
    profile: u8,
    compat: u8,
    out: &Path,
    language: &str,
) -> Vec<String> {
    let mut args: Vec<String> = vec![
        "-add".into(),
        format!(
            "{}#video:hdlr=vide:lang={}:group=1:dvp={}.{}:colr=nclc,{}",
            injected_hevc.display(),
            language,
            profile,
            compat,
            dv_colr(compat),
        ),
    ];
    for id in extra_track_ids {
        args.push("-add".into());
        args.push(format!("{}#trackID={id}", encoded_mp4.display()));
    }
    args.extend(
        [
            "-brand", "mp42isom", "-ab", "dby1", "-no-iod", "-enable", "1", "-new",
        ]
        .iter()
        .map(|s| s.to_string()),
    );
    args.push(out.to_string_lossy().to_string());
    args
}

/// Whether the RPUs must be converted to profile 8.1 for the re-encoded
/// single-layer output.
/// - Profile 5 has no HDR10 base layer, so non-DV players would get nothing.
/// - Profile 7 is dual-layer and the encode keeps only the base layer. Its
///   RPUs describe the enhancement layer (`el_spatial_resampling_filter_flag`,
///   residual and NLQ data), so they would label a stream with no
///   enhancement layer as profile 7, whatever the compatibility id.
pub fn needs_profile_conversion(dovi_profile: u8) -> bool {
    matches!(dovi_profile, 5 | 7)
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
            _ => (8, 1),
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

    // ── needs_profile_conversion ────────────────────────────────

    #[test]
    fn profiles_5_and_7_convert_to_81() {
        assert!(needs_profile_conversion(5));
        // Profile 7 whatever its compatibility id (7.6 on UHD Blu-ray): the
        // base-layer-only output cannot stay profile 7.
        assert!(needs_profile_conversion(7));
    }

    #[test]
    fn other_profiles_keep_their_rpus() {
        for p in [4, 8, 10] {
            assert!(!needs_profile_conversion(p), "{p}");
        }
    }

    // ── dv_profile_mapping ─────────────────────────────────────

    #[test]
    fn test_mapping_converted_to_81() {
        assert_eq!(dv_profile_mapping(5, None, true), (8, 1));
        assert_eq!(dv_profile_mapping(7, Some(0), true), (8, 1));
        assert_eq!(dv_profile_mapping(8, Some(4), true), (8, 1));
    }

    #[test]
    fn test_mapping_profile5_not_converted() {
        assert_eq!(dv_profile_mapping(5, None, false), (5, 0));
    }

    #[test]
    fn test_mapping_profile7_not_converted() {
        assert_eq!(dv_profile_mapping(7, Some(6), false), (7, 6));
    }

    #[test]
    fn test_mapping_profile8_not_converted() {
        assert_eq!(dv_profile_mapping(8, Some(1), false), (8, 1));
        assert_eq!(dv_profile_mapping(8, None, false), (8, 1));
        // 8.2 (SDR) and 8.4 (HLG) keep their compatibility id.
        assert_eq!(dv_profile_mapping(8, Some(2), false), (8, 2));
        assert_eq!(dv_profile_mapping(8, Some(4), false), (8, 4));
        assert_eq!(dv_profile_mapping(8, Some(6), false), (8, 1));
    }

    #[test]
    fn test_mapping_unknown_profile_fallback() {
        assert_eq!(dv_profile_mapping(10, None, false), (8, 1));
        assert_eq!(dv_profile_mapping(0, None, false), (8, 1));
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
    #[test]
    fn non_video_track_ids_parses_ffprobe_csv() {
        // A side data section leaves a trailing field, or a blank line on 4.4.
        let csv = "0,video\n1,audio,\n\n2,audio\n3,subtitle\n";
        assert_eq!(non_video_track_ids(csv), ["2", "3", "4"]);
        assert!(non_video_track_ids("0,video\n").is_empty());
        assert_eq!(non_video_track_ids("6,audio\ngarbage\n"), ["7"]);
        // The chapter track, and a timecode track.
        let csv = "1,data,text,\n2,data,tmcd\n";
        assert_eq!(non_video_track_ids(csv), ["2:chap", "3"]);
    }

    #[test]
    fn mp4box_args_import_audio_from_encoded() {
        let args = mp4box_args(
            Path::new("/t/injected.h265"),
            Path::new("/o/enc.mp4"),
            &["2".into(), "3".into()],
            7,
            6,
            Path::new("/o/final.mp4"),
            "und",
        );
        assert_eq!(args[2], "-add");
        assert_eq!(args[3], "/o/enc.mp4#trackID=2");
        assert_eq!(args[5], "/o/enc.mp4#trackID=3");
        assert!(!args.iter().any(|a| a.contains(".aac")));
        assert_eq!(args.last().unwrap(), "/o/final.mp4");
    }

    #[test]
    fn mp4box_args_keep_dvp_and_colr() {
        let args = mp4box_args(
            Path::new("/t/injected.h265"),
            Path::new("/o/enc.mp4"),
            &[],
            8,
            1,
            Path::new("/o/final.mp4"),
            "und",
        );
        assert_eq!(
            args[1],
            "/t/injected.h265#video:hdlr=vide:lang=und:group=1:dvp=8.1:colr=nclc,9,16,9"
        );
        assert!(!args[1].contains("bitdepth"));
        // HLG (8.4) is signalled as HLG, not PQ.
        let hlg = mp4box_args(
            Path::new("/t/i.h265"),
            Path::new("/o/e.mp4"),
            &[],
            8,
            4,
            Path::new("/o/f.mp4"),
            "und",
        );
        assert!(hlg[1].ends_with(":dvp=8.4:colr=nclc,9,18,9"));
        for pair in [["-brand", "mp42isom"], ["-ab", "dby1"], ["-enable", "1"]] {
            assert!(args.windows(2).any(|w| w[0] == pair[0] && w[1] == pair[1]));
        }
        assert!(args.iter().any(|a| a == "-no-iod"));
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
    _final_mp4_path: &Path,
    _rpus: &ExtractedRpus,
    _sink: &dyn EventSink,
) -> Result<DoviPipelineResult, String> {
    Err("Dolby Vision support not compiled in (missing 'dovi' feature)".to_string())
}
