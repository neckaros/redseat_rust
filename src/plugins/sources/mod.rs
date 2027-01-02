use crate::plugins::url::read_by_ytdlp;
use async_recursion::async_recursion;
use axum::{async_trait, body::Body, extract::Request, response::IntoResponse};
use bytes::Bytes;
use futures::{Future, Stream, StreamExt, TryStreamExt, future::BoxFuture};
use http::HeaderValue;
use hyper::{HeaderMap, header};
use mime::{APPLICATION_OCTET_STREAM, Mime};
use nanoid::nanoid;
use path_provider::PathProvider;
use reqwest::RequestBuilder;
use rs_plugin_common_interfaces::domain::request_processing::MediaReadiness;
use rs_plugin_common_interfaces::request::{RsCookie, RsCookies, RsRequest, RsRequestStatus};
use serde::{Deserialize, Serialize};
use std::{
    fmt::{self, Debug},
    fs::{remove_dir, remove_dir_all, remove_file},
    io,
    path::PathBuf,
    pin::Pin,
    str::FromStr,
    sync::Arc,
    time::Duration,
};
use tokio::{
    fs::File,
    io::{AsyncRead, AsyncSeek, AsyncWrite, AsyncWriteExt, BufReader, copy},
    sync::{Mutex, OwnedRwLockReadGuard, mpsc::Sender},
    time::sleep,
};

use crate::{
    domain::{
        backup::Backup,
        library::{self, LibraryStorage, ServerLibrary},
        media::MediaForUpdate,
        progress::{RsProgress, RsProgressCallback},
    },
    error::RsResult,
    model::{ModelController, error::Error, users::ConnectedUser},
    routes::mw_range::RangeDefinition,
    server::get_server_file_path_array,
    tools::{
        file_tools::get_mime_from_filename,
        video_tools::ytdl::{ProgressStreamItem, download_kept},
    },
};
use tokio_util::io::{ReaderStream, StreamReader};

use self::error::{SourcesError, SourcesResult};

pub mod async_reader_progress;
pub mod error;
pub mod path_provider;
pub mod plugin_provider;
#[cfg(test)]
pub mod test_remote;
pub mod virtual_provider;

pub type AsyncReadPinBox = Pin<Box<dyn AsyncRead + Send + Sync>>;

/// True when [`Source::remove`] failed only because the file is already gone.
pub fn is_missing_file_error(error: &crate::Error) -> bool {
    match error {
        crate::Error::Io(error) => error.kind() == std::io::ErrorKind::NotFound,
        crate::Error::Source(SourcesError::NotFound(_)) => true,
        _ => false,
    }
}

/// Whether a media was refused as its file is another media's already.
fn is_file_of_another_media(error: &crate::Error) -> bool {
    use rusqlite::{Error::SqliteFailure, ffi::SQLITE_CONSTRAINT_UNIQUE};
    matches!(
        error,
        crate::Error::Model(Error::TokioRusqlite(tokio_rusqlite::Error::Rusqlite(
            SqliteFailure(failure, Some(message)),
        ))) if failure.extended_code == SQLITE_CONSTRAINT_UNIQUE && message.contains("medias.source")
    )
}

/// The user agent of the server's reads (and of the plugins' `rs_http_request` calls)
/// to a host without a session, when the request has none.
pub const DEFAULT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/123.0.0.0 Safari/537.36";

const STREAM_BUFFER_SIZE: usize = 4 * 1024 * 1024;
// This is an idle timeout, not a limit on the total duration of a large transfer.
pub(super) const TRANSFER_IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

pub(super) fn streaming_http_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder()
        .connect_timeout(Duration::from_secs(30))
        .read_timeout(TRANSFER_IDLE_TIMEOUT)
        .build()
}

pub trait AsyncSeekableWrite: AsyncWrite + AsyncSeek + Send {}

impl<T> AsyncSeekableWrite for T where T: AsyncWrite + AsyncSeek + Send {}

pub type BoxAsyncSeekableWrite = Box<dyn AsyncSeekableWrite + Unpin + Send>;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct RangeResponse {
    pub size: Option<u64>,
    pub start: Option<u64>,
    pub end: Option<u64>,
}
impl FromStr for RangeResponse {
    type Err = crate::error::Error;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let string = s.replace("bytes ", "");
        let splits: Vec<_> = string.split("/").collect();
        let range = splits
            .get(0)
            .ok_or(crate::Error::Error(
                "Unable to parse header range".to_owned(),
            ))?
            .split("-")
            .collect::<Vec<&str>>();
        let start: Option<u64> = range.get(0).and_then(|s| s.parse().ok());
        let end: Option<u64> = range.get(1).and_then(|s| s.parse().ok());

        let size: Option<u64> = splits.get(1).and_then(|s| s.parse().ok());

        Ok(RangeResponse { size, start, end })
    }
}

impl RangeResponse {
    /// The same range seen from `offset` bytes into the file, for a part of it served
    /// as a whole (see `RangeDefinition::within`).
    pub fn relative_to(&self, offset: u64) -> RangeResponse {
        RangeResponse {
            size: self.size.map(|size| size.saturating_sub(offset)),
            start: self.start.map(|start| start.saturating_sub(offset)),
            end: self.end.map(|end| end.saturating_sub(offset)),
        }
    }

    pub fn header_value(&self) -> String {
        format!(
            "bytes {}-{}/{}",
            self.start.unwrap_or(0),
            self.end.unwrap_or(self.size.unwrap_or(1) - 1),
            self.size.unwrap_or(0)
        )
    }
}

pub struct FileBufferResult {
    pub buffer: Vec<u8>,
    pub size: Option<u64>,
    pub range: Option<RangeResponse>,
    pub mime: Option<String>,
    pub name: Option<String>,
    pub cleanup: Option<Box<dyn Cleanup>>,
}

pub struct FileStreamResult<T: Sized + AsyncRead + Sync + Send> {
    pub stream: T,
    pub size: Option<u64>,
    pub accept_range: bool,
    pub range: Option<RangeResponse>,
    pub mime: Option<String>,
    pub name: Option<String>,
    pub cleanup: Option<Box<dyn Cleanup>>,
}

#[async_trait]
pub trait Cleanup: Send + Debug {}

#[derive(Debug)]
pub struct CleanupFiles {
    pub paths: Vec<PathBuf>,
}
impl Cleanup for CleanupFiles {}
impl Drop for CleanupFiles {
    fn drop(&mut self) {
        for path in &self.paths {
            if path.is_dir() {
                let d = remove_dir_all(path);
                if let Err(error) = d {
                    println!("error: {:?}", error);
                }
            } else {
                let _ = remove_file(path);
            }
        }
    }
}

// impl<T: Sized + AsyncRead + Send> FileStreamResult<T> {
//     pub async fn from_path(path: &PathBuf) -> RsResult<Self> {
//         let source = tokio::fs::File::open(&path).await?;

//         Ok(FileStreamResult {
//             stream: source,
//             size: todo!(),
//             range: todo!(),
//             mime: todo!(),
//             name: todo!(),
//         })
//     }
// }

impl<T: Sized + AsyncRead + Send + Sync> FileStreamResult<T> {
    pub fn hearders(&self) -> SourcesResult<HeaderMap> {
        let mut headers = HeaderMap::new();
        let mime = self.mime.clone();
        headers.insert(
            header::CONTENT_TYPE,
            mime.unwrap_or("application/octet-stream".to_owned())
                .parse()
                .map_err(|_| SourcesError::Error)?,
        );
        if let Some(name) = self.name.clone() {
            headers.insert(
                header::CONTENT_DISPOSITION,
                format!("attachment; filename={:?}", name)
                    .parse()
                    .map_err(|_| SourcesError::Error)?,
            );
        }
        if let Some(size) = self.size.clone() {
            headers.insert(
                header::CONTENT_LENGTH,
                size.to_string().parse().map_err(|_| SourcesError::Error)?,
            );
        }
        headers.append(
            header::ACCEPT_RANGES,
            "bytes".parse().map_err(|_| SourcesError::Error)?,
        );

        if let Some(range) = &self.range {
            headers.append(
                header::CONTENT_RANGE,
                range
                    .header_value()
                    .parse()
                    .map_err(|_| SourcesError::Error)?,
            );
        }

        Ok(headers)
    }
}

#[derive(Debug)]
pub enum SourceRead {
    Stream(FileStreamResult<AsyncReadPinBox>),
    //Buffer(FileBufferResult),
    Request(RsRequest),
    Guarded(Box<SourceRead>, Arc<OwnedRwLockReadGuard<()>>),
}

impl SourceRead {
    pub fn filename(&self) -> Option<String> {
        match self {
            SourceRead::Stream(s) => s.name.clone(),
            SourceRead::Request(r) => r.filename_or_extract_from_url(),
            SourceRead::Guarded(source, _) => source.filename(),
        }
    }

    pub fn size(&self) -> Option<u64> {
        match self {
            SourceRead::Stream(s) => s.size,
            SourceRead::Request(r) => r.size,
            SourceRead::Guarded(source, _) => source.size(),
        }
    }

    pub fn mimetype(&self) -> Option<String> {
        match self {
            SourceRead::Stream(s) => s.mime.clone(),
            SourceRead::Request(r) => r.mime.clone(),
            SourceRead::Guarded(source, _) => source.mimetype(),
        }
    }

    /// The request to read, through a maintenance guard (`GuardedSource` wraps every
    /// request of the model's sources): keep `self` while using it, the guard with it.
    pub fn request(&self) -> Option<&RsRequest> {
        match self {
            SourceRead::Stream(_) => None,
            SourceRead::Request(request) => Some(request),
            SourceRead::Guarded(source, _) => source.request(),
        }
    }
}

