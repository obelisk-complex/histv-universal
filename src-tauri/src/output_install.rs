//! Staged output install.
//!
//! ffmpeg never writes to an output's final path. Each encode goes to a
//! unique staged file in a `.histv-tmp` folder beside its destination
//! (library scanners such as Sonarr and Radarr skip dot-named folders), and
//! only a finished encode is moved onto the final path, by a rename on the
//! same filesystem. A failed, cancelled or crashed encode therefore leaves any
//! earlier output exactly as it was, and never leaves a partial file under
//! the final name.
//!
//! If `.histv-tmp` cannot be used, say because another user's run holds it,
//! the files go to a `.histv-tmp-<token>` folder beside it instead.

use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Folder, beside each destination, that holds its staged files.
pub const STAGING_DIR: &str = ".histv-tmp";

/// True when the folder holding `output` is inside one of `input_folders`
/// (or is one), or holds one, so a file already there may be an original.
pub fn in_input_folder(output: &Path, input_folders: &[PathBuf]) -> bool {
    let spellings = |p: &Path| {
        [std::path::absolute(p).ok(), std::fs::canonicalize(p).ok()]
            .into_iter()
            .flatten()
            .collect::<Vec<_>>()
    };
    let within = |inner: &[PathBuf], outer: &Path| {
        inner
            .iter()
            .flat_map(|p| p.ancestors())
            .any(|a| may_be_same_file(a, outer))
    };
    let Some(dir) = output.parent() else {
        return false;
    };
    // A bare file name is in the current folder.
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let dirs = spellings(dir);
    input_folders
        .iter()
        .any(|input| within(&dirs, input) || within(&spellings(input), dir))
}

/// True for a folder that holds staged files: `STAGING_DIR` or a fallback.
pub fn is_staging_dir(name: &std::ffi::OsStr) -> bool {
    name.to_str()
        .and_then(|n| n.strip_prefix(STAGING_DIR))
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('-'))
}

/// Random per process, so that processes on different hosts or containers
/// sharing a library differ even with equal process ids.
fn process_token() -> u64 {
    static TOKEN: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    // `RandomState` is keyed from the operating system's random source.
    *TOKEN.get_or_init(|| {
        std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
    })
}

/// How long a refused staging folder is retried before giving up on it.
const RESERVE_TIMEOUT: Duration = Duration::from_secs(1);

/// Waits between tries at removing a staging folder that lists as empty.
const REMOVE_DELAYS: [Duration; 6] = [
    Duration::from_millis(1),
    Duration::from_millis(2),
    Duration::from_millis(5),
    Duration::from_millis(10),
    Duration::from_millis(25),
    Duration::from_millis(50),
];

static STAGE_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Longest staged or backup file name, in bytes. File systems allow 255;
/// the rest leaves room for the DV and HDR10+ working names derived from
/// a staged name (`.histv-dv.mp4`, `.hdr10p.<ext>`).
const MAX_NAME_BYTES: usize = 240;

/// `name` shortened, if needed, so that `name` + `reserved` bytes fit
/// MAX_NAME_BYTES, cut on a character boundary.
fn fit(name: &str, reserved: usize) -> &str {
    let budget = MAX_NAME_BYTES.saturating_sub(reserved);
    if name.len() <= budget {
        return name;
    }
    let mut end = budget;
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

/// A path in the staging folder beside `final_path` that no other encode in
/// any HISTV process uses. It keeps the final extension so ffmpeg picks the
/// same muxer.
pub fn staged_output_path(final_path: &Path) -> PathBuf {
    let n = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    staged_output_path_with(final_path, std::process::id(), n)
}

/// A name no other call in any HISTV process returns, for a per-file folder:
/// `<prefix>-<token>-<pid>-<n>`.
pub fn unique_name(prefix: &str) -> String {
    let n = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    format!(
        "{prefix}-{:016x}-{}-{n}",
        process_token(),
        std::process::id()
    )
}

/// A backup name for `source` in its own folder, used while Replace mode
/// swaps the source for its encode. Unique, so a backup stranded by an
/// earlier crash is never overwritten.
pub fn backup_path(source: &Path) -> PathBuf {
    let n = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let name = source.file_name().unwrap_or_default().to_string_lossy();
    let suffix = format!(
        ".histv-bak-{:016x}-{}-{n}",
        process_token(),
        std::process::id()
    );
    source.with_file_name(format!("{}{suffix}", fit(&name, suffix.len())))
}

/// A name beside `output` for an encode that could not be shown to carry all
/// of its source: `<stem>.unverified.<ext>`, numbered so that nothing there is
/// written over.
pub fn unverified_path(output: &Path) -> PathBuf {
    let ext = output
        .extension()
        .map(|e| e.to_string_lossy().into_owned())
        .unwrap_or_default();
    let mut n = 1u32;
    loop {
        let path = numbered_unverified(output, &ext, n);
        if path.symlink_metadata().is_err() {
            return path;
        }
        n += 1;
    }
}

fn numbered_unverified(output: &Path, ext: &str, n: u32) -> PathBuf {
    let stem = output.file_stem().unwrap_or_default().to_string_lossy();
    let number = if n == 1 {
        String::new()
    } else {
        format!("-{n}")
    };
    let suffix = if ext.is_empty() {
        format!(".unverified{number}")
    } else {
        format!(".unverified{number}.{ext}")
    };
    output.with_file_name(format!("{}{suffix}", fit(&stem, suffix.len())))
}

/// An unverified output an earlier run left for this one, in either container.
pub fn existing_unverified(output: &Path) -> Option<PathBuf> {
    // The user may have deleted some of the numbered ones.
    (1..=20)
        .flat_map(|n| ["mkv", "mp4"].map(|ext| numbered_unverified(output, ext, n)))
        .find(|path| path.symlink_metadata().is_ok())
}

/// Whether `name` is an output kept because it could not be verified.
pub fn is_unverified_name(name: &str) -> bool {
    let Some((stem, _)) = name.rsplit_once('.') else {
        return false;
    };
    let Some((_, mark)) = stem.rsplit_once('.') else {
        return false;
    };
    mark.strip_prefix("unverified").is_some_and(|n| {
        n.is_empty()
            || n.strip_prefix('-')
                .is_some_and(|n| n.parse::<u32>().is_ok())
    })
}

/// Copy `from` to `to`, a piece at a time, so that dropping the future stops
/// the copy. `tokio::fs::copy` carries on by itself after it is dropped.
pub async fn copy_cancellable(from: &Path, to: &Path) -> std::io::Result<()> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let mut source = tokio::fs::File::open(from).await?;
    let permissions = source.metadata().await?.permissions();
    // Created here, not on another thread: once this is dropped, the file
    // cannot appear after its guard has removed it.
    let mut copy = tokio::fs::File::from_std(std::fs::File::create(to)?);
    let mut piece = vec![0; 4 << 20];
    loop {
        let read = source.read(&mut piece).await?;
        if read == 0 {
            break;
        }
        copy.write_all(&piece[..read]).await?;
    }
    copy.flush().await?;
    copy.set_permissions(permissions).await
}

