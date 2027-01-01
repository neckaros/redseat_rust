//! Where the images of a library are stored, and the conversion of the AVIF ones the
//! server wrote before it moved to WebP. See `docs/MEDIA_FILES.md`, "Stored images".
//!
//! Every image is one file per slot: `{folder}/{id}{.kind}{.size}.webp`. Images
//! stored before the move are `.avif` files until the conversion reaches them. A slot
//! is read from its `.avif` first: nothing writes AVIF anymore and every write of a
//! slot removes its `.avif`, so an `.avif` that exists is always the newest image of
//! its slot. Older servers also wrote `.webp` files that the AVIF servers ignored:
//! where one sits beside an `.avif`, it is stale, and the conversion replaces it.

use std::{
    future::Future,
    path::{Path, PathBuf},
    time::{Duration, Instant, SystemTime},
};

use redseat_crypto::v2::Subject;
use rs_plugin_common_interfaces::ImageType;
use tokio::{fs, io::AsyncWriteExt, sync::Mutex};

use crate::{
    error::RsResult,
    model::library_crypt::{FileKeys, image_file_subject},
    tools::image_tools::{
        ImageSize, PORTRAIT_QUALITY, POSTER_QUALITY, STORED_IMAGE_FORMAT, THUMB_QUALITY,
        image_mime, reader_to_image, save_image_native,
    },
};

/// Extension of the images the server writes.
pub const IMAGE_EXTENSION: &str = "webp";
/// Extension of the images stored before the move to WebP, read until converted.
pub const LEGACY_IMAGE_EXTENSION: &str = "avif";
/// Folders of a library's local storage that hold images.
pub const IMAGE_FOLDERS: &[&str] = &[
    ".thumbs",
    ".portraits",
    ".faces",
    ".movies",
    ".series",
    ".books",
    ".channels",
    "cache",
];
/// Suffix of the file a conversion writes before it takes the slot's place. The
/// library encryption job leaves these files out: they are never read, and a pass
/// removes the ones an interrupted pass left.
pub(crate) const CONVERTING_SUFFIX: &str = ".converting";
/// As [`CONVERTING_SUFFIX`], of an image being encrypted again: both conversions may work on
/// the same slot at once.
pub(crate) const ENCRYPTING_SUFFIX: &str = ".encrypting";

/// Largest image a slot takes: an upload or a download past it is refused rather than
/// held in memory.
pub const MAX_IMAGE_BYTES: u64 = 64 * 1024 * 1024;

/// Held while a slot's files are replaced or removed, by the server's writes and by
/// the conversion, so that the conversion never puts an old image over a new one.
pub static IMAGE_FILES_LOCK: Mutex<()> = Mutex::const_new(());

/// The path of an image slot in a library's local storage, with `extension`.
pub fn image_path(
    folder: &str,
    id: &str,
    kind: &Option<ImageType>,
    size: &Option<ImageSize>,
    extension: &str,
) -> String {
    format!(
        "{}/{}{}{}.{}",
        folder,
        id,
        ImageType::optional_to_filename_element(kind),
        ImageSize::optional_to_filename_element(size),
        extension
    )
}

/// The files an image slot is read from, in order: the `.avif` one, then the `.webp`.
pub fn image_read_paths(
    folder: &str,
    id: &str,
    kind: &Option<ImageType>,
    size: &Option<ImageSize>,
) -> [String; 2] {
    [
        image_path(folder, id, kind, size, LEGACY_IMAGE_EXTENSION),
        image_path(folder, id, kind, size, IMAGE_EXTENSION),
    ]
}

/// WebP quality for an AVIF image converted in `folder`: the one the server uses
/// when it makes that kind of image.
pub fn conversion_quality(folder: &str) -> u16 {
    match folder {
        ".thumbs" => THUMB_QUALITY,
        ".faces" | ".portraits" | "cache" => PORTRAIT_QUALITY,
        _ => POSTER_QUALITY,
    }
}

/// What the conversion did with one `.avif` file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImageConversion {
    /// An AVIF image, encoded again as WebP.
    Converted,
    /// Another format stored under the `.avif` name (a downloaded still, an uploaded
    /// portrait): moved to the `.webp` name as it is.
    Moved,
    /// The file was replaced or removed while it was converted: nothing to do.
    Gone,
    /// Left as it is, still read as it was. The reason.
    Failed(String),
}

