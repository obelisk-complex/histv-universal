//! Shared HEVC Annex B bitstream utilities for DV and HDR10+ pipelines.
//!
//! Provides a streaming NAL unit reader/writer that processes bitstreams
//! without loading them entirely into memory.

use std::io::{self, BufRead, BufReader, BufWriter, Read, Write};
use std::path::Path;

use tempfile::TempDir;

/// Annex B start code (4-byte form).
pub const START_CODE: [u8; 4] = [0x00, 0x00, 0x00, 0x01];

/// HEVC NAL unit types.
pub const HEVC_NAL_UNSPEC62: u8 = 62; // Dolby Vision RPU
pub const HEVC_NAL_SEI_PREFIX: u8 = 39;

/// A parsed NAL unit from an Annex B bitstream.
pub struct NalUnit {
    /// NAL unit type (6 bits from first byte of the NAL header).
    pub nal_type: u8,
    /// Raw NAL unit data (excluding the start code, including the NAL header).
    pub data: Vec<u8>,
}

impl NalUnit {
    /// Whether this is a VCL NAL unit (types 0-31).
    pub fn is_vcl(&self) -> bool {
        self.nal_type <= 31
    }

    /// Whether this is the first slice segment of a new picture.
    /// Checks the `first_slice_segment_in_pic_flag` (MSB of the byte
    /// after the 2-byte NAL header).
    pub fn is_first_slice_of_picture(&self) -> bool {
        self.is_vcl() && self.data.len() > 2 && (self.data[2] & 0x80) != 0
    }
}

// ── Streaming NAL Reader ──────────────────────────────────────────

/// Maximum allowed NAL unit size (256 MB). A legitimate 4K HEVC slice is
/// at most a few MB. If we accumulate beyond this without finding the next
/// start code, the bitstream is malformed. Without this guard, a truncated
/// or corrupted bitstream could cause the reader to buffer the entire
/// remaining file (potentially tens of GB) looking for a start code.
const MAX_NAL_SIZE: usize = 256 * 1024 * 1024;

/// Reads NAL units one at a time from an Annex B bitstream without
/// loading the entire file into memory.
///
/// Uses a state machine that scans for start codes (0x000001 or 0x00000001)
/// in a buffered reader, accumulating each NAL unit's bytes.
pub struct NalReader<R: Read> {
    reader: BufReader<R>,
    /// Accumulator for the current NAL unit being read.
    buf: Vec<u8>,
    /// Number of consecutive zero bytes seen.
    zeros: u32,
    /// Whether we've found the first start code yet.
    started: bool,
    /// Whether the underlying reader is exhausted.
    eof: bool,
}

