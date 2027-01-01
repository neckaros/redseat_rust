use crate::domain::deleted::RsDeletedExt;
use crate::domain::media::MediaForAddExt;
use std::{
    io::{self, Cursor, Read},
    path::PathBuf,
    pin::Pin,
    result,
    str::FromStr,
};

use async_zip::{
    Compression, DeflateOption, ZipEntryBuilder,
    base::read1::{ZipOptions, seek::ZipArchiveReader},
    tokio::write::ZipFileWriter,
};
use chrono::{Datelike, Utc};
use futures::{
    TryStreamExt,
    channel::mpsc::Sender,
    io::{AsyncBufRead as FuturesAsyncBufRead, AsyncSeek as FuturesAsyncSeek},
};
use http::header::CONTENT_TYPE;
use mime::{APPLICATION_OCTET_STREAM, Mime};
use mime_guess::get_mime_extensions_str;
use nanoid::nanoid;
use regex::Regex;
use rs_plugin_common_interfaces::{
    ElementType, PluginType, RsCookie,
    domain::request_processing::{MediaReadiness, RsRequestProcessing},
    request::{RsGroupDownload, RsRequest, RsRequestStatus},
    url::{RsLink, RsLinkType},
    video::{
        RsVideoCapabilities, RsVideoTranscodeJob, RsVideoTranscodeJobPluginRequest,
        RsVideoTranscodeStatus, VideoConvertRequest, VideoOverlayType,
    },
};
use rusqlite::{
    ToSql,
    types::{FromSql, FromSqlError, FromSqlResult, ToSqlOutput, ValueRef},
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use strum_macros::EnumString;
use tokio::{
    fs::File,
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, copy},
    sync::mpsc,
    time::Duration,
    time::sleep,
};
use tokio_stream::StreamExt;
use tokio_util::{
    compat::{FuturesAsyncReadCompatExt, TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt},
    io::{ReaderStream, StreamReader, SyncIoBridge},
    sync::CancellationToken,
};

use crate::{
    domain::{
        MediaElement,
        deleted::RsDeleted,
        library::LibraryType,
        media::{
            self, ConvertMessage, ConvertProgress, DEFAULT_MIME, MediaGeoCell, VideoMergeRequest,
        },
        plugin,
        plugin_convert_queue::{
            PluginConvertQueueForInsert, PluginConvertQueueForUpdate, PluginConvertQueueItem,
            PluginConvertQueueStatus,
        },
    },
    error::RsError,
    model::store::sql::SqlOrder,
    plugins::sources::{Source, UnsavedFile, path_provider::PathProvider},
    routes::infos,
    server::get_config,
    tools::{
        file_tools::{filename_from_path, remove_extension},
        image_tools::{IMAGES_MIME_FULL_BROWSER_SUPPORT, convert_image_reader, image_infos},
        recognition,
        video_tools::{VideoCommandBuilder, vmaf},
    },
};

use crate::domain::blocker::{BlockedWork, BlockedWorkKind};
use crate::{
    domain::{
        ElementAction,
        library::{LibraryLimits, LibraryRole},
        media::{
            FileType, Media, MediaForAdd, MediaForInsert, MediaForUpdate, MediaItemReference,
            MediaWithAction, MediasMessage, UploadProgressMessage,
        },
        progress::{RsProgress, RsProgressType},
    },
    error::RsResult,
    plugins::{
        get_plugin_fodler,
        sources::{
            AsyncReadPinBox, Cleanup, FileStreamResult, SourceRead,
            async_reader_progress::ProgressReader, error::SourcesError, is_missing_file_error,
        },
    },
    routes::mw_range::RangeDefinition,
    server::{get_server_local_path, get_server_port},
    tools::{
        auth::{ClaimsLocal, sign_local},
        encryption::{CTR_NONCE_SIZE, CtrDecryptReader, CtrEncryptWriter},
        file_tools::{
            file_type_from_mime_or_filename, get_extension_from_mime, get_mime_from_filename,
        },
        image_tools::{self, ImageSize, resize_image_reader},
        log::{LogServiceType, log_error, log_info, log_warn},
        rar::{count_rar_pages, is_image_name, read_rar_page},
        tagging::{PredictionTagResult, Readiness, Tagger},
        video_tools::{self, VideoTime, concat_videos, probe_video},
        zip_range::{count_zip_pages_from_request, extract_zip_page_from_request, ranged_link},
    },
};
use rs_plugin_common_interfaces::domain::ItemWithRelations;

use super::{
    ModelController, RunningConvert, VideoConvertQueueElement,
    blockers::{BlockedJob, JobPrincipal, Joined, blocker_need, request_check, waiting_message},
    convert_progress::plugin_job_progress,
    error::{Error, Result},
    plugins::{PluginQuery, taggers::TaggingModel},
    store::{self, sql::library::medias::MediaBackup},
    users::ConnectedUser,
};
use crate::routes::sse::SseEvent;

pub const CRYPTO_HEADER_SIZE: u64 = 16 + 4 + 4 + 32 + 256;
/// Smallest map cell of `get_medias_geo`, in degrees (about 11 m).
pub const MEDIA_GEO_MIN_CELL: f64 = 0.0001;
const PLUGIN_CONVERT_CAPABILITIES_CACHE_TTL: Duration = Duration::from_secs(60 * 60);
/// A plugin job fails once its status could not be read this many times in a row...
pub(super) const PLUGIN_CONVERT_STATUS_MAX_FAILURES: usize = 3;
/// ...over this long at least: a converter starting cold (a serverless one) answers
/// errors, or nothing, for a while.
pub(super) const PLUGIN_CONVERT_STATUS_FAILURE_GRACE: Duration = Duration::from_secs(3 * 60);
const PLUGIN_CONVERT_STATUS_ERROR: &str = "Unable to retrieve conversion status";
const PLUGIN_CONVERT_SUBMISSION_ERROR: &str = "Unable to start conversion";

/// Side of the square a video frame fits in (`get_video_thumb`): the frames thumbnails,
/// tagging and faces read.
const VIDEO_THUMB_SIZE: u32 = 512;

#[derive(Clone)]
pub(super) struct VideoProcessingImage {
    pub buffer: Vec<u8>,
    pub video_s: Option<f32>,
}

fn video_processing_times(duration_seconds: f64) -> Vec<f64> {
    // Preserve tag prediction's prior density for short videos while retaining
    // face recognition's duration-based density for longer videos. Each shared
    // tier includes the two additional samples requested for video analysis.
    let mut percents: Vec<f64> = if duration_seconds < 60.0 {
        std::iter::once(2.0)
            .chain((5..=95).step_by(5).map(f64::from))
            .chain(std::iter::once(98.0))
            .collect()
    } else if duration_seconds < 2.0 * 60.0 {
        std::iter::once(1.0)
            .chain((2..=98).step_by(5).map(f64::from))
            .chain(std::iter::once(99.0))
            .collect()
    } else if duration_seconds < 10.0 * 60.0 {
        std::iter::once(2.0)
            .chain((1..=99).step_by(2).map(f64::from))
            .chain(std::iter::once(98.0))
            .collect()
    } else {
        std::iter::once(0.5)
            .chain((1..=99).map(f64::from))
            .chain(std::iter::once(99.5))
            .collect()
    };
    percents.sort_by(f64::total_cmp);

    percents
        .into_iter()
        .map(|percent| duration_seconds * percent / 100.0)
        .collect()
}

/// How the requests of a download meeting a blocker wait on it: run again as
/// `principal`. Each request (an album as a whole) notes when it starts
/// (`Blockers::seen`): what it meets is stale only when its need was closed since.
#[derive(Debug, Clone)]
pub(super) struct DownloadWait {
    principal: JobPrincipal,
}

impl DownloadWait {
    /// What runs `download` again.
    fn job(&self, library_id: &str, download: RsGroupDownload) -> BlockedJob {
        BlockedJob::Download {
            library: library_id.to_string(),
            download,
            principal: self.principal.clone(),
        }
    }
}

/// What a downloaded request gives its new media: its book too (a file found for a
/// book joins it).
/// The people (ids) an add names: those of its requests and of the group.
fn asked_people(files: &RsGroupDownload) -> Vec<String> {
    let requests = files
        .requests
        .iter()
        .flat_map(|r| r.people.iter().flatten());
    let group = (files.infos.iter())
        .flat_map(|infos| infos.add_people.iter().flatten())
        .map(|person| &person.id);
    let mut people: Vec<String> = vec![];
    for id in requests.chain(group) {
        if !people.contains(id) {
            people.push(id.clone());
        }
    }
    people
}

/// Of `people`, those the media is not tagged with yet, to add to it.
async fn people_to_tag(
    store: &crate::model::store::sql::library::SqliteLibraryStore,
    media_id: &str,
    people: &[String],
) -> RsResult<Vec<MediaItemReference>> {
    let tagged: Vec<String> = (store.get_media(media_id, None).await?)
        .and_then(|media| media.relations)
        .and_then(|relations| relations.people)
        .unwrap_or_default()
        .into_iter()
        .map(|person| person.id)
        .collect();
    let mut missing: Vec<MediaItemReference> = vec![];
    for id in people {
        if !tagged.contains(id) && !missing.iter().any(|person| &person.id == id) {
            missing.push(MediaItemReference {
                id: id.clone(),
                conf: Some(100),
                model: None,
            });
        }
    }
    Ok(missing)
}

fn request_infos(request: &RsRequest) -> MediaForUpdate {
    let mut infos: MediaForUpdate = request.clone().into();
    if infos.book.is_none() {
        infos.book = request.book.as_ref().map(|book| book.id.clone());
    }
    infos
}

/// The name a media keeps in its origin: the file chosen, else the last part of the
/// link. One found as a file of a page (a fragment in `origin_url`) whose link ends with
/// a `/` (a forum's attachment) has the part before it: the files of one post are told
/// apart by this name alone.
pub(super) fn origin_file(request: &RsRequest) -> Option<String> {
    if let Some(selected) = &request.selected_file {
        return Some(selected.clone());
    }
    let name = filename_from_path(&request.url)?;
    let is_part = (request.origin_url.as_ref()).is_some_and(|page| page.contains('#'));
    if !name.is_empty() || !is_part {
        return Some(name);
    }
    let link = request.url.split(['?', '#']).next()?;
    filename_from_path(link.trim_end_matches('/'))
}

#[cfg(test)]
mod request_infos_tests {
    use super::*;
    use rs_plugin_common_interfaces::domain::media::FileEpisode;

    #[test]
    fn a_file_found_for_a_book_joins_it() {
        let request = RsRequest {
            url: "https://example.com/book.epub".to_owned(),
            book: Some(FileEpisode {
                id: "book".to_owned(),
                season: None,
                episode: None,
                episode_to: None,
            }),
            ..Default::default()
        };
        assert_eq!(request_infos(&request).book.as_deref(), Some("book"));
        assert_eq!(request_infos(&RsRequest::default()).book, None);
    }

    #[test]
    fn the_files_of_a_post_have_their_own_name() {
        let name = |url: &str, page: &str, selected: Option<&str>| {
            origin_file(&RsRequest {
                url: url.to_owned(),
                origin_url: Some(page.to_owned()),
                selected_file: selected.map(str::to_owned),
                ..Default::default()
            })
        };
        let post = "https://forum.example/posts/7/#media-1";
        let attachment = "https://forum.example/attachments/a-jpg.2/?v=1";
        assert_eq!(name(attachment, post, None).as_deref(), Some("a-jpg.2"));
        let image = "https://cdn.example/a.jpg?sig=1";
        assert_eq!(name(image, post, None).as_deref(), Some("a.jpg"));
        assert_eq!(name(image, post, Some("b.jpg")).as_deref(), Some("b.jpg"));
        // A post by its own link: as the medias already added have it.
        let page = "https://site.example/p/a/";
        assert_eq!(name(page, page, None).as_deref(), Some(""));
    }
}

#[cfg(test)]
mod already_added_tests {
    use super::*;
    use crate::domain::people::PersonForAdd;
    use crate::model::people::PersonForInsert;
    use crate::model::store::sql::library::SqliteLibraryStore;

    #[test]
    fn an_add_names_the_people_of_its_requests_and_group_once() {
        let request = |people: &[&str]| RsRequest {
            people: Some(people.iter().map(|p| p.to_string()).collect()),
            ..Default::default()
        };
        let files = RsGroupDownload {
            requests: vec![request(&["alice"]), request(&["alice", "bob"])],
            infos: Some(MediaForUpdate {
                add_people: Some(vec![MediaItemReference {
                    id: "carol".into(),
                    conf: Some(100),
                    model: None,
                }]),
                ..Default::default()
            }),
            ..Default::default()
        };
        assert_eq!(asked_people(&files), ["alice", "bob", "carol"]);
        assert!(asked_people(&RsGroupDownload::default()).is_empty());
    }

    /// A media already in the library that a person's add finds gets the person once:
    /// a second add finds them already there.
    #[tokio::test]
    async fn a_media_already_there_is_tagged_with_the_person_once() {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        let media = MediaForAdd {
            name: "post.jpg".into(),
            kind: FileType::Photo,
            ..Default::default()
        };
        store
            .add_media(media.into_insert_with_id("m1".into()))
            .await
            .unwrap();
        store
            .add_person(PersonForInsert {
                id: "alice".into(),
                person: PersonForAdd {
                    name: "Alice".into(),
                    ..Default::default()
                },
            })
            .await
            .unwrap();
        let people = ["alice".to_string()];

        let missing = people_to_tag(&store, "m1", &people).await.unwrap();
        assert_eq!(missing.len(), 1);
        assert_eq!(missing[0].id, "alice");
        let update = MediaForUpdate {
            add_people: Some(missing),
            ..Default::default()
        };
        store.update_media("m1", update, None).await.unwrap();

        assert!(
            people_to_tag(&store, "m1", &people)
                .await
                .unwrap()
                .is_empty()
        );
        assert!(people_to_tag(&store, "m1", &[]).await.unwrap().is_empty());
    }
}

#[cfg(test)]
mod video_processing_times_tests {
    use super::video_processing_times;

    #[test]
    fn uses_expected_shared_sampling_density() {
        assert_eq!(video_processing_times(30.0).len(), 21);
        assert_eq!(video_processing_times(59.999).len(), 21);
        assert_eq!(video_processing_times(60.0).len(), 22);
        assert_eq!(video_processing_times(90.0).len(), 22);
        assert_eq!(video_processing_times(5.0 * 60.0).len(), 52);
        assert_eq!(video_processing_times(20.0 * 60.0).len(), 101);
    }

    #[test]
    fn produces_ordered_times_inside_the_video() {
        for duration in [0.75, 30.0, 90.0, 5.0 * 60.0, 20.0 * 60.0] {
            let times = video_processing_times(duration);
            assert!(times.windows(2).all(|times| times[0] < times[1]));
            assert!(times.iter().all(|time| *time > 0.0 && *time < duration));
        }
    }
}

pub use rs_plugin_common_interfaces::domain::media::{
    MediaFileQuery, MediaQuery, RsSort, RsSortOrder,
};

/// Fills the infos of a file of the library from its storage, its size and hash being those of
/// the file itself: in a password-encrypted library (`key`), the storage only knows the
/// encrypted one, whose hash changes at each write, so it never names a duplicate.
///
/// A file on disk is read and decrypted. One of a plugin's storage isn't downloaded again: it
/// keeps the hash its sender gave, if any.
async fn fill_plain_infos(
    storage: &dyn Source,
    source: &str,
    key: Option<&[u8; 32]>,
    infos: &mut MediaForUpdate,
) -> RsResult<()> {
    let Some(key) = key else {
        return storage.fill_infos(source, infos).await;
    };
    let Some(path) = storage.local_path(source) else {
        let sent = infos.md5.take();
        let plain_size = infos.size.take();
        let filled = storage.fill_infos(source, infos).await;
        infos.md5 = sent;
        infos.size = (infos.size)
            .map(|size| size.saturating_sub(CTR_NONCE_SIZE))
            .or(plain_size);
        return filled;
    };
    let file = tokio::fs::File::open(&path).await?;
    let mut plain = CtrDecryptReader::new(file, key);
    let mut hasher = Sha256::new();
    let mut size = 0;
    let mut buffer = vec![0u8; 1024 * 1024];
    loop {
        let read = plain.read(&mut buffer).await?;
        if read == 0 {
            break;
        }
        hasher.update(&buffer[..read]);
        size += read as u64;
    }
    infos.size = Some(size);
    infos.md5 = Some(format!("{:x}", hasher.finalize()));
    if let Some(mime) = get_mime_from_filename(source) {
        infos.mimetype = Some(mime);
    }
    Ok(())
}

/// The range of the CTR nonce that starts a password-encrypted file: its first 16
/// bytes (the end is inclusive).
fn ctr_nonce_range() -> RangeDefinition {
    RangeDefinition {
        start: Some(0),
        end: Some(CTR_NONCE_SIZE - 1),
    }
}

/// Reads the CTR nonce of a password-encrypted file from what its source answered for
/// [`ctr_nonce_range`]. The range goes to the read too: a plugin's source answers a
/// request, which only the read sends, and it would ask for the whole file without it.
async fn read_ctr_nonce(
    read: SourceRead,
    library_id: &str,
    mc: Option<(ModelController, &ConnectedUser)>,
) -> RsResult<[u8; 16]> {
    let mut reader = read
        .into_reader(Some(library_id), Some(ctr_nonce_range()), None, mc, None)
        .await?;
    let mut nonce = [0u8; 16];
    tokio::io::AsyncReadExt::read_exact(&mut reader.stream, &mut nonce).await?;
    Ok(nonce)
}

pub struct MediaSource {
    pub id: String,
    pub source: String,
    pub name: String,
    pub kind: FileType,
    pub thumb_size: Option<u64>,
    pub size: Option<u64>,

    pub mime: String,
}

#[derive(Debug)]
struct TempArchiveCleanup {
    _path: tempfile::TempPath,
}

impl Cleanup for TempArchiveCleanup {}

impl TryFrom<Media> for MediaSource {
    type Error = crate::model::error::Error;
    fn try_from(value: Media) -> std::prelude::v1::Result<Self, Self::Error> {
        let source = value
            .source
            .ok_or(crate::model::error::Error::NoSourceForMedia)?;
        Ok(MediaSource {
            id: value.id,
            source,
            name: value.name,
            kind: value.kind,
            thumb_size: value.thumbsize,
            size: value.size,
            mime: value.mimetype,
        })
    }
}

impl ModelController {
    const MAX_ZIP_PAGE_SIZE: u64 = 512 * 1024 * 1024;

    fn zip_options() -> ZipOptions {
        ZipOptions {
            max_uncompressed_size_per_file: Self::MAX_ZIP_PAGE_SIZE,
            ..ZipOptions::untrusted()
        }
    }

    fn is_rar_archive(name: &str, mime: &str) -> bool {
        match PathBuf::from(name)
            .extension()
            .and_then(|extension| extension.to_str())
            .map(|extension| extension.to_ascii_lowercase())
            .as_deref()
        {
            Some("rar" | "cbr") => true,
            Some("zip" | "cbz") => false,
            _ => matches!(
                mime,
                "application/vnd.comicbook-rar"
                    | "application/x-cbr"
                    | "application/vnd.rar"
                    | "application/x-rar"
                    | "application/x-rar-compressed"
            ),
        }
    }

