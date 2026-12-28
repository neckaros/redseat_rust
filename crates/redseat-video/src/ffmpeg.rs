use serde::{Deserialize, Serialize};

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct FfprobeResult {
    pub streams: Vec<FfprobeStream>,
    pub format: FfprobeFormat,
}

impl FfprobeResult {
    pub fn number_of_video_frames(&self) -> Option<isize> {
        let video_stream = self
            .streams
            .iter()
            .find(|x| x.codec_type == CodecType::Video);
        if let Some(stream) = video_stream {
            stream.number_of_frames()
        } else {
            None
        }
    }

    /// The first video stream's size as shown, which is how FFmpeg decodes it: the coded
    /// sides swapped when the file turns the picture a quarter.
    pub fn size(&self) -> (Option<u32>, Option<u32>) {
        match self.video_stream() {
            Some(stream) if stream.rotation().rem_euclid(180) == 90 => {
                (stream.height, stream.width)
            }
            Some(stream) => (stream.width, stream.height),
            None => (None, None),
        }
    }

    /// The video stream FFmpeg converts when no stream is mapped: the largest picture, a
    /// stream marked default counting 5 million pixels more, a cover (attached picture)
    /// only without anything else; the first on a tie.
    pub fn converted_video_stream(&self) -> Option<&FfprobeStream> {
        let score = |stream: &FfprobeStream| -> u64 {
            let disposition = stream.disposition.clone().unwrap_or_default();
            if disposition.attached_pic != 0 {
                return 1;
            }
            let area = stream.width.unwrap_or(0) as u64 * stream.height.unwrap_or(0) as u64;
            area + if disposition.default != 0 {
                5_000_000
            } else {
                0
            }
        };
        self.streams
            .iter()
            .filter(|x| x.codec_type == CodecType::Video)
            .fold(None, |best: Option<&FfprobeStream>, stream| match best {
                Some(best) if score(best) >= score(stream) => Some(best),
                _ => Some(stream),
            })
    }

    pub fn video_stream(&self) -> Option<&FfprobeStream> {
        self.streams
            .iter()
            .find(|x| x.codec_type == CodecType::Video)
    }

    pub fn audio_stream(&self) -> Option<&FfprobeStream> {
        self.streams
            .iter()
            .find(|x| x.codec_type == CodecType::Audio)
    }

    pub fn duration(&self) -> Option<f64> {
        let ivalue = self.format.duration.parse::<f64>().ok();
        ivalue
    }

