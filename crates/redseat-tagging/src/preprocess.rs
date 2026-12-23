//! Turns an image into the input tensor a [`ModelDescription`] asks for.

use image::{
    DynamicImage, Rgb, RgbImage,
    imageops::{self, FilterType},
};
use ndarray::Array4;

use super::{
    TaggingError, TaggingResult,
    description::{ColorOrder, ModelDescription, Normalization, SquareMode, TensorLayout},
};

/// The `[1, size, size, 3]` (NHWC) or `[1, 3, size, size]` (NCHW) input of `image`.
pub fn prepare(
    image: &DynamicImage,
    description: &ModelDescription,
    size: u32,
) -> TaggingResult<Array4<f32>> {
    if image.width() == 0 || image.height() == 0 || size == 0 {
        return Err(TaggingError::InvalidInput("empty image".into()));
    }
    let square = to_square(flatten_on_white(image), description.square, size);
    Ok(to_tensor(
        &square,
        description.layout,
        description.color,
        description.normalization,
    ))
}

/// The RGB of `image`, its transparent parts on white.
pub fn flatten_on_white(image: &DynamicImage) -> RgbImage {
    if !image.color().has_alpha() {
        return image.to_rgb8();
    }
    let rgba = image.to_rgba8();
    RgbImage::from_fn(rgba.width(), rgba.height(), |x, y| {
        let [r, g, b, a] = rgba.get_pixel(x, y).0;
        let alpha = a as u32;
        let blend = |c: u8| ((c as u32 * alpha + 255 * (255 - alpha) + 127) / 255) as u8;
        Rgb([blend(r), blend(g), blend(b)])
    })
}

/// A `size` x `size` image made from `image` as `mode` says.
pub fn to_square(image: RgbImage, mode: SquareMode, size: u32) -> RgbImage {
    let (width, height) = image.dimensions();
    let square = match mode {
        SquareMode::Resize => image,
        SquareMode::Pad => {
            // Resized first so the long side is `size`: padding a large photo first
            // would resize a much larger square.
            let side = width.max(height) as u64;
            let scaled = |dimension: u32| {
                ((dimension as u64 * size as u64 + side / 2) / side).clamp(1, size as u64) as u32
            };
            let (scaled_width, scaled_height) = (scaled(width), scaled(height));
            let image = if (scaled_width, scaled_height) == (width, height) {
                image
            } else {
                imageops::resize(&image, scaled_width, scaled_height, FilterType::Lanczos3)
            };
            if (scaled_width, scaled_height) == (size, size) {
                image
            } else {
                let mut padded = RgbImage::from_pixel(size, size, Rgb([255, 255, 255]));
                imageops::overlay(
                    &mut padded,
                    &image,
                    ((size - scaled_width) / 2) as i64,
                    ((size - scaled_height) / 2) as i64,
                );
                padded
            }
        }
        SquareMode::CenterCrop => {
            let side = width.min(height);
            imageops::crop_imm(&image, (width - side) / 2, (height - side) / 2, side, side)
                .to_image()
        }
    };
    if square.dimensions() == (size, size) {
        square
    } else {
        imageops::resize(&square, size, size, FilterType::Lanczos3)
    }
}

pub fn to_tensor(
    image: &RgbImage,
    layout: TensorLayout,
    color: ColorOrder,
    normalization: Normalization,
) -> Array4<f32> {
    let (width, height) = (image.width() as usize, image.height() as usize);
    let mut tensor = match layout {
        TensorLayout::Nhwc => Array4::zeros((1, height, width, 3)),
        TensorLayout::Nchw => Array4::zeros((1, 3, height, width)),
    };
    for (x, y, pixel) in image.enumerate_pixels() {
        let (x, y) = (x as usize, y as usize);
        for channel in 0..3 {
            let source = match color {
                ColorOrder::Rgb => channel,
                ColorOrder::Bgr => 2 - channel,
            };
            let value = normalization.apply(pixel.0[source], channel);
            match layout {
                TensorLayout::Nhwc => tensor[[0, y, x, channel]] = value,
                TensorLayout::Nchw => tensor[[0, channel, y, x]] = value,
            }
        }
    }
    tensor
}

#[cfg(test)]
mod tests {
    use image::{Rgba, RgbaImage};

    use super::*;

    const RED: Rgb<u8> = Rgb([200, 10, 30]);

    #[test]
    fn pads_with_white_to_a_square() {
        // 4 wide, 2 high: a white row above and below.
        let image = RgbImage::from_pixel(4, 2, RED);
        let square = to_square(image, SquareMode::Pad, 4);
        assert_eq!(square.dimensions(), (4, 4));
        for x in 0..4 {
            assert_eq!(*square.get_pixel(x, 0), Rgb([255, 255, 255]));
            assert_eq!(*square.get_pixel(x, 1), RED);
            assert_eq!(*square.get_pixel(x, 2), RED);
            assert_eq!(*square.get_pixel(x, 3), Rgb([255, 255, 255]));
        }

        // A tall image gets white columns.
        let image = RgbImage::from_pixel(2, 4, RED);
        let square = to_square(image, SquareMode::Pad, 4);
        assert_eq!(*square.get_pixel(0, 2), Rgb([255, 255, 255]));
        assert_eq!(*square.get_pixel(1, 2), RED);
        assert_eq!(*square.get_pixel(3, 2), Rgb([255, 255, 255]));

        // A large image is resized to the model size, then padded.
        let image = RgbImage::from_pixel(400, 200, RED);
        let square = to_square(image, SquareMode::Pad, 8);
        assert_eq!(square.dimensions(), (8, 8));
        assert_eq!(*square.get_pixel(4, 1), Rgb([255, 255, 255]));
        assert_eq!(*square.get_pixel(4, 4), RED);
        assert_eq!(*square.get_pixel(4, 6), Rgb([255, 255, 255]));
    }