impl<R: Read> NalReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            // 2 MB read buffer — 4K HEVC slices can be several MB each
            reader: BufReader::with_capacity(2 * 1024 * 1024, reader),
            buf: Vec::with_capacity(256 * 1024),
            zeros: 0,
            started: false,
            eof: false,
        }
    }

    /// Read the next NAL unit from the stream.
    /// Returns `None` at end of stream.
    pub fn next_nalu(&mut self) -> io::Result<Option<NalUnit>> {
        if self.eof {
            return Ok(None);
        }

        loop {
            // Scan the buffer for start codes. When a start code is found
            // that terminates a NAL we've been accumulating, break out of
            // the inner loop so the fill_buf borrow is released before we
            // call flush_current().
            let mut nalu_complete = false;
            let mut sc_trim = 0usize;
            let consumed;

            {
                let available = self.reader.fill_buf()?;
                if available.is_empty() {
                    self.eof = true;
                    consumed = 0;
                    nalu_complete = self.started && !self.buf.is_empty();
                    // Will flush below after the borrow is released
                } else {
                    let len = available.len();
                    let mut pos = len; // default: consume everything
                    let mut i = 0;

                    while i < len {
                        let byte = available[i];

                        if byte == 0 {
                            self.zeros += 1;
                            if self.started {
                                self.buf.push(byte);
                            }
                            i += 1;
                            continue;
                        }

                        if byte == 1 && self.zeros >= 2 {
                            // Found a start code
                            let sc_zeros = self.zeros.min(3) as usize;

                            if self.started {
                                // Remove trailing zeros (they're the start code, not NAL data)
                                sc_trim = sc_zeros;
                                nalu_complete = true;
                                pos = i + 1;
                                self.zeros = 0;
                                break;
                            }

                            // First start code found
                            self.started = true;
                            self.zeros = 0;
                            i += 1;
                            continue;
                        }

                        // Non-special byte: batch contiguous non-zero bytes
                        // into a single extend_from_slice call.
                        self.zeros = 0;
                        if self.started {
                            let run_start = i;
                            i += 1;
                            while i < len && available[i] != 0 {
                                i += 1;
                            }
                            self.buf.extend_from_slice(&available[run_start..i]);
                        } else {
                            i += 1;
                        }
                        continue;
                    }

                    consumed = pos;
                }
            }
            // fill_buf borrow released here

            if consumed > 0 {
                self.reader.consume(consumed);
            }

            if self.eof {
                return Ok(self.flush_current());
            }

            // Guard against malformed bitstreams: if the accumulator has grown
            // beyond any sane NAL size without finding the next start code,
            // the bitstream is corrupt. Bail instead of buffering the entire file.
            if !nalu_complete && self.buf.len() > MAX_NAL_SIZE {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!(
                        "NAL unit exceeds {} MB without a terminating start code — \
                         bitstream appears malformed",
                        MAX_NAL_SIZE / (1024 * 1024),
                    ),
                ));
            }

            if nalu_complete {
                let trim = self.buf.len().saturating_sub(sc_trim);
                self.buf.truncate(trim);

                let nalu = self.flush_current();
                self.started = true;

                if let Some(n) = nalu {
                    return Ok(Some(n));
                }
                // Empty NAL (shouldn't happen), continue
            }
        }
    }

    /// Finalize the current NAL unit buffer into a NalUnit.
    fn flush_current(&mut self) -> Option<NalUnit> {
        if self.buf.is_empty() {
            return None;
        }

        let data = std::mem::take(&mut self.buf);
        let nal_type = (data[0] >> 1) & 0x3F;
        Some(NalUnit { nal_type, data })
    }
}

// ── Streaming NAL Writer ──────────────────────────────────────────

/// Writes NAL units to an Annex B bitstream with buffered I/O.
pub struct NalWriter<W: Write> {
    writer: BufWriter<W>,
}

impl<W: Write> NalWriter<W> {
    pub fn new(writer: W) -> Self {
        Self {
            writer: BufWriter::with_capacity(2 * 1024 * 1024, writer),
        }
    }

    /// Write a NAL unit with a 4-byte start code prefix.
    pub fn write_nalu(&mut self, data: &[u8]) -> io::Result<()> {
        self.writer.write_all(&START_CODE)?;
        self.writer.write_all(data)?;
        Ok(())
    }

    /// Flush the underlying writer.
    pub fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

// ── NAL diagnostics ────────────────────────────────────────────────

/// Human-readable name for an HEVC NAL unit type (for diagnostics).
pub fn nal_type_name(t: u8) -> &'static str {
    match t {
        0 | 1 => "TRAIL", // Trailing pictures (non-IRAP)
        2 | 3 => "TSA",   // Temporal sub-layer access
        4 | 5 => "STSA",  // Step-wise temporal sub-layer access
        6 | 7 => "RADL",  // Random access decodable leading
        8 | 9 => "RASL",  // Random access skippable leading
        16..=18 => "BLA", // Broken link access (IRAP)
        19 | 20 => "IDR", // Instantaneous decoding refresh (IRAP)
        21 => "CRA",      // Clean random access (IRAP)
        22..=31 => "VCL_OTHER",
        32 => "VPS",
        33 => "SPS",
        34 => "PPS",
        35 => "AUD",
        36 => "EOS",
        37 => "EOB",
        38 => "FD",
        39 => "SEI_PREFIX",
        40 => "SEI_SUFFIX",
        62 => "RPU",
        _ => "UNKNOWN",
    }
}

