use std::{
    collections::VecDeque,
    fs::read_to_string,
    io::{Read, Write},
    path::PathBuf,
    str::FromStr,
    sync::{Arc, Mutex},
};

use crate::{Error, Result};
use image::{
    DynamicImage, GenericImageView, ImageBuffer, ImageFormat, Rgb, Rgba,
    imageops::{self, FilterType},
};
use ndarray::{Array, Array4, Axis, s};
use ort::{
    inputs,
    session::{Session, SessionOutputs, builder::GraphOptimizationLevel},
    value::{Tensor, ValueType},
};
use serde::{Deserialize, Serialize};

pub enum PreductionModelType {
    WD,
    ImageNet,
}

/*
pub fn predict(buffer_image: Vec<u8>) -> Result<Vec<PredictionTagResult>> {
    let target2 = PathBuf::from_str("models/wd-v1-4-tags.onnx").unwrap();
    let target = PathBuf::from_str("models/efficientnet-lite4-11-int8.onnx").expect("unable to set path");
    if target2.exists() {
        predict_net(target2, true, false, buffer_image)
    } else if target.exists() {
        predict_wd(target, buffer_image)
    } else {
        Err(crate::Error::NoModelFound)
    }

}*/

pub fn prepare_image(buffer_image: Vec<u8>, width: u32, height: u32) -> Result<DynamicImage> {
    let img = image::load_from_memory_with_format(&buffer_image, ImageFormat::Png)?;
    //let resized = img.resize_exact(width, height, image::imageops::FilterType::Nearest);
    let resized = resize_center_crop(&img, width, height);
    Ok(resized)
}

fn resize_center_crop(img: &DynamicImage, width: u32, height: u32) -> DynamicImage {
    // Calculez les dimensions de la zone de recadrage
    let (src_width, src_height) = img.dimensions();
    let min_dim = src_width.min(src_height);
    let crop_width = min_dim * width / height;
    let crop_height = min_dim * height / width;

    // Recadrez l'image au centre
    let cropped_img = imageops::crop_imm(
        img,
        (src_width - crop_width) / 2,
        (src_height - crop_height) / 2,
        crop_width,
        crop_height,
    )
    .to_image();

    let dynamic_cropped_img = DynamicImage::ImageRgba8(cropped_img);
    // Redimensionnez l'image à la taille souhaitée

    dynamic_cropped_img.resize_exact(width, height, FilterType::Lanczos3)
}

pub fn rgb_to_bgr(image: DynamicImage) -> ImageBuffer<Rgb<u8>, Vec<u8>> {
    let (width, height) = image.dimensions();
    let mut img_bgr = image::ImageBuffer::new(width, height);
    for y in 0..height {
        for x in 0..width {
            let Rgba([r, g, b, _a]) = image.get_pixel(x, y);
            img_bgr.put_pixel(x, y, Rgb([b, g, r]));
        }
    }
    img_bgr
}

/// A loaded classification model, shared so one load serves every image of a run.
pub type PredictionSession = Arc<Mutex<Session>>;

pub async fn preload_model(path: &PathBuf) -> Result<PredictionSession> {
    let path = path.to_owned();
    let session = tokio::task::spawn_blocking(move || preload_model_sync(&path)).await??;
    Ok(Arc::new(Mutex::new(session)))
}

pub fn preload_model_sync(path: &PathBuf) -> Result<Session> {
    Ok(crate::tools::onnx::session_builder()?
        .with_optimization_level(GraphOptimizationLevel::Level3)?
        .with_intra_threads(4)?
        .commit_from_file(path)?)
}