impl Debug for FileStreamResult<AsyncReadPinBox> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("FileStreamResult")
            .field("size", &self.size)
            .field("accept_range", &self.accept_range)
            .field("range", &self.range)
            .field("mime", &self.mime)
            .field("name", &self.name)
            .field("cleanup", &self.cleanup)
            .finish()
    }
}

type FuncResult = dyn Future<Output = crate::model::error::Result<RsRequest>>;

pub trait RsRequestHeader {
    fn add_request_headers(
        self,
        request: &RsRequest,
        range: &Option<RangeDefinition>,
    ) -> RsResult<RequestBuilder>;
}
impl RsRequestHeader for RequestBuilder {
    fn add_request_headers(
        self,
        request: &RsRequest,
        range: &Option<RangeDefinition>,
    ) -> RsResult<Self> {
        // A host whose anti-bot check is awaited is not asked: the read waits for it.
        if let Some(need) = crate::model::blockers::Blockers::server().verify_blocking(&request.url)
        {
            return Err(Error::Blocked(need).into());
        }
        // The server's session of the link's host, when it has one: its cookies with the
        // request's own, its user agent instead of any other.
        let request: &RsRequest = &crate::model::site_sessions::with_site_session(request);
        let mut headers = reqwest::header::HeaderMap::new();
        // Only the cookies of the request's link (a manifest's fallback can be on
        // another host).
        let target = reqwest::Url::parse(&request.url).ok();
        let cookies: Option<Vec<RsCookie>> = request.cookies.as_ref().map(|cookies| {
            cookies
                .iter()
                .filter(|cookie| cookie_goes_to(cookie, target.as_ref()))
                .cloned()
                .collect()
        });
        if let Some(cookies) = cookies.filter(|cookies| !cookies.is_empty()) {
            let (key, value) = cookies.headers();
            headers.insert(
                reqwest::header::HeaderName::from_lowercase(key.to_lowercase().as_bytes())
                    .map_err(|_| Error::UnableToFormatHeaders)?,
                reqwest::header::HeaderValue::from_str(&value)
                    .map_err(|_| Error::UnableToFormatHeaders)?,
            );
        }
        for (key, value) in request.headers.as_ref().unwrap_or(&vec![]) {
            headers.insert(
                reqwest::header::HeaderName::from_lowercase(key.to_lowercase().as_bytes())
                    .map_err(|_| Error::UnableToFormatHeaders)?,
                reqwest::header::HeaderValue::from_str(value)
                    .map_err(|_| Error::UnableToFormatHeaders)?,
            );
        }
        //println!("Headers for request builder {:?}", headers);

        if let Some(referer) = &request.referer {
            headers.insert(
                reqwest::header::REFERER,
                reqwest::header::HeaderValue::from_str(referer)
                    .map_err(|_| Error::UnableToFormatHeaders)?,
            );
        }
        if let Some(range) = range {
            let (key, val) = range.header();
            headers.insert(key, val);
        }
        if !headers.contains_key(reqwest::header::USER_AGENT) {
            headers.insert(
                reqwest::header::USER_AGENT,
                reqwest::header::HeaderValue::from_static(DEFAULT_USER_AGENT),
            );
        }
        let request = self.headers(headers);
        Ok(request)
    }
}

/// Whether the cookie is sent to `url`: one without a domain always (a plugin's cookies
/// for its links), one with a domain only to that host and its subdomains (a leading dot
/// changes nothing, nor a trailing one on either side), a secure one only over https.
pub fn cookie_goes_to(cookie: &RsCookie, url: Option<&reqwest::Url>) -> bool {
    let without_trailing_dot = |name: &str| {
        let name = name.trim();
        name.strip_suffix('.').unwrap_or(name).to_ascii_lowercase()
    };
    let domain = without_trailing_dot(cookie.domain.trim().trim_start_matches('.'));
    if domain.is_empty() {
        return true;
    }
    let Some(url) = url else {
        return false;
    };
    let host = without_trailing_dot(url.host_str().unwrap_or_default());
    let host_matches = host == domain || host.ends_with(&format!(".{domain}"));
    host_matches && (!cookie.secure || url.scheme() == "https")
}

/// What reading a private request takes: yt-dlp (a page, a playlist), or the answer of
/// its link (a file, or the host's error).
enum PrivateRead {
    Ytdlp,
    Answer(reqwest::Response),
}

/// Whether yt-dlp reads what the link answered: a page or a playlist
/// ([`read_by_ytdlp`]), never an error page (the host's answer, forwarded).
fn answered_for_ytdlp(url: &str, status: reqwest::StatusCode, content_type: Option<&str>) -> bool {
    status.is_success() && read_by_ytdlp(url, content_type)
}

/// Whether a ranged answer that isn't a success is asked again without the range: a
/// page or a playlist can't answer a range of the video yt-dlp reads from it (a 416).
/// Not a 429: asking again would only add to it.
fn asks_again_without_range(range: &Option<RangeDefinition>, status: reqwest::StatusCode) -> bool {
    range.is_some() && !status.is_success() && status != reqwest::StatusCode::TOO_MANY_REQUESTS
}

/// What reading a private request (`finalPrivate`, no manifest) takes. The client's
/// range is of the file it reads: a download of the request going on or kept answers it
/// (no link opened), and a ranged answer that isn't a success is asked again without
/// the range to know what the link is ([`asks_again_without_range`]).
async fn private_read(
    request: &RsRequest,
    range: &Option<RangeDefinition>,
) -> RsResult<PrivateRead> {
    if range.is_some() && download_kept(request) {
        return Ok(PrivateRead::Ytdlp);
    }
    let for_ytdlp = |answer: &reqwest::Response| {
        answered_for_ytdlp(
            &request.url,
            answer.status(),
            answer
                .headers()
                .get(reqwest::header::CONTENT_TYPE)
                .and_then(|h| h.to_str().ok()),
        )
    };
    let client = streaming_http_client()?;
    let answer = client
        .get(request.url.clone())
        .add_request_headers(request, range)?
        .send()
        .await?;
    if for_ytdlp(&answer) {
        return Ok(PrivateRead::Ytdlp);
    }
    if asks_again_without_range(range, answer.status()) {
        let whole = client
            .get(request.url.clone())
            .add_request_headers(request, &None)?
            .send()
            .await?;
        if for_ytdlp(&whole) {
            return Ok(PrivateRead::Ytdlp);
        }
    }
    Ok(PrivateRead::Answer(answer))
}

/// How many times in a row the rest of a file whose body its host cut is asked for, no
/// byte coming in between.
const RESUMES_IN_A_ROW: u32 = 5;

/// Where an answer's body sits in its file, to ask for the rest once its host cuts it:
/// its first and last byte (never the last `u64`), its file's total size when known, and
/// the `If-Range` that asks for the rest of that same file only (its strong ETag, quoted,
/// else its Last-Modified, not empty).
#[derive(Debug, Clone, PartialEq)]
struct BodyRange {
    start: u64,
    end: u64,
    total: Option<u64>,
    validator: Option<HeaderValue>,
}

impl BodyRange {
    /// Of a successful answer: a whole file (200) of a known length, or a range (206)
    /// its `Content-Range` places, its `Content-Length` that range's. `None` for any
    /// other: an answer of unknown length, or a compressed one (its bytes aren't the
    /// file's). reqwest takes away the `Content-Encoding` and the `Content-Length` of an
    /// answer it decompresses: without its length, such an answer is never placed.
    fn of(status: reqwest::StatusCode, headers: &reqwest::header::HeaderMap) -> Option<Self> {
        use reqwest::header::{CONTENT_ENCODING, CONTENT_LENGTH, ETAG, LAST_MODIFIED};
        if (headers.get_all(CONTENT_ENCODING).iter()).any(|encoding| encoding != "identity") {
            return None;
        }
        let length: u64 = headers.get(CONTENT_LENGTH)?.to_str().ok()?.parse().ok()?;
        let (start, end, total) = match status {
            reqwest::StatusCode::OK => (0, length.checked_sub(1)?, Some(length)),
            reqwest::StatusCode::PARTIAL_CONTENT => {
                let range = headers.get(reqwest::header::CONTENT_RANGE)?.to_str().ok()?;
                let range = RangeResponse::from_str(range).ok()?;
                let (start, end) = (range.start?, range.end?);
                if end.checked_sub(start)?.checked_add(1)? != length {
                    return None;
                }
                (start, end, range.size)
            }
            _ => return None,
        };
        let strong = |tag: &&HeaderValue| {
            let tag = tag.as_bytes();
            tag.len() >= 2 && tag.starts_with(b"\"") && tag.ends_with(b"\"")
        };
        let validator = (headers.get(ETAG).filter(strong))
            .or_else(|| headers.get(LAST_MODIFIED).filter(|date| !date.is_empty()))
            .cloned();
        (end < u64::MAX).then_some(BodyRange {
            start,
            end,
            total,
            validator,
        })
    }

    /// Whether an answer to the rest asked from byte `at` is that rest of the same file:
    /// a range (206) from `at` to the same end, of the same total size when both say it,
    /// and of the same validator when it says one (a host ignoring `If-Range` answers the
    /// range of a changed file with its new one).
    fn continued_by(
        &self,
        at: u64,
        status: reqwest::StatusCode,
        headers: &reqwest::header::HeaderMap,
    ) -> bool {
        status == reqwest::StatusCode::PARTIAL_CONTENT
            && BodyRange::of(status, headers).is_some_and(|rest| {
                rest.start == at
                    && rest.end == self.end
                    && (self.total.is_none() || rest.total.is_none() || rest.total == self.total)
                    && (rest.validator.is_none() || rest.validator == self.validator)
            })
    }
}

