use core::fmt;
use std::{
    fs::{File, remove_file},
    io::{Cursor, Seek, Write},
    num::ParseIntError,
    path::PathBuf,
    process::Stdio,
    str::{FromStr, from_utf8},
};

use chrono::{TimeZone, Utc};
use exif::{In, Tag};
use image::{ColorType, DynamicImage, ExtendedColorType, ImageDecoder, ImageEncoder, ImageFormat};
use image_magick::Image;
use serde::{Deserialize, Serialize};
use serde_with::{DisplayFromStr, serde_as};
use strum_macros::{Display, EnumIter, EnumString};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    process::{Child, Command},
};
use tokio_util::{compat::TokioAsyncReadCompatExt, io::SyncIoBridge};

use derive_more::From;
use webp::WebPEncodingError;
use which::which;

use libheif_sys as lh;

use crate::{
    Error,
    domain::media::MediaForUpdate,
    error::{RsError, RsResult},
    plugins::sources::AsyncReadPinBox,
    server::get_config,
    tools::convert::jxl::{is_jxl, read_jxl_file_to_image},
};

use self::image_magick::ImageMagickInfo;

use super::convert::{
    heic::{read_heic_file_to_image, read_heic_infos},
    raw::is_raw,
};

pub mod color;
pub mod image_magick;

pub type ImageResult<T> = core::result::Result<T, ImageError>;

pub static IMAGES_MIME_FULL_BROWSER_SUPPORT: [&str; 5] = [
    "image/jpeg",
    "image/gif",
    "image/png",
    "image/avif",
    "image/webp",
];

pub use crate::domain::image::ImageSize;

/// The format of every image the server makes and stores: media thumbnails, posters,
/// portraits, faces, the entity image cache. Lossy WebP, see [`save_image_native`].
pub const STORED_IMAGE_FORMAT: ImageFormat = ImageFormat::WebP;
/// WebP quality of media thumbnails and of resized copies (512 pixels).
pub const THUMB_QUALITY: u16 = 55;
/// WebP quality of posters, backdrops, logos and other images of books, movies,
/// series and channels, kept at their own size.
pub const POSTER_QUALITY: u16 = 65;
/// WebP quality of face crops and of the entity image cache.
pub const PORTRAIT_QUALITY: u16 = 70;

#[serde_as]
#[derive(Debug, Serialize, strum_macros::AsRefStr, From)]
pub enum ImageError {
    Error,
    FfmpegError,

    UnableToEncodeWebp(String),

    #[from]
    Io(#[serde_as(as = "DisplayFromStr")] std::io::Error),

    #[from]
    RsImageError(#[serde_as(as = "DisplayFromStr")] image::ImageError),
}

impl From<WebPEncodingError> for ImageError {
    fn from(_error: WebPEncodingError) -> Self {
        ImageError::Error
    }
}

// region:    --- Error Boilerplate

impl core::fmt::Display for ImageError {
    fn fmt(&self, fmt: &mut core::fmt::Formatter) -> core::result::Result<(), core::fmt::Error> {
        write!(fmt, "{self:?}")
    }
}

impl std::error::Error for ImageError {}

pub fn has_image_magick() -> bool {
    which("magick").is_ok()
}

pub struct ImageCommandBuilder {
    cmd: Command,
}

impl ImageCommandBuilder {
    pub fn image_format_to_extension(format: &ImageFormat) -> String {
        format.extensions_str().concat()
    }
    pub fn new() -> Self {
        let mut cmd = Command::new("magick");
        cmd.arg("-");
        Self { cmd }
    }

    pub fn set_quality(&mut self, quality: u16) -> &mut Self {
        self.cmd.arg("-quality").arg(quality.to_string());
        self
    }

    pub fn auto_orient(&mut self) -> &mut Self {
        self.cmd.arg("-auto-orient");
        self
    }

    /// Ex: 500x500^
    pub fn set_size(&mut self, size: &str) -> &mut Self {
        self.cmd.arg("-resize").arg(size);
        self
    }

    pub async fn infos<'a, R>(&mut self, reader: &'a mut R) -> RsResult<Vec<ImageMagickInfo>>
    where
        R: AsyncRead + Unpin + ?Sized,
    {
        let mut cmd = self
            .cmd
            .arg("json:-")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()?;

        if let Some(mut stdin) = cmd.stdin.take() {
            tokio::io::copy(reader, &mut stdin).await?;
        }
        let output = cmd.wait_with_output().await?;

        let str = from_utf8(&output.stdout)
            .map_err(|e| Error::Error(format!("Unable to parse output to string: {:?}", e)))?;

        let info: Vec<ImageMagickInfo> = serde_json::from_str(str)?;

        //writer.write_all(&output.stdout).await?;
        Ok(info)
    }

    pub async fn run<'a, R>(&mut self, format: &str, reader: &'a mut R) -> ImageResult<Vec<u8>>
    where
        R: AsyncRead + Unpin + ?Sized,
    {
        let mut cmd = self
            .cmd
            .arg(format!("{}:-", format))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        if let Some(mut stdin) = cmd.stdin.take() {
            tokio::io::copy(reader, &mut stdin).await?;
        }
        let output = cmd.wait_with_output().await?;

        //writer.write_all(&output.stdout).await?;
        Ok(output.stdout)
    }
}

fn is_heic(data: &[u8]) -> bool {
    // Check if the data is large enough to contain the magic bytes
    if data.len() < 12 {
        return false;
    }

    // HEIC magic bytes typically start at offset 4
    let magic = &data[4..12];
    //println!("Magic: {:?}", magic);
    matches!(magic, b"ftypheic" | b"ftypheix" | b"ftypmif1" | b"ftypmsf1")
}
pub(crate) fn is_avif(data: &[u8]) -> bool {
    // Check if the data is large enough to contain the magic bytes
    if data.len() < 12 {
        return false;
    }
    // HEIC magic bytes typically start at offset 4
    let magic = &data[4..12];
    matches!(magic, b"ftypavif" | b"ftypavis")
}

