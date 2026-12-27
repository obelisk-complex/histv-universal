//! Which graphics card a hardware encoder runs on: the cards in the computer,
//! their names, the speed test ranking and its cache.

use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

const VENDOR_NVIDIA: u16 = 0x10de;

/// One graphics card with a DRI render node.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize)]
pub struct Card {
    /// The PCI address, which stays the same between starts; the node name
    /// for a card without one. This is what settings and `--device` store.
    pub id: String,
    /// A name to show.
    pub name: String,
    /// The render node, e.g. `/dev/dri/renderD128`.
    #[serde(skip)]
    pub node: String,
    #[serde(skip)]
    pub vendor: u16,
    #[serde(skip)]
    pub device: u16,
}

/// Where one run of an encoder goes. All empty: ffmpeg's own default.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Slot {
    pub node: Option<String>,
    /// NVENC's `-gpu` index.
    pub gpu: Option<u32>,
    /// The card's `id` and `name`, where the card is known.
    pub id: String,
    pub name: String,
}

/// Where the PCI ID list is kept, by distribution.
const PCI_IDS: &[&str] = &[
    "/usr/share/hwdata/pci.ids",
    "/usr/share/misc/pci.ids",
    "/usr/share/pci.ids",
];

/// The cards behind `nodes` (render node paths, preferred first).
pub fn cards_from(nodes: &[String], sysfs: &Path, pci_ids: &str) -> Vec<Card> {
    let mut cards: Vec<Card> = nodes
        .iter()
        .map(|node| {
            let file = Path::new(node)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let device_dir = sysfs.join(&file).join("device");
            let read = |name: &str| {
                std::fs::read_to_string(device_dir.join(name))
                    .ok()
                    .map(|v| v.trim().to_string())
            };
            let hex = |name: &str| {
                read(name)
                    .and_then(|v| u16::from_str_radix(v.trim_start_matches("0x"), 16).ok())
                    .unwrap_or(0)
            };
            let (vendor, device) = (hex("vendor"), hex("device"));
            let id = std::fs::canonicalize(&device_dir)
                .ok()
                .and_then(|p| Some(p.file_name()?.to_string_lossy().into_owned()))
                .filter(|n| is_pci_address(n))
                .unwrap_or(file);
            let maker = match vendor {
                0x1002 => "AMD",
                VENDOR_NVIDIA => "NVIDIA",
                0x8086 => "Intel",
                _ => "",
            };
            let model = read("product_name")
                .filter(|n| !n.is_empty())
                .or_else(|| pci_name(pci_ids, vendor, device));
            let name = match (maker, model) {
                ("", Some(model)) => model,
                ("", None) => "Graphics card".to_string(),
                (maker, Some(model)) if model.starts_with(maker) => model,
                (maker, Some(model)) => format!("{maker} {model}"),
                (maker, None) => format!("{maker} graphics card"),
            };
            Card {
                id,
                name,
                node: node.clone(),
                vendor,
                device,
            }
        })
        .collect();
    // Two of the same model are told apart by where they sit.
    let names: Vec<String> = cards.iter().map(|c| c.name.clone()).collect();
    for card in &mut cards {
        if names.iter().filter(|n| **n == card.name).count() > 1 {
            card.name = format!("{} ({})", card.name, card.id);
        }
    }
    cards
}

/// The system's PCI ID list, or nothing.
pub fn pci_ids() -> String {
    PCI_IDS
        .iter()
        .find_map(|p| std::fs::read(p).ok())
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default()
}

fn is_pci_address(name: &str) -> bool {
    name.len() >= 12
        && name.matches(':').count() == 2
        && name.contains('.')
        && name
            .chars()
            .all(|c| c.is_ascii_hexdigit() || c == ':' || c == '.')
}