/// The rest of `range`'s file from byte `at`, asked as `request` was: `Ok(None)` when its
/// host answers anything else ([`BodyRange::continued_by`]), an error when it couldn't be
/// asked (worth asking again).
async fn ask_rest(
    request: &RsRequest,
    range: &BodyRange,
    at: u64,
) -> Result<Option<reqwest::Response>, reqwest::Error> {
    let rest = Some(RangeDefinition {
        start: Some(at),
        end: Some(range.end),
    });
    let Ok(mut asked) = streaming_http_client()?
        .get(request.url.clone())
        .add_request_headers(request, &rest)
    else {
        return Ok(None);
    };
    if let Some(validator) = &range.validator {
        asked = asked.header(reqwest::header::IF_RANGE, validator.clone());
    }
    let answer = asked.send().await?;
    Ok((range.continued_by(at, answer.status(), answer.headers())).then_some(answer))
}

/// The body of `answer`, the file `request`'s link answered. A body its host cuts (the
/// connection closed or idle before its last byte) goes on with the rest of the file,
/// asked from the byte where it stopped ([`ask_rest`]), up to [`RESUMES_IN_A_ROW`] times
/// with no byte coming in between; past them, or once its host answers anything but that
/// rest, the cut's error ends it. A body that ends before its last byte, even cleanly, is
/// cut; one that goes past it fails. An answer that can't be placed in its file ([`BodyRange::of`]), or that has no
/// validator to ask for the rest of that same file only (without, a file changed at the
/// same size would be joined to the old one), is its body only.
fn resuming_body(request: RsRequest, answer: reqwest::Response) -> AsyncReadPinBox {
    let range = BodyRange::of(answer.status(), answer.headers());
    let Some(range) = range.filter(|range| range.validator.is_some()) else {
        let body = (answer.bytes_stream()).map_err(io::Error::other);
        return Box::pin(StreamReader::new(body));
    };
    // Read in a task of its own, the rest asked there: the reader stays `Sync`. A reader
    // dropped ends the task at once, whatever it waits for.
    let (tx, rx) = tokio::sync::mpsc::channel::<io::Result<Bytes>>(4);
    tokio::spawn(async move {
        let mut body = answer.bytes_stream().boxed();
        let mut at = range.start;
        let mut in_a_row = 0;
        loop {
            let next = tokio::select! {
                _ = tx.closed() => return,
                next = body.next() => next,
            };
            let mut cut = match next {
                None if at > range.end => return,
                None => io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    format!("the body ended at byte {at} of {}", range.end + 1),
                ),
                Some(Ok(chunk)) => {
                    // `at` is at most `range.end + 1`, which is no overflow.
                    if chunk.len() as u64 > range.end + 1 - at {
                        let past = format!("the body went past its last byte {}", range.end);
                        let _ = tx
                            .send(Err(io::Error::new(io::ErrorKind::InvalidData, past)))
                            .await;
                        return;
                    }
                    if !chunk.is_empty() {
                        at += chunk.len() as u64;
                        in_a_row = 0;
                    }
                    if tx.send(Ok(chunk)).await.is_err() {
                        return;
                    }
                    continue;
                }
                Some(Err(error)) => io::Error::other(error),
            };
            body = loop {
                if in_a_row >= RESUMES_IN_A_ROW || at > range.end || tx.is_closed() {
                    let _ = tx.send(Err(cut)).await;
                    return;
                }
                in_a_row += 1;
                let asked = tokio::select! {
                    _ = tx.closed() => return,
                    asked = async {
                        sleep(Duration::from_secs(in_a_row.into())).await;
                        ask_rest(&request, &range, at).await
                    } => asked,
                };
                match asked {
                    Ok(Some(rest)) => {
                        crate::tools::log::log_info(
                            crate::tools::log::LogServiceType::Source,
                            format!(
                                "Resumed {} at byte {at} of {}: {cut}",
                                request.url,
                                range.end + 1
                            ),
                        );
                        break rest.bytes_stream().boxed();
                    }
                    Ok(None) => {
                        let _ = tx.send(Err(cut)).await;
                        return;
                    }
                    Err(error) => cut = io::Error::other(error),
                }
            };
        }
    });
    Box::pin(StreamReader::new(
        tokio_stream::wrappers::ReceiverStream::new(rx),
    ))
}

impl SourceRead {
    #[async_recursion]
    pub async fn into_reader(
        self,
        library_id: Option<&str>,
        range: Option<RangeDefinition>,
        progress: Option<Sender<RsProgress>>,
        mc: Option<(ModelController, &ConnectedUser)>,
        retry: Option<u16>,
    ) -> RsResult<FileStreamResult<AsyncReadPinBox>> {
        //println!("into_reader");
        match self {
            SourceRead::Stream(reader) => Ok(reader),
            SourceRead::Guarded(source, guard) => {
                let mut reader = source
                    .into_reader(library_id, range, progress, mc, retry)
                    .await?;
                reader.stream = Box::pin(GuardedReader {
                    inner: reader.stream,
                    _guard: guard,
                });
                Ok(reader)
            }
            SourceRead::Request(request) => {
                //println!("into_reader req {:?}", request);
                match request.status {
                    // A streaming manifest: yt-dlp reads it, its link is never opened here.
                    RsRequestStatus::FinalPrivate | RsRequestStatus::FinalPublic
                        if request.manifest.is_some() =>
                    {
                        let Some((mc, user)) = mc else {
                            return Err(
                                Error::RequestNeedsModelControllerForResolution(request).into()
                            );
                        };
                        mc.parse_request(request, range.clone(), progress.clone())
                            .await?
                            .into_reader(library_id, range, progress, Some((mc, user)), None)
                            .await
                    }
                    RsRequestStatus::FinalPrivate | RsRequestStatus::FinalPublic => {
                        // A page or a playlist: yt-dlp reads it, never streamed as a file.
                        let r = match private_read(&request, &range).await? {
                            PrivateRead::Answer(r) => r,
                            PrivateRead::Ytdlp => {
                                let Some((mc, user)) = mc else {
                                    return Err(Error::RequestNeedsModelControllerForResolution(
                                        request,
                                    )
                                    .into());
                                };
                                return mc
                                    .parse_request(request, range.clone(), progress.clone())
                                    .await?
                                    .into_reader(
                                        library_id,
                                        range,
                                        progress,
                                        Some((mc, user)),
                                        None,
                                    )
                                    .await;
                            }
                        };
                        if !r.status().is_success() {
                            if r.status().as_u16() == 429 && retry.unwrap_or_default() < 5 {
                                sleep(Duration::from_millis((retry.unwrap_or(1) as u64) * 1000))
                                    .await;
                                println!(
                                    "Retrying request into reader {}",
                                    retry.unwrap_or_default()
                                );
                                return SourceRead::Request(request)
                                    .into_reader(
                                        library_id,
                                        range.clone(),
                                        progress.clone(),
                                        mc,
                                        Some(retry.unwrap_or_default() + 1),
                                    )
                                    .await;
                            }
                            if r.status() == reqwest::StatusCode::NOT_FOUND {
                                return Err(SourcesError::NotFound(None).into());
                            }
                            return Err(Error::ServiceError(
                                "Unable to convert request to reader".to_string(),
                                Some(format!("HTTP Error code: {:?}", r.status())),
                            )
                            .into());
                        }
                        // The request asks again for the rest of a body its host cuts.
                        let asked = request.clone();
                        let result_headers: &reqwest::header::HeaderMap = r.headers();
                        let accept_range =
                            result_headers.get(reqwest::header::ACCEPT_RANGES).is_some();
                        let range_response = if let Some(range) =
                            result_headers.get(reqwest::header::CONTENT_RANGE)
                        {
                            RangeResponse::from_str(range.to_str().map_err(|_| {
                                crate::Error::Error("Unable to get range header".to_owned())
                            })?)
                            .ok()
                        } else {
                            None
                        };
                        let size = if let Some(value) = result_headers
                            .get(reqwest::header::CONTENT_LENGTH)
                            .and_then(|l| l.to_str().ok())
                            .and_then(|s| s.parse::<u64>().ok())
                        {
                            Some(value)
                        } else {
                            request.size
                        };
                        let mime = if let Some(value) = result_headers
                            .get(reqwest::header::CONTENT_TYPE)
                            .and_then(|h| h.to_str().ok())
                        {
                            if value == "application/octet-stream" {
                                if request.mime.is_some()
                                    && request.mime != Some("application/octet-stream".to_string())
                                {
                                    request.mime
                                } else if let Some(filename) =
                                    &request.filename_or_extract_from_url()
                                {
                                    get_mime_from_filename(filename)
                                } else {
                                    None
                                }
                            } else {
                                Some(value.to_owned())
                            }
                        } else if request.mime.is_some()
                            && request.mime != Some("application/octet-stream".to_string())
                        {
                            request.mime
                        } else if let Some(filename) = &request.filename_or_extract_from_url() {
                            println!("extract requested mime!! {}", filename);
                            get_mime_from_filename(filename)
                        } else {
                            None
                        };

                        let name = request.filename.clone();
                        Ok(FileStreamResult {
                            stream: resuming_body(asked, r),
                            accept_range,
                            size,
                            range: range_response,
                            mime,
                            name,
                            cleanup: None,
                        })
                    }
                    // Not final yet: what reading it takes, then read that.
                    _ => {
                        let request = processable(request)?;
                        let Some((mc, user)) = mc else {
                            return Err(
                                Error::RequestNeedsModelControllerForResolution(request).into()
                            );
                        };
                        let Some(library_id) = library_id else {
                            return Err(Error::RequestNeedsLibraryIdForResolution(request).into());
                        };
                        let processed = mc
                            .exec_file_request(request, library_id, progress.clone(), user)
                            .await?;
                        still_needs_file(&processed)?;
                        processed
                            .into_reader(Some(library_id), range, progress, Some((mc, user)), None)
                            .await
                    }
                }
            }
        }
    }