/// Counts of a conversion of one library.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ImageConversionTotals {
    /// `.avif` files found.
    pub found: u64,
    pub converted: u64,
    pub moved: u64,
    pub gone: u64,
    pub failed: u64,
    /// Bytes of the `.avif` files converted or moved, and of what replaced them.
    pub bytes_before: u64,
    pub bytes_after: u64,
    /// Set when the pass left the library before its end.
    pub stopped: bool,
}

/// The `.avif` files of a library's local storage at `root`, in its image folders.
pub async fn legacy_image_files(root: &Path) -> RsResult<Vec<(&'static str, PathBuf)>> {
    let mut files = Vec::new();
    for folder in IMAGE_FOLDERS {
        for path in files_below(root.join(folder)).await? {
            if has_extension(&path, LEGACY_IMAGE_EXTENSION) {
                files.push((*folder, path));
            }
        }
    }
    files.sort();
    Ok(files)
}

fn has_extension(path: &Path, extension: &str) -> bool {
    path.extension()
        .is_some_and(|ext| ext.to_string_lossy().eq_ignore_ascii_case(extension))
}

pub(super) async fn files_below(root: PathBuf) -> RsResult<Vec<PathBuf>> {
    let mut result = Vec::new();
    let mut pending = vec![root];
    while let Some(folder) = pending.pop() {
        let mut entries = match fs::read_dir(&folder).await {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error.into()),
        };
        while let Some(entry) = entries.next_entry().await? {
            let file_type = entry.file_type().await?;
            if file_type.is_dir() {
                pending.push(entry.path());
            } else if file_type.is_file() {
                result.push(entry.path());
            }
        }
    }
    Ok(result)
}

/// Removes what a conversion stopped in the middle of a file left behind. Nothing
/// else reads or writes these files. Called with the library's access held, as a
/// conversion is: an encryption change never runs while they are removed.
async fn remove_unfinished_conversions(root: &Path) -> RsResult<()> {
    for folder in IMAGE_FOLDERS {
        for path in files_below(root.join(folder)).await? {
            if path.to_string_lossy().ends_with(CONVERTING_SUFFIX) {
                fs::remove_file(&path).await?;
            }
        }
    }
    Ok(())
}

/// Converts the `.avif` images of a library's local storage at `root` to WebP, one at
/// a time. Before each file, `access` gives what must be held while it is converted
/// and the library's encryption key, or `None` to stop the pass (the library became
/// busy, the server is stopping). With `pace`, it rests after each file as long as
/// the file took, so it never takes more than about half of one core. `on_progress`
/// gets the counts once the files are listed and after each file.
///
/// It can be stopped at any moment: a file's `.avif` is only removed once its `.webp`
/// is in place and was read back, and a pass started again picks up the `.avif` files
/// that are left.
pub async fn convert_library_images<F, Fut, G>(
    root: &Path,
    mut access: F,
    pace: bool,
    mut on_progress: impl FnMut(&ImageConversionTotals),
) -> RsResult<ImageConversionTotals>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = RsResult<Option<(G, Option<FileKeys>)>>>,
{
    {
        let Some(_access) = access().await? else {
            return Ok(ImageConversionTotals {
                stopped: true,
                ..Default::default()
            });
        };
        remove_unfinished_conversions(root).await?;
    }
    let files = legacy_image_files(root).await?;
    let mut totals = ImageConversionTotals {
        found: files.len() as u64,
        ..Default::default()
    };
    on_progress(&totals);
    for (folder, path) in files {
        let Some((guard, key)) = access().await? else {
            totals.stopped = true;
            break;
        };
        let started = Instant::now();
        let before = fs::metadata(&path).await.map(|m| m.len()).unwrap_or(0);
        let outcome = convert_image_file(root, &path, key, conversion_quality(folder)).await;
        drop(guard);
        match outcome {
            ImageConversion::Converted | ImageConversion::Moved => {
                if outcome == ImageConversion::Converted {
                    totals.converted += 1;
                } else {
                    totals.moved += 1;
                }
                totals.bytes_before += before;
                totals.bytes_after += fs::metadata(path.with_extension(IMAGE_EXTENSION))
                    .await
                    .map(|m| m.len())
                    .unwrap_or(0);
            }
            ImageConversion::Gone => totals.gone += 1,
            ImageConversion::Failed(reason) => {
                totals.failed += 1;
                crate::tools::log::log_error(
                    crate::tools::log::LogServiceType::Scheduler,
                    format!("Unable to convert {} to WebP: {}", path.display(), reason),
                );
            }
        }
        on_progress(&totals);
        if pace {
            tokio::time::sleep(started.elapsed().max(Duration::from_millis(5))).await;
        }
    }
    Ok(totals)
}