/// Bytes [`image_mime`] needs to recognize an image.
pub const IMAGE_MIME_SNIFF_LEN: usize = 16;

/// The media type of the image in `data`, read from its first bytes, whatever its
/// file is named.
pub fn image_mime(data: &[u8]) -> Option<&'static str> {
    if data.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if data.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        Some("image/png")
    } else if data.starts_with(b"GIF8") {
        Some("image/gif")
    } else if data.len() >= 12 && &data[0..4] == b"RIFF" && &data[8..12] == b"WEBP" {
        Some("image/webp")
    } else if is_avif(data) {
        Some("image/avif")
    } else if is_heic(data) {
        Some("image/heic")
    } else if is_jxl(data) {
        Some("image/jxl")
    } else {
        None
    }
}

/// The file extension of an image media type from [`image_mime`].
pub fn image_mime_extension(mime: &str) -> &'static str {
    match mime {
        "image/jpeg" => "jpg",
        "image/png" => "png",
        "image/gif" => "gif",
        "image/webp" => "webp",
        "image/avif" => "avif",
        "image/heic" => "heic",
        "image/jxl" => "jxl",
        _ => "bin",
    }
}

/// Gives `reader` the media type of the bytes it holds instead of the one its file
/// name suggests, and a file name with the matching extension. It reads the first
/// bytes and puts them back in front of the stream.
pub async fn with_sniffed_image_mime(
    mut reader: crate::plugins::sources::FileStreamResult<AsyncReadPinBox>,
) -> RsResult<crate::plugins::sources::FileStreamResult<AsyncReadPinBox>> {
    let mut head = Vec::with_capacity(IMAGE_MIME_SNIFF_LEN);
    let mut chunk = [0u8; IMAGE_MIME_SNIFF_LEN];
    while head.len() < IMAGE_MIME_SNIFF_LEN {
        let read = reader
            .stream
            .read(&mut chunk[..IMAGE_MIME_SNIFF_LEN - head.len()])
            .await?;
        if read == 0 {
            break;
        }
        head.extend_from_slice(&chunk[..read]);
    }
    let mime = image_mime(&head);
    reader.mime = Some(mime.unwrap_or("application/octet-stream").to_string());
    if let (Some(mime), Some(name)) = (mime, reader.name.as_mut()) {
        let stem = std::path::Path::new(name.as_str())
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_else(|| name.clone());
        *name = format!("{}.{}", stem, image_mime_extension(mime));
    }
    reader.stream = Box::pin(Cursor::new(head).chain(reader.stream));
    Ok(reader)
}
#[derive(Default, Debug, Clone)]
pub struct ImageAndProfile {
    pub image: DynamicImage,
    pub profile: Option<Vec<u8>>,
}

pub fn read_avif(data: Vec<u8>) -> RsResult<ImageAndProfile> {
    let mut reader = image::io::Reader::new(Cursor::new(data));
    reader.set_format(ImageFormat::Avif);
    let mut decoder = reader.into_decoder()?;
    let orientation = decoder.orientation();
    let profile = decoder.icc_profile().ok().flatten();
    let mut image = DynamicImage::from_decoder(decoder)?;
    if let Ok(orientation) = orientation {
        image.apply_orientation(orientation);
    }
    Ok(ImageAndProfile { image, profile })
}

pub fn read_guess(data: Vec<u8>) -> RsResult<ImageAndProfile> {
    let mut decoder = image::io::Reader::new(Cursor::new(data))
        .with_guessed_format()?
        .into_decoder()?;
    let orientation = decoder.orientation();
    let profile = decoder.icc_profile().ok().flatten();
    let mut image = DynamicImage::from_decoder(decoder)?;
    if let Ok(orientation) = orientation {
        image.apply_orientation(orientation);
    }
    Ok(ImageAndProfile { image, profile })
}

pub async fn reader_to_image<R>(reader: &mut R) -> RsResult<ImageAndProfile>
where
    R: AsyncRead + Unpin + ?Sized,
{
    let mut data = Vec::new();
    let mut reader = tokio::io::BufReader::new(reader);
    reader.read_to_end(&mut data).await?;
    let heic = is_heic(&data);
    let avif = is_avif(&data);
    let raw = is_raw(&data);
    let image = if heic {
        let result = tokio::task::spawn_blocking(move || read_heic_file_to_image(&data)).await?;
        result?
    } else if avif {
        tokio::task::spawn_blocking(move || read_avif(data)).await??
    } else if is_jxl(&data) {
        tokio::task::spawn_blocking(move || read_jxl_file_to_image(&data)).await??
    } else {
        tokio::task::spawn_blocking(move || read_guess(data)).await??
    };

    Ok(image)
}

pub async fn resize_image_reader(
    reader: AsyncReadPinBox,
    size: u32,
    format: ImageFormat,
    quality: Option<u16>,
    fast: bool,
) -> RsResult<Vec<u8>> {
    let config = get_config().await;

    let data = if config.imagesUseIm {
        resize_image_reader_im(reader, size, format, quality).await?
    } else {
        resize_image_reader_native(reader, size, format, quality, fast).await?
    };

    Ok(data)
}

/// The image [`resize_image_reader`] encodes, before it is encoded.
pub async fn resize_image_reader_to_image(
    reader: AsyncReadPinBox,
    size: u32,
) -> RsResult<DynamicImage> {
    let config = get_config().await;

    if config.imagesUseIm {
        // What it encoded before stored images moved to WebP: the embeddings read these pixels.
        let data = resize_image_reader_im(reader, size, ImageFormat::Avif, None).await?;
        Ok(tokio::task::spawn_blocking(move || image::load_from_memory(&data)).await??)
    } else {
        Ok(resized_image_native(reader, size).await?.image)
    }
}

