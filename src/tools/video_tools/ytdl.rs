use bytes::Bytes;
use futures::{AsyncRead, Stream};
use serde_json::Value;
use std::{
    any::Any,
    io,
    path::{Path, PathBuf},
    pin::Pin,
    process::Stdio,
    str::from_utf8,
    sync::{Arc, LazyLock},
    time::{Duration, Instant, SystemTime},
};
use stream_map_any::StreamMapAny;

use lazy_static::lazy_static;
use nanoid::nanoid;
use rs_plugin_common_interfaces::domain::server_tool::ServerToolError;
use rs_plugin_common_interfaces::request::{
    RsCookie, RsManifestKind, RsRequest, RsRequestManifest,
};
use tokio::{
    fs::{self, File, remove_file},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::{Child, ChildStderr, ChildStdout, Command},
    sync::{Mutex, MutexGuard, RwLock, RwLockReadGuard, RwLockWriteGuard},
    time::timeout,
};
use tokio_stream::StreamExt;
use tokio_util::io::{ReaderStream, StreamReader};
use youtube_dl::{YoutubeDl, download_yt_dlp};

pub mod ytdl_model;

use crate::{
    Error,
    domain::progress::{self, RsProgress, RsProgressCallback, RsProgressType},
    error::RsResult,
    model::site_sessions::with_site_session,
    plugins::sources::{
        AsyncReadPinBox, FileStreamResult, RangeResponse, SourceRead, error::SourcesError,
    },
    routes::mw_range::RangeDefinition,
    server::{get_server_file_path_array, get_server_folder_path_array, get_server_temp_file_path},
    tools::{
        file_tools::get_mime_from_filename,
        log::{log_error, log_info},
        process_tree::{self, ProcessTree},
        shared_runs::{SharedRuns, key_of},
        video_tools::ytdl::ytdl_model::{Playlist, SingleVideo},
    },
};

use self::ytdl_model::YoutubeDlOutput;

const FILE_NAME: &str = if cfg!(target_os = "windows") {
    "yt-dlp.exe"
} else {
    "yt-dlp"
};

const UPDATE_INTERVAL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const UPDATE_RETRY_INTERVAL: Duration = Duration::from_secs(15 * 60);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(2 * 60);
/// How long a downloaded yt-dlp has to tell its version (an antivirus reads it first).
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
/// How long an update an admin asked for waits for the runs to end.
const IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

lazy_static! {
    static ref YTDL_EXECUTION_LOCK: Arc<RwLock<()>> = Arc::new(RwLock::new(()));
    static ref YTDL_UPDATE_STATE: Mutex<YtdlUpdateState> = Mutex::new(YtdlUpdateState::default());
}

#[derive(Debug, Default)]
struct YtdlUpdateState {
    last_attempt: Option<Instant>,
    last_error: Option<String>,
}

impl YtdlUpdateState {
    fn attempted_recently(&self, now: Instant) -> bool {
        self.last_attempt
            .and_then(|attempt| now.checked_duration_since(attempt))
            .is_some_and(|elapsed| elapsed < UPDATE_RETRY_INTERVAL)
    }
}