    fn archive_entry_name(name: Option<String>, page: usize) -> String {
        name.and_then(|name| {
            name.replace('\\', "/")
                .rsplit('/')
                .find(|component| !component.is_empty() && *component != "." && *component != "..")
                .map(str::to_owned)
        })
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| format!("{page:04}"))
    }

    fn album_zip_entry(name: String) -> ZipEntryBuilder {
        // Album images are already compressed, so level 1 avoids spending CPU for negligible
        // size savings while retaining broad support for streamed data-descriptor entries.
        ZipEntryBuilder::new(name.into(), Compression::Deflate)
            .deflate_option(DeflateOption::Other(1))
    }

    fn zip_page_indexes<R>(archive: &ZipArchiveReader<R>) -> Vec<usize> {
        let files = archive
            .cdrs()
            .iter()
            .enumerate()
            .filter(|(_, entry)| !entry.insecure_file_name.as_bytes().ends_with(b"/"))
            .map(|(index, _)| index)
            .collect::<Vec<_>>();
        let images = files
            .iter()
            .copied()
            .filter(|index| {
                let name =
                    String::from_utf8_lossy(archive.cdrs()[*index].insecure_file_name.as_bytes());
                is_image_name(std::path::Path::new(name.as_ref()))
            })
            .collect::<Vec<_>>();
        if images.is_empty() { files } else { images }
    }

    async fn count_zip_pages<R>(reader: R) -> RsResult<usize>
    where
        R: FuturesAsyncBufRead + FuturesAsyncSeek + Unpin + Send + Sync + 'static,
    {
        let archive = ZipArchiveReader::open_with_options(reader, Self::zip_options())
            .await
            .map_err(|error| RsError::Error(format!("Unable to open ZIP archive: {error}")))?;
        Ok(Self::zip_page_indexes(&archive).len())
    }

    async fn extract_zip_page<R>(
        reader: R,
        page: usize,
        cleanup: Option<tempfile::TempPath>,
    ) -> RsResult<SourceRead>
    where
        R: FuturesAsyncBufRead + FuturesAsyncSeek + Unpin + Send + Sync + 'static,
    {
        let page_index = page
            .checked_sub(1)
            .ok_or_else(|| RsError::Error("Page index must be >= 1".to_string()))?;
        let archive = ZipArchiveReader::open_with_options(reader, Self::zip_options())
            .await
            .map_err(|error| RsError::Error(format!("Unable to open ZIP archive: {error}")))?;
        let indexes = Self::zip_page_indexes(&archive);
        let archive_index = indexes.get(page_index).copied().ok_or_else(|| {
            RsError::Error(format!(
                "Unable to get ZIP page {page}. Pages in archive: {}",
                indexes.len()
            ))
        })?;
        let entry = &archive.cdrs()[archive_index];
        let size = entry
            .uncompressed_size()
            .map_err(|error| RsError::Error(format!("Invalid ZIP page size: {error}")))?;
        let name = Some(String::from_utf8_lossy(entry.insecure_file_name.as_bytes()).into_owned());
        let file = archive
            .file_oneshot(archive_index)
            .await
            .map_err(|error| RsError::Error(format!("Unable to open ZIP page: {error}")))?;
        let async_reader: AsyncReadPinBox = Box::pin(file.compat());
        Ok(SourceRead::Stream(FileStreamResult {
            stream: async_reader,
            size: Some(size),
            accept_range: false,
            range: None,
            mime: None,
            name,
            cleanup: cleanup
                .map(|path| Box::new(TempArchiveCleanup { _path: path }) as Box<dyn Cleanup>),
        }))
    }

    /// A page read from an archive, as the media's file.
    fn archive_page_read(data: Vec<u8>, name: Option<String>) -> SourceRead {
        let size = data.len() as u64;
        let async_reader: AsyncReadPinBox = Box::pin(std::io::Cursor::new(data));
        SourceRead::Stream(FileStreamResult {
            stream: async_reader,
            size: Some(size),
            accept_range: false,
            range: None,
            mime: None,
            name,
            cleanup: None,
        })
    }

    async fn extract_rar_page(path: PathBuf, page: usize) -> RsResult<SourceRead> {
        let page = tokio::task::spawn_blocking(move || read_rar_page(&path, page)).await??;
        let size = page.data.len() as u64;
        let async_reader: AsyncReadPinBox = Box::pin(std::io::Cursor::new(page.data));
        Ok(SourceRead::Stream(FileStreamResult {
            stream: async_reader,
            size: Some(size),
            accept_range: false,
            range: None,
            mime: None,
            name: Some(page.name),
            cleanup: None,
        }))
    }

    async fn spool_to_temp(
        mut reader: AsyncReadPinBox,
        suffix: &str,
    ) -> RsResult<tempfile::TempPath> {
        let temp = tempfile::Builder::new().suffix(suffix).tempfile()?;
        let (file, path) = temp.into_parts();
        let mut file = tokio::fs::File::from_std(file);
        tokio::io::copy(&mut reader, &mut file).await?;
        file.flush().await?;
        drop(file);
        Ok(path)
    }

    /// The size of a stored file, read with a one-byte range. `None` when the source
    /// does not say (not a stream).
    async fn stored_size(source: &dyn Source, path: &str) -> RsResult<Option<u64>> {
        let probe = RangeDefinition {
            start: Some(0),
            end: Some(0),
        };
        Ok(match source.get_file(path, Some(probe)).await? {
            SourceRead::Stream(reader) => reader.range.and_then(|range| range.size),
            _ => None,
        })
    }

    /// Wraps a SourceRead stream with CTR decryption (consumes and rebuilds).
    fn decrypt_source_read(source_read: SourceRead, key: &[u8; 32]) -> SourceRead {
        match source_read {
            SourceRead::Stream(mut reader) => {
                let placeholder: AsyncReadPinBox = Box::pin(tokio::io::empty());
                let original_stream = std::mem::replace(&mut reader.stream, placeholder);
                let decrypted: AsyncReadPinBox =
                    Box::pin(CtrDecryptReader::new(original_stream, key));
                reader.stream = decrypted;
                reader.size = reader.size.map(|s| s.saturating_sub(CTR_NONCE_SIZE));
                SourceRead::Stream(reader)
            }
            other => other,
        }
    }

    /// Helper to aggregate lookup fields from multiple requests into a single deduplicated list
    fn aggregate_lookup_field<F>(requests: &[RsRequest], getter: F) -> Option<Vec<String>>
    where
        F: Fn(&RsRequest) -> Option<Vec<String>>,
    {
        let mut result: Vec<String> = Vec::new();
        for request in requests {
            if let Some(values) = getter(request) {
                for value in values {
                    if !result.contains(&value) {
                        result.push(value);
                    }
                }
            }
        }
        if result.is_empty() {
            None
        } else {
            Some(result)
        }
    }

    /// Check if a media with the same origin already exists, and send duplicate notification if so
    async fn check_origin_duplicate(
        &self,
        store: &crate::model::store::sql::library::SqliteLibraryStore,
        origin: &mut RsLink,
        origin_filename: Option<String>,
        ignore_duplicate: bool,
        tx_progress: Option<&mpsc::Sender<RsProgress>>,
        upload_id: &str,
    ) -> RsResult<()> {
        origin.file = origin_filename;
        if !ignore_duplicate {
            if let Some(existing) = store
                .get_media_by_origin(origin.clone())
                .await
                .map(|iwr| iwr.item)
            {
                if let Some(tx) = tx_progress {
                    let _ = tx
                        .send(RsProgress {
                            media: None,
                            id: upload_id.to_string(),
                            total: existing.size,
                            current: existing.size,
                            kind: RsProgressType::Duplicate(existing.id.clone()),
                            filename: Some(existing.name.to_owned()),
                        })
                        .await;
                }
                return Err(Error::Duplicate(
                    existing.id.to_owned(),
                    MediaElement::Media(existing),
                )
                .into());
            }
        }
        Ok(())
    }

    /// Check if a media with the same hash already exists, and remove the written file if
    /// so. Gives the file back when it is new.
    async fn check_hash_duplicate(
        &self,
        store: &crate::model::store::sql::library::SqliteLibraryStore,
        file: UnsavedFile,
        hash: &str,
        tx_progress: Option<&mpsc::Sender<RsProgress>>,
        upload_id: &str,
    ) -> RsResult<UnsavedFile> {
        if let Some(existing) = store
            .get_media_by_hash(hash.to_owned(), true)
            .await
            .map(|iwr| iwr.item)
        {
            file.discard().await?;
            if let Some(tx) = tx_progress {
                let _ = tx
                    .send(RsProgress {
                        media: None,
                        id: upload_id.to_string(),
                        total: existing.size,
                        current: existing.size,
                        kind: RsProgressType::Duplicate(existing.id.clone()),
                        filename: Some(existing.name.to_owned()),
                    })
                    .await;
            }
            return Err(
                Error::Duplicate(existing.id.to_owned(), MediaElement::Media(existing)).into(),
            );
        }
        Ok(file)
    }

    /// Try to load a thumbnail from a URL request
    /// Loads a media's thumbnail from its request, with the headers it carries.
    async fn load_thumbnail(&self, library_id: &str, media_id: &str, request: RsRequest) -> bool {
        let thumb_reader = SourceRead::Request(request)
            .into_reader(
                Some(library_id),
                None,
                None,
                Some((self.clone(), &ConnectedUser::ServerAdmin)),
                None,
            )
            .await;

        if let Ok(reader) = thumb_reader {
            let r = self
                .update_media_image(
                    library_id,
                    media_id,
                    reader.stream,
                    &ConnectedUser::ServerAdmin,
                )
                .await;
            if r.is_ok() {
                println!("Loaded thumb from request");
                return true;
            }
        }
        false
    }

    pub async fn get_medias(
        &self,
        library_id: &str,
        mut query: MediaQuery,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<ItemWithRelations<Media>>> {
        let with_embeddings = query.embedding == Some(true);
        let (query, limits) = self
            .media_listing_scope(library_id, query, requesting_user)
            .await?;
        // A text search is ranked by content when the library has embeddings.
        let mut medias = match self
            .search_medias_hybrid(library_id, &query, &limits, requesting_user)
            .await?
        {
            Some(medias) => medias,
            None => {
                let store = self.store.get_library_store(library_id)?;
                store.get_medias(query, limits).await?
            }
        };
        if with_embeddings {
            self.add_media_embeddings(library_id, &mut medias).await?;
        }
        Ok(medias)
    }

    /// What a user may list in a library: the query narrowed to what they can see,
    /// and their limits. Anything returning medias to a user must go through it.
    pub(super) async fn media_listing_scope(
        &self,
        library_id: &str,
        mut query: MediaQuery,
        requesting_user: &ConnectedUser,
    ) -> RsResult<(MediaQuery, LibraryLimits)> {
        if query.gps_square.iter().any(|value| !value.is_finite()) {
            return Err(RsError::InvalidParams(format!(
                "invalid map area: {:?}",
                query.gps_square
            )));
        }
        if let Ok(key) = requesting_user.check_upload_key(library_id) {
            // UploadKey: can only see medias uploaded with this key
            query.uploadkey = Some(key.id.clone());
            return Ok((query, LibraryLimits::default()));
        }
        let progress_user = self
            .get_library_mapped_user(library_id, requesting_user.user_id()?)
            .await
            .ok();
        let mut limits = requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        limits.user_id = progress_user;
        Ok((query, limits))
    }

    pub async fn count_medias(
        &self,
        library_id: &str,
        query: MediaQuery,
        requesting_user: &ConnectedUser,
    ) -> RsResult<u64> {
        let (query, limits) = self
            .media_listing_scope(library_id, query, requesting_user)
            .await?;
        let store = self.store.get_library_store(library_id)?;
        Ok(store.count_medias(query, limits).await?)
    }
    /// The medias of `query` with a position, grouped into map cells of `cell` degrees
    /// (`GET /libraries/{id}/medias/geo`). The cell size is kept between
    /// `MEDIA_GEO_MIN_CELL` and 180 degrees.
    pub async fn get_medias_geo(
        &self,
        library_id: &str,
        query: MediaQuery,
        cell: f64,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<MediaGeoCell>> {
        if !cell.is_finite() || cell <= 0.0 {
            return Err(RsError::InvalidParams(format!(
                "invalid map cell size: {cell}"
            )));
        }
        let cell = cell.clamp(MEDIA_GEO_MIN_CELL, 180.0);
        let (query, limits) = self
            .media_listing_scope(library_id, query, requesting_user)
            .await?;
        let store = self.store.get_library_store(library_id)?;
        Ok(store.get_medias_geo(query, cell, limits).await?)
    }

    pub async fn get_medias_to_backup(
        &self,
        library_id: &str,
        query: MediaQuery,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<MediaBackup>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let store = self.store.get_library_store(library_id)?;
        let medias = store.get_all_medias_to_backup(query).await?;
        Ok(medias)
    }

    pub async fn get_media(
        &self,
        library_id: &str,
        media_id: String,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<ItemWithRelations<Media>>> {
        requesting_user.check_file_role(library_id, &media_id, LibraryRole::Read)?;
        let store = self.store.get_library_store(library_id)?;
        let mut media = store
            .get_media(&media_id, requesting_user.user_id().ok())
            .await?;
        if let Some(ref mut media) = media {
            if !requesting_user.is_admin() {
                media.item.source = None;
            }
        }
        Ok(media)
    }

    pub async fn get_media_by_hash(
        &self,
        library_id: &str,
        hash: String,
        check_original: bool,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<ItemWithRelations<Media>>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let store = self.store.get_library_store(library_id)?;
        let mut media = store.get_media_by_hash(hash, check_original).await;

        if let Some(media) = &mut media {
            if !requesting_user.is_admin() {
                media.item.source = None;
            }
        }
        Ok(media)
    }

    pub async fn update_media(
        &self,
        library_id: &str,
        media_id: String,
        mut update: MediaForUpdate,
        notif: bool,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Media> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let store = self.store.get_library_store(library_id)?;
        // A missing media is a 404 (a client replaying queued changes drops them),
        // checked before anything is written for it (its rating, its progress).
        if store
            .get_media(&media_id, requesting_user.user_id().ok())
            .await?
            .is_none()
        {
            return Err(Error::MediaNotFound(media_id).into());
        }
        if let Some(origin) = &update.origin_url {
            update.origin = Some(
                self.exec_parse(
                    Some(library_id.to_owned()),
                    origin.to_owned(),
                    requesting_user,
                )
                .await?,
            )
        }

        if let Some(rating) = update.rating.clone() {
            self.set_media_rating(
                library_id,
                ElementType::Media,
                media_id.clone(),
                rating as f64,
                requesting_user,
            )
            .await?;
        }
        if let Some(progress) = update.progress.clone() {
            self.set_media_progress(
                library_id,
                media_id.clone(),
                progress as u64,
                requesting_user,
            )
            .await?;
        }

        store
            .update_media(&media_id, update, requesting_user.user_id().ok())
            .await?;
        let media = store
            .get_media(&media_id, requesting_user.user_id().ok())
            .await?
            .ok_or(SourcesError::UnableToFindMedia(
                library_id.to_string(),
                media_id.to_string(),
                "update_media".to_string(),
            ))?;
        if notif {
            self.send_media(MediasMessage {
                library: library_id.to_string(),
                medias: vec![MediaWithAction {
                    media: media.clone(),
                    action: ElementAction::Updated,
                }],
            });
        }
        Ok(media.item)
    }

    pub fn send_media(&self, message: MediasMessage) {
        self.broadcast_sse(SseEvent::Medias(message));
    }

    pub fn send_upload_progress(&self, message: UploadProgressMessage) {
        self.broadcast_sse(SseEvent::UploadProgress(message));
    }

    /// Sends how far a conversion is, with its time left once known.
    pub fn send_convert_progress(&self, mut message: ConvertMessage) {
        self.convert_times_left.fill(&mut message.progress);
        self.broadcast_sse(SseEvent::ConvertProgress(message));
    }

    pub async fn add_media(
        &self,
        library_id: &str,
        new_media: MediaForAdd,
        notif: bool,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Media> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let gate = self.library_encryption_gate(library_id).await;
        let _migration_guard = gate.read().await;
        self.ensure_library_encryption_writable(library_id).await?;
        let store = self.store.get_library_store(library_id)?;
        let media: MediaForInsert = new_media.into_insert();
        store.add_media(media.clone()).await?;
        let new_file = self
            .get_media(library_id, media.id.clone(), requesting_user)
            .await?
            .ok_or(SourcesError::UnableToFindMedia(
                library_id.to_string(),
                media.id.to_string(),
                "add_media".to_string(),
            ))?;
        if notif {
            self.send_media(MediasMessage {
                library: library_id.to_string(),
                medias: vec![MediaWithAction {
                    media: new_file.clone(),
                    action: ElementAction::Added,
                }],
            });
        }
        Ok(new_file.item)
    }

    /// Delete in batches so title deletion is not limited to the first media page.
    pub(super) async fn remove_matching_medias(
        &self,
        library_id: &str,
        mut query: MediaQuery,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        query.limit = Some(200);
        let store = self.store.get_library_store(library_id)?;
        loop {
            let medias = store
                .get_medias(query.clone(), LibraryLimits::default())
                .await?;
            if medias.is_empty() {
                return Ok(());
            }
            for media in medias {
                self.remove_media(library_id, &media.item.id, requesting_user)
                    .await?;
            }
        }
    }

    pub(super) async fn send_updated_medias(
        &self,
        library_id: &str,
        media_ids: Vec<String>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        let store = self.store.get_library_store(library_id)?;
        let mut medias = Vec::with_capacity(media_ids.len());
        for media_id in media_ids {
            if let Some(media) = store
                .get_media(&media_id, requesting_user.user_id().ok())
                .await?
            {
                medias.push(MediaWithAction {
                    media,
                    action: ElementAction::Updated,
                });
            }
        }
        if !medias.is_empty() {
            self.send_media(MediasMessage {
                library: library_id.to_string(),
                medias,
            });
        }
        Ok(())
    }

    pub async fn remove_media(
        &self,
        library_id: &str,
        media_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Media> {
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        let store = self.store.get_library_store(library_id)?;
        let existing = store
            .get_media(media_id, requesting_user.user_id().ok())
            .await?;
        if let Some(existing) = existing {
            self.remove_library_file(library_id, media_id, requesting_user)
                .await?;
            self.add_deleted(
                library_id,
                RsDeleted::media(media_id.to_owned()),
                requesting_user,
            )
            .await?;
            self.send_media(MediasMessage {
                library: library_id.to_string(),
                medias: vec![MediaWithAction {
                    media: existing.clone(),
                    action: ElementAction::Deleted,
                }],
            });
            Ok(existing.item)
        } else {
            Err(Error::MediaNotFound(media_id.to_string()).into())
        }
    }

    /// The thumbnail uploaded for a media of a library its clients encrypt, as it was
    /// sent (encrypted by the client): `None` when none was, the one its file embeds
    /// then being the media's.
    async fn uploaded_crypt_thumb(
        &self,
        library_id: &str,
        media_id: &str,
    ) -> RsResult<Option<FileStreamResult<AsyncReadPinBox>>> {
        let m = self.library_source_for_library(library_id).await?;
        let reader =
            match Self::open_library_image_file(&m, ".thumbs", media_id, &None, &None).await {
                Ok((_, SourceRead::Stream(reader))) => reader,
                Ok(_) | Err(crate::Error::Source(SourcesError::NotFound(_))) => return Ok(None),
                Err(error) => return Err(error),
            };
        if reader.size == Some(0) {
            return Ok(None);
        }
        let key = self.get_library_encryption_key(library_id).await;
        let mut reader = Self::decrypt_stream_if_needed(reader, &key);
        // Encrypted bytes: the client decrypts them with the media's IV.
        reader.mime = Some("application/octet-stream".to_string());
        Ok(Some(reader))
    }

    pub async fn media_image(
        &self,
        library_id: &str,
        media_id: &str,
        size: Option<ImageSize>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<FileStreamResult<AsyncReadPinBox>> {
        requesting_user.check_file_role(library_id, media_id, LibraryRole::Read)?;
        // Checked above: a share link of the file has no role on the library, which the
        // images are read with.
        let reader = &ConnectedUser::ServerAdmin;
        if self.cache_get_library_crypt(library_id).await {
            if let Some(uploaded) = self.uploaded_crypt_thumb(library_id, media_id).await? {
                return Ok(uploaded);
            }
            let store = self.store.get_library_store(library_id)?;
            let media_source =
                store
                    .get_media_source(media_id)
                    .await?
                    .ok_or(SourcesError::UnableToFindMedia(
                        library_id.to_string(),
                        media_id.to_string(),
                        "media_image".to_string(),
                    ))?;
            // Encrypted files embed their thumbnail; the server cannot generate a missing one.
            let thumb_size = media_source
                .thumb_size
                .filter(|size| *size > 0)
                .ok_or_else(|| SourcesError::NotFound(Some(format!("{media_id} thumbnail"))))?;
            // Range ends are inclusive: read exactly `thumb_size` bytes after the header.
            let range = RangeDefinition {
                start: Some(CRYPTO_HEADER_SIZE),
                end: Some(CRYPTO_HEADER_SIZE + thumb_size - 1),
            };
            let source = self.source_for_library(library_id).await?;
            let reader = source.get_file(&media_source.source, Some(range)).await?;
            if let SourceRead::Stream(mut reader) = reader {
                reader.range = None;
                reader.size = Some(thumb_size);
                return Ok(reader);
            } else {
                return Err(SourcesError::UnableToFindSource(
                    library_id.to_string(),
                    media_id.to_string(),
                    media_source.source,
                    "media_image".to_string(),
                )
                .into());
            }
        }

        let size = size.filter(|s| !(s == &ImageSize::Large || s == &ImageSize::Small));

        let result = self
            .library_image(library_id, ".thumbs", media_id, None, None, reader)
            .await;
        if let Err(error) = result {
            if let crate::Error::Source(SourcesError::NotFound(_)) = &error {
                self.generate_thumb(library_id, media_id, requesting_user)
                    .await?;
                self.library_image(library_id, ".thumbs", media_id, None, None, reader)
                    .await
            } else if let crate::Error::CorruptedImage = &error {
                self.generate_thumb(library_id, media_id, requesting_user)
                    .await?;
                self.library_image(library_id, ".thumbs", media_id, None, None, reader)
                    .await
            } else {
                Err(error)
            }
        } else {
            result
        }
    }

    pub async fn split_media(
        &self,
        library_id: &str,
        media_id: String,
        from: u32,
        to: u32,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Media> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let store = self.store.get_library_store(library_id)?;
        let media = store
            .get_media(&media_id, requesting_user.user_id().ok())
            .await?
            .ok_or(SourcesError::UnableToFindMedia(
                library_id.to_string(),
                media_id.to_string(),
                "split_media".to_string(),
            ))?
            .item;
        let mut infos: MediaForUpdate = media.clone().into();
        if file_type_from_mime_or_filename(&media.mimetype, &media.name) != FileType::Album {
            return Err(Error::ServiceError(
                "SPLIT".to_string(),
                Some(format!("{} media is not an album", media_id)),
            )
            .into());
        }
        if from == 0 || to < from || media.pages.is_some_and(|pages| to as usize > pages) {
            return Err(Error::ServiceError(
                "SPLIT".to_string(),
                Some(format!(
                    "Invalid album page range {from}-{to} (album has {} pages)",
                    media.pages.unwrap_or_default()
                )),
            )
            .into());
        }
        let filename = format!("{}-{}-{}.zip", remove_extension(&media.name), from, to);

        const MAX_SPLIT_TEMP_BYTES: u64 = 2 * 1024 * 1024 * 1024;
        let mut page_data = Vec::new();
        let mut total_temp_bytes = 0u64;
        for n in from..=to {
            let file = self
                .library_file(
                    library_id,
                    &media_id,
                    None,
                    MediaFileQuery {
                        page: Some(n),
                        ..Default::default()
                    },
                    requesting_user,
                )
                .await?;
            let filename = Self::archive_entry_name(file.filename(), n as usize);
            let reader = file
                .into_reader(
                    Some(library_id),
                    None,
                    None,
                    Some((self.clone(), requesting_user)),
                    None,
                )
                .await?;

            let temp = Self::spool_to_temp(reader.stream, ".split-page").await?;
            total_temp_bytes = total_temp_bytes
                .checked_add(tokio::fs::metadata(&temp).await?.len())
                .ok_or_else(|| RsError::Error("Split page size overflow".to_string()))?;
            if total_temp_bytes > MAX_SPLIT_TEMP_BYTES {
                return Err(Error::ServiceError(
                    "SPLIT".to_string(),
                    Some("Selected pages exceed the 2 GiB temporary-storage limit".to_string()),
                )
                .into());
            }
            page_data.push((filename, temp));
        }

        let m = self.source_for_library(&library_id).await?;
        // Read the encryption state only after the output provider has acquired the
        // maintenance guard. The writer and key then describe the same library epoch.
        let crypted = self.cache_get_library_crypt(library_id).await;
        let encryption_key = self.get_library_encryption_key(library_id).await;
        let id = nanoid!();
        let disk_filename = if crypted || encryption_key.is_some() {
            id.clone()
        } else {
            filename.clone()
        };
        let (source, file) = m.writerseek(&disk_filename).await?;
        // Until it is a media, a write that fails or stops leaves no file behind.
        let m = UnsavedFile::written(m, source.clone());
        let mut file: Pin<Box<dyn AsyncWrite + Send>> = if let Some(key) = &encryption_key {
            Box::pin(CtrEncryptWriter::new(file, key)?)
        } else {
            file
        };
        let mut zip_writer = ZipFileWriter::with_tokio(&mut file);
        let pages = page_data.len();
        for (filename, temp) in page_data {
            let builder = Self::album_zip_entry(filename);
            let mut entry = zip_writer
                .write_entry_stream(builder)
                .await
                .map_err(|error| {
                    Error::ServiceError(
                        "Unable to start ZIP entry".to_string(),
                        Some(error.to_string()),
                    )
                })?;
            let mut input = tokio::fs::File::open(&temp).await?.compat();
            futures::io::copy(&mut input, &mut entry).await?;
            entry.close().await.map_err(|error| {
                Error::ServiceError(
                    "Unable to save ZIP entry".to_string(),
                    Some(error.to_string()),
                )
            })?;
        }

        zip_writer
            .close()
            .await
            .map_err(|_| Error::ServiceError("Unable to close zip file".to_string(), None))?;
        file.flush().await?;
        file.shutdown().await?;
        drop(file);

        fill_plain_infos(&*m, &source, encryption_key.as_ref(), &mut infos).await?;

        if let Some(hash) = &infos.md5 {
            let existing = store
                .get_media_by_hash(hash.to_owned(), true)
                .await
                .map(|iwr| iwr.item);
            if let Some(existing) = existing {
                m.discard().await?;
                //let _ = tx_progress.send(RsProgress { id: upload_id.clone(), total: existing.size, current: existing.size, kind: RsProgressType::Duplicate(existing.id.clone()), filename: Some(existing.name.to_owned()) }).await;
                return Err(Error::Duplicate(
                    existing.id.to_owned(),
                    MediaElement::Media(existing),
                )
                .into());
            }
        }

        let mut new_file = MediaForAdd::default();
        new_file.name = filename.to_string();
        new_file.source = Some(source.to_string());
        new_file.mimetype = infos.mimetype.clone().unwrap_or(DEFAULT_MIME.to_owned());
        new_file.created = Some(
            infos
                .created
                .unwrap_or_else(|| Utc::now().timestamp_millis()),
        );
        new_file.pages = Some(pages);

        new_file.kind = FileType::Album;

        infos.name = None;
        infos.mimetype = None;
        infos.created = None;
        infos.pages = Some(pages);

        log_info(
            crate::tools::log::LogServiceType::Source,
            format!("New files {:?}", new_file),
        );
        log_info(
            crate::tools::log::LogServiceType::Source,
            format!("update {:?}", infos),
        );
        let insert = MediaForInsert {
            id: id.clone(),
            media: new_file,
        };
        let inserting = self.store.get_library_store(library_id)?;
        m.save(async move { Ok(inserting.add_media(insert).await?) })
            .await?;
        self.update_media(library_id, id.to_owned(), infos, false, requesting_user)
            .await?;
        let r = self
            .generate_thumb(&library_id, &id, &ConnectedUser::ServerAdmin)
            .await;
        if let Err(r) = r {
            log_error(
                crate::tools::log::LogServiceType::Source,
                format!("Unable to generate thumb {:#}", r),
            );
        }

        let media = store
            .get_media(&id, requesting_user.user_id().ok())
            .await?
            .ok_or(SourcesError::UnableToFindMedia(
                library_id.to_string(),
                id.to_string(),
                "split_media".to_string(),
            ))?;

        log_info(
            crate::tools::log::LogServiceType::Source,
            format!("splitted {:?}", media.item),
        );
        self.send_media(MediasMessage {
            library: library_id.to_string(),
            medias: vec![MediaWithAction {
                media: media.clone(),
                action: ElementAction::Added,
            }],
        });

        Ok(media.item)
    }

    pub async fn update_media_image(
        &self,
        library_id: &str,
        media_id: &str,
        mut reader: AsyncReadPinBox,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;

        // A library its clients encrypt: the image comes encrypted like the thumbnail
        // its file embeds, and is kept as sent (`media_image` serves it first).
        let converted = if self.cache_get_library_crypt(library_id).await {
            let mut data = Vec::new();
            reader.read_to_end(&mut data).await?;
            data
        } else {
            resize_image_reader(
                reader,
                512,
                crate::tools::image_tools::STORED_IMAGE_FORMAT,
                Some(crate::tools::image_tools::THUMB_QUALITY),
                false,
            )
            .await?
        };
        let reader = Cursor::new(converted);
        self.update_library_image(
            library_id,
            ".thumbs",
            media_id,
            &None,
            &None,
            reader,
            requesting_user,
        )
        .await?;
        let store = self.store.get_library_store(library_id)?;
        store.update_media_thumb(media_id.to_owned()).await?;
        let media = self
            .get_media(library_id, media_id.to_owned(), requesting_user)
            .await?
            .ok_or(SourcesError::UnableToFindMedia(
                library_id.to_string(),
                media_id.to_string(),
                "update_media_image".to_string(),
            ))?;
        self.send_media(MediasMessage {
            library: library_id.to_string(),
            medias: vec![MediaWithAction {
                media,
                action: ElementAction::Updated,
            }],
        });
        Ok(())
    }

    /// Names the content `library_file` serves for `query`, but for its size: another once
    /// the file is replaced, moved, or (on this machine) written again. None in a virtual
    /// library: its links are to files of others, which may change under the same link.
    pub async fn media_file_version(
        &self,
        library_id: &str,
        media_id: &str,
        query: &MediaFileQuery,
    ) -> RsResult<Option<String>> {
        if (self.cache_get_library(library_id).await).is_some_and(|library| library.is_virtual()) {
            return Ok(None);
        }
        let store = self.store.get_library_store(library_id)?;
        let source = (store.get_media_source(media_id).await?)
            .ok_or(SourcesError::UnableToFindMedia(
                library_id.to_string(),
                media_id.to_string(),
                "media_file_version".to_string(),
            ))?
            .source;
        let local = (self.source_for_library(library_id).await?).local_path(&source);
        let written = match local {
            Some(path) => (tokio::fs::metadata(path).await)
                .and_then(|file| file.modified())
                .ok(),
            None => None,
        };
        Ok(Some(format!(
            "{library_id}\n{media_id}\n{source}\n{written:?}\n{query:?}"
        )))
    }

    pub async fn library_file(
        &self,
        library_id: &str,
        media_id: &str,
        mut range: Option<RangeDefinition>,
        query: MediaFileQuery,
        requesting_user: &ConnectedUser,
    ) -> RsResult<SourceRead> {
        requesting_user.check_file_role(library_id, media_id, LibraryRole::Read)?;
        let store = self.store.get_library_store(library_id)?;
        let existing =
            store
                .get_media_source(&media_id)
                .await?
                .ok_or(SourcesError::UnableToFindMedia(
                    library_id.to_string(),
                    media_id.to_string(),
                    "library_file".to_string(),
                ))?;
        let crypted = self
            .cache_get_library(library_id)
            .await
            .and_then(|l| l.crypt)
            .unwrap_or(false);
        let encryption_key = if !query.raw {
            self.get_library_encryption_key(library_id).await
        } else {
            None
        };
        let client_range = range.clone();

        let m = self.source_for_library(library_id).await?;
        // A client-encrypted media is served without its header and thumbnail: the
        // client's range addresses that data part (see `RangeDefinition::within`).
        // Raw requests address the whole file and go through untouched.
        let crypted_data_offset = CRYPTO_HEADER_SIZE + existing.thumb_size.unwrap_or(0);
        if crypted && !query.raw {
            range = Some(
                client_range
                    .as_ref()
                    .map(|r| r.within(crypted_data_offset, existing.size))
                    .unwrap_or(RangeDefinition {
                        start: Some(crypted_data_offset),
                        end: None,
                    }),
            );
        }
        // For password-encrypted files, adjust range to account for CTR nonce prefix
        if encryption_key.is_some() {
            // A suffix must stay within the plaintext: it needs the stored size.
            let plaintext_len = match &range {
                Some(r) if r.is_suffix() => Self::stored_size(m.as_ref(), &existing.source)
                    .await?
                    .map(|size| size.saturating_sub(CTR_NONCE_SIZE)),
                _ => None,
            };
            // No range = read full file including nonce
            range = range.map(|r| r.within(CTR_NONCE_SIZE, plaintext_len));
        }
        let is_rar = Self::is_rar_archive(&existing.name, &existing.mime);
        let archive_page =
            (existing.kind == FileType::Album || is_rar) && !query.raw && query.page.is_some();
        // Names the archive for its page list kept between pages (`zip_range`).
        let archive_key = format!(
            "{library_id}/{media_id}/{}/{:?}",
            existing.source, existing.size
        );
        if archive_page {
            let page = query.page.unwrap_or(1) as usize;

            // A password-encrypted ZIP from a source answering ranges: its page list
            // and the page only, decrypted where they are (CTR).
            if let Some(ref key) = encryption_key {
                if !is_rar {
                    // `read` holds the source's maintenance guard while the ranges are read.
                    let read = m.get_file(&existing.source, None).await?;
                    if let Some(request) = ranged_link(&read) {
                        match extract_zip_page_from_request(
                            &request,
                            page,
                            None,
                            Some(key),
                            &archive_key,
                        )
                        .await
                        {
                            Ok((data, name)) => return Ok(Self::archive_page_read(data, name)),
                            Err(error) => log_error(
                                LogServiceType::Source,
                                format!(
                                    "Ranged encrypted ZIP page failed, reading it all: {error}"
                                ),
                            ),
                        }
                    }
                    drop(read);
                }
            }

            // Otherwise password-encrypted archives must be decrypted from the beginning
            // before their directory can be read. A temporary file keeps memory bounded
            // and gives ZIP a seekable reader and UnRAR the filesystem path it requires.
            if let Some(ref key) = encryption_key {
                let full_read = m.get_file(&existing.source, None).await?;
                let full_read = full_read
                    .into_reader(
                        Some(library_id),
                        None,
                        None,
                        Some((self.clone(), &requesting_user)),
                        None,
                    )
                    .await?;
                let decrypted: AsyncReadPinBox =
                    Box::pin(CtrDecryptReader::new(full_read.stream, key));
                if is_rar {
                    let temp_path = Self::spool_to_temp(decrypted, ".rar").await?;
                    return Self::extract_rar_page(temp_path.to_path_buf(), page).await;
                }
                let temp_path = Self::spool_to_temp(decrypted, ".zip").await?;
                let file = tokio::fs::File::open(&temp_path).await?;
                let reader = tokio::io::BufReader::with_capacity(64 * 1024, file).compat();
                return Self::extract_zip_page(reader, page, Some(temp_path)).await;
            }

            let local_path = m.local_path(&existing.source);
            if let Some(local_path) = local_path {
                if is_rar {
                    return Self::extract_rar_page(local_path, page).await;
                }
                let file = tokio::fs::File::open(local_path).await?;
                let reader = tokio::io::BufReader::with_capacity(64 * 1024, file).compat();
                return Self::extract_zip_page(reader, page, None).await;
            }
        }

        let mut reader_response = m.get_file(&existing.source, range.clone()).await?;
        if archive_page {
            let page = query.page.unwrap_or(1) as usize;
            if is_rar {
                let reader = reader_response
                    .into_reader(
                        Some(library_id),
                        None,
                        None,
                        Some((self.clone(), &requesting_user)),
                        None,
                    )
                    .await?;
                let temp_path = Self::spool_to_temp(reader.stream, ".rar").await?;
                return Self::extract_rar_page(temp_path.to_path_buf(), page).await;
            }
            if let Some(request) = ranged_link(&reader_response) {
                if let Ok((data, name)) =
                    extract_zip_page_from_request(&request, page, existing.size, None, &archive_key)
                        .await
                {
                    return Ok(Self::archive_page_read(data, name));
                }
            }
            let reader = reader_response
                .into_reader(
                    Some(library_id),
                    None,
                    None,
                    Some((self.clone(), &requesting_user)),
                    None,
                )
                .await?;
            let temp_path = Self::spool_to_temp(reader.stream, ".zip").await?;
            let file = tokio::fs::File::open(&temp_path).await?;
            let reader = tokio::io::BufReader::with_capacity(64 * 1024, file).compat();
            return Self::extract_zip_page(reader, page, Some(temp_path)).await;
        }

        if crypted && !query.raw {
            if let SourceRead::Stream(reader) = &mut reader_response {
                // The answer describes the data part: a 206 relative to it for a range
                // request, the whole data part (200) otherwise.
                reader.range = match client_range {
                    Some(_) => reader
                        .range
                        .take()
                        .map(|r| r.relative_to(crypted_data_offset)),
                    None => None,
                };
            }
        }

        // Password-based CTR decryption (separate from client-side crypt flag)
        if let Some(ref key) = encryption_key {
            // Resolve both direct and guarded provider results so decryption wraps the
            // actual response stream and retains the maintenance guard for its lifetime.
            let stream_reader = reader_response
                .into_reader(
                    Some(library_id),
                    range.clone(),
                    None,
                    Some((self.clone(), &requesting_user)),
                    None,
                )
                .await?;
            reader_response = SourceRead::Stream(stream_reader);

            if let Some(ref original_range) = client_range {
                // Range request: read nonce separately, then decrypt at offset
                let nonce_read = m
                    .get_file(&existing.source, Some(ctr_nonce_range()))
                    .await?;
                let nonce = read_ctr_nonce(
                    nonce_read,
                    library_id,
                    Some((self.clone(), requesting_user)),
                )
                .await?;

                if let SourceRead::Stream(ref mut stream_reader) = reader_response {
                    // Never decrypt the nonce as data (a suffix longer than the
                    // plaintext, when the stored size could not be read).
                    if let Some(answered) = &stream_reader.range {
                        if answered.start.is_some_and(|start| start < CTR_NONCE_SIZE) {
                            let plaintext =
                                answered.size.unwrap_or(0).saturating_sub(CTR_NONCE_SIZE);
                            return Err(crate::Error::RangeNotSatisfiable(plaintext));
                        }
                    }
                    // The provider resolved the range in the file, nonce included (a
                    // suffix range too): the plaintext starts 16 bytes earlier, and the
                    // client gets plaintext coordinates.
                    stream_reader.range = stream_reader
                        .range
                        .take()
                        .map(|r| r.relative_to(CTR_NONCE_SIZE));
                    let plaintext_start = stream_reader
                        .range
                        .as_ref()
                        .and_then(|r| r.start)
                        .unwrap_or(original_range.start.unwrap_or(0));
                    let placeholder: AsyncReadPinBox = Box::pin(tokio::io::empty());
                    let original_stream = std::mem::replace(&mut stream_reader.stream, placeholder);
                    let decrypted: AsyncReadPinBox = Box::pin(CtrDecryptReader::new_at_offset(
                        original_stream,
                        key,
                        &nonce,
                        plaintext_start,
                    )?);
                    stream_reader.stream = decrypted;
                }
            } else {
                // No range: read full file including nonce, CtrDecryptReader reads nonce automatically
                reader_response = Self::decrypt_source_read(reader_response, key);
            }
        }

        if !query.unsupported_mime.is_empty() && !query.raw {
            if existing.kind == FileType::Photo
                && !IMAGES_MIME_FULL_BROWSER_SUPPORT.contains(&existing.mime.as_str())
                && (query.unsupported_mime.contains(&existing.mime)
                    || query.unsupported_mime.contains(&"all".to_owned()))
            {
                let mut data = reader_response
                    .into_reader(
                        Some(library_id),
                        range,
                        None,
                        Some((self.clone(), &requesting_user)),
                        None,
                    )
                    .await?;
                // JPEG: quick to encode, and it keeps the colour profile, so a Display
                // P3 photo keeps its colours where the viewer can show them.
                let resized =
                    convert_image_reader(data.stream, image::ImageFormat::Jpeg, Some(85), true)
                        .await?;
                let len = resized.len();
                let resized = Cursor::new(resized);
                Ok(SourceRead::Stream(FileStreamResult {
                    stream: Box::pin(resized),
                    size: Some(len as u64),
                    accept_range: false,
                    range: None,
                    mime: Some("image/jpeg".to_owned()),
                    name: Some("converted.jpg".to_owned()),
                    cleanup: None,
                }))
            } else {
                Ok(reader_response)
            }
        } else {
            Ok(reader_response)
        }
    }
    pub fn process_media_spawn(
        &self,
        library_id: String,
        media_id: String,
        thumb: bool,
        predict: bool,
        requesting_user: ConnectedUser,
    ) {
        let mc = self.clone();
        tokio::spawn(async move {
            loop {
                let result = mc
                    .process_media(&library_id, &media_id, thumb, predict, &requesting_user)
                    .await;
                match result {
                    Err(crate::Error::Model(
                        crate::model::error::Error::LibraryEncryptionUnavailable(_),
                    )) => tokio::time::sleep(Duration::from_secs(60)).await,
                    Err(error) => {
                        log_error(
                            crate::tools::log::LogServiceType::Source,
                            format!(
                                "Unable to process media {} for predictions: {:?}",
                                media_id, error
                            ),
                        );
                        break;
                    }
                    Ok(()) => break,
                }
            }
        });
    }

    pub async fn reprocess_video_after_thumbnail_change(
        &self,
        library_id: &str,
        media_id: &str,
        predict: bool,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        let existing_face_ids = self
            .get_media_faces(library_id, media_id, requesting_user)
            .await?
            .into_iter()
            .map(|face| face.id)
            .collect::<Vec<_>>();
        let video_images = self
            .video_processing_images(library_id, media_id, requesting_user)
            .await?;

        self.process_media_faces_with_video_images(
            library_id,
            media_id,
            requesting_user,
            None,
            Some(&video_images),
        )
        .await?;

        // Existing assigned faces remain available while matching the new
        // detections. Remove them only after replacement detection succeeds.
        for face_id in existing_face_ids {
            if let Err(e) = self
                .delete_face(library_id, &face_id, requesting_user)
                .await
            {
                log_error(
                    LogServiceType::Other,
                    format!(
                        "Failed to remove superseded face {} from video {}: {}",
                        face_id, media_id, e
                    ),
                );
            }
        }

        if predict {
            match self
                .prediction_with_video_images(
                    library_id,
                    media_id,
                    true,
                    requesting_user,
                    false,
                    Some(&video_images),
                )
                .await
            {
                Ok(_) | Err(crate::Error::NoModelFound) => {}
                Err(e) => return Err(e),
            }
        }

        let media = self
            .get_media(library_id, media_id.to_owned(), requesting_user)
            .await?
            .ok_or(SourcesError::UnableToFindMedia(
                library_id.to_string(),
                media_id.to_string(),
                "reprocess_video_after_thumbnail_change".to_string(),
            ))?;
        self.send_media(MediasMessage {
            library: library_id.to_string(),
            medias: vec![MediaWithAction {
                media,
                action: ElementAction::Updated,
            }],
        });

        Ok(())
    }

    pub async fn process_media(
        &self,
        library_id: &str,
        media_id: &str,
        thumb: bool,
        predict: bool,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        if thumb {
            let _ = self
                .generate_thumb(library_id, media_id, requesting_user)
                .await;
        }
        self.cache_check_library_notcrypt(library_id).await?;

        let existing = self
            .get_media(library_id, media_id.to_owned(), requesting_user)
            .await?
            .ok_or(SourcesError::UnableToFindMedia(
                library_id.to_string(),
                media_id.to_string(),
                "process_media".to_string(),
            ))?
            .item;

        let effective_kind = file_type_from_mime_or_filename(&existing.mimetype, &existing.name);
        if effective_kind == FileType::Video {
            let r = self
                .update_video_infos(library_id, media_id, requesting_user, false)
                .await;
            if let Err(r) = r {
                log_error(
                    LogServiceType::Source,
                    format!("unable to get video infos for {}: {:?}", media_id, r),
                );
            }
        } else if effective_kind == FileType::Photo {
            let r = self
                .update_photo_infos(library_id, media_id, requesting_user, false)
                .await;
            if let Err(r) = r {
                log_error(
                    LogServiceType::Source,
                    format!("unable to get photos infos for {}: {:?}", media_id, r),
                );
            }
        } else if effective_kind == FileType::Album {
            let r = self
                .update_album_infos(library_id, media_id, requesting_user, false)
                .await;
            if let Err(r) = r {
                log_error(
                    LogServiceType::Source,
                    format!("unable to get album infos for {}: {:?}", media_id, r),
                );
            }
        }

        let video_images = if effective_kind == FileType::Video {
            match self
                .video_processing_images(library_id, media_id, requesting_user)
                .await
            {
                Ok(images) => Some(images),
                Err(e) => {
                    log_error(
                        LogServiceType::Source,
                        format!(
                            "Unable to load video analysis frames for {}: {:?}",
                            media_id, e
                        ),
                    );
                    None
                }
            }
        } else {
            None
        };

        let r = self
            .process_media_faces_with_video_images(
                library_id,
                media_id,
                requesting_user,
                None,
                video_images.as_deref(),
            )
            .await;
        if let Err(e) = r {
            log_error(
                LogServiceType::Source,
                format!("Face detection failed for {}: {:?}", media_id, e),
            );
        }

        if predict {
            let prediction_result = self
                .prediction_with_video_images(
                    library_id,
                    media_id,
                    true,
                    requesting_user,
                    false,
                    video_images.as_deref(),
                )
                .await;
            match prediction_result {
                Ok(_) => Ok(()),
                Err(crate::Error::NoModelFound) => {
                    log_info(
                        LogServiceType::Source,
                        format!("No prediction model found for library {}", library_id),
                    );
                    Ok(())
                }
                Err(e) => Err(e),
            }?;
        }
        let existing = self
            .get_media(library_id, media_id.to_owned(), requesting_user)
            .await?
            .ok_or(SourcesError::UnableToFindMedia(
                library_id.to_string(),
                media_id.to_string(),
                "process_media".to_string(),
            ))?;
        self.send_media(MediasMessage {
            library: library_id.to_string(),
            medias: vec![MediaWithAction {
                media: existing,
                action: ElementAction::Updated,
            }],
        });

        Ok(())
    }

    /// An upload or copy into a library: a file already there (same hash) answers its
    /// media, as an add of a link does (`download_library_url`). `add_library_file`
    /// keeps answering the duplicate, which the download flows need.
    pub async fn upload_library_file<T: Sized + AsyncRead + Send + Unpin>(
        &self,
        library_id: &str,
        filename: &str,
        infos: Option<MediaForUpdate>,
        reader: T,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Media> {
        match self
            .add_library_file(library_id, filename, infos, reader, requesting_user)
            .await
        {
            Err(error) => {
                self.already_added(library_id, error, &[], requesting_user)
                    .await
            }
            added => added,
        }
    }

    pub async fn add_library_file<T: Sized + AsyncRead + Send + Unpin>(
        &self,
        library_id: &str,
        filename: &str,
        infos: Option<MediaForUpdate>,
        reader: T,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Media> {
        let mut infos = infos.unwrap_or_default();
        let upload_id = infos.upload_id.get_or_insert_with(|| nanoid!()).clone();
        let tx_progress = self.create_progress_sender(library_id.to_owned(), Some(upload_id), None);
        self.add_library_file_telling(
            library_id,
            filename,
            infos,
            reader,
            tx_progress,
            requesting_user,
        )
        .await
    }

    /// As [`Self::add_library_file`], its progress told to `tx_progress`: the caller can
    /// tell there how it ended, after all of it.
    pub(super) async fn add_library_file_telling<T: Sized + AsyncRead + Send + Unpin>(
        &self,
        library_id: &str,
        filename: &str,
        mut infos: MediaForUpdate,
        reader: T,
        tx_progress: mpsc::Sender<RsProgress>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Media> {
        if requesting_user.check_upload_key(library_id).is_ok() {
            // UploadKey: allowed to write medias
        } else {
            requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        }
        let store = self.store.get_library_store(library_id)?;
        let upload_id = infos.upload_id.clone().unwrap_or_else(|| nanoid!());
        let crypted = self.cache_get_library_crypt(library_id).await;
        let m = self.source_for_library(&library_id).await?;

        let mut progress_reader = ProgressReader::new(
            reader,
            RsProgress {
                media: None,
                id: upload_id.clone(),
                total: infos.size,
                current: Some(0),
                kind: RsProgressType::Transfert,
                filename: Some(filename.to_owned()),
            },
            tx_progress.clone(),
        );

        let encryption_key = self.get_library_encryption_key(library_id).await;
        let id = nanoid!();
        let disk_filename = if encryption_key.is_some() {
            id.clone()
        } else {
            filename.to_string()
        };
        let (source, file) = m
            .writer(
                &disk_filename,
                infos.size.map(|s| {
                    if encryption_key.is_some() {
                        s + CTR_NONCE_SIZE
                    } else {
                        s
                    }
                }),
                infos.mimetype.clone(),
            )
            .await?;
        // Until it is a media, a write that fails or stops leaves no file behind. The
        // file, bound after, is closed first.
        let mut m = UnsavedFile::pending(m, source);
        let mut file = file;
        if let Some(ref key) = encryption_key {
            let mut enc_file = CtrEncryptWriter::new(file, key)?;
            copy(&mut progress_reader, &mut enc_file).await?;
            tokio::io::AsyncWriteExt::flush(&mut enc_file).await?;
            tokio::io::AsyncWriteExt::shutdown(&mut enc_file).await?;
        } else {
            copy(&mut progress_reader, &mut file).await?;
            file.flush().await?;
            file.shutdown().await?;
            drop(file);
        }
        let source = m.source().await?;
        drop(progress_reader);
        if !crypted {
            let _ = fill_plain_infos(&*m, &source, encryption_key.as_ref(), &mut infos).await;
        }
        if let Some(hash) = &infos.md5 {
            let existing = store
                .get_media_by_hash(hash.to_owned(), true)
                .await
                .map(|iwr| iwr.item);
            if let Some(existing) = existing {
                m.discard().await?;
                let _ = tx_progress
                    .send(RsProgress {
                        media: None,
                        id: upload_id.clone(),
                        total: existing.size,
                        current: existing.size,
                        kind: RsProgressType::Duplicate(existing.id.clone()),
                        filename: Some(existing.name.to_owned()),
                    })
                    .await;
                return Err(Error::Duplicate(
                    existing.id.to_owned(),
                    MediaElement::Media(existing),
                )
                .into());
            }
        }

        let upload_key_id = if let Ok(key) = requesting_user.check_upload_key(library_id) {
            Some(key.id.clone())
        } else {
            None
        };
        let mut new_file = MediaForAdd {
            name: filename.to_string(),
            source: Some(source.to_string()),
            mimetype: infos.mimetype.clone().unwrap_or(DEFAULT_MIME.to_owned()),
            created: Some(
                infos
                    .created
                    .unwrap_or_else(|| Utc::now().timestamp_millis()),
            ),
            iv: infos.iv.clone(),
            thumbsize: infos.thumbsize,
            uploader: requesting_user.user_id().ok(),
            uploadkey: upload_key_id,
            ..Default::default()
        };

        new_file.kind = file_type_from_mime_or_filename(&new_file.mimetype, &new_file.name);

        let store = self.store.get_library_store(library_id)?;
        let insert = MediaForInsert {
            id: id.clone(),
            media: new_file,
        };
        let inserting = self.store.get_library_store(library_id)?;
        m.save(async move { Ok(inserting.add_media(insert).await?) })
            .await?;
        let size = infos.size;
        self.update_media(library_id, id.to_owned(), infos, false, requesting_user)
            .await?;
        // The transfer's last event: after its progress, once nothing can fail it.
        let _ = tx_progress
            .send(RsProgress {
                media: None,
                id: upload_id,
                total: size,
                current: size,
                kind: RsProgressType::Finished,
                filename: Some(filename.to_owned()),
            })
            .await;
        let library: crate::model::libraries::ServerLibraryForRead = self
            .get_library(library_id, &ConnectedUser::ServerAdmin)
            .await?
            .ok_or(Error::LibraryNotFound(library_id.to_owned()))?;
        if !crypted {
            let _ = self
                .generate_thumb(&library_id, &id, &requesting_user)
                .await;
            self.process_media_spawn(
                library_id.to_string(),
                id.clone(),
                false,
                library.kind == LibraryType::Photos,
                requesting_user.clone(),
            );
        }

        let media = store
            .get_media(&id, requesting_user.user_id().ok())
            .await?
            .ok_or(SourcesError::UnableToFindMedia(
                library_id.to_string(),
                id.to_string(),
                "add_library_file".to_string(),
            ))?;
        self.send_media(MediasMessage {
            library: library_id.to_string(),
            medias: vec![MediaWithAction {
                media: media.clone(),
                action: ElementAction::Added,
            }],
        });

        Ok(media.item)
    }

    /// Adds what the requests point to, in a task of its own: a caller that stops waiting
    /// (a closed connection, a proxy's time limit) never stops a download half way. The
    /// download reports its progress, its failure included, by its events. Adding what is
    /// already in the library (the same origin or the same file) is not an error: it
    /// answers the media already there, with the people the add names that it lacks (a
    /// person's lookup add tags it).
    pub async fn download_library_url(
        &self,
        library_id: &str,
        mut files: RsGroupDownload,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<Media>> {
        self.give_media_ids(library_id, &mut files).await;
        self.download_given(library_id, files, requesting_user)
            .await
    }

    /// [`give_media_ids`] for a download into `library_id`: a virtual library stores each
    /// request as a media of its own, never an album, so each gets its id.
    pub async fn give_media_ids(
        &self,
        library_id: &str,
        files: &mut RsGroupDownload,
    ) -> Vec<String> {
        if (self.cache_get_library(library_id).await).is_some_and(|library| library.is_virtual()) {
            files.group = false;
        }
        give_media_ids(files)
    }

    /// [`Self::download_library_url`] of a download whose medias already have their ids
    /// ([`Self::give_media_ids`]).
    ///
    /// A request meeting a blocker (an anti-bot check, a sign-in, see `model::blockers`)
    /// waits on it, run again once it is done: its event is a `Failed` saying what it
    /// waits for, not a failure.
    pub async fn download_given(
        &self,
        library_id: &str,
        files: RsGroupDownload,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<Media>> {
        self.download_spawned(library_id, files, requesting_user, true)
            .await
    }

    /// [`Self::download_library_url`] for a work that waits on a blocker itself (an
    /// import of a person followed): a request meeting one doesn't wait on its own.
    pub(super) async fn download_for_import(
        &self,
        library_id: &str,
        mut files: RsGroupDownload,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<Media>> {
        self.give_media_ids(library_id, &mut files).await;
        self.download_spawned(library_id, files, requesting_user, false)
            .await
    }

    /// `join`: a request meeting a blocker waits on it, as the requesting user (one
    /// that can be looked up again: not a share token, a guest or an anonymous user).
    async fn download_spawned(
        &self,
        library_id: &str,
        files: RsGroupDownload,
        requesting_user: &ConnectedUser,
        join: bool,
    ) -> RsResult<Vec<Media>> {
        let wait = join
            .then(|| JobPrincipal::of(requesting_user))
            .flatten()
            .map(|principal| DownloadWait { principal });
        let (mc, library_id, user) = (self.clone(), library_id.to_owned(), requesting_user.clone());
        tokio::spawn(async move {
            mc.download_library_url_now(&library_id, files, &user, wait.as_ref())
                .await
        })
        .await?
    }

    /// `join`: a request meeting a blocker waits on it (an album as a whole).
    async fn download_library_url_now(
        &self,
        library_id: &str,
        files: RsGroupDownload,
        requesting_user: &ConnectedUser,
        join: Option<&DownloadWait>,
    ) -> RsResult<Vec<Media>> {
        let people = asked_people(&files);
        match self
            .download_library_url_new(library_id, files, requesting_user, join)
            .await
        {
            Err(error) => Ok(vec![
                self.already_added(library_id, error, &people, requesting_user)
                    .await?,
            ]),
            added => added,
        }
    }

    /// Tells the requests of a download whose blocker was dismissed that they failed (an
    /// album is told once, under its first request's ids).
    pub(super) fn fail_download(
        &self,
        library_id: &str,
        download: &RsGroupDownload,
        message: &str,
    ) {
        let told = if download.group { 1 } else { usize::MAX };
        for request in download.requests.iter().take(told) {
            let Some(id) = request.upload_id.clone().or(request.media_id.clone()) else {
                continue;
            };
            self.send_upload_progress(UploadProgressMessage {
                library: library_id.to_owned(),
                progress: RsProgress {
                    id,
                    total: None,
                    current: None,
                    filename: (download.group_filename.clone().filter(|_| download.group))
                        .or_else(|| Self::request_progress_filename(request)),
                    kind: RsProgressType::Failed(message.to_string()),
                    media: request.media_id.clone(),
                },
                ..Default::default()
            });
        }
    }

    /// The download of one request, to wait on a blocker with: `batch` (a download whose
    /// requests were taken out, so none is cloned) with this request alone.
    fn one_request_download(batch: &RsGroupDownload, request: RsRequest) -> RsGroupDownload {
        RsGroupDownload {
            requests: vec![request],
            group: false,
            ..batch.clone()
        }
    }

    /// The media already in the library that an add answers when `error` is a duplicate
    /// of a media, given the `people` it lacks. Any other error stays one.
    async fn already_added(
        &self,
        library_id: &str,
        error: RsError,
        people: &[String],
        requesting_user: &ConnectedUser,
    ) -> RsResult<Media> {
        let RsError::Model(Error::Duplicate(_, MediaElement::Media(existing))) = error else {
            return Err(error);
        };
        let store = self.store.get_library_store(library_id)?;
        let missing = people_to_tag(&store, &existing.id, people).await?;
        if missing.is_empty() {
            // The duplicate's media was read without a user: read it again with the
            // requesting user's rating and progress, as a new add answers.
            let media = store
                .get_media(&existing.id, requesting_user.user_id().ok())
                .await?
                .map(|m| m.item)
                .unwrap_or(existing);
            return Ok(media);
        }
        let update = MediaForUpdate {
            add_people: Some(missing),
            ..Default::default()
        };
        self.update_media(library_id, existing.id, update, true, requesting_user)
            .await
    }

    /// Adds what the requests point to; one already in the library is a duplicate.
    async fn download_library_url_new(
        &self,
        library_id: &str,
        files: RsGroupDownload,
        requesting_user: &ConnectedUser,
        join: Option<&DownloadWait>,
    ) -> RsResult<Vec<Media>> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;

        let library = self
            .get_library(library_id, &ConnectedUser::ServerAdmin)
            .await?
            .ok_or(Error::LibraryNotFound(library_id.to_owned()))?;
        let store = self.store.get_library_store(library_id)?;

        // Virtual library: store URL references instead of downloading
        if library.is_virtual() {
            return self
                .download_virtual_library(
                    library_id,
                    &library,
                    files,
                    &store,
                    requesting_user,
                    join,
                )
                .await;
        }

        // Client-side encrypted libraries can't be written to by the server
        self.cache_check_library_notcrypt(library_id).await?;

        // Parse origin from first request
        let first_request = files.requests.first();
        let origin_url = first_request.and_then(|r| r.origin_url.clone());
        let origin = match &origin_url {
            Some(page) => Some(self.page_origin(library_id, page, requesting_user).await),
            None => None,
        };

        if files.group {
            self.download_album(
                library_id,
                files,
                origin,
                origin_url,
                &store,
                requesting_user,
                join,
            )
            .await
        } else {
            self.download_individual(
                library_id,
                &library,
                files,
                origin,
                &store,
                requesting_user,
                join,
            )
            .await
        }
    }

    /// The origin of a media added from this page: as the url parsers read it, else the
    /// link itself.
    async fn page_origin(&self, library_id: &str, page: &str, user: &ConnectedUser) -> RsLink {
        self.exec_parse(Some(library_id.to_owned()), page.to_owned(), user)
            .await
            .unwrap_or_else(|_| RsLink {
                platform: "link".to_owned(),
                kind: Some(RsLinkType::Post),
                id: page.to_owned(),
                ..Default::default()
            })
    }

    /// Handle downloads for virtual libraries - stores URL references instead of actual files
    async fn download_virtual_library(
        &self,
        library_id: &str,
        library: &crate::model::libraries::ServerLibraryForRead,
        mut files: RsGroupDownload,
        store: &crate::model::store::sql::library::SqliteLibraryStore,
        requesting_user: &ConnectedUser,
        join: Option<&DownloadWait>,
    ) -> RsResult<Vec<Media>> {
        let mut medias: Vec<Media> = vec![];
        let mut first_error = None;
        let requests = std::mem::take(&mut files.requests);

        // Each request ends with an event a caller follows, like a file downloaded.
        for request in requests {
            // When it starts: a blocker closed since makes what it meets stale.
            let seen = self.blockers.seen();
            let waiting = Self::one_request_download(&files, request.clone());
            let media_id = request.media_id.clone();
            let upload_id = (request.upload_id.clone())
                .or(media_id.clone())
                .unwrap_or_else(|| nanoid!());
            let filename = Self::request_progress_filename(&request);
            let request_url = request.url.clone();
            let ended = |kind: RsProgressType, filename: Option<String>| UploadProgressMessage {
                library: library_id.to_owned(),
                progress: RsProgress {
                    id: upload_id.clone(),
                    total: None,
                    current: None,
                    filename,
                    kind,
                    media: media_id.clone(),
                },
                ..Default::default()
            };
            match self
                .add_virtual_request(library_id, library, request, store, requesting_user)
                .await
            {
                Ok(media) => {
                    let name = Some(media.name.clone());
                    self.send_upload_progress(ended(RsProgressType::Finished, name));
                    medias.push(media);
                }
                Err(error) => {
                    if let RsError::Model(Error::NeedFileSelection(asked)) = &error {
                        self.send_file_selection(
                            library_id,
                            &upload_id,
                            filename,
                            media_id.clone(),
                            asked,
                            None,
                        )
                        .await;
                    } else if let Some(need) = blocker_need(&error) {
                        // Waits for a person, run again once done: not a failure.
                        let message = waiting_message(&need);
                        let joined = join.map(|wait| {
                            self.wait_on(
                                seen,
                                need,
                                BlockedWork {
                                    kind: BlockedWorkKind::Download,
                                    library: Some(library_id.to_string()),
                                    name: filename.clone(),
                                },
                                wait.job(library_id, waiting),
                            )
                        });
                        // Its need closed since it started: its run again or its failure
                        // tells, a waiting message after it would come last.
                        if !matches!(joined, Some(Joined::Closed(_))) {
                            self.send_upload_progress(ended(
                                RsProgressType::Failed(message),
                                filename,
                            ));
                        }
                    } else {
                        log_error(
                            LogServiceType::Source,
                            format!("Unable to add the link {}: {:#}", request_url, error),
                        );
                        let message = public_message(&error);
                        self.send_upload_progress(ended(RsProgressType::Failed(message), filename));
                    }
                    first_error.get_or_insert(error);
                }
            }
        }

        match first_error {
            Some(error) if medias.is_empty() => Err(error),
            _ => Ok(medias),
        }
    }

    /// One request of [`Self::download_virtual_library`]: its permanent link stored as a
    /// media, under the id given up front.
    async fn add_virtual_request(
        &self,
        library_id: &str,
        library: &crate::model::libraries::ServerLibraryForRead,
        mut request: RsRequest,
        store: &crate::model::store::sql::library::SqliteLibraryStore,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Media> {
        request.apply_selected_file_info();

        // The link stored is the permanent one, with the file chosen.
        let permanent = self
            .exec_permanent(
                request.clone(),
                Some(library_id.to_string()),
                None,
                requesting_user,
                None,
            )
            .await?;
        let stored = RsRequest {
            selected_file: request
                .selected_file
                .clone()
                .or(permanent.selected_file.clone()),
            ..permanent
        };

        // What reading it takes, for its infos. A link that needs a file and has
        // none chosen asks for one.
        let processed_request = self
            .exec_request(
                stored.clone(),
                Some(library_id.to_string()),
                true,
                None,
                requesting_user,
                None,
            )
            .await?;
        if let Some(processed) = processed_request.request() {
            if processed.status == RsRequestStatus::NeedFileSelection
                && stored.selected_file.is_none()
            {
                return Err(Error::NeedFileSelection(processed.clone()).into());
            }
            // Its site wants an anti-bot check: it waits for it, nothing stored yet.
            if let Some(need) = request_check(processed) {
                return Err(Error::Blocked(need).into());
            }
        }

        let mut infos = request_infos(&request);
        // Its page, as a file downloaded keeps it: what tells it was added.
        if let Some(page) = &request.origin_url {
            let mut origin = self.page_origin(library_id, page, requesting_user).await;
            origin.file = (stored.selected_file.clone()).or_else(|| origin_file(&request));
            infos.origin = Some(origin);
        }
        let final_infos: MediaForUpdate = (&processed_request).into();

        let mimetype = final_infos
            .mimetype
            .or(infos.mimetype.clone())
            .unwrap_or(DEFAULT_MIME.to_owned());
        let name = final_infos.name.or(infos.name.clone()).unwrap_or(nanoid!());
        let new_file = MediaForAdd {
            kind: file_type_from_mime_or_filename(&mimetype, &name),
            name,
            source: if let Some(selected) = stored.selected_file.clone() {
                Some(format!("{}|{}", stored.url, selected))
            } else {
                Some(stored.url.clone())
            },
            mimetype,
            size: final_infos.size.or(infos.size),
            created: Some(
                infos
                    .created
                    .unwrap_or_else(|| Utc::now().timestamp_millis()),
            ),
            ..Default::default()
        };

        let id = request.media_id.clone().unwrap_or_else(|| nanoid!());
        store
            .add_media(MediaForInsert {
                id: id.clone(),
                media: new_file,
            })
            .await?;
        self.update_media(library_id, id.clone(), infos, false, requesting_user)
            .await?;

        if !library.crypt.unwrap_or_default() {
            let _ = self.generate_thumb(library_id, &id, requesting_user).await;
            self.process_media_spawn(
                library_id.to_string(),
                id.clone(),
                true,
                library.kind == LibraryType::Photos,
                requesting_user.clone(),
            );
        }

        let media = store
            .get_media(&id, requesting_user.user_id().ok())
            .await?
            .ok_or(Error::MediaNotFound(id.to_owned()))?;
        self.send_media(MediasMessage {
            library: library_id.to_string(),
            medias: vec![MediaWithAction {
                media: media.clone(),
                action: ElementAction::Added,
            }],
        });
        Ok(media.item)
    }

    /// Whether a media can be read now (`GET .../medias/{id}/readiness`). Only a virtual
    /// library's media can be other than ready: its stored link is processed as a read
    /// would (the request plugins run) to see what reading it takes. Starts nothing.
    pub async fn media_readiness(
        &self,
        library_id: &str,
        media_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<MediaReadiness> {
        requesting_user.check_file_role(library_id, media_id, LibraryRole::Read)?;
        if !self
            .cache_get_library(library_id)
            .await
            .is_some_and(|library| library.is_virtual())
        {
            return Ok(MediaReadiness::Ready);
        }
        if let Some(processing) = self.media_preparing(library_id, media_id).await? {
            return Ok(MediaReadiness::Preparing { processing });
        }
        let source = self
            .library_file(
                library_id,
                media_id,
                None,
                MediaFileQuery::default(),
                requesting_user,
            )
            .await?;
        let Some(request) = source.request().cloned() else {
            return Ok(MediaReadiness::Ready);
        };
        let processed = self
            .exec_file_request(request, library_id, None, requesting_user)
            .await?;
        let Some(request) = processed.request().cloned() else {
            return Ok(MediaReadiness::Ready);
        };
        match request.status {
            RsRequestStatus::RequireAdd => Ok(MediaReadiness::RequireAdd { request }),
            RsRequestStatus::RequireUser => Ok(MediaReadiness::RequireUser { request }),
            RsRequestStatus::NeedFileSelection => Err(Error::NeedFileSelection(request).into()),
            _ => Ok(MediaReadiness::Ready),
        }
    }

    /// The add in progress for a media (Prepare chosen), if any.
    pub async fn media_preparing(
        &self,
        library_id: &str,
        media_id: &str,
    ) -> RsResult<Option<RsRequestProcessing>> {
        let store = self.store.get_library_store(library_id)?;
        Ok(store
            .get_all_active_request_processings()
            .await?
            .into_iter()
            .find(|processing| processing.media_ref.as_deref() == Some(media_id)))
    }

    /// Adds an album and tells its end, under the ids of its first request: its failure,
    /// or that it waits on a blocker, as a whole ([`Self::download_grouped`] tells the rest).
    async fn download_album(
        &self,
        library_id: &str,
        mut files: RsGroupDownload,
        origin: Option<RsLink>,
        origin_url: Option<String>,
        store: &crate::model::store::sql::library::SqliteLibraryStore,
        requesting_user: &ConnectedUser,
        join: Option<&DownloadWait>,
    ) -> RsResult<Vec<Media>> {
        // When it starts: a blocker closed since makes what it meets stale.
        let seen = self.blockers.seen();
        let media_id = (files.requests.first())
            .and_then(|r| r.media_id.clone())
            .unwrap_or_else(|| nanoid!());
        let upload_id = (files.requests.first())
            .and_then(|r| r.upload_id.clone())
            .unwrap_or_else(|| media_id.clone());
        if let Some(first) = files.requests.first_mut() {
            first.media_id = Some(media_id.clone());
            first.upload_id = Some(upload_id.clone());
        }
        let name = (files.group_filename.clone())
            .or_else(|| (files.requests.first()).and_then(Self::request_progress_filename));
        let url = (files.requests.first())
            .map(|r| r.url.clone())
            .unwrap_or_default();
        let waiting = files.clone();
        let tx_progress = self.create_progress_sender(
            library_id.to_owned(),
            Some(upload_id.clone()),
            Some(media_id.clone()),
        );

        let result = self
            .download_grouped(
                library_id,
                files,
                origin,
                origin_url,
                store,
                requesting_user,
                media_id,
                &upload_id,
                &tx_progress,
            )
            .await;
        // A duplicate told its end already.
        if let Err(error) = &result
            && !matches!(error, RsError::Model(Error::Duplicate(..)))
        {
            let need = blocker_need(error);
            let joined = match (&need, join) {
                (Some(need), Some(wait)) => Some(self.wait_on(
                    seen,
                    need.clone(),
                    BlockedWork {
                        kind: BlockedWorkKind::Download,
                        library: Some(library_id.to_string()),
                        name: waiting.group_filename.clone(),
                    },
                    wait.job(library_id, waiting),
                )),
                _ => None,
            };
            // Its need closed since it started: its run again or its failure tells, a
            // waiting message after it would come last.
            if !matches!(joined, Some(Joined::Closed(_))) {
                self.send_download_failure(
                    library_id,
                    &upload_id,
                    name,
                    &url,
                    error,
                    need.as_ref().map(waiting_message),
                    &tx_progress,
                )
                .await;
            }
        }
        result
    }

    /// Handle grouped downloads - creates a zip file from multiple requests. Its events
    /// go to `tx_progress`; an error other than a duplicate is the caller's to tell.
    async fn download_grouped(
        &self,
        library_id: &str,
        files: RsGroupDownload,
        origin: Option<RsLink>,
        origin_url: Option<String>,
        store: &crate::model::store::sql::library::SqliteLibraryStore,
        requesting_user: &ConnectedUser,
        media_id: String,
        upload_id: &str,
        tx_progress: &mpsc::Sender<RsProgress>,
    ) -> RsResult<Vec<Media>> {
        let m = self.source_for_library(library_id).await?;
        let thumbnail = files.group_thumbnail.clone();
        let first_request = files.requests.first();

        let mut infos = MediaForUpdate {
            name: files.group_filename.clone(),
            mimetype: files.group_mime.clone(),
            people_lookup: Self::aggregate_lookup_field(&files.requests, |r| {
                r.people_lookup.clone()
            }),
            tags_lookup: Self::aggregate_lookup_field(&files.requests, |r| r.tags_lookup.clone()),
            series_lookup: Self::aggregate_lookup_field(&files.requests, |r| {
                r.albums_lookup.clone()
            }),
            ignore_origin_duplicate: first_request
                .map(|r| r.ignore_origin_duplicate)
                .unwrap_or_default(),
            season: first_request.and_then(|r| r.season),
            episode: first_request.and_then(|r| r.episode),
            description: first_request.and_then(|r| r.description.clone()),
            movie: first_request.and_then(|r| r.movie.clone()),
            book: first_request.and_then(|r| r.book.as_ref().map(|f| f.id.clone())),

            origin: origin.clone(),
            ..Default::default()
        };
        if let Some(infos_group) = files.infos {
            infos = infos.merged(infos_group);
        }

        // Check for origin duplicate
        if let Some(origin) = &mut infos.origin {
            let origin_filename = origin_url.as_ref().and_then(|url| filename_from_path(url));
            self.check_origin_duplicate(
                store,
                origin,
                origin_filename,
                infos.ignore_origin_duplicate,
                Some(tx_progress),
                upload_id,
            )
            .await?;

            if origin.user.is_none() {
                if let Some(users) = &infos.people_lookup {
                    if let Some(user) = users.first() {
                        origin.user = Some(user.to_string());
                    }
                }
            }
        }

        // Create zip file
        let encryption_key = self.get_library_encryption_key(library_id).await;
        let id = media_id;
        let filename = format!("{}.zip", nanoid!());
        let disk_filename = if encryption_key.is_some() {
            id.clone()
        } else {
            filename.clone()
        };
        let (source_promise, file) = m.writer(&disk_filename, None, None).await?;
        // Until it is a media, a write that fails or stops leaves no file behind.
        let mut m = UnsavedFile::pending(m, source_promise);
        // If library has password, wrap writer with encryption
        let mut enc_writer: Option<CtrEncryptWriter<Pin<Box<dyn tokio::io::AsyncWrite + Send>>>> =
            None;
        let mut plain_writer: Option<Pin<Box<dyn tokio::io::AsyncWrite + Send>>> = None;
        if let Some(ref key) = encryption_key {
            enc_writer = Some(CtrEncryptWriter::new(file, key)?);
        } else {
            plain_writer = Some(file);
        }
        // Get a mutable reference to whichever writer is active
        let writer_ref: &mut (dyn tokio::io::AsyncWrite + Unpin + Send) =
            if let Some(ref mut w) = enc_writer {
                w
            } else {
                plain_writer.as_mut().unwrap()
            };
        let mut zip_writer = ZipFileWriter::with_tokio(writer_ref);

        let mut pages = 0usize;
        let mut total_size = 0u64;
        let len = files.requests.len() as u64;
        let mut failed = None;

        for request in &files.requests {
            let reader = SourceRead::Request(request.clone())
                .into_reader(
                    Some(library_id),
                    None,
                    None,
                    Some((self.clone(), &ConnectedUser::ServerAdmin)),
                    None,
                )
                .await;

            if let Ok(reader) = reader {
                let builder = Self::album_zip_entry(Self::archive_entry_name(
                    request.filename_or_extract_from_url(),
                    pages + 1,
                ));
                let mut entry = zip_writer
                    .write_entry_stream(builder)
                    .await
                    .map_err(|error| {
                        Error::ServiceError(
                            "Unable to start ZIP entry".to_string(),
                            Some(error.to_string()),
                        )
                    })?;
                let mut input = reader.stream.compat();
                total_size += futures::io::copy(&mut input, &mut entry).await?;
                entry.close().await.map_err(|error| {
                    Error::ServiceError(
                        "Unable to save ZIP entry".to_string(),
                        Some(error.to_string()),
                    )
                })?;

                pages += 1;
                let estimated = total_size / pages as u64 * len;
                let _ = tx_progress
                    .send(RsProgress {
                        media: None,
                        id: upload_id.to_owned(),
                        total: Some(estimated),
                        current: Some(total_size),
                        kind: RsProgressType::Download,
                        filename: (files.group_filename.clone()).or_else(|| Some(filename.clone())),
                    })
                    .await;
            } else if let Err(error) = reader {
                // A blocker met (an anti-bot check, a sign-in): the album waits for it as
                // a whole, its partial file removed, never saved as finished.
                if blocker_need(&error).is_some() {
                    failed = Some(error);
                    pages = 0;
                    break;
                }
                log_error(
                    LogServiceType::Source,
                    format!("Error adding {} to ZIP: {error:#}", request.url),
                );
                failed.get_or_insert(error);
            }
        }
        // None of its files could be read, or it waits: an empty album is not one.
        if let Some(error) = failed.filter(|_| pages == 0) {
            drop(zip_writer);
            drop(enc_writer);
            drop(plain_writer);
            if let Err(removing) = m.discard().await {
                log_error(
                    LogServiceType::Source,
                    format!("Unable to remove the partial album {disk_filename}: {removing:#}"),
                );
            }
            return Err(error);
        }

        zip_writer
            .close()
            .await
            .map_err(|_| Error::ServiceError("Unable to close zip file".to_string(), None))?;
        if let Some(mut w) = enc_writer {
            tokio::io::AsyncWriteExt::flush(&mut w).await?;
            tokio::io::AsyncWriteExt::shutdown(&mut w).await?;
        } else if let Some(mut w) = plain_writer {
            // Shut down, not only dropped: a plugin's upload sends only a finished file.
            w.flush().await?;
            w.shutdown().await?;
        }

        let source = m.source().await?;
        fill_plain_infos(&*m, &source, encryption_key.as_ref(), &mut infos).await?;

        // Check for hash duplicate
        let m = if let Some(hash) = &infos.md5 {
            self.check_hash_duplicate(store, m, hash, Some(tx_progress), upload_id)
                .await?
        } else {
            m
        };

        // Create media record
        let new_file = MediaForAdd {
            name: filename.to_string(),
            source: Some(source.to_string()),
            mimetype: infos.mimetype.clone().unwrap_or(DEFAULT_MIME.to_owned()),
            created: Some(
                infos
                    .created
                    .unwrap_or_else(|| Utc::now().timestamp_millis()),
            ),
            pages: Some(pages),
            kind: FileType::Album,
            ..Default::default()
        };

        let insert = MediaForInsert {
            id: id.clone(),
            media: new_file,
        };
        let inserting = self.store.get_library_store(library_id)?;
        m.save(async move { Ok(inserting.add_media(insert).await?) })
            .await?;
        self.update_media(library_id, id.to_owned(), infos, false, requesting_user)
            .await?;

        // Load thumbnail; the picture of a link is a page, not a picture.
        let thumbnail =
            thumbnail.filter(|thumbnail| !super::person_lookups::is_link_picture(thumbnail));
        let loaded_thumb = if let Some(thumbnail) = thumbnail {
            self.load_thumbnail(library_id, &id, thumbnail).await
        } else {
            false
        };

        if !loaded_thumb {
            if let Err(e) = self
                .generate_thumb(library_id, &id, &ConnectedUser::ServerAdmin)
                .await
            {
                log_error(
                    crate::tools::log::LogServiceType::Source,
                    format!("Unable to generate thumb {:#}", e),
                );
            }
        }

        let media = store
            .get_media(&id, requesting_user.user_id().ok())
            .await?
            .ok_or(SourcesError::UnableToFindMedia(
                library_id.to_string(),
                id.to_string(),
                "download_grouped".to_string(),
            ))?;
        let _ = tx_progress
            .send(RsProgress {
                media: None,
                id: upload_id.to_owned(),
                total: media.item.size,
                current: media.item.size,
                kind: RsProgressType::Finished,
                filename: Some(media.item.name.to_owned()),
            })
            .await;

        self.send_media(MediasMessage {
            library: library_id.to_string(),
            medias: vec![MediaWithAction {
                media: media.clone(),
                action: ElementAction::Added,
            }],
        });

        Ok(vec![media.item])
    }

    /// Handle individual file downloads - processes each request separately
    async fn download_individual(
        &self,
        library_id: &str,
        library: &crate::model::libraries::ServerLibraryForRead,
        mut files: RsGroupDownload,
        origin: Option<RsLink>,
        store: &crate::model::store::sql::library::SqliteLibraryStore,
        requesting_user: &ConnectedUser,
        join: Option<&DownloadWait>,
    ) -> RsResult<Vec<Media>> {
        let mut medias: Vec<Media> = vec![];
        let requests = std::mem::take(&mut files.requests);
        let request_count = requests.len();
        let mut first_error = None;

        for mut request in requests {
            // When it starts: a blocker closed since makes what it meets stale.
            let seen = self.blockers.seen();
            if request.upload_id.is_none() {
                request.upload_id = Some(request.media_id.clone().unwrap_or_else(|| nanoid!()));
            }
            let waiting = Self::one_request_download(&files, request.clone());
            let upload_id = request.upload_id.clone().unwrap_or_else(|| nanoid!());
            let filename = Self::request_progress_filename(&request);
            let request_url = request.url.clone();
            let tx_media = request.media_id.clone();
            let tx_progress = self.create_progress_sender(
                library_id.to_owned(),
                Some(upload_id.clone()),
                tx_media.clone(),
            );
            let people = request.people.clone().unwrap_or_default();

            let result = match self
                .download_individual_request(
                    library_id,
                    library,
                    request,
                    origin.clone(),
                    store,
                    requesting_user,
                    tx_progress.clone(),
                )
                .await
            {
                Err(error) => {
                    self.already_added(library_id, error, &people, requesting_user)
                        .await
                }
                added => added,
            };
            match result {
                Ok(media) => medias.push(media),
                Err(error) => {
                    // A post of several files is a question to the caller, not a failure:
                    // nothing was downloaded yet, and the caller resends a file chosen.
                    if let RsError::Model(Error::NeedFileSelection(asked)) = &error {
                        self.send_file_selection(
                            library_id,
                            &upload_id,
                            filename,
                            tx_media.clone(),
                            asked,
                            Some(&tx_progress),
                        )
                        .await;
                    } else {
                        // Waiting for a person, run again once done: not a failure.
                        let need = blocker_need(&error);
                        let joined = match (&need, join) {
                            (Some(need), Some(wait)) => Some(self.wait_on(
                                seen,
                                need.clone(),
                                BlockedWork {
                                    kind: BlockedWorkKind::Download,
                                    library: Some(library_id.to_string()),
                                    name: filename.clone(),
                                },
                                wait.job(library_id, waiting),
                            )),
                            _ => None,
                        };
                        // Its need closed since it started: its run again or its failure
                        // tells, a waiting message after it would come last.
                        if !matches!(joined, Some(Joined::Closed(_))) {
                            self.send_download_failure(
                                library_id,
                                &upload_id,
                                filename,
                                &request_url,
                                &error,
                                need.as_ref().map(waiting_message),
                                &tx_progress,
                            )
                            .await;
                        }
                    }

                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                }
            }
        }

        if medias.is_empty() {
            if let Some(error) = first_error {
                if request_count > 1 {
                    log_error(
                        LogServiceType::Source,
                        format!(
                            "All {} individual downloads failed for library {}",
                            request_count, library_id
                        ),
                    );
                }
                return Err(error);
            }
        }

        Ok(medias)
    }

    async fn download_individual_request(
        &self,
        library_id: &str,
        library: &crate::model::libraries::ServerLibraryForRead,
        mut request: RsRequest,
        origin: Option<RsLink>,
        store: &crate::model::store::sql::library::SqliteLibraryStore,
        requesting_user: &ConnectedUser,
        tx_progress: mpsc::Sender<RsProgress>,
    ) -> RsResult<Media> {
        let m = self.source_for_library(library_id).await?;
        let media_id = request.media_id.clone().unwrap_or_else(|| nanoid!());

        request.apply_selected_file_info();
        let upload_id = request.upload_id.clone().unwrap_or_else(|| nanoid!());
        let user_name = self.plugin_manager.fill_infos(&mut request).await;

        let mut infos = request_infos(&request);
        infos.origin = origin.or_else(|| {
            Some(RsLink {
                platform: "link".to_owned(),
                kind: Some(RsLinkType::Post),
                id: request.url.clone(),
                ..Default::default()
            })
        });
        if let Some(origin) = infos.origin.as_mut().filter(|o| o.user_name.is_none()) {
            origin.user_name = user_name;
        }

        // Check for origin duplicate
        if let Some(origin) = &mut infos.origin {
            let origin_filename = origin_file(&request);
            self.check_origin_duplicate(
                store,
                origin,
                origin_filename,
                infos.ignore_origin_duplicate,
                Some(&tx_progress),
                &upload_id,
            )
            .await?;
        }

        // Download file
        let reader = SourceRead::Request(request.clone())
            .into_reader(
                Some(library_id),
                None,
                Some(tx_progress.clone()),
                Some((self.clone(), &ConnectedUser::ServerAdmin)),
                None,
            )
            .await?;

        if let Some(reader_name) = reader.name {
            infos.name = Some(reader_name);
        }

        // Determine filename
        let mut filename = if let Some(name) = &infos.name {
            name.clone()
        } else if let Some(desc) = &infos.description {
            let re = Regex::new(r"\.\w{2,4}$").unwrap();
            if re.is_match(desc.trim()) {
                desc.clone()
            } else {
                nanoid!()
            }
        } else {
            nanoid!()
        };

        if infos.mimetype.is_none() {
            infos.mimetype = reader.mime;
        }

        if !filename.contains('.') || filename.split('.').last().unwrap_or("").len() > 5 {
            if let Some(mimetype) = &infos.mimetype {
                let suffix = get_extension_from_mime(mimetype);
                filename = format!("{}.{}", filename, suffix);
            }
        }

        // Write file
        let mut progress_reader = ProgressReader::new(
            reader.stream,
            RsProgress {
                media: None,
                id: upload_id.clone(),
                total: reader.size,
                current: Some(0),
                kind: RsProgressType::Transfert,
                filename: Some(filename.clone()),
            },
            tx_progress.clone(),
        );
        let encryption_key = self.get_library_encryption_key(library_id).await;
        let id = media_id;
        let disk_filename = if encryption_key.is_some() {
            id.clone()
        } else {
            filename.clone()
        };
        let (source, file) = m.writerseek(&disk_filename).await?;
        // Until it is a media, a write that fails or stops leaves no file behind. The
        // file, bound after, is closed first.
        let m = UnsavedFile::written(m, source.clone());
        let mut file = file;
        let write_result: RsResult<()> = if let Some(ref key) = encryption_key {
            match CtrEncryptWriter::new(file, key) {
                Ok(mut enc_file) => {
                    let result: RsResult<()> = async {
                        copy(&mut progress_reader, &mut enc_file).await?;
                        tokio::io::AsyncWriteExt::flush(&mut enc_file).await?;
                        tokio::io::AsyncWriteExt::shutdown(&mut enc_file).await?;
                        Ok(())
                    }
                    .await;
                    result
                }
                Err(error) => Err(error.into()),
            }
        } else {
            let result: RsResult<()> = async {
                copy(&mut progress_reader, &mut file).await?;
                file.flush().await?;
                file.shutdown().await?;
                Ok(())
            }
            .await;
            drop(file);
            result
        };
        if let Err(error) = write_result {
            if let Err(cleanup_error) = m.discard().await {
                log_error(
                    LogServiceType::Source,
                    format!(
                        "Unable to clean failed download {} after write error: {:#}",
                        source, cleanup_error
                    ),
                );
            }
            return Err(error);
        }
        drop(progress_reader);

        let _ = fill_plain_infos(&*m, &source, encryption_key.as_ref(), &mut infos).await;

        // Check for hash duplicate
        let m = if let Some(hash) = &infos.md5 {
            self.check_hash_duplicate(store, m, hash, Some(&tx_progress), &upload_id)
                .await?
        } else {
            m
        };

        // Create media record
        let new_file = MediaForAdd {
            name: filename.to_string(),
            source: Some(source.to_string()),
            mimetype: infos.mimetype.clone().unwrap_or(DEFAULT_MIME.to_owned()),
            created: Some(
                infos
                    .created
                    .unwrap_or_else(|| Utc::now().timestamp_millis()),
            ),
            kind: file_type_from_mime_or_filename(
                &infos.mimetype.clone().unwrap_or(DEFAULT_MIME.to_owned()),
                &filename,
            ),
            ..Default::default()
        };

        if let Err(error) = tx_progress
            .send(RsProgress {
                media: None,
                id: upload_id.clone(),
                total: infos.size,
                current: infos.size,
                kind: RsProgressType::Analysing,
                filename: Some(filename.to_owned()),
            })
            .await
        {
            log_error(
                LogServiceType::Source,
                format!("Unable to send final progress message: {:?}", error),
            );
        }

        let insert = MediaForInsert {
            id: id.clone(),
            media: new_file,
        };
        let inserting = self.store.get_library_store(library_id)?;
        m.save(async move { Ok(inserting.add_media(insert).await?) })
            .await?;
        self.update_media(library_id, id.to_owned(), infos, false, requesting_user)
            .await?;

        if let Err(e) = self
            .generate_thumb(library_id, &id, &ConnectedUser::ServerAdmin)
            .await
        {
            log_error(
                crate::tools::log::LogServiceType::Source,
                format!("Unable to generate thumb {:#}", e),
            );
        }
        self.process_media_spawn(
            library_id.to_string(),
            id.clone(),
            false,
            library.kind == LibraryType::Photos,
            ConnectedUser::ServerAdmin,
        );

        let media = store
            .get_media(&id, requesting_user.user_id().ok())
            .await?
            .ok_or(SourcesError::UnableToFindMedia(
                library_id.to_string(),
                id.to_string(),
                "download_individual".to_string(),
            ))?;
        let _ = tx_progress
            .send(RsProgress {
                media: None,
                id: upload_id.clone(),
                total: media.item.size,
                current: media.item.size,
                kind: RsProgressType::Finished,
                filename: Some(media.item.name.to_owned()),
            })
            .await;

        self.send_media(MediasMessage {
            library: library_id.to_string(),
            medias: vec![MediaWithAction {
                media: media.clone(),
                action: ElementAction::Added,
            }],
        });

        Ok(media.item)
    }

    fn request_progress_filename(request: &RsRequest) -> Option<String> {
        request
            .filename
            .clone()
            .or_else(|| request.selected_file.clone())
            .or_else(|| filename_from_path(&request.url))
            .or_else(|| Some(request.url.clone()))
    }

    /// Asks the caller for a file: an `upload_progress` event carrying the request with
    /// its files (`needFileSelection`). A download running in the background has no other
    /// way to ask.
    async fn send_file_selection(
        &self,
        library_id: &str,
        upload_id: &str,
        filename: Option<String>,
        media: Option<String>,
        asked: &RsRequest,
        tx_progress: Option<&mpsc::Sender<RsProgress>>,
    ) {
        let progress = RsProgress {
            id: upload_id.to_owned(),
            total: None,
            current: None,
            filename,
            kind: RsProgressType::NeedFileSelection(Box::new(file_choice(asked))),
            media,
        };
        if let Some(tx) = tx_progress {
            if tx.send(progress.clone()).await.is_ok() {
                return;
            }
        }
        self.send_upload_progress(UploadProgressMessage {
            library: library_id.to_owned(),
            progress,
            ..Default::default()
        });
    }

    async fn send_download_failure(
        &self,
        library_id: &str,
        upload_id: &str,
        filename: Option<String>,
        request_url: &str,
        error: &RsError,
        waiting: Option<String>,
        tx_progress: &mpsc::Sender<RsProgress>,
    ) {
        let error_message = match waiting {
            Some(waiting) => waiting,
            None => {
                log_error(
                    LogServiceType::Source,
                    format!(
                        "Unable to download media request {}: {:#}",
                        request_url, error
                    ),
                );
                public_message(error)
            }
        };
        let progress = RsProgress {
            media: None,
            id: upload_id.to_owned(),
            total: Some(1),
            current: Some(1),
            kind: RsProgressType::Failed(error_message.to_owned()),
            filename,
        };
        if tx_progress.send(progress.clone()).await.is_err() {
            self.send_upload_progress(UploadProgressMessage {
                library: library_id.to_owned(),
                progress,
                ..Default::default()
            });
        }
    }

    /// A sender of a download's or an upload's progress, sent as `upload_progress`
    /// events: each carries `upload_id`, and `media` (the media it becomes, given up
    /// front), except a `Duplicate`, which names the media the library has already.
    pub fn create_progress_sender(
        &self,
        library_id: String,
        upload_id: Option<String>,
        media: Option<String>,
    ) -> mpsc::Sender<RsProgress> {
        //Progress
        let mc_progress = self.clone();
        let (tx_progress, mut rx_progress) = mpsc::channel::<RsProgress>(100);
        tokio::spawn(async move {
            let mut last_send = 0;
            let mut last_type: Option<RsProgressType> = None;

            let start_time = std::time::Instant::now();

            let mut remaining = None;

            while let Some(mut progress) = rx_progress.recv().await {
                let percent = progress.percent();
                if let Some(percent) = percent {
                    if percent > 0.01f32 {
                        let duration_from_start = start_time.elapsed().as_secs_f32();
                        let remaining_time = duration_from_start / percent * (1f32 - percent);
                        //println!("FFMPEG remaining time: {}", remaining_time);

                        remaining = Some(remaining_time as u64);
                    }
                }

                let current = progress.current.unwrap_or(1);
                if let Some(upload_id) = &upload_id {
                    progress.id = upload_id.clone();
                }
                progress.media = match &progress.kind {
                    RsProgressType::Duplicate(existing) => Some(existing.clone()),
                    _ => media.clone().or(progress.media.take()),
                };
                if progress.current == progress.total
                    || last_send == 0
                    || current < last_send
                    || current - last_send > 1000000
                    || Some(&progress.kind) != last_type.as_ref()
                {
                    last_type = Some(progress.kind.clone());
                    last_send = current;
                    let message = UploadProgressMessage {
                        library: library_id.clone(),
                        progress,
                        remaining_secondes: remaining,
                    };
                    mc_progress.send_upload_progress(message);
                }
            }
        });
        tx_progress
    }

    pub async fn generate_thumb(
        &self,
        library_id: &str,
        media_id: &str,
        requesting_user: &ConnectedUser,
    ) -> crate::error::Result<()> {
        self.cache_check_library_notcrypt(library_id).await?;
        let encryption_key = self.get_library_encryption_key(library_id).await;

        let m = self.source_for_library(library_id).await?;
        let store = self.store.get_library_store(library_id)?;
        let media = store
            .get_media(media_id, requesting_user.user_id().ok())
            .await?
            .ok_or(SourcesError::UnableToFindMedia(
                library_id.to_string(),
                media_id.to_string(),
                "generate_thumb".to_string(),
            ))?
            .item;
        let effective_kind = file_type_from_mime_or_filename(&media.mimetype, &media.name);
        let thumb = match effective_kind {
            FileType::Photo => {
                let media_source: MediaSource = media.try_into()?;
                let reader = m.get_file(&media_source.source, None).await?;
                let mut reader = reader
                    .into_reader(
                        Some(library_id),
                        None,
                        None,
                        Some((self.clone(), &requesting_user)),
                        None,
                    )
                    .await?;
                // Decrypt after resolving to stream (plugin sources return Request, not Stream)
                let stream: AsyncReadPinBox = if let Some(ref key) = encryption_key {
                    Box::pin(CtrDecryptReader::new(reader.stream, key))
                } else {
                    reader.stream
                };
                let image = resize_image_reader(
                    stream,
                    512,
                    crate::tools::image_tools::STORED_IMAGE_FORMAT,
                    Some(crate::tools::image_tools::THUMB_QUALITY),
                    false,
                )
                .await?;
                Ok(image)
            }
            FileType::Album => {
                let media_source: MediaSource = media.try_into()?;
                let reader = self
                    .library_file(
                        library_id,
                        media_id,
                        None,
                        MediaFileQuery {
                            page: Some(1),
                            unsupported_mime: vec![],
                            raw: false,
                        },
                        requesting_user,
                    )
                    .await?;
                let mut reader = reader
                    .into_reader(
                        Some(library_id),
                        None,
                        None,
                        Some((self.clone(), &requesting_user)),
                        None,
                    )
                    .await?;
                let image = resize_image_reader(
                    reader.stream,
                    512,
                    crate::tools::image_tools::STORED_IMAGE_FORMAT,
                    Some(crate::tools::image_tools::THUMB_QUALITY),
                    false,
                )
                .await?;
                Ok(image)
            }
            FileType::Video => {
                let th = self
                    .get_video_thumb(
                        library_id,
                        media_id,
                        VideoTime::Percent(5),
                        crate::tools::image_tools::STORED_IMAGE_FORMAT,
                        Some(crate::tools::image_tools::THUMB_QUALITY),
                        requesting_user,
                    )
                    .await?;
                Ok(th)
            }
            FileType::Book => {
                let media_source: MediaSource = media.try_into()?;
                let reader = m.get_file(&media_source.source, None).await?;
                let mut reader = reader
                    .into_reader(
                        Some(library_id),
                        None,
                        None,
                        Some((self.clone(), &requesting_user)),
                        None,
                    )
                    .await?;
                // Decrypt after resolving to stream (plugin sources return Request, not Stream)
                let stream: AsyncReadPinBox = if let Some(ref key) = encryption_key {
                    Box::pin(CtrDecryptReader::new(reader.stream, key))
                } else {
                    reader.stream
                };
                let mut epub_bytes = Vec::new();
                tokio::io::AsyncReadExt::read_to_end(
                    &mut tokio::io::BufReader::new(stream),
                    &mut epub_bytes,
                )
                .await?;
                let cover_bytes = tokio::task::spawn_blocking(move || {
                    Self::extract_epub_cover_from_bytes(epub_bytes)
                })
                .await
                .map_err(|_| crate::model::error::Error::UnsupportedTypeForThumb)??;
                let image_reader: AsyncReadPinBox = Box::pin(std::io::Cursor::new(cover_bytes));
                let image = resize_image_reader(
                    image_reader,
                    512,
                    crate::tools::image_tools::STORED_IMAGE_FORMAT,
                    Some(crate::tools::image_tools::THUMB_QUALITY),
                    false,
                )
                .await?;
                Ok(image)
            }
            _ => Err(crate::model::error::Error::UnsupportedTypeForThumb),
        }?;
        drop(m);
        self.update_library_image(
            &library_id,
            ".thumbs",
            &media_id,
            &None,
            &None,
            thumb.as_slice(),
            &ConnectedUser::ServerAdmin,
        )
        .await?;
        // A new thumbnail is a new version: clients cache each version as immutable.
        self.store
            .get_library_store(library_id)?
            .update_media_thumb(media_id.to_owned())
            .await?;

        Ok(())
    }

    fn extract_epub_cover_from_bytes(bytes: Vec<u8>) -> crate::error::Result<Vec<u8>> {
        use std::io::Read as _;
        let cursor = std::io::Cursor::new(bytes);
        let mut archive = zip::ZipArchive::new(cursor)
            .map_err(|_| RsError::Error("Unable to open epub as zip".to_string()))?;

        // Priority 1: entry with stem "cover" and an image extension
        let cover_index = (0..archive.len()).find(|&i| {
            archive
                .by_index_raw(i)
                .ok()
                .and_then(|e| {
                    e.enclosed_name().map(|p| {
                        let is_cover = p
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .map(|s| s.eq_ignore_ascii_case("cover"))
                            .unwrap_or(false);
                        let is_image = matches!(
                            p.extension().and_then(|ext| ext.to_str()),
                            Some("jpg" | "jpeg" | "png" | "webp" | "gif")
                        );
                        is_cover && is_image
                    })
                })
                .unwrap_or(false)
        });

        // Priority 2: first image file in the archive
        let index = cover_index.or_else(|| {
            (0..archive.len()).find(|&i| {
                archive
                    .by_index_raw(i)
                    .ok()
                    .and_then(|e| {
                        e.enclosed_name().map(|p| {
                            matches!(
                                p.extension().and_then(|ext| ext.to_str()),
                                Some("jpg" | "jpeg" | "png" | "webp" | "gif")
                            )
                        })
                    })
                    .unwrap_or(false)
            })
        });

        let index = index.ok_or(crate::model::error::Error::UnsupportedTypeForThumb)?;
        let mut entry = archive
            .by_index(index)
            .map_err(|_| RsError::Error("Unable to read epub cover entry".to_string()))?;
        let mut data = Vec::new();
        entry.read_to_end(&mut data)?;
        Ok(data)
    }

    pub async fn get_video_thumb(
        &self,
        library_id: &str,
        media_id: &str,
        time: VideoTime,
        format: image::ImageFormat,
        quality: Option<u16>,
        requesting_user: &ConnectedUser,
    ) -> crate::error::Result<Vec<u8>> {
        requesting_user.check_file_role(library_id, media_id, LibraryRole::Read)?;

        let uri = self.get_media_uri(library_id, media_id, None).await?;
        // Scaled by FFmpeg: a 4K frame written as a PNG, then decoded and scaled here, was
        // most of the CPU of the tagging and face passes on 4K videos.
        let thumb = video_tools::thumb_video_scaled(&uri, time, VIDEO_THUMB_SIZE).await?;
        let cursor = std::io::Cursor::new(thumb);
        let thumb =
            resize_image_reader(Box::pin(cursor), VIDEO_THUMB_SIZE, format, quality, false).await?;
        Ok(thumb)
    }

    pub(super) async fn video_processing_images(
        &self,
        library_id: &str,
        media_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<VideoProcessingImage>> {
        let uri = self.get_media_uri(library_id, media_id, Some(240)).await?;
        let duration_seconds = video_tools::get_duration(&uri)
            .await?
            .ok_or_else(|| RsError::Error("Unable to get video duration".to_string()))?;

        let processing_times = video_processing_times(duration_seconds);
        let mut images = Vec::with_capacity(processing_times.len() + 1);
        if let Ok(thumbnail) = self
            .media_image(library_id, media_id, None, requesting_user)
            .await
        {
            if let Ok(buffer) =
                convert_image_reader(thumbnail.stream, image::ImageFormat::Png, None, true).await
            {
                images.push(VideoProcessingImage {
                    buffer,
                    video_s: None,
                });
            }
        }

        for seconds in processing_times {
            let buffer = self
                .get_video_thumb(
                    library_id,
                    media_id,
                    VideoTime::Seconds(seconds),
                    image::ImageFormat::Png,
                    Some(70),
                    requesting_user,
                )
                .await?;
            images.push(VideoProcessingImage {
                buffer,
                video_s: Some(seconds as f32),
            });
        }

        Ok(images)
    }

    pub async fn get_temporary_local_read_url(
        library_id: &str,
        media_id: &str,
        delay: Option<u64>,
    ) -> Result<String> {
        let exp = ClaimsLocal::generate_seconds(delay.unwrap_or(240));
        let claims = ClaimsLocal {
            cr: "service::get_video_thumb".to_string(),
            kind: crate::tools::auth::ClaimsLocalType::File(
                library_id.to_string(),
                media_id.to_string(),
            ),
            exp,
        };

        let local_port = get_server_port().await;
        let token = sign_local(claims)
            .await
            .map_err(|_| Error::UnableToSignShareToken)?;
        let uri = format!(
            "http://localhost:{}/libraries/{}/medias/{}?sharetoken={}",
            local_port, library_id, media_id, token
        );
        Ok(uri)
    }

    pub async fn get_temporary_read_url(
        library_id: &str,
        media_id: &str,
        delay: Option<u64>,
    ) -> RsResult<String> {
        let config = get_config().await;
        let exp = ClaimsLocal::generate_seconds(delay.unwrap_or(240));
        let claims = ClaimsLocal {
            cr: "service::get_video_thumb".to_string(),
            kind: crate::tools::auth::ClaimsLocalType::File(
                library_id.to_string(),
                media_id.to_string(),
            ),
            exp,
        };

        let local_port = get_server_port().await;
        let token = sign_local(claims)
            .await
            .map_err(|_| Error::UnableToSignShareToken)?;
        let uri = format!(
            "{}/libraries/{}/medias/{}?sharetoken={}",
            crate::server::get_public_base_url().await?,
            library_id,
            media_id,
            token
        );
        Ok(uri)
    }

    /// Returns a local file path (for local sources) or a temporary authenticated URL
    /// (for plugin/virtual sources) that can be used as FFmpeg input.
    pub async fn get_media_uri(
        &self,
        library_id: &str,
        media_id: &str,
        delay: Option<u64>,
    ) -> crate::error::Result<String> {
        let store = self.store.get_library_store(library_id)?;
        let source =
            store
                .get_media_source(&media_id)
                .await?
                .ok_or(SourcesError::UnableToFindSource(
                    library_id.to_string(),
                    media_id.to_string(),
                    format!("mediaid: {}", media_id),
                    "get_media_uri".to_string(),
                ))?;

        let _ = source;
        // Route external tools through the guarded media endpoint. Returning a bare local path
        // would drop the maintenance guard before FFmpeg or FFprobe opens the file.
        Ok(ModelController::get_temporary_local_read_url(library_id, media_id, delay).await?)
    }

    // -- Media HLS session management --

    pub async fn get_or_create_media_hls_session(
        &self,
        library_id: &str,
        media_id: &str,
        convert_request: Option<VideoConvertRequest>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<String> {
        requesting_user.check_file_role(library_id, media_id, LibraryRole::Read)?;

        // Crypt libraries are not supported for HLS
        if self.cache_get_library_crypt(library_id).await {
            return Err(crate::Error::UnavailableForCryptedLibraries);
        }

        // Compute session key
        let convert_hash = if let Some(ref req) = convert_request {
            use std::collections::hash_map::DefaultHasher;
            use std::hash::{Hash, Hasher};
            let json = serde_json::to_string(req).unwrap_or_default();
            let mut hasher = DefaultHasher::new();
            json.hash(&mut hasher);
            format!("{:x}", hasher.finish())
        } else {
            "default".to_string()
        };
        let key = format!("{}:{}:{}", library_id, media_id, convert_hash);

        // Fast path: check if session already exists
        {
            let sessions = self.media_hls_sessions.read().await;
            if let Some(session) = sessions.get(&key) {
                session.touch();
                return Ok(key);
            }
        }

        // Resolve input: local path or temp URL (12 hours for movie sessions)
        let uri = self
            .get_media_uri(library_id, media_id, Some(43200))
            .await?;

        // Create and start the session
        crate::tools::media_hls_session::start_media_hls_session(
            key.clone(),
            library_id.to_string(),
            media_id.to_string(),
            &uri,
            convert_request,
            self.media_hls_sessions.clone(),
        )
        .await?;

        Ok(key)
    }

    pub async fn stop_media_hls_session(&self, library_id: &str, media_id: &str) -> RsResult<()> {
        let keys_to_stop: Vec<String> = {
            let sessions = self.media_hls_sessions.read().await;
            sessions
                .keys()
                .filter(|k| k.starts_with(&format!("{}:{}:", library_id, media_id)))
                .cloned()
                .collect()
        };

        for key in &keys_to_stop {
            crate::tools::media_hls_session::stop_session(key, &self.media_hls_sessions).await;
        }
        Ok(())
    }

    pub async fn get_file_share_token(
        &self,
        library_id: &str,
        media_id: &str,
        delay_in_seconds: u64,
        requesting_user: &ConnectedUser,
    ) -> Result<String> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let exp = ClaimsLocal::generate_seconds(delay_in_seconds);
        let claims = ClaimsLocal {
            cr: "service::share_media".to_string(),
            kind: crate::tools::auth::ClaimsLocalType::File(
                library_id.to_string(),
                media_id.to_string(),
            ),
            exp,
        };
        let token = sign_local(claims)
            .await
            .map_err(|_| Error::UnableToSignShareToken)?;
        Ok(token)
    }

    pub async fn prediction(
        &self,
        library_id: &str,
        media_id: &str,
        insert_tags: bool,
        requesting_user: &ConnectedUser,
        notif: bool,
    ) -> crate::Result<Vec<PredictionTagResult>> {
        self.prediction_with_video_images(
            library_id,
            media_id,
            insert_tags,
            requesting_user,
            notif,
            None,
        )
        .await
    }

    pub(super) async fn prediction_with_video_images(
        &self,
        library_id: &str,
        media_id: &str,
        insert_tags: bool,
        requesting_user: &ConnectedUser,
        notif: bool,
        video_images: Option<&[VideoProcessingImage]>,
    ) -> crate::Result<Vec<PredictionTagResult>> {
        // Running the models, and recording what they did, takes write access: a user who
        // can only read the library never spends inference nor charges a media an attempt,
        // nor does the holder of a share link to one file of the library.
        super::embeddings::check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        // The server cannot read the files of a crypted library: no model download, no
        // run on encrypted bytes.
        self.cache_check_library_notcrypt(library_id).await?;
        let plugins = self.library_tagging_models(library_id).await?;
        if !plugins.is_empty() {
            let mut all_predictions: Vec<PredictionTagResult> = vec![];
            let media = self
                .get_media(library_id, media_id.to_string(), requesting_user)
                .await?
                .ok_or(SourcesError::UnableToFindMedia(
                    library_id.to_string(),
                    media_id.to_string(),
                    "prediction".to_string(),
                ))?
                .item;

            // The models that can run now, before reading the media: none while every
            // built-in still downloads its files, and the media is left as it is.
            let backend = self.tagging.backend.clone();
            let mut ready = Vec::with_capacity(plugins.len());
            for plugin in &plugins {
                if backend.prepare(plugin).await? {
                    ready.push(plugin);
                }
            }
            if ready.is_empty() {
                return Ok(vec![]);
            }

            let loaded_images = if media.kind == FileType::Video && video_images.is_some() {
                None
            } else {
                Some(backend.images(self, library_id, media_id).await?)
            };
            let images: Vec<&[u8]> = match &loaded_images {
                Some(images) => images.iter().map(Vec::as_slice).collect(),
                None => video_images
                    .unwrap_or_default()
                    .iter()
                    .map(|image| image.buffer.as_slice())
                    .collect(),
            };
            for plugin in ready {
                // One model loaded at a time, let go once it tagged the images.
                let model = backend.load(plugin).await?;
                let mut prediction = self
                    .tag_media_with_model(
                        library_id,
                        media_id,
                        plugin,
                        model.as_ref(),
                        &images,
                        insert_tags,
                        notif,
                        requesting_user,
                    )
                    .await?
                    .into_predictions();
                all_predictions.append(&mut prediction);
            }

            Ok(all_predictions)
        } else {
            Err(crate::Error::NoModelFound)
        }
    }

    pub async fn convert(
        &self,
        library_id: &str,
        media_id: &str,
        request: VideoConvertRequest,
        plugin_id: Option<String>,
        requesting_user: &ConnectedUser,
    ) -> crate::Result<()> {
        requesting_user.check_file_role(library_id, media_id, LibraryRole::Write)?;
        vmaf::check_request(&request, plugin_id.is_some())?;
        self.ensure_library_encryption_writable(library_id).await?;
        let store = self.store.get_library_store(library_id)?;
        let media = store
            .get_media(media_id, requesting_user.user_id().ok())
            .await?
            .ok_or(SourcesError::UnableToFindMedia(
                library_id.to_string(),
                media_id.to_string(),
                "convert".to_string(),
            ))?
            .item;

        let filename = format!("{}.{}", remove_extension(&media.name), request.format);
        let queue_element = VideoConvertQueueElement::new(
            library_id.to_string(),
            plugin_id.clone(),
            media_id.to_string(),
            filename.clone(),
            requesting_user.clone(),
            request.clone(),
        );
        // If plugin convert is requested
        if let Some(plugin_id) = &plugin_id {
            self.store
                .add_plugin_convert_queue_item(PluginConvertQueueForInsert {
                    id: request.id.clone(),
                    plugin_id: plugin_id.clone(),
                    library_id: library_id.to_string(),
                    media_id: media_id.to_string(),
                    filename,
                    request: request.clone(),
                    requested_by: requesting_user.user_id().ok(),
                })
                .await?;

            self.send_convert_progress(ConvertMessage {
                library: library_id.to_string(),
                progress: ConvertProgress {
                    status: RsVideoTranscodeStatus::Queued,
                    ..queue_element.status.clone()
                },
            });
            self.start_plugin_convert_scheduler();
            return Ok(());
        }

        let message = ConvertMessage {
            library: library_id.to_string(),
            progress: queue_element.status.clone(),
        };
        self.send_convert_progress(message);

        self.convert_queue.write().await.push_back(queue_element);
        let mut converting = self.convert_current.write().await;
        if !*converting {
            *converting = true;
            drop(converting);
            let mc = self.clone();
            tokio::spawn(async move {
                loop {
                    // With the queue held: the flag drops (a request queued meanwhile
                    // finds it down and starts another loop), and the element leaves
                    // the queue and becomes the one running at once (`cancel_convert`
                    // always finds it in one or the other).
                    let cancel = CancellationToken::new();
                    let element = {
                        let mut queue = mc.convert_queue.write().await;
                        let element = queue.pop_front();
                        match &element {
                            None => *mc.convert_current.write().await = false,
                            Some(element) => {
                                *mc.convert_running.write().await = Some(RunningConvert {
                                    library: element.library.clone(),
                                    id: element.id.clone(),
                                    media: element.media.clone(),
                                    cancel: cancel.clone(),
                                })
                            }
                        }
                        element
                    };
                    let Some(element) = element else {
                        break;
                    };
                    let result = mc.convert_element(element.clone(), cancel.clone()).await;
                    let encryption_unavailable = matches!(
                        result,
                        Err(crate::Error::Model(
                            crate::model::error::Error::LibraryEncryptionUnavailable(_)
                        ))
                    );
                    {
                        // Back in the queue as it stops running, unless cancelled.
                        let mut queue = mc.convert_queue.write().await;
                        *mc.convert_running.write().await = None;
                        if encryption_unavailable && !cancel.is_cancelled() {
                            queue.push_front(element.clone());
                        }
                    }
                    let Err(error) = result else {
                        continue;
                    };
                    // Its `canceled` progress, with what it saves, is sent already.
                    if matches!(
                        error,
                        crate::Error::Model(crate::model::error::Error::ConvertGainTooSmall(_))
                    ) {
                        continue;
                    }
                    if encryption_unavailable && !cancel.is_cancelled() {
                        tokio::time::sleep(Duration::from_secs(60)).await;
                        continue;
                    }
                    let status = if cancel.is_cancelled() {
                        RsVideoTranscodeStatus::Canceled
                    } else {
                        log_error(
                            LogServiceType::Other,
                            format!("Convert {} failed: {:?}", element.id, error),
                        );
                        RsVideoTranscodeStatus::Failed
                    };
                    mc.send_convert_progress(ConvertMessage {
                        library: element.library.clone(),
                        progress: ConvertProgress {
                            done: true,
                            status,
                            remaining_secondes: None,
                            ..element.status.clone()
                        },
                    });
                }
            });
        }

        Ok(())
    }

    /// Cancels a conversion: one waiting in the server's queue leaves it, the one under
    /// way stops ffmpeg (its `convert_progress` says `canceled` once stopped; one past
    /// ffmpeg ends anyway), a plugin's job is removed ([`Self::remove_plugin_convert_job`]).
    pub async fn cancel_convert(
        &self,
        library_id: &str,
        id: &str,
        requesting_user: &ConnectedUser,
    ) -> crate::Result<()> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        {
            // Queue held: the loop moves a conversion from the queue to running, and
            // back, with it held too.
            let mut queue = self.convert_queue.write().await;
            let position = queue
                .iter()
                .position(|e| e.id == id && e.library == library_id);
            if let Some(position) = position {
                // The right to convert that file, as to start it.
                requesting_user.check_file_role(
                    library_id,
                    &queue[position].media,
                    LibraryRole::Write,
                )?;
                if let Some(element) = queue.remove(position) {
                    drop(queue);
                    self.send_convert_progress(ConvertMessage {
                        library: element.library.clone(),
                        progress: ConvertProgress {
                            done: true,
                            status: RsVideoTranscodeStatus::Canceled,
                            ..element.status.clone()
                        },
                    });
                }
                return Ok(());
            }
            if let Some(running) = &*self.convert_running.read().await {
                if running.library == library_id && running.id == id {
                    requesting_user.check_file_role(
                        library_id,
                        &running.media,
                        LibraryRole::Write,
                    )?;
                    running.cancel.cancel();
                    return Ok(());
                }
            }
        }
        self.remove_plugin_convert_job(library_id, id, requesting_user)
            .await
    }

    pub fn start_plugin_convert_scheduler(&self) {
        let mc = self.clone();
        tokio::spawn(async move {
            let mut running = mc.plugin_convert_scheduler_running.write().await;
            if *running {
                return;
            }
            *running = true;
            drop(running);

            loop {
                if let Err(e) = mc.tick_plugin_convert_queue().await {
                    log_error(
                        LogServiceType::Source,
                        format!("Plugin convert queue tick failed: {:?}", e),
                    );
                }
                sleep(Duration::from_secs(2)).await;
            }
        });
    }

    pub async fn list_plugin_convert_jobs(
        &self,
        library_id: &str,
        plugin_id: Option<String>,
        status: Option<PluginConvertQueueStatus>,
        requesting_user: &ConnectedUser,
    ) -> crate::Result<Vec<PluginConvertQueueItem>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        self.store
            .list_plugin_convert_queue_items(library_id, plugin_id, status.map(|s| vec![s]))
            .await
            .map_err(Into::into)
    }

    pub async fn remove_plugin_convert_job(
        &self,
        library_id: &str,
        id: &str,
        requesting_user: &ConnectedUser,
    ) -> crate::Result<()> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let item = self
            .store
            .get_plugin_convert_queue_item(id)
            .await?
            .ok_or(Error::NotFound(format!(
                "Plugin convert job {} not found",
                id
            )))?;
        if item.library_id != library_id {
            return Err(Error::NotFound(format!("Plugin convert job {} not found", id)).into());
        }
        // The right to convert that file, as to start it.
        requesting_user.check_file_role(library_id, &item.media_id, LibraryRole::Write)?;

        if let Some(job_id) = &item.plugin_job_id {
            // Done there while its file is saved: the save, stopped below, cleans it.
            if item.status.is_active() && !self.plugin_convert_saves.contains(id) {
                // A plugin that cannot cancel (no `convert_cancel`, or its service has no
                // cancel) still has its job removed here: its remote job runs to its end,
                // unread.
                if let Err(error) = self
                    .convert_cancel(RsRequest::default(), job_id, &item.plugin_id)
                    .await
                {
                    log_error(
                        LogServiceType::Source,
                        format!(
                            "Could not cancel plugin convert job {}, removed anyway: {:?}",
                            item.id, error
                        ),
                    );
                }
            }
        }

        self.store.remove_plugin_convert_queue_item(id).await?;
        // Once its row is gone: it can't be read as done again, and saved again.
        self.plugin_convert_saves.remove(id);
        self.clear_plugin_convert_status_failures(id).await;
        // Once its row is gone: a measure starting now finds no job, one under way stops.
        {
            let mut measures = self.plugin_convert_measures.write().await;
            if let Some(measure) = measures.remove(id) {
                measure.cancel.cancel();
            }
        }
        self.send_convert_progress(ConvertMessage {
            library: item.library_id.clone(),
            progress: ConvertProgress {
                measuring: false,
                gain: None,
                id: item.id.clone(),
                filename: item.filename.clone(),
                converted_id: item.converted_id.clone(),
                done: true,
                percent: item.progress,
                status: RsVideoTranscodeStatus::Canceled,
                remaining_secondes: None,
                request: Some(item.request.clone()),
            },
        });
        Ok(())
    }

    pub(super) async fn tick_plugin_convert_queue(&self) -> crate::Result<()> {
        let saving = self.plugin_convert_saves.ids();
        let active = self.store.list_active_plugin_convert_jobs().await?;
        for item in active {
            if saving.contains(&item.id) {
                continue;
            }
            if let Err(error) = self.poll_plugin_convert_queue_item(item.clone()).await {
                log_error(
                    LogServiceType::Source,
                    format!(
                        "Failed to process plugin convert job {}: {:#}",
                        item.id, error
                    ),
                );
            }
        }

        let plugin_ids = self.store.list_plugins_with_queued_convert_jobs().await?;
        for plugin_id in plugin_ids {
            if let Err(e) = self.start_queued_plugin_convert_jobs(&plugin_id).await {
                log_error(
                    LogServiceType::Source,
                    format!(
                        "Failed to start queued plugin convert jobs for {}: {:?}",
                        plugin_id, e
                    ),
                );
            }
        }

        Ok(())
    }

    async fn start_queued_plugin_convert_jobs(&self, plugin_id: &str) -> crate::Result<()> {
        // Submitting needs the public URL, which direct HTTPS publishes shortly after startup:
        // keep jobs queued until then rather than failing them.
        if crate::direct::public_url_pending(&crate::server::get_config().await) {
            return Ok(());
        }
        let limit = self.plugin_convert_concurrency_limit(plugin_id).await?;
        // Read before the jobs: one measured has the `crf` found in its request.
        let measured: std::collections::HashMap<String, bool> = self
            .plugin_convert_measures
            .read()
            .await
            .iter()
            .map(|(id, measure)| (id.clone(), measure.done))
            .collect();
        let queued = self
            .store
            .list_queued_plugin_convert_jobs(plugin_id)
            .await?;
        let mut capacity = if let Some(limit) = limit {
            // A job being saved is done there: its place is free.
            let saving = self.plugin_convert_saves.ids();
            let active = self.store.list_active_plugin_convert_jobs().await?;
            let active = active
                .iter()
                .filter(|item| item.plugin_id == plugin_id && !saving.contains(&item.id))
                .count();
            // A measure encodes its samples on the plugin: it takes a place too.
            limit.saturating_sub(active + self.plugin_convert_jobs_measuring(plugin_id).await)
        } else {
            usize::MAX
        };

        // In the queue's order, each taking a place: one to measure takes it for its
        // measure, and lets the next go when it can't start (another is measured).
        for item in queued {
            if capacity == 0 {
                break;
            }
            if Self::plugin_convert_needs_measure(&item.request) {
                match measured.get(&item.id) {
                    Some(true) => {}
                    Some(false) => continue,
                    None => {
                        if self.start_plugin_convert_measure(&item).await {
                            capacity -= 1;
                        }
                        continue;
                    }
                }
            }
            // Removed since the list was read.
            let still_queued = self
                .store
                .get_plugin_convert_queue_item(&item.id)
                .await?
                .is_some_and(|item| item.status == PluginConvertQueueStatus::Queued);
            if !still_queued {
                continue;
            }
            capacity -= 1;
            let submitted = self.submit_plugin_convert_queue_item(item.clone()).await;
            self.plugin_convert_measures.write().await.remove(&item.id);
            if let Err(e) = submitted {
                log_error(
                    LogServiceType::Source,
                    format!("Failed to submit plugin convert job {}: {:#}", item.id, e),
                );
                // A job the plugin refused (400: settings its service cannot apply)
                // says why.
                let reason = match &e {
                    crate::Error::PluginError(400, reason) => reason.clone(),
                    _ => PLUGIN_CONVERT_SUBMISSION_ERROR.to_string(),
                };
                self.fail_plugin_convert_queue_item(&item, reason).await?;
            }
        }

        Ok(())
    }

    /// What a converter plugin can do, asked again once an hour.
    pub(super) async fn plugin_convert_capabilities(
        &self,
        plugin_id: &str,
    ) -> crate::Result<RsVideoCapabilities> {
        if let Some((capabilities, fetched_at)) =
            self.plugin_convert_capabilities.read().await.get(plugin_id)
            && fetched_at.elapsed() < PLUGIN_CONVERT_CAPABILITIES_CACHE_TTL
        {
            return Ok(capabilities.clone());
        }

        let capabilities = self.get_convert_capabilities(plugin_id).await?;
        self.plugin_convert_capabilities.write().await.insert(
            plugin_id.to_string(),
            (capabilities.clone(), std::time::Instant::now()),
        );
        Ok(capabilities)
    }

    async fn plugin_convert_concurrency_limit(
        &self,
        plugin_id: &str,
    ) -> crate::Result<Option<usize>> {
        let capabilities = self.plugin_convert_capabilities(plugin_id).await?;
        Ok(match capabilities.max_concurrent_jobs {
            Some(0) => None,
            Some(limit) => Some(limit as usize),
            None => Some(1),
        })
    }

    async fn submit_plugin_convert_queue_item(
        &self,
        item: PluginConvertQueueItem,
    ) -> crate::Result<()> {
        let status = self
            .convert_submit_media(
                &item.library_id,
                &item.media_id,
                item.request.clone(),
                &item.plugin_id,
            )
            .await?;
        let queue_status = Self::queue_status_from_video_status(&status.status);
        let progress = plugin_job_progress(&status, 0.0);
        self.store
            .update_plugin_convert_queue_item(
                &item.id,
                PluginConvertQueueForUpdate {
                    status: Some(queue_status),
                    plugin_job_id: Some(status.id.clone()),
                    progress: Some(progress),
                    ..Default::default()
                },
            )
            .await?;

        self.send_convert_progress(ConvertMessage {
            library: item.library_id.clone(),
            progress: ConvertProgress {
                measuring: false,
                gain: None,
                id: item.id.clone(),
                filename: item.filename.clone(),
                converted_id: None,
                done: false,
                percent: progress,
                status: status.status,
                remaining_secondes: status.remaining,
                request: Some(item.request.clone()),
            },
        });
        Ok(())
    }

    async fn poll_plugin_convert_queue_item(
        &self,
        mut item: PluginConvertQueueItem,
    ) -> crate::Result<()> {
        let Some(job_id) = item.plugin_job_id.clone() else {
            self.clear_plugin_convert_status_failures(&item.id).await;
            self.store
                .update_plugin_convert_queue_item(
                    &item.id,
                    PluginConvertQueueForUpdate {
                        status: Some(PluginConvertQueueStatus::Queued),
                        ..Default::default()
                    },
                )
                .await?;
            return Ok(());
        };

        let current_status = match self.convert_status(&job_id, &item.plugin_id).await {
            Ok(status) => status,
            Err(e) => {
                let (failures, failing_for) =
                    self.record_plugin_convert_status_failure(&item.id).await;
                log_error(
                    LogServiceType::Source,
                    format!(
                        "Got convert status error for {} (attempt {}, failing for {}s): {:?}",
                        item.id,
                        failures,
                        failing_for.as_secs(),
                        e
                    ),
                );

                if failures >= PLUGIN_CONVERT_STATUS_MAX_FAILURES
                    && failing_for >= PLUGIN_CONVERT_STATUS_FAILURE_GRACE
                {
                    if let Err(cancel_error) = self
                        .convert_cancel(RsRequest::default(), &job_id, &item.plugin_id)
                        .await
                    {
                        log_error(
                            LogServiceType::Source,
                            format!(
                                "Failed to cancel plugin convert job {} after status errors: {:?}",
                                item.id, cancel_error
                            ),
                        );
                    }
                    self.fail_plugin_convert_queue_item(
                        &item,
                        PLUGIN_CONVERT_STATUS_ERROR.to_string(),
                    )
                    .await?;
                }
                return Ok(());
            }
        };
        self.clear_plugin_convert_status_failures(&item.id).await;

        let queue_status = Self::queue_status_from_video_status(&current_status.status);
        let previous = if item.status == queue_status {
            item.progress
        } else {
            0.0
        };
        let progress = plugin_job_progress(&current_status, previous);
        item.progress = progress;

        match current_status.status {
            RsVideoTranscodeStatus::Completed => {
                let there = self
                    .store
                    .update_plugin_convert_queue_item(
                        &item.id,
                        PluginConvertQueueForUpdate {
                            status: Some(PluginConvertQueueStatus::Processing),
                            progress: Some(1.0),
                            ..Default::default()
                        },
                    )
                    .await?;
                if there {
                    self.start_plugin_convert_save(item, &job_id);
                }
            }
            RsVideoTranscodeStatus::Failed => {
                self.fail_plugin_convert_queue_item(&item, "Plugin conversion failed".to_string())
                    .await?;
            }
            RsVideoTranscodeStatus::Canceled => {
                self.store
                    .update_plugin_convert_queue_item(
                        &item.id,
                        PluginConvertQueueForUpdate {
                            status: Some(PluginConvertQueueStatus::Canceled),
                            progress: Some(progress),
                            ..Default::default()
                        },
                    )
                    .await?;
                self.send_convert_progress(ConvertMessage {
                    library: item.library_id.clone(),
                    progress: ConvertProgress {
                        measuring: false,
                        gain: None,
                        id: item.id.clone(),
                        filename: item.filename.clone(),
                        converted_id: item.converted_id.clone(),
                        done: true,
                        percent: progress,
                        status: RsVideoTranscodeStatus::Canceled,
                        remaining_secondes: None,
                        request: Some(item.request.clone()),
                    },
                });
            }
            _ => {
                let there = self
                    .store
                    .update_plugin_convert_queue_item(
                        &item.id,
                        PluginConvertQueueForUpdate {
                            status: Some(queue_status),
                            progress: Some(progress),
                            ..Default::default()
                        },
                    )
                    .await?;
                // Removed meanwhile: its last event was sent.
                if !there {
                    return Ok(());
                }
                self.send_convert_progress(ConvertMessage {
                    library: item.library_id.clone(),
                    progress: ConvertProgress {
                        measuring: false,
                        gain: None,
                        id: item.id.clone(),
                        filename: item.filename.clone(),
                        converted_id: item.converted_id.clone(),
                        done: false,
                        percent: progress,
                        status: current_status.status,
                        remaining_secondes: current_status.remaining,
                        request: Some(item.request.clone()),
                    },
                });
            }
        }

        Ok(())
    }

    /// Counts a failed status read: how many in a row, and since when the first one.
    async fn record_plugin_convert_status_failure(&self, item_id: &str) -> (usize, Duration) {
        let mut failures = self.plugin_convert_status_failures.write().await;
        let (count, since) = failures
            .entry(item_id.to_string())
            .or_insert_with(|| (0, std::time::Instant::now()));
        *count += 1;
        (*count, since.elapsed())
    }

    async fn clear_plugin_convert_status_failures(&self, item_id: &str) {
        self.plugin_convert_status_failures
            .write()
            .await
            .remove(item_id);
    }

    pub(super) async fn fail_plugin_convert_queue_item(
        &self,
        item: &PluginConvertQueueItem,
        error: String,
    ) -> crate::Result<()> {
        self.clear_plugin_convert_status_failures(&item.id).await;
        let there = self
            .store
            .update_plugin_convert_queue_item(
                &item.id,
                PluginConvertQueueForUpdate {
                    status: Some(PluginConvertQueueStatus::Failed),
                    progress: Some(item.progress),
                    error: Some(error.clone()),
                    ..Default::default()
                },
            )
            .await?;
        // Removed meanwhile: its last event was sent.
        if !there {
            return Ok(());
        }
        self.send_convert_progress(ConvertMessage {
            library: item.library_id.clone(),
            progress: ConvertProgress {
                measuring: false,
                gain: None,
                id: item.id.clone(),
                filename: item.filename.clone(),
                converted_id: item.converted_id.clone(),
                done: true,
                percent: item.progress,
                status: RsVideoTranscodeStatus::Failed,
                remaining_secondes: None,
                request: Some(item.request.clone()),
            },
        });
        log_error(
            LogServiceType::Source,
            format!("Plugin convert job {} failed: {}", item.id, error),
        );
        Ok(())
    }

    fn queue_status_from_video_status(status: &RsVideoTranscodeStatus) -> PluginConvertQueueStatus {
        match status {
            RsVideoTranscodeStatus::Pending | RsVideoTranscodeStatus::Queued => {
                PluginConvertQueueStatus::Submitted
            }
            RsVideoTranscodeStatus::Downloading => PluginConvertQueueStatus::Downloading,
            RsVideoTranscodeStatus::Processing => PluginConvertQueueStatus::Processing,
            RsVideoTranscodeStatus::Completed => PluginConvertQueueStatus::Completed,
            RsVideoTranscodeStatus::Failed => PluginConvertQueueStatus::Failed,
            RsVideoTranscodeStatus::Canceled => PluginConvertQueueStatus::Canceled,
        }
    }

    /// The choice of the `crf` keeping the request's target VMAF (docs/MEDIA_FILES.md "Target quality"),
    /// found on samples of `source` written in `work_dir`; `None` when it can't be measured (no `libvmaf`, a failed measure): the
    /// conversion then uses the request's `crf`. Fails only once cancelled.
    pub(super) async fn convert_target_crf(
        request: &VideoConvertRequest,
        target: f32,
        source: &str,
        work_dir: &std::path::Path,
        cancel: &CancellationToken,
        on_progress: &(dyn Fn(f64) + Send + Sync),
    ) -> crate::Result<Option<vmaf::CrfChoice>> {
        let Some(codec) = request.codec.as_ref() else {
            return Ok(None);
        };
        if !vmaf::libvmaf_available().await {
            log_warn(
                LogServiceType::Other,
                format!(
                    "Convert {}: no libvmaf in FFmpeg, crf {:?} used for VMAF {target}",
                    request.id, request.crf
                ),
            );
            return Ok(None);
        }
        match vmaf::find_crf(source, codec, target as f64, work_dir, cancel, on_progress).await {
            Ok(choice) => {
                log_info(
                    LogServiceType::Other,
                    format!(
                        "Convert {}: crf {} for VMAF {target} (kept: {}), scores {:?}",
                        request.id, choice.crf, choice.passed, choice.scores
                    ),
                );
                Ok(Some(choice))
            }
            Err(_) if cancel.is_cancelled() => {
                Err(RsError::Error("Conversion canceled".to_string()).into())
            }
            Err(error) => {
                log_warn(
                    LogServiceType::Other,
                    format!(
                        "Convert {}: VMAF {target} not measured ({error:?}), crf {:?} used",
                        request.id, request.crf
                    ),
                );
                Ok(None)
            }
        }
    }

    /// Ends a conversion saving `gain` percent, less than its request's `min_gain`: its
    /// last progress (`canceled`, with `gain`), and the error the queue knows it by.
    fn convert_gain_too_small(
        &self,
        library: &str,
        request: &VideoConvertRequest,
        filename: &str,
        gain: f32,
    ) -> crate::Error {
        log_info(
            LogServiceType::Other,
            format!(
                "Convert {}: saves {gain:.1}%, less than {:?}%, source kept",
                request.id, request.min_gain
            ),
        );
        self.send_convert_progress(ConvertMessage {
            library: library.to_string(),
            progress: ConvertProgress {
                percent: 1.0,
                filename: filename.to_string(),
                done: true,
                status: RsVideoTranscodeStatus::Canceled,
                id: request.id.clone(),
                request: Some(request.clone()),
                gain: Some(gain),
                ..Default::default()
            },
        });
        Error::ConvertGainTooSmall(gain).into()
    }

    pub async fn convert_element(
        &self,
        mut element: VideoConvertQueueElement,
        cancel: CancellationToken,
    ) -> crate::Result<Media> {
        element
            .user
            .check_file_role(&element.library, &element.media, LibraryRole::Write)?;

        let store = self.store.get_library_store(&element.library)?;
        let media = store
            .get_media(&element.media, None)
            .await?
            .ok_or(SourcesError::UnableToFindMedia(
                element.library.to_string(),
                element.media.to_string(),
                "convert_element".to_string(),
            ))?
            .item;

        let _maintenance_guard = self
            .library_encryption_gate(&element.library)
            .await
            .read_owned()
            .await;
        self.ensure_library_encryption_readable(&element.library)
            .await?;
        let m = self.source_for_library_unchecked(&element.library).await?;
        let local = self
            .library_source_for_library_unchecked(&element.library)
            .await?;
        let path = m
            .local_path(media.source.as_ref().ok_or(Error::ServiceError(
                "Convert".to_owned(),
                Some("Unable to convert video without source".to_owned()),
            ))?)
            .ok_or(Error::ServiceError(
                "Convert".to_owned(),
                Some("Unable to convert video that is not local".to_owned()),
            ))?;

        let path = path
            .to_str()
            .ok_or(RsError::Error(format!(
                "Unable to convert video path to string: {:?}",
                path
            )))?
            .to_string();
        let filename = element.status.filename;
        let dest_source = format!(".cache/{}", filename);
        let dest = local.get_full_path(&dest_source);
        PathProvider::ensure_filepath(&dest).await?;

        if let Some(target) = element.request.vmaf {
            // Next to the conversion's own output: the samples are what it would write.
            let work_dir = local.get_full_path(&format!(".cache/vmaf-{}", nanoid!()));
            // Before the conversion's progress starts: its events carry the `crf` found, and
            // its remaining time counts from the conversion. While it measures:
            // `measuring`, and `percent` how far the measure is.
            let measuring = |percent: f64| {
                self.send_convert_progress(ConvertMessage {
                    library: element.library.clone(),
                    progress: ConvertProgress {
                        percent,
                        filename: filename.clone(),
                        status: RsVideoTranscodeStatus::Processing,
                        id: element.request.id.clone(),
                        request: Some(element.request.clone()),
                        measuring: true,
                        ..Default::default()
                    },
                })
            };
            measuring(0.0);
            if let Some(choice) = Self::convert_target_crf(
                &element.request,
                target,
                &path,
                &work_dir,
                &cancel,
                &measuring,
            )
            .await?
            {
                element.request.crf = Some(choice.crf);
            }
        }

        let mc_progress = self.clone();
        let lib_progress = element.library.to_string();
        let request_progress = element.request.clone();
        let name_progress = filename.clone();
        let (tx_progress, mut rx_progress) = mpsc::channel::<f64>(100);
        tokio::spawn(async move {
            while let Some(percent) = rx_progress.recv().await {
                let message = ConvertMessage {
                    library: lib_progress.clone(),
                    progress: ConvertProgress {
                        measuring: false,
                        gain: None,
                        percent,
                        converted_id: None,
                        filename: name_progress.clone(),
                        done: false,
                        status: RsVideoTranscodeStatus::Processing,
                        id: request_progress.id.clone(),
                        request: Some(request_progress.clone()),
                        remaining_secondes: None,
                    },
                };
                mc_progress.send_convert_progress(message);
            }
        });

        let mut video_builder = VideoCommandBuilder::new(path.clone()).await;
        video_builder.set_progress(tx_progress);
        video_builder.set_cancel(cancel);

        if let Some(overlay) = &mut element.request.overlay {
            match overlay.kind {
                VideoOverlayType::Watermark => {
                    let name = if overlay.path.is_empty() {
                        ".watermark.png".to_owned()
                    } else {
                        format!(".watermark.{}.png", &overlay.path)
                    };
                    overlay.path = local
                        .get_full_path(&name)
                        .to_str()
                        .ok_or(Error::ServiceError(
                            "Convert".to_owned(),
                            Some("Invalid watermark path".to_owned()),
                        ))?
                        .to_string();
                }
                VideoOverlayType::File => todo!(),
            }
        }
        let progress_id = element.request.id.clone();
        video_builder.set_request(element.request.clone()).await?;
        if let Err(error) = video_builder.run_file(dest.to_str().unwrap()).await {
            // What ffmpeg wrote so far.
            let _ = local.remove(&dest_source).await;
            return Err(error.into());
        }
        let gain = file_gain(&path, &dest).await;
        if let (Some(min_gain), Some(gain)) = (element.request.min_gain, gain)
            && gain < min_gain
        {
            let _ = local.remove(&dest_source).await;
            return Err(self.convert_gain_too_small(
                &element.library,
                &element.request,
                &filename,
                gain,
            ));
        }
        let message = ConvertMessage {
            library: element.library.to_string(),
            progress: ConvertProgress {
                percent: 1.0,
                converted_id: None,
                filename: filename.clone(),
                done: true,
                status: RsVideoTranscodeStatus::Completed,
                id: progress_id.clone(),
                request: Some(element.request.clone()),
                gain,
                ..Default::default()
            },
        };
        self.send_convert_progress(message);
        let media_infos: MediaForUpdate = media.into();
        let reader = File::open(dest).await?;
        drop(m);
        drop(local);
        drop(_maintenance_guard);
        let media = self
            .add_library_file(
                &element.library,
                &filename,
                Some(media_infos),
                reader,
                &element.user,
            )
            .await;

        self.library_source_for_library_unchecked(&element.library)
            .await?
            .remove(&dest_source)
            .await?;
        match media {
            Ok(media) => {
                if let Err(e) = store
                    .copy_media_relations(element.media.clone(), media.id.clone())
                    .await
                {
                    tracing::warn!("Failed to copy relations to converted media: {:?}", e);
                }

                let existing_thumb = self
                    .media_image(
                        &element.library,
                        &element.media,
                        None,
                        &ConnectedUser::ServerAdmin,
                    )
                    .await;
                if let Ok(existing_thumb) = existing_thumb {
                    self.update_media_image(
                        &element.library,
                        &media.id,
                        existing_thumb.stream,
                        &ConnectedUser::ServerAdmin,
                    )
                    .await?;
                }

                let message = ConvertMessage {
                    library: element.library.to_string(),
                    progress: ConvertProgress {
                        percent: 1.0,
                        converted_id: Some(media.id.clone()),
                        filename: filename.clone(),
                        done: true,
                        status: RsVideoTranscodeStatus::Completed,
                        id: progress_id.clone(),
                        request: Some(element.request.clone()),
                        gain,
                        ..Default::default()
                    },
                };
                self.send_convert_progress(message);
                Ok(media)
            }
            Err(err) => Err(err),
        }
    }

    pub async fn merge_videos(
        &self,
        library_id: &str,
        request: VideoMergeRequest,
        requesting_user: &ConnectedUser,
    ) -> crate::Result<Media> {
        let store = self.store.get_library_store(library_id)?;
        let _maintenance_guard = self
            .library_encryption_gate(library_id)
            .await
            .read_owned()
            .await;
        self.ensure_library_encryption_readable(library_id).await?;
        let m = self.source_for_library_unchecked(library_id).await?;
        let local = self
            .library_source_for_library_unchecked(library_id)
            .await?;
        let first_request = &request.items[0].request;
        let output_format = first_request.format.clone();
        let output_codec = first_request.codec.clone();
        let output_no_audio = first_request.no_audio;
        let total_segments = request.items.len();

        // Validate all medias upfront and resolve local paths
        let mut media_paths: Vec<(Media, String)> = Vec::new();
        for item in &request.items {
            requesting_user.check_file_role(library_id, &item.media_id, LibraryRole::Write)?;
            let media = store
                .get_media(&item.media_id, None)
                .await?
                .ok_or(SourcesError::UnableToFindMedia(
                    library_id.to_string(),
                    item.media_id.to_string(),
                    "merge_videos".to_string(),
                ))?
                .item;
            let path = m
                .local_path(media.source.as_ref().ok_or(Error::ServiceError(
                    "Merge".to_owned(),
                    Some("Unable to merge video without source".to_owned()),
                ))?)
                .ok_or(Error::ServiceError(
                    "Merge".to_owned(),
                    Some("Unable to merge video that is not local".to_owned()),
                ))?;
            let path_str = path
                .to_str()
                .ok_or(RsError::Error(format!(
                    "Unable to convert video path to string: {:?}",
                    path
                )))?
                .to_string();
            media_paths.push((media, path_str));
        }

        let first_media = &media_paths[0].0;
        let output_filename = format!("{}.{}", remove_extension(&first_media.name), output_format);

        // Send initial pending progress
        let message = ConvertMessage {
            library: library_id.to_string(),
            progress: ConvertProgress {
                measuring: false,
                gain: None,
                id: request.id.clone(),
                filename: output_filename.clone(),
                converted_id: None,
                done: false,
                percent: 0.0,
                status: RsVideoTranscodeStatus::Pending,
                remaining_secondes: None,
                request: None,
            },
        };
        self.send_convert_progress(message);

        let mut segment_paths: Vec<String> = Vec::new();

        // Process first segment
        {
            let (_, ref source_path) = media_paths[0];
            let segment_dest_source =
                format!(".cache/merge_{}_{}.{}", request.id, 0, output_format);
            let segment_dest = local.get_full_path(&segment_dest_source);
            PathProvider::ensure_filepath(&segment_dest).await?;

            let mc_progress = self.clone();
            let lib_progress = library_id.to_string();
            let request_id = request.id.clone();
            let (tx_progress, mut rx_progress) = mpsc::channel::<f64>(100);
            let segment_total = total_segments;
            tokio::spawn(async move {
                while let Some(percent) = rx_progress.recv().await {
                    let overall = percent * 0.9 / segment_total as f64;
                    let message = ConvertMessage {
                        library: lib_progress.clone(),
                        progress: ConvertProgress {
                            measuring: false,
                            gain: None,
                            percent: overall,
                            converted_id: None,
                            filename: String::new(),
                            done: false,
                            status: RsVideoTranscodeStatus::Processing,
                            id: request_id.clone(),
                            request: None,
                            remaining_secondes: None,
                        },
                    };
                    mc_progress.send_convert_progress(message);
                }
            });

            let mut video_builder = VideoCommandBuilder::new(source_path.clone()).await;
            video_builder.set_progress(tx_progress);
            video_builder
                .set_request(request.items[0].request.clone())
                .await?;
            video_builder
                .run_file(segment_dest.to_str().unwrap())
                .await?;

            segment_paths.push(segment_dest.to_str().unwrap().to_string());
        }

        // Probe first segment to get canvas dimensions
        let probe = probe_video(segment_paths[0].as_str()).await?;
        let (canvas_w, canvas_h) = probe.size();
        let canvas_w = canvas_w.unwrap_or(1920);
        let canvas_h = canvas_h.unwrap_or(1080);
        // Ensure even dimensions
        let canvas_w = canvas_w & !1;
        let canvas_h = canvas_h & !1;

        // Process subsequent segments
        for (i, item) in request.items.iter().enumerate().skip(1) {
            let (_, ref source_path) = media_paths[i];
            let segment_dest_source =
                format!(".cache/merge_{}_{}.{}", request.id, i, output_format);
            let segment_dest = local.get_full_path(&segment_dest_source);
            PathProvider::ensure_filepath(&segment_dest).await?;

            let mc_progress = self.clone();
            let lib_progress = library_id.to_string();
            let request_id = request.id.clone();
            let segment_index = i;
            let segment_total = total_segments;
            let (tx_progress, mut rx_progress) = mpsc::channel::<f64>(100);
            tokio::spawn(async move {
                while let Some(percent) = rx_progress.recv().await {
                    let overall = (segment_index as f64 + percent) * 0.9 / segment_total as f64;
                    let message = ConvertMessage {
                        library: lib_progress.clone(),
                        progress: ConvertProgress {
                            measuring: false,
                            gain: None,
                            percent: overall,
                            converted_id: None,
                            filename: String::new(),
                            done: false,
                            status: RsVideoTranscodeStatus::Processing,
                            id: request_id.clone(),
                            request: None,
                            remaining_secondes: None,
                        },
                    };
                    mc_progress.send_convert_progress(message);
                }
            });

            // Override format, codec, and no_audio to match first segment
            let mut seg_request = item.request.clone();
            seg_request.format = output_format.clone();
            seg_request.codec = output_codec.clone();
            seg_request.no_audio = output_no_audio;

            let mut video_builder = VideoCommandBuilder::new(source_path.clone()).await;
            video_builder.set_progress(tx_progress);
            video_builder.set_request(seg_request).await?;
            // Pad to match canvas after all other filters
            video_builder.set_pad_to_resolution(canvas_w, canvas_h);
            video_builder
                .run_file(segment_dest.to_str().unwrap())
                .await?;

            segment_paths.push(segment_dest.to_str().unwrap().to_string());
        }

        // Concat all segments
        let concat_dest_source = format!(".cache/merge_{}_final.{}", request.id, output_format);
        let concat_dest = local.get_full_path(&concat_dest_source);
        PathProvider::ensure_filepath(&concat_dest).await?;

        self.send_convert_progress(ConvertMessage {
            library: library_id.to_string(),
            progress: ConvertProgress {
                measuring: false,
                gain: None,
                id: request.id.clone(),
                filename: output_filename.clone(),
                converted_id: None,
                done: false,
                percent: 0.95,
                status: RsVideoTranscodeStatus::Processing,
                remaining_secondes: None,
                request: None,
            },
        });

        concat_videos(&segment_paths, concat_dest.to_str().unwrap()).await?;

        // Clean up segment temp files
        for seg_path in &segment_paths {
            let _ = tokio::fs::remove_file(seg_path).await;
        }

        // Import the merged file as a new media
        let first_media_info: MediaForUpdate = media_paths[0].0.clone().into();
        let reader = File::open(&concat_dest).await?;
        drop(m);
        drop(local);
        drop(_maintenance_guard);
        let media = self
            .add_library_file(
                library_id,
                &output_filename,
                Some(first_media_info),
                reader,
                requesting_user,
            )
            .await;

        // Clean up concat output
        let _ = tokio::fs::remove_file(&concat_dest).await;

        match media {
            Ok(media) => {
                // Copy relations from first source media
                if let Err(e) = store
                    .copy_media_relations(media_paths[0].0.id.clone(), media.id.clone())
                    .await
                {
                    tracing::warn!("Failed to copy relations to merged media: {:?}", e);
                }

                // Copy thumbnail from first source media
                let existing_thumb = self
                    .media_image(
                        library_id,
                        &media_paths[0].0.id,
                        None,
                        &ConnectedUser::ServerAdmin,
                    )
                    .await;
                if let Ok(existing_thumb) = existing_thumb {
                    if let Err(e) = self
                        .update_media_image(
                            library_id,
                            &media.id,
                            existing_thumb.stream,
                            &ConnectedUser::ServerAdmin,
                        )
                        .await
                    {
                        tracing::warn!("Failed to copy thumbnail to merged media: {:?}", e);
                    }
                }

                self.send_convert_progress(ConvertMessage {
                    library: library_id.to_string(),
                    progress: ConvertProgress {
                        measuring: false,
                        gain: None,
                        id: request.id.clone(),
                        filename: output_filename,
                        converted_id: Some(media.id.clone()),
                        done: true,
                        percent: 1.0,
                        status: RsVideoTranscodeStatus::Completed,
                        remaining_secondes: None,
                        request: None,
                    },
                });

                Ok(media)
            }
            Err(err) => {
                self.send_convert_progress(ConvertMessage {
                    library: library_id.to_string(),
                    progress: ConvertProgress {
                        measuring: false,
                        gain: None,
                        id: request.id.clone(),
                        filename: output_filename,
                        converted_id: None,
                        done: true,
                        percent: 0.0,
                        status: RsVideoTranscodeStatus::Failed,
                        remaining_secondes: None,
                        request: None,
                    },
                });
                Err(err)
            }
        }
    }

    pub async fn update_video_infos(
        &self,
        library_id: &str,
        media_id: &str,
        requesting_user: &ConnectedUser,
        notif: bool,
    ) -> crate::Result<()> {
        requesting_user.check_file_role(library_id, media_id, LibraryRole::Read)?;

        let uri = self.get_media_uri(library_id, media_id, Some(240)).await?;

        let videos_infos = probe_video(&uri).await?;

        let mut update = MediaForUpdate::default();
        if let Some(duration) = videos_infos.duration() {
            update.duration = Some(duration as u64);
        }
        let (width, height) = videos_infos.size();
        update.width = width;
        update.height = height;

        if let Some(video_stream) = videos_infos.video_stream() {
            update.color_space = video_stream.color_space.clone();
            update.vcodecs = video_stream.codec_name.clone().map(|c| vec![c]);
            update.bitrate = video_stream.bitrate();
            update.fps = video_stream.fps()
        }

        self.update_media(
            library_id,
            media_id.to_owned(),
            update,
            notif,
            requesting_user,
        )
        .await?;

        //println!("videos infos {:?}", videos_infos);
        Ok(())
    }

    pub async fn update_file_infos(
        &self,
        library_id: &str,
        media_id: &str,
        requesting_user: &ConnectedUser,
        notif: bool,
    ) -> crate::Result<()> {
        requesting_user.check_file_role(library_id, media_id, LibraryRole::Write)?;
        self.cache_check_library_notcrypt(library_id).await?;
        let media = self
            .get_media(library_id, media_id.to_owned(), requesting_user)
            .await?
            .ok_or(crate::model::Error::MediaNotFound(media_id.to_string()))?
            .item;

        let mut update = MediaForUpdate::default();
        let m = self.source_for_library(&library_id).await?;
        // Read once the provider holds the maintenance guard, as for a new file.
        let encryption_key = self.get_library_encryption_key(library_id).await;
        let source = media.source.unwrap_or_default();
        fill_plain_infos(&*m, &source, encryption_key.as_ref(), &mut update).await?;

        self.update_media(
            library_id,
            media_id.to_owned(),
            update,
            notif,
            requesting_user,
        )
        .await?;

        Ok(())
    }

    pub async fn update_photo_infos(
        &self,
        library_id: &str,
        media_id: &str,
        requesting_user: &ConnectedUser,
        notif: bool,
    ) -> crate::Result<()> {
        requesting_user.check_file_role(library_id, media_id, LibraryRole::Read)?;
        self.cache_check_library_notcrypt(library_id).await?;

        let mut m = self
            .library_file(
                library_id,
                media_id,
                None,
                MediaFileQuery::default(),
                requesting_user,
            )
            .await?
            .into_reader(
                Some(library_id),
                None,
                None,
                Some((self.clone(), &requesting_user)),
                None,
            )
            .await?;

        let update = image_infos(&mut m.stream).await?;

        self.update_media(
            library_id,
            media_id.to_owned(),
            update,
            notif,
            requesting_user,
        )
        .await?;

        Ok(())
    }

    pub async fn update_album_infos(
        &self,
        library_id: &str,
        media_id: &str,
        requesting_user: &ConnectedUser,
        notif: bool,
    ) -> crate::Result<()> {
        requesting_user.check_file_role(library_id, media_id, LibraryRole::Read)?;
        self.cache_check_library_notcrypt(library_id).await?;
        let m = self.source_for_library(library_id).await?;
        let existing = self
            .get_media(library_id, media_id.to_string(), requesting_user)
            .await?
            .ok_or(SourcesError::UnableToFindMedia(
                library_id.to_string(),
                media_id.to_string(),
                "update_album_infos".to_string(),
            ))?
            .item;
        let source = existing
            .source
            .clone()
            .ok_or(SourcesError::UnableToFindSource(
                library_id.to_string(),
                media_id.to_string(),
                existing.source.clone().unwrap_or("unknown".to_string()),
                "update_album_infos".to_string(),
            ))?;
        let is_rar = Self::is_rar_archive(&existing.name, &existing.mimetype);
        let local_path = m.local_path(&source);
        let encryption_key = self.get_library_encryption_key(library_id).await;
        let remote_zip_pages = if !is_rar && encryption_key.is_none() && local_path.is_none() {
            // `read` holds the source's maintenance guard while the ranges are read.
            let read = m.get_file(&source, None).await?;
            match (ranged_link(&read), existing.size) {
                (Some(request), Some(file_size)) => {
                    count_zip_pages_from_request(&request, file_size).await.ok()
                }
                _ => None,
            }
        } else {
            None
        };
        let pages = if let Some(pages) = remote_zip_pages {
            pages
        } else if encryption_key.is_none() && local_path.is_some() {
            let local_path = local_path.unwrap();
            if is_rar {
                tokio::task::spawn_blocking(move || count_rar_pages(&local_path)).await??
            } else {
                let file = tokio::fs::File::open(local_path).await?;
                let reader = tokio::io::BufReader::with_capacity(64 * 1024, file).compat();
                Self::count_zip_pages(reader).await?
            }
        } else {
            let reader = self
                .library_file(
                    library_id,
                    media_id,
                    None,
                    MediaFileQuery::default(),
                    requesting_user,
                )
                .await?
                .into_reader(
                    Some(library_id),
                    None,
                    None,
                    Some((self.clone(), requesting_user)),
                    None,
                )
                .await?;
            let suffix = if is_rar { ".rar" } else { ".zip" };
            let temp_path = Self::spool_to_temp(reader.stream, suffix).await?;
            if is_rar {
                let path = temp_path.to_path_buf();
                tokio::task::spawn_blocking(move || count_rar_pages(&path)).await??
            } else {
                let file = tokio::fs::File::open(&temp_path).await?;
                let reader = tokio::io::BufReader::with_capacity(64 * 1024, file).compat();
                Self::count_zip_pages(reader).await?
            }
        };

        let update = MediaForUpdate {
            pages: Some(pages),
            kind: Some(FileType::Album),
            ..Default::default()
        };
        self.update_media(
            library_id,
            media_id.to_owned(),
            update,
            notif,
            requesting_user,
        )
        .await?;

        Ok(())
    }

    pub async fn remove_library_file(
        &self,
        library_id: &str,
        media_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let gate = self.library_encryption_gate(library_id).await;
        let _migration_guard = gate.read().await;
        self.ensure_library_encryption_writable(library_id).await?;
        let store = self.store.get_library_store(library_id)?;
        let existing = store.get_media_source(&media_id).await?;

        // Get all face IDs associated with this media before deletion
        let face_ids = match self
            .get_media_faces(library_id, media_id, requesting_user)
            .await
        {
            Ok(faces) => faces.iter().map(|f| f.id.clone()).collect::<Vec<String>>(),
            Err(_) => Vec::new(), // If we can't get faces, continue anyway (best effort)
        };

        if let Some(existing) = existing {
            let shared_source = store
                .media_source_has_other_references(media_id, &existing.source)
                .await?;
            if !shared_source {
                let m = self.source_for_library_unchecked(&library_id).await?;
                // Virtual providers leave external files untouched. For other providers,
                // retain the entry on failure so deletion can be retried.
                match m.remove(&existing.source).await {
                    Ok(()) => {}
                    Err(error) if is_missing_file_error(&error) => {}
                    Err(error) => return Err(error),
                }
                log_info(
                    crate::tools::log::LogServiceType::Source,
                    format!("Removed media source {}", existing.source),
                );
            }
            store.remove_media(media_id.to_string()).await?;
            self.remove_media_from_embedding_index(library_id, media_id)
                .await;
        }
        self.remove_library_image_files(library_id, ".thumbs", media_id, &None, &None)
            .await?;

        // Delete cached face images (ignore errors - cache cleanup is best effort)
        for face_id in face_ids {
            if let Err(e) = self
                .remove_library_image_files(library_id, ".faces", &face_id, &None, &None)
                .await
            {
                log_info(
                    crate::tools::log::LogServiceType::Other,
                    format!("Failed to delete cached face image {}: {}", face_id, e),
                );
            }
        }

        Ok(())
    }
}

/// What a failure event says of `error`: every reader of the library gets the event, so
/// an error holding a request says only what its HTTP answer says
/// ([`Error::public_message`]).
pub(super) fn public_message(error: &RsError) -> String {
    match error {
        RsError::Model(error) => error.public_message(),
        RsError::Reqwest(error) => super::error::request_message(error),
        other => format!("{:#}", other),
    }
}

/// What a file-choice event shows of a request: its files and what names it, nothing
/// else. Every reader of the library gets the event, so its link, headers, cookies and
/// body stay on the server; the caller sends its own request again with a file chosen.
fn file_choice(asked: &RsRequest) -> RsRequest {
    RsRequest {
        upload_id: asked.upload_id.clone(),
        media_id: asked.media_id.clone(),
        status: asked.status.clone(),
        filename: asked.filename.clone(),
        title: asked.title.clone(),
        mime: asked.mime.clone(),
        size: asked.size,
        plugin_name: asked.plugin_name.clone(),
        files: asked.files.clone(),
        ..Default::default()
    }
}

/// Gives each media a download makes its id, up front (`RsRequest::media_id`, a client's
/// replaced): the media is created under it, and every progress event names it. The
/// ids of the medias it will add, in order: an album (`group`) is one media, its first
/// request's id.
pub fn give_media_ids(files: &mut RsGroupDownload) -> Vec<String> {
    for request in &mut files.requests {
        request.media_id = Some(nanoid!());
    }
    let ids = files.requests.iter().filter_map(|r| r.media_id.clone());
    if files.group {
        ids.take(1).collect()
    } else {
        ids.collect()
    }
}

#[cfg(test)]
mod file_choice_tests {
    use super::file_choice;
    use rs_plugin_common_interfaces::request::{RsCookie, RsRequest, RsRequestFiles};

    #[test]
    fn a_file_choice_shows_the_files_and_keeps_credentials_on_the_server() {
        let asked = RsRequest {
            url: "https://cdn.example/private?token=secret".into(),
            headers: Some(vec![("Authorization".into(), "Bearer secret".into())]),
            cookies: Some(vec![RsCookie {
                name: "session".into(),
                value: "secret".into(),
                ..Default::default()
            }]),
            json_body: Some(serde_json::json!({"token": "secret"})),
            thumbnail: Some(Box::new(RsRequest::from_url(
                "https://cdn.example/t?token=secret",
            ))),
            title: Some("A pack".into()),
            files: Some(vec![RsRequestFiles {
                name: "Film.mkv".into(),
                size: 9000,
                ..Default::default()
            }]),
            ..Default::default()
        };
        let shown = file_choice(&asked);
        assert_eq!(shown.files, asked.files);
        assert_eq!(shown.title.as_deref(), Some("A pack"));
        let json = serde_json::to_string(&shown).unwrap();
        assert!(!json.contains("secret"), "{json}");
    }

    #[test]
    fn a_failure_holding_a_request_says_only_what_its_answer_says() {
        use super::public_message;
        use crate::{error::RsError, model::error::Error};

        let request = RsRequest {
            url: "https://cdn.example/private?token=secret".into(),
            headers: Some(vec![("Authorization".into(), "Bearer secret".into())]),
            ..Default::default()
        };
        let kept = public_message(&RsError::Model(Error::LinkCantBeKept(request)));
        assert_eq!(
            kept,
            "This link can't be kept: no plugin can make it permanent"
        );
        let other = Error::ServiceError("the host is down".into(), None);
        assert!(public_message(&RsError::Model(other)).contains("the host is down"));
    }
}

#[cfg(test)]
mod give_media_ids_tests {
    use super::give_media_ids;
    use rs_plugin_common_interfaces::request::{RsGroupDownload, RsRequest};

    fn requests() -> Vec<RsRequest> {
        vec![
            RsRequest {
                media_id: Some("chosen-by-a-client".into()),
                ..RsRequest::from_url("https://files.example/a.jpg")
            },
            RsRequest::from_url("https://files.example/b.jpg"),
        ]
    }

    #[test]
    fn each_media_gets_an_id_of_the_server() {
        let mut files = RsGroupDownload {
            requests: requests(),
            ..Default::default()
        };
        let ids = give_media_ids(&mut files);
        assert_eq!(ids.len(), 2);
        assert_ne!(ids[0], ids[1]);
        assert_ne!(ids[0], "chosen-by-a-client", "a client's id is replaced");
        let given: Vec<String> = files
            .requests
            .iter()
            .filter_map(|r| r.media_id.clone())
            .collect();
        assert_eq!(given, ids);
    }

    #[test]
    fn an_album_is_one_media_its_first_request_s_id() {
        let mut files = RsGroupDownload {
            group: true,
            requests: requests(),
            ..Default::default()
        };
        let ids = give_media_ids(&mut files);
        assert_eq!(ids.len(), 1);
        assert_eq!(files.requests[0].media_id.as_ref(), Some(&ids[0]));
    }
}

#[cfg(test)]
mod blocker_download_tests {
    use super::*;
    use crate::{
        domain::{
            blocker::BlockedWorkKind,
            library::{LibraryType, ServerLibrary},
        },
        model::blockers::{Blockers, JobPrincipal, StoredBlocker, verify_need},
        routes::sse::SseEvent,
    };

    /// A controller with the library `library` (`source` at `root`), its blockers written.
    async fn controller(source: &str, root: &std::path::Path) -> ModelController {
        let mc = ModelController::for_tests("library").await;
        mc.start_blockers().await.unwrap();
        let library = ServerLibrary {
            id: "library".into(),
            name: "Library".into(),
            source: source.into(),
            root: Some(root.to_string_lossy().to_string()),
            kind: LibraryType::Photos,
            ..Default::default()
        };
        mc.store.add_library(library.clone()).await.unwrap();
        mc.cache_update_library(library).await;
        mc
    }

    /// The download failures told by events.
    fn failures(events: &mut tokio::sync::broadcast::Receiver<SseEvent>) -> Vec<String> {
        let mut failed = vec![];
        while let Ok(event) = events.try_recv() {
            if let SseEvent::UploadProgress(message) = event
                && let RsProgressType::Failed(message) = message.progress.kind
            {
                failed.push(message);
            }
        }
        failed
    }

    fn failed(message: &str) -> RsProgressType {
        RsProgressType::Failed(message.to_string())
    }

    /// The next end of a download told by events: its ids (upload, media) and its kind.
    async fn ended(
        events: &mut tokio::sync::broadcast::Receiver<SseEvent>,
    ) -> ((String, Option<String>), RsProgressType) {
        let next = async {
            loop {
                if let SseEvent::UploadProgress(message) = events.recv().await.unwrap()
                    && !matches!(
                        message.progress.kind,
                        RsProgressType::Download | RsProgressType::Transfert
                    )
                {
                    let progress = message.progress;
                    return ((progress.id, progress.media), progress.kind);
                }
            }
        };
        tokio::time::timeout(std::time::Duration::from_secs(20), next)
            .await
            .expect("an end is told")
    }

    /// The files under `root`, at any depth.
    fn files_under(root: &std::path::Path) -> Vec<std::path::PathBuf> {
        let mut files = vec![];
        let mut folders = vec![root.to_path_buf()];
        while let Some(folder) = folders.pop() {
            for entry in std::fs::read_dir(folder).unwrap().flatten() {
                match entry.file_type().unwrap().is_dir() {
                    true => folders.push(entry.path()),
                    false => files.push(entry.path()),
                }
            }
        }
        files
    }

    /// The blocker open in `mc`, as stored.
    async fn stored(mc: &ModelController) -> Vec<StoredBlocker> {
        mc.blockers_written().await;
        mc.store.get_blockers().await.unwrap()
    }

    #[tokio::test]
    async fn an_album_meeting_a_blocker_waits_as_a_whole_and_keeps_no_file() {
        let root = tempfile::tempdir().unwrap();
        let mc = controller("PathProvider", root.path()).await;
        // The server's reads see the check (a domain no other test uses).
        let need = verify_need("https://www.album-waiting.example/check").unwrap();
        Blockers::server().open(need.clone(), Blockers::server().seen());
        let request = |n: u32| RsRequest {
            status: RsRequestStatus::FinalPrivate,
            ..RsRequest::from_url(&format!("https://cdn.album-waiting.example/{n}.jpg"))
        };
        let mut files = RsGroupDownload {
            group: true,
            group_filename: Some("Album".into()),
            requests: vec![request(1), request(2)],
            ..Default::default()
        };
        files.requests[0].upload_id = Some("album-add".into());
        mc.give_media_ids("library", &mut files).await;
        let mut events = mc.sse_tx.subscribe();
        let error = mc
            .download_given("library", files.clone(), &ConnectedUser::ServerAdmin)
            .await
            .unwrap_err();
        assert_eq!(blocker_need(&error), Some(need.clone()));
        // Told once, under the ids of its first request.
        let waiting = "Waiting for an anti-bot check on album-waiting.example";
        let ids = ("album-add".to_string(), files.requests[0].media_id.clone());
        assert_eq!(ended(&mut events).await, (ids.clone(), failed(waiting)));
        // Nothing saved: no media, no partial ZIP.
        assert!(files_under(root.path()).is_empty());
        let store = mc.store.get_library_store("library").unwrap();
        let id = files.requests[0].media_id.clone().unwrap();
        assert!(store.get_media(&id, None).await.unwrap().is_none());
        // The album waits as a whole, run again as its user.
        let blockers = stored(&mc).await;
        assert_eq!(blockers.len(), 1);
        assert_eq!(blockers[0].need, need);
        assert_eq!(blockers[0].waiting.len(), 1);
        assert_eq!(blockers[0].waiting[0].work.kind, BlockedWorkKind::Download);
        assert_eq!(blockers[0].waiting[0].work.name.as_deref(), Some("Album"));
        assert_eq!(
            blockers[0].waiting[0].job,
            BlockedJob::Download {
                library: "library".into(),
                download: files.clone(),
                principal: JobPrincipal::ServerAdmin,
            }
        );
        // Its blocker dismissed, it fails once, under the same ids.
        mc.fail_download("library", &files, "Dismissed");
        assert_eq!(ended(&mut events).await, (ids, failed("Dismissed")));
        assert!(failures(&mut events).is_empty());
    }

    /// A server of two pictures, `/1.jpg` and `/2.jpg`; anything else is not found.
    async fn pictures() -> String {
        use axum::{Router, routing::get};
        let router = Router::new()
            .route("/1.jpg", get(|| async { b"one".to_vec() }))
            .route("/2.jpg", get(|| async { b"two".to_vec() }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, router).await });
        format!("http://{address}")
    }

    #[tokio::test]
    async fn an_album_tells_its_end_under_the_id_of_its_first_request() {
        let root = tempfile::tempdir().unwrap();
        let mc = controller("PathProvider", root.path()).await;
        let mut events = mc.sse_tx.subscribe();
        let server = pictures().await;
        let album = |files: [&str; 2]| {
            let mut requests = files.map(|file| RsRequest {
                status: RsRequestStatus::FinalPrivate,
                ..RsRequest::from_url(&format!("{server}/{file}"))
            });
            requests[0].upload_id = Some("add".into());
            RsGroupDownload {
                group: true,
                group_filename: Some("Album".into()),
                requests: requests.to_vec(),
                ..Default::default()
            }
        };

        let mut files = album(["1.jpg", "2.jpg"]);
        mc.give_media_ids("library", &mut files).await;
        let id = files.requests[0].media_id.clone();
        let added = mc
            .download_given("library", files, &ConnectedUser::ServerAdmin)
            .await
            .unwrap();
        assert_eq!(added.len(), 1);
        assert_eq!(
            ended(&mut events).await,
            (("add".to_string(), id), RsProgressType::Finished)
        );

        // None of its files can be read: it fails, no empty album is saved.
        let kept = files_under(root.path()).len();
        let mut files = album(["3.jpg", "4.jpg"]);
        mc.give_media_ids("library", &mut files).await;
        let id = files.requests[0].media_id.clone().unwrap();
        mc.download_given("library", files, &ConnectedUser::ServerAdmin)
            .await
            .unwrap_err();
        let (ids, end) = ended(&mut events).await;
        assert_eq!(ids, ("add".to_string(), Some(id.clone())));
        assert!(matches!(end, RsProgressType::Failed(_)));
        assert_eq!(files_under(root.path()).len(), kept);
        let store = mc.store.get_library_store("library").unwrap();
        assert!(store.get_media(&id, None).await.unwrap().is_none());
    }

    #[tokio::test]
    async fn a_request_meeting_a_blocker_waits_for_it() {
        let root = tempfile::tempdir().unwrap();
        let mc = controller("PathProvider", root.path()).await;
        let mut events = mc.sse_tx.subscribe();
        let need = verify_need("https://www.a.example/check").unwrap();
        mc.blockers.open(need.clone(), mc.blockers.seen());
        let mut files = RsGroupDownload {
            requests: vec![RsRequest::from_url("https://cdn.a.example/video/1")],
            ..Default::default()
        };
        mc.give_media_ids("library", &mut files).await;
        let error = mc
            .download_given("library", files, &ConnectedUser::ServerAdmin)
            .await
            .unwrap_err();
        assert_eq!(blocker_need(&error), Some(need.clone()));
        assert_eq!(
            failures(&mut events),
            vec!["Waiting for an anti-bot check on a.example".to_string()]
        );
        let blockers = stored(&mc).await;
        assert_eq!(blockers.len(), 1);
        assert!(matches!(
            &blockers[0].waiting[0].job,
            BlockedJob::Download { download, principal: JobPrincipal::ServerAdmin, .. }
                if !download.group && download.requests.len() == 1
        ));
        assert!(files_under(root.path()).is_empty());
    }

    #[tokio::test]
    async fn a_virtual_link_meeting_a_blocker_waits_and_stores_nothing() {
        let root = tempfile::tempdir().unwrap();
        let mc = controller("virtual", root.path()).await;
        let mut events = mc.sse_tx.subscribe();
        let need = verify_need("https://www.a.example/check").unwrap();
        mc.blockers.open(need.clone(), mc.blockers.seen());
        let mut files = RsGroupDownload {
            requests: vec![RsRequest {
                permanent: true,
                ..RsRequest::from_url("https://cdn.a.example/video/1")
            }],
            ..Default::default()
        };
        mc.give_media_ids("library", &mut files).await;
        let id = files.requests[0].media_id.clone().unwrap();
        let error = mc
            .download_given("library", files, &ConnectedUser::ServerAdmin)
            .await
            .unwrap_err();
        assert_eq!(blocker_need(&error), Some(need.clone()));
        let failed = failures(&mut events);
        assert_eq!(
            failed,
            vec!["Waiting for an anti-bot check on a.example".to_string()]
        );
        let store = mc.store.get_library_store("library").unwrap();
        assert!(store.get_media(&id, None).await.unwrap().is_none());
        let blockers = stored(&mc).await;
        assert_eq!(blockers.len(), 1);
        assert_eq!(blockers[0].waiting.len(), 1);
    }

    #[tokio::test]
    async fn a_download_of_a_share_token_never_waits() {
        let root = tempfile::tempdir().unwrap();
        let mc = controller("virtual", root.path()).await;
        let need = verify_need("https://www.a.example/check").unwrap();
        mc.blockers.open(need.clone(), mc.blockers.seen());
        let share = ConnectedUser::Share(crate::tools::auth::ClaimsLocal {
            cr: "c".into(),
            kind: crate::tools::auth::ClaimsLocalType::File("library".into(), "m".into()),
            exp: u64::MAX,
        });
        let files = RsGroupDownload {
            requests: vec![RsRequest {
                permanent: true,
                ..RsRequest::from_url("https://cdn.a.example/video/1")
            }],
            ..Default::default()
        };
        let _ = mc.download_given("library", files, &share).await;
        // It can't be run again as its user: it joined nothing.
        assert!(stored(&mc).await[0].waiting.is_empty());
    }
}

#[cfg(test)]
mod ctr_nonce_tests {
    use super::*;

    /// The size and hash kept are those of the file itself: the same file twice has the same
    /// hash, though encrypted differently each time.
    #[tokio::test]
    async fn an_encrypted_file_keeps_the_size_and_hash_of_the_plain_one() {
        let root = tempfile::tempdir().unwrap();
        let storage = PathProvider::new_for_local(root.path().to_path_buf());
        let key = [7u8; 32];
        let plain = b"the same photo".repeat(200_000);
        let hash = format!("{:x}", Sha256::digest(&plain));
        for name in ["first", "second"] {
            let (source, file) = storage.writer(name, None, None).await.unwrap();
            let mut file = CtrEncryptWriter::new(file, &key).unwrap();
            file.write_all(&plain).await.unwrap();
            file.shutdown().await.unwrap();
            let source = source.await.unwrap().unwrap();
            let mut infos = MediaForUpdate::default();
            fill_plain_infos(&storage, &source, Some(&key), &mut infos)
                .await
                .unwrap();
            assert_eq!(infos.size, Some(plain.len() as u64));
            assert_eq!(infos.md5.as_deref(), Some(hash.as_str()));

            // Without a key, those of the stored file, as before.
            fill_plain_infos(&storage, &source, None, &mut infos)
                .await
                .unwrap();
            assert_eq!(infos.size, Some(plain.len() as u64 + CTR_NONCE_SIZE));
            assert_ne!(infos.md5.as_deref(), Some(hash.as_str()));
        }
    }
    use axum::{Router, http::HeaderMap, http::StatusCode, response::IntoResponse, routing::get};
    use std::sync::{Arc, Mutex};

    /// The nonce of a file behind a request (a plugin's source) is read with a range of
    /// its 16 bytes, never by asking the whole file.
    #[tokio::test]
    async fn the_nonce_of_a_request_is_one_ranged_read() {
        let asked: Arc<Mutex<Vec<Option<String>>>> = Arc::default();
        let file: Vec<u8> = (0..=255u8).cycle().take(64 * 1024).collect();
        let router = Router::new().route(
            "/file",
            get({
                let asked = asked.clone();
                let file = file.clone();
                move |headers: HeaderMap| async move {
                    let range = headers
                        .get("range")
                        .and_then(|v| v.to_str().ok())
                        .map(str::to_string);
                    asked.lock().unwrap().push(range.clone());
                    match range.as_deref() {
                        Some("bytes=0-15") => (
                            StatusCode::PARTIAL_CONTENT,
                            [("content-range", format!("bytes 0-15/{}", file.len()))],
                            file[..16].to_vec(),
                        )
                            .into_response(),
                        _ => (StatusCode::OK, file).into_response(),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });

        assert_eq!(ctr_nonce_range().resolve(1000), Some((0, 15)));
        let read = SourceRead::Request(RsRequest {
            url,
            status: RsRequestStatus::FinalPrivate,
            ..Default::default()
        });
        let nonce = read_ctr_nonce(read, "library", None).await.unwrap();
        assert_eq!(nonce.as_slice(), &file[..16]);
        assert_eq!(*asked.lock().unwrap(), [Some("bytes=0-15".to_string())]);
    }
}

/// The percent of `source`'s size the file `converted` saves (negative when larger);
/// `None` when either can't be read.
async fn file_gain(
    source: impl AsRef<std::path::Path>,
    converted: impl AsRef<std::path::Path>,
) -> Option<f32> {
    let source = tokio::fs::metadata(source).await.ok()?.len();
    let converted = tokio::fs::metadata(converted).await.ok()?.len();
    (source > 0).then(|| ((1.0 - converted as f64 / source as f64) * 100.0) as f32)
}