    /// How long `stream` lasts, in seconds: the file's length when it says none, or a
    /// longer one (the sound may go on after the picture).
    pub fn stream_duration(&self, stream: &FfprobeStream) -> Option<f64> {
        let file = self.duration();
        match (stream.duration().filter(|d| *d > 0.0), file) {
            (Some(stream), Some(file)) => Some(stream.min(file)),
            (stream, file) => stream.or(file),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct FfprobeStream {
    pub index: isize,
    pub codec_name: Option<String>,
    pub codec_type: CodecType,

    pub width: Option<u32>,
    pub height: Option<u32>,
    pub color_space: Option<String>,
    pub bit_rate: Option<String>,
    pub nb_frames: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration: Option<String>,
    pub tags: Option<StreamTags>,
    pub r_frame_rate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub disposition: Option<StreamDisposition>,
    /// Read as any JSON: an odd value must not make the probe fail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub side_data_list: Option<serde_json::Value>,
}

/// What ffprobe says a stream is for (1 or 0).
#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default)]
pub struct StreamDisposition {
    #[serde(default)]
    pub default: i64,
    #[serde(default)]
    pub attached_pic: i64,
}

impl FfprobeStream {
    /// The degrees the file says to turn the picture by, 0 when it says none: the display
    /// matrix, or the `rotate` tag of older ffprobe.
    pub fn rotation(&self) -> i64 {
        let side_data = self
            .side_data_list
            .as_ref()
            .and_then(|list| list.as_array())
            .and_then(|list| list.iter().find_map(|data| data["rotation"].as_i64()));
        let tag = || {
            let rotate = self.tags.as_ref()?.rotate.as_ref()?;
            rotate.as_str()?.parse().ok()
        };
        side_data.or_else(tag).unwrap_or(0)
    }

    pub fn number_of_frames(&self) -> Option<isize> {
        if let Some(nb) = &self.nb_frames {
            nb.parse::<isize>().ok()
        } else if let Some(nb) = self.tags.as_ref().and_then(|t| t.number_of_frames.as_ref()) {
            nb.parse::<isize>().ok()
        } else {
            None
        }
    }

    /// Its own length in seconds, when the container says it (Matroska in a tag, as
    /// `00:01:02.5`).
    pub fn duration(&self) -> Option<f64> {
        if let Some(duration) = &self.duration {
            return duration.parse().ok();
        }
        let tag = self.tags.as_ref()?.duration.as_ref()?;
        tag.split(':').try_fold(0.0, |total, part| {
            Some(total * 60.0 + part.trim().parse::<f64>().ok()?)
        })
    }

    pub fn fps(&self) -> Option<f64> {
        if let Some(fr) = &self.r_frame_rate {
            let mut splitted = fr.split('/').map(|s| s.trim());
            let a = splitted.next().and_then(|m| m.parse::<f64>().ok());
            let b = splitted.next().and_then(|m| m.parse::<f64>().ok());
            a.map(|a| a / b.unwrap_or(1.0))
        } else {
            None
        }
    }

    pub fn bitrate(&self) -> Option<u64> {
        let ivalue = self.bit_rate.as_ref().and_then(|b| b.parse::<u64>().ok());
        ivalue
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct FfprobeFormat {
    pub duration: String,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum CodecType {
    Video,
    Audio,
    Subtitle,
    #[serde(other)]
    Uknown,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq)]
pub struct StreamTags {
    #[serde(rename = "NUMBER_OF_FRAMES")]
    number_of_frames: Option<String>,
    #[serde(rename = "DURATION")]
    duration: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    rotate: Option<serde_json::Value>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_video_shorter_than_its_file_has_its_own_length() {
        let probe: FfprobeResult = serde_json::from_value(serde_json::json!({
            "format": { "duration": "100.0" },
            "streams": [
                { "index": 0, "codec_type": "video", "duration": "80.5" },
                { "index": 1, "codec_type": "video", "tags": { "DURATION": "00:01:02.500000000" } },
                { "index": 2, "codec_type": "video" },
                { "index": 3, "codec_type": "video", "duration": "120.0" }
            ]
        }))
        .unwrap();
        let durations: Vec<_> = probe
            .streams
            .iter()
            .map(|stream| probe.stream_duration(stream).unwrap())
            .collect();
        assert_eq!(durations, vec![80.5, 62.5, 100.0, 100.0]);
    }

    #[test]
    fn a_turned_video_has_its_size_as_shown() {
        let size = |stream: serde_json::Value| {
            let mut video = serde_json::json!(
                { "index": 0, "codec_type": "video", "width": 1920, "height": 1080 }
            );
            video
                .as_object_mut()
                .unwrap()
                .extend(stream.as_object().unwrap().clone());
            let probe: FfprobeResult = serde_json::from_value(serde_json::json!({
                "format": { "duration": "10.0" },
                "streams": [video]
            }))
            .unwrap();
            probe.size()
        };
        let coded = (Some(1920), Some(1080));
        let turned = (Some(1080), Some(1920));
        let matrix = |rotation: serde_json::Value| {
            serde_json::json!({ "side_data_list": [
                { "side_data_type": "Other" },
                { "side_data_type": "Display Matrix", "rotation": rotation }
            ] })
        };
        assert_eq!(size(serde_json::json!({})), coded);
        assert_eq!(size(matrix(90.into())), turned);
        assert_eq!(size(matrix((-90).into())), turned);
        assert_eq!(size(matrix(270.into())), turned);
        assert_eq!(size(matrix(180.into())), coded);
        assert_eq!(size(matrix("odd".into())), coded);
        assert_eq!(size(serde_json::json!({ "side_data_list": "odd" })), coded);
        assert_eq!(
            size(serde_json::json!({ "tags": { "rotate": "90" } })),
            turned
        );
        assert_eq!(
            size(serde_json::json!({ "tags": { "rotate": "odd" } })),
            coded
        );
    }

    #[test]
    fn the_converted_stream_is_the_largest_picture_not_a_cover() {
        let probe: FfprobeResult = serde_json::from_value(serde_json::json!({
            "format": { "duration": "10.0" },
            "streams": [
                { "index": 0, "codec_type": "video", "width": 600, "height": 600,
                  "disposition": { "default": 0, "attached_pic": 1 } },
                { "index": 1, "codec_type": "audio" },
                { "index": 2, "codec_type": "video", "width": 1280, "height": 720 },
                { "index": 3, "codec_type": "video", "width": 1920, "height": 1080,
                  "disposition": { "default": 0, "attached_pic": 0 } },
                { "index": 4, "codec_type": "video", "width": 1920, "height": 1080 }
            ]
        }))
        .unwrap();
        assert_eq!(probe.converted_video_stream().map(|s| s.index), Some(3));
        // A stream marked default wins over a somewhat larger one.
        let probe: FfprobeResult = serde_json::from_value(serde_json::json!({
            "format": { "duration": "10.0" },
            "streams": [
                { "index": 0, "codec_type": "video", "width": 2560, "height": 1440 },
                { "index": 1, "codec_type": "video", "width": 1920, "height": 1080,
                  "disposition": { "default": 1 } }
            ]
        }))
        .unwrap();
        assert_eq!(probe.converted_video_stream().map(|s| s.index), Some(1));
    }
}