/// The update state and the execution lock once nothing runs, asked again every second for
/// `limit` at most. Neither is waited for: the runs to come would wait behind the lock, and
/// a weekly update keeps the state while it waits for the runs, however long they are.
async fn idle<'a>(
    state: &'a Mutex<YtdlUpdateState>,
    execution: &'a RwLock<()>,
    limit: Duration,
) -> Option<(MutexGuard<'a, YtdlUpdateState>, RwLockWriteGuard<'a, ()>)> {
    let start = Instant::now();
    loop {
        // In the order requests take them.
        if let Ok(state) = state.try_lock()
            && let Ok(execution) = execution.try_write()
        {
            return Some((state, execution));
        }
        if start.elapsed() >= limit {
            return None;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

#[derive(Debug, Clone)]
pub struct YydlContext {
    binary_path: PathBuf,
}

impl YydlContext {
    /// Prepare the managed yt-dlp binary without constructing a request context.
    /// Used at server startup so normal requests rarely need to wait for an update.
    pub async fn initialize() -> RsResult<()> {
        Self::ensure_binary().await.map(|_| ())
    }

    pub async fn new() -> RsResult<Self> {
        Ok(Self {
            binary_path: Self::ensure_binary().await?,
        })
    }

    /// Where the managed yt-dlp is, downloaded or not.
    pub async fn managed_binary_path() -> RsResult<PathBuf> {
        get_server_file_path_array(vec!["tools", FILE_NAME]).await
    }

    /// The right to run yt-dlp now, `None` while it is replaced or about to be.
    pub fn try_running() -> Option<RwLockReadGuard<'static, ()>> {
        YTDL_EXECUTION_LOCK.try_read().ok()
    }

    fn should_update(modified: Option<SystemTime>, now: SystemTime) -> bool {
        match modified {
            Some(modified) => now
                .duration_since(modified)
                .map(|age| age >= UPDATE_INTERVAL)
                // A future timestamp can happen after a clock correction. Treat it as fresh.
                .unwrap_or(false),
            None => true,
        }
    }

    async fn binary_needs_update(path: &Path) -> bool {
        let modified = match fs::metadata(path).await {
            Ok(metadata) => metadata.modified().ok(),
            Err(_) => None,
        };
        Self::should_update(modified, SystemTime::now())
    }

    async fn ensure_binary() -> RsResult<PathBuf> {
        let target = Self::managed_binary_path().await?;
        let mut update_state = YTDL_UPDATE_STATE.lock().await;

        #[cfg(windows)]
        Self::restore_windows_backup(&target).await?;

        let target_exists = fs::metadata(&target).await.is_ok();
        if update_state.attempted_recently(Instant::now()) {
            if target_exists {
                return Ok(target);
            }
            if let Some(error) = &update_state.last_error {
                return Err(Error::Error(format!(
                    "YT-DLP update is temporarily throttled after a previous failure: {}",
                    error
                )));
            }
        }
        if !Self::binary_needs_update(&target).await {
            return Ok(target);
        }

        // Wait for active yt-dlp processes before replacing the executable.
        let _execution_lock = YTDL_EXECUTION_LOCK.write().await;
        if !Self::binary_needs_update(&target).await {
            return Ok(target);
        }

        update_state.last_attempt = Some(Instant::now());
        update_state.last_error = None;
        log_info(
            crate::tools::log::LogServiceType::Other,
            format!("Updating YT-DLP at {:?}", target),
        );

        match Self::download_binary(&target).await {
            Ok(()) => {
                log_info(
                    crate::tools::log::LogServiceType::Other,
                    format!("Updated YT-DLP at {:?}", target),
                );
                Ok(target)
            }
            Err(error) => {
                update_state.last_error = Some(error.to_string());
                if fs::metadata(&target).await.is_ok() {
                    log_error(
                        crate::tools::log::LogServiceType::Other,
                        format!(
                            "Unable to update YT-DLP; continuing with {:?}: {}",
                            target, error
                        ),
                    );
                    Ok(target)
                } else {
                    Err(error)
                }
            }
        }
    }

    async fn download_binary(target: &Path) -> RsResult<()> {
        let temporary_directory = Self::download_folder(target);
        let result: RsResult<()> = async {
            let downloaded_path = Self::fetch_binary(&temporary_directory).await?;
            Self::install_downloaded_binary(&downloaded_path, target).await
        }
        .await;

        let _ = fs::remove_dir_all(&temporary_directory).await;
        result
    }

    /// A folder of its own beside `target`, on the same disk.
    fn download_folder(target: &Path) -> PathBuf {
        target.with_file_name(format!(".{}.{}.download", FILE_NAME, nanoid!()))
    }

    /// Downloads the newest yt-dlp into `folder`, created: its path.
    async fn fetch_binary(folder: &Path) -> RsResult<PathBuf> {
        fs::create_dir(folder).await?;
        let downloaded_path = match timeout(DOWNLOAD_TIMEOUT, download_yt_dlp(folder)).await {
            Ok(result) => result?,
            Err(_) => {
                return Err(Error::Error(format!(
                    "YT-DLP download timed out after {} seconds",
                    DOWNLOAD_TIMEOUT.as_secs()
                )));
            }
        };

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mut permissions = fs::metadata(&downloaded_path).await?.permissions();
            permissions.set_mode(0o755);
            fs::set_permissions(&downloaded_path, permissions).await?;
        }
        Ok(downloaded_path)
    }

    /// Updates yt-dlp whatever its age, as an admin asked. The new one is downloaded and
    /// must tell its version before it replaces the old one, once nothing runs: runs
    /// start as usual meanwhile, and after [`IDLE_TIMEOUT`] the update gives up. A
    /// failure keeps the old one.
    pub async fn update_now() -> Result<(), ServerToolError> {
        let target = Self::managed_binary_path()
            .await
            .map_err(|error| Self::update_failed(ServerToolError::Install, error))?;
        let folder = Self::download_folder(&target);
        let result = Self::update_through(&folder, &target).await;
        let _ = fs::remove_dir_all(&folder).await;
        result
    }

    fn update_failed(step: ServerToolError, error: Error) -> ServerToolError {
        log_error(
            crate::tools::log::LogServiceType::Other,
            format!("Unable to update YT-DLP ({step:?}): {error}"),
        );
        step
    }

    async fn update_through(folder: &Path, target: &Path) -> Result<(), ServerToolError> {
        let downloaded = Self::fetch_binary(folder)
            .await
            .map_err(|error| Self::update_failed(ServerToolError::Download, error))?;
        process_tree::version_line(&downloaded, "--version", CHECK_TIMEOUT)
            .await
            .map_err(|error| Self::update_failed(ServerToolError::Run, error.into()))?;
        let Some((mut update_state, _execution_lock)) =
            idle(&YTDL_UPDATE_STATE, &YTDL_EXECUTION_LOCK, IDLE_TIMEOUT).await
        else {
            let error = Error::Error("still running".to_string());
            return Err(Self::update_failed(ServerToolError::Busy, error));
        };
        // One a stopped update left aside is put back first: installing removes it.
        #[cfg(windows)]
        Self::restore_windows_backup(target)
            .await
            .map_err(|error| Self::update_failed(ServerToolError::Install, error))?;
        Self::install_downloaded_binary(&downloaded, target)
            .await
            .map_err(|error| Self::update_failed(ServerToolError::Install, error))?;
        update_state.last_error = None;
        log_info(
            crate::tools::log::LogServiceType::Other,
            format!("Updated YT-DLP at {target:?}"),
        );
        Ok(())
    }

    #[cfg(not(windows))]
    async fn install_downloaded_binary(downloaded_path: &Path, target: &Path) -> RsResult<()> {
        fs::rename(downloaded_path, target).await?;
        Ok(())
    }

    #[cfg(windows)]
    fn windows_backup_path(target: &Path) -> PathBuf {
        target.with_file_name(format!("{}.backup", FILE_NAME))
    }

    #[cfg(windows)]
    async fn restore_windows_backup(target: &Path) -> RsResult<()> {
        let backup = Self::windows_backup_path(target);
        if fs::metadata(target).await.is_err() && fs::metadata(&backup).await.is_ok() {
            fs::rename(backup, target).await?;
        }
        Ok(())
    }

    #[cfg(windows)]
    async fn install_downloaded_binary(downloaded_path: &Path, target: &Path) -> RsResult<()> {
        let backup = Self::windows_backup_path(target);
        if fs::metadata(&backup).await.is_ok() {
            remove_file(&backup).await?;
        }

        if fs::metadata(target).await.is_err() {
            fs::rename(downloaded_path, target).await?;
            return Ok(());
        }

        fs::rename(target, &backup).await?;
        if let Err(install_error) = fs::rename(downloaded_path, target).await {
            if let Err(rollback_error) = fs::rename(&backup, target).await {
                return Err(Error::Error(format!(
                    "Unable to install YT-DLP ({}) or restore backup {:?} ({}); backup retained",
                    install_error, backup, rollback_error
                )));
            }
            return Err(install_error.into());
        }

        if let Err(error) = remove_file(&backup).await {
            log_error(
                crate::tools::log::LogServiceType::Other,
                format!("Unable to remove old YT-DLP backup {:?}: {}", backup, error),
            );
        }
        Ok(())
    }

    /// Reads the request with yt-dlp: its link, or its manifest
    /// ([`YtDlCommandBuilder::for_request`]), into a file of the server's temp folder,
    /// then `range` of that file. A manifest that fails gives its fallback file instead,
    /// when it has one: the request to read next.
    ///
    /// One download per video at a time: a read of the same request (see
    /// [`download_key`]) while it downloads waits for that download, and the file
    /// answers the same request for [`DOWNLOAD_KEEP`] (the range requests of a player).
    /// A read that follows its progress (a download into a library) downloads on its
    /// own. The server's session of the link's host is read once, for the key and the
    /// download; the fallback is the request's own (never the session's cookies, for
    /// another host).
    pub async fn request(
        &self,
        request: &RsRequest,
        range: Option<RangeDefinition>,
        progress: RsProgressCallback,
    ) -> RsResult<SourceRead> {
        check_not_blocked(request)?;
        let resolved = with_site_session(request).into_owned();
        let result = match progress {
            Some(progress) => self.download(&resolved, Some(progress)).await.map(Arc::new),
            None => {
                let (context, key) = (self.clone(), resolved_download_key(&resolved));
                DOWNLOADS
                    .run(key, move || async move {
                        context
                            .download(&resolved, None)
                            .await
                            .map(Arc::new)
                            .map_err(|error| error.to_string())
                    })
                    .await
                    .map_err(Error::Error)
            }
        };
        match (result, request.manifest_fallback()) {
            (Ok(download), _) => Ok(SourceRead::Stream(download.open(range).await?)),
            (Err(error), Some(fallback)) => {
                log_info(
                    crate::tools::log::LogServiceType::Plugin,
                    format!(
                        "yt-dlp could not read the manifest of {} ({error}); reading its fallback",
                        request.url
                    ),
                );
                Ok(SourceRead::Request(fallback))
            }
            (Err(error), None) => Err(error),
        }
    }

    /// Downloads a request that already has its session ([`with_site_session`]).
    async fn download(
        &self,
        resolved: &RsRequest,
        progress: RsProgressCallback,
    ) -> RsResult<YtdlDownload> {
        let mut command =
            YtDlCommandBuilder::for_resolved_request(resolved, &self.binary_path).await?;
        command.download(progress).await
    }

    pub async fn request_infos(&self, request: &RsRequest) -> RsResult<Option<SingleVideo>> {
        let mut command = YtDlCommandBuilder::for_request(request, &self.binary_path).await?;
        command.infos().await
    }

    pub async fn download_to(&self, request: &RsRequest) -> RsResult<PathBuf> {
        check_not_blocked(request)?;
        let request: &RsRequest = &with_site_session(request);
        let _execution_lock = YTDL_EXECUTION_LOCK.read().await;
        let mut process = YoutubeDl::new(request.url.to_owned());
        process.youtube_dl_path(&self.binary_path);
        process.socket_timeout("15");
        if let Some((_, agent)) = request
            .headers
            .iter()
            .flatten()
            .find(|(name, _)| name.trim().eq_ignore_ascii_case("user-agent"))
        {
            process.user_agent(agent);
        }

        let download_path = get_server_folder_path_array(vec![".cache"]).await?;
        let filename = format!("{}.mp4", nanoid!());
        let path = if let Some(cookies) = &request.cookies {
            let p = get_server_temp_file_path().await?;
            let mut file = File::create(&p).await?;
            file.write_all("# Netscape HTTP Cookie File\n".as_bytes())
                .await?;
            for cookie in cookies {
                file.write_all(format!("{}\n", cookie.netscape()).as_bytes())
                    .await?;
            }
            file.flush().await?;
            process.cookies(
                &p.as_os_str()
                    .to_str()
                    .ok_or(Error::Error("unable to parse cookies path".to_owned()))?
                    .to_owned(),
            );
            Some(p)
        } else {
            None
        };

        //args.f = 'bestvideo[ext=mp4]+bestaudio[ext=m4a]/best[ext=mp4]/best';
        process.extra_arg("--merge-output-format");
        process.extra_arg("mp4");
        //process.extra_arg("--postprocessorArgs");
        //process.extra_arg("'-c copy'");
        println!("path: {:?}", path);
        process
            .output_template(&filename)
            .download_to_async(&download_path)
            .await?;
        if let Some(p) = path {
            remove_file(p).await?;
        }

        Ok(download_path)
    }
}

/// A read of a host whose anti-bot check is awaited (an open verify blocker) is never
/// sent: it waits for the check (`Error::Blocked`), as the server's other reads do.
fn check_not_blocked(request: &RsRequest) -> RsResult<()> {
    match crate::model::blockers::Blockers::server().verify_blocking(&request.url) {
        Some(need) => Err(crate::model::error::Error::Blocked(need).into()),
        None => Ok(()),
    }
}

/// Reads a progress line printed by yt-dlp.
pub fn progress_from_ytdl(str: &str) -> Option<RsProgress> {
    let mut split = str.split("progress=");
    if let Some(progress_part) = split.nth(1) {
        let mut parts = progress_part.split("-");
        Some(RsProgress {
            media: None,
            id: nanoid!(),
            current: parts.next().and_then(|p| p.parse::<u64>().ok()),
            total: parts
                .next()
                .and_then(|p| p.replace("\"", "").parse::<u64>().ok()),
            kind: RsProgressType::Download,
            filename: None,
        })
    } else {
        None
    }
}

/// How long a downloaded video answers the same request again: see
/// [`YydlContext::request`].
pub const DOWNLOAD_KEEP: Duration = Duration::from_secs(5 * 60);
/// At most this many downloaded videos kept.
const DOWNLOADS_KEPT: usize = 8;

/// The downloads of yt-dlp reads, shared: see [`YydlContext::request`].
static DOWNLOADS: LazyLock<SharedRuns<String, Arc<YtdlDownload>, String>> =
    LazyLock::new(|| SharedRuns::new(DOWNLOAD_KEEP, DOWNLOADS_KEPT));

/// What tells a download from another: what yt-dlp is given of the request (its link,
/// manifest, headers, cookies and referer, with the server's session of its host),
/// hashed: a session stored, replaced or removed meanwhile starts another download.
pub fn download_key(request: &RsRequest) -> String {
    resolved_download_key(&with_site_session(request))
}

/// [`download_key`] of a request that already has its session.
fn resolved_download_key(request: &RsRequest) -> String {
    key_of(&serde_json::json!([
        request.url,
        request.manifest,
        request.headers,
        request.cookies,
        request.referer,
    ]))
}

/// Whether a download of the request is going on or kept (see [`YydlContext::request`]):
/// a range of its video is then read from it, its link not opened.
pub fn download_kept(request: &RsRequest) -> bool {
    DOWNLOADS.has(&download_key(request))
}

/// The prefix of the folders of downloads in the server's temp folder: those left by a
/// crash, or that Windows kept busy, go at the next start (`cleanup_orphaned_dirs`).
pub const DOWNLOAD_FOLDER_PREFIX: &str = "ytdl_";

/// A folder of the server's temp folder, removed when dropped: off the async threads,
/// tried again for a while on Windows (a file a reader just closed can stay busy a
/// moment), else left to the next start's sweep.
#[derive(Debug)]
struct TempFolder(PathBuf);

impl TempFolder {
    fn remove(path: &Path) {
        for attempt in 0..10 {
            match std::fs::remove_dir_all(path) {
                Ok(()) => return,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return,
                Err(error) if attempt == 9 => log_error(
                    crate::tools::log::LogServiceType::Other,
                    format!("Unable to remove {path:?} ({error}); removed at the next start"),
                ),
                Err(_) => std::thread::sleep(Duration::from_millis(200)),
            }
        }
    }
}

impl Drop for TempFolder {
    fn drop(&mut self) {
        let path = std::mem::take(&mut self.0);
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                runtime.spawn_blocking(move || Self::remove(&path));
            }
            Err(_) => Self::remove(&path),
        }
    }
}