/// Converts one `.avif` file to the `.webp` file of its slot, see [`ImageConversion`].
/// `key` has the library's keys when the server protects its files, `root` its images.
pub async fn convert_image_file(
    root: &Path,
    path: &Path,
    key: Option<FileKeys>,
    quality: u16,
) -> ImageConversion {
    let target = path.with_extension(IMAGE_EXTENSION);
    let staged = PathBuf::from(format!("{}{}", target.display(), CONVERTING_SUFFIX));
    let subject = image_file_subject(root, path);
    let result =
        convert_image_file_to(path, &target, &staged, key.as_ref(), &subject, quality).await;
    if !matches!(
        result,
        Ok(ImageConversion::Converted | ImageConversion::Moved)
    ) {
        let _ = fs::remove_file(&staged).await;
    }
    result.unwrap_or_else(|error| ImageConversion::Failed(format!("{error:#}")))
}

/// The length and modification time of a file, `None` when it is not there.
pub(super) async fn file_state(path: &Path) -> RsResult<Option<(u64, Option<SystemTime>)>> {
    match fs::metadata(path).await {
        Ok(metadata) => Ok(Some((metadata.len(), metadata.modified().ok()))),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

async fn convert_image_file_to(
    path: &Path,
    target: &Path,
    staged: &Path,
    key: Option<&FileKeys>,
    subject: &Subject,
    quality: u16,
) -> RsResult<ImageConversion> {
    let Some(state) = file_state(path).await? else {
        return Ok(ImageConversion::Gone);
    };
    let stored = match fs::read(path).await {
        Ok(stored) => stored,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Ok(ImageConversion::Gone);
        }
        Err(error) => return Err(error.into()),
    };
    if stored.is_empty() {
        return Ok(ImageConversion::Failed("empty file".to_string()));
    }
    let plain = decrypt(stored, key, subject).await?;

    let (replacement, converted) = match image_mime(&plain) {
        Some("image/avif") => {
            let mut source = plain.as_slice();
            let image = reader_to_image(&mut source).await?;
            let quality = Some(quality);
            let webp = tokio::task::spawn_blocking(move || {
                save_image_native(image, STORED_IMAGE_FORMAT, quality, false)
            })
            .await??;
            (webp, true)
        }
        Some(_) => (plain, false),
        None => return Ok(ImageConversion::Failed("not an image".to_string())),
    };

    let mut file = fs::File::create(staged).await?;
    file.write_all(&encrypt(replacement.clone(), key, subject)?)
        .await?;
    file.sync_all().await?;
    drop(file);

    // Read back what is on the disk before the original goes.
    let written = decrypt(fs::read(staged).await?, key, subject).await?;
    if converted {
        let check = written.clone();
        tokio::task::spawn_blocking(move || {
            image::load_from_memory_with_format(&check, STORED_IMAGE_FORMAT)
        })
        .await??;
    }
    if written != replacement {
        return Ok(ImageConversion::Failed(
            "the written file reads back different".to_string(),
        ));
    }

    let _lock = IMAGE_FILES_LOCK.lock().await;
    // Every write of a slot removes its `.avif` under the lock: one unchanged since it
    // was read means nothing newer was written in its place.
    if file_state(path).await? != Some(state) {
        return Ok(ImageConversion::Gone);
    }
    fs::rename(staged, target).await?;
    fs::remove_file(path).await?;
    Ok(if converted {
        ImageConversion::Converted
    } else {
        ImageConversion::Moved
    })
}

async fn decrypt(data: Vec<u8>, key: Option<&FileKeys>, subject: &Subject) -> RsResult<Vec<u8>> {
    match key {
        Some(key) => key.decrypt(data, std::slice::from_ref(subject)).await,
        None => Ok(data),
    }
}

/// `data` as the library of `key` writes it: in clear while its protection is turned off.
fn encrypt(data: Vec<u8>, key: Option<&FileKeys>, subject: &Subject) -> RsResult<Vec<u8>> {
    match key.filter(|key| key.encrypts()) {
        Some(key) => key.encrypt(subject, &data),
        None => Ok(data),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::image_tools::ImageAndProfile;
    use image::{DynamicImage, ImageFormat};

    fn photo(width: u32, height: u32) -> DynamicImage {
        DynamicImage::ImageRgb8(image::ImageBuffer::from_fn(width, height, |x, y| {
            image::Rgb([(x * 3) as u8, (y * 2) as u8, ((x + y) / 2) as u8])
        }))
    }

    const AVIF_64X48: &[u8] = include_bytes!("../../test_data/sample_64x48.avif");
    const AVIF_80X120: &[u8] = include_bytes!("../../test_data/sample_80x120.avif");

    fn jpeg() -> Vec<u8> {
        let image = ImageAndProfile {
            image: photo(40, 30),
            profile: None,
        };
        save_image_native(image, ImageFormat::Jpeg, Some(90), true).unwrap()
    }

    async fn write(root: &Path, path: &Path, data: &[u8], key: &Option<FileKeys>) {
        fs::create_dir_all(path.parent().unwrap()).await.unwrap();
        let subject = image_file_subject(root, path);
        let stored = encrypt(data.to_vec(), key.as_ref(), &subject).unwrap();
        fs::write(path, stored).await.unwrap();
    }

    async fn read(root: &Path, path: &Path, key: &Option<FileKeys>) -> Vec<u8> {
        let subject = image_file_subject(root, path);
        let stored = fs::read(path).await.unwrap();
        decrypt(stored, key.as_ref(), &subject).await.unwrap()
    }

    async fn convert_all(root: &Path, key: &Option<FileKeys>) -> ImageConversionTotals {
        convert_library_images(
            root,
            || async { Ok(Some(((), key.clone()))) },
            false,
            |_| {},
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn the_avif_images_of_a_library_become_webp() {
        for key in &[None, Some(FileKeys::generate(None).unwrap())] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            let thumb = root.join(".thumbs/media1.avif");
            let still = root.join(".series/serie1/1.2.Still.avif");
            let downloaded = root.join(".movies/movie1.Poster.avif");
            let already = root.join(".thumbs/media2.webp");
            let elsewhere = root.join("other/file.avif");
            let stale = root.join(".series/serie1/1.2.Still.webp");
            write(root, &thumb, AVIF_64X48, key).await;
            write(root, &still, AVIF_80X120, key).await;
            write(root, &downloaded, &jpeg(), key).await;
            write(root, &already, b"RIFF\0\0\0\0WEBPVP8 already", key).await;
            let already_bytes = fs::read(&already).await.unwrap();
            write(root, &elsewhere, AVIF_64X48, key).await;
            write(root, &stale, &jpeg(), key).await;

            let totals = convert_all(root, key).await;
            assert_eq!(totals.found, 3);
            assert_eq!(totals.converted, 2);
            assert_eq!(totals.moved, 1);
            assert_eq!(totals.failed, 0);
            assert!(!totals.stopped);

            for (path, size) in [(&thumb, (64, 48)), (&still, (80, 120))] {
                assert!(!path.exists());
                let webp = read(root, &path.with_extension("webp"), key).await;
                assert_eq!(image_mime(&webp), Some("image/webp"));
                let decoded =
                    image::load_from_memory_with_format(&webp, ImageFormat::WebP).unwrap();
                assert_eq!((decoded.width(), decoded.height()), size);
            }
            // The stale `.webp` of the still was replaced by its `.avif`'s image.
            assert_eq!(stale, still.with_extension("webp"));
            assert_eq!(
                image_mime(&read(root, &stale, key).await),
                Some("image/webp")
            );
            // Another format is moved as it is.
            assert!(!downloaded.exists());
            assert_eq!(
                read(root, &downloaded.with_extension("webp"), key).await,
                jpeg()
            );
            // WebP files and files outside the image folders are left alone.
            assert_eq!(fs::read(&already).await.unwrap(), already_bytes);
            assert!(elsewhere.exists());

            // A second pass has nothing to do.
            assert_eq!(
                convert_all(root, key).await,
                ImageConversionTotals::default()
            );
        }
    }

    #[tokio::test]
    async fn the_encoder_makes_lossy_webp() {
        let image = ImageAndProfile {
            image: photo(256, 256),
            profile: None,
        };
        let webp =
            save_image_native(image, STORED_IMAGE_FORMAT, Some(THUMB_QUALITY), false).unwrap();
        assert_eq!(image_mime(&webp), Some("image/webp"));
        // A lossy WebP has a `VP8 ` chunk, a lossless one `VP8L`.
        assert_eq!(&webp[12..16], b"VP8 ");
    }

    #[tokio::test]
    async fn an_original_is_kept_when_it_cannot_be_converted() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let broken = root.join(".thumbs/broken.avif");
        let mut data = AVIF_64X48.to_vec();
        data.truncate(40);
        write(root, &broken, &data, &None).await;
        let unknown = root.join(".thumbs/unknown.avif");
        write(root, &unknown, b"not an image at all", &None).await;
        let empty = root.join(".thumbs/empty.avif");
        write(root, &empty, b"", &None).await;

        let totals = convert_all(root, &None).await;
        assert_eq!(totals.failed, 3);
        for path in [&broken, &unknown, &empty] {
            assert!(path.exists());
            assert!(!path.with_extension("webp").exists());
        }
        assert_eq!(fs::read(&broken).await.unwrap(), data);
        assert!(
            files_below(root.join(".thumbs"))
                .await
                .unwrap()
                .iter()
                .all(|path| !path.to_string_lossy().ends_with(CONVERTING_SUFFIX))
        );
    }

    #[tokio::test]
    async fn a_stopped_pass_resumes_without_redoing_or_losing_files() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let names = ["a", "b", "c", "d"];
        for name in names {
            write(
                root,
                &root.join(format!(".thumbs/{name}.avif")),
                AVIF_64X48,
                &None,
            )
            .await;
        }
        // A pass stopped in the middle of a file: its staged file was written, the
        // slot not touched yet.
        let staged = root.join(format!(".thumbs/a.webp{CONVERTING_SUFFIX}"));
        fs::write(&staged, b"half").await.unwrap();
        // A pass stopped between putting a `.webp` in place and removing the `.avif`.
        fs::write(root.join(".thumbs/b.webp"), b"RIFF\0\0\0\0WEBPVP8 ")
            .await
            .unwrap();

        // Stopped after two files (one access for the cleanup, one per file).
        let mut allowed = 3;
        let totals = convert_library_images(
            root,
            || {
                let go = allowed > 0;
                allowed -= 1;
                async move { Ok(go.then_some(((), None))) }
            },
            false,
            |_| {},
        )
        .await
        .unwrap();
        assert!(totals.stopped);
        assert_eq!(totals.converted, 2);
        assert!(!staged.exists());

        // The next pass does only what is left.
        let totals = convert_all(root, &None).await;
        assert_eq!(totals.found, 2);
        assert_eq!(totals.converted, 2);
        for name in names {
            assert!(!root.join(format!(".thumbs/{name}.avif")).exists());
            let webp = fs::read(root.join(format!(".thumbs/{name}.webp")))
                .await
                .unwrap();
            image::load_from_memory_with_format(&webp, ImageFormat::WebP).unwrap();
        }
    }

    #[tokio::test]
    async fn leftovers_stay_while_the_library_is_not_available() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        write(root, &root.join(".thumbs/a.avif"), AVIF_64X48, &None).await;
        let staged = root.join(format!(".thumbs/a.webp{CONVERTING_SUFFIX}"));
        fs::write(&staged, b"half").await.unwrap();

        // An encryption change holds the library: nothing is touched, not even the
        // leftovers of an interrupted pass.
        let totals = convert_library_images(
            root,
            || async { Ok(None::<((), Option<FileKeys>)>) },
            false,
            |_| {},
        )
        .await
        .unwrap();
        assert!(totals.stopped);
        assert_eq!(totals.found, 0);
        assert!(staged.exists());
        assert!(root.join(".thumbs/a.avif").exists());
    }

    #[tokio::test]
    async fn a_file_replaced_during_its_conversion_is_not_overwritten() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().to_path_buf();
        let path = root.join(".thumbs/media.avif");
        write(&root, &path, AVIF_64X48, &None).await;
        // A write of the slot while the conversion encodes: under the lock, the
        // `.avif` goes and the new `.webp` is written.
        let lock = IMAGE_FILES_LOCK.lock().await;
        let conversion = tokio::spawn({
            let path = path.clone();
            async move { convert_image_file(&root, &path, None, THUMB_QUALITY).await }
        });
        tokio::time::sleep(Duration::from_millis(300)).await;
        fs::remove_file(&path).await.unwrap();
        fs::write(path.with_extension("webp"), b"new image")
            .await
            .unwrap();
        drop(lock);

        assert_eq!(conversion.await.unwrap(), ImageConversion::Gone);
        assert_eq!(
            fs::read(path.with_extension("webp")).await.unwrap(),
            b"new image"
        );
    }

    async fn open(root: &Path, kind: &Option<ImageType>) -> RsResult<(String, String, String)> {
        let provider =
            crate::plugins::sources::path_provider::PathProvider::new_for_local(root.to_path_buf());
        let (path, reader) = super::super::ModelController::open_library_image_file(
            &provider, ".movies", "m1", kind, &None,
        )
        .await?;
        let mc = super::super::ModelController::for_tests("images").await;
        let mut stream = mc.library_image_stream("images", reader, &path).await?;
        let mut bytes = Vec::new();
        tokio::io::AsyncReadExt::read_to_end(&mut stream.stream, &mut bytes).await?;
        let mime = stream.mime.unwrap_or_default();
        assert_eq!(stream.size, Some(bytes.len() as u64));
        Ok((path, mime, stream.name.unwrap_or_default()))
    }

    #[tokio::test]
    async fn a_slot_is_read_from_its_avif_then_its_webp_with_the_type_of_its_bytes() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        let kind = Some(ImageType::Poster);
        assert!(matches!(
            open(root, &kind).await,
            Err(crate::Error::Source(
                crate::plugins::sources::error::SourcesError::NotFound(_)
            ))
        ));

        // A converted slot: its `.webp`.
        write(
            root,
            &root.join(".movies/m1.Poster.webp"),
            &avif_as_webp(),
            &None,
        )
        .await;
        let (path, mime, name) = open(root, &kind).await.unwrap();
        assert_eq!(path, ".movies/m1.Poster.webp");
        assert_eq!(mime, "image/webp");
        assert_eq!(name, "m1.Poster.webp");

        // A slot not converted yet: its `.avif`, before a stale `.webp`.
        write(
            root,
            &root.join(".movies/m1.Poster.avif"),
            AVIF_64X48,
            &None,
        )
        .await;
        let (path, mime, name) = open(root, &kind).await.unwrap();
        assert_eq!(path, ".movies/m1.Poster.avif");
        assert_eq!(mime, "image/avif");
        assert_eq!(name, "m1.Poster.avif");

        // The file name does not say what the bytes are.
        write(root, &root.join(".movies/m1.Poster.avif"), &jpeg(), &None).await;
        let (_, mime, name) = open(root, &kind).await.unwrap();
        assert_eq!(mime, "image/jpeg");
        assert_eq!(name, "m1.Poster.jpg");
    }

    fn avif_as_webp() -> Vec<u8> {
        let image = ImageAndProfile {
            image: photo(8, 8),
            profile: None,
        };
        save_image_native(image, STORED_IMAGE_FORMAT, Some(THUMB_QUALITY), true).unwrap()
    }

    #[test]
    fn image_types_are_read_from_their_first_bytes() {
        assert_eq!(image_mime(&jpeg()), Some("image/jpeg"));
        assert_eq!(image_mime(AVIF_64X48), Some("image/avif"));
        assert_eq!(image_mime(&avif_as_webp()), Some("image/webp"));
        let mut png = std::io::Cursor::new(Vec::new());
        photo(4, 4).write_to(&mut png, ImageFormat::Png).unwrap();
        assert_eq!(image_mime(png.get_ref()), Some("image/png"));
        assert_eq!(image_mime(b"GIF89a......"), Some("image/gif"));
        assert_eq!(image_mime(b"not an image"), None);
        assert_eq!(image_mime(b""), None);
    }

    #[test]
    fn slots_are_read_from_their_avif_then_their_webp() {
        let paths = image_read_paths(".series", "s1", &Some(ImageType::Poster), &None);
        assert_eq!(
            paths,
            [
                ".series/s1.Poster.avif".to_string(),
                ".series/s1.Poster.webp".to_string()
            ]
        );
        assert_eq!(
            image_path(
                ".thumbs",
                "m1",
                &None,
                &Some(ImageSize::Thumb),
                IMAGE_EXTENSION
            ),
            ".thumbs/m1.thumb.webp"
        );
    }
}
