//! Dolby Vision and HDR10+ tool discovery and capability reporting.
//!
//! Mirrors the `ffmpeg.rs` pattern: discover MP4Box at startup, cache its
//! path, offer download if absent. The `dolby_vision` and `hdr10plus`
//! crates are compiled in and always available.

use std::path::{Path, PathBuf};
use std::sync::RwLock;

use crate::events::EventSink;

// ── Cached MP4Box path and version ────────────────────────────────

/// Subdirectory of the app-data bin directory holding a downloaded GPAC, apart
/// from the ffmpeg downloads.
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
    let path = resolve_mp4box(resource_dir, &name, sink);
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

fn resolve_mp4box(resource_dir: Option<&Path>, name: &str, sink: &dyn EventSink) -> PathBuf {
    let mut files = Vec::new();

    // 1. Tauri resource/sidecar directory
    if let Some(dir) = resource_dir {
        files.push(dir.join(name));
    }

    // 2. Same directory as the running executable
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            files.push(dir.join(name));
        }
    }

    // 3. App-data bin directory (where ffmpeg downloads go too)
    if let Some(dir) = crate::ffmpeg::app_data_bin_dir() {
        files.extend(bin_dir_candidates(&dir, name));
    }

    // 4. Well-known platform directories
    #[cfg(target_os = "linux")]
    {
        for dir in &["/usr/bin", "/usr/local/bin", "/snap/bin"] {
            files.push(PathBuf::from(dir).join(name));
        }
    }
    #[cfg(target_os = "macos")]
    {
        for dir in &["/opt/homebrew/bin", "/usr/local/bin"] {
            files.push(PathBuf::from(dir).join(name));
        }
    }
    #[cfg(target_os = "windows")]
    {
        // Check common install locations
        if let Ok(pf) = std::env::var("ProgramFiles") {
            files.push(PathBuf::from(&pf).join("GPAC").join(name));
        }
    }

    // 5. Bare name fallback (OS PATH lookup at spawn time)
    pick_mp4box(files, PathBuf::from(name), &|p| {
        let runs = can_execute(p);
        if !runs && p.is_file() {
            sink.log(&format!("[dovi] {} does not run", p.display()));
        }
        runs
    })
}

/// The first of `files`, then `bare` (looked up on PATH), that runs. When
/// none does, the first file present, so the log names it.
fn pick_mp4box(mut files: Vec<PathBuf>, bare: PathBuf, runs: &dyn Fn(&Path) -> bool) -> PathBuf {
    files.retain(|p| p.is_file());
    if let Some(p) = files.iter().find(|p| runs(p)) {
        return p.clone();
    }
    if runs(&bare) {
        return bare;
    }
    files.into_iter().next().unwrap_or(bare)
}

