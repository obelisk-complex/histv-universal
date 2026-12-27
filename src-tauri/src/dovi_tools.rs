//! Dolby Vision and HDR10+ tool discovery and capability reporting.
//!
//! Mirrors the `ffmpeg.rs` pattern: discover MP4Box at startup, cache its
//! path, offer download if absent. The `dolby_vision` and `hdr10plus`
//! crates are compiled in and always available.

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use crate::events::EventSink;

// ── Cached MP4Box path and version ────────────────────────────────

/// Subdirectory of the app-data bin directory holding the Windows and macOS
/// GPAC files, apart from the ffmpeg downloads.
const GPAC_DIR: &str = "gpac";

static MP4BOX_PATH: RwLock<Option<PathBuf>> = RwLock::new(None);
/// Whether the discovered MP4Box supports the `:dvp=` DV profile syntax (GPAC >= 2.2).
/// Set during init() after running `MP4Box -version`.
static MP4BOX_DVP_OK: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Cached result of `path.exists()` for the resolved MP4Box path,
/// matching the `MP4BOX_DVP_OK` pattern to avoid per-call stat syscalls.
static MP4BOX_EXISTS: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

#[cfg(target_os = "windows")]
const EXE_EXT: &str = ".exe";
#[cfg(not(target_os = "windows"))]
const EXE_EXT: &str = "";

/// Reports which DV/HDR10+ capabilities are available.
pub struct DoviCapabilities {
    /// dolby_vision crate is compiled in (always true when `dovi` feature is enabled).
    pub can_process_dovi: bool,
    /// hdr10plus crate is compiled in (always true when `dovi` feature is enabled).
    pub can_process_hdr10plus: bool,
    /// MP4Box binary found AND supports `:dvp=` syntax (GPAC >= 2.2).
    /// Required for Tier 1 (full DV preservation).
    pub can_package_dovi_mp4: bool,
}

/// Query current capabilities based on compiled features and discovered tools.
/// Uses cached `AtomicBool` flags set at `init()`/`reinit()` time to avoid
/// per-call stat syscalls.
pub fn capabilities() -> DoviCapabilities {
    let has_mp4box = MP4BOX_EXISTS.load(std::sync::atomic::Ordering::Relaxed);
    let dvp_ok = MP4BOX_DVP_OK.load(std::sync::atomic::Ordering::Relaxed);

    DoviCapabilities {
        can_process_dovi: cfg!(feature = "dovi"),
        can_process_hdr10plus: cfg!(feature = "dovi"),
        can_package_dovi_mp4: has_mp4box && dvp_ok,
    }
}

// ── Init / resolve ────────────────────────────────────────────────

/// Resolve and cache the MP4Box path. Safe to call multiple times
/// (e.g. after downloading MP4Box). Called once at startup and again
/// after download — concurrent calls are safe (RwLock + AtomicBool)
/// but not expected in normal operation.
pub fn init(resource_dir: Option<&Path>, sink: &dyn EventSink) {
    let name = format!("MP4Box{EXE_EXT}");
    let path = resolve_mp4box(resource_dir, &name);
    // resolve_mp4box returns a path that .exists() (or a bare name for PATH lookup).
    // Cache the result to avoid redundant stat syscalls.
    let found = path.exists();
    let is_bare = path.components().count() == 1;
    log_resolved(sink, &path, found);

    // Run MP4Box -version to verify the binary actually works. A binary that
    // exists on disk but fails to execute (missing shared libraries, wrong
    // architecture, permission denied) is not usable - treat it as absent so
    // the download prompt reappears on next launch.
    let (dvp_ok, binary_works) = if found || is_bare {
        let dvp = check_mp4box_version(&path, sink);
        // check_mp4box_version returns false for two reasons: (1) the binary
        // can't run at all (missing libs), or (2) it runs but is too old for
        // :dvp= syntax. In case (2) the binary is still usable for basic
        // MP4 muxing, so check whether it can at least execute.
        let works = dvp || can_execute(&path);
        (dvp, works)
    } else {
        (false, false)
    };
    MP4BOX_DVP_OK.store(dvp_ok, std::sync::atomic::Ordering::Relaxed);
    MP4BOX_EXISTS.store(binary_works, std::sync::atomic::Ordering::Relaxed);

    if let Ok(mut w) = MP4BOX_PATH.write() {
        *w = Some(path);
    }
}

/// Re-resolve after a download. Delegates to `init`.
pub fn reinit(resource_dir: Option<&Path>, sink: &dyn EventSink) {
    init(resource_dir, sink);
}