async fn resized_image_native(mut reader: AsyncReadPinBox, size: u32) -> RsResult<ImageAndProfile> {
    let mut image = reader_to_image(&mut reader).await?;
    let width = image.image.width();
    let height = image.image.height();
    if (width as f64) / (height as f64) < 0.25 {
        let square = image.image.crop(0, 0, width, width);
        image.image = square;
    }
    let scaled = resize(image.image, size).await?;
    image.image = scaled;
    Ok(image)
}

pub async fn resize_image_reader_native(
    reader: AsyncReadPinBox,
    size: u32,
    format: ImageFormat,
    quality: Option<u16>,
    fast: bool,
) -> RsResult<Vec<u8>> {
    let image = resized_image_native(reader, size).await?;
    tokio::task::spawn_blocking(move || save_image_native(image, format, quality, fast)).await?
}

pub async fn resize_image_reader_im(
    mut reader: AsyncReadPinBox,
    size: u32,
    format: ImageFormat,
    quality: Option<u16>,
) -> ImageResult<Vec<u8>> {
    let mut builder = ImageCommandBuilder::new();
    builder.auto_orient();
    builder.set_quality(quality.unwrap_or(80));
    builder.set_size(&format!("{}x{}^", size, size));
    let data = builder
        .run(
            &ImageCommandBuilder::image_format_to_extension(&format),
            &mut reader,
        )
        .await?;
    Ok(data)
}

pub async fn convert_image_reader(
    reader: AsyncReadPinBox,
    format: ImageFormat,
    quality: Option<u16>,
    fast: bool,
) -> RsResult<Vec<u8>> {
    let config = get_config().await;

    let data = if config.imagesUseIm {
        convert_image_reader_im(reader, format, quality, fast).await
    } else {
        convert_image_reader_native(reader, format, quality, fast).await
    };
    data
}

/// The image [`convert_image_reader`] encodes, before it is encoded.
pub async fn decode_image_reader(mut reader: AsyncReadPinBox) -> RsResult<DynamicImage> {
    let config = get_config().await;

    if config.imagesUseIm {
        decode_image_reader_im(reader).await
    } else {
        Ok(reader_to_image(&mut reader).await?.image)
    }
}

async fn decode_image_reader_im(mut reader: AsyncReadPinBox) -> RsResult<DynamicImage> {
    let mut source = Vec::new();
    reader.read_to_end(&mut source).await?;
    let converted = convert_image_reader_im(
        Box::pin(Cursor::new(source.clone())),
        ImageFormat::Png,
        None,
        true,
    )
    .await?;
    converted_or_native_image(converted, &source).await
}

/// The image ImageMagick `converted` a `source` to, or the source read natively when
/// ImageMagick gave nothing readable. It gives back the same nothing for a file that
/// is broken and when it is broken itself: the native read tells which, with the
/// image of a file that was fine or an error that names the format of a broken one.
async fn converted_or_native_image(converted: Vec<u8>, source: &[u8]) -> RsResult<DynamicImage> {
    match tokio::task::spawn_blocking(move || image::load_from_memory(&converted)).await? {
        Ok(image) => Ok(image),
        Err(_) => Ok(reader_to_image(&mut &*source).await?.image),
    }
}

pub async fn convert_image_reader_im(
    mut reader: AsyncReadPinBox,
    format: ImageFormat,
    quality: Option<u16>,
    fast: bool,
) -> RsResult<Vec<u8>> {
    let mut builder = ImageCommandBuilder::new();
    builder.auto_orient();
    builder.set_quality(quality.unwrap_or(80));
    let data = builder
        .run(
            &ImageCommandBuilder::image_format_to_extension(&format),
            &mut reader,
        )
        .await?;

    Ok(data)
}

pub async fn convert_image_reader_native(
    mut reader: AsyncReadPinBox,
    format: ImageFormat,
    quality: Option<u16>,
    fast: bool,
) -> RsResult<Vec<u8>> {
    let image = reader_to_image(&mut reader).await?;
    tokio::task::spawn_blocking(move || save_image_native(image, format, quality, fast)).await?
}

/// Encodes `image` to `format`. JPEG and PNG carry its ICC profile; the other formats
/// carry none, so a Display P3 image is turned into sRGB first (see [`color`]).
pub fn save_image_native(
    image: ImageAndProfile,
    format: ImageFormat,
    quality: Option<u16>,
    _fast: bool,
) -> RsResult<Vec<u8>> {
    let image = if matches!(format, ImageFormat::Jpeg | ImageFormat::Png) {
        image
    } else {
        image.into_srgb()
    };
    let data = if format == ImageFormat::WebP {
        // The encoder takes 8 bits RGB or RGBA only: a frame of a 10-bit video has 16 bits
        // a channel, a gray picture one channel.
        let pixels = match image.image {
            DynamicImage::ImageRgb8(_) | DynamicImage::ImageRgba8(_) => image.image,
            other if other.color().has_alpha() => DynamicImage::ImageRgba8(other.into_rgba8()),
            other => DynamicImage::ImageRgb8(other.into_rgb8()),
        };
        webp::Encoder::from_image(&pixels)
            .map_err(|e| ImageError::UnableToEncodeWebp(e.into()))?
            .encode_simple(false, quality.unwrap_or(80) as f32)?
            .to_vec()
    } else {
        let mut buffer = Cursor::new(Vec::new());
        let width = image.image.width();
        let height = image.image.height();

        if format == ImageFormat::Avif {
            return Err(RsError::Error(
                "Native AVIF encoding is not supported".to_string(),
            ));
        } else if format == ImageFormat::Jpeg {
            // JPEG has no alpha and 8 bits a channel only.
            let pixels = match image.image {
                DynamicImage::ImageLuma8(_) | DynamicImage::ImageRgb8(_) => image.image,
                other => DynamicImage::ImageRgb8(other.into_rgb8()),
            };
            let color = pixels.color();
            let mut encoder = image::codecs::jpeg::JpegEncoder::new_with_quality(
                &mut buffer,
                quality.unwrap_or(80) as u8,
            );
            if let Some(profile) = image.profile {
                //println!("Setting icc profile {:?}", profile);
                let r = encoder.set_icc_profile(profile);
                //println!("result! {:?}", r);
            }
            encoder.write_image(&pixels.into_bytes(), width, height, color.into())?;
        } else if format == ImageFormat::Png {
            let mut encoder = image::codecs::png::PngEncoder::new(&mut buffer);
            if let Some(profile) = image.profile {
                //println!("Setting icc profile {:?}", profile);
                let r = encoder.set_icc_profile(profile);
                //println!("result! {:?}", r);
            }
            image.image.write_with_encoder(encoder)?;
        } else {
            image.image.write_to(&mut buffer, format)?;
        }
        buffer.into_inner()
    };
    Ok(data)
}