/// Where a downloaded MP4Box can be in the app-data bin directory: a GPAC
/// install in `gpac/`, or a file directly in it (left by an older version, or
/// placed there by hand).
fn bin_dir_candidates(bin: &Path, name: &str) -> [PathBuf; 2] {
    [bin.join(GPAC_DIR).join(name), bin.join(name)]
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
fn mp4box_fallback_info(os: &str, arch: &str) -> Option<GpacDownload> {
    let (file, sha256) = match (os, arch) {
        ("linux", "x86_64") => (
            "gpac_26.07-rev0-ga07cbfff-master_amd64.deb",
            "3c2a8f5f8a7b5c013c3170b1ccad2c6994e6959f49c7e98830fde8dd4fb2f053",
        ),
        ("windows", "x86_64") => (
            "gpac-26.07-rev0-ga07cbfff-master-x64.exe",
            "f4503b9b11453fde2908a2ea2a096d673b3a3037b15508986d45ddbf24b50cfb",
        ),
        ("macos", "x86_64" | "aarch64") => (
            "gpac-26.07-rev0-ga07cbfff-master.pkg",
            "d38c1c831e1e9b63ad7ea0d255b9801c27bbc1240933bd1bd7c99060a483fdf4",
        ),
        _ => return None,
    };
    Some(GpacDownload {
        url: format!("https://download.tsi.telecom-paristech.fr/gpac/release/26.07/{file}"),
        sha256: sha256.to_string(),
    })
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
            mp4box_fallback_info(std::env::consts::OS, std::env::consts::ARCH).ok_or_else(|| {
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
    let mp4box_path = extract_from_deb(
        &bytes,
        &target_dir,
        sink,
        &|| {
            // The C locale keeps dpkg's messages as `extract_from_deb` reads them.
            let mut dpkg = std::process::Command::new("dpkg");
            dpkg.env("LC_ALL", "C");
            dpkg
        },
        &|| std::process::Command::new("apt-get"),
        Path::new("/usr/bin/MP4Box"),
        &can_execute,
    )?;

    #[cfg(target_os = "macos")]
    let mp4box_path = extract_from_pkg(&bytes, &target_dir)?;

    #[cfg(target_os = "windows")]
    let mp4box_path = extract_from_exe(&bytes, &target_dir)?;

    sink.log("[dovi] MP4Box ready!");
    sink.log(&format!(
        "[dovi] MP4Box installed to {}",
        mp4box_path.display()
    ));

    Ok(())
}

/// What to do when a downloaded MP4Box does not run.
#[cfg(feature = "downloader")]
fn not_running_hint(os: &str, arch: &str) -> &'static str {
    match (os, arch) {
        ("windows", _) => "Install the Microsoft Visual C++ Redistributable (x64), then try again",
        ("macos", "aarch64") => {
            "Install Rosetta by running 'softwareupdate --install-rosetta' in Terminal, \
             then try again, or install GPAC with 'brew install gpac'"
        }
        ("macos", _) => "Install GPAC with 'brew install gpac' instead",
        _ => "Install GPAC with your package manager instead",
    }
}

#[cfg(feature = "downloader")]
fn not_running_error() -> String {
    format!(
        "The downloaded MP4Box does not run. {}.",
        not_running_hint(std::env::consts::OS, std::env::consts::ARCH)
    )
}

/// Build a GPAC install with `fill` and move it to `target_dir/gpac` once its
/// MP4Box runs, returning the MP4Box path. An earlier install stays in place
/// if any step fails.
#[cfg(feature = "downloader")]
fn replace_gpac(
    target_dir: &Path,
    name: &str,
    runs: &dyn Fn(&Path) -> bool,
    fill: impl FnOnce(&Path) -> Result<(), String>,
) -> Result<PathBuf, String> {
    let fail = |e: std::io::Error| format!("Could not install GPAC: {e}");
    let tmp = tempfile::tempdir_in(target_dir).map_err(fail)?;
    let staging = tmp.path().join(GPAC_DIR);
    std::fs::create_dir(&staging).map_err(fail)?;

    fill(&staging)?;
    if !runs(&staging.join(name)) {
        return Err(not_running_error());
    }

    let dest = target_dir.join(GPAC_DIR);
    let previous = tmp.path().join("previous");
    let had_previous = dest.exists();
    if had_previous {
        std::fs::rename(&dest, &previous).map_err(fail)?;
    }
    if let Err(e) = std::fs::rename(&staging, &dest) {
        if had_previous {
            let _ = std::fs::rename(&previous, &dest);
        }
        return Err(fail(e));
    }
    Ok(dest.join(name))
}

/// Extract MP4Box from a .deb package and return the path of the MP4Box that
/// now runs.
///
/// GPAC's MP4Box is dynamically linked against libgpac and other system libs,
/// so standalone extraction doesn't work reliably. Strategy:
/// 1. Try `dpkg -i` (needs root/sudo), which installs to `system_mp4box`, with
///    `apt-get install -f` for missing dependencies
/// 2. Fall back to `dpkg-deb -x` + a local install in `target_dir/gpac`
#[cfg(all(feature = "downloader", target_os = "linux"))]
fn extract_from_deb(
    deb_bytes: &[u8],
    target_dir: &Path,
    sink: &dyn EventSink,
    dpkg: &dyn Fn() -> std::process::Command,
    apt_get: &dyn Fn() -> std::process::Command,
    system_mp4box: &Path,
    runs: &dyn Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
    // Use tempfile::TempDir to avoid race conditions when multiple
    // instances attempt to download concurrently.
    let tmp_dir =
        tempfile::tempdir_in(target_dir).map_err(|e| format!("Failed to create temp dir: {e}"))?;

    let deb_path = tmp_dir.path().join("gpac.deb");
    std::fs::write(&deb_path, deb_bytes).map_err(|e| format!("Failed to write .deb: {e}"))?;

    // Strategy 1: try dpkg -i for a full system install
    // (This puts MP4Box in /usr/bin where our resolver will find it)
    sink.log("[dovi] Attempting system install via dpkg...");
    let dpkg_result = dpkg().args(["-i", &deb_path.to_string_lossy()]).output();

    // What the user has to do if apt-get could not finish the install.
    let mut unfinished = None;
    if let Ok(o) = dpkg_result {
        // dpkg only gets as far as checking dependencies as root, and then
        // leaves the package unconfigured: apt-get installs what is missing.
        let unmet = String::from_utf8_lossy(&o.stderr).contains("dependency problems");
        if unmet {
            sink.log("[dovi] GPAC needs more packages; running apt-get install -f...");
            // --no-remove: the repair is for gpac, and must not take another
            // broken package away with it.
            let repair = apt_get()
                .args(["install", "-f", "-y", "--no-remove"])
                .output();
            match &repair {
                Ok(r) => {
                    let said = [&r.stdout, &r.stderr].map(|s| String::from_utf8_lossy(s));
                    for line in said.iter().flat_map(|s| s.lines()) {
                        sink.log(&format!("[dovi] apt-get: {line}"));
                    }
                }
                Err(e) => sink.log(&format!("[dovi] apt-get did not run: {e}")),
            }
            if !repair.is_ok_and(|r| r.status.success()) {
                unfinished = Some(
                    "apt-get could not finish installing GPAC: run \
                     'sudo apt-get install -f' in a terminal",
                );
            }
        }
        let installed = o.status.success();
        let works = (installed || unmet) && runs(system_mp4box);
        if installed || works {
            // TempDir auto-cleans on drop
            sink.log("[dovi] GPAC installed system-wide via dpkg");
            if let Some(advice) = unfinished {
                sink.log(&format!("[dovi] WARNING: {advice}"));
            }
            return if works {
                Ok(system_mp4box.to_path_buf())
            } else {
                Err(not_running_error())
            };
        }
    }

    // Strategy 2: extract the .deb contents and copy MP4Box + libgpac
    sink.log("[dovi] System install failed, extracting locally...");
    let local = extract_deb_locally(&deb_path, tmp_dir.path(), target_dir, sink, runs);
    if let Some(advice) = unfinished {
        sink.log(&format!("[dovi] WARNING: {advice}"));
        return local.map_err(|e| format!("{e}. {advice}"));
    }
    local
}

/// Unpack the .deb under `work_dir` and install its MP4Box into
/// `target_dir/gpac`.
#[cfg(all(feature = "downloader", target_os = "linux"))]
fn extract_deb_locally(
    deb_path: &Path,
    work_dir: &Path,
    target_dir: &Path,
    sink: &dyn EventSink,
    runs: &dyn Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
    let deb_extract = work_dir.join("deb_contents");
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
            extract_deb_manual(deb_path, &deb_extract)?
        }
    };

    if !extracted {
        return Err("Could not extract .deb package".to_string());
    }

    let mp4box = install_deb_contents(&deb_extract, target_dir, runs)?;
    sink.log("[dovi] MP4Box extracted locally with wrapper script");
    Ok(mp4box)
}

