//! CLI argument parsing and job file handling.
//!
//! Defines the `#[derive(Parser)]` struct matching the flag surface from the
//! spec, plus JSON job file loading and export.

use clap::{Parser, ValueEnum};
use serde::{Deserialize, Serialize};
use std::path::PathBuf;

/// Honey, I Shrunk The Vids — headless batch video encoder.
///
/// Encode video files from the command line using the same engine as the
/// HISTV desktop app. Supports hardware-accelerated encoding, smart bitrate
/// decisions, and batch processing via flags or JSON job files.
#[derive(Parser, Debug)]
#[command(name = "histv-cli", version, about, long_about = None)]
pub struct CliArgs {
    /// Files and/or folders to encode
    pub inputs: Vec<PathBuf>,

    // ── Input ──────────────────────────────────────────────────
    /// Load settings and file list from a JSON job file
    #[arg(short = 'j', long = "job", value_name = "FILE")]
    pub job: Option<PathBuf>,

    /// Write current flags + inputs to a job file, then exit
    #[arg(long = "export-job", value_name = "FILE")]
    pub export_job: Option<PathBuf>,

    // ── Video ──────────────────────────────────────────────────
    /// Video codec family
    #[arg(
        short = 'c',
        long = "codec",
        default_value = "auto",
        value_name = "CODEC"
    )]
    pub codec: CodecFamily,

    /// Force a specific encoder (e.g. hevc_nvenc, libx265).
    /// Omit to auto-detect best available.
    #[arg(short = 'e', long = "encoder", value_name = "NAME")]
    pub encoder: Option<String>,

    /// Target bitrate in Mbps
    #[arg(
        short = 'b',
        long = "bitrate",
        default_value = "4",
        value_name = "MBPS"
    )]
    pub bitrate: f64,

    /// VBR peak ceiling as a multiplier of target bitrate (e.g. 1.5 = 150%)
    #[arg(long = "peak-multiplier", default_value = "1.5", value_name = "MULT")]
    pub peak_multiplier: f64,

    /// Rate-control for below-target transcodes
    #[arg(long = "rc", default_value = "qp", value_name = "MODE")]
    pub rc: RateControl,

    /// QP I-frame value (0–51)
    #[arg(long = "qp-i", default_value = "20", value_name = "N",
          value_parser = clap::value_parser!(u32).range(0..=51))]
    pub qp_i: u32,

    /// QP P-frame value (0–51)
    #[arg(long = "qp-p", default_value = "22", value_name = "N",
          value_parser = clap::value_parser!(u32).range(0..=51))]
    pub qp_p: u32,

    /// CRF value, software encoders only (0–51)
    #[arg(long = "crf", default_value = "20", value_name = "N",
          value_parser = clap::value_parser!(u32).range(0..=51))]
    pub crf: u32,

    /// Preserve 10-bit HDR (auto-detected per file if omitted)
    #[arg(long = "hdr", conflicts_with = "no_hdr")]
    pub hdr: bool,

    /// Force SDR output even for HDR sources
    #[arg(long = "no-hdr", conflicts_with = "hdr")]
    pub no_hdr: bool,

    /// Limit the number of CPU threads ffmpeg may use (0 = auto, max 64)
    #[arg(long = "threads", default_value = "0", value_name = "N",
          value_parser = clap::value_parser!(u32).range(0..=64))]
    pub threads: u32,

    /// Run ffmpeg at below-normal process priority so other tasks are
    /// not starved of CPU time
    #[arg(long = "low-priority")]
    pub low_priority: bool,

    /// Precision mode: probe CRF viability before encoding, use a longer
    /// libx264 lookahead where RAM allows, and cap with maxrate. Falls back
    /// to CQP if CRF would produce a larger file than source. Software
    /// CRF only.
    #[arg(long = "precision")]
    pub precision_mode: bool,

    /// Convert all files to H.264/MP4 with AAC audio for maximum device
    /// compatibility. Overrides --codec, --container, and --audio.
    #[arg(long = "compat", conflicts_with = "preserve_av1")]
    pub compat: bool,

    /// Keep AV1 sources as AV1 instead of converting to HEVC.
    #[arg(long = "preserve-av1", conflicts_with = "compat")]
    pub preserve_av1: bool,

    // ── Audio ──────────────────────────────────────────────────
    /// Audio codec
    #[arg(
        short = 'a',
        long = "audio",
        default_value = "auto",
        value_name = "CODEC"
    )]
    pub audio: AudioCodec,

    /// Audio bitrate cap in kbps
    #[arg(long = "audio-cap", default_value = "640", value_name = "KBPS")]
    pub audio_cap: u32,

    // ── Output ─────────────────────────────────────────────────
    /// Output directory
    #[arg(
        short = 'o',
        long = "output",
        default_value = "./output",
        value_name = "DIR"
    )]
    pub output: PathBuf,

    /// Output placement mode: folder (use --output dir), beside (create
    /// output/ subfolder next to each input), replace (encode in-place,
    /// replacing the source file). The original goes once the new file passes
    /// its checks, though converting drops some data: tags, colour detail,
    /// Dolby Vision or HDR10+, among others
    #[arg(long = "output-mode", default_value = "folder", value_name = "MODE")]
    pub output_mode: OutputMode,

    /// Output container format
    #[arg(long = "container", default_value = "auto", value_name = "FMT")]
    pub container: ContainerFormat,

    /// Overwrite policy when output file already exists
    #[arg(long = "overwrite", default_value = "ask", value_name = "POLICY")]
    pub overwrite: OverwritePolicy,

    /// Delete source files after successful encode. An original goes once the
    /// new file passes its checks, though converting drops some data: tags,
    /// colour detail, Dolby Vision or HDR10+, among others
    #[arg(long = "delete-source")]
    pub delete_source: bool,

    // ── Behaviour ──────────────────────────────────────────────
    /// Probe all files and print the encoding plan, then exit. With
    /// --repair-tags or --deep-repair, list what would be repaired.
    /// Source files are not modified.
    #[arg(long = "dry-run")]
    pub dry_run: bool,

    /// Fix stale MKV stream statistics tags (BPS, NUMBER_OF_BYTES,
    /// DURATION) on already-encoded files. Probes each file, computes
    /// the correct values from the actual file size, and patches the
    /// tags in-place. No re-encoding. Exits after repair.
    #[arg(long = "repair-tags")]
    pub repair_tags: bool,

    /// Deep tag repair: scans every packet in the file to compute
    /// exact byte counts and frame counts, then patches all statistics
    /// tags. Speed depends on disk read speed. Useful for files with
    /// severely corrupted metadata.
    #[arg(long = "deep-repair")]
    pub deep_repair: bool,

    /// Source with more colour detail than 4:2:0 (4:2:2, 4:4:4, RGB) and a GPU
    /// encoder chosen. "preserve" encodes on the CPU: preserves all colour data,
    /// takes longer than the GPU. "fast" encodes on the GPU: fast, loses half to
    /// 75% of the colour data.
    #[arg(long = "full-colour", default_value = "fast", value_name = "CHOICE",
          value_parser = ["preserve", "fast"])]
    pub full_colour: String,

    /// Interlaced source headed for HEVC or AV1, which drop the interlaced
    /// label. "h264": stays interlaced, larger file. "keep-codec": smaller
    /// file, but moving edges can show comb-shaped lines. "skip": the file is
    /// not converted.
    #[arg(long = "interlaced", default_value = "h264", value_name = "CHOICE",
          value_parser = ["h264", "keep-codec", "skip"])]
    pub interlaced: String,

    /// Files known not to copy cleanly, when --output-mode replace or
    /// --delete-source would remove the original: H.264 or packed B-frames
    /// from AVI, VOB or MPG into MP4 play out of order; MKV output from a
    /// trimmed or edited MP4 or MOV shows the footage that was cut, and so
    /// does MP4 output where the cut is in the middle or at the end. "keep":
    /// converts them and leaves the original. "copy": copies and removes the
    /// original.
    /// "transcode": re-encodes these files with your quality settings instead
    /// of copying them. "ask": asks at a terminal; without one, the same as
    /// "copy", and each fault is logged.
    #[arg(long = "unclean-copies", default_value = "ask", value_name = "CHOICE",
          value_parser = ["ask", "keep", "copy", "transcode"])]
    pub unclean_copies: String,

    /// HW encoder failure policy
    #[arg(long = "fallback", default_value = "ask", value_name = "POLICY")]
    pub fallback: FallbackPolicy,

    /// Remote share handling
    #[arg(long = "remote", default_value = "auto", value_name = "POLICY")]
    pub remote: RemotePolicy,

    /// Local staging directory for remote files
    #[arg(long = "local-tmp", value_name = "DIR")]
    pub local_tmp: Option<PathBuf>,

    /// Pause encoding when output partition exceeds this usage percentage.
    /// Implies --delete-source. Use "off" to disable.
    #[arg(long = "disk-limit", default_value = "off", value_name = "PCT")]
    pub disk_limit: String,

    /// Resume encoding when partition usage drops below this percentage
    #[arg(long = "disk-resume", value_name = "PCT")]
    pub disk_resume: Option<u8>,

    /// Shell command to run after batch completes
    #[arg(long = "post-command", value_name = "CMD")]
    pub post_command: Option<String>,

    /// Save batch log to the output directory
    #[arg(long = "save-log")]
    pub save_log: bool,

    /// Verbosity level
    #[arg(long = "log-level", default_value = "normal", value_name = "LEVEL")]
    pub log_level: LogLevel,
}

