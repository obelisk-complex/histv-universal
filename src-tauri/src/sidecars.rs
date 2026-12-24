//! Sidecar files that Sonarr/Radarr may delete when Replace mode changes a
//! file's extension: they see the old path as gone at their next rescan and
//! remove the extra files they track for it. Read-only.

use std::path::Path;

use crate::queue::SUPPORTED_EXTENSIONS;

/// Files named in a warning before the rest are counted.
const LISTED: usize = 5;

/// Names of the non-video files beside `video` that share its stem, sorted.
pub fn sidecar_files(video: &Path) -> Vec<String> {
    let (Some(dir), Some(stem), Some(own)) = (video.parent(), video.file_stem(), video.file_name())
    else {
        return Vec::new();
    };
    let dir = if dir.as_os_str().is_empty() {
        Path::new(".")
    } else {
        dir
    };
    let stem = stem.to_string_lossy();
    let own = own.to_string_lossy();
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let (videos, others): (Vec<String>, Vec<String>) = entries
        .filter_map(Result::ok)
        .filter(|e| e.path().is_file())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .partition(|name| is_video(name));

    // "a-2.nfo" belongs to "a-2.mkv", not to "a.mkv".
    let longer_stems: Vec<&str> = videos
        .iter()
        .filter(|v| **v != own)
        .filter_map(|v| Path::new(v).file_stem()?.to_str())
        .filter(|s| s.len() > stem.len() && belongs_to(s, &stem))
        .collect();
    let mut found: Vec<String> = others
        .into_iter()
        .filter(|name| belongs_to(name, &stem))
        .filter(|name| !longer_stems.iter().any(|s| belongs_to(name, s)))
        .collect();
    found.sort();
    found
}

/// Whether `name` is `stem` followed by a `.` or `-` suffix.
fn belongs_to(name: &str, stem: &str) -> bool {
    name.strip_prefix(stem)
        .is_some_and(|rest| rest.starts_with(['.', '-']))
}

/// Whether `name` is another video rather than a sidecar. GIF, APNG and WebP
/// are queueable, but beside a video they are its artwork.
fn is_video(name: &str) -> bool {
    Path::new(name).extension().is_some_and(|ext| {
        let ext = ext.to_string_lossy().to_lowercase();
        SUPPORTED_EXTENSIONS.contains(&ext.as_str())
            && !["gif", "apng", "webp"].contains(&ext.as_str())
    })
}

/// A Replace-mode extension change with sidecar files at risk.
pub struct ExtensionChange {
    /// The source's file name.
    pub file_name: String,
    /// The change itself, as `mkv → mp4`.
    pub extensions: String,
    /// The files at risk and what to do about them.
    pub consequence: String,
}

impl ExtensionChange {
    /// The one-line form used in the plan and the batch log.
    pub fn warning(&self) -> String {
        format!(
            "{}: extension changes {}. {}",
            self.file_name, self.extensions, self.consequence
        )
    }
}

/// What replacing `source` with an `output_ext` file puts at risk, or `None`
/// when the extension stays or there is no sidecar.
pub fn extension_change(source: &Path, output_ext: &str) -> Option<ExtensionChange> {
    let source_ext = source.extension()?.to_string_lossy().into_owned();
    // On Linux `.MKV` and `.mkv` are different paths.
    let same = if cfg!(target_os = "linux") {
        source_ext == output_ext
    } else {
        source_ext.eq_ignore_ascii_case(output_ext)
    };
    if same {
        return None;
    }
    let files = sidecar_files(source);
    if files.is_empty() {
        return None;
    }
    let mut list = files[..files.len().min(LISTED)].join(", ");
    if files.len() > LISTED {
        list.push_str(&format!(" +{} more", files.len() - LISTED));
    }
    Some(ExtensionChange {
        file_name: source.file_name()?.to_string_lossy().into_owned(),
        extensions: format!("{source_ext} → {output_ext}"),
        consequence: format!(
            "Sonarr/Radarr may delete these files at their next rescan: {list}. \
             Turn on their recycle bin, or use another output mode."
        ),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn folder(names: &[&str]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for n in names {
            std::fs::write(dir.path().join(n), b"x").unwrap();
        }
        dir
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn a_change_of_case_is_a_new_path() {
        let dir = folder(&["Movie.MKV", "Movie.srt"]);
        assert!(extension_change(&dir.path().join("Movie.MKV"), "mkv").is_some());
    }

    #[test]
    fn finds_only_this_videos_sidecars() {
        let dir = folder(&[
            "Show S01E01.mkv",
            "Show S01E01.srt",
            "Show S01E01.en.ass",
            "Show S01E01.nfo",
            "Show S01E01-thumb.jpg",
            "Show S01E01-trailer.mp4",
            "Show S01E02.srt",
            "Show S01E010.srt",
            "Show S01E01 extra.txt",
            "Show S01E01-E02.mkv",
            "Show S01E01-E02.srt",
            "poster.jpg",
        ]);
        std::fs::create_dir(dir.path().join("Show S01E01.trickplay")).unwrap();
        assert_eq!(
            sidecar_files(&dir.path().join("Show S01E01.mkv")),
            [
                "Show S01E01-thumb.jpg",
                "Show S01E01.en.ass",
                "Show S01E01.nfo",
                "Show S01E01.srt",
            ]
        );
    }

    #[test]
    fn warns_only_when_the_extension_changes_and_files_are_at_risk() {
        let dir = folder(&["a.mkv", "a.srt", "b.mkv"]);
        let a = dir.path().join("a.mkv");
        assert_eq!(
            extension_change(&a, "mp4").map(|c| c.warning()).as_deref(),
            Some(
                "a.mkv: extension changes mkv → mp4. Sonarr/Radarr may delete these files at \
                 their next rescan: a.srt. Turn on their recycle bin, or use another output mode."
            )
        );
        assert!(extension_change(&a, "mkv").is_none());
        assert!(extension_change(&dir.path().join("b.mkv"), "mp4").is_none());
    }

    #[test]
    fn caps_a_long_list() {
        let dir = folder(&[
            "a.mkv", "a.1.srt", "a.2.srt", "a.3.srt", "a.4.srt", "a.5.srt", "a.6.srt", "a.7.srt",
        ]);
        let w = extension_change(&dir.path().join("a.mkv"), "mp4")
            .unwrap()
            .warning();
        assert!(w.contains("a.5.srt +2 more."), "{w}");
        assert!(!w.contains("a.6.srt"), "{w}");
    }
}