/// Install MP4Box and libgpac from an unpacked .deb into `target_dir/gpac`.
/// "MP4Box" is a wrapper script that points the loader at `lib/` beside it.
#[cfg(all(feature = "downloader", target_os = "linux"))]
fn install_deb_contents(
    unpacked: &Path,
    target_dir: &Path,
    runs: &dyn Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
    let fail = |e: std::io::Error| format!("Could not install GPAC: {e}");
    let binary = find_binary_recursive(unpacked, &|n| n == "MP4Box")
        .ok_or_else(|| "MP4Box binary not found in GPAC .deb package".to_string())?;

    replace_gpac(target_dir, "MP4Box", runs, |staging| {
        let real = staging.join("MP4Box.bin");
        std::fs::rename(&binary, &real).map_err(fail)?;
        set_executable_mode(&real);

        let lib_dir = staging.join("lib");
        std::fs::create_dir(&lib_dir).map_err(fail)?;
        if let Some(libgpac) = find_library(unpacked, "libgpac.so") {
            let file = libgpac.file_name().unwrap_or_default();
            std::fs::copy(&libgpac, lib_dir.join(file)).map_err(fail)?;
            // The loader asks for the major version: libgpac.so.16.
            let name = file.to_string_lossy();
            let soname = name.split('.').take(3).collect::<Vec<_>>().join(".");
            if name.contains(".so.") && soname != name {
                std::os::unix::fs::symlink(file, lib_dir.join(&soname)).map_err(fail)?;
            }
        }

        let wrapper = staging.join("MP4Box");
        std::fs::write(
            &wrapper,
            "#!/bin/sh\nd=$(dirname \"$0\")\n\
             LD_LIBRARY_PATH=\"$d/lib:$LD_LIBRARY_PATH\" exec \"$d/MP4Box.bin\" \"$@\"\n",
        )
        .map_err(fail)?;
        set_executable_mode(&wrapper);
        Ok(())
    })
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

/// Recursively find a regular file whose name starts with `prefix`. Symlinks
/// are passed over: the version in the file's own name is needed.
#[cfg(all(feature = "downloader", target_os = "linux"))]
fn find_library(dir: &Path, prefix: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let p = entry.path();
        if kind.is_file() && entry.file_name().to_string_lossy().starts_with(prefix) {
            return Some(p);
        }
        if kind.is_dir() {
            if let Some(found) = find_library(&p, prefix) {
                return Some(found);
            }
        }
    }
    None
}

