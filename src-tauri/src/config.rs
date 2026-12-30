use crate::copy_faults::CopyChoice;
use crate::encoder::{
    default_full_colour, default_interlaced, full_colour_choice, interlaced_choice,
};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use tauri::AppHandle;
use tauri::Manager;

/// All persisted user settings (§13.2).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
#[serde(default)]
pub struct AppConfig {
    pub theme: String,
    pub output_folder: String,
    pub output_mode: String, // "folder" | "beside" | "replace"
    pub overwrite: bool,
    pub delete_source: bool,
    /// "Don't ask again" on the Replace source confirmation.
    pub skip_replace_confirm: bool,
    /// "Don't show again" on the start-up notice.
    pub start_notice_dismissed: bool,
    pub save_log: bool,
    pub show_toast: bool,
    pub post_action: String,
    pub post_countdown: u32,
    /// Not "customCommand": versions up to 2.6.0 saved that key and never ran
    /// it, so what it holds was never meant to run.
    #[serde(rename = "postCommand")]
    pub custom_command: String,
    pub video_codec: String, // "HEVC" | "H.264"
    pub target_bitrate: u32,
    pub qp_i: u32,
    pub qp_p: u32,
    pub crf: u32,
    pub rate_control_mode: String, // "QP" | "CRF"
    pub hdr: bool,
    pub audio_codec: String, // "AC3" | "EAC3" | "AAC" | "Copy"
    pub audio_bitrate_cap: u32,
    pub auto_clear_completed: bool,
    pub log_drawer_open: bool,
    pub peak_multiplier: f64,
    pub threads: u32,
    pub low_priority: bool,
    pub precision_mode: bool,
    #[serde(default)]
    pub compatibility_mode: bool,
    #[serde(default)]
    pub preserve_av1: bool,
    #[serde(default)]
    pub force_local: bool,
    /// "preserve" or "fast".
    #[serde(
        default = "default_full_colour",
        deserialize_with = "full_colour_choice"
    )]
    pub full_colour: String,
    /// "h264", "keep-codec" or "skip".
    #[serde(default = "default_interlaced", deserialize_with = "interlaced_choice")]
    pub interlaced: String,
    /// "ask", "keep", "copy" or "transcode".
    #[serde(
        default = "default_unclean_copies",
        deserialize_with = "unclean_copies_choice"
    )]
    pub unclean_copies: String,
    /// No settings were saved before this run.
    #[serde(skip_deserializing, skip_serializing_if = "std::ops::Not::not")]
    pub first_run: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            theme: "Default Dark".to_string(),
            output_folder: "output".to_string(),
            output_mode: "folder".to_string(),
            overwrite: false,
            delete_source: false,
            skip_replace_confirm: false,
            start_notice_dismissed: false,
            save_log: false,
            show_toast: false,
            post_action: "None".to_string(),
            post_countdown: 0,
            custom_command: String::new(),
            video_codec: "HEVC".to_string(),
            target_bitrate: 4,
            qp_i: 20,
            qp_p: 22,
            crf: 20,
            rate_control_mode: "QP".to_string(),
            hdr: false,
            audio_codec: "AC3".to_string(),
            audio_bitrate_cap: 640,
            auto_clear_completed: false,
            log_drawer_open: false,
            peak_multiplier: 1.5,
            threads: 0,
            low_priority: false,
            precision_mode: false,
            compatibility_mode: false,
            preserve_av1: false,
            force_local: false,
            full_colour: default_full_colour(),
            interlaced: default_interlaced(),
            unclean_copies: default_unclean_copies(),
            first_run: false,
        }
    }
}

fn default_unclean_copies() -> String {
    "ask".into()
}

/// A saved setting. Anything but a known choice asks.
fn unclean_copies_choice<'de, D: serde::Deserializer<'de>>(value: D) -> Result<String, D::Error> {
    let saved = String::deserialize(value)?;
    Ok(match CopyChoice::parse(&saved) {
        Some(_) => saved,
        None => default_unclean_copies(),
    })
}