async fn resize(image: DynamicImage, size: u32) -> RsResult<DynamicImage> {
    let result = tokio::task::spawn_blocking(move || image.thumbnail(size, size)).await?;
    Ok(result)
}

#[derive(Default, Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExifInfos {
    pub colorspace: Option<String>,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub orientation: Option<String>,
    pub focal: Option<u32>,
    pub model: Option<String>,
    pub lat: Option<f64>,
    pub long: Option<f64>,
    pub date: Option<i64>,
}

pub async fn image_infos<R>(reader: &mut R) -> RsResult<MediaForUpdate>
where
    R: AsyncRead + Unpin + ?Sized,
{
    let config = get_config().await;

    let mut data = if config.imagesUseIm {
        image_infos_im(reader).await
    } else {
        image_infos_native(reader).await
    }?;
    if data.mp.is_none() {
        if let (Some(width), Some(height)) = (data.width, data.height) {
            data.mp = Some(u32::from(width * height / 1000000));
        }
    }

    Ok(data)
}

pub async fn image_infos_native<R>(reader: &mut R) -> RsResult<MediaForUpdate>
where
    R: AsyncRead + Unpin + ?Sized,
{
    let mut data = Vec::new();
    let mut reader = tokio::io::BufReader::new(reader);
    reader.read_to_end(&mut data).await?;

    let exifreader = exif::Reader::new();

    let mut update = MediaForUpdate::default();

    let mut asyncbufreader = tokio::io::BufReader::new(std::io::Cursor::new(&data));
    let image = reader_to_image(&mut asyncbufreader).await;
    if let Ok(image) = image {
        update.width = Some(image.image.width());
        update.height = Some(image.image.height());
    }

    let mut bufreader = std::io::BufReader::new(std::io::Cursor::new(data));

    //update.orientation = exif.get_field(Tag::Orientation, In::PRIMARY).map(|f| f.display_value().to_string());
    let exif = exifreader.read_from_container(&mut bufreader);
    if let Ok(exif) = exif {
        for field in exif.fields() {
            match field.tag {
                Tag::Model => {
                    if let exif::Value::Ascii(_) = field.value {
                        let string_value =
                            format!("{}", field.value.display_as(field.tag)).replace("\"", "");
                        update.model = Some(string_value);
                    }
                }

                Tag::Orientation => {
                    if let exif::Value::Short(ref orientation) = field.value {
                        update.orientation = orientation.first().map(|i| i.to_owned() as u8);
                    }
                }

                Tag::FocalLengthIn35mmFilm => {
                    if let exif::Value::Short(ref x) = field.value {
                        update.focal = x.first().map(|i| i.to_owned().into());
                    }
                }

                Tag::DateTimeOriginal | Tag::DateTime => {
                    if let exif::Value::Ascii(_) = field.value {
                        let string_value = format!("{}", field.value.display_as(field.tag));
                        update.created = Some(
                            Utc.datetime_from_str(string_value.as_str(), "%F %T")?
                                .timestamp_millis(),
                        );
                    }
                }
                Tag::PixelXDimension => {
                    if let exif::Value::Long(ref x) = field.value {
                        update.width = x.first().map(|i| i.to_owned().into());
                    }
                }
                Tag::PixelYDimension => {
                    if let exif::Value::Long(ref x) = field.value {
                        update.height = x.first().map(|i| i.to_owned().into());
                    }
                }
                Tag::PhotographicSensitivity => {
                    if let exif::Value::Short(ref x) = field.value {
                        update.iso = x.first().map(|i| i.to_owned().into());
                    }
                }
                Tag::ExposureTime => {
                    if let exif::Value::Rational(ref x) = field.value {
                        update.sspeed = x.first().map(|i| format!("{}/{}", i.num, i.denom));
                    }
                }
                Tag::FNumber => {
                    if let exif::Value::Rational(ref x) = field.value {
                        update.f_number = x
                            .first()
                            .map(|i| ((i.num as f64 / i.denom as f64) * 1000.0).round() / 1000.0);
                    }
                }
                _ => {}
            }
        }
        let gps = exif_gps(&exif);
        update.lat = gps.lat;
        update.long = gps.long;
    }
    // for f in exif.fields() {
    //     println!("{} {}: {} ({})",
    //                 f.tag, f.ifd_num, f.display_value().with_unit(&exif), f.display_value());
    // }
    let data = bufreader.get_ref().get_ref();
    if (is_heic(data)) {
        let infos = read_heic_infos(data)?;
        update.icc = infos.profile_name;
    }

    Ok(update)
}

pub async fn image_infos_im<R>(reader: &mut R) -> RsResult<MediaForUpdate>
where
    R: AsyncRead + Unpin + ?Sized,
{
    let images_infos = ImageCommandBuilder::new().infos(reader).await?;
    let mut update = MediaForUpdate::default();
    if let Some(infos) = images_infos.first() {
        update.width = Some(infos.image.geometry.width);
        update.height = Some(infos.image.geometry.height);
        update.orientation = infos.image.orientation();
        update.iso = infos.image.iso();
        update.focal = infos.image.focal();
        update.f_number = infos.image.f_number();
        update.model = infos.image.properties.exif_model.clone();
        update.sspeed = infos.image.properties.exif_exposure_time.clone();
        update.icc = infos.image.properties.icc_description.clone();
        update.created = infos.image.created();

        if let Some(color_space) = &infos.image.colorspace {
            update.color_space = Some(color_space.clone());
        }
    }

    Ok(update)
}

