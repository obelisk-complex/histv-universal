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
    /// Whether the picture starts after time zero.
    pub late_picture: bool,
    /// Whether the file opens with picture or subtitle packets marked not to
    /// be shown, as a cut MP4 does. Sound's priming packets are marked too.
    pub hidden_start: bool,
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
    let late_picture = found["streams"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|s| s["codec_type"] == "video" && s["disposition"]["attached_pic"] != 1)
        .is_some_and(|s| seconds(&s["start_time"]) > 0.05);
    let hidden_start = found["packets"]
        .as_array()
        .into_iter()
        .flatten()
        .filter(|p| p["codec_type"] != "audio")
        .any(|p| p["flags"].as_str().is_some_and(|f| f.contains('D')));
    Tags {
        hidden_start,
        late_picture,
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
            "format=format_name,start_time:format_tags:stream=codec_type,codec_name,start_time:stream_tags\
             :stream_disposition:chapter=start_time,end_time:chapter_tags\
             :packet=codec_type,flags",
        )
        // Hidden packets are timed before zero, so they are among the first.
        .args(["-read_intervals", "%+#200"])
        .args(crate::late_tracks::input_args(path))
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

/// `Err` names the first forced mark of `source` that `output` does not have.
/// Other tags, names, languages and chapters may be left behind.
pub fn survive(source: &Tags, output: &Tags) -> Result<(), String> {
    let pairs = source.of('s').zip(output.of('s'));
    for (n, (had, has)) in pairs.enumerate() {
        if had.flags.contains(&"forced") && !has.flags.contains(&"forced") {
            return Err(format!(
                "the output loses the forced flag of subtitle track {}",
                n + 1
            ));
        }
    }
    Ok(())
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

    /// MP4Box writes 0 for a number it cannot read.
    #[test]
    fn mp4box_is_given_no_value_it_would_change() {
        let source = tags(
            r#"{"format":{"format_name":"matroska","tags":{"season_number":"S01",
            "episode_sort":"5","compilation":"true"}}}"#,
        );
        assert_eq!(mp4box_tags(&source), "episode=5\n");
    }

    /// MP4Box writes all four bytes, but ffprobe reads the last one only.
    #[test]
    fn mp4box_is_given_whole_seasons_and_episodes() {
        let source = tags(r#"{"format":{"tags":{"season_number":"2020","episode_sort":"256"}}}"#);
        assert_eq!(mp4box_tags(&source), "season=2020\nepisode=256\n");
    }

    #[test]
    fn a_lost_forced_mark_keeps_the_original_and_lost_names_do_not() {
        let had = parse(
            br#"{"format":{"tags":{"title":"Film"}},
                "streams":[{"codec_type":"subtitle","codec_name":"subrip",
                "tags":{"title":"Signs","language":"eng"},
                "disposition":{"forced":1,"default":1}}]}"#,
        );
        let with = |forced: u8| {
            let json = format!(
                r#"{{"streams":[{{"codec_type":"subtitle","disposition":{{"forced":{forced}}}}}]}}"#
            );
            parse(json.as_bytes())
        };
        assert_eq!(survive(&had, &with(1)), Ok(()));
        let why = survive(&had, &with(0)).unwrap_err();
        assert!(why.contains("forced flag"), "{why}");
    }

    #[test]
    fn tags_and_chapters_left_behind_do_not_keep_the_original() {
        let had = tags(
            r#"{"format":{"format_name":"mov,mp4,m4a","tags":{
            "creation_time":"2026-01-01","title":"Film","My Key":"v"}},
            "streams":[{"codec_type":"audio","tags":{"title":"Surround","language":"fre"},
            "disposition":{"comment":1}}],
            "chapters":[{"id":0,"tags":{"title":"One"}},{"id":1}]}"#,
        );
        assert_eq!(survive(&had, &Tags::default()), Ok(()));
        let bare = tags(r#"{"streams":[{"codec_type":"audio"}]}"#);
        assert_eq!(survive(&had, &bare), Ok(()));
    }

    /// MP4Box writes none on a video or sound track.
    #[test]
    fn a_forced_flag_counts_on_subtitle_tracks_only() {
        let track = |kind: &str, forced: u8| {
            tags(&format!(
                r#"{{"streams":[{{"codec_type":"{kind}","disposition":{{"forced":{forced}}}}}]}}"#
            ))
        };
        for kind in ["video", "audio"] {
            assert_eq!(survive(&track(kind, 1), &track(kind, 0)), Ok(()), "{kind}");
        }
        assert_eq!(
            survive(&track("subtitle", 1), &track("subtitle", 0)),
            Err("the output loses the forced flag of subtitle track 1".into())
        );
    }
}
