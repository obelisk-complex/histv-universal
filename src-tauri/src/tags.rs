//! The tags and track names someone put on a file, carrying them to an output
//! and checking that they got there.

use std::path::Path;

/// File tags that a muxer writes or that describe the container itself.
const GENERATED: [&str; 9] = [
    "encoder",
    "major_brand",
    "minor_version",
    "compatible_brands",
    "duration",
    "handler_name",
    "vendor_id",
    "timecode",
    // The recorder's Android release.
    "com.android.version",
];

/// How far a chapter may start from where it did. Sound that begins a few
/// milliseconds ahead of the picture shifts every time by as much.
pub const CHAPTER_TOLERANCE_SECS: f64 = 0.1;

#[derive(Debug, Default, Clone, PartialEq)]
pub struct Chapter {
    /// Seconds from where the file starts, as ffmpeg carries it over.
    pub start: f64,
    pub end: f64,
    pub title: String,
}

/// A camera's MP4 holds the time of recording here; elsewhere it is mostly the
/// time the file was muxed. ffmpeg drops it unless told otherwise.
const RECORDED: &str = "creation_time";

/// Handler names that muxers fill in by themselves.
const DEFAULT_HANDLERS: [&str; 5] = ["Handler", "Core Media", "GPAC", "L-SMASH", "Mainconcept"];

/// The file tags ffmpeg writes to MP4 where players read them.
const MP4_TAGS: [&str; 27] = [
    "title",
    "artist",
    "album_artist",
    "album",
    "comment",
    "composer",
    "genre",
    "date",
    "description",
    "copyright",
    "grouping",
    "lyrics",
    "track",
    "disc",
    "synopsis",
    "show",
    "episode_id",
    "episode_sort",
    "season_number",
    "network",
    "keywords",
    "media_type",
    "hd_video",
    "gapless_playback",
    "compilation",
    "location",
    "location-eng",
];

/// What a player does with a track, as far as ffprobe names it. "default" and
/// cover art are the muxer's own business.
const FLAGS: [&str; 11] = [
    "dub",
    "original",
    "comment",
    "lyrics",
    "karaoke",
    "forced",
    "hearing_impaired",
    "visual_impaired",
    "clean_effects",
    "captions",
    "descriptions",
];

/// Track tags that are compared elsewhere or written by whatever made the file.
const TRACK_OWN: [&str; 11] = [
    "language",
    "title",
    "name",
    "creation_time",
    "mimetype",
    "filename",
    "rotate",
    "source_id",
    "alpha_mode",
    "stereo_mode",
    "reel_name",
];

/// The same language under ISO 639-2's two codes.
const LANGUAGE_PAIRS: [(&str, &str); 20] = [
    ("alb", "sqi"),
    ("arm", "hye"),
    ("baq", "eus"),
    ("bur", "mya"),
    ("chi", "zho"),
    ("cze", "ces"),
    ("dut", "nld"),
    ("fre", "fra"),
    ("geo", "kat"),
    ("ger", "deu"),
    ("gre", "ell"),
    ("ice", "isl"),
    ("mac", "mkd"),
    ("mao", "mri"),
    ("may", "msa"),
    ("per", "fas"),
    ("rum", "ron"),
    ("slo", "slk"),
    ("tib", "bod"),
    ("wel", "cym"),
];

