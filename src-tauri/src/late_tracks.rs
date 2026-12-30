//! MPEG transport and program streams, and FLV, announce a track when its first
//! data arrives, so ffmpeg and ffprobe see one that starts late only if told to
//! read that far. Each such file is listed once over its whole length. Where a
//! short look lists less, every later read of the file goes as far as the window
//! kept here: the smallest tried that lists all of it.

use crate::events::BatchControl;
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

/// The windows tried. ffmpeg holds what it reads to find tracks in memory, so a
/// track that starts further in than the last is not carried over, and the
/// original is kept.
const WINDOWS: [u64; 4] = [128 << 20, 256 << 20, 512 << 20, 1 << 30];

/// How many video, audio and subtitle tracks a file has.
pub(crate) type Counts = [usize; 3];

const KINDS: [&str; 3] = ["video", "audio", "subtitle"];

/// A track as listed: index, kind, codec and whether its size, or channels and
/// sample rate, are known.
type Track = (u64, usize, String, bool);

#[derive(Clone)]
struct Listed {
    all: Counts,
    /// How far to read, for a file with a track a short look misses.
    window: Option<u64>,
}

static LISTED: Mutex<BTreeMap<PathBuf, Listed>> = Mutex::new(BTreeMap::new());

fn listed(path: &Path) -> Option<Listed> {
    let kept = LISTED.lock().unwrap_or_else(|e| e.into_inner());
    kept.get(path).cloned()
}

fn window_args(bytes: u64) -> Vec<String> {
    let mut args = vec!["-probesize".into(), bytes.to_string()];
    args.extend(["-analyzeduration".into(), "100000000000".into()]);
    args
}

/// The input options that make ffmpeg and ffprobe see the late tracks of
/// `path`. Empty for any other file.
pub(crate) fn input_args(path: &Path) -> Vec<String> {
    let window = listed(path).and_then(|l| l.window);
    window.map_or_else(Vec::new, window_args)
}

/// Whether `path` is of a kind whose tracks can appear late.
fn may_have_late(path: &Path) -> std::io::Result<bool> {
    let mut head = Vec::new();
    std::fs::File::open(path)?
        .take(64 * 1024)
        .read_to_end(&mut head)?;
    Ok(head.starts_with(&[0, 0, 1, 0xBA])
        || head.starts_with(b"FLV")
        || crate::completeness::first_packet(&head).is_some())
}

async fn list(
    path: &Path,
    window: Option<u64>,
    control: &dyn BatchControl,
) -> Result<BTreeSet<Track>, String> {
    let mut cmd = crate::ffmpeg::ffprobe_command();
    cmd.args(["-v", "error", "-of", "compact"]);
    if let Some(bytes) = window {
        // Nothing but the list is wanted, so nothing read is held on to.
        cmd.args(["-fflags", "nobuffer"]).args(window_args(bytes));
    }
    cmd.args([
        "-show_entries",
        "stream=index,codec_type,codec_name,width,height,channels,sample_rate\
         :stream_disposition=attached_pic",
    ])
    .arg(path);
    // A transport stream's tracks are listed under its programme too.
    let mut tracks = BTreeSet::new();
    crate::completeness::run(cmd, false, control, |line| {
        tracks.extend(track(line));
    })
    .await?;
    if tracks.is_empty() {
        return Err("the tracks could not be listed".into());
    }
    Ok(tracks)
}

/// The track on a line of ffprobe's `-of compact` output, cover art aside.
fn track(line: &str) -> Option<Track> {
    let field = |key| {
        let found = crate::probe::compact_fields(line).find(|(k, _)| *k == key);
        found.map(|(_, v)| v)
    };
    if field("disposition:attached_pic") == Some("1") {
        return None;
    }
    let index = field("index")?.parse().ok()?;
    let kind = KINDS.iter().position(|k| Some(*k) == field("codec_type"))?;
    let given = |key| field(key).and_then(|v| v.parse::<u64>().ok()) > Some(0);
    let known = match KINDS[kind] {
        "video" => given("width") && given("height"),
        "audio" => given("channels") && given("sample_rate"),
        _ => true,
    };
    let codec = field("codec_name").unwrap_or_default().to_string();
    Some((index, kind, codec, known))
}

/// Read `path` through for tracks that start late, and keep what is found.
/// True when there are some.
pub(crate) async fn find(path: &Path, control: &dyn BatchControl) -> Result<bool, String> {
    LISTED
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .remove(path);
    let unread = |e: std::io::Error| format!("the file could not be read: {e}");
    if !may_have_late(path).map_err(unread)? {
        return Ok(false);
    }
    let length = std::fs::metadata(path).map_err(unread)?.len() + (1 << 20);
    let early = list(path, None, control).await?;
    let tracks = list(path, Some(length), control).await?;
    let mut window = None;
    if tracks != early {
        for bytes in WINDOWS.map(|w| w.min(length)) {
            window = Some(bytes);
            if bytes == length || list(path, window, control).await? == tracks {
                break;
            }
        }
    }
    let mut all = Counts::default();
    tracks.iter().for_each(|t| all[t.1] += 1);
    let mut kept = LISTED.lock().unwrap_or_else(|e| e.into_inner());
    kept.insert(path.to_path_buf(), Listed { all, window });
    Ok(window.is_some())
}

/// Every track `source` has, if it is of a kind whose tracks can appear late.
pub(crate) async fn all_tracks(
    source: &Path,
    control: &dyn BatchControl,
) -> Result<Option<Counts>, String> {
    if listed(source).is_none() {
        find(source, control).await?;
    }
    Ok(listed(source).map(|l| l.all))
}
