//! HDR10+ dynamic metadata extract/inject pipeline.
//!
//! Tier 2 flow:
//! 1. Pre-encode: demux source to raw HEVC, extract HDR10+ SEI metadata
//! 2. Normal ffmpeg encode (unchanged)
//! 3. Post-encode: demux encoded output, inject HDR10+ SEI NALUs back
//!
//! All bitstream processing uses streaming I/O via `hevc_utils::NalReader`
//! to avoid loading multi-gigabyte files into memory.

#[cfg(feature = "dovi")]
use hdr10plus::hevc::encode_hdr10plus_nal;
#[cfg(feature = "dovi")]
use hdr10plus::metadata::Hdr10PlusMetadata;

use std::path::Path;

use crate::events::EventSink;
use crate::ffmpeg as ffbin;
use crate::hevc_utils;

/// Extracted HDR10+ metadata from a source file, in display order, also
/// pre-encoded as SEI NALUs ready for injection.
pub struct ExtractedHdr10Plus {
    /// One pre-encoded SEI NAL unit per frame, ready to inject.
    pub sei_nalus: Vec<Vec<u8>>,
    /// Parsed metadata per frame, for libx265's `dhdr10-info` JSON.
    #[cfg(feature = "dovi")]
    pub metadata: Vec<Hdr10PlusMetadata>,
    /// Number of raw payloads that failed to encode (logged at extraction time).
    pub encode_failures: usize,
    /// The metadata could not be put into picture order.
    pub order_unverified: bool,
}

/// Result of HDR10+ injection.
pub struct Hdr10PlusPipelineResult {
    pub success: bool,
    pub message: String,
}

// ── HDR10+ SEI Constants ──────────────────────────────────────────

/// ITU-T T.35 country code for HDR10+ (United States)
const ITU_T35_COUNTRY_CODE_US: u8 = 0xB5;
/// Samsung HDR10+ provider code
const HDR10PLUS_PROVIDER_CODE: u16 = 0x003C;

// ── Extraction ────────────────────────────────────────────────────