fn log_resolved(sink: &dyn EventSink, path: &Path, found: bool) {
    if found {
        sink.log(&format!("[dovi] MP4Box resolved: {}", path.display()));
    } else if path.components().count() == 1 {
        sink.log("[dovi] MP4Box not found in known locations, will try PATH");
    } else {
        sink.log(&format!("[dovi] MP4Box not found: {}", path.display()));
    }
}

/// Run `MP4Box -version` and check the output for DV syntax support.
fn check_mp4box_version(path: &Path, sink: &dyn EventSink) -> bool {
    let output = std::process::Command::new(path)
        .arg("-version")
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .output();

    match output {
        Ok(o) if o.status.success() => {
            let combined = format!(
                "{}{}",
                String::from_utf8_lossy(&o.stdout),
                String::from_utf8_lossy(&o.stderr),
            );
            let ok = mp4box_supports_dvp(&combined);
            if ok {
                if let Some(major) = parse_mp4box_version(&combined) {
                    sink.log(&format!(
                        "[dovi] MP4Box GPAC version {}.x — DV packaging supported",
                        major
                    ));
                }
            } else {
                sink.log("[dovi] WARNING: MP4Box version too old for DV packaging (need GPAC >= 2.2). DV files will fall back to HDR10.");
            }
            ok
        }
        _ => {
            sink.log("[dovi] WARNING: Could not determine MP4Box version");
            false
        }
    }
}

/// Check whether `-version` runs and exits successfully. A missing shared
/// library lets the process start and then fail, so launching is not enough.
fn can_execute(path: &Path) -> bool {
    std::process::Command::new(path)
        .arg("-version")
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Parse the GPAC major version from `MP4Box -version` output.
///
/// Returns the major version number: `26` for "26.02", `2` for "2.2.0".
/// The `:dvp=` DV profile syntax requires GPAC >= 2.2. Older versions
/// used `:dv-profile=` which we don't support. Returns None if the
/// version cannot be determined.
pub fn parse_mp4box_version(version_output: &str) -> Option<u32> {
    // Format: "MP4Box - GPAC version 26.02-rev..." or "GPAC version 2.2.0-..."
    let marker = "GPAC version ";
    let ver_start = version_output.find(marker)? + marker.len();
    let ver_str = &version_output[ver_start..];
    // Take the first numeric segment (before '.' or '-')
    let major_str: String = ver_str.chars().take_while(|c| c.is_ascii_digit()).collect();
    major_str.parse().ok()
}

/// Check if the installed MP4Box supports the `:dvp=` DV profile syntax.
///
/// GPAC versions use either `MAJOR.MINOR` (old: 2.0, 2.2) or `YY.MM`
/// (new: 23.06, 24.02, 26.02). The `:dvp=` syntax was introduced in
/// GPAC 2.2. Since YY.MM versions have major >= 23, any major >= 3
/// is guaranteed to support it.
pub fn mp4box_supports_dvp(version_output: &str) -> bool {
    match parse_mp4box_version(version_output) {
        Some(major) if major >= 3 => true, // YY.MM format (23+) or old 3.x+
        Some(2) => {
            // Old format: need to check minor >= 2
            let marker = "GPAC version 2.";
            if let Some(pos) = version_output.find(marker) {
                let after = &version_output[pos + marker.len()..];
                let minor: String = after.chars().take_while(|c| c.is_ascii_digit()).collect();
                minor.parse::<u32>().map(|m| m >= 2).unwrap_or(false)
            } else {
                false
            }
        }
        _ => false, // Version 0, 1, or unparseable — too old
    }
}

/// Return a configured Command for MP4Box.
pub fn mp4box_command() -> tokio::process::Command {
    let path = MP4BOX_PATH
        .read()
        .ok()
        .and_then(|r| r.clone())
        .unwrap_or_else(|| PathBuf::from(format!("MP4Box{EXE_EXT}")));

    #[allow(unused_mut)]
    let mut cmd = tokio::process::Command::new(&path);
    cmd.kill_on_drop(true);
    #[cfg(target_os = "windows")]
    crate::ffmpeg::hide_window(&mut cmd);
    cmd
}

// ── Binary resolution ─────────────────────────────────────────────

fn resolve_mp4box(resource_dir: Option<&Path>, name: &str) -> PathBuf {
    // 1. Tauri resource/sidecar directory
    if let Some(dir) = resource_dir {
        let p = dir.join(name);
        if p.exists() {
            return p;
        }
    }

    // 2. Same directory as the running executable
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let p = dir.join(name);
            if p.exists() {
                return p;
            }
        }
    }

    // 3. App-data bin directory (where ffmpeg downloads go too)
    if let Some(p) = crate::ffmpeg::app_data_bin_dir().and_then(|d| find_in_bin_dir(&d, name)) {
        return p;
    }

    // 4. Well-known platform directories
    #[cfg(target_os = "linux")]
    {
        for dir in &["/usr/bin", "/usr/local/bin", "/snap/bin"] {
            let p = PathBuf::from(dir).join(name);
            if p.exists() {
                return p;
            }
        }
    }
    #[cfg(target_os = "macos")]
    {
        for dir in &["/opt/homebrew/bin", "/usr/local/bin"] {
            let p = PathBuf::from(dir).join(name);
            if p.exists() {
                return p;
            }
        }
    }
    #[cfg(target_os = "windows")]
    {
        // Check common install locations
        if let Ok(pf) = std::env::var("ProgramFiles") {
            let p = PathBuf::from(&pf).join("GPAC").join(name);
            if p.exists() {
                return p;
            }
        }
    }

    // 5. Bare name fallback (OS PATH lookup at spawn time)
    PathBuf::from(name)
}