pub async fn predict_net(
    path: PathBuf,
    bgr: bool,
    normalize: bool,
    buffer_image: Vec<u8>,
    model: Option<PredictionSession>,
) -> Result<Vec<PredictionTagResult>> {
    tokio::task::spawn_blocking(move || match model {
        Some(model) => {
            // Locked inside the blocking task only, never across an await.
            let mut session = model
                .lock()
                .map_err(|_| Error::Error("Prediction model lock poisoned".into()))?;
            predict_net_sync(path, bgr, normalize, buffer_image, Some(&mut *session))
        }
        None => predict_net_sync(path, bgr, normalize, buffer_image, None),
    })
    .await?
}
pub fn predict_net_sync(
    path: PathBuf,
    bgr: bool,
    normalize: bool,
    buffer_image: Vec<u8>,
    model: Option<&mut Session>,
) -> Result<Vec<PredictionTagResult>> {
    let mut mapping_path = path.clone();
    mapping_path.set_extension("csv");
    let tags = mapping(mapping_path)?;

    let mut loaded_session = if model.is_none() {
        Some(
            crate::tools::onnx::session_builder()?
                .with_optimization_level(GraphOptimizationLevel::Level3)?
                .with_intra_threads(4)?
                .commit_from_file(path)?,
        )
    } else {
        None
    };

    // Get output and input info first (immutable borrow)
    let (output_name, input_name, size) = {
        let sess_ref = match &model {
            Some(m) => m,
            None => loaded_session.as_ref().unwrap(),
        };
        let output_info = sess_ref.outputs().first().ok_or(Error::Error(
            "Prediction model does not have outputs".into(),
        ))?;
        let input_info = sess_ref.inputs().first().ok_or(Error::Error(
            "Prediction model does not have outputs".into(),
        ))?;

        let size = match input_info.dtype() {
            ValueType::Tensor {
                ty: _,
                shape,
                dimension_symbols: _,
            } => shape.get(1).map(|i| *i as u32),
            ValueType::Sequence(_) => None,
            ValueType::Map { key: _, value: _ } => None,
            ValueType::Optional(_) => None,
        };
        let size = size.ok_or(Error::Error("Unable to get dimensions".into()))?;
        (
            output_info.name().to_string(),
            input_info.name().to_string(),
            size,
        )
    };
    let resized = prepare_image(buffer_image, size, size)?;
    let image_rgb = if bgr {
        rgb_to_bgr(resized)
    } else {
        resized.to_rgb8()
    };

    //let img_bgr = rgb_to_bgr(resized);

    // Convertir l'image en un tableau 1D
    let image_data: Vec<f32> = image_rgb
        .iter()
        .map(|&v| {
            if normalize {
                (v as f32 - 127.0) / 128.0
            } else {
                v as f32
            }
        })
        .collect();

    // Convertir le tableau 1D en un tableau 4D
    let input =
        Array4::from_shape_vec((1_usize, size as usize, size as usize, 3_usize), image_data)?;
    let input_tensor = Tensor::from_array(input)?;

    //let outputs: SessionOutputs = model.run(inputs!["images" => input.view()]?)?;
    let outputs: SessionOutputs = match model {
        Some(m) => m.run(inputs![input_name => input_tensor])?,
        None => loaded_session
            .as_mut()
            .unwrap()
            .run(inputs![input_name => input_tensor])?,
    };

    let (shape, data) = outputs[output_name].try_extract_tensor::<f32>()?;
    let shape_vec: Vec<usize> = (0..shape.len()).map(|i| shape[i] as usize).collect();
    let output = ndarray::ArrayD::from_shape_vec(shape_vec, data.to_vec())?;
    let a = output
        .axis_iter(Axis(0))
        .next()
        .ok_or(crate::Error::NotFound("axis not found".to_string()))?;
    //println!("{:?}", a);
    let row: Vec<_> = a
        .iter()
        .copied()
        .enumerate()
        .filter(|(_i, p)| p > &(0.3_f32))
        .filter_map(|(index, proba)| {
            //println!("{:?}", index);
            let element = tags.get(index);
            if let Some(element) = element {
                let tag = PredictionTagResult {
                    tag: element.clone(),
                    probability: proba * 100.0,
                };
                Some(tag)
            } else {
                None
            }
        })
        .collect();
    Ok(row)
}

pub fn predict_wd(path: PathBuf, buffer_image: Vec<u8>) -> Result<Vec<PredictionTagResult>> {
    let mut mapping_path = path.clone();
    mapping_path.set_extension("csv");
    let tags = mapping(mapping_path)?;

    let model = crate::tools::onnx::session_builder()?
        .with_optimization_level(GraphOptimizationLevel::Level3)?
        .with_intra_threads(4)?
        .commit_from_file(path)?;

    let width = 448;
    let height = 448;
    let resized = prepare_image(buffer_image, width, height)?;

    let img_bgr = rgb_to_bgr(resized);

    // Convertir l'image en un tableau 1D
    let image_data: Vec<f32> = img_bgr.into_raw().iter().map(|&v| v as f32).collect();

    // Convertir le tableau 1D en un tableau 4D
    let input = Array4::from_shape_vec((1, 448, 448, 3), image_data).unwrap();
    let input_tensor = Tensor::from_array(input)?;

    //let outputs: SessionOutputs = model.run(inputs!["images" => input.view()]?)?;
    let mut model = model;
    let outputs: SessionOutputs = model.run(inputs!["input_1:0" => input_tensor])?;

    let (shape, data) = outputs["predictions_sigmoid"].try_extract_tensor::<f32>()?;
    let shape_vec: Vec<usize> = (0..shape.len()).map(|i| shape[i] as usize).collect();
    let output = ndarray::ArrayD::from_shape_vec(shape_vec, data.to_vec())?;
    let a = output
        .axis_iter(Axis(0))
        .next()
        .ok_or(crate::Error::NotFound(
            "axis not found for precition".to_string(),
        ))?;

    let row: Vec<_> = a
        .iter()
        .copied()
        .enumerate()
        .filter(|(_i, p)| p > &0.3_f32)
        .filter_map(|(index, proba)| {
            let element: Option<&PredictionTag> = tags.get(index);
            if let Some(element) = element {
                let tag = PredictionTagResult {
                    tag: element.clone(),
                    probability: proba,
                };
                Some(tag)
            } else {
                None
            }
        })
        .collect();
    Ok(row)
}