// ── Value enums ────────────────────────────────────────────────

#[derive(Debug, Clone, ValueEnum, Serialize, Deserialize)]
pub enum CodecFamily {
    Auto,
    Hevc,
    H264,
}

impl std::fmt::Display for CodecFamily {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auto => write!(f, "auto"),
            Self::Hevc => write!(f, "hevc"),
            Self::H264 => write!(f, "h264"),
        }
    }
}

#[derive(Debug, Clone, ValueEnum, Serialize, Deserialize)]
pub enum RateControl {
    Qp,
    Crf,
}

impl std::fmt::Display for RateControl {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Qp => write!(f, "qp"),
            Self::Crf => write!(f, "crf"),
        }
    }
}

#[derive(Debug, Clone, ValueEnum, Serialize, Deserialize)]
pub enum AudioCodec {
    Auto,
    Ac3,
    Eac3,
    Aac,
    Copy,
}

impl std::fmt::Display for AudioCodec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auto => write!(f, "auto"),
            Self::Ac3 => write!(f, "ac3"),
            Self::Eac3 => write!(f, "eac3"),
            Self::Aac => write!(f, "aac"),
            Self::Copy => write!(f, "copy"),
        }
    }
}

#[derive(Debug, Clone, ValueEnum, Serialize, Deserialize)]
pub enum ContainerFormat {
    Auto,
    Mkv,
    Mp4,
}