/// A GPS position read from EXIF, each coordinate signed by its reference: south of
/// the equator a negative latitude, west of Greenwich a negative longitude.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ExifGps {
    pub lat: Option<f64>,
    pub long: Option<f64>,
}

/// The position of an EXIF block. The references (`GPSLatitudeRef` "N" or "S",
/// `GPSLongitudeRef` "E" or "W") are looked up by tag, so their order among the
/// fields does not matter. A coordinate without a reference is taken as north or east.
pub fn exif_gps(exif: &exif::Exif) -> ExifGps {
    let coordinate = |value: Tag, reference: Tag, negative: u8, max: f64| {
        let field = exif.get_field(value, In::PRIMARY)?;
        let exif::Value::Rational(ref dms) = field.value else {
            return None;
        };
        let magnitude = to_decimal_coordinate(dms).filter(|value| *value <= max)?;
        let negative = exif
            .get_field(reference, In::PRIMARY)
            .and_then(|field| coordinate_reference(&field.value))
            == Some(negative);
        Some(if negative { -magnitude } else { magnitude })
    };
    ExifGps {
        lat: coordinate(Tag::GPSLatitude, Tag::GPSLatitudeRef, b'S', 90.0),
        long: coordinate(Tag::GPSLongitude, Tag::GPSLongitudeRef, b'W', 180.0),
    }
}

/// The letter of a GPS reference field ("N", "S", "E" or "W"), upper case.
fn coordinate_reference(value: &exif::Value) -> Option<u8> {
    let exif::Value::Ascii(ref strings) = *value else {
        return None;
    };
    strings
        .first()
        .and_then(|string| string.iter().find(|c| !c.is_ascii_whitespace()))
        .map(u8::to_ascii_uppercase)
}

/// Degrees, minutes and seconds to degrees. The minutes and seconds may be missing
/// (some writers give degrees only); nothing, a zero denominator or a negative value
/// is no coordinate.
fn to_decimal_coordinate(dms: &[exif::Rational]) -> Option<f64> {
    let (degrees, rest) = dms.split_first()?;
    let part = |index: usize| rest.get(index).map_or(0.0, exif::Rational::to_f64);
    let value = degrees.to_f64() + part(0) / 60.0 + part(1) / 3600.0;
    (value.is_finite() && value >= 0.0).then_some(value)
}

/// What the EXIF of the start of a file tells of its position.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ExifGpsRead {
    /// The EXIF block was read: its position, if it has one.
    Read(ExifGps),
    /// The file has no EXIF block, or is of a format whose EXIF is not read (GIF,
    /// BMP, JPEG XL...): reading more of it would tell nothing.
    NoExif,
    /// The bytes given end before the EXIF block does (or before the file says where
    /// it is), or no EXIF block is in them: the rest of the file may tell.
    Truncated,
}

/// The bytes the EXIF reader looks at to tell the format of a file.
const EXIF_FORMAT_BYTES: usize = 4096;