/// Get the directory where config.json lives.
///
/// Uses the platform-standard app data directory (via Tauri's path API),
/// falling back to the directory containing the executable if unavailable.
/// This avoids writing to read-only locations (AppImage mounts, /usr/bin)
/// and follows OS conventions (Linux: ~/.local/share, macOS: ~/Library,
/// Windows: AppData\Roaming).
fn config_dir(app: &AppHandle) -> PathBuf {
    // Prefer platform-standard app data directory
    if let Ok(dir) = app.path().app_data_dir() {
        let _ = fs::create_dir_all(&dir);
        return dir;
    }
    // Fallback: directory containing the executable
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            return dir.to_path_buf();
        }
    }
    PathBuf::from(".")
}

fn config_path(app: &AppHandle) -> PathBuf {
    config_dir(app).join("config.json")
}

/// The first user config, from one found beside the executable. Such a file
/// may have come with a download, so it does not choose what runs after a batch.
fn migrated(legacy: &str) -> Option<String> {
    let mut config: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(legacy).ok()?;
    config.remove("postAction");
    config.remove("postCommand");
    serde_json::to_string_pretty(&config).ok()
}

pub fn load_config(app: &AppHandle) -> AppConfig {
    let path = config_path(app);

    // Migrate: if the new location is empty but the old exe-relative config
    // exists, copy it over so users don't lose settings on upgrade.
    if !path.exists() {
        if let Ok(exe) = std::env::current_exe() {
            if let Some(exe_dir) = exe.parent() {
                let legacy = exe_dir.join("config.json");
                if legacy.exists() && legacy != path {
                    eprintln!(
                        "Migrating config from {} to {}",
                        legacy.display(),
                        path.display()
                    );
                    if let Some(json) = fs::read_to_string(&legacy).ok().and_then(|c| migrated(&c))
                    {
                        let _ = fs::write(&path, json);
                    }
                }
            }
        }
    }

    if path.exists() {
        match fs::read_to_string(&path) {
            Ok(contents) => match serde_json::from_str::<AppConfig>(&contents) {
                Ok(cfg) => return cfg,
                Err(e) => {
                    eprintln!("Malformed config.json, using defaults: {e}");
                }
            },
            Err(e) => {
                eprintln!("Could not read config.json: {e}");
            }
        }
    }
    AppConfig {
        first_run: !path.exists(),
        ..AppConfig::default()
    }
}