/// Extract MP4Box from a macOS .pkg.
#[cfg(all(feature = "downloader", target_os = "macos"))]
fn extract_from_pkg(pkg_bytes: &[u8], target_dir: &Path) -> Result<PathBuf, String> {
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

    // TempDir auto-cleans on drop
    install_gpac(&expand_dir, target_dir, "MP4Box", &can_execute)
}

/// Where 7-Zip can be, in the order to try: `7z` on PATH, then the 7-Zip
/// directory under each of `program_files`. Its installer does not add it to
/// PATH.
#[cfg(all(feature = "downloader", any(test, target_os = "windows")))]
fn seven_zip_candidates(program_files: [Option<PathBuf>; 2]) -> Vec<PathBuf> {
    let installed = program_files
        .into_iter()
        .flatten()
        .map(|dir| dir.join("7-Zip").join("7z.exe"));
    std::iter::once(PathBuf::from("7z"))
        .chain(installed)
        .collect()
}

/// Unpack with the first of `candidates` that starts. `run` answers whether
/// the unpacking succeeded.
#[cfg(all(feature = "downloader", any(test, target_os = "windows")))]
fn run_seven_zip(
    candidates: &[PathBuf],
    run: &dyn Fn(&Path) -> std::io::Result<bool>,
) -> Result<(), String> {
    match candidates.iter().find_map(|c| run(c).ok()) {
        Some(true) => Ok(()),
        Some(false) => Err("7-Zip could not unpack the GPAC installer. \
                            Install GPAC from gpac.io instead"
            .to_string()),
        None => Err("7-Zip was not found. Install 7-Zip and try again, \
                     or install GPAC from gpac.io"
            .to_string()),
    }
}