#[derive(Debug, Serialize, Deserialize, Default, Clone)]
pub struct PredictionTag {
    pub index: usize,
    pub id: String,
    pub name: String,
    pub alts: Vec<String>,
    pub kind: PredictionTagKind,
}

impl PredictionTag {
    pub fn all_names(&self) -> Vec<String> {
        let mut all_names = vec![self.name.clone()];
        let mut alts = self.alts.clone();
        all_names.append(&mut alts);
        all_names
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PredictionTagResult {
    pub probability: f32,
    pub tag: PredictionTag,
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, Default)]
#[serde(rename_all = "camelCase")]
pub enum PredictionTagKind {
    Category,
    Character,
    #[default]
    Tag,
}

impl PredictionTag {
    pub fn from_csv(line: (usize, &str)) -> Self {
        let (index, tag) = line;
        let splitted = tag.split(',');
        let elements: Vec<&str> = splitted.collect();
        let kind_value = elements.get(2).unwrap_or(&"0").to_string();
        let kind = if kind_value == "9" {
            PredictionTagKind::Category
        } else if kind_value == "4" {
            PredictionTagKind::Character
        } else {
            PredictionTagKind::Tag
        };
        let name = elements[1].replace('_', " ").replace('\"', "");
        let mut names: VecDeque<String> =
            VecDeque::from_iter(name.split('|').map(|t| t.trim().to_string()));
        let name = names.pop_front().unwrap_or(name);
        let preduction = PredictionTag {
            index,
            id: format!("wd-v1-4-tags:{}", elements[0]),
            name,
            kind,
            alts: names.make_contiguous().to_vec(),
        };
        preduction
    }
}

fn mapping(path: PathBuf) -> Result<Vec<PredictionTag>> {
    if path.exists() {
        let tags: Vec<PredictionTag> = read_to_string(path)?
            .lines()
            .enumerate()
            .map(PredictionTag::from_csv)
            .collect();
        Ok(tags)
    } else {
        Err(crate::Error::ModelMappingNotFound)
    }
}

fn calculate_similarity(embedding1: &[f32], embedding2: &[f32]) -> f32 {
    let dot: f32 = embedding1
        .iter()
        .zip(embedding2.iter())
        .map(|(a, b)| a * b)
        .sum();
    let norm1: f32 = embedding1.iter().map(|a| a * a).sum::<f32>().sqrt();
    let norm2: f32 = embedding2.iter().map(|a| a * a).sum::<f32>().sqrt();
    dot / (norm1 * norm2)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs a real classification model the way a media prediction does.
    /// `REDSEAT_PREDICTION_TEST_MODEL` is the `.onnx` file with its `.csv` mapping beside it,
    /// `REDSEAT_PREDICTION_TEST_IMAGE` a PNG, `REDSEAT_PREDICTION_TEST_BGR` set for WD taggers.
    /// Run with `cargo test --bin redseat-rust prediction_smoke -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "needs a classification model"]
    async fn prediction_smoke() {
        let model = PathBuf::from(std::env::var("REDSEAT_PREDICTION_TEST_MODEL").unwrap());
        let image = std::fs::read(std::env::var("REDSEAT_PREDICTION_TEST_IMAGE").unwrap()).unwrap();
        let bgr = std::env::var("REDSEAT_PREDICTION_TEST_BGR").is_ok();

        let started = std::time::Instant::now();
        let session = preload_model(&model).await.unwrap();
        println!("model loaded in {:?}", started.elapsed());

        // The same loaded model must serve every image of a run.
        let mut runs = Vec::new();
        for preloaded in [Some(session.clone()), Some(session), None] {
            let reused = preloaded.is_some();
            let started = std::time::Instant::now();
            let mut tags = predict_net(model.clone(), bgr, false, image.clone(), preloaded)
                .await
                .unwrap();
            println!(
                "prediction {} a preloaded model: {:?}",
                if reused { "with" } else { "without" },
                started.elapsed()
            );
            tags.sort_by(|a, b| b.probability.total_cmp(&a.probability));
            runs.push(tags);
        }

        for tag in &runs[0] {
            println!("{:.1} {}", tag.probability, tag.tag.name);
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