/// Accumulates NAL unit statistics during a bitstream transform.
/// Used by DV and HDR10+ injection pipelines for diagnostic logging.
pub struct NalDiagnostics {
    nal_counts: std::collections::HashMap<u8, usize>,
    total_nalus: usize,
    first_slice_count: usize,
    non_vcl_after_vcl_count: usize,
}

impl Default for NalDiagnostics {
    fn default() -> Self {
        Self::new()
    }
}

impl NalDiagnostics {
    pub fn new() -> Self {
        Self {
            nal_counts: std::collections::HashMap::new(),
            total_nalus: 0,
            first_slice_count: 0,
            non_vcl_after_vcl_count: 0,
        }
    }

    /// Record a NAL unit observed during bitstream processing.
    pub fn observe(&mut self, nalu: &NalUnit, in_frame: bool) {
        self.total_nalus += 1;
        *self.nal_counts.entry(nalu.nal_type).or_insert(0) += 1;
        if nalu.is_first_slice_of_picture() {
            self.first_slice_count += 1;
        }
        if in_frame && !nalu.is_vcl() {
            self.non_vcl_after_vcl_count += 1;
        }
    }

    /// Total NAL units observed.
    pub fn total(&self) -> usize {
        self.total_nalus
    }

    /// Number of first-slice-of-picture NAL units.
    pub fn first_slice_count(&self) -> usize {
        self.first_slice_count
    }

    /// Number of non-VCL NAL units that followed VCL NAL units.
    pub fn non_vcl_after_vcl_count(&self) -> usize {
        self.non_vcl_after_vcl_count
    }

    /// Formatted summary of NAL type distribution (e.g. "VPS:1,SPS:1,PPS:1,VCL_IRAP:100").
    pub fn type_summary(&self) -> String {
        let mut sorted: Vec<_> = self.nal_counts.iter().collect();
        sorted.sort_by_key(|(&t, _)| t);
        sorted
            .iter()
            .map(|(t, c)| format!("{}:{}", nal_type_name(**t), c))
            .collect::<Vec<_>>()
            .join(",")
    }
}

// ── Convenience functions ─────────────────────────────────────────

/// Extract specific NAL units from a bitstream file using streaming I/O.
/// The `filter` closure receives each NAL unit and returns `true` to collect it.
/// Only the collected NAL data is held in memory.
pub fn extract_nalus_filtered<F>(path: &Path, mut filter: F) -> io::Result<Vec<Vec<u8>>>
where
    F: FnMut(&NalUnit) -> bool,
{
    let file = std::fs::File::open(path)?;
    let mut reader = NalReader::new(file);
    let mut collected = Vec::new();

    while let Some(nalu) = reader.next_nalu()? {
        if filter(&nalu) {
            collected.push(nalu.data);
        }
    }

    Ok(collected)
}

/// Process a bitstream file: for each NAL unit, call `processor` which can
/// emit zero or more NAL units to the writer. Streams through without
/// loading the full file.
pub fn transform_bitstream<F>(
    input_path: &Path,
    output_path: &Path,
    mut processor: F,
) -> io::Result<()>
where
    F: FnMut(&NalUnit, &mut NalWriter<std::fs::File>) -> io::Result<()>,
{
    let in_file = std::fs::File::open(input_path)?;
    let out_file = std::fs::File::create(output_path)?;
    let mut reader = NalReader::new(in_file);
    let mut writer = NalWriter::new(out_file);

    while let Some(nalu) = reader.next_nalu()? {
        processor(&nalu, &mut writer)?;
    }

    writer.flush()?;
    Ok(())
}

// ── Display order ─────────────────────────────────────────────────

/// Bytes of each NAL handed to `hevc_parser`. It reads at most 2048 bytes
/// of a NAL (slice headers only), so copying more would be wasted.
#[cfg(feature = "dovi")]
const PARSE_PREFIX: usize = 4096;

/// For each picture in decode order, its index in display order.
///
/// Per-frame metadata (DV RPUs, HDR10+ SEIs) is stored in decode order in
/// the bitstream, but encoders reorder B-frames differently, so metadata has
/// to be matched to pictures by display position. Uses `hevc_parser` for
/// slice headers and POC, streaming one NAL at a time.
#[cfg(feature = "dovi")]
pub fn display_order(path: &Path) -> io::Result<Vec<usize>> {
    display_order_from(std::fs::File::open(path)?)
}

