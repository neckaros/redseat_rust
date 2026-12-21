//! AI image tagging: runs an ONNX tagging model on an image and gives the tags it sees,
//! with their probability.
//!
//! This module is deliberately self-contained: it must not import `crate::model`,
//! the routes or the store, so another binary can re-declare it (there is no `lib.rs`).
//! A [`ModelDescription`] says everything about a model (input, output, tag list,
//! thresholds). See `docs/TAGGING.md`.

use std::{
    fmt,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use image::DynamicImage;
use ort::value::{Tensor, ValueType};

use crate::tools::onnx::DeviceSession;
use serde::{Deserialize, Serialize};

pub mod builtin;
pub mod description;
pub mod labels;
pub mod preprocess;
pub mod tag_list;

pub use builtin::{BuiltinTagger, Readiness};
pub use description::{
    ColorOrder, ModelDescription, Normalization, OutputActivation, SquareMode, TagListFormat,
    TensorLayout, Thresholds,
};
pub use tag_list::{TagList, normalize_tag_name, read_tag_list_async};

pub type TaggingResult<T> = Result<T, TaggingError>;

#[derive(Debug)]
pub enum TaggingError {
    Io(std::io::Error),
    /// The tag list of the model is missing.
    TagListNotFound(PathBuf),
    /// The files of a built-in model could not be fetched.
    Download(String),
    /// The runtime failed to load or run the model.
    Model(String),
    Image(String),
    InvalidInput(String),
}

impl fmt::Display for TaggingError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "tagging io error: {error}"),
            Self::TagListNotFound(path) => {
                write!(f, "tagging model tag list not found: {}", path.display())
            }
            Self::Download(message) => write!(f, "tagging model download failed: {message}"),
            Self::Model(message) => write!(f, "tagging model error: {message}"),
            Self::Image(message) => write!(f, "tagging image error: {message}"),
            Self::InvalidInput(message) => write!(f, "tagging invalid input: {message}"),
        }
    }
}

impl std::error::Error for TaggingError {}

impl From<std::io::Error> for TaggingError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error)
    }
}

impl<R> From<ort::Error<R>> for TaggingError {
    fn from(error: ort::Error<R>) -> Self {
        Self::Model(error.to_string())
    }
}

impl From<image::ImageError> for TaggingError {
    fn from(error: image::ImageError) -> Self {
        Self::Image(error.to_string())
    }
}

impl From<tokio::task::JoinError> for TaggingError {
    fn from(error: tokio::task::JoinError) -> Self {
        Self::Model(format!("tagging task failed: {error}"))
    }
}

#[derive(Debug, Serialize, Deserialize, Default, Clone)]
pub struct PredictionTag {
    /// Index of the tag's score in the model output.
    pub index: usize,
    pub id: String,
    pub name: String,
    pub alts: Vec<String>,
    pub kind: PredictionTagKind,
}