/// Extract HDR10+ dynamic metadata from a source video file.
///
/// Demuxes to raw HEVC via ffmpeg, then streams through NAL units looking
/// for SEI_PREFIX NALs containing HDR10+ payloads. Only the small metadata
/// payloads are held in memory.
#[cfg(feature = "dovi")]
pub async fn extract_hdr10plus(
    source_path: &Path,
    sink: &dyn EventSink,
) -> Result<ExtractedHdr10Plus, String> {
    let temp_dir = hevc_utils::make_tempdir("histv_hdr10p_", source_path.parent())?;
    let raw_hevc = temp_dir.path().join("source.h265");

    sink.log("  HDR10+: Extracting HEVC bitstream from source...");
    hevc_utils::demux_to_annexb(source_path, &raw_hevc, sink, "HDR10+").await?;

    // Stream through the bitstream, extracting HDR10+ payloads from SEI NALs
    sink.log("  HDR10+: Scanning for dynamic metadata (streaming)...");
    let metadata = hevc_utils::extract_nalus_filtered(&raw_hevc, |nalu| {
        nalu.nal_type == hevc_utils::HEVC_NAL_SEI_PREFIX
    })
    .map_err(|e| format!("Failed to read bitstream: {e}"))?;

    // SEIs sit in decode order; they are matched to pictures by display
    // position because the encoder reorders pictures its own way.
    let source_order = hevc_utils::display_order_guarded(&raw_hevc).await;

    drop(temp_dir); // clean up large demuxed file

    // Filter to HDR10+ payloads and parse them.
    let mut parsed: Vec<Hdr10PlusMetadata> = Vec::new();
    let mut encode_failures = 0usize;
    let mut logged_sample = false;

    for sei_nalu in &metadata {
        let Some(payload) = parse_hdr10plus_from_sei_nalu(sei_nalu) else {
            continue;
        };
        match Hdr10PlusMetadata::parse(&payload) {
            Ok(m) => {
                if !logged_sample {
                    sink.log(&format!(
                        "  HDR10+: Detected dynamic metadata (profile {}, target {}nits)",
                        m.profile, m.targeted_system_display_maximum_luminance,
                    ));
                    logged_sample = true;
                }
                parsed.push(m);
            }
            Err(e) => {
                if !logged_sample {
                    sink.log(&format!("  HDR10+: Warning: first frame parse error: {e}"));
                    logged_sample = true;
                }
                encode_failures += 1;
            }
        }
    }

    if parsed.is_empty() {
        return Err("No HDR10+ metadata found in bitstream".to_string());
    }

    let mut order_unverified = false;
    let metadata = match source_order {
        Ok(order) => hevc_utils::decode_to_display(parsed, &order).unwrap_or_else(|p| {
            order_unverified = true;
            sink.log(&format!(
                "  HDR10+: Warning: {} metadata frames for {} pictures - keeping decode order",
                p.len(),
                order.len()
            ));
            p
        }),
        Err(e) => {
            order_unverified = true;
            sink.log(&format!(
                "  HDR10+: Warning: could not read picture order ({e}) - keeping decode order"
            ));
            parsed
        }
    };

    let mut sei_nalus: Vec<Vec<u8>> = Vec::with_capacity(metadata.len());
    for m in &metadata {
        match encode_hdr10plus_nal(m, false) {
            Ok(nalu) => sei_nalus.push(nalu),
            Err(_) => encode_failures += 1,
        }
    }

    if encode_failures > 0 {
        sink.log(&format!(
            "  HDR10+: Warning: {} metadata frames failed to encode",
            encode_failures,
        ));
    }

    sink.log(&format!(
        "  HDR10+: Pre-encoded {} SEI NALUs for injection",
        sei_nalus.len()
    ));

    Ok(ExtractedHdr10Plus {
        sei_nalus,
        metadata,
        encode_failures,
        order_unverified,
    })
}

/// Write the metadata as an HDR10+ JSON file for libx265's `dhdr10-info`,
/// which applies entry N to input (display-order) frame N.
#[cfg(feature = "dovi")]
pub fn write_x265_json(metadata: &ExtractedHdr10Plus, path: &Path) -> Result<(), String> {
    if !json_profile_ok(metadata.metadata.iter().map(|m| m.profile.as_str())) {
        // The JSON format only holds profile A or B for the whole stream.
        return Err("HDR10+ metadata is not all profile A or all profile B".to_string());
    }
    let refs: Vec<&Hdr10PlusMetadata> = metadata.metadata.iter().collect();
    let json = hdr10plus::metadata_json::generate_json(&refs, "histv", env!("CARGO_PKG_VERSION"));
    let file =
        std::fs::File::create(path).map_err(|e| format!("Could not create HDR10+ JSON: {e}"))?;
    serde_json::to_writer(std::io::BufWriter::new(file), &json)
        .map_err(|e| format!("Could not write HDR10+ JSON: {e}"))
}