    #[test]
    fn crops_or_stretches_when_asked() {
        let mut image = RgbImage::from_pixel(4, 2, RED);
        image.put_pixel(0, 0, Rgb([0, 0, 0]));
        let cropped = to_square(image.clone(), SquareMode::CenterCrop, 2);
        assert_eq!(cropped.dimensions(), (2, 2));
        assert!(cropped.pixels().all(|pixel| *pixel == RED));

        let stretched = to_square(image, SquareMode::Resize, 3);
        assert_eq!(stretched.dimensions(), (3, 3));
    }

    #[test]
    fn transparent_parts_become_white() {
        let mut image = RgbaImage::from_pixel(2, 1, Rgba([0, 0, 0, 0]));
        image.put_pixel(1, 0, Rgba([10, 20, 30, 255]));
        let flat = flatten_on_white(&DynamicImage::ImageRgba8(image));
        assert_eq!(*flat.get_pixel(0, 0), Rgb([255, 255, 255]));
        assert_eq!(*flat.get_pixel(1, 0), Rgb([10, 20, 30]));
    }

    #[test]
    fn layouts_and_colour_orders() {
        // 2 wide, 1 high: red-ish then green-ish.
        let mut image = RgbImage::new(2, 1);
        image.put_pixel(0, 0, Rgb([1, 2, 3]));
        image.put_pixel(1, 0, Rgb([4, 5, 6]));

        let nhwc = to_tensor(
            &image,
            TensorLayout::Nhwc,
            ColorOrder::Rgb,
            Normalization::None,
        );
        assert_eq!(nhwc.shape(), &[1, 1, 2, 3]);
        assert_eq!(
            nhwc.iter().copied().collect::<Vec<_>>(),
            [1., 2., 3., 4., 5., 6.]
        );

        let nhwc_bgr = to_tensor(
            &image,
            TensorLayout::Nhwc,
            ColorOrder::Bgr,
            Normalization::None,
        );
        assert_eq!(
            nhwc_bgr.iter().copied().collect::<Vec<_>>(),
            [3., 2., 1., 6., 5., 4.]
        );

        let nchw = to_tensor(
            &image,
            TensorLayout::Nchw,
            ColorOrder::Rgb,
            Normalization::None,
        );
        assert_eq!(nchw.shape(), &[1, 3, 1, 2]);
        assert_eq!(
            nchw.iter().copied().collect::<Vec<_>>(),
            [1., 4., 2., 5., 3., 6.]
        );

        let nchw_bgr = to_tensor(
            &image,
            TensorLayout::Nchw,
            ColorOrder::Bgr,
            Normalization::None,
        );
        assert_eq!(
            nchw_bgr.iter().copied().collect::<Vec<_>>(),
            [3., 6., 2., 5., 1., 4.]
        );
    }

    #[test]
    fn normalization_applies_per_model_channel() {
        let image = RgbImage::from_pixel(1, 1, Rgb([255, 127, 0]));
        let centered = to_tensor(
            &image,
            TensorLayout::Nhwc,
            ColorOrder::Rgb,
            Normalization::Centered,
        );
        assert_eq!(
            centered.iter().copied().collect::<Vec<_>>(),
            [1.0, 0.0, -127.0 / 128.0]
        );

        let mean_std = Normalization::MeanStd {
            mean: [0.0, 0.5, 1.0],
            std: [1.0, 0.5, 0.25],
        };
        // BGR: the model's channel 0 is blue (0), 1 green (127), 2 red (255).
        let tensor = to_tensor(&image, TensorLayout::Nchw, ColorOrder::Bgr, mean_std);
        let values: Vec<f32> = tensor.iter().copied().collect();
        assert!((values[0] - 0.0).abs() < 1e-6);
        assert!((values[1] - (127.0 / 255.0 - 0.5) / 0.5).abs() < 1e-6);
        assert!((values[2] - 0.0).abs() < 1e-6);
    }

    #[test]
    fn prepare_gives_the_model_size() {
        let image = DynamicImage::ImageRgb8(RgbImage::from_pixel(30, 20, RED));
        let mut description = super::super::ModelDescription::custom("test", false, false);
        let tensor = prepare(&image, &description, 8).unwrap();
        assert_eq!(tensor.shape(), &[1, 8, 8, 3]);
        description.layout = TensorLayout::Nchw;
        let tensor = prepare(&image, &description, 8).unwrap();
        assert_eq!(tensor.shape(), &[1, 3, 8, 8]);
    }
}