    #[async_recursion]
    pub async fn into_response(
        self,
        library_id: &str,
        range: Option<RangeDefinition>,
        progress: RsProgressCallback,
        mc: Option<(ModelController, &ConnectedUser)>,
    ) -> RsResult<axum::response::Response> {
        match self {
            SourceRead::Guarded(source, guard) => {
                let mut reader = source
                    .into_reader(Some(library_id), range, None, mc, None)
                    .await?;
                reader.stream = Box::pin(GuardedReader {
                    inner: reader.stream,
                    _guard: guard,
                });
                SourceRead::Stream(reader)
                    .into_response(library_id, None, None, None)
                    .await
            }
            SourceRead::Stream(reader) => {
                let headers = reader
                    .hearders()
                    .map_err(|_| Error::UnableToFormatHeaders)?;
                // Its cleanup (temp files) waits for the end of the body.
                let stream: AsyncReadPinBox = Box::pin(CleanupAfterRead {
                    inner: reader.stream,
                    _cleanup: std::sync::Mutex::new(reader.cleanup),
                });
                let stream = ReaderStream::with_capacity(stream, STREAM_BUFFER_SIZE);
                let body = Body::from_stream(stream);
                let status = if reader.range.is_some() {
                    axum::http::StatusCode::PARTIAL_CONTENT
                } else {
                    axum::http::StatusCode::OK
                };
                Ok((status, headers, body).into_response())
            }
            SourceRead::Request(request) => match request.status {
                // A streaming manifest: yt-dlp reads it, its link is never opened here.
                RsRequestStatus::FinalPrivate | RsRequestStatus::FinalPublic
                    if request.manifest.is_some() =>
                {
                    let Some((mc, user)) = mc else {
                        return Err(Error::RequestNeedsModelControllerForResolution(request).into());
                    };
                    mc.parse_request(request, range.clone(), progress)
                        .await?
                        .into_response(library_id, range, None, Some((mc, user)))
                        .await
                }
                // A host with a site session is never a redirect: only the server can
                // pass its site's check.
                RsRequestStatus::FinalPublic if !has_site_session(&request.url) => {
                    // Nor to a host whose anti-bot check is awaited: the read waits for it.
                    if let Some(need) =
                        crate::model::blockers::Blockers::server().verify_blocking(&request.url)
                    {
                        return Err(Error::Blocked(need).into());
                    }
                    let mut headers = axum::http::HeaderMap::new();
                    if let Ok(url) = HeaderValue::from_str(&request.url) {
                        headers.append(axum::http::header::LOCATION, url);
                    }
                    let status = axum::http::StatusCode::SEE_OTHER;
                    let body = Body::empty();
                    Ok((status, headers, body).into_response())
                }
                RsRequestStatus::FinalPrivate | RsRequestStatus::FinalPublic => {
                    // The request's headers, cookies and referer, as a download sends them.
                    // A page or a playlist: yt-dlp reads it, never streamed as a file. An
                    // error page (403, 404…) is the host's answer: forwarded as it is.
                    let r = match private_read(&request, &range).await? {
                        PrivateRead::Answer(r) => r,
                        PrivateRead::Ytdlp => {
                            let Some((mc, user)) = mc else {
                                return Err(Error::RequestNeedsModelControllerForResolution(
                                    request,
                                )
                                .into());
                            };
                            return mc
                                .parse_request(request, range.clone(), progress)
                                .await?
                                .into_response(library_id, range, None, Some((mc, user)))
                                .await;
                        }
                    };
                    let result_headers: &reqwest::header::HeaderMap = r.headers();
                    let mut response_headers = axum::http::HeaderMap::new();

                    if let Some(accept) = result_headers.get(reqwest::header::ACCEPT_RANGES) {
                        response_headers.append(
                            axum::http::header::ACCEPT_RANGES,
                            axum::http::header::HeaderValue::from_bytes(accept.as_bytes())
                                .map_err(|_| Error::UnableToFormatHeaders)?,
                        );
                    }
                    if let Some(range) = result_headers.get(reqwest::header::CONTENT_RANGE) {
                        response_headers.append(
                            axum::http::header::CONTENT_RANGE,
                            axum::http::header::HeaderValue::from_bytes(range.as_bytes())
                                .map_err(|_| Error::UnableToFormatHeaders)?,
                        );
                    }
                    if let Some(value) = result_headers.get(reqwest::header::CONTENT_LENGTH) {
                        response_headers.append(
                            axum::http::header::CONTENT_LENGTH,
                            axum::http::header::HeaderValue::from_bytes(value.as_bytes())
                                .map_err(|_| Error::UnableToFormatHeaders)?,
                        );
                    }
                    if let Some(value) = result_headers.get(reqwest::header::CONTENT_TYPE) {
                        response_headers.append(
                            axum::http::header::CONTENT_TYPE,
                            axum::http::header::HeaderValue::from_bytes(value.as_bytes())
                                .map_err(|_| Error::UnableToFormatHeaders)?,
                        );
                    }
                    if let Some(value) = result_headers.get(reqwest::header::CONTENT_DISPOSITION) {
                        response_headers.append(
                            axum::http::header::CONTENT_DISPOSITION,
                            axum::http::header::HeaderValue::from_bytes(value.as_bytes())
                                .map_err(|_| Error::UnableToFormatHeaders)?,
                        );
                    }
                    let code = r.status().as_u16();
                    let status = axum::http::StatusCode::from_u16(code)
                        .map_err(|_| Error::UnableToFormatHeaders)?;

                    let body = Body::from_stream(r.bytes_stream());

                    Ok((status, response_headers, body).into_response())
                }
                // Not final yet: what reading it takes, then read that.
                _ => {
                    let request = processable(request)?;
                    let Some((mc, user)) = mc else {
                        return Err(Error::RequestNeedsModelControllerForResolution(request).into());
                    };
                    let processed = mc
                        .exec_file_request(request, library_id, progress, user)
                        .await?;
                    still_needs_file(&processed)?;
                    processed
                        .into_response(library_id, range, None, Some((mc, user)))
                        .await
                }
            },
        }
    }
}

/// Whether the server has a session for the host of `url` (see `model::site_sessions`).
fn has_site_session(url: &str) -> bool {
    crate::model::site_sessions::SiteSessions::server()
        .for_url(url)
        .is_some()
}

/// A request the server can process now: `requireAdd` and `requireUser` wait for the
/// user's choice, `needFileSelection` for a file chosen.
fn processable(request: RsRequest) -> RsResult<RsRequest> {
    match request.status {
        RsRequestStatus::RequireAdd => {
            Err(Error::NotReady(MediaReadiness::RequireAdd { request }).into())
        }
        RsRequestStatus::RequireUser => {
            Err(Error::NotReady(MediaReadiness::RequireUser { request }).into())
        }
        RsRequestStatus::NeedFileSelection if request.selected_file.is_none() => {
            Err(Error::NeedFileSelection(request).into())
        }
        _ => Ok(request),
    }
}

/// Processed with a file chosen yet still asking for one: the plugin did not take it.
fn still_needs_file(processed: &SourceRead) -> RsResult<()> {
    match processed.request() {
        Some(still) if still.status == RsRequestStatus::NeedFileSelection => {
            Err(Error::NeedFileSelection(still.clone()).into())
        }
        _ => Ok(()),
    }
}

/// A reader whose cleanup (temp files) happens once it is dropped, not before.
struct CleanupAfterRead {
    inner: AsyncReadPinBox,
    /// Only dropped (a mutex: a reader is `Sync`, a cleanup is not).
    _cleanup: std::sync::Mutex<Option<Box<dyn Cleanup>>>,
}

impl AsyncRead for CleanupAfterRead {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.get_mut().inner.as_mut().poll_read(cx, buf)
    }
}

struct GuardedReader {
    inner: AsyncReadPinBox,
    _guard: Arc<OwnedRwLockReadGuard<()>>,
}

impl AsyncRead for GuardedReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.get_mut().inner.as_mut().poll_read(cx, buf)
    }
}

pub type BoxedStringFuture = Pin<Box<dyn Future<Output = RsResult<RsResult<String>>> + Send>>;

#[async_trait]
pub trait Source: Send + Sync {
    async fn new(root: ServerLibrary, controller: ModelController) -> RsResult<Self>
    where
        Self: Sized;

    async fn new_from_backup(backup: Backup, controller: ModelController) -> RsResult<Self>
    where
        Self: Sized;

    async fn init(&self) -> SourcesResult<()>;

    async fn exists(&self, name: &str) -> bool;
    /// [`Self::exists`], failing when the storage can't tell: a file it didn't answer about
    /// isn't a missing one.
    async fn has(&self, name: &str) -> RsResult<bool> {
        Ok(self.exists(name).await)
    }
    /// The files at the root of the storage, as [`Self::get_file`] takes them. Only for the
    /// place of a backup, where they all are.
    async fn list(&self) -> RsResult<Vec<String>> {
        Err(crate::Error::NotImplemented(
            "This storage can't list its files".to_string(),
        ))
    }
    /// Fails with an error that [`is_missing_file_error`] accepts when the file is already gone.
    async fn remove(&self, name: &str) -> RsResult<()>;
    async fn fill_infos(&self, source: &str, infos: &mut MediaForUpdate) -> RsResult<()>;
    fn local_path(&self, source: &str) -> Option<PathBuf>;
    async fn get_file(&self, source: &str, range: Option<RangeDefinition>) -> RsResult<SourceRead>;

    async fn writer(
        &self,
        name: &str,
        length: Option<u64>,
        mime: Option<String>,
    ) -> RsResult<(BoxedStringFuture, Pin<Box<dyn AsyncWrite + Send>>)>;

