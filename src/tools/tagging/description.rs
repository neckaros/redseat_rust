//! What a tagging model expects and gives back. One [`ModelDescription`] drives the
//! preprocessing, the reading of the output and the choice of the tags kept.

use super::PredictionTagKind;

/// Order of the dimensions of the input tensor. The batch is always 1.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TensorLayout {
    /// `[1, height, width, 3]`, the WD taggers.
    Nhwc,
    /// `[1, 3, height, width]`, most PyTorch exports.
    Nchw,
}

/// Order of the three colour channels the model reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColorOrder {
    Rgb,
    Bgr,
}

/// How a 0-255 channel value becomes the float the model reads.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Normalization {
    /// The value as is, 0 to 255.
    None,
    /// `(v - 127) / 128`, about -1 to 1.
    Centered,
    /// `(v / 255 - mean) / std`, with `mean` and `std` given in the model's channel order
    /// (after [`ColorOrder`]).
    MeanStd { mean: [f32; 3], std: [f32; 3] },
}

impl Normalization {
    /// The ImageNet mean and standard deviation, in RGB order.
    pub const IMAGENET: Self = Self::MeanStd {
        mean: [0.485, 0.456, 0.406],
        std: [0.229, 0.224, 0.225],
    };

    /// `channel` is the index of the channel in the model's order.
    pub fn apply(&self, value: u8, channel: usize) -> f32 {
        let value = value as f32;
        match self {
            Self::None => value,
            Self::Centered => (value - 127.0) / 128.0,
            Self::MeanStd { mean, std } => (value / 255.0 - mean[channel]) / std[channel],
        }
    }
}

/// How an image that is not square becomes the square input of the model.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SquareMode {
    /// Pads the short side with white to a square, then resizes: nothing is lost.
    #[default]
    Pad,
    /// Resizes to the square, the image gets stretched.
    Resize,
    /// Keeps the centred square of the short side, the rest is lost.
    CenterCrop,
}

/// What the scores of the output are.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputActivation {
    /// Already probabilities, 0 to 1.
    Probabilities,
    /// Raw logits: a sigmoid makes them probabilities.
    Logits,
}

/// Format of the file that names the output's tags, one tag per output score.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TagListFormat {
    /// `tag_id,name,category[,count]` lines, with or without a header line. Categories:
    /// 9 rating, 4 character, anything else a general tag.
    WdCsv,
    /// One tag name per line.
    PlainList,
}

/// The probability over which a tag is kept. The most specific one applies: the tag's
/// own (from the thresholds file of [`super::TaggingFiles`]), then its category's, then
/// `global`.
#[derive(Debug, Clone, PartialEq)]
pub struct Thresholds {
    pub global: f32,
    pub categories: Vec<(PredictionTagKind, f32)>,
}

impl Thresholds {
    pub fn global(global: f32) -> Self {
        Self {
            global,
            categories: Vec::new(),
        }
    }

    pub fn threshold_for(&self, kind: &PredictionTagKind, own: Option<f32>) -> f32 {
        own.or_else(|| {
            self.categories
                .iter()
                .find(|(category, _)| category == kind)
                .map(|(_, threshold)| *threshold)
        })
        .unwrap_or(self.global)
    }
}

/// Everything the engine needs to know about a tagging model.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelDescription {
    /// Start of the ids of the tags (`<prefix>:<tag id>`).
    pub id_prefix: String,
    pub layout: TensorLayout,
    /// Side of the square input. `None` reads it from the model's input shape.
    pub input_size: Option<u32>,
    pub color: ColorOrder,
    pub normalization: Normalization,
    pub square: SquareMode,
    pub activation: OutputActivation,
    pub tag_list: TagListFormat,
    pub thresholds: Thresholds,
}

impl ModelDescription {
    /// A model installed by hand as an image classification plugin: a WD style NHWC
    /// model whose size is read from the model, a WD CSV beside it, and the plugin's
    /// `bgr` and `normalize` settings. Tags over 0.3 are kept.
    pub fn custom(id_prefix: impl Into<String>, bgr: bool, normalize: bool) -> Self {
        Self {
            id_prefix: id_prefix.into(),
            layout: TensorLayout::Nhwc,
            input_size: None,
            color: if bgr {
                ColorOrder::Bgr
            } else {
                ColorOrder::Rgb
            },
            normalization: if normalize {
                Normalization::Centered
            } else {
                Normalization::None
            },
            square: SquareMode::Pad,
            activation: OutputActivation::Probabilities,
            tag_list: TagListFormat::WdCsv,
            thresholds: Thresholds::global(0.3),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custom_plugins_keep_their_settings_and_the_global_threshold() {
        let description = ModelDescription::custom("wd-v1-4-tags", true, false);
        assert_eq!(description.color, ColorOrder::Bgr);
        assert_eq!(description.normalization, Normalization::None);
        assert_eq!(description.layout, TensorLayout::Nhwc);
        assert_eq!(description.input_size, None);
        assert_eq!(description.square, SquareMode::Pad);
        assert_eq!(description.thresholds, Thresholds::global(0.3));

        let description = ModelDescription::custom("other", false, true);
        assert_eq!(description.color, ColorOrder::Rgb);
        assert_eq!(description.normalization, Normalization::Centered);
    }

    #[test]
    fn each_normalization() {
        assert_eq!(Normalization::None.apply(200, 0), 200.0);
        assert_eq!(Normalization::Centered.apply(255, 0), 1.0);
        assert_eq!(Normalization::Centered.apply(127, 1), 0.0);
        let imagenet = Normalization::IMAGENET;
        assert!((imagenet.apply(255, 0) - (1.0 - 0.485) / 0.229).abs() < 1e-5);
        assert!((imagenet.apply(0, 2) - (-0.406 / 0.225)).abs() < 1e-5);
    }

    #[test]
    fn thresholds_take_the_most_specific() {
        let thresholds = Thresholds {
            global: 0.35,
            categories: vec![(PredictionTagKind::Character, 0.85)],
        };
        assert_eq!(
            thresholds.threshold_for(&PredictionTagKind::Tag, None),
            0.35
        );
        assert_eq!(
            thresholds.threshold_for(&PredictionTagKind::Character, None),
            0.85
        );
        assert_eq!(
            thresholds.threshold_for(&PredictionTagKind::Character, Some(0.6)),
            0.6
        );
        assert_eq!(
            thresholds.threshold_for(&PredictionTagKind::Tag, Some(0.7)),
            0.7
        );
    }

    /// The two models later PRs add must be describable.
    #[test]
    fn describes_wd_v3_and_ram_plus() {
        let wd_v3 = ModelDescription {
            id_prefix: "wd-v3".into(),
            layout: TensorLayout::Nhwc,
            input_size: Some(448),
            color: ColorOrder::Bgr,
            normalization: Normalization::None,
            square: SquareMode::Pad,
            activation: OutputActivation::Probabilities,
            tag_list: TagListFormat::WdCsv,
            thresholds: Thresholds {
                global: 0.35,
                categories: vec![(PredictionTagKind::Character, 0.85)],
            },
        };
        let ram_plus = ModelDescription {
            id_prefix: "ram-plus".into(),
            layout: TensorLayout::Nchw,
            input_size: Some(384),
            color: ColorOrder::Rgb,
            normalization: Normalization::IMAGENET,
            square: SquareMode::Pad,
            activation: OutputActivation::Logits,
            tag_list: TagListFormat::PlainList,
            thresholds: Thresholds::global(0.68),
        };
        assert_ne!(wd_v3, ram_plus);
    }
}