/// Delete an unfinished output, waiting briefly on Windows for a process that
/// was just killed to let go of it.
pub fn remove_unfinished(path: &Path) {
    let _ = retry_transient(
        &RENAME_DELAYS,
        |e| cfg!(windows) && held_open_error(e.raw_os_error()),
        || std::fs::remove_file(path),
    );
}

/// Whether `name` is an unfinished output of this or an earlier version.
pub fn is_staged_name(name: &str) -> bool {
    name.contains(".histv-tmp-") || name.contains(".histv-tmp.")
}

/// Removes an unfinished file unless disarmed.
pub(crate) struct RemoveOnDrop(pub(crate) Option<PathBuf>);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(ref p) = self.0 {
            remove_unfinished(p);
        }
    }
}

/// A working file beside the staged output `staged`, for a second pass over
/// it. In the same folder, so it can be renamed onto it.
pub(crate) fn scratch_path(staged: &Path, ext: &str) -> PathBuf {
    let n = STAGE_COUNTER.fetch_add(1, Ordering::Relaxed);
    staged.with_extension(format!("{n}.{ext}"))
}

/// `staged_output_path` with the process id and sequence number given.
pub fn staged_output_path_with(final_path: &Path, pid: u32, n: u64) -> PathBuf {
    let stem = final_path.file_stem().unwrap_or_default().to_string_lossy();
    let mut suffix = format!(".histv-tmp-{:016x}-{pid}-{n}", process_token());
    if let Some(ext) = final_path.extension() {
        suffix = format!("{suffix}.{}", ext.to_string_lossy());
    }
    // The staged name is never shown, so a long stem is simply shortened.
    let name = format!("{}{suffix}", fit(&stem, suffix.len()));
    final_path.with_file_name(STAGING_DIR).join(name)
}

/// What to do about a file already at the output path, decided before the
/// encode starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExistingOutput {
    /// Nothing to ask: no file there, or replace mode replacing its own source.
    Proceed,
    /// Another file is there: ask before overwriting it.
    Ask,
    /// The output path is the source file itself, outside replace mode.
    /// Encoding would replace the source, so the file must not be encoded.
    IsSource,
    /// The output path is the source of another file in the batch.
    IsOtherSource,
    /// The output path holds an encode this batch put in place of a source
    /// it removed, the only copy left of that file.
    IsSoleCopy,
}

pub fn existing_output_action(
    output_exists: bool,
    output_is_source: bool,
    replace_mode: bool,
) -> ExistingOutput {
    match (output_exists, output_is_source, replace_mode) {
        (false, _, _) => ExistingOutput::Proceed,
        (true, true, true) => ExistingOutput::Proceed,
        (true, true, false) => ExistingOutput::IsSource,
        (true, false, _) => ExistingOutput::Ask,
    }
}

/// The same decision, which also refuses, whatever the overwrite answer,
/// to replace another file's source or the only copy of a removed source.
pub fn delivery_action(
    dest_exists: bool,
    dest_is_own_source: bool,
    dest_is_other_source: bool,
    dest_is_sole_copy: bool,
    replace_mode: bool,
) -> ExistingOutput {
    if dest_exists && dest_is_other_source {
        return ExistingOutput::IsOtherSource;
    }
    if dest_exists && dest_is_sole_copy {
        return ExistingOutput::IsSoleCopy;
    }
    existing_output_action(dest_exists, dest_is_own_source, replace_mode)
}

/// Windows errors for a file another program holds open: access denied,
/// sharing violation and lock violation.
fn held_open_error(code: Option<i32>) -> bool {
    matches!(code, Some(5 | 32 | 33))
}

/// How long a rename waits, in turn, for a scanner or player to let go.
const RENAME_DELAYS: [Duration; 7] = [
    Duration::from_millis(50),
    Duration::from_millis(100),
    Duration::from_millis(200),
    Duration::from_millis(400),
    Duration::from_millis(800),
    Duration::from_millis(1600),
    Duration::from_millis(1600),
];

/// Run `op`, waiting out each of `delays` while it fails with a transient error.
fn retry_transient(
    delays: &[Duration],
    transient: impl Fn(&std::io::Error) -> bool,
    mut op: impl FnMut() -> std::io::Result<()>,
) -> std::io::Result<()> {
    for delay in delays {
        match op() {
            Err(e) if transient(&e) => std::thread::sleep(*delay),
            result => return result,
        }
    }
    op()
}

/// How sure we are that two paths name one file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Identity {
    Same,
    Different,
    /// Windows only: neither a matching index nor a differing one.
    #[cfg_attr(not(windows), allow(dead_code))]
    Unknown,
}

