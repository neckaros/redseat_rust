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
use rs_plugin_common_interfaces::request::{RsCookie, RsManifestKind, RsRequest};
use tokio::{
    fs::{self, File, remove_file},
    io::{AsyncReadExt, AsyncSeekExt, AsyncWrite, AsyncWriteExt, BufReader},
    process::{Child, ChildStderr, ChildStdout, Command},
    sync::{Mutex, RwLock},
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
    plugins::sources::{
        AsyncReadPinBox, Cleanup, FileStreamResult, RangeResponse, SourceRead, error::SourcesError,
    },
    routes::mw_range::RangeDefinition,
    server::{get_server_file_path_array, get_server_folder_path_array, get_server_temp_file_path},
    tools::{
        file_tools::get_mime_from_filename,
        log::{log_error, log_info},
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

    async fn managed_binary_path() -> RsResult<PathBuf> {
        get_server_file_path_array(vec!["tools", FILE_NAME]).await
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
        let temporary_name = format!(".{}.{}.download", FILE_NAME, nanoid!());
        let temporary_directory = target.with_file_name(temporary_name);
        fs::create_dir(&temporary_directory).await?;

        let result: RsResult<()> = async {
            let downloaded_path =
                match timeout(DOWNLOAD_TIMEOUT, download_yt_dlp(&temporary_directory)).await {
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

            Self::install_downloaded_binary(&downloaded_path, target).await?;
            Ok(())
        }
        .await;

        let _ = fs::remove_dir_all(&temporary_directory).await;
        result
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
    /// own.
    pub async fn request(
        &self,
        request: &RsRequest,
        range: Option<RangeDefinition>,
        progress: RsProgressCallback,
    ) -> RsResult<SourceRead> {
        let result = match progress {
            Some(progress) => self.download(request, Some(progress)).await.map(Arc::new),
            None => {
                let (context, owned) = (self.clone(), request.clone());
                DOWNLOADS
                    .run(download_key(request), move || async move {
                        context
                            .download(&owned, None)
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

    async fn download(
        &self,
        request: &RsRequest,
        progress: RsProgressCallback,
    ) -> RsResult<YtdlDownload> {
        let mut command = YtDlCommandBuilder::for_request(request, &self.binary_path).await?;
        command.download(progress).await
    }

    pub async fn request_infos(&self, request: &RsRequest) -> RsResult<Option<SingleVideo>> {
        let mut command = YtDlCommandBuilder::for_request(request, &self.binary_path).await?;
        command.infos().await
    }

    pub async fn download_to(&self, request: &RsRequest) -> RsResult<PathBuf> {
        let _execution_lock = YTDL_EXECUTION_LOCK.read().await;
        let mut process = YoutubeDl::new(request.url.to_owned());
        process.youtube_dl_path(&self.binary_path);
        process.socket_timeout("15");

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
/// manifest, headers, cookies and referer), hashed.
pub fn download_key(request: &RsRequest) -> String {
    key_of(&serde_json::json!([
        request.url,
        request.manifest,
        request.headers,
        request.cookies,
        request.referer,
    ]))
}

/// A folder of the server's temp folder, removed when dropped.
#[derive(Debug)]
struct TempFolder(PathBuf);

impl Drop for TempFolder {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A video yt-dlp downloaded, its folder removed once no one holds it (each reader
/// holds it until its read ends).
#[derive(Debug)]
pub struct YtdlDownload {
    path: PathBuf,
    _folder: TempFolder,
}

/// Keeps a download while a reader reads it.
#[derive(Debug)]
struct DownloadHeld(#[allow(dead_code)] Arc<YtdlDownload>);
impl Cleanup for DownloadHeld {}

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
        let (stream, size, range): (AsyncReadPinBox, u64, Option<RangeResponse>) = match range {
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
            stream,
            size: Some(size),
            accept_range: true,
            range,
            mime,
            name,
            cleanup: Some(Box::new(DownloadHeld(self))),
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

impl YtDlCommandBuilder {
    pub fn new(path: &str, binary_path: &Path) -> Self {
        let mut cmd = Command::new(binary_path);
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
    /// the manifest's own. A link must be `http(s)`: a client's request never gives
    /// yt-dlp a `file:` URL or an option.
    pub async fn for_request(request: &RsRequest, binary_path: &Path) -> RsResult<Self> {
        let mut builder = Self {
            cmd: Command::new(binary_path),
            temp_files: vec![],
        };
        if let Some(manifest) = &request.manifest {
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
        let folder = TempFolder(get_server_temp_file_path().await?);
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
            .stdout(Stdio::piped())
            // Stopped with whatever reads it, never left writing to a closed pipe.
            .kill_on_drop(true);
        //.stderr(Stdio::piped());
        let mut child = self.cmd.spawn()?;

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
            Ok(status) => status,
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
        assert!(!folder.exists());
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
        assert_eq!(args(&command), ["https://video.site.example/watch/1"]);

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