/// [`display_order`] run off the async executor, with parser panics turned
/// into errors. `hevc_parser` asserts on malformed slice headers, and a
/// damaged user file must not take down the batch.
#[cfg(feature = "dovi")]
pub async fn display_order_guarded(path: &Path) -> io::Result<Vec<usize>> {
    let path = path.to_path_buf();
    tokio::task::spawn_blocking(move || display_order_contained(|| display_order(&path)))
        .await
        .map_err(|e| io::Error::other(format!("picture order task failed: {e}")))?
}

/// Run a display-order parse, converting a panic into an error.
#[cfg(feature = "dovi")]
fn display_order_contained<F>(parse: F) -> io::Result<Vec<usize>>
where
    F: FnOnce() -> io::Result<Vec<usize>>,
{
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(parse)).unwrap_or_else(|p| {
        let msg = p
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| p.downcast_ref::<String>().cloned())
            .unwrap_or_default();
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!("damaged bitstream, picture order parser panicked: {msg}"),
        ))
    })
}

#[cfg(feature = "dovi")]
fn display_order_from<R: Read>(input: R) -> io::Result<Vec<usize>> {
    let mut reader = NalReader::new(input);
    let mut parser = hevc_parser::HevcParser::default();
    let mut buf: Vec<u8> = Vec::with_capacity(PARSE_PREFIX + 3);

    while let Some(nalu) = reader.next_nalu()? {
        if nalu.data.len() < 2 {
            continue;
        }
        buf.clear();
        buf.extend_from_slice(&[0, 0, 1]);
        buf.extend_from_slice(&nalu.data[..nalu.data.len().min(PARSE_PREFIX)]);
        parser
            .split_nals(&buf, &[0], 0, true)
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.to_string()))?;
    }
    parser.finish();

    let frames = parser.ordered_frames();
    let mut order = vec![usize::MAX; frames.len()];
    for f in frames {
        let (d, p) = (f.decoded_number as usize, f.presentation_number as usize);
        if d >= order.len() || p >= order.len() || order[d] != usize::MAX {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "picture order is not a permutation",
            ));
        }
        order[d] = p;
    }
    Ok(order)
}

/// Move decode-order items to display order using `order` from
/// [`display_order`]. Returns the items unchanged as `Err` when the counts
/// differ or `order` is not a permutation.
pub fn decode_to_display<T>(items: Vec<T>, order: &[usize]) -> Result<Vec<T>, Vec<T>> {
    let mut seen = vec![false; order.len()];
    let is_perm = order
        .iter()
        .all(|&p| p < seen.len() && !std::mem::replace(&mut seen[p], true));
    if items.len() != order.len() || !is_perm {
        return Err(items);
    }
    let mut slots: Vec<Option<T>> = (0..items.len()).map(|_| None).collect();
    for (item, &p) in items.into_iter().zip(order) {
        slots[p] = Some(item);
    }
    Ok(slots.into_iter().flatten().collect())
}

/// Display index of the `decode_index`-th output picture, or the decode
/// index itself when no order is known.
pub fn display_index(order: Option<&[usize]>, decode_index: usize) -> usize {
    order
        .and_then(|o| o.get(decode_index).copied())
        .unwrap_or(decode_index)
}

// ── Remux check ──────────────────────────────────────────────────

/// How far a picture may move against the encode, in seconds. Covers the
/// millisecond rounding of Matroska timestamps.
const TIMING_TOLERANCE: f64 = 0.02;

/// How far the sound may move against the picture. Covers the AAC priming
/// an ADTS file drops, and is below what a viewer notices.
const SYNC_TOLERANCE: f64 = 0.05;