// ── Download ──────────────────────────────────────────────────────

/// GPAC download metadata: URL and optional SHA-256 checksum.
/// When `sha256` is empty, the downloaded archive is validated by checking
/// its magic bytes instead (see `validate_archive_header`).
#[cfg(feature = "downloader")]
struct GpacDownload {
    url: String,
    sha256: String,
}

/// Hardcoded fallback download info for GPAC 26.07.
#[cfg(feature = "downloader")]
fn mp4box_fallback_info() -> Option<GpacDownload> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Some(GpacDownload {
            url: "https://download.tsi.telecom-paristech.fr/gpac/release/26.07/gpac_26.07-rev0-ga07cbfff-master_amd64.deb".to_string(),
            sha256: "3c2a8f5f8a7b5c013c3170b1ccad2c6994e6959f49c7e98830fde8dd4fb2f053".to_string(),
        })
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Some(GpacDownload {
            url: "https://download.tsi.telecom-paristech.fr/gpac/release/26.07/gpac-26.07-rev0-ga07cbfff-master-x64.exe".to_string(),
            sha256: String::new(),
        })
    }
    #[cfg(all(
        target_os = "macos",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        Some(GpacDownload {
            url: "https://download.tsi.telecom-paristech.fr/gpac/release/26.07/gpac-26.07-rev0-ga07cbfff-master.pkg".to_string(),
            sha256: String::new(),
        })
    }
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(
            target_os = "macos",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
    )))]
    {
        None
    }
}

/// The asset filename suffix we look for in GPAC GitHub releases.
#[cfg(feature = "downloader")]
fn gpac_asset_suffix() -> Option<&'static str> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Some("_amd64.deb")
    }
    #[cfg(all(target_os = "windows", target_arch = "x86_64"))]
    {
        Some("-x64.exe")
    }
    #[cfg(all(
        target_os = "macos",
        any(target_arch = "x86_64", target_arch = "aarch64")
    ))]
    {
        Some(".pkg")
    }
    #[cfg(not(any(
        all(target_os = "linux", target_arch = "x86_64"),
        all(target_os = "windows", target_arch = "x86_64"),
        all(
            target_os = "macos",
            any(target_arch = "x86_64", target_arch = "aarch64")
        ),
    )))]
    {
        None
    }
}

/// Query the GitHub Releases API for the latest GPAC release and return a
/// download URL for the current platform. This avoids pinning to a specific
/// GPAC version whose download URL may rot over time. Falls back to `None`
/// on any error (rate-limit, network failure, missing asset, etc.), letting
/// the caller use hardcoded fallback URLs instead.
#[cfg(feature = "downloader")]
async fn discover_gpac_release(
    client: &reqwest::Client,
    sink: &dyn EventSink,
) -> Option<GpacDownload> {
    let suffix = gpac_asset_suffix()?;

    let api_url = "https://api.github.com/repos/gpac/gpac/releases/latest";
    sink.log("[dovi] Querying GitHub API for latest GPAC release...");

    let resp = client
        .get(api_url)
        .header("User-Agent", "histv-encoder/2.5")
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .ok()?;

    if !resp.status().is_success() {
        sink.log(&format!(
            "[dovi] GitHub API returned HTTP {} — will use hardcoded fallback",
            resp.status()
        ));
        return None;
    }

    let text = resp.text().await.ok()?;
    let body: serde_json::Value = serde_json::from_str(&text).ok()?;
    let assets = body.get("assets").and_then(|v| v.as_array())?;

    for asset in assets {
        let name = asset.get("name").and_then(|v| v.as_str())?;
        if name.ends_with(suffix) {
            let url = asset
                .get("browser_download_url")
                .and_then(|v| v.as_str())?
                .to_string();
            let tag = body
                .get("tag_name")
                .and_then(|v: &serde_json::Value| v.as_str())
                .unwrap_or("unknown");
            sink.log(&format!("[dovi] Found GPAC release {tag}: {name}"));
            return Some(GpacDownload {
                url,
                // Dynamic releases have no pre-computed checksum; integrity
                // is verified via HTTPS transport + archive header validation.
                sha256: String::new(),
            });
        }
    }

    sink.log("[dovi] No matching asset found in latest GitHub release");
    None
}