/// What Windows could say about the file at a path.
#[cfg(any(windows, test))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Probe {
    /// Volume serial number and file index.
    Id(u32, u64),
    /// Opened, but its filesystem gives no usable index.
    NoId,
    Missing,
    Unreadable,
}

/// One spelling for a Windows path: no `\\?\` prefix, backslashes, no case.
#[cfg(any(windows, test))]
fn fold_windows_path(path: &str) -> String {
    let path = path.replace('/', r"\").to_lowercase();
    match path.strip_prefix(r"\\?\unc\") {
        Some(share) => format!(r"\\{share}"),
        None => path.strip_prefix(r"\\?\").unwrap_or(&path).to_string(),
    }
}

#[cfg(any(windows, test))]
fn windows_identity(a: Probe, b: Probe, a_path: &str, b_path: &str) -> Identity {
    let spelled_alike = fold_windows_path(a_path) == fold_windows_path(b_path);
    match (a, b) {
        (Probe::Id(..), Probe::Id(..)) if a == b => Identity::Same,
        // A server may invent an index per open.
        (Probe::Id(..), Probe::Id(..)) if spelled_alike => Identity::Unknown,
        (Probe::Id(..), Probe::Id(..)) => Identity::Different,
        _ if spelled_alike => Identity::Same,
        (Probe::Missing, _) | (_, Probe::Missing) => Identity::Different,
        _ => Identity::Unknown,
    }
}

#[cfg(windows)]
fn probe(path: &Path) -> Probe {
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;

    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000; // opens folders too

    /// `BY_HANDLE_FILE_INFORMATION`.
    #[repr(C)]
    #[derive(Default)]
    struct Information {
        attributes: u32,
        times: [u32; 6],
        volume: u32,
        size: [u32; 2],
        links: u32,
        index_high: u32,
        index_low: u32,
    }

    #[link(name = "kernel32")]
    extern "system" {
        fn GetFileInformationByHandle(
            file: std::os::windows::io::RawHandle,
            information: *mut Information,
        ) -> i32;
    }

    // No access rights asked for, so a file another program locks still opens.
    let file = match std::fs::OpenOptions::new()
        .access_mode(0)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)
    {
        Ok(f) => f,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Probe::Missing,
        Err(_) => return Probe::Unreadable,
    };
    let mut info = Information::default();
    // Safety: the handle is open for the call and `info` has the API's layout.
    if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
        return Probe::NoId;
    }
    match (u64::from(info.index_high) << 32) | u64::from(info.index_low) {
        0 | u64::MAX => Probe::NoId,
        index => Probe::Id(info.volume, index),
    }
}

#[cfg(windows)]
fn identity(a: &Path, b: &Path) -> Identity {
    let found = windows_identity(
        probe(a),
        probe(b),
        &a.to_string_lossy(),
        &b.to_string_lossy(),
    );
    if found == Identity::Same {
        return found;
    }
    if let (Ok(x), Ok(y)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        if x == y {
            return Identity::Same;
        }
    }
    // Two names for one file report one size and time.
    match (file_id(a), file_id(b)) {
        (Some(x), Some(y)) if found == Identity::Unknown && x != y => Identity::Different,
        _ => found,
    }
}

#[cfg(not(windows))]
fn identity(a: &Path, b: &Path) -> Identity {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if let (Ok(x), Ok(y)) = (std::fs::metadata(a), std::fs::metadata(b)) {
            return if x.dev() == y.dev() && x.ino() == y.ino() {
                Identity::Same
            } else {
                Identity::Different
            };
        }
    }
    if a == b {
        Identity::Same
    } else {
        Identity::Different
    }
}

/// True when both paths name the same existing file, including through a
/// symlink, a hard link or another spelling of the same folder. Falls back
/// to comparing the paths when either file cannot be read. Use it where a
/// yes permits writing over the file.
pub fn is_same_file(a: &Path, b: &Path) -> bool {
    identity(a, b) == Identity::Same
}

/// `is_same_file`, also true when Windows cannot tell. Use it where a yes
/// protects a file, so that being wrong only skips one.
pub fn may_be_same_file(a: &Path, b: &Path) -> bool {
    identity(a, b) != Identity::Different
}

/// After Replace mode has put the encode at `output`, true when the source
/// is really gone: removed, or the output now stands at its path. False
/// when the source could not be moved aside and is still there.
pub fn source_was_replaced(source: &Path, output: &Path) -> bool {
    !source.exists() || is_same_file(source, output)
}

/// Identity of the file at a path: device and inode on Unix, size and
/// modification time elsewhere.
fn file_id(p: &Path) -> Option<(u64, u128)> {
    let m = std::fs::metadata(p).ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some((m.dev(), m.ino() as u128))
    }
    #[cfg(not(unix))]
    {
        let t = m
            .modified()
            .ok()?
            .duration_since(std::time::UNIX_EPOCH)
            .ok()?;
        Some((m.len(), t.as_nanos()))
    }
}

/// A queued file as it was when the batch started. A path counts as this
/// source only while the original file is still there: once the batch has
/// installed an encode at that path (Replace mode, same name), the file
/// there is that item's output, not its source (`ProtectedPaths` then
/// guards it as a sole copy).
pub struct QueuedSource {
    path: PathBuf,
    id: Option<(u64, u128)>,
}

impl QueuedSource {
    pub fn new(path: PathBuf) -> Self {
        let id = file_id(&path);
        Self { path, id }
    }

    pub fn is_at(&self, p: &Path) -> bool {
        self.id.is_some() && may_be_same_file(p, &self.path) && file_id(p) == self.id
    }
}

/// Paths a batch must never write an output over, whatever the overwrite
/// answer: the queued files' sources, and every encode the batch has put
/// in place of a source it removed (Replace mode, delete source), which is
/// the only copy left of that file.
pub struct ProtectedPaths {
    sources: Vec<QueuedSource>,
    sole_copies: std::sync::Mutex<Vec<PathBuf>>,
}