/// A video yt-dlp downloaded, its folder removed once no one holds it (each reader
/// holds it until it is dropped).
#[derive(Debug)]
pub struct YtdlDownload {
    path: PathBuf,
    _folder: TempFolder,
}

/// A reader of a download, holding it: its folder stays while the reader lives, however
/// the reader is used. The file is closed before the download is let go.
struct DownloadReader {
    inner: AsyncReadPinBox,
    _download: Arc<YtdlDownload>,
}

impl tokio::io::AsyncRead for DownloadReader {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<io::Result<()>> {
        self.get_mut().inner.as_mut().poll_read(cx, buf)
    }
}

impl YtdlDownload {
    /// `range` of the video (all of it without one), its download held by the reader.
    pub async fn open(
        self: Arc<Self>,
        range: Option<RangeDefinition>,
    ) -> RsResult<FileStreamResult<AsyncReadPinBox>> {
        let file = File::open(&self.path).await.map_err(|err| {
            if err.kind() == std::io::ErrorKind::NotFound {
                SourcesError::NotFound(self.path.to_str().map(|a| a.to_string()))
            } else {
                SourcesError::Io(err)
            }
        })?;
        let total = file.metadata().await?.len();
        let mime = self.path.to_str().and_then(get_mime_from_filename);
        let name = self
            .path
            .file_name()
            .and_then(|p| p.to_str())
            .map(|f| f.to_owned());
        let mut reader = BufReader::new(file);
        let (inner, size, range): (AsyncReadPinBox, u64, Option<RangeResponse>) = match range {
            Some(range) => {
                let (start, end) = range
                    .resolve(total)
                    .ok_or(Error::RangeNotSatisfiable(total))?;
                reader.seek(io::SeekFrom::Start(start)).await?;
                let size = end - start + 1;
                let answered = RangeResponse {
                    size: Some(total),
                    start: Some(start),
                    end: Some(end),
                };
                (Box::pin(reader.take(size)), size, Some(answered))
            }
            None => (Box::pin(reader), total, None),
        };
        Ok(FileStreamResult {
            stream: Box::pin(DownloadReader {
                inner,
                _download: self,
            }),
            size: Some(size),
            accept_range: true,
            range,
            mime,
            name,
            cleanup: None,
        })
    }
}

pub enum ProgressStreamItem {
    Progress(RsProgress),
    Data(Result<Bytes, io::Error>),
}
pub struct YtDlCommandBuilder {
    cmd: Command,
    /// Files of the run (its cookies, its manifest), removed with the builder.
    temp_files: Vec<PathBuf>,
}