/// Validate that `bytes` looks like a genuine archive for the current platform
/// by checking file header magic bytes. Returns `Ok(())` or an error message.
#[cfg(feature = "downloader")]
fn validate_archive_header(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() < 8 {
        return Err("Downloaded file is too small to be a valid archive".to_string());
    }

    // .deb  — starts with "!<arch>\n"
    #[cfg(target_os = "linux")]
    {
        if &bytes[..8] != b"!<arch>\n" {
            return Err(
                "Downloaded file does not appear to be a valid .deb archive \
                 (bad magic bytes)"
                    .to_string(),
            );
        }
    }

    // .pkg (xar archive) — starts with "xar!" (0x78617221)
    #[cfg(target_os = "macos")]
    {
        if &bytes[..4] != b"xar!" {
            return Err(
                "Downloaded file does not appear to be a valid .pkg archive \
                 (bad magic bytes)"
                    .to_string(),
            );
        }
    }

    // .exe (PE) — starts with "MZ"
    #[cfg(target_os = "windows")]
    {
        if &bytes[..2] != b"MZ" {
            return Err("Downloaded file does not appear to be a valid .exe \
                 (bad magic bytes)"
                .to_string());
        }
    }

    Ok(())
}

/// Download MP4Box to the app-data bin directory.
///
/// Strategy:
/// 1. Query the GitHub Releases API for the latest GPAC version.
/// 2. If that fails, fall back to hardcoded URLs (GPAC 26.07).
/// 3. For pinned URLs, verify the SHA-256 checksum; for dynamic URLs,
///    validate the archive header magic bytes instead.
#[cfg(feature = "downloader")]
pub async fn download_mp4box(sink: &dyn EventSink) -> Result<(), String> {
    let target_dir = crate::ffmpeg::app_data_bin_dir()
        .ok_or_else(|| "Could not determine app data directory".to_string())?;

    std::fs::create_dir_all(&target_dir)
        .map_err(|e| format!("Could not create directory {}: {e}", target_dir.display()))?;

    let client = crate::ffmpeg::download_client()?;

    // Try GitHub API first, then fall back to hardcoded URLs.
    let info = match discover_gpac_release(&client, sink).await {
        Some(info) => info,
        None => {
            sink.log("[dovi] Falling back to hardcoded GPAC download URL");
            mp4box_fallback_info().ok_or_else(|| {
                "Automatic MP4Box download is not available for this platform.".to_string()
            })?
        }
    };
    let url = &info.url;

    sink.log(&format!("[dovi] Downloading GPAC (MP4Box) from {url}..."));

    let response = client
        .get(url)
        .send()
        .await
        .map_err(|e| format!("Download failed: {e}"))?;

    if !response.status().is_success() {
        return Err(format!("Download failed: HTTP {}", response.status()));
    }

    let bytes = response
        .bytes()
        .await
        .map_err(|e| format!("Failed to read download: {e}"))?;

    // Verify integrity: use SHA-256 if a checksum is pinned, otherwise
    // validate the archive header magic bytes.
    if !info.sha256.is_empty() {
        use sha2::{Digest, Sha256};
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        let actual = format!("{:x}", hasher.finalize());
        if actual != info.sha256 {
            return Err(format!(
                "Checksum mismatch: expected {}, got {}. Download may be corrupted or tampered with.",
                info.sha256, actual,
            ));
        }
        sink.log("[dovi] SHA-256 checksum verified");
    } else {
        validate_archive_header(&bytes)?;
        sink.log(
            "[dovi] WARNING: No pinned checksum for this release. \
             Archive header validated; integrity relies on HTTPS transport.",
        );
    }

    sink.log("[dovi] Extracting MP4Box...");

    #[cfg(target_os = "linux")]
    extract_from_deb(&bytes, &target_dir, sink)?;

    #[cfg(target_os = "macos")]
    extract_from_pkg(&bytes, &target_dir, sink)?;

    #[cfg(target_os = "windows")]
    extract_from_exe(&bytes, &target_dir, sink)?;

    // Verify the binary exists and starts
    let mp4box_path = find_in_bin_dir(&target_dir, &format!("MP4Box{EXE_EXT}"))
        .ok_or_else(|| "Extraction completed but MP4Box not found".to_string())?;
    if !can_execute(&mp4box_path) {
        #[cfg(target_os = "windows")]
        let hint = ". Install the Microsoft Visual C++ Redistributable (x64), then try again";
        #[cfg(not(target_os = "windows"))]
        let hint = "";
        return Err(format!(
            "MP4Box was installed to {} but does not run{hint}",
            mp4box_path.display()
        ));
    }

    sink.log("[dovi] MP4Box ready!");
    sink.log(&format!(
        "[dovi] MP4Box installed to {}",
        mp4box_path.display()
    ));

    Ok(())
}