    async fn writerseek(
        &self,
        name: &str,
    ) -> RsResult<(String, Pin<Box<dyn AsyncSeekableWrite + Send>>)>;

    async fn clean(&self, sources: Vec<String>) -> RsResult<Vec<(String, u64)>>;

    /// Space of the storage behind the provider. `None` when the provider cannot tell.
    async fn storage(&self) -> RsResult<Option<LibraryStorage>>;

    //async fn fill_file_information(&self, file: &mut ServerFile) -> SourcesResult<()>;
}

/// Keeps a library maintenance read guard alive for as long as a source provider can
/// perform I/O. Password migration takes the matching write guard before becoming active.
pub struct GuardedSource {
    inner: Box<dyn Source>,
    _guard: Arc<OwnedRwLockReadGuard<()>>,
}

impl GuardedSource {
    pub fn new(inner: Box<dyn Source>, guard: OwnedRwLockReadGuard<()>) -> Self {
        Self {
            inner,
            _guard: Arc::new(guard),
        }
    }
}

#[async_trait]
impl Source for GuardedSource {
    async fn new(_: ServerLibrary, _: ModelController) -> RsResult<Self> {
        unreachable!("GuardedSource is only constructed around an existing provider")
    }

    async fn new_from_backup(_: Backup, _: ModelController) -> RsResult<Self> {
        unreachable!("GuardedSource is only constructed around an existing provider")
    }

    async fn init(&self) -> SourcesResult<()> {
        self.inner.init().await
    }

    async fn exists(&self, name: &str) -> bool {
        self.inner.exists(name).await
    }

    async fn has(&self, name: &str) -> RsResult<bool> {
        self.inner.has(name).await
    }

    async fn list(&self) -> RsResult<Vec<String>> {
        self.inner.list().await
    }

    async fn remove(&self, name: &str) -> RsResult<()> {
        self.inner.remove(name).await
    }

    async fn fill_infos(&self, source: &str, infos: &mut MediaForUpdate) -> RsResult<()> {
        self.inner.fill_infos(source, infos).await
    }

    fn local_path(&self, source: &str) -> Option<PathBuf> {
        self.inner.local_path(source)
    }

    async fn get_file(&self, source: &str, range: Option<RangeDefinition>) -> RsResult<SourceRead> {
        match self.inner.get_file(source, range).await? {
            SourceRead::Stream(mut reader) => {
                reader.stream = Box::pin(GuardedReader {
                    inner: reader.stream,
                    _guard: Arc::clone(&self._guard),
                });
                Ok(SourceRead::Stream(reader))
            }
            source => Ok(SourceRead::Guarded(
                Box::new(source),
                Arc::clone(&self._guard),
            )),
        }
    }

    async fn writer(
        &self,
        name: &str,
        length: Option<u64>,
        mime: Option<String>,
    ) -> RsResult<(BoxedStringFuture, Pin<Box<dyn AsyncWrite + Send>>)> {
        let (source, writer) = self.inner.writer(name, length, mime).await?;
        let future_guard = Arc::clone(&self._guard);
        let guarded_source = Box::pin(async move {
            let _guard = future_guard;
            source.await
        });
        let guarded_writer = Box::pin(GuardedWriter {
            inner: writer,
            _guard: Arc::clone(&self._guard),
        });
        Ok((guarded_source, guarded_writer))
    }

    async fn writerseek(
        &self,
        name: &str,
    ) -> RsResult<(String, Pin<Box<dyn AsyncSeekableWrite + Send>>)> {
        let (source, writer) = self.inner.writerseek(name).await?;
        Ok((
            source,
            Box::pin(GuardedSeekWriter {
                inner: writer,
                _guard: Arc::clone(&self._guard),
            }),
        ))
    }

    async fn clean(&self, sources: Vec<String>) -> RsResult<Vec<(String, u64)>> {
        self.inner.clean(sources).await
    }

    async fn storage(&self) -> RsResult<Option<LibraryStorage>> {
        self.inner.storage().await
    }
}

struct GuardedWriter {
    inner: Pin<Box<dyn AsyncWrite + Send>>,
    _guard: Arc<OwnedRwLockReadGuard<()>>,
}

impl AsyncWrite for GuardedWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.get_mut().inner.as_mut().poll_write(cx, buf)
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.get_mut().inner.as_mut().poll_flush(cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.get_mut().inner.as_mut().poll_shutdown(cx)
    }
}

struct GuardedSeekWriter {
    inner: Pin<Box<dyn AsyncSeekableWrite + Send>>,
    _guard: Arc<OwnedRwLockReadGuard<()>>,
}

impl AsyncWrite for GuardedSeekWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        self.get_mut().inner.as_mut().poll_write(cx, buf)
    }

    fn poll_flush(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.get_mut().inner.as_mut().poll_flush(cx)
    }

    fn poll_shutdown(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        self.get_mut().inner.as_mut().poll_shutdown(cx)
    }
}

impl AsyncSeek for GuardedSeekWriter {
    fn start_seek(self: Pin<&mut Self>, position: std::io::SeekFrom) -> std::io::Result<()> {
        self.get_mut().inner.as_mut().start_seek(position)
    }

    fn poll_complete(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<u64>> {
        self.get_mut().inner.as_mut().poll_complete(cx)
    }
}

/// Times a file not saved as a media is removed from its storage before giving up: on
/// Windows a file still being closed can't be removed yet.
const UNSAVED_REMOVE_ATTEMPTS: u32 = 5;
const UNSAVED_REMOVE_DELAY: Duration = Duration::from_secs(2);

/// A file written to a library and not saved as a media yet. Dropped before
/// [`UnsavedFile::saved`] (an error, a client gone, a check failing), the file is removed
/// from the storage, so a failed write never stays next to the medias looking like one.
/// Derefs to the storage, which it keeps for the removal.
pub struct UnsavedFile {
    storage: Option<Box<dyn Source>>,
    file: Unsaved,
}

enum Unsaved {
    /// The storage gives the file's name once it is written (a plugin's upload).
    Pending(BoxedStringFuture),
    Written(String),
    Nothing,
}

impl UnsavedFile {
    /// For a file given by [`Source::writer`]: `source` is the future it returned.
    pub fn pending(storage: Box<dyn Source>, source: BoxedStringFuture) -> Self {
        Self {
            storage: Some(storage),
            file: Unsaved::Pending(source),
        }
    }

    /// For a file whose name in the storage is known ([`Source::writerseek`]).
    pub fn written(storage: Box<dyn Source>, source: String) -> Self {
        Self {
            storage: Some(storage),
            file: Unsaved::Written(source),
        }
    }

    /// The file's name in the storage, once its writer is shut down. A write that failed
    /// leaves nothing to remove.
    pub async fn source(&mut self) -> RsResult<String> {
        // Awaited in place: a caller dropped meanwhile leaves the upload to the removal.
        let written = match &mut self.file {
            Unsaved::Pending(future) => future.await,
            Unsaved::Written(source) => return Ok(source.clone()),
            Unsaved::Nothing => {
                return Err(crate::Error::Error(
                    "The file was not written to the library".to_string(),
                ));
            }
        };
        match written {
            Ok(Ok(source)) => {
                self.file = Unsaved::Written(source.clone());
                Ok(source)
            }
            Ok(Err(error)) | Err(error) => {
                self.file = Unsaved::Nothing;
                Err(error)
            }
        }
    }

    /// Removes the file now (a duplicate of a media), waiting for the removal. A write
    /// that failed left nothing to remove.
    /// Kept armed until removed: a caller dropped meanwhile, or a removal still failing
    /// after its tries, leaves the file to the removal of the drop.
    pub async fn discard(mut self) -> RsResult<()> {
        let Ok(source) = self.source().await else {
            return Ok(());
        };
        let mut tries = 1;
        loop {
            match self.remove(&source).await {
                Err(error) if is_missing_file_error(&error) => break,
                Err(error) if tries >= UNSAVED_REMOVE_ATTEMPTS => return Err(error),
                Err(_) => sleep(UNSAVED_REMOVE_DELAY).await,
                Ok(()) => break,
            }
            tries += 1;
        }
        self.file = Unsaved::Nothing;
        Ok(())
    }

    /// [`UnsavedFile::discard`] for a file `existing` (the file of a media) is the same as:
    /// kept when the storage wrote it in the place of that one.
    pub async fn discard_duplicate(mut self, existing: Option<&str>) -> RsResult<()> {
        match self.source().await {
            Ok(source) if Some(source.as_str()) == existing => {
                drop(self.saved());
                Ok(())
            }
            _ => self.discard().await,
        }
    }

    /// Saves the file as a media by `insert` (its database row), and keeps it once that
    /// worked, or when it is another media's: a storage may give one it already has. Runs apart from the caller: a caller dropped meanwhile must not remove the
    /// file of a row the database still writes.
    pub async fn save<F>(self, insert: F) -> RsResult<()>
    where
        F: Future<Output = RsResult<()>> + Send + 'static,
    {
        tokio::spawn(async move {
            let inserted = insert.await;
            if inserted.as_ref().err().is_none_or(is_file_of_another_media) {
                drop(self.saved());
            }
            inserted
        })
        .await
        .map_err(|error| crate::Error::Error(format!("Saving the media stopped: {error}")))?
    }

    /// The file is now a media's: it stays. Gives the storage back.
    pub fn saved(mut self) -> Box<dyn Source> {
        self.file = Unsaved::Nothing;
        self.storage
            .take()
            .expect("an unsaved file keeps its storage until saved or dropped")
    }
}

impl std::ops::Deref for UnsavedFile {
    type Target = dyn Source;

