//! HDR static metadata: the mastering display and content light levels a screen
//! adjusts to. ffmpeg 6.1 and 4.4 drop them from most re-encodes unless the
//! encoder is told them again.

use std::path::Path;
use std::time::Duration;

use crate::completeness::within_unpaused;
use crate::events::BatchControl;
use crate::suspend::helper_output;

/// How long reading the first picture may take.
const LIMIT: Duration = Duration::from_secs(60);

/// The keys of the mastering display: green, blue, red and white point, then
/// the brightest and darkest light.
const MASTERING: [&str; 10] = [
    "green_x",
    "green_y",
    "blue_x",
    "blue_y",
    "red_x",
    "red_y",
    "white_point_x",
    "white_point_y",
    "max_luminance",
    "min_luminance",
];

#[derive(Clone, Debug, Default, PartialEq)]
pub struct HdrStatic {
    /// Chromaticities as CIE 1931 coordinates, luminance in nits.
    pub mastering: Option<[f64; 10]>,
    /// Maximum content and frame-average light levels, in nits.
    pub light: Option<(u64, u64)>,
}

impl HdrStatic {
    pub fn is_empty(&self) -> bool {
        self.mastering.is_none() && self.light.is_none()
    }

    /// Whether `output` carries all of this, allowing for the rounding of
    /// each codec's fixed-point form.
    pub fn kept_in(&self, output: &HdrStatic) -> bool {
        let mastering = self.mastering.is_none_or(|had| {
            output.mastering.is_some_and(|has| {
                had.iter().zip(has).enumerate().all(|(n, (had, has))| {
                    let slack = match n {
                        0..8 => 0.001,
                        _ => (had * 0.02).max(0.001),
                    };
                    (had - has).abs() <= slack
                })
            })
        });
        mastering && self.light.is_none_or(|had| output.light == Some(had))
    }

    /// The options that give `encoder` these values. Empty for an encoder that
    /// takes none, which may still copy them from the source itself.
    pub fn encoder_args(&self, encoder: &str) -> Vec<String> {
        if self.is_empty() {
            return Vec::new();
        }
        let (option, value) = match encoder {
            "libx265" => ("-x265-params", self.x26x("master-display", "max-cll")),
            "libx264" => ("-x264-params", self.x26x("mastering-display", "cll")),
            "libsvtav1" => ("-svtav1-params", self.svtav1()),
            _ => return Vec::new(),
        };
        vec![option.into(), value]
    }

    /// x265 and x264 count chromaticity in 1/50000 and luminance in 1/10000.
    fn x26x(&self, mastering: &str, light: &str) -> String {
        let mut parts = Vec::new();
        if let Some(m) = self.mastering {
            let xy = |n: usize| (m[n] * 50_000.0).round() as u64;
            let lum = |n: usize| (m[n] * 10_000.0).round() as u64;
            parts.push(format!(
                "{mastering}=G({},{})B({},{})R({},{})WP({},{})L({},{})",
                xy(0),
                xy(1),
                xy(2),
                xy(3),
                xy(4),
                xy(5),
                xy(6),
                xy(7),
                lum(8),
                lum(9)
            ));
        }
        if let Some((max, average)) = self.light {
            parts.push(format!("{light}={max},{average}"));
        }
        parts.join(":")
    }

    fn svtav1(&self) -> String {
        let mut parts = Vec::new();
        if let Some(m) = self.mastering {
            parts.push(format!(
                "mastering-display=G({},{})B({},{})R({},{})WP({},{})L({},{})",
                m[0], m[1], m[2], m[3], m[4], m[5], m[6], m[7], m[8], m[9]
            ));
        }
        if let Some((max, average)) = self.light {
            parts.push(format!("content-light={max},{average}"));
        }
        parts.join(":")
    }
}