/// Every ISO 639-1 code, each followed by its ISO 639-2 one.
const SHORT_LANGUAGES: &str = "\
     aa aar ab abk ae ave af afr ak aka am amh an arg ar ara as asm av ava ay aym \
     az aze ba bak be bel bg bul bi bis bm bam bn ben bo tib br bre bs bos ca cat \
     ce che ch cha co cos cr cre cs cze cu chu cv chv cy wel da dan de ger dv div \
     dz dzo ee ewe el gre en eng eo epo es spa et est eu baq fa per ff ful fi fin \
     fj fij fo fao fr fre fy fry ga gle gd gla gl glg gn grn gu guj gv glv ha hau \
     he heb hi hin ho hmo hr hrv ht hat hu hun hy arm hz her ia ina id ind ie ile \
     ig ibo ii iii ik ipk io ido is ice it ita iu iku ja jpn jv jav ka geo kg kon \
     ki kik kj kua kk kaz kl kal km khm kn kan ko kor kr kau ks kas ku kur kv kom \
     kw cor ky kir la lat lb ltz lg lug li lim ln lin lo lao lt lit lu lub lv lav \
     mg mlg mh mah mi mao mk mac ml mal mn mon mr mar ms may mt mlt my bur na nau \
     nb nob nd nde ne nep ng ndo nl dut nn nno no nor nr nbl nv nav ny nya oc oci \
     oj oji om orm or ori os oss pa pan pi pli pl pol ps pus pt por qu que rm roh \
     rn run ro rum ru rus rw kin sa san sc srd sd snd se sme sg sag si sin sk slo \
     sl slv sm smo sn sna so som sq alb sr srp ss ssw st sot su sun sv swe sw swa \
     ta tam te tel tg tgk th tha ti tir tk tuk tl tgl tn tsn to ton tr tur ts tso \
     tt tat tw twi ty tah ug uig uk ukr ur urd uz uzb ve ven vi vie vo vol wa wln \
     wo wol xh xho yi yid yo yor za zha zh chi zu zul";

/// The three letters for a language code written as two, or in capitals.
/// A region ("en-US") or a list ("eng,fre") stays as it is.
fn three_letters(code: &str) -> String {
    let code = code.to_ascii_lowercase();
    let mut words = SHORT_LANGUAGES.split_whitespace();
    while let (Some(two), Some(three)) = (words.next(), words.next()) {
        if two == code {
            return three.into();
        }
    }
    code
}

#[derive(Debug, Default, Clone)]
pub struct Track {
    /// ffmpeg's stream specifier letter: `v`, `a` or `s`.
    pub kind: char,
    pub codec: String,
    pub title: String,
    pub handler: String,
    /// Empty when undetermined.
    pub language: String,
    pub flags: Vec<&'static str>,
    /// Tags someone added to the track.
    pub custom: Vec<(String, String)>,
}

impl Track {
    /// The language as MP4 is to hold it.
    pub fn code(&self) -> String {
        three_letters(&self.language)
    }