    fn deref(&self) -> &Self::Target {
        self.storage
            .as_deref()
            .expect("an unsaved file keeps its storage until saved or dropped")
    }
}

impl Drop for UnsavedFile {
    fn drop(&mut self) {
        let file = std::mem::replace(&mut self.file, Unsaved::Nothing);
        if matches!(file, Unsaved::Nothing) {
            return;
        }
        let Some(storage) = self.storage.take() else {
            return;
        };
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        runtime.spawn(async move {
            let source = match file {
                Unsaved::Pending(future) => match future.await {
                    Ok(Ok(source)) => source,
                    _ => return,
                },
                Unsaved::Written(source) => source,
                Unsaved::Nothing => return,
            };
            remove_unsaved(storage.as_ref(), &source).await;
        });
    }
}

async fn remove_unsaved(storage: &dyn Source, source: &str) {
    for attempt in 1..=UNSAVED_REMOVE_ATTEMPTS {
        match storage.remove(source).await {
            Ok(()) => return,
            Err(error) if is_missing_file_error(&error) => return,
            Err(error) if attempt == UNSAVED_REMOVE_ATTEMPTS => {
                crate::tools::log::log_error(
                    crate::tools::log::LogServiceType::Source,
                    format!(
                        "Unable to remove {source}, written but not saved as a media: {error:#}"
                    ),
                );
            }
            Err(_) => sleep(UNSAVED_REMOVE_DELAY).await,
        }
    }
}

pub trait LocalSource: Send {
    fn get_full_path(&self, source: String) -> PathBuf;

    //async fn fill_file_information(&self, file: &mut ServerFile) -> SourcesResult<()>;
}

pub async fn local_provider_for_library(library: &ServerLibrary) -> RsResult<PathProvider> {
    local_provider(
        &library.id,
        &library.source,
        &library.root,
        &library.settings.data_path,
    )
    .await
}

#[cfg(test)]
mod unsaved_file_tests {
    use super::{PathProvider, Source, UnsavedFile};
    use crate::Error;
    use std::time::Duration;
    use tokio::io::AsyncWriteExt;

    async fn written(root: &std::path::Path, name: &str) -> UnsavedFile {
        let storage: Box<dyn Source> = Box::new(PathProvider::new_for_local(root.to_path_buf()));
        let (source, mut file) = storage.writer(name, None, None).await.unwrap();
        file.write_all(b"partial").await.unwrap();
        file.shutdown().await.unwrap();
        drop(file);
        UnsavedFile::pending(storage, source)
    }

    async fn gone(path: &std::path::Path) -> bool {
        for _ in 0..50 {
            if !path.exists() {
                return true;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        false
    }

    #[tokio::test]
    async fn a_file_dropped_before_saved_is_removed() {
        let root = tempfile::tempdir().unwrap();
        // Dropped before its name was even asked (a write that failed).
        drop(written(root.path(), "first.bin").await);
        assert!(gone(&root.path().join("first.bin")).await);

        // Dropped after (a duplicate check or the database failing).
        let mut file = written(root.path(), "second.bin").await;
        assert_eq!(file.source().await.unwrap(), "second.bin");
        drop(file);
        assert!(gone(&root.path().join("second.bin")).await);
    }

    #[tokio::test]
    async fn a_saved_file_stays_and_a_discarded_one_goes_at_once() {
        let root = tempfile::tempdir().unwrap();
        let mut file = written(root.path(), "kept.bin").await;
        file.source().await.unwrap();
        drop(file.saved());
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(root.path().join("kept.bin").exists());

        written(root.path(), "duplicate.bin")
            .await
            .discard()
            .await
            .unwrap();
        assert!(!root.path().join("duplicate.bin").exists());
    }

    #[tokio::test]
    async fn a_save_outlives_its_caller() {
        let root = tempfile::tempdir().unwrap();
        // The caller gone while the row is written: the row lands, the file stays.
        let file = written(root.path(), "saved.bin").await;
        let insert = async {
            tokio::time::sleep(Duration::from_millis(100)).await;
            Ok(())
        };
        let cancelled = tokio::time::timeout(Duration::from_millis(10), file.save(insert)).await;
        assert!(cancelled.is_err());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(root.path().join("saved.bin").exists());

        // A row that failed: the file goes.
        let file = written(root.path(), "failed.bin").await;
        let failed = file
            .save(async { Err(Error::Error("constraint".into())) })
            .await;
        assert!(failed.is_err());
        assert!(gone(&root.path().join("failed.bin")).await);
    }

    /// A storage may write a file in the place of a media's, and say so by its name.
    #[tokio::test]
    async fn the_file_of_another_media_is_never_removed() {
        use crate::domain::media::{MediaForAdd, MediaForAddExt};
        use crate::model::store::sql::library::SqliteLibraryStore;

        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("photo.bin");
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = std::sync::Arc::new(SqliteLibraryStore::new(connection).await.unwrap());
        let add = |id: &str| {
            let media = MediaForAdd {
                name: id.to_string(),
                source: Some("photo.bin".to_string()),
                ..Default::default()
            };
            let (store, insert) = (store.clone(), media.into_insert_with_id(id.to_string()));
            async move { Ok(store.add_media(insert).await?) }
        };
        let file = written(root.path(), "photo.bin").await;
        file.save(add("first")).await.unwrap();

        let again = || {
            let storage = PathProvider::new_for_local(root.path().to_path_buf());
            UnsavedFile::written(Box::new(storage), "photo.bin".to_string())
        };
        assert!(again().save(add("second")).await.is_err());
        (again().discard_duplicate(Some("photo.bin")))
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(path.exists());

        (again().discard_duplicate(Some("other.bin")))
            .await
            .unwrap();
        assert!(!path.exists());
    }

    #[tokio::test]
    async fn a_write_that_failed_leaves_nothing_to_remove() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("other.bin"), b"a media").unwrap();
        let storage: Box<dyn Source> = Box::new(PathProvider::new_for_local(root.path().into()));
        let mut file = UnsavedFile::pending(
            storage,
            Box::pin(async {
                Err::<crate::error::RsResult<String>, _>(Error::Error("stopped".into()))
            }),
        );
        assert!(file.source().await.is_err());
        file.discard().await.unwrap();
        assert!(root.path().join("other.bin").exists());
    }
}

#[cfg(test)]
mod maintenance_guard_tests {
    use super::{AsyncReadPinBox, GuardedReader};
    use std::{io::Cursor, sync::Arc};
    use tokio::sync::RwLock;

