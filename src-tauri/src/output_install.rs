//! Safe output install, shared by local encodes and copy-backs.
//!
//! An encode is written under a unique name beside its destination and only a
//! finished one is renamed onto the final name, so a failed or cancelled
//! encode or copy leaves whatever was there as it was.

use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Longest staged or backup file name, in bytes. File systems allow 255; the
/// rest leaves room for the DV and HDR10+ names derived from a staged name.
const MAX_NAME_BYTES: usize = 240;

/// A suffix no other call in any HISTV process returns. The random token
/// covers hosts sharing a library with equal process ids.
fn unique_suffix() -> String {
    static TOKEN: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let token = *TOKEN.get_or_init(|| {
        std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish()
    });
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    format!("{token:016x}-{}-{n}", std::process::id())
}

/// `<prefix>-<unique>`, for a per-file folder.
pub fn unique_name(prefix: &str) -> String {
    format!("{prefix}-{}", unique_suffix())
}

/// `name` cut, on a character boundary, so that it and `reserved` bytes fit.
fn fit(name: &str, reserved: usize) -> &str {
    let mut end = name.len().min(MAX_NAME_BYTES.saturating_sub(reserved));
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    &name[..end]
}

/// Where to write before installing at `final_path`: same folder, same
/// extension (so ffmpeg picks the same muxer), a name nothing else uses.
pub fn staged_output_path(final_path: &Path) -> PathBuf {
    let stem = final_path.file_stem().unwrap_or_default().to_string_lossy();
    let mut suffix = format!(".histv-tmp-{}", unique_suffix());
    if let Some(ext) = final_path.extension() {
        suffix = format!("{suffix}.{}", ext.to_string_lossy());
    }
    final_path.with_file_name(format!("{}{suffix}", fit(&stem, suffix.len())))
}

/// A backup name for `source` that never lands on an earlier backup.
pub fn backup_path(source: &Path) -> PathBuf {
    let name = source.file_name().unwrap_or_default().to_string_lossy();
    let suffix = format!(".histv-bak-{}", unique_suffix());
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

/// Errors when `dest` was absent when the overwrite question was settled and a
/// file has appeared there since.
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

/// Size and modification time, which two names for one file share.
#[cfg(windows)]
fn file_id(p: &Path) -> Option<(u64, std::time::SystemTime)> {
    let m = std::fs::metadata(p).ok()?;
    Some((m.len(), m.modified().ok()?))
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_and_backup_names_are_unique_and_fit() {
        let long = PathBuf::from(format!("/d/{}.mkv", "é".repeat(125)));
        for make in [staged_output_path, backup_path] {
            let (a, b) = (make(&long), make(&long));
            assert_ne!(a, b);
            assert_eq!(a.parent(), long.parent());
            assert!(a.file_name().unwrap().len() <= MAX_NAME_BYTES);
        }
        assert_eq!(staged_output_path(&long).extension().unwrap(), "mkv");
    }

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
}
