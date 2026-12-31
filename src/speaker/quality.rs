//! Quality of the stream a speaker plays, for the admin page: codec, bitrate, sample rate.
//!
//! What is known differs per source: a UPnP stream's full resource, a Qobuz format id (Naim),
//! only a "hi-res" label (Qobuz on a KEF), or the bitrate TuneIn lists for a station.

use serde::Serialize;
use serde_json::Value;

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum QualityTier {
    Lossy,
    Lossless,
    HiRes,
}

/// Zero or empty fields are unknown.
#[derive(Clone, Debug, PartialEq)]
pub struct StreamQuality {
    pub tier: QualityTier,
    pub codec: String,
    pub bitrate_kbps: u32,
    pub sample_rate_hz: u32,
    pub bits: u32,
    /// The sample rate is the format's highest, not the one of this track.
    pub up_to: bool,
}

/// [`StreamQuality`] in words: `label` "Hi-Res FLAC", `detail` "24-bit, up to 96 kHz",
/// `level` 1 (compressed) to 3 (hi-res).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct QualityText {
    pub label: String,
    pub detail: String,
    pub level: u8,
}

/// Short codec name from a speaker's codec text or a content type; `None` if not recognised.
fn codec_name(text: &str) -> Option<&'static str> {
    let text = text.to_ascii_lowercase();
    const NAMES: [(&str, &str); 14] = [
        ("flac", "FLAC"),
        ("alac", "ALAC"),
        ("mp3", "MP3"),
        ("layer 3", "MP3"),
        ("audio/mpeg", "MP3"),
        ("aac", "AAC"),
        ("adts", "AAC"),
        ("mp4a", "AAC"),
        ("opus", "Opus"),
        ("vorbis", "Vorbis"),
        ("wav", "WAV"),
        ("pcm", "PCM"),
        ("aiff", "AIFF"),
        ("wma", "WMA"),
    ];
    NAMES
        .iter()
        .find(|(key, _)| text.contains(key))
        .map(|&(_, name)| name)
}

fn is_lossless(codec: &str) -> bool {
    matches!(codec, "FLAC" | "ALAC" | "WAV" | "PCM" | "AIFF")
}

impl StreamQuality {
    /// From a codec text or content type and the numbers known with it; `None` when the codec
    /// is not recognised.
    pub fn from_codec(
        codec: &str,
        bitrate_kbps: u32,
        sample_rate_hz: u32,
        bits: u32,
    ) -> Option<Self> {
        let codec = codec_name(codec)?;
        let tier = match is_lossless(codec) {
            false => QualityTier::Lossy,
            true if bits > 16 || sample_rate_hz > 48_000 => QualityTier::HiRes,
            true => QualityTier::Lossless,
        };
        Some(Self {
            tier,
            codec: codec.to_string(),
            bitrate_kbps,
            sample_rate_hz,
            bits,
            up_to: false,
        })
    }

    /// A Qobuz stream from its format id: 5 MP3 320, 6 CD, 7 24-bit up to 96 kHz, 27 24-bit up
    /// to 192 kHz.
    fn from_qobuz_format(format: u32) -> Option<Self> {
        let (codec, kbps, rate, bits) = match format {
            5 => ("mp3", 320, 0, 0),
            6 => ("flac", 0, 44_100, 16),
            7 => ("flac", 0, 96_000, 24),
            27 => ("flac", 0, 192_000, 24),
            _ => return None,
        };
        let mut quality = Self::from_codec(codec, kbps, rate, bits)?;
        quality.up_to = quality.tier == QualityTier::HiRes;
        Some(quality)
    }

    /// From StreamUnlimited player data: the active resource (UPnP), the Qobuz format in a
    /// Naim's `contentStateChangePath`, or the best of a KEF's `quality` labels.
    pub fn from_player_data(player_data: &Value) -> Option<Self> {
        Self::from_resource(player_data)
            .or_else(|| Self::from_qobuz_format(qobuz_format(player_data)?))
            .or_else(|| Self::from_labels(player_data))
    }