    /// The name someone gave the track. MP4 holds it as the handler name.
    pub fn name(&self, mp4: bool) -> &str {
        let chosen = !DEFAULT_HANDLERS.iter().any(|d| self.handler.contains(d));
        if !self.title.is_empty() {
            &self.title
        } else if mp4 && chosen {
            self.handler.trim()
        } else {
            ""
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct Tags {
    /// Whether the file is MP4 or MOV.
    pub mp4: bool,
    /// File tags, without the generated ones.
    pub file: Vec<(String, String)>,
    pub tracks: Vec<Track>,
    /// Whether a cover picture comes with it.
    pub cover: bool,
    pub chapters: Vec<Chapter>,
}

impl Tags {
    /// The time the file says it was made.
    pub fn recorded(&self) -> Option<&str> {
        self.file
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(RECORDED))
            .map(|(_, v)| v.as_str())
    }

    /// The tracks of one kind, in order.
    pub fn of(&self, kind: char) -> impl Iterator<Item = &Track> {
        self.tracks.iter().filter(move |t| t.kind == kind)
    }
}

fn generated(key: &str) -> bool {
    let key = key.to_ascii_lowercase();
    GENERATED.contains(&key.as_str())
        || ["bps", "duration-", "number_of_", "_statistics"]
            .iter()
            .any(|start| key.starts_with(start))
}

fn parse(json: &[u8]) -> Tags {
    let Ok(found) = serde_json::from_slice::<serde_json::Value>(json) else {
        return Tags::default();
    };
    let text = |v: &serde_json::Value| v.as_str().unwrap_or_default().to_string();
    let tag = |v: &serde_json::Value, key: &str| {
        v["tags"]
            .as_object()
            .and_then(|tags| tags.iter().find(|(k, _)| k.eq_ignore_ascii_case(key)))
            .map(|(_, v)| text(v))
            .unwrap_or_default()
    };
    let mp4 = text(&found["format"]["format_name"]).contains("mp4");
    let file = found["format"]["tags"]
        .as_object()
        .into_iter()
        .flatten()
        .filter(|(k, _)| !generated(k))
        .map(|(k, v)| (k.clone(), text(v)))
        .collect();
    let cover = found["streams"]
        .as_array()
        .into_iter()
        .flatten()
        .any(|s| s["disposition"]["attached_pic"] == 1);
    let tracks = found["streams"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|s| s["disposition"]["attached_pic"] != 1)
        .filter_map(|s| {
            let kind = match s["codec_type"].as_str()? {
                "video" => 'v',
                "audio" => 'a',
                "subtitle" => 's',
                _ => return None,
            };
            let language = tag(s, "language");
            let flags = FLAGS
                .into_iter()
                .filter(|f| s["disposition"][*f] == 1)
                .collect();
            let custom = s["tags"]
                .as_object()
                .into_iter()
                .flatten()
                .filter(|(k, _)| {
                    let key = k.to_ascii_lowercase();
                    !generated(&key) && !TRACK_OWN.contains(&key.as_str())
                })
                .map(|(k, v)| (k.clone(), text(v)))
                .collect();
            Some(Track {
                flags,
                custom,
                kind,
                codec: text(&s["codec_name"]),
                title: tag(s, "title"),
                handler: tag(s, "handler_name"),
                language: if language == "und" {
                    String::new()
                } else {
                    language
                },
            })
        })
        .collect();
    let seconds = |v: &serde_json::Value| {
        v.as_str()
            .and_then(|v| v.parse::<f64>().ok())
            .unwrap_or(0.0)
    };
    let origin = seconds(&found["format"]["start_time"]);
    let chapters = found["chapters"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|c| Chapter {
            start: (seconds(&c["start_time"]) - origin).max(0.0),
            end: (seconds(&c["end_time"]) - origin).max(0.0),
            title: tag(c, "title"),
        })
        .collect();
    Tags {
        mp4,
        file,
        tracks,
        cover,
        chapters,
    }
}

/// The tags of `path`.
pub async fn read(path: &Path) -> Result<Tags, String> {
    let mut probe = crate::ffmpeg::ffprobe_command();
    probe
        .args(["-v", "error", "-of", "json", "-show_entries"])
        .arg(
            "format=format_name,start_time:format_tags:stream=codec_type,codec_name:stream_tags\
             :stream_disposition:chapter=start_time,end_time:chapter_tags",
        )
        .arg(path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let out = crate::suspend::helper_output(&mut probe)
        .await
        .map_err(|e| format!("could not read the tags: {e}"))?;
    if !out.status.success() {
        return Err("could not read the tags".into());
    }
    Ok(parse(&out.stdout))
}

fn same_language(a: &str, b: &str) -> bool {
    a == b
        || LANGUAGE_PAIRS
            .iter()
            .any(|&(x, y)| (a, b) == (x, y) || (a, b) == (y, x))
}

/// The moment an ISO 8601 time names, to the second, as MP4 holds it: seconds
/// on a scale of its own, good for comparing two of them.
fn instant(time: &str) -> Option<i64> {
    let number = |from: usize, to: usize| time.get(from..to)?.parse::<i64>().ok();
    let (year, month, day) = (number(0, 4)?, number(5, 7)?, number(8, 10)?);
    let seconds = number(11, 13)? * 3600 + number(14, 16)? * 60 + number(17, 19)?;
    // What follows: a fraction, then "Z" or the offset from UTC.
    let zone = time
        .get(19..)?
        .trim_start_matches(|c: char| c == '.' || c.is_ascii_digit());
    let offset = match zone.split_at_checked(1)? {
        ("Z", "") => 0,
        (sign @ ("+" | "-"), digits) => {
            let digits = digits.replace(':', "");
            let both: i64 = digits.parse().ok().filter(|_| digits.len() == 4)?;
            let offset = (both / 100) * 3600 + (both % 100) * 60;
            if sign == "+" {
                offset
            } else {
                -offset
            }
        }
        _ => return None,
    };
    // Days since a fixed date, in the Gregorian calendar.
    let (year, month) = if month > 2 {
        (year, month - 3)
    } else {
        (year - 1, month + 9)
    };
    let days = 365 * year + year / 4 - year / 100 + year / 400 + (153 * month + 2) / 5 + day;
    Some(days * 86_400 + seconds - offset)
}

/// Latitude, longitude and altitude (0 if not given) of an ISO 6709 point.
fn point(location: &str) -> Option<[f64; 3]> {
    let text = location.trim().trim_end_matches('/');
    let starts: Vec<usize> = text.match_indices(['+', '-']).map(|(i, _)| i).collect();
    if starts.first() != Some(&0) || !(2..=3).contains(&starts.len()) {
        return None;
    }
    let mut point = [0.0; 3];
    for (n, &start) in starts.iter().enumerate() {
        let end = starts.get(n + 1).copied().unwrap_or(text.len());
        point[n] = text[start..end].parse().ok()?;
    }
    Some(point)
}

/// Whether `has` says what `had` did, though a muxer may write it another way.
fn same_value(key: &str, had: &str, has: &str) -> bool {
    let (had, has) = (had.trim(), has.trim());
    if had == has {
        return true;
    }
    match key.to_ascii_lowercase().as_str() {
        RECORDED => instant(had).is_some_and(|t| instant(has) == Some(t)),
        // movenc holds these in 16.16 fixed point.
        "location" | "location-eng" => point(had)
            .zip(point(has))
            .is_some_and(|(a, b)| a.iter().zip(b).all(|(a, b)| (a - b).abs() < 0.001)),
        "track" | "disc" | "season_number" | "episode_sort" => {
            let numbers = |v: &str| {
                v.split('/')
                    .map(|n| n.trim().parse::<u32>().ok())
                    .collect::<Option<Vec<_>>>()
            };
            numbers(had).is_some_and(|n| numbers(has) == Some(n))
        }
        _ => false,
    }
}

/// `Err` names the first tag, track name or language of `source` that `output`
/// does not have.
pub fn survive(source: &Tags, output: &Tags) -> Result<(), String> {
    for (key, value) in &source.file {
        if !source.mp4 && key.eq_ignore_ascii_case(RECORDED) {
            continue;
        }
        // Matroska writes a key's spaces as underscores.
        let name = key.replace(' ', "_");
        let kept = output.file.iter().any(|(k, v)| {
            k.replace(' ', "_").eq_ignore_ascii_case(&name) && same_value(key, value, v)
        });
        if !kept {
            return Err(format!("the output loses the {key} tag"));
        }
    }
    for (kind, word) in [('v', "video"), ('a', "audio"), ('s', "subtitle")] {
        let pairs = source.of(kind).zip(output.of(kind));
        for (n, (had, has)) in pairs.enumerate() {
            let name = had.name(source.mp4).trim();
            if !name.is_empty() && has.title.trim() != name && has.handler.trim() != name {
                return Err(format!(
                    "the output loses the name of {word} track {}",
                    n + 1
                ));
            }
            if !had.language.is_empty() && !same_language(&had.code(), &has.code()) {
                return Err(format!(
                    "the output loses the language of {word} track {}",
                    n + 1
                ));
            }
            if let Some(flag) = had.flags.iter().find(|f| !has.flags.contains(f)) {
                return Err(format!(
                    "the output loses the {} flag of {word} track {}",
                    flag.replace('_', " "),
                    n + 1
                ));
            }
            let lost = had.custom.iter().find(|(key, value)| {
                !has.custom
                    .iter()
                    .any(|(k, v)| k.eq_ignore_ascii_case(key) && v == value)
            });
            if let Some((key, _)) = lost {
                return Err(format!(
                    "the output loses the {key} tag of {word} track {}",
                    n + 1
                ));
            }
        }
    }
    let mut shown = output.chapters.as_slice();
    // The blank chapter `chapters::fill_start` puts ahead of a late first one.
    let late = source
        .chapters
        .first()
        .is_some_and(|c| c.start > CHAPTER_TOLERANCE_SECS);
    if output.mp4 && late && shown.len() == source.chapters.len() + 1 {
        if let Some((blank, rest)) = shown.split_first() {
            if blank.title.is_empty() && blank.start <= CHAPTER_TOLERANCE_SECS {
                shown = rest;
            }
        }
    }
    let (had, has) = (source.chapters.len(), shown.len());
    if has < had {
        return Err(format!("the output has {has} of {had} chapters"));
    }
    for (n, (had, has)) in source.chapters.iter().zip(shown).enumerate() {
        if (had.start - has.start).abs() > CHAPTER_TOLERANCE_SECS {
            return Err(format!(
                "the output moves the start of chapter {} from {:.1}s to {:.1}s",
                n + 1,
                had.start,
                has.start
            ));
        }
        if !had.title.trim().is_empty() && had.title.trim() != has.title.trim() {
            return Err(format!("the output loses the title of chapter {}", n + 1));
        }
    }
    Ok(())
}

impl Tags {
    /// What is still asked of an output once `accepted` is given up.
    pub(crate) fn accepting(&self, accepted: &crate::losses::Losses) -> Tags {
        use crate::losses::Loss;
        let mut tags = self.clone();
        if accepted.contains(&Loss::PictureSubtitles) {
            tags.tracks
                .retain(|t| !crate::completeness::BITMAP_SUBTITLES.contains(&t.codec.as_str()));
        }
        if accepted.contains(&Loss::ForcedMarks) {
            for track in &mut tags.tracks {
                track.flags.retain(|f| *f != "forced");
            }
        }
        if accepted.contains(&Loss::Chapters) {
            tags.chapters.clear();
        }
        if accepted.contains(&Loss::Tags) {
            tags.file.clear();
            for track in &mut tags.tracks {
                track.title.clear();
                track.handler.clear();
                track.language.clear();
                track.flags.retain(|f| *f == "forced");
                track.custom.clear();
            }
        }
        tags
    }
}

/// Arguments that keep, in what ffmpeg writes from a file with `tags`, what it
/// would otherwise drop. They go ahead of the output's name.
pub fn carry_args(tags: &Tags, to_mp4: bool) -> Vec<String> {
    let mut args = Vec::new();
    if let Some(time) = tags.recorded() {
        args.extend(["-metadata".into(), format!("{RECORDED}={time}")]);
    }
    if !to_mp4 {
        return args;
    }
    // MP4 holds a track's name as its handler name.
    for kind in ['v', 'a', 's'] {
        // Picture subtitles are left out of MP4.
        let tracks = tags
            .of(kind)
            .filter(|t| !crate::completeness::BITMAP_SUBTITLES.contains(&t.codec.as_str()));
        for (n, track) in tracks.enumerate() {
            let name = track.name(tags.mp4);
            if !name.is_empty() {
                args.push(format!("-metadata:s:{kind}:{n}"));
                args.push(format!("handler_name={name}"));
            }
            // ffmpeg writes no language at all for a code of two letters.
            if track.code() != track.language {
                args.push(format!("-metadata:s:{kind}:{n}"));
                args.push(format!("language={}", track.code()));
            }
        }
    }
    // Unpatched ffmpeg writes other tags to MP4 only as "mdta" keys, and then
    // writes no cover and none of the atoms players read. So only where there
    // are neither; otherwise the completeness check names the tag it misses.
    // HISTV's own ffmpeg (tools/ffmpeg/patches/, from n8.1.4) also writes them
    // beside both, as "----" atoms, with no argument here.
    let (standard, custom): (Vec<&str>, Vec<&str>) = tags
        .file
        .iter()
        .map(|(key, _)| key.as_str())
        .filter(|key| !key.eq_ignore_ascii_case(RECORDED))
        .partition(|key| MP4_TAGS.iter().any(|s| key.eq_ignore_ascii_case(s)));
    if !custom.is_empty() && standard.is_empty() && !tags.cover {
        args.extend(["-movflags", "+faststart+use_metadata_tags"].map(String::from));
    }
    args
}

/// `2026-01-31T10:20:30.000000Z` as MP4Box's `-time` takes it.
pub fn mp4box_time(time: &str) -> Option<String> {
    let (date, clock) = time.split_once('T')?;
    let mut date = date.split('-');
    let (year, month, day) = (date.next()?, date.next()?, date.next()?);
    let clock = clock.get(..8)?;
    Some(format!("{day}/{month}/{year}-{clock}"))
}

/// ffmpeg's names for file tags, beside those of MP4Box's `-itags`. It reads a
/// name it does not know as more of the value before.
const MP4BOX_NAMES: [(&str, &str); 19] = [
    ("title", "title"),
    ("artist", "artist"),
    ("album_artist", "album_artist"),
    ("album", "album"),
    ("comment", "comment"),
    ("composer", "composer"),
    ("genre", "genre"),
    ("copyright", "copyright"),
    ("lyrics", "lyrics"),
    ("show", "show"),
    ("episode_id", "episode_id"),
    ("network", "network"),
    ("compilation", "compilation"),
    ("date", "created"),
    ("grouping", "group"),
    ("description", "sdesc"),
    ("synopsis", "ldesc"),
    ("season_number", "season"),
    ("episode_sort", "episode"),
];

/// The same, for the two that are numbers out of a total.
const MP4BOX_NUMBERS: [(&str, &str); 2] = [("track", "tracknum"), ("disc", "disk")];

/// The file tags of `tags` that MP4Box can write, as its `-itags` file.
pub fn mp4box_tags(tags: &Tags) -> String {
    tags.file
        .iter()
        .filter_map(|(key, value)| {
            let (_, name) = MP4BOX_NAMES
                .iter()
                .chain(&MP4BOX_NUMBERS)
                .find(|(ours, _)| key.eq_ignore_ascii_case(ours))?;
            let value = match (*name, value.as_str()) {
                ("compilation", "1") => "yes",
                ("compilation", "0") => "no",
                ("compilation", _) => return None,
                ("season" | "episode", v) if v.parse::<u32>().is_err() => return None,
                _ => value,
            };
            Some(format!("{name}={}\n", value.replace(['\r', '\n'], " ")))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(json: &str) -> Tags {
        parse(json.as_bytes())
    }

    /// Muxers write their own tags, which an output need not repeat.
    #[test]
    fn generated_tags_are_not_compared() {
        let source = tags(
            r#"{"format":{"format_name":"matroska,webm","tags":{"ENCODER":"x",
            "creation_time":"2026-01-01","_STATISTICS_WRITING_APP":"mkvmerge",
            "com.android.version":"14"}},
            "streams":[{"codec_type":"audio","tags":{"language":"fre","BPS-eng":"9",
            "handler_name":"SoundHandler"}}]}"#,
        );
        let output = tags(
            r#"{"format":{"format_name":"mov,mp4,m4a"},
            "streams":[{"codec_type":"audio","tags":{"language":"fra"}}]}"#,
        );
        assert_eq!(survive(&source, &output), Ok(()));
    }

    #[test]
    fn a_camera_file_keeps_its_recording_time() {
        let source = tags(
            r#"{"format":{"format_name":"mov,mp4,m4a","tags":{"creation_time":"2026-01-01"}}}"#,
        );
        assert!(survive(&source, &Tags::default()).is_err());
    }

    /// What a muxer writes another way is the same tag.
    #[test]
    fn a_rewritten_value_is_not_a_lost_one() {
        let source = tags(
            r#"{"format":{"format_name":"mov,mp4,m4a","tags":{
            "creation_time":"2020-05-05T10:00:00Z","track":"03/10","disc":"01",
            "location":"+51.5074-000.1278+012.345/","My Key":"v ","title":"Film "}},
            "streams":[{"codec_type":"audio","tags":{"title":"Surround "}}],
            "chapters":[{"tags":{"title":"One "}}]}"#,
        );
        let output = tags(
            r#"{"format":{"format_name":"matroska,webm","tags":{
            "creation_time":"2020-05-05T10:00:00.000000Z","track":"3/10","disc":"1",
            "location":"+51.5074-000.1278+12.344986/","MY_KEY":"v","title":"Film"}},
            "streams":[{"codec_type":"audio","tags":{"handler_name":"Surround"}}],
            "chapters":[{"tags":{"title":"One"}}]}"#,
        );
        assert_eq!(survive(&source, &output), Ok(()));
        // An offset from UTC, across a leap day.
        assert_eq!(
            instant("2024-02-29T23:30:00-01:00"),
            instant("2024-03-01T00:30:00.000000Z")
        );
        assert_eq!(
            instant("2024-03-01T05:30:00+0530"),
            instant("2024-03-01T00:00:00Z")
        );
    }

    #[test]
    fn a_changed_value_is_a_lost_one() {
        let of = |key: &str, value: &str| {
            tags(&format!(
                r#"{{"format":{{"format_name":"mov,mp4,m4a","tags":{{"{key}":"{value}"}}}}}}"#
            ))
        };
        for (key, had, has) in [
            (
                "creation_time",
                "2020-05-05T10:00:00Z",
                "2020-05-05T11:00:00Z",
            ),
            (
                "creation_time",
                "2020-03-01T00:00:00Z",
                "2020-02-28T00:00:00Z",
            ),
            ("location", "+51.5074-000.1278/", "+51.5074+000.1278/"),
            (
                "location",
                "+51.5074-000.1278+012.345/",
                "+51.5074-000.1278/",
            ),
            ("track", "3/10", "3"),
            ("compilation", "true", "0"),
        ] {
            assert!(
                survive(&of(key, had), &of(key, has)).is_err(),
                "{key} {had}"
            );
        }
    }

    #[test]
    fn an_output_without_every_chapter_is_refused() {
        let two = tags(r#"{"chapters":[{"id":0},{"id":1}]}"#);
        let one = tags(r#"{"chapters":[{"id":0}]}"#);
        assert_eq!(
            survive(&two, &one),
            Err("the output has 1 of 2 chapters".to_string())
        );
        assert_eq!(survive(&one, &two), Ok(()));
    }

    #[test]
    fn a_moved_chapter_start_is_refused_and_a_blank_one_ahead_allowed() {
        let of = |mp4: bool, chapters: &[(f64, &str)]| Tags {
            mp4,
            chapters: chapters
                .iter()
                .map(|&(start, title)| Chapter {
                    start,
                    end: start + 1.0,
                    title: title.into(),
                })
                .collect(),
            ..Tags::default()
        };
        let source = of(false, &[(2.0, "One"), (4.0, "Two")]);
        let moved = of(true, &[(0.0, "One"), (4.0, "Two")]);
        assert_eq!(
            survive(&source, &moved),
            Err("the output moves the start of chapter 1 from 2.0s to 0.0s".to_string())
        );
        let filled = of(true, &[(0.0, ""), (2.0, "One"), (4.0, "Two")]);
        assert_eq!(survive(&source, &filled), Ok(()));
        let interior = of(true, &[(0.0, ""), (2.0, "One"), (5.0, "Two")]);
        assert!(survive(&source, &interior).is_err());
        // Sound that starts just ahead of the picture shifts every time.
        assert_eq!(
            survive(&source, &of(false, &[(2.023, "One"), (4.023, "Two")])),
            Ok(())
        );
    }

    /// MP4Box writes 0 for a number it cannot read.
    #[test]
    fn mp4box_is_given_no_value_it_would_change() {
        let source = tags(
            r#"{"format":{"format_name":"matroska","tags":{"season_number":"S01",
            "episode_sort":"5","compilation":"true"}}}"#,
        );
        assert_eq!(mp4box_tags(&source), "episode=5\n");
    }

    #[test]
    fn a_padded_season_or_episode_number_is_not_lost() {
        let of = |season: &str, episode: &str| {
            tags(&format!(
                r#"{{"format":{{"tags":{{"season_number":"{season}","episode_sort":"{episode}"}}}}}}"#
            ))
        };
        assert_eq!(survive(&of("01", "05"), &of("1", "5")), Ok(()));
        assert!(survive(&of("01", "05"), &of("1", "6")).is_err());
    }

    /// MP4Box writes all four bytes, but ffprobe without HISTV's patches reads
    /// the last one only.
    #[test]
    fn mp4box_is_given_whole_seasons_and_episodes() {
        let source = tags(r#"{"format":{"tags":{"season_number":"2020","episode_sort":"256"}}}"#);
        assert_eq!(mp4box_tags(&source), "season=2020\nepisode=256\n");
    }

    #[test]
    fn accepting_tag_loss_still_asks_for_the_forced_mark() {
        let had = parse(
            br#"{"streams":[{"codec_type":"subtitle","codec_name":"subrip",
                "disposition":{"forced":1,"default":1}}]}"#,
        );
        let wanted = had.accepting(&crate::losses::Losses::from([crate::losses::Loss::Tags]));
        assert_eq!(wanted.tracks[0].flags, ["forced"]);
    }
}