/// Extract MP4Box from a .deb package.
///
/// GPAC's MP4Box is dynamically linked against libgpac and other system libs,
/// so standalone extraction doesn't work reliably. Strategy:
/// 1. Try `dpkg -i` (needs root/sudo) for a proper system install
/// 2. Fall back to `dpkg-deb -x` + copy binary + libs to target_dir
///    with a wrapper script that sets LD_LIBRARY_PATH
#[cfg(all(feature = "downloader", target_os = "linux"))]
fn extract_from_deb(
    deb_bytes: &[u8],
    target_dir: &Path,
    sink: &dyn EventSink,
) -> Result<(), String> {
    // Use tempfile::TempDir to avoid race conditions when multiple
    // instances attempt to download concurrently.
    let tmp_dir =
        tempfile::tempdir_in(target_dir).map_err(|e| format!("Failed to create temp dir: {e}"))?;

    let deb_path = tmp_dir.path().join("gpac.deb");
    std::fs::write(&deb_path, deb_bytes).map_err(|e| format!("Failed to write .deb: {e}"))?;

    // Strategy 1: try dpkg -i for a full system install
    // (This puts MP4Box in /usr/bin where our resolver will find it)
    sink.log("[dovi] Attempting system install via dpkg...");
    let dpkg_result = std::process::Command::new("dpkg")
        .args(["-i", &deb_path.to_string_lossy()])
        .output();

    if let Ok(o) = dpkg_result {
        if o.status.success() {
            // dpkg succeeded - fix any missing deps if dpkg flagged them
            let stderr = String::from_utf8_lossy(&o.stderr);
            if stderr.contains("dependency problems") {
                let _ = std::process::Command::new("apt-get")
                    .args(["install", "-f", "-y"])
                    .output();
            }
            // TempDir auto-cleans on drop
            sink.log("[dovi] GPAC installed system-wide via dpkg");
            return Ok(());
        }
    }

    // Strategy 2: extract the .deb contents and copy MP4Box + libgpac
    sink.log("[dovi] System install failed (no root?), extracting locally...");
    let deb_extract = tmp_dir.path().join("deb_contents");
    let _ = std::fs::create_dir_all(&deb_extract);

    let output = std::process::Command::new("dpkg-deb")
        .args([
            "-x",
            &deb_path.to_string_lossy(),
            &deb_extract.to_string_lossy(),
        ])
        .output();

    let extracted = match output {
        Ok(o) if o.status.success() => true,
        _ => {
            sink.log("[dovi] dpkg-deb not available, trying ar + tar...");
            extract_deb_manual(&deb_path, &deb_extract)?
        }
    };

    if !extracted {
        return Err("Could not extract .deb package".to_string());
    }

    // Copy the MP4Box binary as MP4Box.bin (the wrapper becomes "MP4Box")
    if let Some(src) = find_binary_recursive(&deb_extract, &|n| n == "MP4Box") {
        let real_dst = target_dir.join("MP4Box.bin");
        if std::fs::rename(&src, &real_dst).is_err() {
            std::fs::copy(&src, &real_dst).map_err(|e| format!("Could not copy MP4Box: {e}"))?;
        }
        set_executable_mode(&real_dst);
    } else {
        return Err("MP4Box binary not found in GPAC .deb package".to_string());
    }

    // Copy libgpac shared library next to MP4Box
    let lib_dir = target_dir.join("lib");
    let _ = std::fs::create_dir_all(&lib_dir);
    if let Some(libgpac) = find_file_recursive(&deb_extract, "libgpac.so") {
        let _ = std::fs::copy(
            &libgpac,
            lib_dir.join(libgpac.file_name().unwrap_or_default()),
        );
        let soname = libgpac.file_name().unwrap_or_default().to_string_lossy();
        if soname.contains(".so.") {
            let base = soname.split('.').take(3).collect::<Vec<_>>().join(".");
            let _ = std::os::unix::fs::symlink(
                libgpac.file_name().unwrap_or_default(),
                lib_dir.join(&base),
            );
        }
    }

    // Create a wrapper script as "MP4Box" so the resolver finds it.
    // The wrapper sets LD_LIBRARY_PATH so libgpac is found at runtime.
    let wrapper_path = target_dir.join("MP4Box");
    let wrapper_content = format!(
        "#!/bin/sh\nLD_LIBRARY_PATH=\"{}:$LD_LIBRARY_PATH\" exec \"{}\" \"$@\"\n",
        lib_dir.display(),
        target_dir.join("MP4Box.bin").display(),
    );
    std::fs::write(&wrapper_path, &wrapper_content)
        .map_err(|e| format!("Could not write wrapper script: {e}"))?;
    set_executable_mode(&wrapper_path);

    // TempDir auto-cleans on drop
    sink.log("[dovi] MP4Box extracted locally with wrapper script");
    Ok(())
}