/// Inject HDR10+ metadata back into an encoded HEVC file.
///
/// Streams through the encoded bitstream, inserting SEI_PREFIX NALs
/// before the first VCL NAL of each new picture (detected via
/// `first_slice_segment_in_pic_flag`). Then remuxes with the original
/// audio, subtitle and attachment tracks.
#[cfg(feature = "dovi")]
pub async fn inject_hdr10plus(
    encoded_path: &Path,
    output_path: &Path,
    metadata: &ExtractedHdr10Plus,
    sink: &dyn EventSink,
) -> Result<Hdr10PlusPipelineResult, String> {
    let temp_dir = hevc_utils::make_tempdir("histv_hdr10p_inject_", output_path.parent())?;

    // Step 1: Demux encoded output to raw HEVC
    let encoded_hevc = temp_dir.path().join("encoded.h265");
    sink.log("  HDR10+: Extracting encoded HEVC bitstream...");
    hevc_utils::demux_to_annexb(encoded_path, &encoded_hevc, sink, "HDR10+ inject").await?;

    // SEI NALUs were pre-encoded at extraction time — use directly
    let sei_nalus = &metadata.sei_nalus;
    if sei_nalus.is_empty() {
        return Err("No pre-encoded HDR10+ SEI NALUs available".to_string());
    }

    // The remux below reads raw HEVC, which carries no timestamps. ffmpeg
    // cannot rebuild them for reordered pictures (B-frames): Matroska refuses
    // the packets and MP4 silently plays them in decode order. So only
    // streams whose decode order is their display order are injected; for
    // those, output picture N takes display-order metadata N.
    let output_order = hevc_utils::display_order_guarded(&encoded_hevc)
        .await
        .map_err(|e| format!("Could not read the encoded picture order: {e}"))?;
    if output_order.len() != sei_nalus.len() {
        return Err(format!(
            "Frame count differs: {} metadata frames, {} encoded pictures",
            sei_nalus.len(),
            output_order.len()
        ));
    }
    if !is_display_ordered(&output_order) {
        return Err(
            "The encoder reorders pictures (B-frames), which the raw HEVC remux cannot time"
                .to_string(),
        );
    }

    // Step 2: Stream through encoded bitstream, inject SEI before each new picture
    sink.log("  HDR10+: Injecting dynamic metadata (streaming)...");
    let injected_hevc = temp_dir.path().join("injected.h265");
    let mut sei_index: usize = 0;
    let sei_ref = sei_nalus;

    let mut nal_diag = hevc_utils::NalDiagnostics::new();

    if let Err(e) =
        hevc_utils::transform_bitstream(&encoded_hevc, &injected_hevc, |nalu, writer| {
            nal_diag.observe(nalu, false);

            // Inject SEI before the first slice of each new picture
            if nalu.is_first_slice_of_picture() && sei_index < sei_ref.len() {
                writer.write_nalu(&sei_ref[sei_index])?;
                sei_index += 1;
            }

            writer.write_nalu(&nalu.data)?;
            Ok(())
        })
    {
        return Err(format!("HDR10+ injection failed: {e}"));
    }

    let _ = std::fs::remove_file(&encoded_hevc);

    sink.log(&format!(
        "  HDR10+: Injected {} SEIs ({} NALUs: {} first-slice)",
        sei_index,
        nal_diag.total(),
        nal_diag.first_slice_count(),
    ));
    sink.log(&format!("  HDR10+: NAL types: {}", nal_diag.type_summary()));

    // Step 3: Remux the injected bitstream with the other tracks of the encoded output
    sink.log("  HDR10+: Remuxing with injected metadata...");
    let mut remux = ffbin::ffmpeg_command();
    remux
        .args(remux_args(
            &injected_hevc,
            encoded_path,
            output_path,
            &crate::tags::read(encoded_path).await?,
        ))
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let remux_output = crate::suspend::helper_output(&mut remux)
        .await
        .map_err(|e| format!("Failed to remux: {e}"))?;

    drop(temp_dir); // clean up temp files

    if !remux_output.status.success() {
        let stderr = String::from_utf8_lossy(&remux_output.stderr);
        sink.log(&format!("  HDR10+ remux stderr: {stderr}"));
        return Ok(Hdr10PlusPipelineResult {
            success: false,
            message: "HDR10+ remux failed - output has static HDR10 only".to_string(),
        });
    }

    hevc_utils::check_remux(encoded_path, output_path).await?;

    sink.log(&format!(
        "  HDR10+: Preserved {} dynamic metadata frames",
        sei_index
    ));

    Ok(Hdr10PlusPipelineResult {
        success: true,
        message: format!("HDR10+ preserved ({} frames)", sei_index),
    })
}