/// The model name of `vendor`:`device` in a `pci.ids` file: the part in
/// square brackets, which is the name on the box, where there is one.
fn pci_name(pci_ids: &str, vendor: u16, device: u16) -> Option<String> {
    let vendor = format!("{vendor:04x} ");
    let device = format!("\t{device:04x} ");
    let name = pci_ids
        .lines()
        .skip_while(|l| !l.starts_with(&vendor))
        .skip(1)
        .take_while(|l| l.starts_with('\t') || l.starts_with('#') || l.is_empty())
        .find_map(|l| l.strip_prefix(&device))?
        .trim();
    let marketed = name
        .split_once('[')
        .and_then(|(_, rest)| rest.rsplit_once(']'))
        .map(|(inside, _)| inside);
    Some(marketed.unwrap_or(name).to_string())
}

/// The card `wanted` names: its id, the id without the PCI domain, its render
/// node or that node's file name.
pub fn find<'a>(cards: &'a [Card], wanted: &str) -> Option<&'a Card> {
    cards.iter().find(|c| {
        c.id == wanted
            || c.id.strip_prefix("0000:") == Some(wanted)
            || c.node == wanted
            || Path::new(&c.node).file_name().is_some_and(|n| n == wanted)
    })
}

/// NVENC numbers NVIDIA cards in PCI order (`CUDA_DEVICE_ORDER=PCI_BUS_ID`,
/// set on every ffmpeg run). The slots to try an NVENC encoder on: one per
/// NVIDIA card where there are two or more, else ffmpeg's default. None when
/// `chosen` is not an NVIDIA card, or cannot be addressed. `visible` is
/// `CUDA_VISIBLE_DEVICES`, which renumbers the cards.
pub fn nvenc_slots(cards: &[Card], chosen: Option<&Card>, visible: Option<&str>) -> Vec<Slot> {
    if chosen.is_some_and(|c| c.vendor != VENDOR_NVIDIA) {
        return Vec::new();
    }
    let mut by_address: Vec<&str> = cards
        .iter()
        .filter(|c| c.vendor == VENDOR_NVIDIA)
        .map(|c| c.id.as_str())
        .collect();
    by_address.sort_unstable();
    if by_address.len() < 2 {
        return vec![Slot::default()];
    }
    if let Some(visible) = visible {
        // CUDA stops at the first entry it cannot use.
        let listed: Vec<&str> = visible
            .split(',')
            .map_while(|n| n.trim().parse::<usize>().ok())
            .map_while(|n| by_address.get(n).copied())
            .collect();
        if listed.is_empty() {
            // UUIDs, which no node can be matched to.
            return chosen.map_or_else(|| vec![Slot::default()], |_| Vec::new());
        }
        by_address = listed;
    }
    cards
        .iter()
        .filter(|c| chosen.is_none_or(|chosen| chosen.id == c.id))
        .filter_map(|c| {
            let index = by_address.iter().position(|id| *id == c.id)?;
            Some(Slot {
                node: None,
                gpu: u32::try_from(index).ok(),
                id: c.id.clone(),
                name: c.name.clone(),
            })
        })
        .collect()
}

/// A card has to be this much faster than the preferred one to replace it,
/// so that two alike cards are not swapped by a timing wobble.
const CLEARLY_FASTER: f64 = 0.9;

/// The index of the fastest of `times`, which are in preference order.
pub fn fastest(times: &[Duration]) -> usize {
    let Some(preferred) = times.first() else {
        return 0;
    };
    let limit = preferred.mul_f64(CLEARLY_FASTER);
    times
        .iter()
        .enumerate()
        .filter(|(_, t)| **t < limit)
        .min_by_key(|(_, t)| **t)
        .map_or(0, |(i, _)| i)
}

const TEMPORARY_SECS: u64 = 24 * 60 * 60;

fn unix_time() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