impl PredictionTag {
    pub fn all_names(&self) -> Vec<String> {
        let mut all_names = vec![self.name.clone()];
        all_names.extend(self.alts.iter().cloned());
        all_names
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PredictionTagResult {
    /// 0 to 100.
    pub probability: f32,
    pub tag: PredictionTag,
}

#[derive(Debug, Serialize, Deserialize, Clone, Copy, PartialEq, Eq, Default)]
#[serde(rename_all = "camelCase")]
pub enum PredictionTagKind {
    /// A rating (WD category 9).
    Category,
    Character,
    #[default]
    Tag,
}

/// The files of a model.
#[derive(Debug, Clone, PartialEq)]
pub struct TaggingFiles {
    pub model: PathBuf,
    pub tags: PathBuf,
    /// One threshold per tag, see [`labels::parse_thresholds`].
    pub thresholds: Option<PathBuf>,
}

impl TaggingFiles {
    /// A model with its `.csv` tag list beside it, as image classification plugins are.
    pub fn beside(model: PathBuf) -> Self {
        let tags = model.with_extension("csv");
        Self {
            model,
            tags,
            thresholds: None,
        }
    }
}

/// Where a tagging model runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TaggingDevice {
    /// The GPU when the build has it and it works, else the CPU.
    #[default]
    Auto,
    Cpu,
}

/// Threads of a model on the CPU (the nodes the GPU can't run stay there too).
const CPU_THREADS: usize = 4;

/// A loaded tagging model, shared so one load serves every image of a run.
pub struct Tagger {
    description: ModelDescription,
    /// Locked inside blocking code only, never across an await.
    session: Mutex<DeviceSession>,
    input_name: String,
    size: u32,
    tags: Vec<Option<PredictionTag>>,
    /// The threshold of each tag, at its index.
    thresholds: Vec<f32>,
}

impl Tagger {
    /// Blocking: run it off the async executor, or use [`Tagger::load_async`]. On the GPU
    /// with [`TaggingDevice::Auto`] when it can be used, else, or when the GPU fails to load
    /// or run it, on the CPU ([`Tagger::gpu_error`] says why; see `DeviceSession`).
    pub fn load(
        files: &TaggingFiles,
        description: ModelDescription,
        device: TaggingDevice,
    ) -> TaggingResult<Self> {
        let tags = read_tag_list(&files.tags, &description)?;
        let own_thresholds = match &files.thresholds {
            Some(path) => {
                let thresholds = labels::parse_thresholds(&std::fs::read_to_string(path)?)?;
                if thresholds.len() != tags.len() {
                    return Err(TaggingError::InvalidInput(format!(
                        "{} has {} thresholds for {} tags",
                        path.display(),
                        thresholds.len(),
                        tags.len()
                    )));
                }
                thresholds
            }
            None => Vec::new(),
        };
        let thresholds = tags
            .iter()
            .enumerate()
            .map(|(index, tag)| {
                let kind = tag.as_ref().map(|tag| tag.kind).unwrap_or_default();
                let own = own_thresholds.get(index).copied().flatten();
                description.thresholds.threshold_for(&kind, own)
            })
            .collect();

        let session =
            DeviceSession::load(&files.model, CPU_THREADS, device == TaggingDevice::Auto)?;
        let input = session
            .inputs()
            .first()
            .ok_or_else(|| TaggingError::Model("the model has no input".into()))?;
        let output = session
            .outputs()
            .first()
            .ok_or_else(|| TaggingError::Model("the model has no output".into()))?;
        let size = match description.input_size {
            Some(size) => size,
            None => input_size(input.dtype(), description.layout)?,
        };
        if size == 0 {
            return Err(TaggingError::InvalidInput(
                "the model's input size is 0".into(),
            ));
        }
        let input_name = input.name().to_string();

        Ok(Self {
            description,
            session: Mutex::new(session),
            input_name,
            size,
            tags,
            thresholds,
        })
    }

    pub async fn load_async(
        files: TaggingFiles,
        description: ModelDescription,
        device: TaggingDevice,
    ) -> TaggingResult<Arc<Self>> {
        let tagger =
            tokio::task::spawn_blocking(move || Self::load(&files, description, device)).await??;
        Ok(Arc::new(tagger))
    }

    /// Whether the model runs on the GPU now.
    pub fn on_gpu(&self) -> bool {
        self.session
            .lock()
            .map(|session| session.on_gpu())
            .unwrap_or(false)
    }

    /// Why the GPU, asked for, was not used or stopped being used: it failed to load the
    /// model or to run it.
    pub fn gpu_error(&self) -> Option<String> {
        self.session
            .lock()
            .ok()
            .and_then(|session| session.gpu_error().map(str::to_string))
    }

    pub fn description(&self) -> &ModelDescription {
        &self.description
    }

    /// Blocking. `bytes` is an encoded image (PNG, JPEG, WebP...).
    pub fn tag_image(&self, bytes: &[u8]) -> TaggingResult<Vec<PredictionTagResult>> {
        self.tag_decoded(&image::load_from_memory(bytes)?)
    }

    /// Blocking. The tags kept, highest probability first.
    pub fn tag_decoded(&self, image: &DynamicImage) -> TaggingResult<Vec<PredictionTagResult>> {
        let input = preprocess::prepare(image, &self.description, self.size)?;
        let input = Tensor::from_array(input)?;
        let scores = {
            let mut session = self
                .session
                .lock()
                .map_err(|_| TaggingError::Model("tagging model lock poisoned".into()))?;
            // The first output, the scores.
            let scores = session
                .run_f32(&self.input_name, &input, 1)?
                .into_iter()
                .next()
                .ok_or_else(|| TaggingError::Model("the model gave no scores".into()))?;
            // The scores of the one image of the batch.
            let per_image = if scores.shape.len() > 1 {
                scores.shape.iter().skip(1).product::<usize>()
            } else {
                scores.data.len()
            };
            let mut data = scores.data;
            data.truncate(per_image);
            data
        };
        Ok(select_tags(
            &scores,
            self.description.activation,
            &self.tags,
            &self.thresholds,
        ))
    }