/// Manual .deb extraction using ar + tar (fallback when dpkg-deb is not available).
#[cfg(all(feature = "downloader", target_os = "linux"))]
fn extract_deb_manual(deb_path: &Path, dest: &Path) -> Result<bool, String> {
    let parent = dest.parent().unwrap_or(dest);
    let tmp =
        tempfile::tempdir_in(parent).map_err(|e| format!("Failed to create temp dir: {e}"))?;

    let ar_out = std::process::Command::new("ar")
        .args(["x", &deb_path.to_string_lossy()])
        .current_dir(tmp.path())
        .output()
        .map_err(|e| format!("ar failed: {e}"))?;

    if !ar_out.status.success() {
        return Err("ar extraction failed".to_string());
    }

    if let Ok(entries) = std::fs::read_dir(tmp.path()) {
        for entry in entries.flatten() {
            let name = entry.file_name().to_string_lossy().to_string();
            if name.starts_with("data.tar") {
                let tar_out = std::process::Command::new("tar")
                    .args([
                        "xf",
                        &entry.path().to_string_lossy(),
                        "-C",
                        &dest.to_string_lossy(),
                    ])
                    .output()
                    .map_err(|e| format!("tar failed: {e}"))?;

                // TempDir auto-cleans on drop
                return Ok(tar_out.status.success());
            }
        }
    }

    Err("No data.tar.* found in .deb".to_string())
}

#[cfg(all(feature = "downloader", target_os = "linux"))]
fn set_executable_mode(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_mode(0o755);
        let _ = std::fs::set_permissions(path, perms);
    }
}

/// Recursively find a file whose name starts with the given prefix.
#[cfg(all(feature = "downloader", target_os = "linux"))]
fn find_file_recursive(dir: &Path, prefix: &str) -> Option<PathBuf> {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() {
                if let Some(name) = p.file_name() {
                    if name.to_string_lossy().starts_with(prefix) {
                        return Some(p);
                    }
                }
            }
            if p.is_dir() {
                if let Some(found) = find_file_recursive(&p, prefix) {
                    return Some(found);
                }
            }
        }
    }
    None
}

/// Extract MP4Box from a macOS .pkg.
#[cfg(all(feature = "downloader", target_os = "macos"))]
fn extract_from_pkg(
    pkg_bytes: &[u8],
    target_dir: &Path,
    _sink: &dyn EventSink,
) -> Result<(), String> {
    let tmp_dir =
        tempfile::tempdir_in(target_dir).map_err(|e| format!("Failed to create temp dir: {e}"))?;

    let pkg_path = tmp_dir.path().join("gpac.pkg");
    std::fs::write(&pkg_path, pkg_bytes).map_err(|e| format!("Failed to write .pkg: {e}"))?;

    let expand_dir = tmp_dir.path().join("expanded");
    let _ = std::fs::create_dir_all(&expand_dir);

    // pkgutil --expand to unpack the .pkg
    let output = std::process::Command::new("pkgutil")
        .args([
            "--expand-full",
            &pkg_path.to_string_lossy(),
            &expand_dir.to_string_lossy(),
        ])
        .output()
        .map_err(|e| format!("pkgutil failed: {e}"))?;

    if !output.status.success() {
        return Err("pkgutil extraction failed".to_string());
    }

    install_gpac(&expand_dir, target_dir, "MP4Box")?;

    // TempDir auto-cleans on drop
    Ok(())
}