/// Speed test results kept between starts: encoder to card id, valid while
/// `key` matches.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Cache {
    key: String,
    winners: BTreeMap<String, String>,
    /// Unix time at which a winner is to be timed again.
    #[serde(default)]
    until: BTreeMap<String, u64>,
    #[serde(skip)]
    changed: bool,
}

impl Cache {
    /// The cache at `path` if it was made for `key`, else an empty one.
    pub fn load(path: Option<&Path>, key: String) -> Self {
        // Reading a FIFO would block until someone wrote to it.
        path.filter(|p| p.is_file())
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|b| serde_json::from_slice::<Cache>(&b).ok())
            .filter(|c| c.key == key)
            .unwrap_or(Cache {
                key,
                ..Default::default()
            })
    }

    pub fn winner(&self, encoder: &str) -> Option<&str> {
        // A time further off than it could have been set is a changed clock.
        let now = unix_time();
        let lapsed = self
            .until
            .get(encoder)
            .is_some_and(|&t| t <= now || t > now + TEMPORARY_SECS);
        self.winners
            .get(encoder)
            .filter(|_| !lapsed)
            .map(String::as_str)
    }

    pub fn set(&mut self, encoder: &str, id: &str) {
        if self.winner(encoder) != Some(id) || self.until.contains_key(encoder) {
            self.winners.insert(encoder.to_string(), id.to_string());
            self.until.remove(encoder);
            self.changed = true;
        }
    }

    /// `set` for a card that beat the preferred one, which may only have been
    /// busy: it is timed again after a day.
    pub fn set_for_a_day(&mut self, encoder: &str, id: &str) {
        self.winners.insert(encoder.to_string(), id.to_string());
        self.until
            .insert(encoder.to_string(), unix_time() + TEMPORARY_SECS);
        self.changed = true;
    }

    /// Write the cache if it changed. A failure only costs a new test.
    pub fn save(&self, path: Option<&Path>) {
        let Some(path) = path.filter(|_| self.changed) else {
            return;
        };
        let Some(dir) = path.parent() else {
            return;
        };
        let _ = std::fs::create_dir_all(dir);
        let Ok(mut file) = tempfile::NamedTempFile::new_in(dir) else {
            return;
        };
        if serde_json::to_writer(&mut file, self).is_ok() {
            let _ = file.persist(path);
        }
    }
}

/// `$XDG_CACHE_HOME/histv/gpu-choice.json`, or under `~/.cache`.
pub fn default_cache_path() -> Option<PathBuf> {
    let set = |name| {
        std::env::var_os(name)
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
    };
    set("XDG_CACHE_HOME")
        .or_else(|| set("HOME").map(|h| h.join(".cache")))
        .map(|d| d.join("histv").join("gpu-choice.json"))
}

/// The library directories that hold video drivers.
const DRIVER_DIRS: &[&str] = &[
    "/usr/lib",
    "/usr/lib64",
    "/usr/lib/x86_64-linux-gnu",
    "/usr/lib/aarch64-linux-gnu",
    "/usr/lib/x86_64-linux-gnu/GL/default/lib",
];

/// Changes when the kernel or a video driver is replaced: kernel release,
/// NVIDIA's version file, the driver libraries' sizes and times, and the
/// variables that pick a driver.
pub fn driver_stamp() -> String {
    let dirs: Vec<PathBuf> = DRIVER_DIRS
        .iter()
        .flat_map(|d| [PathBuf::from(d), Path::new(d).join("dri")])
        .collect();
    let mut stamp = driver_libraries(&dirs);
    for file in ["/proc/sys/kernel/osrelease", "/proc/driver/nvidia/version"] {
        stamp.push_str(&std::fs::read_to_string(file).unwrap_or_default());
    }
    for name in [
        "LIBVA_DRIVER_NAME",
        "LIBVA_DRIVERS_PATH",
        "VK_ICD_FILENAMES",
        "VK_DRIVER_FILES",
        "CUDA_VISIBLE_DEVICES",
    ] {
        if let Ok(value) = std::env::var(name) {
            stamp.push_str(&format!("{name}={value}\n"));
        }
    }
    stamp
}