// ── Helpers ───────────────────────────────────────────────────────

/// ffmpeg arguments that remux the injected raw HEVC with the audio,
/// subtitle and attachment tracks of the encoded file.
#[cfg(feature = "dovi")]
fn remux_args(
    injected: &Path,
    encoded: &Path,
    output: &Path,
    tags: &crate::tags::Tags,
) -> Vec<std::ffi::OsString> {
    let mut args: Vec<std::ffi::OsString> = vec![
        "-y".into(),
        "-i".into(),
        injected.into(),
        "-i".into(),
        encoded.into(),
        "-map".into(),
        "0:v:0".into(),
        "-map".into(),
        "1:a?".into(),
        "-map".into(),
        "1:s?".into(),
        "-map".into(),
        "1:t?".into(),
        "-c".into(),
        "copy".into(),
        // The raw stream has no tags: take the file's from the encode.
        "-map_metadata".into(),
        "1".into(),
    ];
    if let Some(video) = tags.of('v').next() {
        for (key, value) in [("title", &video.title), ("language", &video.language)] {
            if !value.is_empty() {
                args.push("-metadata:s:v:0".into());
                args.push(format!("{key}={value}").into());
            }
        }
    }
    let is_mkv = output
        .extension()
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("mkv"));
    if is_mkv {
        // The two inputs are read in parallel, and a sparse subtitle track
        // leaves the muxer short of a packet for long stretches. After the
        // default 10 s wait ffmpeg flushes what it has, writing one input's
        // packets tens of seconds ahead of the other's. Players with a
        // bounded read-ahead then stall or drop audio. 0 means wait for
        // proper interleaving instead.
        args.push("-max_interleave_delta".into());
        args.push("0".into());
        // Keep the flags of the encoded file; ffmpeg would mark the first
        // subtitle track "default" when none is.
        args.push("-disposition:s:0".into());
        args.push("+0".into());
    }
    args.extend(
        crate::tags::carry_args(tags, !is_mkv)
            .into_iter()
            .map(Into::into),
    );
    args.push(output.into());
    args
}

/// Whether every picture is decoded in display order (no B-frame reordering).
fn is_display_ordered(order: &[usize]) -> bool {
    order.iter().enumerate().all(|(d, &p)| d == p)
}

/// Whether a stream's per-frame profiles fit the HDR10+ JSON format: all
/// "A" or all "B". `generate_json` panics on anything else ("N/A" frames,
/// which have a target luminance but no Bezier curve, or a mix).
fn json_profile_ok<'a>(mut profiles: impl Iterator<Item = &'a str>) -> bool {
    match profiles.next() {
        Some(first @ ("A" | "B")) => profiles.all(|p| p == first),
        _ => false,
    }
}

/// Remove the `03` that Annex B puts after two zero bytes.
fn strip_emulation_prevention(data: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len());
    let mut zeros = 0;
    for &b in data {
        if zeros >= 2 && b == 3 {
            zeros = 0;
            continue;
        }
        zeros = if b == 0 { zeros + 1 } else { 0 };
        out.push(b);
    }
    out
}