/// Extract MP4Box from a Windows installer.
/// The GPAC Windows installer is NSIS-based. We use 7-Zip to extract it, or ask
/// for 7-Zip or GPAC to be installed.
#[cfg(all(feature = "downloader", target_os = "windows"))]
fn extract_from_exe(exe_bytes: &[u8], target_dir: &Path) -> Result<PathBuf, String> {
    let tmp_dir =
        tempfile::tempdir_in(target_dir).map_err(|e| format!("Failed to create temp dir: {e}"))?;

    let exe_path = tmp_dir.path().join("gpac_installer.exe");
    std::fs::write(&exe_path, exe_bytes).map_err(|e| format!("Failed to write installer: {e}"))?;

    // Try 7z extraction (NSIS installers can be unpacked with 7z)
    let candidates = seven_zip_candidates(
        ["ProgramFiles", "ProgramFiles(x86)"].map(|v| std::env::var_os(v).map(PathBuf::from)),
    );
    run_seven_zip(&candidates, &|seven_zip| {
        std::process::Command::new(seven_zip)
            .args([
                "x",
                &exe_path.to_string_lossy(),
                &format!("-o{}", tmp_dir.path().display()),
                "-y",
            ])
            .output()
            .map(|o| o.status.success())
    })?;

    // TempDir auto-cleans on drop
    install_gpac(tmp_dir.path(), target_dir, "MP4Box.exe", &can_execute)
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
fn install_gpac(
    unpacked: &Path,
    target_dir: &Path,
    name: &str,
    runs: &dyn Fn(&Path) -> bool,
) -> Result<PathBuf, String> {
    // The Windows installer spells it "mp4box.exe".
    let exe = find_binary_recursive(unpacked, &|n| n.eq_ignore_ascii_case(name))
        .ok_or_else(|| format!("{name} not found in the GPAC installer"))?;
    let source = exe.parent().unwrap_or(unpacked);
    let fail = |e: std::io::Error| format!("Could not install GPAC: {e}");

    replace_gpac(target_dir, name, runs, |staging| {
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
        Ok(())
    })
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

    /// Stands in for running the binary: the fixtures are not programs.
    #[cfg(feature = "downloader")]
    fn yes(_: &Path) -> bool {
        true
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
        let exe = install_gpac(unpacked.path(), bin.path(), "MP4Box.exe", &yes).unwrap();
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
        let exe = install_gpac(unpacked.path(), bin.path(), "MP4Box", &yes).unwrap();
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
            install_gpac(unpacked.path(), bin.path(), "MP4Box", &yes).unwrap()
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
        let exe = install_gpac(unpacked.path(), bin.path(), "MP4Box", &yes).unwrap();
        let files = bin_dir_candidates(bin.path(), "MP4Box").to_vec();
        assert_eq!(pick_mp4box(files, "MP4Box".into(), &yes), exe);
    }

    #[test]
    fn a_broken_download_does_not_win_over_a_working_system_install() {
        let dir = tempfile::tempdir().unwrap();
        lay_out(dir.path(), &["gpac/MP4Box", "system/MP4Box"]);
        let (broken, system) = (
            dir.path().join("gpac/MP4Box"),
            dir.path().join("system/MP4Box"),
        );
        let bare = PathBuf::from("MP4Box");
        let pick = |runs: &dyn Fn(&Path) -> bool| {
            pick_mp4box(vec![broken.clone(), system.clone()], bare.clone(), runs)
        };
        assert_eq!(pick(&|p| p == system), system);
        assert_eq!(pick(&|p| p == bare), bare, "PATH beats a broken file");
        assert_eq!(pick(&|_| false), broken, "the log names the broken file");
    }

    #[cfg(feature = "downloader")]
    #[test]
    fn a_download_that_does_not_run_leaves_the_previous_install() {
        let bin = tempfile::tempdir().unwrap();
        lay_out(bin.path(), &["gpac/MP4Box", "gpac/lib/old.dylib"]);
        let unpacked = tempfile::tempdir().unwrap();
        lay_out(unpacked.path(), &["MP4Box", "lib/new.dylib"]);
        assert!(install_gpac(unpacked.path(), bin.path(), "MP4Box", &|_| false).is_err());
        assert!(bin.path().join("gpac/lib/old.dylib").is_file());
        assert!(!bin.path().join("gpac/lib/new.dylib").exists());
        assert_eq!(std::fs::read_dir(bin.path()).unwrap().count(), 1);
    }

    #[cfg(feature = "downloader")]
    #[test]
    fn apple_silicon_is_told_to_install_rosetta() {
        assert!(not_running_hint("macos", "aarch64").contains("--install-rosetta"));
        for (os, arch) in [("macos", "x86_64"), ("linux", "x86_64")] {
            assert!(!not_running_hint(os, arch).is_empty());
        }
    }

    #[cfg(feature = "downloader")]
    #[test]
    fn every_pinned_download_has_a_sha256() {
        for (os, arch) in [
            ("linux", "x86_64"),
            ("windows", "x86_64"),
            ("macos", "x86_64"),
            ("macos", "aarch64"),
        ] {
            let sha = mp4box_fallback_info(os, arch).unwrap().sha256;
            assert!(
                sha.len() == 64 && sha.bytes().all(|b| b.is_ascii_hexdigit()),
                "{os} {arch}: {sha:?}"
            );
        }
    }

    /// The .deb holds libgpac.so.16.21.0 and two symlinks to it.
    #[cfg(all(feature = "downloader", target_os = "linux"))]
    #[test]
    fn a_local_linux_install_names_libgpac_as_the_loader_asks_for_it() {
        let (unpacked, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        lay_out(
            unpacked.path(),
            &["usr/bin/MP4Box", "usr/lib/libgpac.so.16.21.0"],
        );
        for link in ["libgpac.so", "libgpac.so.16"] {
            std::os::unix::fs::symlink(
                "libgpac.so.16.21.0",
                unpacked.path().join("usr/lib").join(link),
            )
            .unwrap();
        }
        let exe = install_deb_contents(unpacked.path(), bin.path(), &yes).unwrap();
        let lib = exe.parent().unwrap().join("lib");
        assert!(lib.join("libgpac.so.16.21.0").is_file());
        assert!(lib.join("libgpac.so.16").is_file());
    }

    #[cfg(all(feature = "downloader", target_os = "linux"))]
    #[test]
    fn a_library_search_passes_over_symlinks() {
        let dir = tempfile::tempdir().unwrap();
        std::os::unix::fs::symlink("/usr/bin/true", dir.path().join("libgpac.so")).unwrap();
        assert_eq!(find_library(dir.path(), "libgpac.so"), None);
    }

    /// The wrapper has to keep working after the install is moved into place.
    #[cfg(all(feature = "downloader", target_os = "linux"))]
    #[test]
    fn the_local_linux_wrapper_runs_from_where_it_ends_up() {
        let (unpacked, bin) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        lay_out(unpacked.path(), &["usr/bin/MP4Box"]);
        std::fs::write(
            unpacked.path().join("usr/bin/MP4Box"),
            "#!/bin/sh\nexit 0\n",
        )
        .unwrap();
        let exe = install_deb_contents(unpacked.path(), bin.path(), &yes).unwrap();
        // A child another test forks while the wrapper is being written holds
        // it open for writing until that child execs, and until then Linux
        // refuses to run it.
        let runs = (0..100).any(|_| {
            let ran = can_execute(&exe);
            if !ran {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            ran
        });
        assert!(runs);
    }

    #[cfg(all(feature = "downloader", target_os = "linux"))]
    #[test]
    fn a_dpkg_install_reports_the_system_mp4box() {
        let bin = tempfile::tempdir().unwrap();
        let system = Path::new("/system/MP4Box");
        let install = |runs: &dyn Fn(&Path) -> bool| {
            extract_from_deb(
                b"deb",
                bin.path(),
                &crate::test_helpers::NoopSink,
                &|| sh("exit 0"),
                &|| sh("exit 0"),
                system,
                runs,
            )
        };
        assert_eq!(install(&yes), Ok(system.to_path_buf()));
        assert!(install(&|_| false).is_err());
    }

    /// A stand-in for dpkg or apt-get; the arguments it is given are "$@".
    #[cfg(all(feature = "downloader", target_os = "linux"))]
    fn sh(script: &str) -> std::process::Command {
        let mut cmd = std::process::Command::new("sh");
        cmd.args(["-c", script, "sh"]);
        cmd
    }

    #[cfg(all(feature = "downloader", target_os = "linux"))]
    const UNMET: &str =
        "echo 'dpkg: dependency problems prevent configuration of gpac:' >&2; exit 1";

    /// Run `extract_from_deb` with stand-ins. MP4Box "runs" once `apt` has
    /// written its arguments to the returned log. `apt` gets the log in $LOG.
    #[cfg(all(feature = "downloader", target_os = "linux"))]
    fn dpkg_then_apt(dpkg: &str, apt: &str) -> (Result<PathBuf, String>, Option<String>) {
        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("apt.log");
        let result = extract_from_deb(
            b"deb",
            dir.path(),
            &crate::test_helpers::NoopSink,
            &|| sh(dpkg),
            &|| {
                let mut cmd = sh(apt);
                cmd.env("LOG", &log);
                cmd
            },
            Path::new("/system/MP4Box"),
            &|_| std::fs::read_to_string(&log).is_ok_and(|l| l.contains("repaired")),
        );
        (result, std::fs::read_to_string(&log).ok())
    }

    #[cfg(all(feature = "downloader", target_os = "linux"))]
    #[test]
    fn missing_dependencies_are_installed_after_dpkg_fails() {
        let (result, apt) = dpkg_then_apt(UNMET, r#"echo "repaired: $*" > "$LOG""#);
        assert_eq!(result, Ok(PathBuf::from("/system/MP4Box")));
        assert_eq!(
            apt.as_deref(),
            Some("repaired: install -f -y --no-remove\n")
        );
    }

    /// apt-get says which packages stand in the way.
    #[cfg(all(feature = "downloader", target_os = "linux"))]
    #[test]
    fn what_apt_get_says_is_logged() {
        let dir = tempfile::tempdir().unwrap();
        let sink = crate::test_helpers::RecordingSink::new();
        let _ = extract_from_deb(
            b"deb",
            dir.path(),
            &sink,
            &|| sh(UNMET),
            &|| sh("echo 'Depends: libfoo'; echo 'E: would remove' >&2; exit 100"),
            Path::new("/system/MP4Box"),
            &|_| false,
        );
        let log = sink.take_logs().join("\n");
        assert!(log.contains("Depends: libfoo"), "{log}");
        assert!(log.contains("E: would remove"), "{log}");
    }

    #[cfg(all(feature = "downloader", target_os = "linux"))]
    #[test]
    fn a_failed_repair_says_how_to_finish_it() {
        let (result, _) = dpkg_then_apt(UNMET, "exit 100");
        let error = result.unwrap_err();
        assert!(error.contains("sudo apt-get install -f"), "{error}");
    }

    #[cfg(all(feature = "downloader", target_os = "linux"))]
    #[test]
    fn apt_get_is_not_run_when_dpkg_was_refused_for_lack_of_root() {
        let refused = "echo 'dpkg: error: requested operation requires superuser privilege' >&2; \
                       exit 2";
        let (result, apt) = dpkg_then_apt(refused, r#"echo ran > "$LOG""#);
        assert_eq!(apt, None);
        assert!(!result.unwrap_err().contains("apt-get"));
    }

    #[cfg(feature = "downloader")]
    #[test]
    fn seven_zip_is_looked_for_where_its_installer_puts_it() {
        let dirs = [Some(PathBuf::from("pf")), Some(PathBuf::from("pf86"))];
        assert_eq!(
            seven_zip_candidates(dirs),
            [
                PathBuf::from("7z"),
                Path::new("pf").join("7-Zip").join("7z.exe"),
                Path::new("pf86").join("7-Zip").join("7z.exe"),
            ]
        );
        assert_eq!(seven_zip_candidates([None, None]), [PathBuf::from("7z")]);
    }

    #[cfg(feature = "downloader")]
    #[test]
    fn without_7_zip_the_message_names_what_to_install() {
        let absent = |_: &Path| Err(std::io::ErrorKind::NotFound.into());
        let error = run_seven_zip(&[PathBuf::from("7z")], &absent).unwrap_err();
        assert!(error.contains("Install 7-Zip"), "{error}");
        assert!(error.contains("GPAC"), "{error}");
    }

    #[cfg(feature = "downloader")]
    #[test]
    fn the_first_7_zip_that_starts_does_the_unpacking() {
        let candidates = [PathBuf::from("a"), PathBuf::from("b"), PathBuf::from("c")];
        let tried = std::cell::RefCell::new(Vec::new());
        let run = |p: &Path| {
            tried.borrow_mut().push(p.to_path_buf());
            if p == Path::new("a") {
                Err(std::io::ErrorKind::NotFound.into())
            } else {
                Ok(true)
            }
        };
        assert_eq!(run_seven_zip(&candidates, &run), Ok(()));
        assert_eq!(*tried.borrow(), candidates[..2]);
    }

    /// A missing library makes the process start and then exit with an error.
    #[cfg(unix)]
    #[test]
    fn a_binary_that_exits_with_an_error_is_not_usable() {
        assert!(!can_execute(Path::new("/usr/bin/false")));
        assert!(can_execute(Path::new("/usr/bin/true")));
    }
}