    #[tokio::test]
    async fn guarded_reader_holds_maintenance_gate_until_stream_is_dropped() {
        let gate = Arc::new(RwLock::new(()));
        let guard = Arc::clone(&gate).read_owned().await;
        let inner: AsyncReadPinBox = Box::pin(Cursor::new(Vec::<u8>::new()));
        let reader = GuardedReader {
            inner,
            _guard: Arc::new(guard),
        };

        assert!(gate.try_write().is_err());
        drop(reader);
        assert!(gate.try_write().is_ok());
    }
}

pub async fn local_provider(
    id: &str,
    source_type: &str,
    root: &Option<String>,
    data_path: &Option<String>,
) -> RsResult<PathProvider> {
    if let Some(custom_path) = data_path {
        let path = PathBuf::from(custom_path);
        return Ok(PathProvider::new_for_local(path));
    }

    let path = if source_type == "PathProvider" {
        if let Some(existing) = &root {
            let mut path = PathBuf::from(existing);
            path.push(".redseat");
            path
        } else {
            get_server_file_path_array(vec!["libraries", &id])
                .await
                .map_err(|_| Error::FileNotFound("Unable to get path provider local path".into()))?
        }
    } else {
        get_server_file_path_array(vec!["libraries", &id])
            .await
            .map_err(|_| Error::FileNotFound("Unable to get virtual library local path".into()))?
    };
    let source = PathProvider::new_for_local(path);
    Ok(source)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_header() -> Result<(), crate::Error> {
        let parsed = RangeResponse::from_str("bytes 0-1023/146515")?;
        println!("parsed: {:?}", parsed);
        assert_eq!(parsed.size, Some(146515), "test size parsing");
        assert_eq!(parsed.start, Some(0), "test start parsing");
        assert_eq!(parsed.end, Some(1023), "test end parsing");
        Ok(())
    }

    #[test]
    fn cookies_go_only_to_their_domain() {
        let cookie = |domain: &str, secure: bool| RsCookie {
            domain: domain.into(),
            secure,
            name: "session".into(),
            value: "s".into(),
            ..Default::default()
        };
        let url = |link: &str| reqwest::Url::parse(link).ok();
        let https = url("https://cdn.site.example/v/1.mp4");
        // No domain: always.
        assert!(cookie_goes_to(&cookie("", false), https.as_ref()));
        assert!(cookie_goes_to(
            &cookie("", true),
            url("http://other.example/").as_ref()
        ));
        // Its host and subdomains, with or without a leading dot, any case.
        for domain in [
            "cdn.site.example",
            "site.example",
            ".site.example",
            "Site.Example",
        ] {
            assert!(
                cookie_goes_to(&cookie(domain, false), https.as_ref()),
                "{domain}"
            );
        }
        for domain in [
            "other.example",
            "ite.example",
            "cdn.site.example.other",
            "v.cdn.site.example",
        ] {
            assert!(
                !cookie_goes_to(&cookie(domain, false), https.as_ref()),
                "{domain}"
            );
        }
        // Secure: https only.
        assert!(cookie_goes_to(
            &cookie("site.example", true),
            https.as_ref()
        ));
        assert!(!cookie_goes_to(
            &cookie("site.example", true),
            url("http://cdn.site.example/").as_ref()
        ));
        // A trailing dot, on the link's host or the cookie's domain, changes nothing.
        assert!(cookie_goes_to(
            &cookie(".site.example", false),
            url("https://cdn.site.example./v/1.mp4").as_ref()
        ));
        assert!(cookie_goes_to(
            &cookie("site.example.", false),
            https.as_ref()
        ));
        // A link that isn't a URL: only cookies without a domain.
        assert!(!cookie_goes_to(&cookie("site.example", false), None));
    }

    #[test]
    fn a_request_to_a_host_with_a_session_carries_it() {
        use crate::{domain::blocker::SiteSession, model::site_sessions::SiteSessions};
        // A domain of this test only: the server's sessions are shared by the tests.
        let _session = SiteSessions::server().insert_for_tests(SiteSession {
            domain: "headers-session.example".into(),
            user_agent: "Browser/1".into(),
            cookies: vec![
                RsCookie {
                    domain: ".headers-session.example".into(),
                    name: "clearance".into(),
                    value: "c".into(),
                    ..Default::default()
                },
                RsCookie {
                    domain: ".headers-session.example".into(),
                    name: "sid".into(),
                    value: "session".into(),
                    ..Default::default()
                },
            ],
            stored: 1,
        });
        let headers = |url: &str| {
            let request = RsRequest {
                url: url.into(),
                cookies: Some(vec![RsCookie {
                    domain: "headers-session.example".into(),
                    name: "sid".into(),
                    value: "own".into(),
                    ..Default::default()
                }]),
                headers: Some(vec![("User-Agent".into(), "Plugin/1".into())]),
                ..Default::default()
            };
            reqwest::Client::new()
                .get(url)
                .add_request_headers(&request, &None)
                .unwrap()
                .build()
                .unwrap()
                .headers()
                .clone()
        };
        let with = headers("https://www.headers-session.example/file");
        assert_eq!(with[reqwest::header::USER_AGENT], "Browser/1");
        assert_eq!(with[reqwest::header::COOKIE], "sid=own; clearance=c");
        // A trailing dot is the same host: the session's cookies go too.
        let dotted = headers("https://www.headers-session.example./file");
        assert_eq!(dotted[reqwest::header::USER_AGENT], "Browser/1");
        assert_eq!(dotted[reqwest::header::COOKIE], "sid=own; clearance=c");
        // Another host: the request as it is.
        let without = headers("https://xheaders-session.example/file");
        assert_eq!(without[reqwest::header::USER_AGENT], "Plugin/1");
        assert!(without.get(reqwest::header::COOKIE).is_none());
    }

    #[test]
    fn a_ranged_failure_is_asked_again_without_its_range() {
        use reqwest::StatusCode;
        let range = Some(RangeDefinition {
            start: Some(9_500_000),
            end: None,
        });
        assert!(asks_again_without_range(
            &range,
            StatusCode::RANGE_NOT_SATISFIABLE
        ));
        assert!(asks_again_without_range(&range, StatusCode::FORBIDDEN));
        assert!(!asks_again_without_range(
            &range,
            StatusCode::PARTIAL_CONTENT
        ));
        assert!(!asks_again_without_range(
            &range,
            StatusCode::TOO_MANY_REQUESTS
        ));
        assert!(!asks_again_without_range(
            &None,
            StatusCode::RANGE_NOT_SATISFIABLE
        ));
        // yt-dlp reads a page or a playlist that answered, never an error page.
        assert!(answered_for_ytdlp(
            "https://site.example/w/1",
            StatusCode::OK,
            Some("text/html")
        ));
        assert!(answered_for_ytdlp(
            "https://site.example/v.m3u8",
            StatusCode::PARTIAL_CONTENT,
            None
        ));
        assert!(!answered_for_ytdlp(
            "https://site.example/w/1",
            StatusCode::NOT_FOUND,
            Some("text/html")
        ));
        assert!(!answered_for_ytdlp(
            "https://site.example/v.mp4",
            StatusCode::OK,
            Some("video/mp4")
        ));
    }

    /// A range past the end of a page (a range of the video yt-dlp reads from it) is
    /// still read by yt-dlp; past the end of a file, the host's 416 is the answer.
    #[tokio::test]
    async fn a_range_of_a_page_goes_to_ytdlp_not_to_the_page() {
        use axum::{Router, http::HeaderMap, http::StatusCode, routing::get};
        fn answer(headers: HeaderMap, content_type: &'static str) -> axum::response::Response {
            let body = "0123456789";
            let past_end = headers
                .get("range")
                .and_then(|v| v.to_str().ok())
                .and_then(|v| v.strip_prefix("bytes="))
                .and_then(|v| v.split('-').next())
                .and_then(|start| start.parse::<usize>().ok())
                .is_some_and(|start| start >= body.len());
            if past_end {
                (StatusCode::RANGE_NOT_SATISFIABLE, "").into_response()
            } else {
                ([(axum::http::header::CONTENT_TYPE, content_type)], body).into_response()
            }
        }
        let router = Router::new()
            .route(
                "/page",
                get(|h: HeaderMap| async move { answer(h, "text/html") }),
            )
            .route(
                "/file",
                get(|h: HeaderMap| async move { answer(h, "video/mp4") }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });
        let range = Some(RangeDefinition {
            start: Some(9_500_000),
            end: None,
        });
        let request = |path: &str| RsRequest {
            url: format!("{base}{path}"),
            status: RsRequestStatus::FinalPrivate,
            ..Default::default()
        };
        assert!(matches!(
            private_read(&request("/page"), &range).await.unwrap(),
            PrivateRead::Ytdlp
        ));
        assert!(matches!(
            private_read(&request("/page"), &None).await.unwrap(),
            PrivateRead::Ytdlp
        ));
        let PrivateRead::Answer(answer) = private_read(&request("/file"), &range).await.unwrap()
        else {
            panic!("a file is the host's answer");
        };
        assert_eq!(answer.status(), 416);
    }

    /// A private request streamed to a client keeps its referer and cookies: hosts
    /// that check them (a site's image host) refuse it otherwise.
    #[tokio::test]
    async fn a_private_request_is_streamed_with_its_referer_and_cookies() {
        use axum::{Router, http::HeaderMap, http::StatusCode, routing::get};
        use rs_plugin_common_interfaces::request::RsCookie;

        let router = Router::new().route(
            "/image",
            get(|headers: HeaderMap| async move {
                let referer = headers.get("referer").and_then(|v| v.to_str().ok());
                let cookie = headers.get("cookie").and_then(|v| v.to_str().ok());
                if referer == Some("https://site.example/") && cookie == Some("session=s1") {
                    (StatusCode::OK, "image")
                } else {
                    (StatusCode::FORBIDDEN, "no")
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/image", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, router).await });

        let request = |referer: Option<&str>| RsRequest {
            url: url.clone(),
            status: RsRequestStatus::FinalPrivate,
            referer: referer.map(str::to_string),
            cookies: Some(vec![RsCookie {
                name: "session".into(),
                value: "s1".into(),
                ..Default::default()
            }]),
            ..Default::default()
        };
        let response = SourceRead::Request(request(Some("https://site.example/")))
            .into_response("library", None, None, None)
            .await
            .unwrap();
        assert_eq!(response.status(), 200);
        let response = SourceRead::Request(request(None))
            .into_response("library", None, None, None)
            .await
            .unwrap();
        assert_eq!(response.status(), 403);
    }

    /// What is gone is known as such: a backup may still list a file removed since.
    #[tokio::test]
    async fn a_file_a_host_no_longer_has_is_missing() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/file", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, axum::Router::new()).await });
        let request = RsRequest {
            url,
            status: RsRequestStatus::FinalPrivate,
            ..Default::default()
        };
        let read = SourceRead::Request(request)
            .into_reader(None, None, None, None, None)
            .await;
        assert!(is_missing_file_error(&read.err().unwrap()));
    }

    /// How a [`cutting_host`] answers.
    #[derive(Clone, Copy)]
    struct Cutting {
        /// The bytes of each answer's body before it closes it.
        cut: usize,
        /// Whether it answers the range asked (206), when its `If-Range` names the file.
        ranges: bool,
        /// Whether its ranges say only the length they send: each ends cleanly before
        /// the end of the range its `Content-Range` names.
        short: bool,
        /// Whether it names the file (ETag `"v1"`).
        etag: bool,
    }

    const CUTTING: Cutting = Cutting {
        cut: 30_000,
        ranges: true,
        short: false,
        etag: true,
    };

    /// A host serving `file` as `how` says.
    async fn cutting_host(file: Vec<u8>, how: Cutting) -> String {
        let Cutting {
            cut,
            ranges,
            short,
            etag,
        } = how;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/file.mp4", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut socket, _)) = listener.accept().await {
                let file = file.clone();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut buf = [0u8; 1024];
                    while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                        let n = socket.read(&mut buf).await.unwrap_or(0);
                        if n == 0 {
                            return;
                        }
                        head.extend_from_slice(&buf[..n]);
                    }
                    let head = String::from_utf8_lossy(&head).to_lowercase();
                    let start = (head.lines())
                        .find_map(|line| line.strip_prefix("range: bytes="))
                        .and_then(|range| range.split('-').next()?.parse::<usize>().ok())
                        .filter(|_| ranges && head.contains("if-range: \"v1\""));
                    let last = file.len() - 1;
                    let (status, from) = match start {
                        Some(from) => (
                            format!(
                                "206 Partial Content\r\nContent-Range: bytes {from}-{last}/{}",
                                file.len()
                            ),
                            from,
                        ),
                        None => ("200 OK".to_owned(), 0),
                    };
                    let body = &file[from..(from + cut).min(file.len())];
                    let length = if short && from > 0 {
                        body.len()
                    } else {
                        file.len() - from
                    };
                    let etag = if etag { "ETag: \"v1\"\r\n" } else { "" };
                    let head = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {length}\r\nContent-Type: video/mp4\r\n{etag}Connection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(head.as_bytes()).await;
                    let _ = socket.write_all(body).await;
                    let _ = socket.flush().await;
                });
            }
        });
        url
    }

    fn cut_file() -> Vec<u8> {
        (0..100_000u32).map(|i| (i % 251) as u8).collect()
    }

    async fn read_cut(url: String) -> (io::Result<usize>, Vec<u8>) {
        use tokio::io::AsyncReadExt;
        let request = RsRequest {
            url,
            status: RsRequestStatus::FinalPrivate,
            ..Default::default()
        };
        let mut reader = SourceRead::Request(request)
            .into_reader(None, None, None, None, None)
            .await
            .unwrap();
        assert_eq!(reader.size, Some(100_000));
        let mut read = Vec::new();
        let result = reader.stream.read_to_end(&mut read).await;
        (result, read)
    }

    /// A file its host cuts again and again is read to its end, each rest asked from
    /// where the last answer stopped.
    #[tokio::test]
    async fn a_file_its_host_cuts_is_read_to_its_end() {
        let url = cutting_host(cut_file(), CUTTING).await;
        let (result, read) = read_cut(url).await;
        assert_eq!(result.unwrap(), 100_000);
        assert!(read == cut_file(), "the file, each byte once and in order");
    }

    /// A rest whose length is shorter than its range would end cleanly before the end of
    /// the file: it is not the rest, and the cut is the read's error, never a short file.
    #[tokio::test]
    async fn a_rest_shorter_than_its_range_fails() {
        let how = Cutting {
            short: true,
            ..CUTTING
        };
        let (result, read) = read_cut(cutting_host(cut_file(), how).await).await;
        assert!(result.is_err());
        assert!(read.len() <= 30_000);
    }

    /// Without a validator, the rest could be of another file of the same size: the cut
    /// is the read's error.
    #[tokio::test]
    async fn a_cut_file_without_validator_fails() {
        let how = Cutting {
            etag: false,
            ..CUTTING
        };
        let (result, read) = read_cut(cutting_host(cut_file(), how).await).await;
        assert!(result.is_err());
        assert!(read.len() <= 30_000);
    }

    /// A host that answers no range: the cut is the read's error, after what came.
    #[tokio::test]
    async fn a_cut_file_whose_host_answers_no_range_fails() {
        let how = Cutting {
            ranges: false,
            ..CUTTING
        };
        let url = cutting_host(cut_file(), how).await;
        let (result, read) = read_cut(url).await;
        assert!(result.is_err());
        assert!(read.len() <= 30_000);
    }

    /// Where an answer sits in its file, and which answer is its rest.
    #[test]
    fn a_body_is_placed_in_its_file() {
        use reqwest::{StatusCode, header::HeaderMap};
        let headers = |pairs: &[(&'static str, &str)]| {
            let mut map = HeaderMap::new();
            for (name, value) in pairs {
                map.insert(*name, value.parse().unwrap());
            }
            map
        };
        let whole = BodyRange::of(
            StatusCode::OK,
            &headers(&[
                ("content-length", "100"),
                ("etag", "W/\"weak\""),
                ("last-modified", "day"),
            ]),
        )
        .unwrap();
        assert_eq!((whole.start, whole.end, whole.total), (0, 99, Some(100)));
        // A weak ETag can't ask for a range: the date does.
        assert_eq!(whole.validator.as_ref().unwrap(), "day");

        assert_eq!(BodyRange::of(StatusCode::OK, &headers(&[])), None);
        let gzip = [("content-length", "100"), ("content-encoding", "gzip")];
        assert_eq!(BodyRange::of(StatusCode::OK, &headers(&gzip)), None);

        // An empty or unquoted ETag isn't one; an empty date neither.
        let loose = [
            ("content-length", "100"),
            ("etag", ""),
            ("last-modified", "day"),
        ];
        let loose = BodyRange::of(StatusCode::OK, &headers(&loose)).unwrap();
        assert_eq!(loose.validator.unwrap(), "day");
        let none = [
            ("content-length", "100"),
            ("etag", "w/x"),
            ("last-modified", ""),
        ];
        assert_eq!(
            BodyRange::of(StatusCode::OK, &headers(&none))
                .unwrap()
                .validator,
            None
        );

        let part = |range: &str, length: &str| {
            let pairs = [("content-range", range), ("content-length", length)];
            BodyRange::of(StatusCode::PARTIAL_CONTENT, &headers(&pairs))
        };
        let tenth = part("bytes 10-99/100", "90").unwrap();
        assert_eq!((tenth.start, tenth.end, tenth.total), (10, 99, Some(100)));
        // A range whose length isn't said, or isn't its own (decompressed), is not placed;
        // nor one that ends on the last byte a u64 counts.
        let unsaid = [("content-range", "bytes 10-99/100")];
        assert_eq!(
            BodyRange::of(StatusCode::PARTIAL_CONTENT, &headers(&unsaid)),
            None
        );
        assert_eq!(part("bytes 10-99/100", "200"), None);
        let last = format!("bytes {}-{}/*", u64::MAX, u64::MAX);
        assert_eq!(part(&last, "1"), None);

        let rest = |range: &str| {
            let length = RangeResponse::from_str(range).unwrap();
            let length = (length.end.unwrap() - length.start.unwrap() + 1).to_string();
            headers(&[("content-range", range), ("content-length", &length)])
        };
        assert!(whole.continued_by(40, StatusCode::PARTIAL_CONTENT, &rest("bytes 40-99/100")));
        assert!(!whole.continued_by(40, StatusCode::PARTIAL_CONTENT, &rest("bytes 0-99/100")));
        assert!(!whole.continued_by(40, StatusCode::PARTIAL_CONTENT, &rest("bytes 40-99/200")));
        // The rest of a file changed since (its host ignoring If-Range) is not the rest.
        let mut changed = rest("bytes 40-99/100");
        changed.insert("last-modified", "another day".parse().unwrap());
        assert!(!whole.continued_by(40, StatusCode::PARTIAL_CONTENT, &changed));
        let mut same = rest("bytes 40-99/100");
        same.insert("last-modified", "day".parse().unwrap());
        assert!(whole.continued_by(40, StatusCode::PARTIAL_CONTENT, &same));
        assert!(!whole.continued_by(40, StatusCode::OK, &headers(&[("content-length", "100")])));
    }
}