/// Parse an HDR10+ ITU-T T.35 payload from a SEI_PREFIX NAL unit's data.
/// Returns the raw T.35 payload (including country code) if found.
fn parse_hdr10plus_from_sei_nalu(nalu_data: &[u8]) -> Option<Vec<u8>> {
    // Skip 2-byte NAL header
    if nalu_data.len() < 6 {
        return None;
    }
    // The sizes below count bytes without emulation prevention.
    let sei_data = strip_emulation_prevention(&nalu_data[2..]);

    let mut pos = 0;

    // Read payload type (multi-byte)
    let mut payload_type: u32 = 0;
    while pos < sei_data.len() && sei_data[pos] == 0xFF {
        payload_type += 255;
        pos += 1;
    }
    if pos >= sei_data.len() {
        return None;
    }
    payload_type += sei_data[pos] as u32;
    pos += 1;

    // SEI type 4 = user_data_registered_itu_t_t35
    if payload_type != 4 {
        return None;
    }

    // Read payload size (multi-byte)
    let mut payload_size: u32 = 0;
    while pos < sei_data.len() && sei_data[pos] == 0xFF {
        payload_size += 255;
        pos += 1;
    }
    if pos >= sei_data.len() {
        return None;
    }
    payload_size += sei_data[pos] as u32;
    pos += 1;

    let payload_end = pos + payload_size as usize;
    if payload_end > sei_data.len() {
        return None;
    }

    let payload = &sei_data[pos..payload_end];
    if payload.len() < 5 {
        return None;
    }

    // Check ITU-T T.35 country code + Samsung provider code
    if payload[0] != ITU_T35_COUNTRY_CODE_US {
        return None;
    }
    let provider = u16::from_be_bytes([payload[1], payload[2]]);
    if provider != HDR10PLUS_PROVIDER_CODE {
        return None;
    }

    Some(payload.to_vec())
}

// ── Stubs for non-dovi builds ─────────────────────────────────────

#[cfg(not(feature = "dovi"))]
pub async fn extract_hdr10plus(
    _source_path: &Path,
    _sink: &dyn EventSink,
) -> Result<ExtractedHdr10Plus, String> {
    Err("HDR10+ support not compiled in (missing 'dovi' feature)".to_string())
}