impl std::fmt::Display for ContainerFormat {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auto => write!(f, "auto"),
            Self::Mkv => write!(f, "mkv"),
            Self::Mp4 => write!(f, "mp4"),
        }
    }
}

#[derive(Debug, Clone, ValueEnum, Serialize, Deserialize)]
pub enum OutputMode {
    Folder,
    Beside,
    Replace,
}

impl std::fmt::Display for OutputMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Folder => write!(f, "folder"),
            Self::Beside => write!(f, "beside"),
            Self::Replace => write!(f, "replace"),
        }
    }
}

#[derive(Debug, Clone, ValueEnum, Serialize, Deserialize)]
pub enum OverwritePolicy {
    Ask,
    Yes,
    Skip,
}

impl std::fmt::Display for OverwritePolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ask => write!(f, "ask"),
            Self::Yes => write!(f, "yes"),
            Self::Skip => write!(f, "skip"),
        }
    }
}

#[derive(Debug, Clone, ValueEnum, Serialize, Deserialize)]
pub enum FallbackPolicy {
    Ask,
    Yes,
    No,
}

impl std::fmt::Display for FallbackPolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Ask => write!(f, "ask"),
            Self::Yes => write!(f, "yes"),
            Self::No => write!(f, "no"),
        }
    }
}