/// Extract MP4Box from a Windows installer.
/// The GPAC Windows installer is NSIS-based. We use 7z to extract if available,
/// otherwise prompt the user to install GPAC manually.
#[cfg(all(feature = "downloader", target_os = "windows"))]
fn extract_from_exe(
    exe_bytes: &[u8],
    target_dir: &Path,
    _sink: &dyn EventSink,
) -> Result<(), String> {
    let tmp_dir =
        tempfile::tempdir_in(target_dir).map_err(|e| format!("Failed to create temp dir: {e}"))?;

    let exe_path = tmp_dir.path().join("gpac_installer.exe");
    std::fs::write(&exe_path, exe_bytes).map_err(|e| format!("Failed to write installer: {e}"))?;

    // Try 7z extraction (NSIS installers can be unpacked with 7z)
    let output = std::process::Command::new("7z")
        .args([
            "x",
            &exe_path.to_string_lossy(),
            &format!("-o{}", tmp_dir.path().display()),
            "-y",
        ])
        .output();

    match output {
        Ok(o) if o.status.success() => {}
        _ => {
            return Err(
                "Could not extract GPAC installer. Please install GPAC manually from gpac.io"
                    .to_string(),
            );
        }
    }

    install_gpac(tmp_dir.path(), target_dir, "MP4Box.exe")?;

    // TempDir auto-cleans on drop
    Ok(())
}

/// Copy MP4Box and the files it loads from an unpacked GPAC installer into
/// `target_dir/gpac`, replacing an earlier install, and return the MP4Box path.
///
/// Windows: MP4Box.exe needs the DLLs beside it. macOS: MP4Box loads its
/// libraries from `lib/` beside it.
#[cfg(all(
    feature = "downloader",
    any(test, target_os = "windows", target_os = "macos")
))]
fn install_gpac(unpacked: &Path, target_dir: &Path, name: &str) -> Result<PathBuf, String> {
    // The Windows installer spells it "mp4box.exe".
    let exe = find_binary_recursive(unpacked, &|n| n.eq_ignore_ascii_case(name))
        .ok_or_else(|| format!("{name} not found in the GPAC installer"))?;
    let source = exe.parent().unwrap_or(unpacked);

    let fail = |e: std::io::Error| format!("Could not install GPAC: {e}");
    let tmp = tempfile::tempdir_in(target_dir).map_err(fail)?;
    let staging = tmp.path().join(GPAC_DIR);
    std::fs::create_dir(&staging).map_err(fail)?;

    for entry in std::fs::read_dir(source).map_err(fail)? {
        let path = entry.map_err(fail)?.path();
        let Some(file_name) = path.file_name() else {
            continue;
        };
        let wanted = if path.is_dir() {
            ["lib", "modules", "share"].iter().any(|d| file_name == *d)
        } else {
            path.extension()
                .is_some_and(|x| x.eq_ignore_ascii_case("dll"))
        };
        if wanted {
            std::fs::rename(&path, staging.join(file_name)).map_err(fail)?;
        }
    }
    std::fs::rename(&exe, staging.join(name)).map_err(fail)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(staging.join(name), std::fs::Permissions::from_mode(0o755))
            .map_err(fail)?;
    }

    let dest = target_dir.join(GPAC_DIR);
    if dest.exists() {
        std::fs::remove_dir_all(&dest).map_err(fail)?;
    }
    std::fs::rename(&staging, &dest).map_err(fail)?;
    Ok(dest.join(name))
}

/// MP4Box in the app-data bin directory: a full GPAC install in `gpac/`, or a
/// file directly in it (Linux wrapper, or placed there by hand).
fn find_in_bin_dir(bin: &Path, name: &str) -> Option<PathBuf> {
    [bin.join(GPAC_DIR).join(name), bin.join(name)]
        .into_iter()
        .find(|p| p.is_file())
}

