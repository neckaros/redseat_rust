//! Display P3 photos (iPhones, recent cameras) turned into sRGB for the formats that
//! cannot say they are P3.
//!
//! The AVIF encoder (`ravif`) always marks its files sRGB and drops the ICC profile,
//! and the WebP encoder writes none: P3 pixels saved as they are look dull and cool
//! everywhere. [`ImageAndProfile::into_srgb`] converts them first. JPEG and PNG keep
//! the profile instead, so viewers that can show P3 still do.
//!
//! The same conversion as the desktop app's (`redseat-gpui`, `images.rs`).

use std::sync::LazyLock;

use image::DynamicImage;

use super::ImageAndProfile;

/// `colour_primaries` of Display P3 (SMPTE EG 432-1: P3 with a D65 white), as libheif
/// reports it from an `nclx` colour box.
pub const P3_PRIMARIES: &str = "12";

impl ImageAndProfile {
    /// The image with sRGB pixels: converted when its profile is Display P3, then
    /// without that profile. Other profiles are kept as they are.
    pub fn into_srgb(self) -> ImageAndProfile {
        match &self.profile {
            Some(profile) if icc_is_p3(profile) => ImageAndProfile {
                image: p3_to_srgb(self.image),
                profile: None,
            },
            _ => self,
        }
    }
}

/// Whether an ICC profile has the Display P3 primaries: its red, green and blue
/// colorants (`rXYZ`, `gXYZ`, `bXYZ`, adapted to D50 as in any ICC profile), whatever
/// its name.
pub fn icc_is_p3(icc: &[u8]) -> bool {
    const P3: [(&[u8; 4], [f64; 3]); 3] = [
        (b"rXYZ", [0.5151, 0.2412, -0.0011]),
        (b"gXYZ", [0.2920, 0.6922, 0.0419]),
        (b"bXYZ", [0.1571, 0.0666, 0.7841]),
    ];
    P3.iter().all(|(tag, expected)| {
        icc_xyz(icc, tag).is_some_and(|xyz| {
            xyz.iter()
                .zip(expected)
                .all(|(value, expected)| (value - expected).abs() < 0.005)
        })
    })
}

/// The value of an ICC tag of type `XYZ ` (signature, 4 reserved bytes, then X, Y
/// and Z in s15.16).
fn icc_xyz(icc: &[u8], tag: &[u8; 4]) -> Option<[f64; 3]> {
    let u32_at = |bytes: &[u8], at: usize| -> Option<u32> {
        Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
    };
    // The tag table follows the 128-byte header: a count, then 12 bytes a tag
    // (signature, offset, size).
    let count = u32_at(icc, 128)? as usize;
    let entry = (0..count.min(256))
        .map(|ix| 132 + ix * 12)
        .find(|&at| icc.get(at..at + 4) == Some(&tag[..]))?;
    let data = icc.get(u32_at(icc, entry + 4)? as usize..)?;
    if data.get(..4)? != b"XYZ " {
        return None;
    }
    let fixed = |at: usize| Some(f64::from(u32_at(data, at)? as i32) / 65536.0);
    Some([fixed(8)?, fixed(12)?, fixed(16)?])
}

/// Bits of the linear light values the conversion works in.
const LINEAR_BITS: u32 = 14;
const LINEAR_MAX: i32 = (1 << LINEAR_BITS) - 1;

/// Tables to turn Display P3 pixels into sRGB. Both use the sRGB transfer curve, so
/// only the primaries change, by a 3×3 matrix in linear light. Colours sRGB cannot
/// show are clipped.
struct P3ToSrgb {
    /// 8-bit encoded value to linear light, out of [`LINEAR_MAX`].
    to_linear: [i32; 256],
    /// Linear light, out of [`LINEAR_MAX`], to its 8-bit sRGB value.
    to_srgb: Box<[u8; LINEAR_MAX as usize + 1]>,
    /// P3 to sRGB in linear light, in 1/4096: rows red, green, blue of the result.
    matrix: [[i32; 3]; 3],
}

static P3_TO_SRGB: LazyLock<P3ToSrgb> = LazyLock::new(|| {
    let decode = |v: f64| {
        if v <= 0.04045 {
            v / 12.92
        } else {
            ((v + 0.055) / 1.055).powf(2.4)
        }
    };
    let encode = |v: f64| {
        if v <= 0.003_130_8 {
            v * 12.92
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        }
    };
    let linear_max = f64::from(LINEAR_MAX);
    let to_linear = std::array::from_fn(|v| (decode(v as f64 / 255.0) * linear_max).round() as i32);
    let to_srgb = Box::new(std::array::from_fn(|v| {
        (encode(v as f64 / linear_max) * 255.0).round() as u8
    }));
    let exact: [[f64; 3]; 3] = [
        [1.224_940_1, -0.224_940_4, 0.0],
        [-0.042_056_9, 1.042_057_1, 0.0],
        [-0.019_637_6, -0.078_636_1, 1.098_273_5],
    ];
    let mut matrix = exact.map(|row| row.map(|c| (c * 4096.0).round() as i32));
    // Each row sums to 4096 exactly once rounded, so greys stay grey.
    for (ix, row) in matrix.iter_mut().enumerate() {
        row[ix] += 4096 - row.iter().sum::<i32>();
    }
    P3ToSrgb {
        to_linear,
        to_srgb,
        matrix,
    }
});