#[cfg(not(feature = "dovi"))]
pub async fn inject_hdr10plus(
    _encoded_path: &Path,
    _output_path: &Path,
    _metadata: &ExtractedHdr10Plus,
    _sink: &dyn EventSink,
) -> Result<Hdr10PlusPipelineResult, String> {
    Err("HDR10+ support not compiled in (missing 'dovi' feature)".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "dovi")]
    fn has_pair(args: &[std::ffi::OsString], key: &str, value: &str) -> bool {
        args.windows(2).any(|w| w[0] == key && w[1] == value)
    }

    #[cfg(feature = "dovi")]
    #[test]
    fn mkv_remux_waits_for_sparse_subtitles_when_interleaving() {
        let args = remux_args(
            Path::new("injected.h265"),
            Path::new("encoded.mkv"),
            Path::new("out.MKV"),
            &Default::default(),
        );
        assert!(has_pair(&args, "-max_interleave_delta", "0"), "{args:?}");
        // ffmpeg would otherwise mark the first subtitle track default.
        assert!(has_pair(&args, "-disposition:s:0", "+0"), "{args:?}");
        assert_eq!(args.last().unwrap(), "out.MKV", "output path comes last");
    }

    #[cfg(feature = "dovi")]
    #[test]
    fn mp4_remux_keeps_default_interleaving() {
        let args = remux_args(
            Path::new("injected.h265"),
            Path::new("encoded.mp4"),
            Path::new("out.mp4"),
            &Default::default(),
        );
        assert!(
            !args.iter().any(|a| a == "-max_interleave_delta"),
            "{args:?}"
        );
        assert!(has_pair(&args, "-map", "1:s?"));
        assert_eq!(args.last().unwrap(), "out.mp4");
    }

    #[test]
    fn display_ordered_rejects_b_frames() {
        assert!(is_display_ordered(&[0, 1, 2, 3]));
        assert!(is_display_ordered(&[]));
        assert!(!is_display_ordered(&[0, 2, 1, 3]));
    }

    #[test]
    fn json_profile_ok_needs_one_profile() {
        assert!(json_profile_ok(["A", "A"].into_iter()));
        assert!(json_profile_ok(["B"].into_iter()));
        assert!(!json_profile_ok(["A", "B"].into_iter()));
        assert!(!json_profile_ok(["N/A", "N/A"].into_iter()));
        assert!(!json_profile_ok(std::iter::empty()));
    }

    /// Zero bytes in the metadata put emulation prevention into the NAL.
    #[cfg(feature = "dovi")]
    #[test]
    fn metadata_survives_emulation_prevention() {
        let meta = Hdr10PlusMetadata {
            itu_t_t35_country_code: 0xB5,
            itu_t_t35_terminal_provider_code: 0x3C,
            itu_t_t35_terminal_provider_oriented_code: 1,
            application_identifier: 4,
            application_version: 1,
            num_windows: 1,
            average_maxrgb: 1037,
            profile: "A".into(),
            ..Default::default()
        };
        let nal = encode_hdr10plus_nal(&meta, false).unwrap();
        assert!(nal.windows(3).any(|w| w == [0, 0, 3]));
        let payload = parse_hdr10plus_from_sei_nalu(&nal).unwrap();
        let read = Hdr10PlusMetadata::parse(&payload).unwrap();
        assert_eq!(encode_hdr10plus_nal(&read, false).unwrap(), nal);
    }

    /// Build a minimal SEI_PREFIX NAL with an HDR10+ T.35 payload.
    fn build_hdr10plus_sei_nalu(payload: &[u8]) -> Vec<u8> {
        // 2-byte NAL header for SEI_PREFIX (type 39): (39 << 1) | 0 = 0x4E, then 0x01
        let mut nalu = vec![0x4E, 0x01];
        // SEI payload type 4 (user_data_registered_itu_t_t35)
        nalu.push(4);
        // SEI payload size (single byte for small payloads)
        nalu.push(payload.len() as u8);
        nalu.extend_from_slice(payload);
        nalu
    }

    #[test]
    fn parse_valid_hdr10plus_sei() {
        // Country code US (0xB5) + Samsung provider (0x003C) + dummy data
        let payload = vec![
            ITU_T35_COUNTRY_CODE_US,
            0x00,
            0x3C, // provider code
            0x00,
            0x01, // provider-oriented code (HDR10+)
            0xAA,
            0xBB,
            0xCC, // payload data
        ];
        let nalu = build_hdr10plus_sei_nalu(&payload);
        let result = parse_hdr10plus_from_sei_nalu(&nalu);
        assert!(result.is_some());
        assert_eq!(result.unwrap(), payload);
    }

    #[test]
    fn parse_rejects_wrong_country_code() {
        let payload = vec![
            0x00, // wrong country code
            0x00, 0x3C, 0x00, 0x01, 0xAA, 0xBB, 0xCC,
        ];
        let nalu = build_hdr10plus_sei_nalu(&payload);
        assert!(parse_hdr10plus_from_sei_nalu(&nalu).is_none());
    }

    #[test]
    fn parse_rejects_wrong_provider() {
        let payload = vec![
            ITU_T35_COUNTRY_CODE_US,
            0x00,
            0xFF, // wrong provider
            0x00,
            0x01,
            0xAA,
            0xBB,
            0xCC,
        ];
        let nalu = build_hdr10plus_sei_nalu(&payload);
        assert!(parse_hdr10plus_from_sei_nalu(&nalu).is_none());
    }

    #[test]
    fn parse_rejects_non_t35_sei_type() {
        // SEI type 5 (user_data_unregistered) instead of type 4
        let mut nalu = vec![0x4E, 0x01];
        nalu.push(5); // wrong type
        nalu.push(8); // size
        nalu.extend_from_slice(&[
            ITU_T35_COUNTRY_CODE_US,
            0x00,
            0x3C,
            0x00,
            0x01,
            0xAA,
            0xBB,
            0xCC,
        ]);
        assert!(parse_hdr10plus_from_sei_nalu(&nalu).is_none());
    }

    #[test]
    fn parse_rejects_too_short() {
        assert!(parse_hdr10plus_from_sei_nalu(&[]).is_none());
        assert!(parse_hdr10plus_from_sei_nalu(&[0x4E, 0x01, 4, 2, 0xB5, 0x00]).is_none());
    }
}