#[derive(Debug, Clone, ValueEnum, Serialize, Deserialize)]
pub enum RemotePolicy {
    Auto,
    Always,
    Never,
}

impl std::fmt::Display for RemotePolicy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Auto => write!(f, "auto"),
            Self::Always => write!(f, "always"),
            Self::Never => write!(f, "never"),
        }
    }
}

#[derive(Debug, Clone, ValueEnum, Serialize, Deserialize)]
pub enum LogLevel {
    Quiet,
    Normal,
    Verbose,
}

impl std::fmt::Display for LogLevel {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Quiet => write!(f, "quiet"),
            Self::Normal => write!(f, "normal"),
            Self::Verbose => write!(f, "verbose"),
        }
    }
}

// ── Job file ───────────────────────────────────────────────────

/// JSON job file schema. All fields are optional — omitted fields use CLI
/// defaults. CLI flags override job file values.
#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct JobFile {
    #[serde(default)]
    pub files: Vec<String>,
    pub codec: Option<String>,
    pub bitrate: Option<f64>,
    pub peak_multiplier: Option<f64>,
    pub rate_control: Option<String>,
    pub qp_i: Option<u32>,
    pub qp_p: Option<u32>,
    pub crf: Option<u32>,
    pub hdr: Option<bool>,
    pub audio_codec: Option<String>,
    pub audio_bitrate_cap: Option<u32>,
    pub output: Option<String>,
    pub output_mode: Option<String>,
    pub container: Option<String>,
    pub overwrite: Option<String>,
    pub delete_source: Option<bool>,
    pub fallback: Option<String>,
    pub remote: Option<String>,
    pub local_tmp: Option<String>,
    pub disk_limit: Option<String>,
    pub disk_resume: Option<String>,
    pub post_command: Option<String>,
    pub save_log: Option<bool>,
    pub threads: Option<u32>,
    pub low_priority: Option<bool>,
    pub precision_mode: Option<bool>,
    #[serde(default)]
    pub compat: Option<bool>,
    #[serde(default)]
    pub preserve_av1: Option<bool>,
    #[serde(default)]
    pub full_colour: Option<String>,
    #[serde(default)]
    pub interlaced: Option<String>,
    #[serde(default)]
    pub unclean_copies: Option<String>,
    /// No longer a setting: read so that a job which asked to keep originals
    /// can be told.
    #[serde(default, skip_serializing)]
    pub data_loss: Option<String>,
}

/// Load a job file from disk.
pub fn load_job_file(path: &std::path::Path) -> Result<JobFile, String> {
    let contents = std::fs::read_to_string(path)
        .map_err(|e| format!("Could not read job file '{}': {e}", path.display()))?;
    let mut job: JobFile = serde_json::from_str(&contents)
        .map_err(|e| format!("Invalid job file '{}': {e}", path.display()))?;
    // An empty value, or "ask", leaves the default.
    for value in [
        &mut job.full_colour,
        &mut job.interlaced,
        &mut job.unclean_copies,
    ] {
        value.take_if(|v| v.is_empty() || v == "ask");
    }
    for (key, value, allowed) in [
        ("fullColour", &job.full_colour, &["preserve", "fast"][..]),
        (
            "interlaced",
            &job.interlaced,
            &["h264", "keep-codec", "skip"],
        ),
        (
            "uncleanCopies",
            &job.unclean_copies,
            &["keep", "copy", "transcode"],
        ),
    ] {
        if let Some(value) = value.as_deref().filter(|v| !allowed.contains(v)) {
            return Err(format!(
                "Invalid job file '{}': {key} is \"{value}\", expected one of {}",
                path.display(),
                allowed.join(", ")
            ));
        }
    }
    Ok(job)
}

