//! An MP4's iTunes tags, read from the file itself: ffmpeg never reads some of
//! their atoms, and what it does not read no check of its output can miss.

use std::path::Path;

use crate::subtitles::{boxes, read_moov};

/// Atoms ffmpeg reads (libavformat/mov.c). "----" and "covr" are read too.
#[rustfmt::skip]
const READ: &[&[u8; 4]] = &[
    b"@PRM", b"@PRQ", b"FIRM", b"aART", b"akID", b"apID", b"catg", b"cpil", b"cprt",
    b"desc", b"disk", b"egid", b"gnre", b"hdvd", b"keyw", b"ldes", b"manu", b"modl",
    b"pcst", b"pgap", b"purd", b"rtng", b"soaa", b"soal", b"soar", b"soco", b"sonm",
    b"sosn", b"stik", b"trkn", b"tven", b"tves", b"tvnn", b"tvsh", b"tvsn",
    b"\xa9ART", b"\xa9PRD", b"\xa9alb", b"\xa9aut", b"\xa9chp", b"\xa9cmt", b"\xa9com",
    b"\xa9cpy", b"\xa9day", b"\xa9dir", b"\xa9dis", b"\xa9ed1", b"\xa9enc", b"\xa9fmt",
    b"\xa9gen", b"\xa9grp", b"\xa9hst", b"\xa9inf", b"\xa9lyr", b"\xa9mak", b"\xa9mod",
    b"\xa9nam", b"\xa9ope", b"\xa9prd", b"\xa9prf", b"\xa9req", b"\xa9src", b"\xa9st3",
    b"\xa9swr", b"\xa9too", b"\xa9trk", b"\xa9url", b"\xa9wrn", b"\xa9wrt", b"\xa9xyz",
];

/// One atom of the iTunes list: its name and how many values it holds. A
/// freeform one is "----:mean:name".
#[derive(Debug, PartialEq)]
struct Atom {
    name: String,
    values: usize,
    /// A value that is not UTF-8 text.
    binary: bool,
}

/// The name an atom is compared by: ffmpeg and MP4Box write some under another.
fn written_as(name: &str) -> &str {
    match name {
        "©aut" => "©ART",
        "©inf" => "©cmt",
        "©cpy" => "cprt",
        "©com" => "©wrt",
        "©trk" => "trkn",
        "gnre" => "©gen",
        other => other,
    }
}

/// A four-letter code, in which "©" is one byte.
fn latin1(code: &[u8]) -> String {
    code.iter().map(|&b| char::from(b)).collect()
}

/// The boxes of a "meta" box, which QuickTime writes without a version.
fn in_meta(body: &[u8]) -> &[u8] {
    if body.get(4..8) == Some(b"hdlr") {
        body
    } else {
        body.get(4..).unwrap_or_default()
    }
}

fn all<'a>(data: &'a [u8], name: &'a [u8]) -> impl Iterator<Item = &'a [u8]> {
    boxes(data)
        .filter(move |(n, _)| *n == name)
        .map(move |(_, body)| &data[body])
}

/// The "data" boxes of an ilst entry that hold something: a type and a
/// language come ahead of the value.
fn values(entry: &[u8]) -> impl Iterator<Item = &[u8]> {
    all(entry, b"data").filter(|d| d.len() > 8)
}

/// The text of a "mean" or "name" box, which follows a version.
fn label(entry: &[u8], name: &[u8]) -> String {
    all(entry, name)
        .next()
        .and_then(|b| b.get(4..))
        .map(|b| String::from_utf8_lossy(b).into_owned())
        .unwrap_or_default()
}

/// The atoms of the list in `meta`. One numbered into keys, as QuickTime's
/// "mdta" is, ffmpeg reads whole by those keys: it counts only with `keyed`,
/// each entry as a freeform atom of its key's name.
fn list(meta: &[u8], keyed: bool, found: &mut Vec<Atom>) {
    let meta = in_meta(meta);
    let mdta = all(meta, b"hdlr").any(|h| h.get(8..12) == Some(b"mdta"));
    if mdta && !keyed {
        return;
    }
    let mut keys = Vec::new();
    if let Some(body) = all(meta, b"keys").next().filter(|_| mdta) {
        // A version and a count, then entries shaped as boxes.
        let entries = body.get(8..).unwrap_or_default();
        keys.extend(
            boxes(entries).map(|(_, key)| String::from_utf8_lossy(&entries[key]).into_owned()),
        );
    }
    for ilst in all(meta, b"ilst") {
        for (code, body) in boxes(ilst) {
            let entry = &ilst[body];
            let name = if mdta {
                let index = u32::from_be_bytes([code[0], code[1], code[2], code[3]]);
                match (index as usize).checked_sub(1).and_then(|i| keys.get(i)) {
                    Some(key) => format!("----:com.apple.iTunes:{key}"),
                    None => continue,
                }
            } else if code == b"----" {
                format!("----:{}:{}", label(entry, b"mean"), label(entry, b"name"))
            } else {
                latin1(code)
            };
            let count = values(entry).count();
            let binary = values(entry).any(|d| d.get(..4) != Some(&[0, 0, 0, 1]));
            if count > 0 {
                found.push(Atom {
                    name,
                    values: count,
                    binary,
                });
            }
        }
    }
}