    /// [`Tagger::tag_image`] on a blocking thread.
    pub async fn tag_image_async(
        self: Arc<Self>,
        bytes: Vec<u8>,
    ) -> TaggingResult<Vec<PredictionTagResult>> {
        tokio::task::spawn_blocking(move || self.tag_image(&bytes)).await?
    }
}

fn read_tag_list(
    path: &Path,
    description: &ModelDescription,
) -> TaggingResult<Vec<Option<PredictionTag>>> {
    if !path.exists() {
        return Err(TaggingError::TagListNotFound(path.to_path_buf()));
    }
    Ok(labels::parse_tag_list(
        &std::fs::read_to_string(path)?,
        description.tag_list,
        &description.id_prefix,
    ))
}

/// Side of the square input, read from the model's input shape.
fn input_size(dtype: &ValueType, layout: TensorLayout) -> TaggingResult<u32> {
    let ValueType::Tensor { shape, .. } = dtype else {
        return Err(TaggingError::Model(
            "the model input is not a tensor".into(),
        ));
    };
    let axis = match layout {
        TensorLayout::Nhwc => 1,
        TensorLayout::Nchw => 2,
    };
    shape
        .get(axis)
        .copied()
        .filter(|size| *size > 0)
        .map(|size| size as u32)
        .ok_or_else(|| {
            TaggingError::Model(
                "the model input has no fixed size: give one in its description".into(),
            )
        })
}

pub fn sigmoid(value: f32) -> f32 {
    1.0 / (1.0 + (-value).exp())
}

/// The tags whose probability is over their threshold, highest first. A score without
/// a tag is ignored.
pub fn select_tags(
    scores: &[f32],
    activation: OutputActivation,
    tags: &[Option<PredictionTag>],
    thresholds: &[f32],
) -> Vec<PredictionTagResult> {
    let mut kept: Vec<PredictionTagResult> = scores
        .iter()
        .zip(tags)
        .zip(thresholds)
        .filter_map(|((score, tag), threshold)| {
            let probability = match activation {
                OutputActivation::Probabilities => *score,
                OutputActivation::Logits => sigmoid(*score),
            };
            let tag = tag.as_ref()?;
            (probability > *threshold).then(|| PredictionTagResult {
                probability: probability * 100.0,
                tag: tag.clone(),
            })
        })
        .collect();
    kept.sort_by(|a, b| b.probability.total_cmp(&a.probability));
    kept
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(names: &[(&str, PredictionTagKind)]) -> Vec<Option<PredictionTag>> {
        names
            .iter()
            .enumerate()
            .map(|(index, (name, kind))| {
                Some(PredictionTag {
                    index,
                    id: format!("test:{index}"),
                    name: name.to_string(),
                    alts: vec![],
                    kind: *kind,
                })
            })
            .collect()
    }

    #[test]
    fn sigmoid_values() {
        assert_eq!(sigmoid(0.0), 0.5);
        assert!((sigmoid(2.0) - 0.880797).abs() < 1e-5);
        assert!((sigmoid(-2.0) - 0.119203).abs() < 1e-5);
    }

    #[test]
    fn a_global_threshold() {
        let tags = tags(&[("a", PredictionTagKind::Tag), ("b", PredictionTagKind::Tag)]);
        let kept = select_tags(
            &[0.2, 0.9],
            OutputActivation::Probabilities,
            &tags,
            &[0.3, 0.3],
        );
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].tag.name, "b");
        assert!((kept[0].probability - 90.0).abs() < 1e-4);
    }

    #[test]
    fn logits_go_through_a_sigmoid() {
        let tags = tags(&[("a", PredictionTagKind::Tag), ("b", PredictionTagKind::Tag)]);
        // sigmoid(2) = 0.88, sigmoid(-2) = 0.12.
        let kept = select_tags(&[-2.0, 2.0], OutputActivation::Logits, &tags, &[0.5, 0.5]);
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].tag.name, "b");
        assert!((kept[0].probability - 88.0797).abs() < 1e-3);
    }

    #[test]
    fn thresholds_per_category_and_per_tag() {
        let tags = tags(&[
            ("general", PredictionTagKind::Tag),
            ("someone", PredictionTagKind::Character),
            ("special", PredictionTagKind::Tag),
        ]);
        let description = Thresholds {
            global: 0.35,
            categories: vec![(PredictionTagKind::Character, 0.85)],
        };
        let own = [None, None, Some(0.95)];
        let thresholds: Vec<f32> = tags
            .iter()
            .zip(own)
            .map(|(tag, own)| description.threshold_for(&tag.as_ref().unwrap().kind, own))
            .collect();
        assert_eq!(thresholds, [0.35, 0.85, 0.95]);

        let kept = select_tags(
            &[0.5, 0.8, 0.9],
            OutputActivation::Probabilities,
            &tags,
            &thresholds,
        );
        let names: Vec<&str> = kept.iter().map(|tag| tag.tag.name.as_str()).collect();
        assert_eq!(names, ["general"]);

        let kept = select_tags(
            &[0.5, 0.9, 0.96],
            OutputActivation::Probabilities,
            &tags,
            &thresholds,
        );
        let names: Vec<&str> = kept.iter().map(|tag| tag.tag.name.as_str()).collect();
        assert_eq!(names, ["special", "someone", "general"]);
    }

    #[test]
    fn scores_without_a_tag_are_ignored() {
        let mut tags = tags(&[("a", PredictionTagKind::Tag)]);
        tags.push(None);
        let kept = select_tags(
            &[0.9, 0.9, 0.9],
            OutputActivation::Probabilities,
            &tags,
            &[0.3, 0.3],
        );
        assert_eq!(kept.len(), 1);
    }

    #[test]
    fn tagging_files_beside_the_model() {
        let files = TaggingFiles::beside(PathBuf::from("plugins/wd-v1-4-tags.onnx"));
        assert_eq!(files.tags, PathBuf::from("plugins/wd-v1-4-tags.csv"));
        assert_eq!(files.thresholds, None);
    }

    /// Runs a real tagging model the way a media prediction does.
    /// `REDSEAT_PREDICTION_TEST_MODEL` is the `.onnx` file with its `.csv` tag list beside
    /// it, `REDSEAT_PREDICTION_TEST_IMAGE` an image, `REDSEAT_PREDICTION_TEST_BGR` set for
    /// WD taggers. Run with
    /// `cargo test --bin redseat-rust prediction_smoke -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "needs a classification model"]
    async fn prediction_smoke() {
        let model = PathBuf::from(std::env::var("REDSEAT_PREDICTION_TEST_MODEL").unwrap());
        let image = std::fs::read(std::env::var("REDSEAT_PREDICTION_TEST_IMAGE").unwrap()).unwrap();
        let bgr = std::env::var("REDSEAT_PREDICTION_TEST_BGR").is_ok();
        let prefix = model.file_stem().unwrap().to_string_lossy().to_string();
        let description = ModelDescription::custom(prefix, bgr, false);

        let started = std::time::Instant::now();
        let tagger = Tagger::load_async(
            TaggingFiles::beside(model.clone()),
            description.clone(),
            TaggingDevice::Auto,
        )
        .await
        .unwrap();
        println!("model loaded in {:?}", started.elapsed());
        let other = Tagger::load_async(
            TaggingFiles::beside(model),
            description,
            TaggingDevice::Auto,
        )
        .await
        .unwrap();

        // The same loaded model must serve every image of a run.
        let mut runs = Vec::new();
        for tagger in [tagger.clone(), tagger, other] {
            let started = std::time::Instant::now();
            let tags = tagger.tag_image_async(image.clone()).await.unwrap();
            println!("prediction: {:?}", started.elapsed());
            runs.push(tags);
        }

        for tag in &runs[0] {
            println!("{:.1} {} ({})", tag.probability, tag.tag.name, tag.tag.id);
        }
        assert!(!runs[0].is_empty());
        let summary = |tags: &[PredictionTagResult]| -> Vec<(String, f32)> {
            tags.iter()
                .map(|tag| (tag.tag.id.clone(), tag.probability))
                .collect()
        };
        assert_eq!(summary(&runs[0]), summary(&runs[1]));
        assert_eq!(summary(&runs[0]), summary(&runs[2]));
    }
}