    fn from_resource(player_data: &Value) -> Option<Self> {
        let resource = player_data.pointer("/trackRoles/mediaData/activeResource")?;
        let number = |key: &str| {
            resource
                .get(key)
                .and_then(Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .filter(|n| *n > 0)
        };
        let text = |key: &str| resource.get(key).and_then(Value::as_str);
        let codec = [text("codec"), text("mimeType")]
            .into_iter()
            .flatten()
            .find(|c| codec_name(c).is_some())?;
        let bitrate = number("nominalBitRate").or_else(|| number("bitRate"));
        Self::from_codec(
            codec,
            bitrate.map_or(0, |bps| bps.saturating_add(500) / 1000),
            number("sampleFrequency").unwrap_or(0),
            number("bitsPerSample").unwrap_or(0),
        )
    }

    fn from_labels(player_data: &Value) -> Option<Self> {
        let labels = player_data.pointer("/trackRoles/quality")?.as_array()?;
        let has = |label: &str| labels.iter().any(|l| l.as_str() == Some(label));
        let tier = if has("hires") {
            QualityTier::HiRes
        } else if has("lossless") {
            QualityTier::Lossless
        } else {
            return None;
        };
        Some(Self {
            tier,
            codec: String::new(),
            bitrate_kbps: 0,
            sample_rate_hz: 0,
            bits: 0,
            up_to: false,
        })
    }

    pub fn text(&self) -> QualityText {
        let label = match (self.tier, self.codec.as_str()) {
            (QualityTier::HiRes, "") => "Hi-Res".to_string(),
            (QualityTier::HiRes, codec) => format!("Hi-Res {codec}"),
            (QualityTier::Lossless, "") => "Lossless".to_string(),
            (_, codec) => codec.to_string(),
        };
        let mut detail = Vec::new();
        // A lossy stream has no bit depth and a lossless one no fixed bitrate.
        if self.tier == QualityTier::Lossy {
            if self.bitrate_kbps > 0 {
                detail.push(format!("{} kbps", self.bitrate_kbps));
            }
        } else if self.bits > 0 {
            detail.push(format!("{}-bit", self.bits));
        }
        if self.sample_rate_hz > 0 {
            let up_to = if self.up_to { "up to " } else { "" };
            let khz = f64::from(self.sample_rate_hz) / 1000.0;
            detail.push(format!("{up_to}{khz} kHz"));
        }
        QualityText {
            label,
            detail: detail.join(", "),
            level: self.tier as u8 + 1,
        }
    }
}

/// `format=<id>` in a Naim's Qobuz `contentStateChangePath`
/// (`qobuz:/stateChange?…?format=7?id=…`).
fn qobuz_format(player_data: &Value) -> Option<u32> {
    let path = player_data
        .pointer("/trackRoles/mediaData/metaData/contentStateChangePath")?
        .as_str()?;
    path.strip_prefix("qobuz:")?
        .split(['?', '&'])
        .find_map(|part| part.strip_prefix("format="))?
        .parse()
        .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn from_fixture(json: &str) -> Option<(String, String, u8)> {
        let body: Value = serde_json::from_str(json).unwrap();
        // `getData` answers an array; the UPnP captures are `{ "value": … }` or bare.
        let data = body.get(0).or_else(|| body.get("value")).unwrap_or(&body);
        StreamQuality::from_player_data(data).map(|q| {
            let text = q.text();
            (text.label, text.detail, text.level)
        })
    }

    macro_rules! fixture {
        ($name:literal) => {
            from_fixture(include_str!(concat!(
                "../../tests/fixtures/speakers/",
                $name
            )))
        };
    }

    #[test]
    fn upnp_streams_report_codec_bitrate_and_rate() {
        let mp3 = Some(("MP3".into(), "192 kbps, 44.1 kHz".into(), 1));
        assert_eq!(fixture!("ls60_player_data_upnp_playing.json"), mp3);
        assert_eq!(fixture!("muso_player_data_upnp_playing.json"), mp3);
    }

    #[test]
    fn qobuz_reports_a_format_on_naim_and_a_label_on_kef() {
        assert_eq!(
            fixture!("muso_player_data_qobuz_playlist_playing.json"),
            Some(("Hi-Res FLAC".into(), "24-bit, up to 96 kHz".into(), 3))
        );
        assert_eq!(
            fixture!("ls60_player_data_qobuz_playlist_playing.json"),
            Some(("Hi-Res".into(), String::new(), 3))
        );
    }

    #[test]
    fn speaker_radio_reports_nothing() {
        assert_eq!(
            fixture!("ls60_player_data_airable_radio_playing.json"),
            None
        );
        assert_eq!(fixture!("muso_player_data_vtuner_radio_playing.json"), None);
    }

    #[test]
    fn qobuz_formats() {
        let text = |id| StreamQuality::from_qobuz_format(id).map(|q| q.text());
        assert_eq!(text(5).unwrap().detail, "320 kbps");
        let cd = text(6).unwrap();
        assert_eq!(
            (cd.label.as_str(), cd.detail.as_str(), cd.level),
            ("FLAC", "16-bit, 44.1 kHz", 2)
        );
        assert_eq!(text(27).unwrap().detail, "24-bit, up to 192 kHz");
        assert_eq!(text(1), None);
    }

    #[test]
    fn odd_values_are_left_out() {
        let data =
            |resource: Value| json!({"trackRoles":{"mediaData":{"activeResource":resource}}});
        // No codec text, only a type; no numbers.
        let q = StreamQuality::from_player_data(&data(
            json!({"codec": "", "mimeType": "audio/x-flac", "bitRate": 0}),
        ));
        let text = q.unwrap().text();
        assert_eq!((text.label.as_str(), text.detail.as_str()), ("FLAC", ""));
        assert_eq!(StreamQuality::from_player_data(&data(json!({}))), None);
        let labels = json!({"trackRoles": {"quality": ["high", "lossless"]}});
        let q = StreamQuality::from_player_data(&labels).unwrap();
        assert_eq!(q.text().label, "Lossless");
        let labels = json!({"trackRoles": {"quality": ["high"]}});
        assert_eq!(StreamQuality::from_player_data(&labels), None);
    }
}