/// The kind of every audio, subtitle and attachment stream, in order of kind.
async fn track_kinds(path: &Path) -> Result<Vec<String>, String> {
    let mut probe = crate::ffmpeg::ffprobe_command();
    probe
        .args(["-v", "error", "-show_entries", "stream=codec_type"])
        .args(["-of", "csv=p=0"])
        .arg(path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let out = crate::suspend::helper_output(&mut probe)
        .await
        .map_err(|e| format!("Could not check the tracks: {e}"))?;
    if !out.status.success() {
        return Err("Could not check the tracks: ffprobe failed".to_string());
    }
    let mut kinds: Vec<String> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(|l| l.trim_end_matches(',').to_string())
        .filter(|k| matches!(k.as_str(), "audio" | "subtitle" | "attachment"))
        .collect();
    kinds.sort();
    Ok(kinds)
}

async fn chapter_count(path: &Path) -> Result<usize, String> {
    let mut probe = crate::ffmpeg::ffprobe_command();
    probe
        .args(["-v", "error", "-show_entries", "chapter=start_time"])
        .args(["-of", "csv=p=0"])
        .arg(path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let out = crate::suspend::helper_output(&mut probe)
        .await
        .map_err(|e| format!("Could not check the chapters: {e}"))?;
    if !out.status.success() {
        return Err("Could not check the chapters: ffprobe failed".to_string());
    }
    let listed = String::from_utf8_lossy(&out.stdout);
    Ok(listed.lines().filter(|l| !l.is_empty()).count())
}

/// Presentation times of one stream, in order. Empty when there is none.
async fn packet_times(path: &Path, stream: &str) -> Result<Vec<f64>, String> {
    let mut probe = crate::ffmpeg::ffprobe_command();
    probe
        .args(["-v", "error", "-select_streams", stream])
        .args(["-show_entries", "packet=pts_time", "-of", "csv=p=0"])
        .arg(path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let out = crate::suspend::helper_output(&mut probe)
        .await
        .map_err(|e| format!("Could not check the timing: {e}"))?;
    if !out.status.success() {
        return Err("Could not check the timing: ffprobe failed".to_string());
    }
    let mut times: Vec<f64> = String::from_utf8_lossy(&out.stdout)
        .lines()
        .filter_map(|l| l.trim_end_matches(',').parse().ok())
        .collect();
    times.sort_by(f64::total_cmp);
    Ok(times)
}

/// Pictures in the first video stream.
pub async fn picture_count(path: &Path) -> Result<usize, String> {
    Ok(packet_times(path, "v:0").await?.len())
}

/// Check that `rebuilt`, packaged from raw HEVC, keeps every audio, subtitle
/// and attachment track and chapter of `encoded` and shows each picture when it does. Raw HEVC
/// carries no timestamps, so the packager assumes a constant frame rate and a
/// zero start.
pub async fn check_remux(encoded: &Path, rebuilt: &Path) -> Result<(), String> {
    if track_kinds(encoded).await? != track_kinds(rebuilt).await? {
        return Err("Tracks lost in the remux".to_string());
    }
    if chapter_count(rebuilt).await? < chapter_count(encoded).await? {
        return Err("Chapters lost in the remux".to_string());
    }
    let (want, got) = (
        packet_times(encoded, "v:0").await?,
        packet_times(rebuilt, "v:0").await?,
    );
    if want.is_empty() || want.len() != got.len() {
        return Err(format!(
            "Frame count changed in the remux ({} to {})",
            want.len(),
            got.len()
        ));
    }
    let moved = |w: &f64, g: &f64| ((w - want[0]) - (g - got[0])).abs() > TIMING_TOLERANCE;
    if want.iter().zip(&got).any(|(w, g)| moved(w, g)) {
        return Err("Frame timing changed in the remux".to_string());
    }
    // The start of the picture against the start of the sound.
    let offset = |video: f64, audio: Vec<f64>| audio.first().map(|a| video - a);
    let before = offset(want[0], packet_times(encoded, "a:0").await?);
    let after = offset(got[0], packet_times(rebuilt, "a:0").await?);
    if let (Some(b), Some(a)) = (before, after) {
        if (b - a).abs() > SYNC_TOLERANCE {
            return Err("Audio sync changed in the remux".to_string());
        }
    }
    Ok(())
}

// ── Pipeline helpers ─────────────────────────────────────────────

/// Demux a video file to raw Annex B HEVC using ffmpeg.
/// Pipes stderr and returns it on failure for diagnostics.
pub async fn demux_to_annexb(
    input_path: &Path,
    output_path: &Path,
    sink: &dyn crate::events::EventSink,
    label: &str,
) -> Result<(), String> {
    let mut demux = crate::ffmpeg::ffmpeg_command();
    demux
        .args([
            "-y",
            "-i",
            &input_path.to_string_lossy(),
            "-c:v",
            "copy",
            "-bsf:v",
            "hevc_mp4toannexb",
            "-an",
            "-sn",
            "-f",
            "hevc",
            &output_path.to_string_lossy(),
        ])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped());
    let demux_output = crate::suspend::helper_output(&mut demux)
        .await
        .map_err(|e| format!("Failed to run ffmpeg for {label} demux: {e}"))?;

    if !demux_output.status.success() {
        let stderr = String::from_utf8_lossy(&demux_output.stderr);
        sink.log(&format!("  {label} demux stderr: {stderr}"));
        return Err(format!(
            "ffmpeg {label} demux to raw HEVC failed (exit {})",
            demux_output.status
        ));
    }

    Ok(())
}

/// Create a secure temp directory. Prefers `near` (same partition as
/// source/output) to avoid flatpak tmpfs space limits and cross-device copies.
/// Falls back to the system temp directory if `near` fails.
pub fn make_tempdir(prefix: &str, near: Option<&Path>) -> Result<TempDir, String> {
    if let Some(dir) = near {
        if let Ok(td) = tempfile::Builder::new().prefix(prefix).tempdir_in(dir) {
            return Ok(td);
        }
    }
    tempfile::Builder::new()
        .prefix(prefix)
        .tempdir()
        .map_err(|e| format!("Could not create temp dir: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(feature = "dovi")]
    fn fixture(name: &str) -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/fixtures")
            .join(name)
    }

    #[cfg(feature = "dovi")]
    #[test]
    fn display_order_identity_for_intra_only() {
        // libx265 keyint=1, three frames.
        assert_eq!(
            display_order(&fixture("intra_only.h265")).unwrap(),
            vec![0, 1, 2]
        );
    }

    #[cfg(feature = "dovi")]
    #[test]
    fn display_order_matches_known_gop() {
        // libx265 bframes=3, b-pyramid, closed GOP of 12. Decode-order POCs
        // from ffmpeg's trace_headers: IDR, then 4 2 1 3 8 6 5 7 11 10 9.
        assert_eq!(
            display_order(&fixture("gop_bframes.h265")).unwrap(),
            vec![0, 4, 2, 1, 3, 8, 6, 5, 7, 11, 10, 9]
        );
    }

    /// Bit-flipped variants of a real stream: parser panics stay contained.
    /// The seed is fixed, so the run is deterministic; at least one variant
    /// must panic the raw parser, or the test proves nothing.
    #[cfg(feature = "dovi")]
    #[test]
    fn display_order_contains_parser_panics() {
        let clean = std::fs::read(fixture("gop_bframes.h265")).unwrap();
        let mut seed: u64 = 0x5eed_1234_abcd_0001;
        let mut next = || {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) as usize
        };
        let mut contained = 0;
        for _ in 0..3000 {
            let mut data = clean.clone();
            for _ in 0..1 + next() % 4 {
                let i = next() % data.len();
                data[i] ^= 1 << (next() % 8);
            }
            let r = display_order_contained(|| display_order_from(std::io::Cursor::new(&data)));
            if let Err(e) = r {
                if e.to_string().contains("panicked") {
                    contained += 1;
                }
            }
        }
        assert!(contained > 0, "no variant panicked the parser");
    }

    #[test]
    fn decode_to_display_places_items() {
        let order = [0, 2, 1];
        assert_eq!(
            decode_to_display(vec!["a", "c", "b"], &order).unwrap(),
            vec!["a", "b", "c"]
        );
        // Count mismatch and non-permutations hand the input back unchanged.
        assert_eq!(
            decode_to_display(vec!["a", "b"], &order).unwrap_err(),
            vec!["a", "b"]
        );
        assert_eq!(
            decode_to_display(vec!["a", "b", "c"], &[0, 0, 1]).unwrap_err(),
            vec!["a", "b", "c"]
        );
    }

    #[test]
    fn display_index_falls_back_to_decode_index() {
        assert_eq!(display_index(Some(&[0, 2, 1]), 1), 2);
        assert_eq!(display_index(Some(&[0, 2, 1]), 5), 5);
        assert_eq!(display_index(None, 3), 3);
    }

    proptest! {
        #[test]
        fn reorder_roundtrip(perm in Just((0..40usize).collect::<Vec<_>>()).prop_shuffle()) {
            // Decode-order item d lands at display slot perm[d]; reading each
            // decode slot back through display_index gives the item again.
            let items: Vec<usize> = (0..perm.len()).collect();
            let shown = decode_to_display(items.clone(), &perm).unwrap();
            let back: Vec<usize> = (0..perm.len())
                .map(|d| shown[display_index(Some(&perm), d)])
                .collect();
            prop_assert_eq!(back, items);
        }
    }

    /// Build a minimal Annex B bitstream from raw NAL payloads.
    fn annex_b(nalus: &[&[u8]]) -> Vec<u8> {
        let mut out = Vec::new();
        for nalu in nalus {
            out.extend_from_slice(&START_CODE);
            out.extend_from_slice(nalu);
        }
        out
    }

    #[test]
    fn nal_reader_parses_two_nalus() {
        // NAL type is (first_byte >> 1) & 0x3F.
        // Type 1 (coded slice): 0x02, 0x01 header → (0x02 >> 1) & 0x3F = 1
        // Type 39 (SEI_PREFIX): 0x4E, 0x01 header → (0x4E >> 1) & 0x3F = 39
        let nalu1 = &[0x02, 0x01, 0xAA, 0xBB]; // VCL type 1
        let nalu2 = &[0x4E, 0x01, 0xCC]; // SEI_PREFIX type 39
        let stream = annex_b(&[nalu1, nalu2]);

        let mut reader = NalReader::new(std::io::Cursor::new(&stream));

        let n1 = reader.next_nalu().unwrap().unwrap();
        assert_eq!(n1.nal_type, 1);
        assert_eq!(n1.data, nalu1);
        assert!(n1.is_vcl());

        let n2 = reader.next_nalu().unwrap().unwrap();
        assert_eq!(n2.nal_type, HEVC_NAL_SEI_PREFIX);
        assert_eq!(n2.data, &[0x4E, 0x01, 0xCC]);
        assert!(!n2.is_vcl());

        assert!(reader.next_nalu().unwrap().is_none());
    }

    #[test]
    fn nal_reader_handles_three_byte_start_code() {
        // 3-byte start code: 00 00 01
        let mut stream = vec![0x00, 0x00, 0x01, 0x02, 0x01, 0xFF];
        // Second NAL with 4-byte start code
        stream.extend_from_slice(&START_CODE);
        stream.extend_from_slice(&[0x4E, 0x01]);

        let mut reader = NalReader::new(std::io::Cursor::new(&stream));

        let n1 = reader.next_nalu().unwrap().unwrap();
        assert_eq!(n1.nal_type, 1);

        let n2 = reader.next_nalu().unwrap().unwrap();
        assert_eq!(n2.nal_type, HEVC_NAL_SEI_PREFIX);

        assert!(reader.next_nalu().unwrap().is_none());
    }

    #[test]
    fn nal_reader_empty_stream() {
        let mut reader = NalReader::new(std::io::Cursor::new(&[]));
        assert!(reader.next_nalu().unwrap().is_none());
    }

    #[test]
    fn nal_reader_single_nalu_no_trailing_start_code() {
        let stream = annex_b(&[&[0x02, 0x01, 0xDE, 0xAD]]);
        let mut reader = NalReader::new(std::io::Cursor::new(&stream));

        let n = reader.next_nalu().unwrap().unwrap();
        assert_eq!(n.data, &[0x02, 0x01, 0xDE, 0xAD]);
        assert!(reader.next_nalu().unwrap().is_none());
    }

    #[test]
    fn is_first_slice_of_picture() {
        // VCL NAL (type 1) with first_slice_segment_in_pic_flag set (MSB of byte 2)
        let n = NalUnit {
            nal_type: 1,
            data: vec![0x02, 0x01, 0x80],
        };
        assert!(n.is_first_slice_of_picture());

        // Same but flag not set
        let n2 = NalUnit {
            nal_type: 1,
            data: vec![0x02, 0x01, 0x00],
        };
        assert!(!n2.is_first_slice_of_picture());

        // Non-VCL NAL — never first slice regardless of flag
        let n3 = NalUnit {
            nal_type: 39,
            data: vec![0x4E, 0x01, 0x80],
        };
        assert!(!n3.is_first_slice_of_picture());
    }

    #[test]
    fn nal_writer_round_trip() {
        let nalu1 = vec![0x02, 0x01, 0xAA];
        let nalu2 = vec![0x4E, 0x01, 0xBB, 0xCC];

        let mut buf = Vec::new();
        {
            let mut writer = NalWriter::new(&mut buf);
            writer.write_nalu(&nalu1).unwrap();
            writer.write_nalu(&nalu2).unwrap();
            writer.flush().unwrap();
        }

        // Read them back
        let mut reader = NalReader::new(std::io::Cursor::new(&buf));
        let n1 = reader.next_nalu().unwrap().unwrap();
        assert_eq!(n1.data, nalu1);
        let n2 = reader.next_nalu().unwrap().unwrap();
        assert_eq!(n2.data, nalu2);
        assert!(reader.next_nalu().unwrap().is_none());
    }

    // ── Property-based tests ─────────────────────────────────────

    use proptest::prelude::*;

    proptest! {
        #[test]
        fn nal_reader_no_panic(data in proptest::collection::vec(any::<u8>(), 0..4096)) {
            let cursor = std::io::Cursor::new(&data);
            let mut reader = NalReader::new(cursor);
            // Should never panic, only return Ok(Some/None) or Err
            while let Ok(Some(_)) = reader.next_nalu() {}
        }

        #[test]
        fn nal_round_trip(
            payloads in proptest::collection::vec(
                proptest::collection::vec(
                    proptest::strategy::Just(()).prop_flat_map(|_| {
                        // Generate Annex B safe payloads: no 0x00 0x00 0x0[0-3]
                        // sequences allowed (start codes or emulation prevention
                        // triggers). NalWriter writes raw payloads; it does not
                        // add emulation prevention bytes, so the test must only
                        // use data that is already safe.
                        any::<u8>().prop_filter(
                            "byte in safe Annex B payload",
                            |_| true, // individual bytes are fine; filter at sequence level below
                        )
                    }),
                    1..256
                ).prop_filter("avoid Annex B start-code patterns",
                    |v| !v.windows(3).any(|w| w[0] == 0 && w[1] == 0 && w[2] <= 3)
                ),
                1..16
            )
        ) {
            // Write NALUs then read them back
            let mut buf = Vec::new();
            {
                let mut writer = NalWriter::new(&mut buf);
                for p in &payloads {
                    writer.write_nalu(p).unwrap();
                }
                writer.flush().unwrap();
            }

            let mut reader = NalReader::new(std::io::Cursor::new(&buf));
            let mut read_back = Vec::new();
            while let Ok(Some(nalu)) = reader.next_nalu() {
                read_back.push(nalu.data);
            }
            prop_assert_eq!(payloads.len(), read_back.len());
            for (orig, read) in payloads.iter().zip(read_back.iter()) {
                prop_assert_eq!(orig, read);
            }
        }
    }

    #[test]
    fn make_tempdir_near_valid_dir() {
        let td = super::make_tempdir("histv_test_", Some(std::path::Path::new("/tmp")));
        assert!(td.is_ok());
        let td = td.unwrap();
        assert!(td.path().exists());
        assert!(td.path().to_string_lossy().contains("histv_test_"));
    }

    #[test]
    fn make_tempdir_fallback_on_bad_path() {
        let td = super::make_tempdir(
            "histv_test_",
            Some(std::path::Path::new("/nonexistent/path")),
        );
        assert!(td.is_ok());
        assert!(td.unwrap().path().exists());
    }

    #[test]
    fn make_tempdir_none_uses_system_temp() {
        let td = super::make_tempdir("histv_test_", None);
        assert!(td.is_ok());
        assert!(td.unwrap().path().exists());
    }
}