/// Export current CLI args to a job file.
pub fn export_job_file(args: &CliArgs, path: &std::path::Path) -> Result<(), String> {
    let job = JobFile {
        files: args
            .inputs
            .iter()
            .map(|p| p.to_string_lossy().to_string())
            .collect(),
        codec: Some(args.codec.to_string()),
        bitrate: Some(args.bitrate),
        peak_multiplier: Some(args.peak_multiplier),
        rate_control: Some(args.rc.to_string()),
        qp_i: Some(args.qp_i),
        qp_p: Some(args.qp_p),
        crf: Some(args.crf),
        hdr: if args.hdr {
            Some(true)
        } else if args.no_hdr {
            Some(false)
        } else {
            None
        },
        audio_codec: Some(args.audio.to_string()),
        audio_bitrate_cap: Some(args.audio_cap),
        output: Some(args.output.to_string_lossy().to_string()),
        output_mode: Some(args.output_mode.to_string()),
        container: Some(args.container.to_string()),
        overwrite: Some(args.overwrite.to_string()),
        delete_source: Some(args.delete_source),
        fallback: Some(args.fallback.to_string()),
        remote: Some(args.remote.to_string()),
        local_tmp: args
            .local_tmp
            .as_ref()
            .map(|p| p.to_string_lossy().to_string()),
        disk_limit: Some(args.disk_limit.clone()),
        disk_resume: args.disk_resume.map(|v| v.to_string()),
        post_command: args.post_command.clone(),
        save_log: Some(args.save_log),
        threads: Some(args.threads),
        low_priority: Some(args.low_priority),
        precision_mode: Some(args.precision_mode),
        compat: Some(args.compat),
        preserve_av1: Some(args.preserve_av1),
        full_colour: Some(args.full_colour.clone()),
        interlaced: Some(args.interlaced.clone()),
        unclean_copies: Some(args.unclean_copies.clone()),
        data_loss: None,
    };

    let json = serde_json::to_string_pretty(&job)
        .map_err(|e| format!("Could not serialise job file: {e}"))?;
    std::fs::write(path, json)
        .map_err(|e| format!("Could not write job file '{}': {e}", path.display()))?;

    Ok(())
}

// ── FromStr implementations for job file parsing ───────────────

macro_rules! impl_fromstr_for_enum {
    ($enum_type:ty, $( $str_val:literal => $variant:expr ),+ $(,)?) => {
        impl std::str::FromStr for $enum_type {
            type Err = String;
            fn from_str(s: &str) -> Result<Self, Self::Err> {
                match s.to_lowercase().as_str() {
                    $( $str_val => Ok($variant), )+
                    _ => Err(format!("unknown value: '{}'", s)),
                }
            }
        }
    };
}

impl_fromstr_for_enum!(CodecFamily, "hevc" => CodecFamily::Hevc, "h264" => CodecFamily::H264, "auto" => CodecFamily::Auto);
impl_fromstr_for_enum!(RateControl, "qp" => RateControl::Qp, "crf" => RateControl::Crf);
impl_fromstr_for_enum!(AudioCodec, "auto" => AudioCodec::Auto, "ac3" => AudioCodec::Ac3, "eac3" => AudioCodec::Eac3, "aac" => AudioCodec::Aac, "copy" => AudioCodec::Copy);
impl_fromstr_for_enum!(ContainerFormat, "auto" => ContainerFormat::Auto, "mkv" => ContainerFormat::Mkv, "mp4" => ContainerFormat::Mp4);
impl_fromstr_for_enum!(OutputMode, "folder" => OutputMode::Folder, "beside" => OutputMode::Beside, "replace" => OutputMode::Replace);
impl_fromstr_for_enum!(OverwritePolicy, "ask" => OverwritePolicy::Ask, "yes" => OverwritePolicy::Yes, "skip" => OverwritePolicy::Skip);
impl_fromstr_for_enum!(FallbackPolicy, "ask" => FallbackPolicy::Ask, "yes" => FallbackPolicy::Yes, "no" => FallbackPolicy::No);
impl_fromstr_for_enum!(RemotePolicy, "auto" => RemotePolicy::Auto, "always" => RemotePolicy::Always, "never" => RemotePolicy::Never);
impl_fromstr_for_enum!(LogLevel, "quiet" => LogLevel::Quiet, "normal" => LogLevel::Normal, "verbose" => LogLevel::Verbose);