impl ProtectedPaths {
    pub fn new(sources: impl IntoIterator<Item = PathBuf>) -> Self {
        Self {
            sources: sources.into_iter().map(QueuedSource::new).collect(),
            sole_copies: std::sync::Mutex::new(Vec::new()),
        }
    }

    /// The path the file at `idx` was queued with (a staged copy is encoded
    /// from elsewhere).
    pub fn source_path(&self, idx: usize) -> &Path {
        &self.sources[idx].path
    }

    /// True when `p` is still the original source of a queued file other
    /// than the one at `idx`.
    pub fn is_other_source(&self, p: &Path, idx: usize) -> bool {
        self.sources
            .iter()
            .enumerate()
            .any(|(i, s)| i != idx && s.is_at(p))
    }

    /// Record an encode installed at `output` once its `source` is gone or
    /// replaced by it. Does nothing while the source is still there.
    pub fn record_output(&self, source: &Path, output: &Path) {
        if !source.exists() || may_be_same_file(source, output) {
            self.sole_copies
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(output.to_path_buf());
        }
    }

    pub fn is_sole_copy(&self, p: &Path) -> bool {
        self.sole_copies
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|q| may_be_same_file(p, q))
    }
}

/// Holds a staged path's folder open for one encode, and removes the staged
/// file when dropped, unless `keep` was called. Held for the whole encode,
/// so every early return (failure, cancel, launch error) cleans up the
/// staged file and only that file.
///
/// The folder is shared between encodes and HISTV processes, and whoever
/// finishes last removes it. A `<staged name>.hold` file keeps it non-empty,
/// so it cannot be removed while this encode still has to write into it.
pub struct StagedFileGuard {
    path: PathBuf,
    hold: PathBuf,
    armed: bool,
}

impl StagedFileGuard {
    /// Create the staging folder for `path` (from `staged_output_path`) if
    /// needed and hold it. The destination folder itself must exist. If that
    /// folder stays unusable, a fallback folder of this process's own is used
    /// instead, so write to `path()`, not to the path passed in.
    pub fn reserve(path: PathBuf) -> std::io::Result<Self> {
        Self::reserve_at(path.clone()).or_else(|e| {
            let (Some(dir), Some(name)) = (path.parent(), path.file_name()) else {
                return Err(e);
            };
            let fallback = format!("{STAGING_DIR}-{:016x}", process_token());
            Self::reserve_at(dir.with_file_name(fallback).join(name))
        })
    }

    fn reserve_at(path: PathBuf) -> std::io::Result<Self> {
        let mut hold = path.clone().into_os_string();
        hold.push(".hold");
        let hold = PathBuf::from(hold);
        let dir = path.parent().unwrap_or(Path::new("."));
        let dest_dir = match dir.parent() {
            Some(p) if !p.as_os_str().is_empty() => p,
            _ => Path::new("."),
        };
        let started = Instant::now();
        let mut delay = Duration::from_millis(1);
        let mut created = false;
        loop {
            let made = match std::fs::create_dir(dir) {
                Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => Err(e),
                result => {
                    created |= result.is_ok();
                    std::fs::File::create(&hold)
                }
            };
            match made {
                Ok(_) => break,
                // Another encode may remove the empty folder between the two
                // calls, and a folder pending deletion (Windows, SMB) refuses
                // access until whoever has it open lets go.
                Err(e)
                    if matches!(
                        e.kind(),
                        std::io::ErrorKind::NotFound | std::io::ErrorKind::PermissionDenied
                    ) && started.elapsed() < RESERVE_TIMEOUT
                        && dest_dir.is_dir() =>
                {
                    std::thread::sleep(delay);
                    delay = (delay * 2).min(Duration::from_millis(50));
                }
                Err(e) => {
                    // Only a folder made here: an older one may be another's.
                    if created {
                        remove_if_empty(dir, || std::fs::remove_dir(dir));
                    }
                    return Err(e);
                }
            }
        }
        Ok(Self {
            path,
            hold,
            armed: true,
        })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Hand the staged file on (to the post-encode install), so dropping
    /// the guard leaves it in place.
    pub fn keep(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagedFileGuard {
    fn drop(&mut self) {
        if self.armed {
            remove_unfinished(&self.path);
            // The DV and HDR10+ steps write beside it under these names.
            let ext = self.path.extension().unwrap_or_default().to_string_lossy();
            for step in ["histv-dv.mp4".to_string(), format!("hdr10p.{ext}")] {
                let _ = std::fs::remove_file(self.path.with_extension(step));
            }
        }
        let _ = std::fs::remove_file(&self.hold);
        // Fails, as it should, while anything is left in the folder.
        if let Some(dir) = self.path.parent() {
            remove_if_empty(dir, || std::fs::remove_dir(dir));
        }
    }
}

/// Run `remove` on the staging folder `dir`, again while it fails although the
/// folder lists as empty: a removal can be refused for a moment while other
/// encodes or programs are using the folder.
fn remove_if_empty(dir: &Path, remove: impl FnMut() -> std::io::Result<()>) {
    let _ = retry_transient(
        &REMOVE_DELAYS,
        |e| {
            e.kind() != std::io::ErrorKind::NotFound
                && std::fs::read_dir(dir).is_ok_and(|mut entries| entries.next().is_none())
        },
        remove,
    );
}

/// Move a finished staged encode onto its final path, replacing any older
/// output there, waiting briefly if another program holds either file open.
/// On error the staged file and any older output are left as they were.
pub fn install(staged: &Path, final_path: &Path) -> std::io::Result<()> {
    if staged == final_path {
        return Ok(());
    }
    let was_absent = !final_path.exists();
    retry_transient(
        &RENAME_DELAYS,
        |e| cfg!(windows) && held_open_error(e.raw_os_error()),
        || {
            // A file that turns up during the wait was never asked about.
            check_still_absent(final_path, !was_absent)?;
            std::fs::rename(staged, final_path)
        },
    )
}

/// Put a source set aside at `backup` back at `original`. Errors, keeping
/// the backup, if another file is at `original` by now.
pub fn restore_source(backup: &Path, original: &Path) -> std::io::Result<()> {
    check_still_absent(original, false)?;
    install(backup, original)
}

/// Copy a finished local encode to a staged file for `dest`, ready for
/// `install`. Dropping the returned guard removes the copy, or, once it has
/// been installed, just the staging folder. A failed copy leaves nothing.
pub async fn copy_beside(local: &Path, dest: &Path) -> std::io::Result<StagedFileGuard> {
    let staged = StagedFileGuard::reserve(staged_output_path(dest))?;
    copy_cancellable(local, staged.path()).await?;
    Ok(staged)
}

/// Errors with `AlreadyExists` when `dest` was absent when the overwrite
/// question was settled (`dest_existed` false) and a file has appeared
/// there since, during the encode or a long network copy. Run just before
/// the install, so that file is left alone.
pub fn check_still_absent(dest: &Path, dest_existed: bool) -> std::io::Result<()> {
    if !dest_existed && dest.exists() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::AlreadyExists,
            format!(
                "{} appeared during the encode and was not replaced",
                dest.display()
            ),
        ));
    }
    Ok(())
}