#[cfg(test)]
mod blocked_read_tests {
    use super::RsRequestHeader;
    use crate::model::{
        blockers::{Blockers, blocker_need, verify_need},
        error::Error,
    };
    use rs_plugin_common_interfaces::RsRequest;

    #[tokio::test]
    async fn a_public_request_to_a_host_waiting_for_its_check_is_never_a_redirect() {
        // The server's blockers: a domain no other test uses.
        let need = verify_need("https://www.redirect-waiting.example/check").unwrap();
        Blockers::server().open(need.clone(), Blockers::server().seen());
        let request = RsRequest {
            status: rs_plugin_common_interfaces::RsRequestStatus::FinalPublic,
            ..RsRequest::from_url("https://cdn.redirect-waiting.example/file.mp4")
        };
        let error = super::SourceRead::Request(request)
            .into_response("library", None, None, None)
            .await
            .unwrap_err();
        assert_eq!(blocker_need(&error), Some(need));
    }

    #[test]
    fn a_read_of_a_host_waiting_for_its_check_is_never_sent() {
        // The server's blockers: a domain no other test uses.
        let need = verify_need("https://www.read-waiting.example/check").unwrap();
        Blockers::server().open(need.clone(), Blockers::server().seen());
        let request = RsRequest::from_url("https://media.read-waiting.example/file.mp4");
        let error = reqwest::Client::new()
            .get(&request.url)
            .add_request_headers(&request, &None)
            .unwrap_err();
        assert!(matches!(&error, crate::Error::Model(Error::Blocked(blocked)) if *blocked == need));
        assert_eq!(blocker_need(&error), Some(need));
        // Another host is read.
        let other = RsRequest::from_url("https://read-free.example/file.mp4");
        assert!(
            reqwest::Client::new()
                .get(&other.url)
                .add_request_headers(&other, &None)
                .is_ok()
        );
    }
}

#[cfg(test)]
mod processable_tests {
    use super::{SourceRead, processable, still_needs_file};
    use crate::model::error::Error;
    use rs_plugin_common_interfaces::{
        RsRequest, RsRequestStatus, domain::request_processing::MediaReadiness,
    };

    fn request(status: RsRequestStatus) -> RsRequest {
        RsRequest {
            url: "magnet:?xt=urn:btih:a".into(),
            status,
            ..Default::default()
        }
    }

    #[test]
    fn a_request_waiting_for_the_user_is_not_ready() {
        let not_ready = |status| match processable(request(status)) {
            Err(crate::Error::Model(Error::NotReady(readiness))) => Some(readiness),
            _ => None,
        };
        assert!(matches!(
            not_ready(RsRequestStatus::RequireAdd),
            Some(MediaReadiness::RequireAdd { .. })
        ));
        assert!(matches!(
            not_ready(RsRequestStatus::RequireUser),
            Some(MediaReadiness::RequireUser { .. })
        ));
        assert!(matches!(
            processable(request(RsRequestStatus::NeedFileSelection)),
            Err(crate::Error::Model(Error::NeedFileSelection(_)))
        ));
    }

    #[test]
    fn unprocessed_or_a_file_chosen_is_processed() {
        assert!(processable(request(RsRequestStatus::Unprocessed)).is_ok());
        let chosen = RsRequest {
            selected_file: Some("a.mkv".into()),
            ..request(RsRequestStatus::NeedFileSelection)
        };
        assert!(processable(chosen.clone()).is_ok());
        // The plugin asking again for a file: it did not take the one chosen.
        assert!(still_needs_file(&SourceRead::Request(chosen)).is_err());
        assert!(
            still_needs_file(&SourceRead::Request(request(RsRequestStatus::FinalPublic))).is_ok()
        );
    }
}
