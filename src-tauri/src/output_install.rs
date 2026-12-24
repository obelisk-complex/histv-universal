//! Safe output install, shared by local encodes and copy-backs.
//!
//! An encode is written under a unique name beside its destination and only a
//! finished one is renamed onto the final name, so a failed or cancelled
//! encode or copy leaves whatever was there as it was.

use std::hash::{BuildHasher, Hasher};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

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
}