/// Reads only the position from the EXIF of a file, or of the start of a file, without
/// decoding the picture. JPEG, HEIF (HEIC, AVIF), PNG, WebP and TIFF based files.
/// `whole` says whether `bytes` are the whole file: in a part, an EXIF block not found
/// may lie further (a HEIF whose `meta` box comes after its pictures, a chunk ending
/// exactly at the end of the part).
pub fn read_exif_gps(bytes: &[u8], whole: bool) -> ExifGpsRead {
    match exif::Reader::new().read_from_container(&mut Cursor::new(bytes)) {
        Ok(exif) => ExifGpsRead::Read(exif_gps(&exif)),
        // Nothing more to read: no EXIF block, or a broken one.
        Err(_) if whole => ExifGpsRead::NoExif,
        // The format is told from the first bytes only: once the reader has them, more
        // would not make it readable.
        Err(exif::Error::InvalidFormat("Unknown image format"))
            if bytes.len() >= EXIF_FORMAT_BYTES =>
        {
            ExifGpsRead::NoExif
        }
        Err(_) => ExifGpsRead::Truncated,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    /// The mean of each channel, red, green and blue.
    fn mean_rgb(image: &DynamicImage) -> [f64; 3] {
        let rgb = image.to_rgb8();
        let mut sums = [0f64; 3];
        for px in rgb.pixels() {
            for (sum, value) in sums.iter_mut().zip(px.0) {
                *sum += f64::from(value);
            }
        }
        sums.map(|sum| sum / f64::from(rgb.width() * rgb.height()))
    }

    fn distance(a: [f64; 3], b: [f64; 3]) -> f64 {
        a.iter().zip(b).map(|(a, b)| (a - b).abs()).sum()
    }

    #[test]
    fn a_display_p3_photo_keeps_its_profile_in_jpeg_and_is_srgb_otherwise() {
        let heic = read_heic_file_to_image(include_bytes!("../../test_data/image.heic"))
            .expect("the HEIC fixture decodes");
        assert!(heic.profile.as_deref().is_some_and(color::icc_is_p3));
        // The photo's own profile, on a muted red that P3 to sRGB changes plainly
        // (about (215, 93, 31)).
        let small = ImageAndProfile {
            image: DynamicImage::ImageRgb8(image::RgbImage::from_pixel(
                64,
                64,
                image::Rgb([200, 100, 50]),
            )),
            profile: heic.profile,
        };
        let p3 = mean_rgb(&small.image);
        let srgb = mean_rgb(&color::p3_to_srgb(small.image.clone()));
        assert!(distance(p3, srgb) > 30.0);

        // JPEG keeps the pixels and the profile.
        let jpeg = save_image_native(small.clone(), ImageFormat::Jpeg, Some(95), true).unwrap();
        let mut decoder = image::codecs::jpeg::JpegDecoder::new(Cursor::new(&jpeg)).unwrap();
        let icc = decoder.icc_profile().unwrap();
        assert!(icc.as_deref().is_some_and(color::icc_is_p3));
        let jpeg = DynamicImage::from_decoder(decoder).unwrap();
        assert!(distance(mean_rgb(&jpeg), p3) < distance(mean_rgb(&jpeg), srgb));

        // WebP carries no profile: its pixels are sRGB.
        let encoded = save_image_native(small.clone(), ImageFormat::WebP, Some(95), true).unwrap();
        let decoded = image::load_from_memory_with_format(&encoded, ImageFormat::WebP).unwrap();
        let mean = mean_rgb(&decoded);
        assert!(
            distance(mean, srgb) < distance(mean, p3),
            "WebP: {mean:?} should be near {srgb:?}, not {p3:?}"
        );
        assert!(save_image_native(small, ImageFormat::Avif, Some(95), true).is_err());
    }

    #[test]
    fn a_picture_of_any_depth_or_channels_is_encoded_as_webp() {
        let color = DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
            64,
            64,
            image::Rgba([200, 100, 50, 128]),
        ));
        // Rgb16 is a frame of a 10-bit video, as FFmpeg writes it in a PNG.
        for (image, alpha) in [
            (DynamicImage::ImageRgb8(color.to_rgb8()), false),
            (DynamicImage::ImageRgba8(color.to_rgba8()), true),
            (DynamicImage::ImageRgb16(color.to_rgb16()), false),
            (DynamicImage::ImageRgba16(color.to_rgba16()), true),
            (DynamicImage::ImageLuma8(color.to_luma8()), false),
            (DynamicImage::ImageLumaA8(color.to_luma_alpha8()), true),
            (DynamicImage::ImageLuma16(color.to_luma16()), false),
            (DynamicImage::ImageLumaA16(color.to_luma_alpha16()), true),
        ] {
            let kind = image.color();
            let expected = mean_rgb(&image);
            let source = ImageAndProfile {
                image,
                profile: None,
            };
            let encoded = save_image_native(source, ImageFormat::WebP, Some(95), false)
                .unwrap_or_else(|error| panic!("{kind:?}: {error:?}"));
            let decoded = image::load_from_memory_with_format(&encoded, ImageFormat::WebP).unwrap();
            assert_eq!((decoded.width(), decoded.height()), (64, 64), "{kind:?}");
            assert_eq!(decoded.color().has_alpha(), alpha, "{kind:?}");
            let mean = mean_rgb(&decoded);
            assert!(
                distance(mean, expected) < 12.0,
                "{kind:?}: {mean:?} should be near {expected:?}"
            );
        }
    }

    #[tokio::test]
    async fn convert() {
        let source = PathBuf::from_str("test_data/image.jpg").expect("unable to set path");
        let target = PathBuf::from_str("test_data/image.avif").expect("unable to set path");
        if target.exists() {
            fs::remove_file(&target).expect("failed to remove existing result file");
        }
        //resize_image_path(&source, &target, 7680).await.unwrap()
        //convert_to_pipe("C:/Users/arnau/Downloads/IMG_5020.mov", None).await;
    }

    #[tokio::test]
    async fn info() {
        let source = PathBuf::from_str("test_data/image.jpg").expect("unable to set path");
        let mut file = tokio::fs::File::open(source).await.unwrap();
        let info = ImageCommandBuilder::new().infos(&mut file).await.unwrap();
        println!("INFOS: {:?}", info)
        //convert_to_pipe("C:/Users/arnau/Downloads/IMG_5020.mov", None).await;
    }

    fn reader(bytes: &[u8]) -> AsyncReadPinBox {
        Box::pin(Cursor::new(bytes.to_vec()))
    }

    fn png(image: &DynamicImage) -> Vec<u8> {
        let mut png = Cursor::new(Vec::new());
        image.write_to(&mut png, ImageFormat::Png).unwrap();
        png.into_inner()
    }

    fn colors(width: u32, height: u32) -> DynamicImage {
        DynamicImage::ImageRgb8(image::ImageBuffer::from_fn(width, height, |x, y| {
            image::Rgb([(x * 2) as u8, (y * 3) as u8, (x + y) as u8])
        }))
    }

    /// A PNG whose header says a bit depth that does not exist.
    fn broken_png() -> Vec<u8> {
        let mut broken = png(&colors(96, 64));
        broken[24] = 7;
        broken
    }

    fn names_png(error: &RsError) -> bool {
        use image::error::ImageFormatHint;
        matches!(
            error,
            RsError::Image(image::ImageError::Decoding(error))
                if error.format_hint() == ImageFormatHint::Exact(ImageFormat::Png)
        )
    }

    /// ImageMagick gives back nothing for a file it rejects and when it is broken
    /// itself: only the first is about the media, and the error must say so.
    #[tokio::test]
    async fn what_image_magick_gives_nothing_for_is_read_natively() {
        let image = colors(96, 64);
        let source = png(&image);

        // What ImageMagick converted is what is used.
        let converted = png(&colors(8, 8));
        let used = converted_or_native_image(converted, &source).await.unwrap();
        assert_eq!(used, colors(8, 8));

        // A file that is fine: ImageMagick is what failed.
        let read = converted_or_native_image(Vec::new(), &source)
            .await
            .unwrap();
        assert_eq!(read, image);

        // A broken file: its error names its format.
        let error = converted_or_native_image(Vec::new(), &broken_png())
            .await
            .unwrap_err();
        assert!(names_png(&error), "{error:?}");

        // Nothing was read: no format, the storage may be the cause.
        let error = converted_or_native_image(Vec::new(), &[])
            .await
            .unwrap_err();
        assert!(!names_png(&error), "{error:?}");
    }

    #[tokio::test]
    #[ignore = "needs ImageMagick"]
    async fn image_magick_decodes_and_names_the_format_of_what_it_rejects() {
        let image = colors(96, 64);
        let decoded = decode_image_reader_im(reader(&png(&image))).await.unwrap();
        assert_eq!(decoded.to_rgb8(), image.to_rgb8());

        let error = decode_image_reader_im(reader(&broken_png()))
            .await
            .unwrap_err();
        assert!(names_png(&error), "{error:?}");
    }

    /// Media embeddings take the decoded image where they used to decode the PNG:
    /// both must be the same pixels, or the stored vectors would change.
    #[tokio::test]
    async fn decoded_image_is_the_one_the_png_holds() {
        let mut sources: Vec<Vec<u8>> = ["face1.jpg", "image2.webp"]
            .iter()
            .map(|name| fs::read(format!("test_data/{name}")).unwrap())
            .collect();
        // A legacy AVIF thumbnail, decoded via dav1d (`avif-native`).
        sources.push(include_bytes!("../../test_data/sample_64x48.avif").to_vec());
        // What FFmpeg writes for a frame of a 10-bit video.
        sources.push(png(&DynamicImage::ImageRgb16(image::ImageBuffer::from_fn(
            640,
            360,
            |x, y| image::Rgb([(x * 100) as u16, (y * 180) as u16, ((x + y) * 65) as u16]),
        ))));
        // Tall enough to be cut to its top square before it is scaled.
        sources.push(png(&colors(60, 600)));

        for source in &sources {
            let encoded =
                resize_image_reader_native(reader(source), 512, ImageFormat::Png, None, false)
                    .await
                    .unwrap();
            let resized = resized_image_native(reader(source), 512).await.unwrap();
            assert_eq!(image::load_from_memory(&encoded).unwrap(), resized.image);

            let encoded = convert_image_reader_native(reader(source), ImageFormat::Png, None, true)
                .await
                .unwrap();
            let mut source = reader(source);
            let decoded = reader_to_image(&mut source).await.unwrap();
            assert_eq!(image::load_from_memory(&encoded).unwrap(), decoded.image);
        }
    }

    /// A JPEG holding only an EXIF block with these GPS fields, in this order.
    fn jpeg_with_gps(fields: &[(Tag, exif::Value)]) -> Vec<u8> {
        let tiff = tiff_with_gps(fields);
        let mut jpeg = vec![0xFF, 0xD8, 0xFF, 0xE1];
        jpeg.extend_from_slice(&u16::try_from(tiff.len() + 8).unwrap().to_be_bytes());
        jpeg.extend_from_slice(b"Exif\0\0");
        jpeg.extend_from_slice(&tiff);
        jpeg.extend_from_slice(&[0xFF, 0xD9]);
        jpeg
    }

    /// An ISOBMFF box: its size, its type, its body.
    fn isobmff_box(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut bytes = u32::try_from(body.len() + 8)
            .unwrap()
            .to_be_bytes()
            .to_vec();
        bytes.extend_from_slice(kind);
        bytes.extend_from_slice(body);
        bytes
    }

    /// A HEIF whose `mdat` box (`filler` bytes, then the EXIF item) comes before its
    /// `meta` box, as some writers lay them out.
    fn heif_with_gps_after(fields: &[(Tag, exif::Value)], filler: usize) -> Vec<u8> {
        let ftyp = isobmff_box(b"ftyp", b"heic\0\0\0\0mif1heic");
        // The EXIF item: the offset of the TIFF header in it (0), then the block.
        let mut item = 0u32.to_be_bytes().to_vec();
        item.extend_from_slice(&tiff_with_gps(fields));
        let mut mdat_body = vec![0u8; filler];
        mdat_body.extend_from_slice(&item);
        let item_offset = u32::try_from(ftyp.len() + 8 + filler).unwrap();
        let mdat = isobmff_box(b"mdat", &mdat_body);

        // infe version 2: item 1, no protection, type Exif, empty name.
        let infe = isobmff_box(b"infe", b"\x02\0\0\0\0\x01\0\0Exif\0");
        let mut iinf_body = vec![0, 0, 0, 0, 0, 1];
        iinf_body.extend_from_slice(&infe);
        // iloc version 0: 4-byte offsets and lengths, no base offset; item 1, one extent.
        let mut iloc_body = vec![0, 0, 0, 0, 0x44, 0x00, 0, 1, 0, 1, 0, 0, 0, 1];
        iloc_body.extend_from_slice(&item_offset.to_be_bytes());
        iloc_body.extend_from_slice(&u32::try_from(item.len()).unwrap().to_be_bytes());
        let mut meta_body = vec![0, 0, 0, 0];
        meta_body.extend_from_slice(&isobmff_box(b"iinf", &iinf_body));
        meta_body.extend_from_slice(&isobmff_box(b"iloc", &iloc_body));
        let meta = isobmff_box(b"meta", &meta_body);

        [ftyp, mdat, meta].concat()
    }

    fn tiff_with_gps(fields: &[(Tag, exif::Value)]) -> Vec<u8> {
        let fields: Vec<exif::Field> = fields
            .iter()
            .map(|(tag, value)| exif::Field {
                tag: *tag,
                ifd_num: In::PRIMARY,
                value: value.clone(),
            })
            .collect();
        let mut writer = exif::experimental::Writer::new();
        for field in &fields {
            writer.push_field(field);
        }
        let mut tiff = Cursor::new(Vec::new());
        writer
            .write(&mut tiff, false)
            .expect("the EXIF block is written");
        tiff.into_inner()
    }

    fn dms(degrees: u32, minutes: u32, seconds_hundredths: u32) -> exif::Value {
        exif::Value::Rational(vec![
            exif::Rational::from((degrees, 1)),
            exif::Rational::from((minutes, 1)),
            exif::Rational::from((seconds_hundredths, 100)),
        ])
    }

    fn reference(letter: &str) -> exif::Value {
        exif::Value::Ascii(vec![letter.as_bytes().to_vec()])
    }

    fn read(bytes: &[u8]) -> ExifGps {
        match read_exif_gps(bytes, true) {
            ExifGpsRead::Read(gps) => gps,
            other => panic!("no EXIF read: {other:?}"),
        }
    }

    fn assert_close(value: Option<f64>, expected: f64) {
        let value = value.expect("a coordinate");
        assert!((value - expected).abs() < 1e-4, "{value} is not {expected}");
    }

    #[test]
    fn gps_references_sign_the_coordinates_in_any_order() {
        // 46°30'35.28" and 1°49'07.00": 46.5098 and 1.8186.
        for (lat_ref, long_ref, lat, long) in [
            ("N", "E", 46.5098, 1.8186),
            ("N", "W", 46.5098, -1.8186),
            ("S", "E", -46.5098, 1.8186),
            ("S", "W", -46.5098, -1.8186),
        ] {
            let value_first = jpeg_with_gps(&[
                (Tag::GPSLatitude, dms(46, 30, 3528)),
                (Tag::GPSLongitude, dms(1, 49, 700)),
                (Tag::GPSLatitudeRef, reference(lat_ref)),
                (Tag::GPSLongitudeRef, reference(long_ref)),
            ]);
            let reference_first = jpeg_with_gps(&[
                (Tag::GPSLongitudeRef, reference(long_ref)),
                (Tag::GPSLatitudeRef, reference(lat_ref)),
                (Tag::GPSLongitude, dms(1, 49, 700)),
                (Tag::GPSLatitude, dms(46, 30, 3528)),
            ]);
            for bytes in [value_first, reference_first] {
                let gps = read(&bytes);
                assert_close(gps.lat, lat);
                assert_close(gps.long, long);
            }
        }
    }

    #[tokio::test]
    async fn image_infos_store_a_signed_position() {
        let bytes = jpeg_with_gps(&[
            (Tag::GPSLatitudeRef, reference("S")),
            (Tag::GPSLatitude, dms(33, 51, 3100)),
            (Tag::GPSLongitudeRef, reference("W")),
            (Tag::GPSLongitude, dms(70, 40, 0)),
        ]);
        let update = image_infos_native(&mut Cursor::new(bytes)).await.unwrap();
        assert_close(update.lat, -33.8586);
        assert_close(update.long, -70.6667);
    }

    #[test]
    fn short_or_broken_coordinates_are_no_position() {
        assert_eq!(to_decimal_coordinate(&[]), None);
        assert_eq!(
            to_decimal_coordinate(&[exif::Rational::from((46, 1))]),
            Some(46.0)
        );
        assert_close(
            to_decimal_coordinate(&[exif::Rational::from((46, 1)), exif::Rational::from((30, 1))]),
            46.5,
        );
        assert_eq!(
            to_decimal_coordinate(&[
                exif::Rational::from((46, 0)),
                exif::Rational::from((0, 1)),
                exif::Rational::from((0, 1)),
            ]),
            None
        );
        // A latitude past the pole is no latitude.
        let gps = read(&jpeg_with_gps(&[
            (Tag::GPSLatitude, dms(91, 0, 0)),
            (Tag::GPSLongitude, dms(1, 0, 0)),
        ]));
        assert_eq!(gps.lat, None);
        assert_close(gps.long, 1.0);
        // An empty value is no position, never a panic.
        let gps = read(&jpeg_with_gps(&[
            (Tag::GPSLatitude, exif::Value::Rational(vec![])),
            (Tag::GPSLatitudeRef, reference("S")),
        ]));
        assert_eq!(gps, ExifGps::default());
    }

    #[test]
    fn the_start_of_a_file_tells_its_position_or_that_more_is_needed() {
        let fields = [
            (Tag::GPSLatitude, dms(46, 30, 3528)),
            (Tag::GPSLatitudeRef, reference("S")),
        ];
        let bytes = jpeg_with_gps(&fields);
        assert_eq!(read_exif_gps(&bytes[..20], false), ExifGpsRead::Truncated);
        assert_eq!(
            read_exif_gps(&[0xFF, 0xD8, 0xFF, 0xD9], true),
            ExifGpsRead::NoExif
        );

        let heic = include_bytes!("../../test_data/image.heic");
        let gps = read(heic);
        // 49°26'26.55" N, 1°5'38.78" E.
        assert_close(gps.lat, 49.4407);
        assert_close(gps.long, 1.0941);
        assert_eq!(
            read_exif_gps(&heic[..128 * 1024], false),
            ExifGpsRead::Read(gps)
        );

        // A HEIF whose pictures come before its meta box: the start of the file holds
        // no EXIF, the whole file does.
        let heif = heif_with_gps_after(&fields, 200 * 1024);
        assert_eq!(
            read_exif_gps(&heif[..128 * 1024], false),
            ExifGpsRead::Truncated
        );
        assert_close(read(&heif).lat, -46.5098);
        // Without its EXIF item, the whole file has none.
        let mut no_item = heif.clone();
        let at = no_item.windows(4).position(|w| w == b"Exif").unwrap();
        no_item[at..at + 4].copy_from_slice(b"mime");
        assert_eq!(read_exif_gps(&no_item, true), ExifGpsRead::NoExif);
    }

    #[test]
    fn a_format_without_readable_exif_needs_no_more_bytes() {
        let mut gif = b"GIF89a".to_vec();
        gif.resize(8 * 1024, 0);
        assert_eq!(read_exif_gps(&gif, false), ExifGpsRead::NoExif);
        // Fewer bytes than the format is told from: more may tell.
        assert_eq!(read_exif_gps(&gif[..100], false), ExifGpsRead::Truncated);
        assert_eq!(read_exif_gps(&gif[..100], true), ExifGpsRead::NoExif);
    }
}