/// The iTunes atoms of the MP4 at `path`. None for a file that is not one.
fn read(path: &Path, keyed: bool) -> std::io::Result<Vec<Atom>> {
    let mut file = std::fs::File::open(path)?;
    let Some((_, moov)) = read_moov(&mut file)? else {
        return Ok(Vec::new());
    };
    let mut found = Vec::new();
    for meta in all(&moov, b"meta") {
        list(meta, keyed, &mut found);
    }
    for udta in all(&moov, b"udta") {
        for meta in all(udta, b"meta") {
            list(meta, keyed, &mut found);
        }
        // Where ffmpeg writes a location.
        if all(udta, b"loci").next().is_some() {
            found.push(Atom {
                name: "loci".into(),
                values: 1,
                binary: false,
            });
        }
    }
    Ok(found)
}

fn is_mp4(path: &Path) -> bool {
    path.extension()
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
}

fn count(atoms: &[Atom], name: &str) -> usize {
    atoms
        .iter()
        .filter(|a| written_as(&a.name) == name)
        .map(|a| a.values)
        .sum()
}

/// `Err` names the first atom of `had` that the output does not hold: in MP4,
/// one that is not among `has`; in another container, one ffmpeg does not
/// read whole, as it reads one value, and of text only up to a zero.
fn compare(had: &[Atom], has: &[Atom], mp4: bool) -> Result<(), String> {
    for atom in had {
        let name = written_as(&atom.name);
        // The encoder's own name, which the output replaces; covers are
        // counted with the streams.
        if matches!(name, "©too" | "©swr" | "©enc" | "covr" | "loci") {
            continue;
        }
        let kept = if mp4 {
            let held = count(has, name) + usize::from(name == "©xyz") * count(has, "loci");
            held >= count(had, name)
        } else {
            let freeform =
                name.starts_with("----") && !atom.binary && name != "----:com.apple.iTunes:cdec";
            let read = freeform || READ.iter().any(|code| written_as(&latin1(*code)) == name);
            read && count(had, name) == 1
        };
        if !kept {
            return Err(format!("the output loses the {} tag", atom.name));
        }
    }
    Ok(())
}

/// `Err` when `output` would lose one of `source`'s iTunes atoms.
pub fn survive(source: &Path, output: &Path) -> Result<(), String> {
    let cannot = |e: std::io::Error| format!("could not read the tags: {e}");
    let had = read(source, false).map_err(cannot)?;
    if had.is_empty() {
        return Ok(());
    }
    let mp4 = is_mp4(output);
    let has = if mp4 {
        read(output, true).map_err(cannot)?
    } else {
        Vec::new()
    };
    compare(&had, &has, mp4)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn atoms(names: &[&str]) -> Vec<Atom> {
        names
            .iter()
            .map(|name| Atom {
                name: (*name).into(),
                values: 1,
                binary: false,
            })
            .collect()
    }

    #[test]
    fn an_atom_written_under_another_name_is_kept() {
        let had = atoms(&[
            "©aut", "©com", "©cpy", "©inf", "©trk", "gnre", "©xyz", "©too",
        ]);
        let has = atoms(&["©ART", "©wrt", "cprt", "©cmt", "trkn", "©gen", "loci"]);
        assert_eq!(compare(&had, &has, true), Ok(()));
    }

    #[test]
    fn two_atoms_that_become_one_are_a_loss() {
        let had = atoms(&["©ART", "©aut"]);
        assert!(compare(&had, &atoms(&["©ART"]), true).is_err());
        assert!(compare(&had, &[], false).is_err());
    }

    #[test]
    fn matroska_takes_what_ffmpeg_reads_whole() {
        let read = atoms(&["©nam", "sonm", "----:org.example:Mine"]);
        assert_eq!(compare(&read, &[], false), Ok(()));
        for name in ["tmpo", "purl", "©wrk", "----:com.apple.iTunes:cdec"] {
            assert_eq!(
                compare(&atoms(&[name]), &[], false),
                Err(format!("the output loses the {name} tag"))
            );
        }
        let mut binary = atoms(&["----:org.example:Mine"]);
        binary[0].binary = true;
        assert!(compare(&binary, &[], false).is_err());
    }
}