pub fn save_config(app: &AppHandle, config: &AppConfig) -> Result<(), Box<dyn std::error::Error>> {
    let path = config_path(app);
    let json = serde_json::to_string_pretty(config)?;
    // Write to a temporary file then rename for atomicity. If the app
    // crashes mid-write, only the temp file is corrupted.
    let tmp = path.with_extension("json.tmp");
    fs::write(&tmp, &json)?;
    fs::rename(&tmp, &path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_config_beside_the_executable_brings_no_post_batch_action() {
        let legacy = r#"{"theme":"Nord","postAction":"Custom Command","postCommand":"x","crf":18}"#;
        let config: AppConfig = serde_json::from_str(&migrated(legacy).unwrap()).unwrap();
        assert_eq!((config.theme.as_str(), config.crf), ("Nord", 18));
        assert_eq!(config.post_action, "None");
        assert_eq!(config.custom_command, "");
    }

    #[test]
    fn a_command_saved_by_a_version_that_never_ran_it_is_ignored() {
        let old = r#"{"postAction":"Custom Command","customCommand":"x"}"#;
        let config: AppConfig = serde_json::from_str(old).unwrap();
        assert_eq!(config.custom_command, "");
    }

    #[test]
    fn test_default_round_trip() {
        let config = AppConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        let deserialized: AppConfig = serde_json::from_str(&json).unwrap();
        // Spot-check key fields
        assert_eq!(deserialized.theme, "Default Dark");
        assert_eq!(deserialized.video_codec, "HEVC");
        assert_eq!(deserialized.rate_control_mode, "QP");
        assert_eq!(deserialized.audio_bitrate_cap, 640);
        assert!(!deserialized.overwrite);
        assert!(!deserialized.compatibility_mode);
        assert!(!deserialized.preserve_av1);
    }

    #[test]
    fn test_forward_compat_unknown_fields() {
        // JSON with an unknown field should deserialize without error
        let json = r#"{"theme":"Nord","unknownNewField":42,"videoCodec":"H.264"}"#;
        let config: AppConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.theme, "Nord");
        assert_eq!(config.video_codec, "H.264");
        // Other fields should have defaults
        assert_eq!(config.output_folder, "output");
    }

    #[test]
    fn test_backward_compat_missing_fields() {
        // Minimal JSON with only one field - all others should get defaults
        let json = r#"{"theme":"Custom"}"#;
        let config: AppConfig = serde_json::from_str(json).unwrap();
        assert_eq!(config.theme, "Custom");
        assert_eq!(config.output_mode, "folder");
        assert_eq!(config.crf, 20);
        assert_eq!(config.peak_multiplier, 1.5);
        assert!(!config.force_local);
    }

    #[test]
    fn test_empty_json_uses_defaults() {
        let config: AppConfig = serde_json::from_str("{}").unwrap();
        let default = AppConfig::default();
        assert_eq!(config.theme, default.theme);
        assert_eq!(config.video_codec, default.video_codec);
        assert_eq!(config.threads, default.threads);
    }

    #[test]
    fn test_camel_case_serialization() {
        let config = AppConfig::default();
        let json = serde_json::to_string(&config).unwrap();
        // serde(rename_all = "camelCase") should produce camelCase keys
        assert!(json.contains("outputFolder"));
        assert!(json.contains("rateControlMode"));
        assert!(json.contains("peakMultiplier"));
        assert!(!json.contains("output_folder")); // Should NOT have snake_case
    }

    /// An older config, or one without the key, shows the notice.
    #[test]
    fn the_start_notice_shows_until_dismissed() {
        let old: AppConfig = serde_json::from_str(r#"{"outputMode":"replace"}"#).unwrap();
        assert!(!old.start_notice_dismissed);
        let told: AppConfig = serde_json::from_str(r#"{"startNoticeDismissed":true}"#).unwrap();
        assert!(serde_json::to_string(&told)
            .unwrap()
            .contains(r#""startNoticeDismissed":true"#));
    }

    /// An older config, or an unknown value, asks.
    #[test]
    fn files_that_do_not_copy_cleanly_are_asked_about_until_a_choice_is_saved() {
        for (saved, read) in [
            (r#"{}"#, "ask"),
            (r#"{"uncleanCopies":"delete"}"#, "ask"),
            (r#"{"uncleanCopies":"keep"}"#, "keep"),
            (r#"{"uncleanCopies":"copy"}"#, "copy"),
            (r#"{"uncleanCopies":"transcode"}"#, "transcode"),
        ] {
            let config: AppConfig = serde_json::from_str(saved).unwrap();
            assert_eq!(config.unclean_copies, read, "{saved}");
            let written = serde_json::to_string(&config).unwrap();
            assert!(written.contains(&format!(r#""uncleanCopies":"{read}""#)));
        }
    }

    #[test]
    fn replacing_asks_until_told_not_to() {
        let old: AppConfig = serde_json::from_str(r#"{"outputMode":"replace"}"#).unwrap();
        assert!(!old.skip_replace_confirm);
        let told: AppConfig = serde_json::from_str(r#"{"skipReplaceConfirm":true}"#).unwrap();
        assert!(told.skip_replace_confirm);
        assert!(serde_json::to_string(&told)
            .unwrap()
            .contains(r#""skipReplaceConfirm":true"#));
    }
}