#[cfg(test)]
mod tests {
    use super::*;

    /// Helper to call the manually-implemented FromStr (not the
    /// clap-derived one) without ambiguity.
    fn parse<T: std::str::FromStr>(s: &str) -> Result<T, T::Err> {
        s.parse()
    }

    /// MP4 output also shows a cut in the middle or at the end.
    #[test]
    fn unclean_copies_help_counts_every_cut() {
        use clap::CommandFactory;
        let help = CliArgs::command().render_long_help().to_string();
        let help = help.split_whitespace().collect::<Vec<_>>().join(" ");
        assert!(help.contains("MP4 output where the cut is in the middle or at the end"));
        assert!(!help.contains("cut from its start"));
    }

    // ── Argument order ───────────────────────────────────────────

    #[test]
    fn flags_after_an_input_are_still_flags() {
        let args = CliArgs::parse_from([
            "histv-cli",
            "a.mkv",
            "--compat",
            "--dry-run",
            "-o",
            "out",
            "b.mkv",
        ]);
        assert!(args.dry_run, "--dry-run after a file must not encode");
        assert!(args.compat);
        assert_eq!(args.output, PathBuf::from("out"));
        assert_eq!(args.inputs, [PathBuf::from("a.mkv"), "b.mkv".into()]);
    }

    #[test]
    fn double_dash_passes_a_leading_dash_file_name() {
        let args = CliArgs::parse_from(["histv-cli", "--dry-run", "--", "-a.mkv"]);
        assert!(args.dry_run);
        assert_eq!(args.inputs, [PathBuf::from("-a.mkv")]);
    }

    // ── CodecFamily ──────────────────────────────────────────────

    #[test]
    fn test_codec_family_fromstr_valid() {
        for input in &["hevc", "h264", "auto"] {
            assert!(
                parse::<CodecFamily>(input).is_ok(),
                "expected Ok for '{input}'"
            );
        }
    }

    #[test]
    fn test_codec_family_fromstr_invalid() {
        assert!(parse::<CodecFamily>("invalid").is_err());
    }

    #[test]
    fn test_codec_family_fromstr_case_insensitive() {
        assert!(parse::<CodecFamily>("HEVC").is_ok());
        assert!(parse::<CodecFamily>("H264").is_ok());
    }

    // ── AudioCodec ───────────────────────────────────────────────

    #[test]
    fn test_audio_codec_fromstr_valid() {
        for input in &["auto", "ac3", "eac3", "aac", "copy"] {
            assert!(
                parse::<AudioCodec>(input).is_ok(),
                "expected Ok for '{input}'"
            );
        }
    }

    #[test]
    fn test_audio_codec_fromstr_invalid() {
        assert!(parse::<AudioCodec>("invalid").is_err());
    }

    // ── RateControl ──────────────────────────────────────────────

    #[test]
    fn test_rate_control_fromstr_valid() {
        for input in &["qp", "crf"] {
            assert!(
                parse::<RateControl>(input).is_ok(),
                "expected Ok for '{input}'"
            );
        }
    }

    #[test]
    fn test_rate_control_fromstr_invalid() {
        assert!(parse::<RateControl>("invalid").is_err());
    }

    // ── ContainerFormat ──────────────────────────────────────────

    #[test]
    fn test_container_format_fromstr_valid() {
        for input in &["auto", "mkv", "mp4"] {
            assert!(
                parse::<ContainerFormat>(input).is_ok(),
                "expected Ok for '{input}'"
            );
        }
    }

    #[test]
    fn test_container_format_fromstr_invalid() {
        assert!(parse::<ContainerFormat>("invalid").is_err());
    }