impl Drop for YtDlCommandBuilder {
    fn drop(&mut self) {
        for path in &self.temp_files {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// Whether yt-dlp may be given the link: `http(s)` only.
pub fn is_http_link(link: &str) -> bool {
    reqwest::Url::parse(link).is_ok_and(|url| matches!(url.scheme(), "http" | "https"))
}

/// The batch file line (`--batch-file`) that gives yt-dlp a manifest's data: a `data:`
/// URL, read by yt-dlp's generic extractor as a DASH or HLS manifest. Never a `file:`
/// URL: file links stay disabled in yt-dlp, so whatever links a manifest names (a client
/// sends requests too) only reach `http(s)`; a relative link resolves against the
/// `data:` URL and fails.
pub fn manifest_data_url(kind: RsManifestKind, data: &str) -> String {
    let mime = match kind {
        RsManifestKind::Dash => "application/dash+xml",
        RsManifestKind::Hls => "application/vnd.apple.mpegurl",
    };
    format!("data:{mime},{}", urlencoding::encode(data))
}

/// What ffmpeg may open when yt-dlp gives it a stream to download (an HLS playlist it
/// can't read itself, a live one…): network links only, never a `file:` URL a playlist
/// names. ffmpeg merging the downloaded files isn't concerned (`ffmpeg_i` is only the
/// downloader's inputs).
const FFMPEG_DOWNLOADER_ARGS: &str =
    "ffmpeg_i:-protocol_whitelist http,https,tls,tcp,crypto,httpproxy,data";

/// The largest manifest data read (a DASH or HLS manifest is a few KB).
pub const MANIFEST_DATA_MAX: usize = 512 * 1024;

/// Whether yt-dlp may read the manifest's data: at most [`MANIFEST_DATA_MAX`], and every
/// link it names (an HLS playlist's URIs and `URI` attributes; a DASH manifest's
/// `BaseURL`, segment templates and URLs, `xlink:href`…) is an `http(s)` URL or
/// relative (resolved against those, never against a file). The error says why not.
pub fn check_manifest(manifest: &RsRequestManifest) -> Result<(), String> {
    let Some(data) = &manifest.data else {
        return Ok(());
    };
    if data.len() > MANIFEST_DATA_MAX {
        return Err(format!(
            "a manifest of {} bytes, more than {MANIFEST_DATA_MAX}",
            data.len()
        ));
    }
    let links = match manifest.kind {
        RsManifestKind::Hls => hls_links(data)?,
        RsManifestKind::Dash => dash_links(data)?,
    };
    for link in links {
        check_manifest_link(&link)?;
    }
    Ok(())
}

/// An `http(s)` URL, or a relative link (no scheme): an `http(s)` URL once resolved
/// against an `http(s)` one.
fn check_manifest_link(link: &str) -> Result<(), String> {
    let base = reqwest::Url::parse("https://manifest.invalid/");
    match base.and_then(|base| base.join(link.trim())) {
        Ok(url) if matches!(url.scheme(), "http" | "https") => Ok(()),
        _ => Err(format!("a manifest naming {link}, not an http(s) link")),
    }
}

/// The links of an HLS playlist: its lines that aren't tags, and the `URI` attributes of
/// its tags. Lines split as yt-dlp and ffmpeg split them. Variables (`EXT-X-DEFINE`)
/// would hide links: refused.
fn hls_links(data: &str) -> Result<Vec<String>, String> {
    let breaks = [
        '\n', '\r', '\x0b', '\x0c', '\x1c', '\x1d', '\x1e', '\u{85}', '\u{2028}', '\u{2029}',
    ];
    let mut links = vec![];
    for line in data.split(breaks).map(str::trim) {
        if line.is_empty() {
            continue;
        }
        if !line.starts_with('#') {
            links.push(line.to_string());
            continue;
        }
        // ASCII upper case: the same byte offsets.
        let upper = line.to_ascii_uppercase();
        if upper.starts_with("#EXT-X-DEFINE") {
            return Err("an HLS playlist with variables (EXT-X-DEFINE)".to_string());
        }
        let mut from = 0;
        while let Some(at) = upper[from..].find("URI=") {
            let start = from + at + "URI=".len();
            let rest = &line[start..];
            let value = match rest.strip_prefix('"') {
                Some(quoted) => quoted.split('"').next(),
                None => rest.split(',').next(),
            };
            links.extend(value.map(str::to_string));
            from = start;
        }
    }
    Ok(links)
}

/// The links of a DASH manifest: the text of its `BaseURL`, `Location` and
/// `PatchLocation`, its attributes naming links (`media`, `initialization`, `sourceURL`,
/// `index`, `bitstreamSwitching`, `xlink:href`, a `UTCTiming`'s `value`) and its
/// `Representation` ids (a `$RepresentationID$` template puts them in a link). A
/// document type (entities could hide links) is refused, as is a manifest that isn't
/// XML.
fn dash_links(data: &str) -> Result<Vec<String>, String> {
    use xml::reader::{EventReader, ParserConfig, XmlEvent};
    if data.to_ascii_lowercase().contains("<!doctype") {
        return Err("a DASH manifest with a document type".to_string());
    }
    let config = ParserConfig::new()
        .cdata_to_characters(true)
        .coalesce_characters(true);
    let mut links = vec![];
    // Inside an element whose text is a link.
    let mut in_link = false;
    for event in EventReader::new_with_config(data.as_bytes(), config) {
        match event.map_err(|error| format!("a DASH manifest that isn't XML: {error}"))? {
            XmlEvent::StartElement {
                name, attributes, ..
            } => {
                let element = name.local_name.as_str();
                in_link = matches!(element, "BaseURL" | "Location" | "PatchLocation");
                for attribute in attributes {
                    let is_link = match attribute.name.local_name.as_str() {
                        "media" | "initialization" | "sourceURL" | "index"
                        | "bitstreamSwitching" | "href" => true,
                        "value" => element == "UTCTiming",
                        "id" => element == "Representation",
                        _ => false,
                    };
                    if is_link {
                        links.push(attribute.value);
                    }
                }
            }
            XmlEvent::Characters(text) if in_link => links.push(text),
            XmlEvent::EndElement { .. } => in_link = false,
            _ => {}
        }
    }
    Ok(links)
}

impl YtDlCommandBuilder {
    /// The command, its downloader never opening a local file
    /// ([`FFMPEG_DOWNLOADER_ARGS`]).
    fn command(binary_path: &Path) -> Command {
        let mut cmd = Command::new(binary_path);
        cmd.arg("--downloader-args").arg(FFMPEG_DOWNLOADER_ARGS);
        cmd
    }

    pub fn new(path: &str, binary_path: &Path) -> Self {
        let mut cmd = Self::command(binary_path);
        cmd.arg(path);
        Self {
            cmd,
            temp_files: vec![],
        }
    }

    /// The command reading a request: its link, with its cookies, headers and referer.
    /// A request with a manifest is read by yt-dlp's generic extractor as a manifest:
    /// from its data when it has some (a `data:` URL in a batch file in the server's
    /// temp folder, [`manifest_data_url`]; the link is never opened), else from the link,
    /// the manifest's own. A link must be `http(s)` and a manifest's data pass
    /// [`check_manifest`]: a client's request never gives yt-dlp a `file:` URL or an
    /// option.
    pub async fn for_request(request: &RsRequest, binary_path: &Path) -> RsResult<Self> {
        // The server's session of the link's host, when it has one.
        Self::for_resolved_request(&with_site_session(request), binary_path).await
    }

    /// [`Self::for_request`] for a request that already has its session
    /// ([`with_site_session`]).
    async fn for_resolved_request(request: &RsRequest, binary_path: &Path) -> RsResult<Self> {
        let mut builder = Self {
            cmd: Self::command(binary_path),
            temp_files: vec![],
        };
        if let Some(manifest) = &request.manifest {
            check_manifest(manifest)
                .map_err(|reason| Error::Error(format!("yt-dlp doesn't read {reason}")))?;
            builder.cmd.arg("--force-generic-extractor");
            if let Some(data) = &manifest.data {
                let batch = get_server_temp_file_path().await?;
                builder.temp_files.push(batch.clone());
                fs::write(
                    &batch,
                    format!("{}\n", manifest_data_url(manifest.kind, data)),
                )
                .await?;
                builder.cmd.arg("--batch-file").arg(&batch);
                builder.set_request(request).await?;
                return Ok(builder);
            }
        }
        if !is_http_link(&request.url) {
            return Err(Error::Error(format!(
                "yt-dlp reads only http(s) links, not {}",
                request.url
            )));
        }
        builder.cmd.arg(&request.url);
        builder.set_request(request).await?;
        Ok(builder)
    }

    pub async fn set_request(&mut self, request: &RsRequest) -> RsResult<()> {
        if let Some(cookies) = &request.cookies {
            self.set_cookies(cookies).await?;
        }
        if let Some(headers) = &request.headers {
            for header in headers {
                self.add_header(&header.0, &header.1);
            }
        }

        if let Some(referer) = &request.referer {
            self.add_referer(&referer);
        }
        Ok(())
    }

    pub fn add_referer(&mut self, referer: &str) -> &mut Self {
        self.cmd.arg("--referer").arg(referer);
        //println!("REFERER {}", referer);
        self
    }
    pub fn add_header(&mut self, name: &str, value: &str) -> &mut Self {
        self.cmd
            .arg("--add-headers")
            .arg(format!("{}:{}", name, value));
        self
    }
    /// Ex: Path to cookies file in netscape format
    pub async fn set_cookies(&mut self, cookies: &Vec<RsCookie>) -> RsResult<&mut Self> {
        let p = get_server_temp_file_path().await?;
        let mut file = File::create(&p).await?;
        file.write_all("# Netscape HTTP Cookie File\n".as_bytes())
            .await?;
        for cookie in cookies {
            file.write_all(format!("{}\n", cookie.netscape()).as_bytes())
                .await?;
        }
        file.flush().await?;

        self.cmd.arg("--cookies").arg(&p);
        self.temp_files.push(p);
        Ok(self)
    }

    pub async fn run_with_cache(
        &mut self,
        progress: RsProgressCallback,
    ) -> RsResult<FileStreamResult<AsyncReadPinBox>> {
        Arc::new(self.download(progress).await?).open(None).await
    }

    /// Downloads the video into a folder of the server's temp folder, removed with the
    /// answer (or when the download fails or is dropped: its process is stopped).
    pub async fn download(&mut self, progress: RsProgressCallback) -> RsResult<YtdlDownload> {
        let _execution_lock = YTDL_EXECUTION_LOCK.read().await;
        let folder = TempFolder(
            get_server_file_path_array(vec![
                ".cache",
                &format!("{DOWNLOAD_FOLDER_PREFIX}{}", nanoid!()),
            ])
            .await?,
        );
        let fileroot = nanoid!();
        self.cmd
            .arg("--write-info-json")
            .arg("-f")
            //.arg("best/bestvideo+bestaudio")
            .arg("bestvideo+bestaudio/best")
            .arg("--merge-output-format")
            .arg("mp4")
            .arg("--remux-video")
            .arg("mp4")
            .arg("--progress-template")
            .arg("\"download:progress=%(progress.downloaded_bytes)s-%(progress.total_bytes)s\"")
            .arg("-P")
            .arg(&folder.0)
            .arg("-o")
            .arg(format!("{}.%(ext)s", fileroot))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            // Stopped with whatever reads it, never left writing to a closed pipe.
            .kill_on_drop(true);
        //.stderr(Stdio::piped());
        // Its whole tree (yt-dlp's worker, ffmpeg) stopped with it: no process left
        // writing into the folder. Declared after the child: dropped first.
        let (mut child, mut tree) = ProcessTree::spawn(&mut self.cmd)?;

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| Error::Error("yt-dlp has no output".to_owned()))?;
        let mut out = ReaderStream::new(stdout).filter_map(|f| {
            f.ok()
                .and_then(|b| from_utf8(&b).ok().and_then(progress_from_ytdl))
        });
        // Its output is read to the end, even when no one follows the progress: a full
        // pipe would stop yt-dlp.
        while let Some(p) = out.next().await {
            if let Some(progress) = &progress {
                let _ = progress.send(p).await;
            }
        }

        let status = match child.wait().await {
            Ok(status) => {
                tree.finished();
                status
            }
            Err(error) => {
                log_error(
                    crate::tools::log::LogServiceType::Plugin,
                    format!("YTDLP error {:?}", error),
                );
                return Err(error.into());
            }
        };
        // A failed run leaves partial files (removed with the folder): none of them is
        // the video.
        if !status.success() {
            return Err(Error::Error(format!("yt-dlp failed ({status})")));
        }

        let path = folder
            .0
            .read_dir()?
            .filter_map(|f| f.ok())
            .map(|f| f.path())
            .find(|path| {
                path.file_name()
                    .and_then(|p| p.to_str())
                    .is_some_and(|p| p.starts_with(&fileroot) && !p.ends_with(".json"))
            })
            .ok_or(Error::Error("unable to get ytdl output path".to_owned()))?;
        Ok(YtdlDownload {
            path,
            _folder: folder,
        })
    }

    pub async fn infos(&mut self) -> RsResult<Option<SingleVideo>> {
        let _execution_lock = YTDL_EXECUTION_LOCK.read().await;
        self.cmd.arg("-J");
        //.stderr(Stdio::piped());
        let output = self.cmd.output().await?;

        let processed = YtDlCommandBuilder::process_json_output(output.stdout)?.into_single_video();
        Ok(processed)
    }

    fn process_json_output(stdout: Vec<u8>) -> Result<YoutubeDlOutput, Error> {
        use serde_json::json;

        let value: Value = serde_json::from_reader(stdout.as_slice())?;

        let is_playlist = value["_type"] == json!("playlist");
        if is_playlist {
            let playlist: Playlist = serde_json::from_value(value)?;
            Ok(YoutubeDlOutput::Playlist(Box::new(playlist)))
        } else {
            let video: SingleVideo = serde_json::from_value(value)?;
            Ok(YoutubeDlOutput::SingleVideo(Box::new(video)))
        }
    }

    pub async fn run(
        &mut self,
    ) -> Result<Pin<Box<dyn Stream<Item = ProgressStreamItem> + Send>>, Error> {
        let execution_lock = YTDL_EXECUTION_LOCK.clone().read_owned().await;
        self.cmd
            .arg("-f")
            //.arg("best/bestvideo+bestaudio")
            .arg("bestvideo+bestaudio/best")
            .arg("--merge-output-format")
            .arg("mp4")
            .arg("--remux-video")
            .arg("mp4")
            .arg("--recode-video")
            .arg("mp4")
            .arg("--progress-template")
            .arg("\"download:progress=%(progress.downloaded_bytes)s-%(progress.total_bytes)s\"")
            .arg("-o")
            .arg("-")
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = self.cmd.spawn()?;

        let stdout =
            ReaderStream::new(child.stdout.take().unwrap()).map(|b| ProgressStreamItem::Data(b));
        let stderr = ReaderStream::new(child.stderr.take().unwrap()).filter_map(|f| {
            let r = f.ok().and_then(|b| {
                from_utf8(&b).ok().and_then(|b| {
                    progress_from_ytdl(b).and_then(|p| Some(ProgressStreamItem::Progress(p)))
                })
            });
            r
        });

        // Removed once the run ends, not with the builder.
        let temp_files = std::mem::take(&mut self.temp_files);
        tokio::spawn(async move {
            let _execution_lock = execution_lock;
            let r = child.wait().await;
            if let Err(error) = r {
                log_error(
                    crate::tools::log::LogServiceType::Plugin,
                    format!("YTDLP error {:?}", error),
                );
            }
            for path in temp_files {
                let _ = remove_file(path).await;
            }
        });

        let merged = stdout.merge(stderr);

        Ok(Box::pin(merged))
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_read_of_a_host_waiting_for_its_check_never_runs_yt_dlp() {
        use crate::model::blockers::{Blockers, blocker_need, verify_need};
        // The server's blockers: a domain no other test uses.
        let need = verify_need("https://www.ytdl-waiting.example/check").unwrap();
        Blockers::server().open(need.clone(), Blockers::server().seen());
        // A manifest's link too: what `YydlContext::request` and `download_to` check first.
        let request = RsRequest::from_url("https://media.ytdl-waiting.example/master.m3u8");
        let error = super::check_not_blocked(&request).unwrap_err();
        assert_eq!(blocker_need(&error), Some(need));
        assert!(
            super::check_not_blocked(&RsRequest::from_url("https://ytdl-free.example/v")).is_ok()
        );
    }

    #[tokio::test]
    async fn an_update_gives_up_when_a_weekly_one_waits_for_a_run() {
        // Locks of their own: other tests run yt-dlp.
        let state: &'static Mutex<YtdlUpdateState> = Box::leak(Box::default());
        let execution: &'static RwLock<()> = Box::leak(Box::default());
        let run = execution.read().await;
        let weekly = tokio::spawn(async move {
            let _state = state.lock().await;
            let _execution = execution.write().await;
        });
        while state.try_lock().is_ok() {
            tokio::task::yield_now().await;
        }
        let asked = timeout(
            Duration::from_secs(30),
            idle(state, execution, Duration::from_secs(1)),
        );
        assert!(asked.await.expect("never waits for the state").is_none());
        drop(run);
        weekly.await.unwrap();
        assert!(idle(state, execution, Duration::ZERO).await.is_some());
    }

    /// Run with `cargo test --bin redseat-rust yt_dlp_is_updated -- --ignored --nocapture`:
    /// in a folder of its own, never the server's.
    #[tokio::test]
    #[ignore = "downloads yt-dlp"]
    async fn yt_dlp_is_updated_once_nothing_runs() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join(FILE_NAME);
        std::fs::write(&target, b"old").unwrap();
        let run = YTDL_EXECUTION_LOCK.clone().read_owned().await;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(15)).await;
            drop(run);
        });
        let folder = YydlContext::download_folder(&target);
        YydlContext::update_through(&folder, &target).await.unwrap();
        let version = process_tree::version_line(&target, "--version", CHECK_TIMEOUT).await;
        println!("{version:?}");
        assert!(version.is_ok());
        assert!(!YydlContext::binary_needs_update(&target).await);
    }

    use std::io;

    use bytes::Bytes;
    use tokio::{io::copy, join, sync::mpsc};
    use tokio_stream::{StreamExt, StreamMap};
    use tokio_util::io::ReaderStream;

    use crate::domain::library::LibraryRole;

    use super::*;

    #[tokio::test]
    async fn test_stream2() -> RsResult<()> {
        let mut reader = YtDlCommandBuilder::new(
            "https://www.youtube.com/watch?v=8kGIlALKO-s",
            Path::new(FILE_NAME),
        )
        .run()
        .await?;
        let mut file: File = File::create(std::env::temp_dir().join("test1.webm")).await?;

        while let Some(data) = reader.next().await {
            match data {
                ProgressStreamItem::Progress(p) => println!("progress: {:?}", p),
                ProgressStreamItem::Data(b) => {
                    file.write_all(&b?).await?;
                }
            };
        }

        Ok(())
    }

    #[tokio::test]
    #[ignore] // requires network + yt-dlp binary
    async fn test_run_with_cache() -> RsResult<()> {
        let (tx_progress, mut rx_progress) = mpsc::channel::<RsProgress>(100);

        tokio::spawn(async move {
            while let Some(progress) = rx_progress.recv().await {
                println!("PROGRESS {:?}", progress);
            }
            println!("Finished progress");
        });

        let path = YtDlCommandBuilder::new(
            "https://www.youtube.com/watch?v=8kGIlALKO-s",
            Path::new(FILE_NAME),
        )
        .run_with_cache(Some(tx_progress))
        .await?;

        println!("PATH: {:?}", path.mime);

        Ok(())
    }

    #[tokio::test]
    #[ignore] // requires network + yt-dlp binary
    async fn test_run_infos() -> RsResult<()> {
        let path = YtDlCommandBuilder::new(
            "https://www.youtube.com/watch?v=-t7Aa6Dr4pI",
            Path::new(FILE_NAME),
        )
        .infos()
        .await?;

        println!("TAGS: {:?}", path.as_ref().and_then(|r| r.tags.clone()));
        assert!(path.unwrap().tags.unwrap().contains(&"axum".to_owned()));

        Ok(())
    }

    #[test]
    fn refreshes_missing_and_expired_binaries() {
        let now = SystemTime::UNIX_EPOCH + Duration::from_secs(30 * 24 * 60 * 60);

        assert!(YydlContext::should_update(None, now));
        assert!(!YydlContext::should_update(
            Some(now - UPDATE_INTERVAL + Duration::from_secs(1)),
            now
        ));
        assert!(YydlContext::should_update(Some(now - UPDATE_INTERVAL), now));
    }

    #[test]
    fn recognizes_recent_failed_update_attempts() {
        let now = Instant::now();
        let state = YtdlUpdateState {
            last_attempt: Some(now),
            last_error: Some("offline".to_string()),
        };

        assert!(state.attempted_recently(now));
        assert_eq!(state.last_error.as_deref(), Some("offline"));
        assert!(!state.attempted_recently(now + UPDATE_RETRY_INTERVAL));
    }

    #[test]
    fn command_uses_the_managed_binary_path() {
        let binary_path = Path::new("managed-tools").join(FILE_NAME);
        let command = YtDlCommandBuilder::new("https://example.com/video", &binary_path);

        assert_eq!(command.cmd.as_std().get_program(), binary_path.as_os_str());
    }

    fn args(command: &YtDlCommandBuilder) -> Vec<String> {
        command
            .cmd
            .as_std()
            .get_args()
            .map(|arg| arg.to_string_lossy().into_owned())
            .collect()
    }

    fn manifest_request(data: Option<&str>) -> RsRequest {
        use rs_plugin_common_interfaces::request::RsRequestManifest;
        RsRequest {
            url: "https://www.site.example/p/abc/1.mp4".into(),
            headers: Some(vec![("User-Agent".into(), "Mozilla/5.0".into())]),
            manifest: Some(RsRequestManifest {
                kind: RsManifestKind::Dash,
                data: data.map(str::to_string),
                fallback: Some("https://cdn.site.example/720.mp4".into()),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn a_download_is_shared_only_with_the_same_request() {
        let request = manifest_request(Some("<MPD/>"));
        let key = download_key(&request);
        // What yt-dlp isn't given (a title, a status) doesn't matter.
        assert_eq!(
            key,
            download_key(&RsRequest {
                title: Some("A title".into()),
                status: rs_plugin_common_interfaces::request::RsRequestStatus::FinalPublic,
                ..request.clone()
            })
        );
        let mut other_data = request.clone();
        other_data.manifest.as_mut().unwrap().data = Some("<MPD></MPD>".into());
        for other in [
            other_data,
            RsRequest {
                url: "https://www.site.example/p/abd/1.mp4".into(),
                ..request.clone()
            },
            RsRequest {
                headers: None,
                ..request.clone()
            },
            RsRequest {
                cookies: Some(vec![RsCookie {
                    name: "session".into(),
                    value: "s".into(),
                    ..Default::default()
                }]),
                ..request.clone()
            },
            RsRequest {
                referer: Some("https://site.example/".into()),
                ..request.clone()
            },
        ] {
            assert_ne!(key, download_key(&other));
        }
    }

    #[test]
    fn a_download_is_not_shared_across_a_session_change() {
        use crate::{domain::blocker::SiteSession, model::site_sessions::SiteSessions};
        let request = RsRequest {
            url: "https://www.ytdl-key-session.example/v/1".into(),
            ..Default::default()
        };
        let before = download_key(&request);
        // A domain of this test only: the server's sessions are shared by the tests.
        let session = SiteSessions::server().insert_for_tests(SiteSession {
            domain: "ytdl-key-session.example".into(),
            user_agent: "Browser/1".into(),
            cookies: vec![],
            stored: 1,
        });
        assert_ne!(before, download_key(&request));
        drop(session);
        assert_eq!(before, download_key(&request));
    }

    #[tokio::test]
    async fn a_cookie_header_and_a_session_go_to_yt_dlp_in_its_cookies_file() {
        use crate::{domain::blocker::SiteSession, model::site_sessions::SiteSessions};
        // A domain of this test only: the server's sessions are shared by the tests.
        let _session = SiteSessions::server().insert_for_tests(SiteSession {
            domain: "ytdl-cookie-header.example".into(),
            user_agent: "Browser/1".into(),
            cookies: vec![
                RsCookie {
                    domain: ".ytdl-cookie-header.example".into(),
                    path: "/".into(),
                    name: "clearance".into(),
                    value: "c".into(),
                    ..Default::default()
                },
                RsCookie {
                    domain: ".ytdl-cookie-header.example".into(),
                    path: "/".into(),
                    name: "sid".into(),
                    value: "session".into(),
                    ..Default::default()
                },
            ],
            stored: 1,
        });
        let request = RsRequest {
            url: "https://www.ytdl-cookie-header.example/v/1".into(),
            headers: Some(vec![("Cookie".into(), "sid=own; lang=fr".into())]),
            ..Default::default()
        };
        let command = YtDlCommandBuilder::for_request(&request, Path::new(FILE_NAME))
            .await
            .unwrap();
        let args = args(&command);
        assert!(
            !args
                .iter()
                .any(|arg| arg.to_ascii_lowercase().starts_with("cookie:"))
        );
        assert!(args.contains(&"User-Agent:Browser/1".to_string()));
        let file = &command.temp_files[0];
        let text = fs::read_to_string(file).await.unwrap();
        // The header's cookies are of the link's host (a cookie jar never sends one
        // without domain) and win over the session's of the same name.
        assert_eq!(
            text,
            "# Netscape HTTP Cookie File\n\
             www.ytdl-cookie-header.example\tFALSE\t/\tFALSE\t\tsid\town\n\
             www.ytdl-cookie-header.example\tFALSE\t/\tFALSE\t\tlang\tfr\n\
             .ytdl-cookie-header.example\tTRUE\t/\tFALSE\t\tclearance\tc\n"
        );
    }

    #[tokio::test]
    async fn a_download_serves_ranges_and_is_removed_after_its_last_reader() {
        use tokio::io::AsyncReadExt;
        let folder = std::env::temp_dir().join(format!("redseat-ytdl-{}", nanoid!()));
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join("video.mp4");
        let content: Vec<u8> = (0..=255u8).cycle().take(2000).collect();
        std::fs::write(&path, &content).unwrap();
        let download = Arc::new(YtdlDownload {
            path,
            _folder: TempFolder(folder.clone()),
        });

        let mut read = Arc::clone(&download)
            .open(Some(RangeDefinition {
                start: Some(1500),
                end: Some(1599),
            }))
            .await
            .unwrap();
        assert_eq!(read.size, Some(100));
        assert!(read.accept_range);
        let answered = read.range.as_ref().unwrap();
        assert_eq!(
            (answered.start, answered.end, answered.size),
            (Some(1500), Some(1599), Some(2000))
        );
        assert_eq!(read.mime.as_deref(), Some("video/mp4"));
        let mut bytes = vec![];
        read.stream.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, content[1500..1600]);

        let mut whole = Arc::clone(&download).open(None).await.unwrap();
        assert_eq!((whole.size, whole.range.is_none()), (Some(2000), true));
        assert!(
            Arc::clone(&download)
                .open(Some(RangeDefinition {
                    start: Some(2000),
                    end: None,
                }))
                .await
                .is_err()
        );

        // Kept while a reader holds it.
        drop(download);
        drop(read);
        assert!(folder.exists());
        let mut bytes = vec![];
        whole.stream.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, content);
        drop(whole);
        // Removed off the async threads.
        for _ in 0..100 {
            if !folder.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!folder.exists());
    }

    /// The folder stays while a reader lives, even moved out of its read (its cleanup
    /// isn't what holds it).
    #[tokio::test]
    async fn a_reader_moved_out_of_its_read_holds_the_download() {
        use tokio::io::AsyncReadExt;
        let folder = std::env::temp_dir().join(format!("redseat-ytdl-{}", nanoid!()));
        std::fs::create_dir(&folder).unwrap();
        let path = folder.join("video.mp4");
        std::fs::write(&path, b"video").unwrap();
        let download = Arc::new(YtdlDownload {
            path,
            _folder: TempFolder(folder.clone()),
        });
        let read = download.open(None).await.unwrap();
        assert!(read.cleanup.is_none());
        let mut stream = read.stream;
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(folder.exists());
        let mut bytes = vec![];
        stream.read_to_end(&mut bytes).await.unwrap();
        assert_eq!(bytes, b"video");
        drop(stream);
        for _ in 0..100 {
            if !folder.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert!(!folder.exists());
    }

    fn hls(data: &str) -> Result<(), String> {
        check_manifest(&RsRequestManifest {
            kind: RsManifestKind::Hls,
            data: Some(data.to_string()),
            fallback: None,
        })
    }

    fn dash(data: &str) -> Result<(), String> {
        check_manifest(&RsRequestManifest {
            kind: RsManifestKind::Dash,
            data: Some(data.to_string()),
            fallback: None,
        })
    }

    #[test]
    fn a_manifest_names_only_http_links() {
        let links_ok = [
            "https://cdn.site.example/v/1.ts",
            "http://cdn.site.example/v/1.ts",
            "segment-1.ts",
            "../v/1.ts",
            "/v/1.ts",
        ];
        let links_refused = [
            "file:///etc/passwd",
            "FILE:///C:/Users/a/video.mp4",
            "  file:///etc/passwd",
            "fi\tle:///etc/passwd",
            "C:\\Users\\a\\video.mp4",
            "data:video/mp2t;base64,AAAA",
            "ftp://site.example/1.ts",
            "concat:a.ts|b.ts",
            "crypto+file:///etc/key",
        ];
        for link in links_ok {
            let playlist = format!("#EXTM3U\n#EXTINF:2.0,\n{link}\n#EXT-X-ENDLIST\n");
            assert!(hls(&playlist).is_ok(), "{link}");
        }
        for link in links_refused {
            let playlist = format!("#EXTM3U\n#EXTINF:2.0,\n{link}\n#EXT-X-ENDLIST\n");
            assert!(hls(&playlist).is_err(), "{link}");
            // Every line break yt-dlp or ffmpeg knows.
            for line_break in ["\r", "\x0b", "\u{2028}"] {
                let playlist = format!("#EXTM3U{line_break}{link}");
                assert!(hls(&playlist).is_err(), "{link} {line_break:?}");
            }
        }
    }

    #[test]
    fn an_hls_playlist_s_uri_attributes_are_links() {
        let ok = r#"#EXTM3U
#EXT-X-KEY:METHOD=AES-128,URI="https://keys.site.example/k1",IV=0x1
#EXT-X-MAP:URI="init.mp4"
#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",NAME="en",URI="https://cdn.site.example/a.m3u8"
#EXT-X-STREAM-INF:BANDWIDTH=800000
https://cdn.site.example/v.m3u8"#;
        assert_eq!(hls(ok), Ok(()));
        for tag in [
            r#"#EXT-X-KEY:METHOD=AES-128,URI="file:///etc/key""#,
            r#"#EXT-X-MAP:URI="file:///C:/a/init.mp4",BYTERANGE="1@0""#,
            r#"#EXT-X-MEDIA:TYPE=AUDIO,GROUP-ID="a",uri="file:///a.m3u8""#,
            r#"#EXT-X-I-FRAME-STREAM-INF:BANDWIDTH=1,URI=file:///a.m3u8"#,
            r#"#EXT-X-SESSION-KEY:METHOD=AES-128,URI="data:text/plain,k""#,
            r#"#EXT-X-DEFINE:NAME="p",VALUE="https://cdn.site.example/""#,
        ] {
            assert!(
                hls(&format!("#EXTM3U\n{tag}\nhttps://cdn.site.example/1.ts")).is_err(),
                "{tag}"
            );
        }
    }

    #[test]
    fn a_dash_manifest_s_link_attributes_are_links() {
        let mpd = |inside: &str| {
            format!(
                r#"<?xml version="1.0"?><MPD xmlns="urn:mpeg:dash:schema:mpd:2011" xmlns:xlink="http://www.w3.org/1999/xlink" type="static"><Period>{inside}</Period></MPD>"#
            )
        };
        let ok = mpd(
            r#"<BaseURL>https://cdn.site.example/v/</BaseURL><AdaptationSet mimeType="video/mp4"><SegmentTemplate media="$RepresentationID$/$Number$.m4s" initialization="$RepresentationID$/init.mp4"/><Representation id="v1" bandwidth="1"><BaseURL>720/</BaseURL></Representation></AdaptationSet>"#,
        );
        assert_eq!(dash(&ok), Ok(()));
        for inside in [
            r#"<BaseURL>file:///etc/</BaseURL>"#,
            r#"<BaseURL><![CDATA[file:///etc/]]></BaseURL>"#,
            r#"<BaseURL>&#102;ile:///etc/</BaseURL>"#,
            r#"<AdaptationSet><SegmentTemplate media="file:///$Number$.m4s"/></AdaptationSet>"#,
            r#"<AdaptationSet><SegmentTemplate initialization="file:///init.mp4"/></AdaptationSet>"#,
            r#"<AdaptationSet><Representation id="v"><SegmentList><Initialization sourceURL="file:///i.mp4"/><SegmentURL media="https://cdn.site.example/1.m4s" index="file:///x"/></SegmentList></Representation></AdaptationSet>"#,
            r#"<AdaptationSet><SegmentTemplate media="$RepresentationID$"/><Representation id="file:///etc/passwd"/></AdaptationSet>"#,
            r#"<AdaptationSet xlink:href="file:///a.xml"/>"#,
            r#"<AdaptationSet><Representation id="v"><BaseURL>data:video/mp4,a</BaseURL></Representation></AdaptationSet>"#,
        ] {
            assert!(dash(&mpd(inside)).is_err(), "{inside}");
        }
        assert!(dash(r#"<MPD><Location>file:///m.mpd</Location></MPD>"#).is_err());
        assert!(dash(r#"<MPD><UTCTiming schemeIdUri="urn:mpeg:dash:utc:http-xsdate:2014" value="file:///t"/></MPD>"#).is_err());
        // Entities could hide a link; not XML isn't read.
        assert!(
            dash(r#"<!DOCTYPE MPD [<!ENTITY f "file:///etc/">]><MPD><BaseURL>&f;</BaseURL></MPD>"#)
                .is_err()
        );
        assert!(dash("<MPD><BaseURL>https://cdn.site.example/</MPD>").is_err());
    }

    #[test]
    fn a_manifest_is_at_most_its_limit() {
        let segment = "#EXTINF:2.0,\nhttps://cdn.site.example/1.ts\n";
        let fits = segment.repeat(MANIFEST_DATA_MAX / segment.len());
        assert_eq!(hls(&fits), Ok(()));
        assert!(hls(&format!("{fits}{segment}")).is_err());
        // A manifest read from its link has no data to check.
        assert_eq!(
            check_manifest(&RsRequestManifest {
                kind: RsManifestKind::Hls,
                data: None,
                fallback: None,
            }),
            Ok(())
        );
    }

    #[tokio::test]
    async fn a_manifest_naming_a_file_is_never_given_to_yt_dlp() {
        let request = manifest_request(Some(r#"<MPD><BaseURL>file:///etc/</BaseURL></MPD>"#));
        assert!(
            YtDlCommandBuilder::for_request(&request, Path::new(FILE_NAME))
                .await
                .is_err()
        );
    }

    #[test]
    fn a_manifest_data_is_a_data_url() {
        assert_eq!(
            manifest_data_url(RsManifestKind::Dash, "<MPD a=\"1\"/>\n"),
            "data:application/dash+xml,%3CMPD%20a%3D%221%22%2F%3E%0A"
        );
        assert!(
            manifest_data_url(RsManifestKind::Hls, "#EXTM3U")
                .starts_with("data:application/vnd.apple.mpegurl,")
        );
    }

    #[tokio::test]
    async fn a_manifest_with_data_is_read_from_a_batch_file_never_from_its_link() {
        let binary = Path::new(FILE_NAME);
        let command = YtDlCommandBuilder::for_request(&manifest_request(Some("<MPD/>")), binary)
            .await
            .unwrap();
        let args = args(&command);
        assert_eq!(command.temp_files.len(), 1);
        let batch = command.temp_files[0].clone();
        assert_eq!(
            args,
            [
                "--downloader-args",
                FFMPEG_DOWNLOADER_ARGS,
                "--force-generic-extractor",
                "--batch-file",
                &batch.to_string_lossy(),
                "--add-headers",
                "User-Agent:Mozilla/5.0"
            ]
        );
        // File links stay disabled: a manifest's links only reach http(s).
        assert!(!args.iter().any(|arg| arg.contains("file-urls")));
        assert_eq!(
            fs::read_to_string(&batch).await.unwrap(),
            "data:application/dash+xml,%3CMPD%2F%3E\n"
        );
        drop(command);
        assert!(fs::metadata(&batch).await.is_err());
    }

    #[tokio::test]
    async fn a_manifest_without_data_is_its_link_read_as_a_manifest() {
        let binary = Path::new(FILE_NAME);
        let command = YtDlCommandBuilder::for_request(&manifest_request(None), binary)
            .await
            .unwrap();
        assert_eq!(
            args(&command),
            [
                "--downloader-args",
                FFMPEG_DOWNLOADER_ARGS,
                "--force-generic-extractor",
                "https://www.site.example/p/abc/1.mp4",
                "--add-headers",
                "User-Agent:Mozilla/5.0"
            ]
        );
        assert!(command.temp_files.is_empty());

        let plain = RsRequest {
            url: "https://video.site.example/watch/1".into(),
            ..Default::default()
        };
        let command = YtDlCommandBuilder::for_request(&plain, binary)
            .await
            .unwrap();
        assert_eq!(
            args(&command),
            [
                "--downloader-args",
                FFMPEG_DOWNLOADER_ARGS,
                "https://video.site.example/watch/1"
            ]
        );

        // Never a file URL or an option, with a manifest or not.
        for link in ["file:///etc/passwd", "--exec=echo", "/etc/passwd"] {
            let mut request = manifest_request(None);
            request.url = link.into();
            assert!(
                YtDlCommandBuilder::for_request(&request, binary)
                    .await
                    .is_err()
            );
            request.manifest = None;
            assert!(
                YtDlCommandBuilder::for_request(&request, binary)
                    .await
                    .is_err()
            );
        }
    }

    /// Reads a DASH manifest's data with the managed yt-dlp (`REDSEAT_DIR` with
    /// `tools/yt-dlp`), then one naming a relative file: never read from the disk, its
    /// fallback instead.
    #[tokio::test]
    #[ignore] // requires network + yt-dlp binary
    async fn live_reads_a_manifest_data_then_its_fallback() -> RsResult<()> {
        let mpd = |base: &str| {
            format!(
                r#"<?xml version="1.0"?><MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static" mediaPresentationDuration="PT10S" minBufferTime="PT1.5S" profiles="urn:mpeg:dash:profile:isoff-on-demand:2011"><Period duration="PT10S"><AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="800000" codecs="avc1.64001e" width="640" height="360"><BaseURL>{base}</BaseURL></Representation></AdaptationSet></Period></MPD>"#
            )
        };
        let ctx = YydlContext::new().await?;
        let request = manifest_request(Some(&mpd(
            "https://test-videos.co.uk/vids/bigbuckbunny/mp4/h264/360/Big_Buck_Bunny_360_10s_1MB.mp4",
        )));
        let SourceRead::Stream(read) = ctx.request(&request, None, None).await? else {
            panic!("the manifest is read");
        };
        assert_eq!(read.mime.as_deref(), Some("video/mp4"));
        assert!(read.size.unwrap_or_default() > 100_000);

        let relative = manifest_request(Some(&mpd("secret.mp4")));
        let SourceRead::Request(fallback) = ctx.request(&relative, None, None).await? else {
            panic!("the fallback is read instead");
        };
        assert_eq!(fallback.url, "https://cdn.site.example/720.mp4");
        assert_eq!(fallback.manifest, None);
        Ok(())
    }

    #[tokio::test]
    async fn installs_downloaded_binary_over_existing_target() {
        let directory = std::env::temp_dir().join(format!("redseat-ytdlp-{}", nanoid!()));
        fs::create_dir(&directory).await.unwrap();
        let target = directory.join(FILE_NAME);
        let downloaded = directory.join("downloaded-ytdlp");
        fs::write(&target, b"old").await.unwrap();
        fs::write(&downloaded, b"new").await.unwrap();

        YydlContext::install_downloaded_binary(&downloaded, &target)
            .await
            .unwrap();

        assert_eq!(fs::read(&target).await.unwrap(), b"new");
        assert!(fs::metadata(&downloaded).await.is_err());
        #[cfg(windows)]
        assert!(
            fs::metadata(YydlContext::windows_backup_path(&target))
                .await
                .is_err()
        );
        fs::remove_dir_all(directory).await.unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn restores_windows_target_when_installation_fails() {
        let directory = std::env::temp_dir().join(format!("redseat-ytdlp-{}", nanoid!()));
        fs::create_dir(&directory).await.unwrap();
        let target = directory.join(FILE_NAME);
        let missing_download = directory.join("missing-ytdlp");
        fs::write(&target, b"old").await.unwrap();

        assert!(
            YydlContext::install_downloaded_binary(&missing_download, &target)
                .await
                .is_err()
        );

        assert_eq!(fs::read(&target).await.unwrap(), b"old");
        assert!(
            fs::metadata(YydlContext::windows_backup_path(&target))
                .await
                .is_err()
        );
        fs::remove_dir_all(directory).await.unwrap();
    }
}