/// Deliver a finished local encode to `dest` (for example a network share):
/// copy it beside `dest`, then install it (see `check_still_absent`). After
/// the copy, which can be long, `refusal` may still give a reason not to
/// install. On error nothing is left at the destination and the local file
/// is kept.
pub async fn deliver(
    local: &Path,
    dest: &Path,
    dest_existed: bool,
    refusal: &(dyn Fn() -> Option<String> + Sync),
) -> std::io::Result<()> {
    let staged = copy_beside(local, dest).await?;
    check_still_absent(dest, dest_existed)?;
    if let Some(why) = refusal() {
        return Err(std::io::Error::other(why));
    }
    install(staged.path(), dest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_rename_is_retried_while_the_file_is_held_open() {
        let delays = [Duration::ZERO; 3];
        let busy = |e: &std::io::Error| held_open_error(e.raw_os_error());
        let run = |failures: u32, code: i32| {
            let mut calls = 0;
            let result = retry_transient(&delays, busy, || {
                calls += 1;
                if calls <= failures {
                    Err(std::io::Error::from_raw_os_error(code))
                } else {
                    Ok(())
                }
            });
            (result.is_ok(), calls)
        };
        // Sharing violation, lock violation, access denied.
        for code in [32, 33, 5] {
            assert_eq!(run(2, code), (true, 3), "{code}");
        }
        assert_eq!(run(9, 32), (false, 4));
        // Anything else fails at once.
        assert_eq!(run(9, 2), (false, 1));
    }

    #[test]
    fn a_backup_is_not_restored_over_a_file_that_appeared() {
        let dir = tempfile::tempdir().unwrap();
        let (backup, original) = (dir.path().join("a.bak"), dir.path().join("a.mkv"));
        std::fs::write(&backup, "original").unwrap();
        std::fs::write(&original, "new").unwrap();
        assert!(restore_source(&backup, &original).is_err());
        assert_eq!(std::fs::read_to_string(&original).unwrap(), "new");
        assert!(backup.exists());
        std::fs::remove_file(&original).unwrap();
        restore_source(&backup, &original).unwrap();
        assert_eq!(std::fs::read_to_string(&original).unwrap(), "original");
    }

    #[test]
    fn windows_paths_fold_to_one_spelling() {
        let fold = fold_windows_path;
        assert_eq!(fold(r"\\?\C:\Media\A.mkv"), fold("c:/media/a.mkv"));
        assert_eq!(fold(r"\\?\UNC\NAS\m\a.mkv"), fold("//nas/m/a.mkv"));
    }

    #[test]
    fn windows_identity_is_by_file_index_and_admits_when_it_cannot_tell() {
        use Identity::*;
        use Probe::*;
        let id = windows_identity;
        // Hard links, or one share under two names.
        assert_eq!(id(Id(1, 7), Id(1, 7), r"z:\a", r"\\nas\m\a"), Same);
        assert_eq!(id(Id(1, 7), Id(1, 8), r"c:\a", r"c:\b"), Different);
        assert_eq!(id(Id(1, 7), Id(2, 7), r"c:\a", r"d:\a"), Different);
        // A server with unstable indices: the same spelling stays in doubt.
        assert_eq!(id(Id(1, 7), Id(1, 8), r"C:\A", r"c:\a"), Unknown);
        for unsure in [NoId, Unreadable] {
            assert_eq!(id(unsure, Id(1, 7), r"z:\a", r"y:\a"), Unknown);
            assert_eq!(id(unsure, unsure, r"Z:\A", "z:/a"), Same);
        }
        assert_eq!(id(Missing, Id(1, 7), r"c:\a", r"c:\b"), Different);
        assert_eq!(id(Missing, Missing, r"C:\A", r"c:\a"), Same);
        assert_eq!(id(Missing, Missing, r"c:\a", r"c:\b"), Different);
    }

    #[test]
    fn staged_path_is_in_the_staging_folder_and_keeps_extension() {
        let p = staged_output_path_with(Path::new("/out/My Film.v2.mkv"), 42, 7);
        let t = format!("{:016x}", process_token());
        assert_eq!(
            p,
            Path::new(&format!(
                "/out/.histv-tmp/My Film.v2.histv-tmp-{t}-42-7.mkv"
            ))
        );
        let p = staged_output_path_with(Path::new("/out/noext"), 1, 0);
        assert_eq!(
            p,
            Path::new(&format!("/out/.histv-tmp/noext.histv-tmp-{t}-1-0"))
        );
    }

    #[test]
    fn staged_and_backup_names_fit_the_file_name_limit() {
        // 2 + 3 * 82 = 248 bytes of stem, with 3-byte characters so a cut
        // at the byte budget would land inside one.
        let stem = format!("ab{}", "\u{20ac}".repeat(82));
        assert_eq!(stem.len(), 248);
        let fin = PathBuf::from(format!("/out/{stem}.mkv"));
        let a = staged_output_path(&fin);
        let b = staged_output_path(&fin);
        assert_ne!(a, b);
        for p in [&a, &b] {
            let name = p.file_name().unwrap().to_str().unwrap();
            // Room is left for the DV / HDR10+ names derived from it.
            assert!(name.len() <= MAX_NAME_BYTES, "{} bytes", name.len());
            assert!(name.ends_with(".mkv") && name.contains(".histv-tmp-"));
            // A derived name still fits the 255-byte limit.
            let dv = p.with_extension("histv-dv.mp4");
            assert!(dv.file_name().unwrap().len() <= 255);
        }
        let bak = backup_path(&fin);
        let name = bak.file_name().unwrap().to_str().unwrap();
        assert!(name.len() <= MAX_NAME_BYTES && name.contains(".histv-bak-"));
        // Short names are untouched.
        let short = staged_output_path_with(Path::new("/o/a.mkv"), 1, 2);
        let name = format!("a.histv-tmp-{:016x}-1-2.mkv", process_token());
        assert_eq!(short, Path::new("/o/.histv-tmp").join(name));
    }

    #[test]
    fn staged_paths_never_repeat_for_the_same_destination() {
        let a = staged_output_path(Path::new("/out/movie.mkv"));
        let b = staged_output_path(Path::new("/out/movie.mkv"));
        assert_ne!(a, b);
        assert_ne!(a, Path::new("/out/movie.mkv"));
        assert_eq!(a.parent(), Some(Path::new("/out/.histv-tmp")));
    }

    #[test]
    fn backup_paths_are_unique_and_beside_the_source() {
        let a = backup_path(Path::new("/share/movie.avi"));
        let b = backup_path(Path::new("/share/movie.avi"));
        assert_ne!(a, b);
        assert_eq!(a.parent(), Some(Path::new("/share")));
        let name = a.file_name().unwrap().to_string_lossy().into_owned();
        assert!(name.starts_with("movie.avi.histv-bak-"), "{name}");
    }

    #[test]
    fn existing_output_decision_table() {
        use ExistingOutput::*;
        assert_eq!(existing_output_action(false, false, false), Proceed);
        assert_eq!(existing_output_action(false, false, true), Proceed);
        assert_eq!(existing_output_action(true, false, false), Ask);
        // Replace mode: a different file at the output name (movie.mkv
        // beside source movie.avi) must be asked about, not overwritten.
        assert_eq!(existing_output_action(true, false, true), Ask);
        assert_eq!(existing_output_action(true, true, true), Proceed);
        assert_eq!(existing_output_action(true, true, false), IsSource);
    }

    #[test]
    fn delivery_decision_refuses_another_files_source() {
        use ExistingOutput::*;
        assert_eq!(delivery_action(false, false, true, false, true), Proceed);
        assert_eq!(
            delivery_action(true, false, true, false, true),
            IsOtherSource
        );
        assert_eq!(
            delivery_action(true, true, true, false, true),
            IsOtherSource
        );
        assert_eq!(delivery_action(true, true, false, false, true), Proceed);
        assert_eq!(delivery_action(true, false, false, false, true), Ask);
        assert_eq!(delivery_action(true, true, false, false, false), IsSource);
        // The only copy of a removed source is refused in every mode.
        assert_eq!(delivery_action(true, false, false, true, true), IsSoleCopy);
        assert_eq!(delivery_action(true, false, false, true, false), IsSoleCopy);
        assert_eq!(delivery_action(false, false, false, true, false), Proceed);
    }

    #[test]
    fn protected_paths_guard_an_encode_only_once_its_source_is_gone() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("a.avi");
        let out = dir.path().join("a.mkv");
        std::fs::write(&src, b"source").unwrap();
        std::fs::write(&out, b"encoded").unwrap();
        let p = ProtectedPaths::new([src.clone()]);
        assert!(p.is_other_source(&src, 1));
        assert!(!p.is_other_source(&src, 0));

        p.record_output(&src, &out); // source still there
        assert!(!p.is_sole_copy(&out));
        std::fs::remove_file(&src).unwrap();
        p.record_output(&src, &out); // source deleted
        assert!(p.is_sole_copy(&out));
        assert!(!p.is_sole_copy(&src));
    }

    #[test]
    fn an_output_folder_overlapping_an_added_folder_is_recognised() {
        let dir = tempfile::tempdir().unwrap();
        let lib = dir.path().join("lib");
        for d in ["lib/sub/out", "library/out"] {
            std::fs::create_dir_all(dir.path().join(d)).unwrap();
        }
        let inside =
            |p: &str, root: &Path| in_input_folder(&dir.path().join(p), &[root.to_path_buf()]);
        assert!(inside("lib/sub/out/a.mkv", &lib));
        assert!(inside("lib/a.mkv", &lib));
        assert!(inside("lib/sub/a.mkv", &lib.join("sub/out")));
        assert!(!inside("library/out/a.mkv", &lib));
        assert!(!in_input_folder(&lib.join("a.mkv"), &[]));
        #[cfg(unix)]
        {
            let link = dir.path().join("link");
            std::os::unix::fs::symlink(lib.join("sub"), &link).unwrap();
            assert!(inside("link/out/a.mkv", &lib));
        }
    }

    #[test]
    fn same_file_detects_links_and_distinguishes_copies() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.mkv");
        let b = dir.path().join("b.mkv");
        std::fs::write(&a, b"x").unwrap();
        std::fs::write(&b, b"x").unwrap();
        assert!(is_same_file(&a, &a));
        assert!(is_same_file(&a, &dir.path().join(".").join("a.mkv")));
        assert!(!is_same_file(&a, &b));
        let link = dir.path().join("link.mkv");
        std::fs::hard_link(&a, &link).unwrap();
        assert!(is_same_file(&a, &link));
        let missing = dir.path().join("missing.mkv");
        assert!(!is_same_file(&a, &missing));
    }

    #[test]
    fn source_counts_as_replaced_only_when_it_is_gone_or_is_the_output() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("movie.avi");
        let out = dir.path().join("movie.mkv");
        std::fs::write(&out, b"encode").unwrap();
        assert!(source_was_replaced(&src, &out)); // removed
        assert!(source_was_replaced(&out, &out)); // same name as output
        std::fs::write(&src, b"source").unwrap();
        assert!(!source_was_replaced(&src, &out)); // kept beside it
    }

    #[test]
    fn queued_source_stops_counting_once_an_encode_replaces_it() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("movie.mkv");
        std::fs::write(&src, b"source").unwrap();
        let queued = QueuedSource::new(src.clone());
        assert!(queued.is_at(&src));
        assert!(!queued.is_at(&dir.path().join("other.mkv")));

        let staged = dir.path().join("movie.new.mkv");
        std::fs::write(&staged, b"encoded").unwrap();
        install(&staged, &src).unwrap();
        assert!(!queued.is_at(&src));
    }

    #[test]
    fn another_process_with_the_same_pid_and_counter_gets_another_staged_file() {
        let staged = || staged_output_path_with(Path::new("/out/movie.mkv"), 42, 7);
        if std::env::var_os("HISTV_TEST_PRINT_STAGED").is_some() {
            println!("\nstaged={}", staged().display());
            return;
        }
        // Stands in for a second host or container: its own process.
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture"])
            .arg("output_install::tests::another_process_with_the_same_pid_and_counter_gets_another_staged_file")
            .env("HISTV_TEST_PRINT_STAGED", "1")
            .output()
            .unwrap();
        let out = String::from_utf8(child.stdout).unwrap();
        let theirs = out
            .lines()
            .find_map(|l| l.strip_prefix("staged="))
            .expect("child printed no path");
        assert_ne!(Path::new(theirs), staged());
    }

    /// Stage and install one encode for `out`, returning the folder used.
    fn encode_into(out: &Path) -> PathBuf {
        let g = StagedFileGuard::reserve(staged_output_path(out)).unwrap();
        std::fs::write(g.path(), b"new").unwrap();
        install(g.path(), out).unwrap();
        assert_eq!(std::fs::read(out).unwrap(), b"new");
        g.path().parent().unwrap().to_path_buf()
    }

    fn assert_fallback(used: &Path, dir: &Path) {
        assert_eq!(used.parent(), Some(dir));
        let name = used.file_name().unwrap();
        assert_ne!(name, STAGING_DIR);
        assert!(name.to_string_lossy().starts_with('.'));
        assert!(is_staging_dir(name));
        assert!(!used.exists(), "our own folder is removed afterwards");
    }

    #[cfg(unix)]
    fn set_mode(p: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    // Stands in for a folder another user (a root cron run) left or holds.
    // Root ignores the mode, so there is nothing to see as root.
    #[cfg(unix)]
    #[test]
    fn an_unwritable_staging_folder_does_not_fail_the_encode() {
        let dir = tempfile::tempdir().unwrap();
        let theirs = dir.path().join(STAGING_DIR);
        std::fs::create_dir(&theirs).unwrap();
        set_mode(&theirs, 0o555);
        if std::fs::write(theirs.join("probe"), b"x").is_ok() {
            return;
        }
        let used = encode_into(&dir.path().join("movie.mkv"));
        set_mode(&theirs, 0o755);
        assert_fallback(&used, dir.path());
    }

    #[test]
    fn a_file_in_the_staging_folders_place_does_not_fail_the_encode() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join(STAGING_DIR), b"x").unwrap();
        let used = encode_into(&dir.path().join("movie.mkv"));
        assert_fallback(&used, dir.path());
    }

    // A folder pending deletion refuses access for a moment, then clears.
    #[cfg(unix)]
    #[test]
    fn a_briefly_refused_staging_folder_is_waited_for() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join(STAGING_DIR);
        std::fs::create_dir(&folder).unwrap();
        set_mode(&folder, 0o555);
        let used = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(std::time::Duration::from_millis(100));
                set_mode(&folder, 0o755);
            });
            encode_into(&dir.path().join("movie.mkv"))
        });
        assert_eq!(used, folder);
    }

    #[test]
    fn staged_file_guard_removes_only_its_own_file_unless_kept() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("movie.mkv");
        std::fs::write(&out, b"user output").unwrap();
        let folder = dir.path().join(STAGING_DIR);

        let staged = staged_output_path(&out);
        let g = StagedFileGuard::reserve(staged.clone()).unwrap();
        std::fs::write(&staged, b"partial").unwrap();
        drop(g);
        assert!(!folder.exists(), "empty staging folder is removed");
        assert_eq!(std::fs::read(&out).unwrap(), b"user output");

        let mut g = StagedFileGuard::reserve(staged.clone()).unwrap();
        std::fs::write(&staged, b"finished").unwrap();
        g.keep();
        drop(g);
        assert_eq!(std::fs::read(&staged).unwrap(), b"finished");
        assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 1);

        // Nothing written yet: dropping is harmless, and the kept encode stays.
        drop(StagedFileGuard::reserve(staged_output_path(&out)).unwrap());
        assert!(staged.exists());
    }

    #[test]
    fn reserved_staging_folder_survives_another_encode_finishing() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("movie.mkv");
        let first = StagedFileGuard::reserve(staged_output_path(&out)).unwrap();
        let staged = staged_output_path(&out);
        let second = StagedFileGuard::reserve(staged.clone()).unwrap();
        drop(first);
        // The second encode has written nothing yet.
        std::fs::write(&staged, b"later").unwrap();
        // It may also remove and rewrite its staged file (remux fallback).
        std::fs::remove_file(&staged).unwrap();
        drop(StagedFileGuard::reserve(staged_output_path(&out)).unwrap());
        std::fs::write(&staged, b"remux").unwrap();
        drop(second);
        assert!(!dir.path().join(STAGING_DIR).exists());
    }

    #[test]
    fn concurrent_encodes_can_always_write_into_the_shared_staging_folder() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("movie.mkv");
        std::thread::scope(|scope| {
            for _ in 0..8 {
                scope.spawn(|| {
                    for _ in 0..300 {
                        let g = StagedFileGuard::reserve(staged_output_path(&out)).unwrap();
                        // `reserve` may have moved to a fallback folder.
                        std::fs::write(g.path(), b"x").unwrap();
                        drop(g);
                    }
                });
            }
        });
        // Covers the fallback folders as well as the shared one.
        let left = std::fs::read_dir(dir.path())
            .unwrap()
            .flatten()
            .map(|e| e.file_name())
            .collect::<Vec<_>>();
        assert!(left.is_empty(), "staging folder left behind: {left:?}");
    }

    #[test]
    fn an_empty_staging_folder_refusing_removal_once_is_still_removed() {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join(STAGING_DIR);
        std::fs::create_dir(&folder).unwrap();
        let mut calls = 0;
        remove_if_empty(&folder, || {
            calls += 1;
            if calls == 1 {
                return Err(std::io::Error::other("refused"));
            }
            std::fs::remove_dir(&folder)
        });
        assert!(!folder.exists());
    }

    #[test]
    fn a_staging_folder_in_use_is_left_alone_at_once() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("theirs"), b"x").unwrap();
        let mut calls = 0;
        remove_if_empty(dir.path(), || {
            calls += 1;
            std::fs::remove_dir(dir.path())
        });
        assert_eq!(calls, 1);
        assert!(dir.path().join("theirs").exists());
    }

    #[test]
    fn a_failed_reservation_leaves_no_staging_folder() {
        let dir = tempfile::tempdir().unwrap();
        // Too long for a file name once `.hold` is added.
        let staged = dir.path().join(STAGING_DIR).join("x".repeat(253));
        assert!(StagedFileGuard::reserve(staged).is_err());
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }

    #[test]
    fn reserving_never_creates_the_destination_folder() {
        let dir = tempfile::tempdir().unwrap();
        let staged = staged_output_path(&dir.path().join("gone").join("movie.mkv"));
        assert!(StagedFileGuard::reserve(staged).is_err());
        assert!(!dir.path().join("gone").exists());
    }

    #[tokio::test]
    async fn copy_beside_stages_in_the_staging_folder() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("local.mkv");
        std::fs::write(&local, b"encoded").unwrap();
        let dest = dir.path().join("movie.mkv");
        let staged = copy_beside(&local, &dest).await.unwrap();
        assert_eq!(
            staged.path().parent(),
            Some(dir.path().join(STAGING_DIR).as_path())
        );
        assert_eq!(std::fs::read(staged.path()).unwrap(), b"encoded");
        drop(staged);
        assert!(!dir.path().join(STAGING_DIR).exists());
    }

    #[test]
    fn install_replaces_old_output_and_failed_install_keeps_it() {
        let dir = tempfile::tempdir().unwrap();
        let fin = dir.path().join("out.mkv");
        std::fs::write(&fin, b"old").unwrap();
        let staged = staged_output_path(&fin);
        std::fs::create_dir(staged.parent().unwrap()).unwrap();
        std::fs::write(&staged, b"new").unwrap();
        install(&staged, &fin).unwrap();
        assert_eq!(std::fs::read(&fin).unwrap(), b"new");
        assert!(!staged.exists());

        // A staged file that is not there: the output stays as it was.
        assert!(install(&staged, &fin).is_err());
        assert_eq!(std::fs::read(&fin).unwrap(), b"new");
    }

    #[tokio::test]
    async fn deliver_replaces_destination_and_failure_leaves_nothing_behind() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("local.mkv");
        std::fs::write(&local, b"encoded").unwrap();
        let remote = dir.path().join("remote");
        std::fs::create_dir(&remote).unwrap();
        let dest = remote.join("movie.mkv");
        std::fs::write(&dest, b"older").unwrap();

        deliver(&local, &dest, true, &|| None).await.unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), b"encoded");
        assert_eq!(std::fs::read_dir(&remote).unwrap().count(), 1);
        assert!(local.exists());

        // Destination folder gone: the error is reported, the local file
        // is kept and nothing is written.
        let gone = dir.path().join("gone").join("movie.mkv");
        assert!(deliver(&local, &gone, false, &|| None).await.is_err());
        assert!(local.exists());
        assert!(!dir.path().join("gone").exists());
    }

    #[tokio::test]
    async fn deliver_refuses_a_destination_that_appeared_after_the_check() {
        let dir = tempfile::tempdir().unwrap();
        let local = dir.path().join("local.mkv");
        std::fs::write(&local, b"encoded").unwrap();
        let remote = dir.path().join("remote");
        std::fs::create_dir(&remote).unwrap();
        let dest = remote.join("movie.mkv");
        // Absent when checked, written by someone else since.
        std::fs::write(&dest, b"newcomer").unwrap();

        let err = deliver(&local, &dest, false, &|| None).await.unwrap_err();
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read(&dest).unwrap(), b"newcomer");
        assert_eq!(std::fs::read_dir(&remote).unwrap().count(), 1);
        assert!(local.exists());
    }
}