    // ── OutputMode ──────────────────────────────────────────────

    #[test]
    fn test_output_mode_fromstr() {
        assert!(parse::<OutputMode>("folder").is_ok());
        assert!(parse::<OutputMode>("beside").is_ok());
        assert!(parse::<OutputMode>("replace").is_ok());
        assert!(parse::<OutputMode>("other").is_err());
    }

    // ── OverwritePolicy ─────────────────────────────────────────

    #[test]
    fn test_overwrite_policy_fromstr() {
        assert!(parse::<OverwritePolicy>("ask").is_ok());
        assert!(parse::<OverwritePolicy>("yes").is_ok());
        assert!(parse::<OverwritePolicy>("skip").is_ok());
        assert!(parse::<OverwritePolicy>("other").is_err());
    }

    // ── FallbackPolicy ──────────────────────────────────────────

    #[test]
    fn test_fallback_policy_fromstr() {
        assert!(parse::<FallbackPolicy>("ask").is_ok());
        assert!(parse::<FallbackPolicy>("yes").is_ok());
        assert!(parse::<FallbackPolicy>("no").is_ok());
        assert!(parse::<FallbackPolicy>("other").is_err());
    }

    // ── LogLevel ────────────────────────────────────────────────

    #[test]
    fn test_log_level_fromstr() {
        assert!(parse::<LogLevel>("quiet").is_ok());
        assert!(parse::<LogLevel>("normal").is_ok());
        assert!(parse::<LogLevel>("verbose").is_ok());
        assert!(parse::<LogLevel>("debug").is_err());
    }

    // ── JobFile round-trip ──────────────────────────────────────

    #[test]
    fn a_job_file_choice_left_empty_or_ask_takes_the_default() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("job.json");
        for value in ["", "ask"] {
            let job = format!(r#"{{"files":[],"fullColour":"{value}","interlaced":"{value}"}}"#);
            std::fs::write(&path, job).unwrap();
            let job = load_job_file(&path).unwrap();
            assert_eq!((job.full_colour, job.interlaced), (None, None), "{value}");
        }
    }

    #[test]
    fn full_colour_and_interlaced_have_defaults_that_need_no_answer() {
        let args = CliArgs::parse_from(["histv-cli", "a.mkv"]);
        assert_eq!(args.full_colour, "fast");
        assert_eq!(args.interlaced, "h264");
    }

    #[test]
    fn test_job_file_default_roundtrip() {
        let job = JobFile {
            files: vec!["a.mkv".into()],
            ..Default::default()
        };
        let json = serde_json::to_string(&job).unwrap();
        let back: JobFile = serde_json::from_str(&json).unwrap();
        assert_eq!(back.files, vec!["a.mkv"]);
        assert!(back.codec.is_none());
        assert!(back.bitrate.is_none());
    }

    #[test]
    fn test_job_file_populated_roundtrip() {
        let job = JobFile {
            files: vec!["b.mp4".into()],
            bitrate: Some(8.0),
            codec: Some("hevc".into()),
            output_mode: Some("beside".into()),
            threads: Some(4),
            ..Default::default()
        };
        let json = serde_json::to_string(&job).unwrap();
        let back: JobFile = serde_json::from_str(&json).unwrap();
        assert_eq!(back.files, vec!["b.mp4"]);
        assert_eq!(back.bitrate, Some(8.0));
        assert_eq!(back.codec.as_deref(), Some("hevc"));
        assert_eq!(back.output_mode.as_deref(), Some("beside"));
        assert_eq!(back.threads, Some(4));
    }

    #[test]
    fn test_job_file_minimal_json_compat() {
        let back: JobFile = serde_json::from_str(r#"{"files":["a.mkv"]}"#).unwrap();
        assert_eq!(back.files, vec!["a.mkv"]);
        assert!(back.codec.is_none());
        assert!(back.bitrate.is_none());
        assert!(back.output.is_none());
    }

    #[test]
    fn test_job_file_invalid_json() {
        assert!(serde_json::from_str::<JobFile>("not json").is_err());
    }
}