/// A Display P3 image in sRGB, in 8 bits a channel. Greys are the same in both, so
/// grey images are kept as they are.
pub fn p3_to_srgb(image: DynamicImage) -> DynamicImage {
    match image {
        DynamicImage::ImageLuma8(_)
        | DynamicImage::ImageLumaA8(_)
        | DynamicImage::ImageLuma16(_)
        | DynamicImage::ImageLumaA16(_) => image,
        DynamicImage::ImageRgb8(mut rgb) => {
            convert_pixels(&mut rgb, 3);
            DynamicImage::ImageRgb8(rgb)
        }
        DynamicImage::ImageRgba8(mut rgba) => {
            convert_pixels(&mut rgba, 4);
            DynamicImage::ImageRgba8(rgba)
        }
        other if other.color().has_alpha() => {
            p3_to_srgb(DynamicImage::ImageRgba8(other.into_rgba8()))
        }
        other => p3_to_srgb(DynamicImage::ImageRgb8(other.into_rgb8())),
    }
}

/// Converts RGB or RGBA pixels (`channels` a pixel) in place. Alpha is kept.
fn convert_pixels(pixels: &mut [u8], channels: usize) {
    let tables = &*P3_TO_SRGB;
    for px in pixels.chunks_exact_mut(channels) {
        let [r, g, b] = [px[0], px[1], px[2]].map(|c| tables.to_linear[usize::from(c)]);
        for (channel, row) in px.iter_mut().zip(&tables.matrix) {
            let v = (row[0] * r + row[1] * g + row[2] * b + 2048) >> 12;
            *channel = tables.to_srgb[v.clamp(0, LINEAR_MAX) as usize];
        }
    }
}

#[cfg(test)]
mod tests {
    use image::{Rgb, RgbImage, Rgba, RgbaImage};

    use super::*;

    /// An ICC profile with only these colorants (`XYZ ` tags).
    fn icc(colorants: [[f64; 3]; 3]) -> Vec<u8> {
        let mut bytes = vec![0; 128];
        bytes.extend_from_slice(&3u32.to_be_bytes());
        for (ix, tag) in [b"rXYZ", b"gXYZ", b"bXYZ"].iter().enumerate() {
            bytes.extend_from_slice(*tag);
            bytes.extend_from_slice(&(168 + 20 * ix as u32).to_be_bytes());
            bytes.extend_from_slice(&20u32.to_be_bytes());
        }
        for xyz in colorants {
            bytes.extend_from_slice(b"XYZ \0\0\0\0");
            for v in xyz {
                bytes.extend_from_slice(&((v * 65536.0).round() as i32).to_be_bytes());
            }
        }
        bytes
    }

    const P3: [[f64; 3]; 3] = [
        [0.5151, 0.2412, -0.0011],
        [0.2920, 0.6922, 0.0419],
        [0.1571, 0.0666, 0.7841],
    ];
    const SRGB: [[f64; 3]; 3] = [
        [0.4361, 0.2225, 0.0139],
        [0.3851, 0.7169, 0.0971],
        [0.1431, 0.0606, 0.7141],
    ];

    #[test]
    fn reads_display_p3_from_icc_profiles() {
        assert!(icc_is_p3(&icc(P3)));
        assert!(!icc_is_p3(&icc(SRGB)));
        assert!(!icc_is_p3(&icc(P3)[..150]));
        assert!(!icc_is_p3(b""));
    }

    fn convert(rgba: [u8; 4]) -> [u8; 4] {
        let image = RgbaImage::from_pixel(1, 1, Rgba(rgba));
        p3_to_srgb(DynamicImage::ImageRgba8(image))
            .to_rgba8()
            .get_pixel(0, 0)
            .0
    }

    #[test]
    fn turns_display_p3_into_srgb() {
        // Pure P3 red, green and blue clip to the sRGB ones; alpha is kept.
        assert_eq!(convert([255, 0, 0, 128]), [255, 0, 0, 128]);
        assert_eq!(convert([0, 255, 0, 255]), [0, 255, 0, 255]);
        assert_eq!(convert([0, 0, 255, 255]), [0, 0, 255, 255]);
        // Greys stay grey, all of them.
        for v in 0..=255 {
            assert_eq!(convert([v, v, v, 255]), [v, v, v, 255]);
        }
        // A muted P3 red is a stronger sRGB red: (200, 100, 50) is about
        // (215, 93, 31) (the exact matrix in floating point).
        let [r, g, b, _] = convert([200, 100, 50, 255]);
        assert!(r.abs_diff(215) <= 1 && g.abs_diff(93) <= 1 && b.abs_diff(31) <= 1);
        // RGB without alpha, and 16-bit RGB, give the same.
        let rgb = DynamicImage::ImageRgb8(RgbImage::from_pixel(2, 2, Rgb([200, 100, 50])));
        assert_eq!(p3_to_srgb(rgb).to_rgb8().get_pixel(1, 1).0, [r, g, b]);
        let rgb16 = DynamicImage::ImageRgb16(image::ImageBuffer::from_pixel(
            1,
            1,
            Rgb([200 * 257u16, 100 * 257, 50 * 257]),
        ));
        assert_eq!(p3_to_srgb(rgb16).to_rgb8().get_pixel(0, 0).0, [r, g, b]);
    }

    #[test]
    fn converts_only_display_p3_profiles() {
        let pixel = Rgba([200, 100, 50, 255]);
        let image = |profile: Option<Vec<u8>>| ImageAndProfile {
            image: DynamicImage::ImageRgba8(RgbaImage::from_pixel(1, 1, pixel)),
            profile,
        };
        let p3 = image(Some(icc(P3))).into_srgb();
        assert!(p3.profile.is_none());
        assert_ne!(p3.image.to_rgba8().get_pixel(0, 0), &pixel);
        let srgb = image(Some(icc(SRGB))).into_srgb();
        assert_eq!(srgb.profile, Some(icc(SRGB)));
        assert_eq!(srgb.image.to_rgba8().get_pixel(0, 0), &pixel);
        let none = image(None).into_srgb();
        assert_eq!(none.image.to_rgba8().get_pixel(0, 0), &pixel);
    }
}