/// Recursively find a file by name in a directory tree.
#[cfg(feature = "downloader")]
fn find_binary_recursive(
    dir: &Path,
    matches: &dyn Fn(&std::ffi::OsStr) -> bool,
) -> Option<PathBuf> {
    if let Ok(entries) = std::fs::read_dir(dir) {
        for entry in entries.flatten() {
            let p = entry.path();
            if p.is_file() && p.file_name().is_some_and(matches) {
                return Some(p);
            }
            if p.is_dir() {
                if let Some(found) = find_binary_recursive(&p, matches) {
                    return Some(found);
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_version_yymm_format() {
        let output = "MP4Box - GPAC version 26.02-rev0-g118e60a9-master";
        assert_eq!(parse_mp4box_version(output), Some(26));
    }

    #[test]
    fn parse_version_old_format() {
        let output = "MP4Box - GPAC version 2.2.0-rev123";
        assert_eq!(parse_mp4box_version(output), Some(2));
    }

    #[test]
    fn parse_version_garbage() {
        assert_eq!(parse_mp4box_version("no version here"), None);
        assert_eq!(parse_mp4box_version(""), None);
    }

    #[test]
    fn dvp_supported_yymm() {
        assert!(mp4box_supports_dvp("GPAC version 26.02-rev0"));
        assert!(mp4box_supports_dvp("GPAC version 23.06-rev0"));
        assert!(mp4box_supports_dvp("GPAC version 24.02-rev0"));
    }

    #[test]
    fn dvp_supported_old_22() {
        assert!(mp4box_supports_dvp("GPAC version 2.2.0-rev0"));
        assert!(mp4box_supports_dvp("GPAC version 2.3.0-rev0"));
    }

    #[test]
    fn dvp_not_supported_old() {
        assert!(!mp4box_supports_dvp("GPAC version 2.0.0-rev0"));
        assert!(!mp4box_supports_dvp("GPAC version 2.1.0-rev0"));
        assert!(!mp4box_supports_dvp("GPAC version 1.0.0-rev0"));
    }

    #[test]
    fn dvp_not_supported_unparseable() {
        assert!(!mp4box_supports_dvp(""));
        assert!(!mp4box_supports_dvp("not a version string"));
    }

    /// Write empty files at the `/`-separated paths under `root`.
    fn lay_out(root: &Path, files: &[&str]) {
        for f in files {
            let p = root.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, f).unwrap();
        }
    }

    /// The GPAC 26.07 Windows installer as 7z unpacks it, abridged.
    #[cfg(feature = "downloader")]
    #[test]
    fn windows_install_keeps_mp4box_beside_the_files_it_loads() {
        let (unpacked, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        lay_out(
            unpacked.path(),
            &[
                "mp4box.exe",
                "libgpac.dll",
                "avcodec-60.dll",
                "SDL2.dll",
                "share/default.cfg",
                "sdk/lib/libgpac.lib",
                "$PLUGINSDIR/System.dll",
            ],
        );
        let exe = install_gpac(unpacked.path(), bin.path(), "MP4Box.exe").unwrap();
        assert_eq!(exe.file_name().unwrap(), "MP4Box.exe");
        assert!(exe.is_file());
        let dir = exe.parent().unwrap();
        for f in [
            "libgpac.dll",
            "avcodec-60.dll",
            "SDL2.dll",
            "share/default.cfg",
        ] {
            assert!(dir.join(f).is_file(), "{f} is missing");
        }
    }

    /// The GPAC 26.07 macOS package as `pkgutil --expand-full` unpacks it, abridged.
    #[cfg(feature = "downloader")]
    #[test]
    fn macos_install_keeps_mp4box_beside_the_files_it_loads() {
        let (unpacked, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let app = "Payload/GPAC.app/Contents/MacOS";
        let files = [
            "MP4Box",
            "lib/libgpac.dylib",
            "lib/libavcodec.60.dylib",
            "modules/gm_validator.dylib",
            "share/default.cfg",
        ];
        for f in files {
            lay_out(unpacked.path(), &[&format!("{app}/{f}")]);
        }
        let exe = install_gpac(unpacked.path(), bin.path(), "MP4Box").unwrap();
        for f in files {
            assert!(exe.parent().unwrap().join(f).is_file(), "{f} is missing");
        }
    }

    #[cfg(feature = "downloader")]
    #[test]
    fn a_second_install_replaces_the_first() {
        let bin = tempfile::tempdir().unwrap();
        let install = |files: &[&str]| {
            let unpacked = tempfile::tempdir().unwrap();
            lay_out(unpacked.path(), files);
            install_gpac(unpacked.path(), bin.path(), "MP4Box").unwrap()
        };
        install(&["MP4Box", "lib/old.dylib"]);
        let exe = install(&["MP4Box", "lib/new.dylib"]);
        let lib = exe.parent().unwrap().join("lib");
        assert!(lib.join("new.dylib").is_file());
        assert!(!lib.join("old.dylib").exists());
    }

    /// Earlier versions left MP4Box alone in the bin directory, without its
    /// libraries, so a complete install has to win over it.
    #[cfg(feature = "downloader")]
    #[test]
    fn a_complete_install_wins_over_a_lone_binary_left_by_an_older_version() {
        let (unpacked, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        lay_out(bin.path(), &["MP4Box"]);
        lay_out(unpacked.path(), &["MP4Box", "lib/libgpac.dylib"]);
        let exe = install_gpac(unpacked.path(), bin.path(), "MP4Box").unwrap();
        assert_eq!(find_in_bin_dir(bin.path(), "MP4Box"), Some(exe));
    }

    /// A missing library makes the process start and then exit with an error.
    #[cfg(unix)]
    #[test]
    fn a_binary_that_exits_with_an_error_is_not_usable() {
        assert!(!can_execute(Path::new("/usr/bin/false")));
        assert!(can_execute(Path::new("/usr/bin/true")));
    }
}