fn driver_libraries(dirs: &[PathBuf]) -> String {
    let mut found: Vec<String> = dirs
        .iter()
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flatten()
        .filter_map(|entry| {
            let entry = entry.ok()?;
            let name = entry.file_name().to_string_lossy().into_owned();
            let driver = name.ends_with("_drv_video.so")
                || [
                    "libvulkan_",
                    "libmfx",
                    "libigfxcmrt.so",
                    "libnvidia-encode.so",
                ]
                .iter()
                .any(|p| name.starts_with(p));
            if !driver {
                return None;
            }
            let meta = std::fs::metadata(entry.path()).ok()?;
            let time = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map_or(0, |d| d.as_nanos());
            Some(format!(
                "{} {} {time}\n",
                entry.path().display(),
                meta.len()
            ))
        })
        .collect();
    found.sort();
    found.concat()
}

/// What a cached choice depends on: the ffmpeg build (`ffmpeg -version`), the
/// cards present and the drivers.
pub fn cache_key(ffmpeg_version: &str, cards: &[Card], drivers: &str) -> String {
    use sha2::{Digest, Sha256};
    // Raised when the speed test changes what it measures.
    let mut text = format!("2\n{ffmpeg_version}\n{drivers}\n");
    let mut present: Vec<String> = cards
        .iter()
        .map(|c| format!("{} {:04x}:{:04x}", c.id, c.vendor, c.device))
        .collect();
    present.sort();
    text.push_str(&present.join("\n"));
    Sha256::digest(text.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    const IDS: &str = "1002  Advanced Micro Devices, Inc. [AMD/ATI]\n\
        \t164e  Raphael\n\
        \t744c  Navi 31 [Radeon RX 7900 XT/7900 XTX]\n\
        \t\t1002 0e3b  RADEON\n\
        10de  NVIDIA Corporation\n\
        \t2684  AD102 [GeForce RTX 4090]\n";

    /// A `/sys/class/drm` and `/dev/dri` pair: (node, address, vendor, device).
    #[cfg(unix)]
    pub(crate) fn fake_sysfs(
        cards: &[(&str, &str, &str, &str)],
    ) -> (tempfile::TempDir, Vec<String>) {
        let root = tempfile::tempdir().unwrap();
        let mut nodes = Vec::new();
        for (node, address, vendor, device) in cards {
            let pci = root.path().join("devices").join(address);
            std::fs::create_dir_all(&pci).unwrap();
            std::fs::write(pci.join("vendor"), format!("{vendor}\n")).unwrap();
            std::fs::write(pci.join("device"), format!("{device}\n")).unwrap();
            let drm = root.path().join(node);
            std::fs::create_dir_all(&drm).unwrap();
            std::os::unix::fs::symlink(&pci, drm.join("device")).unwrap();
            nodes.push(format!("/dev/dri/{node}"));
        }
        (root, nodes)
    }

    #[cfg(unix)]
    fn two_cards() -> Vec<Card> {
        let (sys, nodes) = fake_sysfs(&[
            ("renderD128", "0000:03:00.0", "0x1002", "0x744c"),
            ("renderD129", "0000:13:00.0", "0x1002", "0x164e"),
        ]);
        cards_from(&nodes, sys.path(), IDS)
    }

    #[cfg(unix)]
    fn two_nvidia_cards() -> Vec<Card> {
        let (sys, nodes) = fake_sysfs(&[
            ("renderD128", "0000:41:00.0", "0x10de", "0x2684"),
            ("renderD129", "0000:01:00.0", "0x10de", "0x2684"),
        ]);
        cards_from(&nodes, sys.path(), IDS)
    }

    #[cfg(unix)]
    #[test]
    fn cards_have_readable_names_and_stable_ids() {
        let cards = two_cards();
        assert_eq!(cards[0].id, "0000:03:00.0");
        assert_eq!(cards[0].name, "AMD Radeon RX 7900 XT/7900 XTX");
        assert_eq!(cards[1].name, "AMD Raphael");
    }

    #[cfg(unix)]
    #[test]
    fn like_and_unknown_cards_are_told_apart() {
        let (sys, nodes) = fake_sysfs(&[
            ("renderD128", "0000:01:00.0", "0x10de", "0x2684"),
            ("renderD129", "0000:02:00.0", "0x10de", "0x2684"),
            ("renderD130", "0000:03:00.0", "0x1002", "0xffff"),
        ]);
        let names: Vec<String> = cards_from(&nodes, sys.path(), IDS)
            .into_iter()
            .map(|c| c.name)
            .collect();
        assert_eq!(
            names,
            [
                "NVIDIA GeForce RTX 4090 (0000:01:00.0)",
                "NVIDIA GeForce RTX 4090 (0000:02:00.0)",
                "AMD graphics card",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_card_is_found_by_address_or_node() {
        let cards = two_cards();
        for wanted in [
            "0000:13:00.0",
            "13:00.0",
            "/dev/dri/renderD129",
            "renderD129",
        ] {
            assert_eq!(find(&cards, wanted), Some(&cards[1]), "{wanted}");
        }
        assert_eq!(find(&cards, "renderD130"), None);
        assert_eq!(find(&cards, ""), None);
    }

    #[cfg(unix)]
    #[test]
    fn nvenc_counts_nvidia_cards_in_pci_order() {
        let (sys, nodes) = fake_sysfs(&[
            ("renderD128", "0000:41:00.0", "0x10de", "0x2684"),
            ("renderD129", "0000:00:02.0", "0x8086", "0x1234"),
            ("renderD130", "0000:01:00.0", "0x10de", "0x2684"),
        ]);
        let cards = cards_from(&nodes, sys.path(), IDS);
        let gpus = |chosen| -> Vec<Option<u32>> {
            nvenc_slots(&cards, chosen, None)
                .iter()
                .map(|s| s.gpu)
                .collect()
        };
        assert_eq!(gpus(None), [Some(1), Some(0)]);
        assert_eq!(gpus(Some(&cards[0])), [Some(1)]);
        assert_eq!(gpus(Some(&cards[1])), [] as [Option<u32>; 0]);
        // One NVIDIA card: no `-gpu`, as before.
        assert_eq!(nvenc_slots(&cards[..2], None, None), [Slot::default()]);
    }

    /// `-gpu N` counts the cards CUDA can see, in the order the variable
    /// lists them.
    #[cfg(unix)]
    #[test]
    fn nvenc_numbers_follow_cuda_visible_devices() {
        let cards = two_nvidia_cards();
        let gpus = |visible, chosen: Option<usize>| -> Vec<Option<u32>> {
            nvenc_slots(&cards, chosen.map(|i| &cards[i]), Some(visible))
                .iter()
                .map(|s| s.gpu)
                .collect()
        };
        let low = if cards[0].id < cards[1].id { 0 } else { 1 };
        let high = 1 - low;
        // Reordered.
        assert_eq!(gpus("1,0", Some(low)), [Some(1)]);
        assert_eq!(gpus("1,0", Some(high)), [Some(0)]);
        // A subset: the hidden card cannot be addressed.
        assert_eq!(gpus("1", Some(high)), [Some(0)]);
        assert_eq!(gpus("1", Some(low)), [] as [Option<u32>; 0]);
        // UUIDs cannot be matched to a node: only ffmpeg's default is safe.
        assert_eq!(gpus("GPU-5e3a,GPU-91bc", Some(low)), [] as [Option<u32>; 0]);
        assert_eq!(gpus("GPU-5e3a,GPU-91bc", None), [None]);
    }

    #[test]
    fn the_preferred_card_stays_unless_another_is_clearly_faster() {
        let ms = |v: &[u64]| {
            v.iter()
                .map(|&n| Duration::from_millis(n))
                .collect::<Vec<_>>()
        };
        assert_eq!(fastest(&ms(&[1000, 950])), 0);
        assert_eq!(fastest(&ms(&[1000, 500])), 1);
        assert_eq!(fastest(&ms(&[1000, 500, 400])), 2);
        assert_eq!(fastest(&ms(&[400, 1000])), 0);
    }

    #[cfg(unix)]
    #[test]
    fn the_key_follows_ffmpeg_cards_and_drivers() {
        let cards = two_cards();
        let key = cache_key("8.0", &cards, "mesa 25");
        let mut reversed = cards.clone();
        reversed.reverse();
        assert_eq!(cache_key("8.0", &reversed, "mesa 25"), key);
        assert_ne!(cache_key("8.1", &cards, "mesa 25"), key);
        assert_ne!(cache_key("8.0", &cards[..1], "mesa 25"), key);
        assert_ne!(cache_key("8.0", &cards, "mesa 26"), key);
    }

    /// A win over the preferred card may only mean that card was busy.
    #[test]
    fn a_temporary_winner_expires() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gpu-choice.json");
        let mut cache = Cache::load(Some(&path), "a".into());
        cache.set_for_a_day("hevc_vaapi", "slow");
        cache.set("h264_vaapi", "preferred");
        cache.save(Some(&path));
        let winners = || {
            let cache = Cache::load(Some(&path), "a".into());
            ["hevc_vaapi", "h264_vaapi"].map(|e| cache.winner(e).map(str::to_string))
        };
        assert_eq!(winners(), [Some("slow".into()), Some("preferred".into())]);
        for when in [1, u64::MAX] {
            let mut json: serde_json::Value =
                serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
            json["until"]["hevc_vaapi"] = when.into();
            std::fs::write(&path, json.to_string()).unwrap();
            assert_eq!(winners(), [None, Some("preferred".into())], "{when}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_at_the_cache_path_does_not_block() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("gpu-choice.json");
        let made = std::process::Command::new("mkfifo").arg(&path).status();
        assert!(made.unwrap().success());
        let (sent, loaded) = std::sync::mpsc::channel();
        std::thread::spawn(move || sent.send(Cache::load(Some(&path), "a".into()).winners.len()));
        assert_eq!(loaded.recv_timeout(Duration::from_secs(5)), Ok(0));
    }

    #[test]
    fn a_cache_that_cannot_be_read_or_is_stale_is_empty() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("sub/gpu-choice.json");
        let mut cache = Cache::load(Some(&path), "a".into());
        assert_eq!(cache.winner("hevc_vaapi"), None);
        cache.set("hevc_vaapi", "0000:03:00.0");
        cache.save(Some(&path));
        let read = |key: &str| Cache::load(Some(&path), key.into());
        assert_eq!(read("a").winner("hevc_vaapi"), Some("0000:03:00.0"));
        assert_eq!(read("b").winner("hevc_vaapi"), None);
        std::fs::write(&path, b"{\"key\":\"a\",").unwrap();
        assert_eq!(read("a").winner("hevc_vaapi"), None);
    }

    #[test]
    fn a_replaced_driver_library_changes_the_stamp() {
        let dir = tempfile::tempdir().unwrap();
        let dirs = [dir.path().to_path_buf()];
        std::fs::write(dir.path().join("libfoo.so"), b"1").unwrap();
        assert_eq!(driver_libraries(&dirs), "");
        std::fs::write(dir.path().join("radeonsi_drv_video.so"), b"1").unwrap();
        let before = driver_libraries(&dirs);
        std::fs::write(dir.path().join("radeonsi_drv_video.so"), b"22").unwrap();
        assert_ne!(driver_libraries(&dirs), before);
    }
}