/// ffprobe's "34000/50000".
fn ratio(value: &serde_json::Value) -> Option<f64> {
    let (top, bottom) = value.as_str()?.split_once('/')?;
    let (top, bottom): (f64, f64) = (top.parse().ok()?, bottom.parse().ok()?);
    (bottom > 0.0).then(|| top / bottom)
}

/// From ffprobe's JSON of the first picture and its stream. A picture states
/// its own; a container can state them for a stream that does not.
fn parse(json: &serde_json::Value) -> HdrStatic {
    let mut found = HdrStatic::default();
    let lists = [&json["frames"][0], &json["streams"][0]];
    let entries = lists
        .iter()
        .filter_map(|holder| holder["side_data_list"].as_array())
        .flatten();
    for data in entries {
        match data["side_data_type"].as_str() {
            Some("Mastering display metadata") if found.mastering.is_none() => {
                let values: Vec<f64> = MASTERING
                    .iter()
                    .filter_map(|key| ratio(&data[*key]))
                    .collect();
                found.mastering = values.try_into().ok();
            }
            Some("Content light level metadata") if found.light.is_none() => {
                let level = |key: &str| data[key].as_u64().unwrap_or(0);
                let levels = (level("max_content"), level("max_average"));
                // Zeros state nothing.
                found.light = (levels != (0, 0)).then_some(levels);
            }
            _ => {}
        }
    }
    found
}

/// The static metadata of `path`'s video. `Err` when it cannot be read, or a
/// cancel stopped the reading.
pub async fn read(path: &Path, control: &dyn BatchControl) -> Result<HdrStatic, String> {
    let mut cmd = crate::ffmpeg::ffprobe_command();
    cmd.args(["-v", "error", "-select_streams", "V:0"])
        .args(["-read_intervals", "%+#1"])
        // Not -show_entries: ffprobe 4.4 has no frame_side_data section.
        .args(["-show_streams", "-show_frames", "-of", "json"])
        .arg(path)
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null());
    let run = within_unpaused(LIMIT, control, helper_output(&mut cmd));
    let out = crate::suspend::scope(control, run)
        .await
        .and_then(Result::ok)
        .filter(|out| out.status.success())
        .ok_or_else(|| format!("could not read the first picture of {}", path.display()))?;
    serde_json::from_slice(&out.stdout)
        .map(|json| parse(&json))
        .map_err(|e| format!("could not read ffprobe's answer: {e}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> HdrStatic {
        parse(&serde_json::json!({ "frames": [{ "side_data_list": [
            {
                "side_data_type": "Mastering display metadata",
                "red_x": "34000/50000", "red_y": "16000/50000",
                "green_x": "13250/50000", "green_y": "34500/50000",
                "blue_x": "7500/50000", "blue_y": "3000/50000",
                "white_point_x": "15635/50000", "white_point_y": "16450/50000",
                "min_luminance": "1/10000", "max_luminance": "10000000/10000"
            },
            { "side_data_type": "Content light level metadata",
              "max_content": 1000, "max_average": 400 }
        ] }] }))
    }

    #[test]
    fn x265_is_given_the_values_in_its_own_units() {
        assert_eq!(
            sample().encoder_args("libx265")[1],
            "master-display=G(13250,34500)B(7500,3000)R(34000,16000)WP(15635,16450)\
             L(10000000,1):max-cll=1000,400"
        );
        assert!(sample().encoder_args("hevc_vaapi").is_empty());
        assert!(HdrStatic::default().encoder_args("libx265").is_empty());
    }

    #[test]
    fn only_an_output_with_the_same_values_keeps_them() {
        let had = sample();
        assert!(had.kept_in(&had));
        assert!(!had.kept_in(&HdrStatic::default()));
        let dimmer = HdrStatic {
            light: Some((600, 400)),
            ..had.clone()
        };
        assert!(!had.kept_in(&dimmer));
        let mut narrower = had.clone();
        narrower.mastering.as_mut().unwrap()[0] += 0.01;
        assert!(!had.kept_in(&narrower));
        assert!(HdrStatic::default().kept_in(&had));
    }
}
