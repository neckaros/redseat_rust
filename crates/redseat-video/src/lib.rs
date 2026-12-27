use std::env;
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::str;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use lazy_static::lazy_static;
use nanoid::nanoid;
use redseat_log::{LogServiceType, log_debug, log_error, log_info, log_warn};
use regex::Regex;
use rs_plugin_common_interfaces::domain::server_tool::ServerToolError;
use rs_plugin_common_interfaces::video::{
    VideoAlignment, VideoConvertInterval, VideoConvertRequest, VideoDenoise, VideoOverlay,
    VideoTextOverlay,
};
use rs_plugin_common_interfaces::{RsVideoCodec, RsVideoFormat};
use serde::{Deserialize, Serialize};
use serde_with::serde_as;
use tokio::fs::{File, remove_file};
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc::Sender;
use tokio::sync::{Mutex, RwLock};
use tokio::time::timeout;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::LinesStream;

pub mod compression;
pub mod ffmpeg;
pub mod vmaf;

pub mod progress {
    use tokio::sync::mpsc::Sender;

    pub use rs_plugin_common_interfaces::domain::progress::{RsProgress, RsProgressType};

    pub type RsProgressCallback = Option<Sender<RsProgress>>;
}

pub use ffmpeg::FfprobeResult;
pub use progress::RsProgressCallback;

#[derive(Debug)]
pub enum VideoToolsError {
    InvalidParams(String),
    Video(VideoError),
    Io(std::io::Error),
    Reqwest(reqwest::Error),
    SerdeJson(serde_json::Error),
    Join(tokio::task::JoinError),
    Message(String),
}

pub type VideoToolsResult<T> = Result<T, VideoToolsError>;

impl fmt::Display for VideoToolsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidParams(message) => write!(f, "invalid params: {message}"),
            Self::Video(err) => write!(f, "{err}"),
            Self::Io(err) => write!(f, "{err}"),
            Self::Reqwest(err) => write!(f, "{err}"),
            Self::SerdeJson(err) => write!(f, "{err}"),
            Self::Join(err) => write!(f, "{err}"),
            Self::Message(message) => write!(f, "{message}"),
        }
    }
}

impl std::error::Error for VideoToolsError {}

impl From<VideoError> for VideoToolsError {
    fn from(err: VideoError) -> Self {
        Self::Video(err)
    }
}

impl From<std::io::Error> for VideoToolsError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<reqwest::Error> for VideoToolsError {
    fn from(err: reqwest::Error) -> Self {
        Self::Reqwest(err)
    }
}

impl From<serde_json::Error> for VideoToolsError {
    fn from(err: serde_json::Error) -> Self {
        Self::SerdeJson(err)
    }
}

impl From<tokio::task::JoinError> for VideoToolsError {
    fn from(err: tokio::task::JoinError) -> Self {
        Self::Join(err)
    }
}

impl From<std::string::FromUtf8Error> for VideoToolsError {
    fn from(err: std::string::FromUtf8Error) -> Self {
        Self::Message(err.to_string())
    }
}

impl From<std::num::ParseIntError> for VideoToolsError {
    fn from(err: std::num::ParseIntError) -> Self {
        Self::Message(err.to_string())
    }
}

impl From<std::num::ParseFloatError> for VideoToolsError {
    fn from(err: std::num::ParseFloatError) -> Self {
        Self::Message(err.to_string())
    }
}

impl From<regex::Error> for VideoToolsError {
    fn from(err: regex::Error) -> Self {
        Self::Message(err.to_string())
    }
}

impl From<String> for VideoToolsError {
    fn from(message: String) -> Self {
        Self::Message(message)
    }
}

impl From<&str> for VideoToolsError {
    fn from(message: &str) -> Self {
        Self::Message(message.to_string())
    }
}

trait Printable {
    fn printable(&self) -> String;
}

impl Printable for Command {
    fn printable(&self) -> String {
        self.as_std().printable()
    }
}

impl Printable for std::process::Command {
    fn printable(&self) -> String {
        format!(
            "{} {}",
            self.get_program().to_string_lossy(),
            self.get_args()
                .map(|arg| arg.to_string_lossy())
                .collect::<Vec<_>>()
                .join(" ")
        )
    }
}

trait ToHms {
    fn to_hms(&self) -> String;
}

impl ToHms for u32 {
    fn to_hms(&self) -> String {
        let total_seconds = *self;
        let hours = total_seconds / 3600;
        let minutes = (total_seconds % 3600) / 60;
        let seconds = total_seconds % 60;
        format!("{:02}:{:02}:{:02}", hours, minutes, seconds)
    }
}

pub fn executable_dir() -> VideoToolsResult<PathBuf> {
    let exe_path = env::current_exe()?;

    // Get the directory containing the executable
    let exe_dir = exe_path
        .parent()
        .ok_or_else(|| std::io::Error::other("Failed to get parent directory of executable"))?;

    Ok(exe_dir.to_path_buf())
}

fn default_temp_dir() -> PathBuf {
    std::env::temp_dir().join("redseat-video")
}

async fn temp_file_in(temp_dir: Option<&Path>) -> std::io::Result<PathBuf> {
    let dir = match temp_dir {
        Some(dir) => dir.to_path_buf(),
        None => default_temp_dir(),
    };
    tokio::fs::create_dir_all(&dir).await?;
    Ok(dir.join(nanoid!()))
}

pub type VideoResult<T> = core::result::Result<T, VideoError>;

lazy_static! {
    pub static ref FFMPEG_LOCK: Arc<RwLock<()>> = Arc::new(RwLock::new(()));
}

lazy_static! {
    pub static ref FFPROBE_LOCK: Arc<RwLock<()>> = Arc::new(RwLock::new(()));
}

/// Held while an FFmpeg is downloaded and installed: one at a time.
static FFMPEG_INSTALL: Mutex<()> = Mutex::const_new(());

/// Raised each time FFmpeg is installed: what the one before could do is forgotten
/// ([`KnownOfFfmpeg`]).
static FFMPEG_GENERATION: AtomicU64 = AtomicU64::new(0);

/// How long a downloaded FFmpeg has to tell its version (an antivirus reads it first).
const FFMPEG_CHECK_TIMEOUT: Duration = Duration::from_secs(60);

/// What the installed FFmpeg can do: looked once, and again once another is installed.
pub(crate) struct KnownOfFfmpeg<T>(Mutex<Option<(u64, T)>>);

impl<T: Copy> KnownOfFfmpeg<T> {
    pub(crate) const fn new() -> Self {
        Self(Mutex::const_new(None))
    }

    /// What is known, else what `look` finds; a failed look is not kept.
    pub(crate) async fn get_or_look<F>(&self, look: impl FnOnce() -> F) -> std::io::Result<T>
    where
        F: Future<Output = std::io::Result<T>>,
    {
        let mut known = self.0.lock().await;
        // Read before looking: an FFmpeg installed meanwhile is looked at next time.
        let generation = FFMPEG_GENERATION.load(Ordering::SeqCst);
        if let Some((of, found)) = *known
            && of == generation
        {
            return Ok(found);
        }
        let found = look().await?;
        *known = Some((generation, found));
        Ok(found)
    }
}

/// Limits of the FFmpeg downloads: a server that stops answering fails the download
/// instead of keeping the server without FFmpeg until a restart; a slow one that keeps
/// sending is fine.
const FFMPEG_DOWNLOAD_CONNECT_TIMEOUT: Duration = Duration::from_secs(30);
const FFMPEG_DOWNLOAD_READ_TIMEOUT: Duration = Duration::from_secs(60);

/// Client of the FFmpeg downloads: GitHub's API refuses a request without user agent.
fn ffmpeg_download_client() -> VideoToolsResult<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(concat!("redseat-rust/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(FFMPEG_DOWNLOAD_CONNECT_TIMEOUT)
        .read_timeout(FFMPEG_DOWNLOAD_READ_TIMEOUT)
        .build()?)
}

/// A file or folder of an FFmpeg download (in the temp folder, or staged), removed when
/// dropped: a failed download leaves nothing either.
struct DownloadTemp(PathBuf);

impl Drop for DownloadTemp {
    fn drop(&mut self) {
        let _ = if self.0.is_dir() {
            std::fs::remove_dir_all(&self.0)
        } else {
            std::fs::remove_file(&self.0)
        };
    }
}

/// Downloads `url` into `path`.
async fn download_to(client: &reqwest::Client, url: &str, path: &Path) -> VideoToolsResult<()> {
    let mut response = client.get(url).send().await?.error_for_status()?;
    let mut file = tokio::io::BufWriter::new(File::create(path).await?);
    while let Some(chunk) = response.chunk().await? {
        file.write_all(&chunk).await?;
    }
    file.flush().await?;
    Ok(())
}

/// The folder an archive was extracted to (its only entry).
async fn first_folder(extracted: &Path) -> VideoToolsResult<PathBuf> {
    Ok(tokio::fs::read_dir(extracted)
        .await?
        .next_entry()
        .await?
        .ok_or::<VideoToolsError>("Unable to decompress".into())?
        .path())
}

/// The downloaded `ffmpeg` and `ffprobe` copied beside those of the server, ready to take
/// their place: a copy that fails (a full disk) changes neither.
struct StagedFfmpeg([StagedBinary; 2]);

impl StagedFfmpeg {
    async fn of(downloaded: &DownloadedFfmpeg) -> VideoToolsResult<Self> {
        // FFmpeg last: its version is the one shown, the old one until both are in place.
        let probe = VideoCommandBuilder::get_ffprobe_path();
        let ffmpeg = VideoCommandBuilder::get_ffmpeg_path();
        Ok(Self([
            StagedBinary::of(&downloaded.ffprobe, probe).await?,
            StagedBinary::of(&downloaded.ffmpeg, ffmpeg).await?,
        ]))
    }

    /// Puts both in place: renames only, the locks are held meanwhile.
    async fn swap(&self) -> VideoToolsResult<()> {
        for binary in &self.0 {
            binary.swap().await?;
        }
        FFMPEG_GENERATION.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    /// Once both are in place, removes the copies an older server kept in its working
    /// folder: a failed download keeps whatever FFmpeg there was.
    async fn clean(&self) {
        for binary in &self.0 {
            remove_legacy_copy(&binary.target).await;
        }
        remove_replaced_binaries().await;
    }
}

/// A downloaded `ffmpeg` and `ffprobe`, in a temp folder removed when dropped.
struct DownloadedFfmpeg {
    ffmpeg: PathBuf,
    ffprobe: PathBuf,
    _folder: DownloadTemp,
}

/// The end of the name of a binary moved aside for a newer one.
const REPLACED_SUFFIX: &str = ".replaced";

/// Removes the binaries moved aside by an update ([`replace_binary`]), but those still
/// running: called again at each update and at the server's start.
pub async fn remove_replaced_binaries() {
    if let Ok(folder) = executable_dir() {
        remove_replaced_in(&folder).await;
    }
}

async fn remove_replaced_in(folder: &Path) {
    let Ok(mut files) = tokio::fs::read_dir(folder).await else {
        return;
    };
    while let Ok(Some(file)) = files.next_entry().await {
        let name = file.file_name();
        let name = name.to_string_lossy();
        if (name.starts_with("ffmpeg") || name.starts_with("ffprobe"))
            && name.ends_with(REPLACED_SUFFIX)
        {
            let _ = tokio::fs::remove_file(file.path()).await;
        }
    }
}

/// Moves `staged` onto `target`. On Windows a running binary can't be replaced, but it
/// can be renamed: the old one is moved aside first (put back if the move fails), its
/// runs going on, and removed once none is left ([`remove_replaced_binaries`]).
async fn replace_binary(staged: &Path, target: &Path) -> std::io::Result<()> {
    if cfg!(windows) && tokio::fs::metadata(target).await.is_ok() {
        let name = target.file_name().unwrap_or_default().to_string_lossy();
        let aside = target.with_file_name(format!("{name}.{}{REPLACED_SUFFIX}", nanoid!()));
        tokio::fs::rename(target, &aside).await?;
        if let Err(error) = tokio::fs::rename(staged, target).await {
            let _ = tokio::fs::rename(&aside, target).await;
            return Err(error);
        }
        return Ok(());
    }
    tokio::fs::rename(staged, target).await
}

/// A binary copied beside `target`, to be put in its place ([`replace_binary`]): a
/// failure never leaves a partial binary, and a copy that is not used is removed.
struct StagedBinary {
    staged: DownloadTemp,
    target: PathBuf,
}

impl StagedBinary {
    /// Copies `binary`, executable on unix.
    async fn of(binary: &Path, target: PathBuf) -> VideoToolsResult<Self> {
        let name = target
            .file_name()
            .ok_or::<VideoToolsError>("FFmpeg target has no file name".into())?
            .to_string_lossy();
        let staged = DownloadTemp(target.with_file_name(format!("{name}.new")));
        tokio::fs::copy(binary, &staged.0).await?;
        make_executable(&staged.0).await?;
        // The copy may keep the date of the archive's file: this one tells when it was
        // installed.
        let dated = staged.0.clone();
        let _ = tokio::task::spawn_blocking(move || {
            std::fs::File::options()
                .write(true)
                .open(dated)?
                .set_modified(SystemTime::now())
        })
        .await;
        Ok(Self { staged, target })
    }

    async fn swap(&self) -> std::io::Result<()> {
        replace_binary(&self.staged.0, &self.target).await
    }
}

/// Lets `binary` run (on unix; Windows needs nothing).
async fn make_executable(binary: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        tokio::fs::set_permissions(binary, std::fs::Permissions::from_mode(0o755)).await?;
    }
    #[cfg(not(unix))]
    let _ = binary;
    Ok(())
}

/// Removes the copy of `target`'s binary an older server kept in its working folder,
/// unless the working folder is where `target` is.
async fn remove_legacy_copy(target: &Path) {
    let Some(name) = target.file_name() else {
        return;
    };
    let legacy = Path::new(name);
    if let (Ok(legacy_path), Ok(target_path)) =
        (std::fs::canonicalize(legacy), std::fs::canonicalize(target))
    {
        if legacy_path != target_path {
            let _ = tokio::fs::remove_file(legacy_path).await;
        }
    }
}

/// The `latest` release of FFmpeg-Builds (formerly BtbN/FFmpeg-Builds), which builds
/// every day the FFmpeg releases it still supports. The release ships no fixed version:
/// an old one is dropped once FFmpeg publishes newer ones, so the asset is picked from its list.
#[cfg(not(target_os = "macos"))]
const FFMPEG_BUILDS_RELEASE: &str =
    "https://api.github.com/repos/FFmpeg-Builds/FFmpeg-Builds/releases/tags/latest";

/// Link of the newest FFmpeg release built for `platform` (`win64`, `winarm64`, `linux64`,
/// `linuxarm64`), never the `master` build.
#[cfg(not(target_os = "macos"))]
async fn latest_ffmpeg_builds_url(platform: &str, extension: &str) -> VideoToolsResult<String> {
    #[derive(Deserialize)]
    struct Release {
        assets: Vec<Asset>,
    }
    #[derive(Deserialize)]
    struct Asset {
        name: String,
        browser_download_url: String,
    }
    let body = ffmpeg_download_client()?
        .get(FFMPEG_BUILDS_RELEASE)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    let release: Release = serde_json::from_slice(&body)?;
    let names: Vec<&str> = release.assets.iter().map(|a| a.name.as_str()).collect();
    let name = newest_ffmpeg_builds_asset(&names, platform, extension).ok_or_else(|| {
        VideoToolsError::Message(format!(
            "No FFmpeg release built for {platform} in {FFMPEG_BUILDS_RELEASE}"
        ))
    })?;
    release
        .assets
        .into_iter()
        .find(|a| a.name == name)
        .map(|a| a.browser_download_url)
        .ok_or_else(|| VideoToolsError::Message("FFmpeg asset vanished".to_string()))
}

/// Among FFmpeg-Builds asset names, the static GPL build of the highest release for
/// `platform`: `ffmpeg-n<version>-latest-<platform>-gpl-<version>.<extension>`.
#[cfg(any(not(target_os = "macos"), test))]
fn newest_ffmpeg_builds_asset(names: &[&str], platform: &str, extension: &str) -> Option<String> {
    names
        .iter()
        .filter_map(|name| {
            let (version, rest) = name.strip_prefix("ffmpeg-n")?.split_once("-latest-")?;
            if rest != format!("{platform}-gpl-{version}.{extension}") {
                return None;
            }
            let parsed: Vec<u32> = version
                .split('.')
                .map(|part| part.parse().ok())
                .collect::<Option<_>>()?;
            Some((parsed, name.to_string()))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, name)| name)
}

/// Link of the newest release of `binary` (`ffmpeg` or `ffprobe`) built by evermeet.cx.
#[cfg(target_os = "macos")]
async fn latest_evermeet_url(client: &reqwest::Client, binary: &str) -> VideoToolsResult<String> {
    #[derive(Deserialize)]
    struct Info {
        download: Downloads,
    }
    #[derive(Deserialize)]
    struct Downloads {
        #[serde(rename = "7z")]
        seven_z: Download,
    }
    #[derive(Deserialize)]
    struct Download {
        url: String,
    }
    let body = client
        .get(format!("https://evermeet.cx/ffmpeg/info/{binary}/release"))
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    let info: Info = serde_json::from_slice(&body)?;
    Ok(info.download.seven_z.url)
}

#[serde_as]
#[derive(Debug, Serialize, strum_macros::AsRefStr)]
pub enum VideoError {
    Error,
    FfmpegError,
}

// region:    --- Error Boilerplate

impl core::fmt::Display for VideoError {
    fn fmt(&self, fmt: &mut core::fmt::Formatter) -> core::result::Result<(), core::fmt::Error> {
        write!(fmt, "{self:?}")
    }
}

impl std::error::Error for VideoError {}

/// What the GPU's NVENC encoders can do, found once by tiny test encodes
/// ([`nvenc_support`]): the encoders are in every FFmpeg build, the GPU decides what works.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct NvencSupport {
    /// CUDA and NVENC usable (an H.264 test encode works): `h264_nvenc` is used.
    pub cuda: bool,
    /// HEVC encodes (a test encode with the options always given works; not on Kepler nor
    /// the first Maxwell): `hevc_nvenc` is used, else `libx265`.
    pub hevc: bool,
    /// HEVC in 10 bits (Pascal and later; Maxwell encodes HEVC in 8 bits only).
    pub hevc_10bit: bool,
    /// HEVC temporal AQ (Turing and later).
    pub hevc_temporal_aq: bool,
    /// HEVC B-frames used as references (Turing and later; before, no HEVC B-frames).
    pub hevc_b_frames: bool,
    /// AV1 encodes (a test encode with [`av1_nvenc_args`] works; Ada Lovelace and later):
    /// `av1_nvenc` is used, else `libsvtav1`.
    pub av1: bool,
}

impl NvencSupport {
    /// Whether conversions to `codec` are encoded by the GPU.
    pub fn encodes(&self, codec: &RsVideoCodec) -> bool {
        match codec {
            RsVideoCodec::H264 => self.cuda,
            RsVideoCodec::H265 => self.hevc,
            RsVideoCodec::AV1 => self.av1,
            _ => false,
        }
    }
}

/// How many `crf` above the software encoder's NVENC keeps the same quality (VMAF 85 to
/// 95), the mean rounded down: measured with the settings of [`VideoCommandBuilder::set_video_codec`]
/// on four 1080p and 4K videos, 5.5 to 9.4 for HEVC, 3.1 to 7.9 for H.264. None for AV1:
/// -4.8 to 16.3 from one video to the next, no number is right ([`measuring_codec`]).
fn nvenc_crf_offset(codec: &RsVideoCodec) -> i32 {
    match codec {
        RsVideoCodec::H265 => 7,
        RsVideoCodec::H264 => 5,
        _ => 0,
    }
}

/// How many `cq` above `hevc_nvenc`'s `av1_nvenc` keeps the same quality: 7.8 to 12.7 on
/// the same four videos (VMAF 90 to 97).
const AV1_NVENC_ABOVE_HEVC: i32 = 10;

/// The codec whose samples tell best, on this server, the quality of a `codec` encoded
/// elsewhere (`to_hw`: by a GPU): `codec`, but H.265 for an AV1 of a GPU when this one's
/// encodes H.265 and not AV1. The two NVENC encoders keep a steady distance, SVT-AV1 and
/// `av1_nvenc` don't.
pub fn measuring_codec(codec: &RsVideoCodec, nvenc: &NvencSupport, to_hw: bool) -> RsVideoCodec {
    match codec {
        RsVideoCodec::AV1 if to_hw && nvenc.hevc && !nvenc.av1 => RsVideoCodec::H265,
        _ => codec.clone(),
    }
}

/// The `crf` keeping with the encoder `to` about the quality `crf` keeps with the encoder
/// `from`, each a codec and whether it is hardware: an estimate. The codecs are the same,
/// or those of [`measuring_codec`].
pub fn crf_for_encoder(crf: u16, from: (&RsVideoCodec, bool), to: (&RsVideoCodec, bool)) -> u16 {
    let ((measured, from_hw), (codec, to_hw)) = (from, to);
    let between = match (measured, codec) {
        (RsVideoCodec::H265, RsVideoCodec::AV1) => AV1_NVENC_ABOVE_HEVC,
        _ => 0,
    };
    let offset = between
        + match (from_hw, to_hw) {
            (false, true) => nvenc_crf_offset(measured),
            (true, false) => -nvenc_crf_offset(measured),
            _ => 0,
        };
    // The encoders' own scale, wider than the search's; not 0: lossless for x264, no
    // constant quality for NVENC.
    let highest = match codec {
        RsVideoCodec::AV1 => 63,
        _ => 51,
    };
    (crf as i32 + offset).clamp(1, highest) as u16
}

/// `text` without the query of the URL `uri`, which carries a temporary token.
pub(crate) fn without_query(text: &str, uri: &str) -> String {
    match uri.split_once('?') {
        Some((file, _)) => text.replace(uri, file),
        None => text.to_string(),
    }
}

/// The `cq` of `hevc_nvenc` when the request gives no `crf`.
pub const HEVC_NVENC_DEFAULT_CQ: u16 = 28;

/// The `crf` (`cq` for NVENC) a conversion to `codec` uses when the request gives none.
pub fn default_crf(codec: &RsVideoCodec, nvenc: &NvencSupport) -> u16 {
    match codec {
        RsVideoCodec::H265 if nvenc.hevc => HEVC_NVENC_DEFAULT_CQ,
        RsVideoCodec::H264 if nvenc.cuda => 24,
        RsVideoCodec::H265 => 26,
        RsVideoCodec::AV1 => 32,
        _ => 24,
    }
}

/// The `hevc_nvenc` options of a conversion at constant quality `cq`, after `-c:v`: only
/// options `hevc_nvenc` has (`ffmpeg -h encoder=hevc_nvenc`), no `-qmin`/`-qmax` (they
/// would pin the quality around `cq` and defeat the constant-quality mode), and what the
/// GPU can't do left out (FFmpeg refuses the encode otherwise). With `gpu_frames` (decoded
/// by the GPU in the right format already), no pixel format. `level_51` is whether the
/// picture fits level 5.1 ([`fits_hevc_level_51`]).
pub fn hevc_nvenc_args(
    cq: u16,
    support: &NvencSupport,
    gpu_frames: bool,
    level_51: bool,
) -> Vec<String> {
    let mut args: Vec<&str> = vec![
        "hevc_nvenc",
        "-preset:v",
        "p7",
        "-tune:v",
        "hq",
        "-rc:v",
        "vbr",
        "-multipass",
        "fullres",
        "-rc-lookahead",
        "20",
        "-cq:v",
    ];
    let cq = cq.to_string();
    args.push(&cq);
    args.extend(["-b:v", "0", "-spatial-aq", "1", "-aq-strength", "15"]);
    if support.hevc_temporal_aq {
        args.extend(["-temporal-aq", "1"]);
    }
    let (profile, pixel_format) = if support.hevc_10bit {
        ("main10", "p010le")
    } else {
        ("main", "nv12")
    };
    args.extend(["-profile:v", profile]);
    if !gpu_frames {
        args.extend(["-pix_fmt", pixel_format]);
    }
    // Without a level, NVENC picks the lowest the size allows (4 for 1080p) and caps the
    // bitrate to it (12 Mb/s), whatever `cq`: 5.1 (40 Mb/s), as 4K players decode. A
    // picture beyond 5.1 (4K above 60 fps, above 4K) gets the level NVENC picks, 5.2 or 6.x,
    // whose caps are higher (NVENC refuses 5.1 then).
    if level_51 {
        args.extend(["-level", "5.1"]);
    }
    if support.hevc_b_frames {
        args.extend(["-bf", "3", "-b_ref_mode", "middle"]);
    } else {
        args.extend(["-bf", "0"]);
    }
    args.extend(["-refs", "3", "-g", "250"]);
    // Playable by Apple's players.
    args.extend(["-tag:v", "hvc1"]);
    args.into_iter().map(String::from).collect()
}

/// The `av1_nvenc` options of a conversion at constant quality `cq` (0 to 63, the scale of
/// SVT-AV1's `crf`), after `-c:v`: the HEVC ones ([`hevc_nvenc_args`]) for a GPU that encodes
/// AV1, which does everything they ask (10 bits, temporal AQ, B-frames as references).
/// `level_51` is whether the picture fits AV1 level 5.1 ([`fits_av1_level_51`]), whose
/// bitrate caps are HEVC's.
pub fn av1_nvenc_args(cq: u16, gpu_frames: bool, level_51: bool) -> Vec<String> {
    let mut args: Vec<&str> = vec![
        "av1_nvenc",
        "-preset:v",
        "p7",
        "-tune:v",
        "hq",
        "-rc:v",
        "vbr",
        "-multipass",
        "fullres",
        "-rc-lookahead",
        "20",
        "-cq:v",
    ];
    let cq = cq.to_string();
    args.push(&cq);
    args.extend(["-b:v", "0", "-spatial-aq", "1", "-aq-strength", "15"]);
    args.extend(["-temporal-aq", "1"]);
    if !gpu_frames {
        args.extend(["-pix_fmt", "p010le"]);
    }
    if level_51 {
        args.extend(["-level", "5.1"]);
    }
    args.extend(["-bf", "3", "-b_ref_mode", "middle", "-g", "250"]);
    args.into_iter().map(String::from).collect()
}

/// The `hqdn3d` strengths (spatial luma, spatial chroma, temporal luma, temporal chroma)
/// of a `denoise`; on a 1080p H.264 at CRF 23, `hevc_nvenc` at the same `cq` saved about
/// 7, 10 and 12 % more.
pub fn hqdn3d_params(denoise: VideoDenoise) -> &'static str {
    match denoise {
        VideoDenoise::Light => "1.5:1.5:3:3",
        VideoDenoise::Medium => "3:2.5:5:4",
        VideoDenoise::Strong => "5:4:8:6",
    }
}

/// Luma samples of a picture, and per second, at level 5.1 (the same in HEVC and AV1).
const LEVEL_51_PICTURE: f64 = 8_912_896.0;
const LEVEL_51_RATE: f64 = 534_773_760.0;

/// Whether a `width` x `height` picture at `fps` is within level 5.1's sample counts, as
/// NVENC counts them: whole blocks of 64 (it refuses 5.1 for a 4098x2160); an unknown
/// frame rate is taken as 30.
fn fits_level_51_samples(width: u32, height: u32, fps: Option<f64>) -> bool {
    let blocks = |side: u32| side.div_ceil(64) as f64 * 64.0;
    let picture = blocks(width) * blocks(height);
    let fps = fps.filter(|f| f.is_finite() && *f > 0.0).unwrap_or(30.0);
    picture <= LEVEL_51_PICTURE && picture * fps <= LEVEL_51_RATE
}

/// Whether a `width` x `height` video at `fps` fits HEVC level 5.1 (up to 4K at 60 fps):
/// its sample counts, and no side above √(8 × picture samples), 8444.
pub fn fits_hevc_level_51(width: u32, height: u32, fps: Option<f64>) -> bool {
    fits_level_51_samples(width, height, fps) && width.max(height) <= 8444
}

/// Whether a `width` x `height` video at `fps` fits AV1 level 5.1 whichever way it is
/// rotated (the conversion applies a rotation the probe doesn't read): its sample counts,
/// and no side above 4352, the level's height cap (its width cap, 8192, is then met). A
/// portrait or landscape 4K fits, a 5120x1440 doesn't.
pub fn fits_av1_level_51(width: u32, height: u32, fps: Option<f64>) -> bool {
    fits_level_51_samples(width, height, fps) && width.max(height) <= 4352
}

static NVENC_SUPPORT: KnownOfFfmpeg<NvencSupport> = KnownOfFfmpeg::new();

/// What NVENC can do here, found once per FFmpeg installed (a newer one may ask a newer
/// driver) by tiny test encodes; not kept while
/// FFmpeg can't run (being downloaded, failing) or a test encode can't tell (timed out,
/// NVENC sessions all taken), so a later call looks again.
pub async fn nvenc_support() -> NvencSupport {
    NVENC_SUPPORT
        .get_or_look(|| async {
            let _lock = FFMPEG_LOCK.read().await;
            let support = probe_nvenc_support(&VideoCommandBuilder::get_ffmpeg_path()).await?;
            log_info(
                LogServiceType::Other,
                format!("NVENC support: {:?}", support),
            );
            Ok(support)
        })
        .await
        .unwrap_or_default()
}

async fn probe_nvenc_support(ffmpeg: &Path) -> std::io::Result<NvencSupport> {
    let encoders = Command::new(ffmpeg)
        .args(["-hide_banner", "-encoders"])
        .stdin(Stdio::null())
        .output()
        .await?;
    if !encoders.status.success() {
        return Err(std::io::Error::other("ffmpeg -encoders failed"));
    }
    let encoders = String::from_utf8_lossy(&encoders.stdout);
    if !encoders.contains("h264_nvenc") {
        return Ok(NvencSupport::default()); // FFmpeg built without NVENC
    }
    // Initializing CUDA fails fast when the driver or the device is missing.
    let cuda = nvenc_test_encode(ffmpeg, "h264_nvenc", &[]).await?;
    // Every option a conversion gives.
    let av1_args = av1_nvenc_args(32, false, true);
    let av1_options: Vec<&str> = av1_args[1..].iter().map(String::as_str).collect();
    let av1 = cuda
        && encoders.contains("av1_nvenc")
        && nvenc_test_encode(ffmpeg, "av1_nvenc", &av1_options).await?;
    // The options `hevc_nvenc_args` always gives.
    let hevc = cuda
        && encoders.contains("hevc_nvenc")
        && nvenc_test_encode(
            ffmpeg,
            "hevc_nvenc",
            &[
                "-preset:v",
                "p7",
                "-tune:v",
                "hq",
                "-rc:v",
                "vbr",
                "-multipass",
                "fullres",
                "-rc-lookahead",
                "20",
                "-spatial-aq",
                "1",
                "-bf",
                "0",
            ],
        )
        .await?;
    if !hevc {
        return Ok(NvencSupport {
            cuda,
            av1,
            ..Default::default()
        });
    }
    Ok(NvencSupport {
        cuda,
        av1,
        hevc,
        hevc_10bit: nvenc_test_encode(
            ffmpeg,
            "hevc_nvenc",
            &["-profile:v", "main10", "-pix_fmt", "p010le"],
        )
        .await?,
        hevc_temporal_aq: nvenc_test_encode(ffmpeg, "hevc_nvenc", &["-temporal-aq", "1"]).await?,
        hevc_b_frames: nvenc_test_encode(
            ffmpeg,
            "hevc_nvenc",
            &["-bf", "3", "-b_ref_mode", "middle"],
        )
        .await?,
    })
}

/// Whether a one-frame encode with `encoder` and `options` works: NVENC checks what the
/// GPU can do as it opens, so an unsupported option fails it at once. An error when it
/// can't tell: FFmpeg not run, no answer in 10 s (a GPU waking up), or every NVENC session
/// taken (NVENC's "out of memory").
async fn nvenc_test_encode(
    ffmpeg: &Path,
    encoder: &str,
    options: &[&str],
) -> std::io::Result<bool> {
    let mut command = Command::new(ffmpeg);
    command
        .args(["-hide_banner", "-v", "error", "-f", "lavfi", "-i"])
        .arg("testsrc2=size=256x256:rate=1")
        .args(["-frames:v", "1", "-c:v", encoder])
        .args(options)
        .args(["-f", "null", "-"])
        .stdin(Stdio::null())
        .kill_on_drop(true);
    let out = timeout(Duration::from_secs(10), command.output())
        .await
        .map_err(|_| std::io::Error::other(format!("{encoder} test encode timed out")))??;
    if out.status.success() {
        return Ok(true);
    }
    let error = String::from_utf8_lossy(&out.stderr).to_lowercase();
    if error.contains("out of memory") {
        return Err(std::io::Error::other(format!(
            "{encoder}: no NVENC session free"
        )));
    }
    Ok(false)
}

#[derive(Debug)]
pub struct VideoCommandBuilder {
    path: String,
    cmd: Command,
    inputs: Vec<String>,
    current_input: u16,
    expected_start: Option<f64>,
    expected_duration: Option<f64>,
    input_options: Vec<String>,
    output_options: Vec<String>,
    video_effects: Vec<String>,
    current_effect_input: String,
    current_effect_count: u16,
    format: Option<RsVideoFormat>,
    progress: Option<Sender<f64>>,
    /// What the GPU's NVENC can do ([`nvenc_support`]); none in [`Self::new_copy_only`].
    pub(crate) nvenc: NvencSupport,
    /// Frames decoded on the GPU ([`Self::decode_on_gpu`]): the encoder gets them as they are.
    gpu_frames: bool,
    /// The picture's size or frame rate may differ from the source's (resized, padded,
    /// reframed, another frame rate): the HEVC level is left to NVENC.
    picture_changed: bool,
    probe: Option<FfprobeResult>,
    cleanup_files: Vec<String>,
    /// Stops ffmpeg when cancelled ([`Self::run_file`]).
    cancel: Option<tokio_util::sync::CancellationToken>,
    /// Optional directory for temporary subtitle/helper files.
    temp_dir: Option<PathBuf>,
}

impl VideoCommandBuilder {
    pub async fn new(path: String) -> Self {
        let ffmpeg = VideoCommandBuilder::get_ffmpeg_path();
        let nvenc = nvenc_support().await;
        let cmd = Command::new(ffmpeg);

        Self {
            path,
            cmd,
            inputs: Vec::new(),
            current_input: 0,
            expected_start: None,
            expected_duration: None,
            input_options: Vec::new(),
            output_options: Vec::new(),
            video_effects: Vec::new(),
            current_effect_input: "0".to_string(),
            current_effect_count: 0,
            format: None,
            progress: None,
            nvenc,
            gpu_frames: false,
            picture_changed: false,
            probe: None,
            cleanup_files: vec![],
            cancel: None,
            temp_dir: None,
        }
    }

    /// Lightweight constructor that skips CUDA/hardware detection.
    /// Use when no video transcoding is needed (copy-only scenarios).
    pub fn new_copy_only(path: String) -> Self {
        let ffmpeg = VideoCommandBuilder::get_ffmpeg_path();
        let cmd = Command::new(ffmpeg);

        Self {
            path,
            cmd,
            inputs: Vec::new(),
            current_input: 0,
            expected_start: None,
            expected_duration: None,
            input_options: Vec::new(),
            output_options: Vec::new(),
            video_effects: Vec::new(),
            current_effect_input: "0".to_string(),
            current_effect_count: 0,
            format: None,
            progress: None,
            nvenc: NvencSupport::default(),
            gpu_frames: false,
            picture_changed: false,
            probe: None,
            cleanup_files: vec![],
            cancel: None,
            temp_dir: None,
        }
    }

    pub fn set_temp_dir(&mut self, dir: PathBuf) -> &mut Self {
        self.temp_dir = Some(dir);
        self
    }

    pub async fn version() -> VideoToolsResult<Option<String>> {
        // Run the "ffmpeg -version" command
        let _lock = FFMPEG_LOCK.read().await;
        let output = Command::new(VideoCommandBuilder::get_ffmpeg_path())
            .arg("-version")
            .output()
            .await;
        drop(_lock);
        if let Ok(output) = output {
            if !output.status.success() {
                return Err(VideoToolsError::Message(format!(
                    "ffmpeg command failed with status: {:?}",
                    output.status
                )));
            }

            // Convert stdout from bytes to String
            let stdout = String::from_utf8_lossy(&output.stdout);

            // The first line is expected to be like:
            // "ffmpeg version 6.0-full_build-www.gyan.dev Copyright (c) ..."
            // We use a regex to capture the version number.
            let re = Regex::new(r"^ffmpeg version (\S+)").map_err(|_| {
                VideoToolsError::Message("unable to parse ffmpeg version string".to_string())
            })?;
            if let Some(caps) = re.captures(&stdout) {
                // Extract the version number (e.g. "6.0-full_build-www.gyan.dev")
                let version = caps.get(1).unwrap().as_str().to_string();
                Ok(Some(version))
            } else {
                Err(VideoToolsError::Message(
                    "Failed to parse ffmpeg version".into(),
                ))
            }
        } else {
            Ok(None)
        }
    }

    /// Downloads the first FFmpeg and installs it: what needs it waits meanwhile.
    pub async fn download_in(temp_dir: &Path) -> VideoToolsResult<()> {
        let _install = FFMPEG_INSTALL.lock().await;
        let _lock = FFMPEG_LOCK.write().await;
        let _probe_lock = FFPROBE_LOCK.write().await;
        let downloaded = Self::fetch_in(temp_dir).await?;
        let staged = StagedFfmpeg::of(&downloaded).await?;
        staged.swap().await?;
        staged.clean().await;
        Ok(())
    }

    /// Replaces FFmpeg by the newest release, whatever the one installed. Videos go on
    /// being read and converted: the new one is downloaded and run first, then put in
    /// place, and what runs ends with the old one. A failure keeps the old one.
    pub async fn update_in(temp_dir: &Path) -> Result<(), ServerToolError> {
        fn failed(step: ServerToolError) -> impl FnOnce(&dyn fmt::Display) -> ServerToolError {
            move |error| {
                log_error(
                    LogServiceType::Other,
                    format!("Unable to update FFmpeg ({step:?}): {error}"),
                );
                step
            }
        }
        let _install = FFMPEG_INSTALL.lock().await;
        let downloaded = Self::fetch_in(temp_dir)
            .await
            .map_err(|error| failed(ServerToolError::Download)(&error))?;
        for binary in [&downloaded.ffmpeg, &downloaded.ffprobe] {
            make_executable(binary)
                .await
                .map_err(|error| failed(ServerToolError::Install)(&error))?;
            redseat_process::version_line(binary, "-version", FFMPEG_CHECK_TIMEOUT)
                .await
                .map_err(|error| failed(ServerToolError::Run)(&error))?;
        }
        let staged = StagedFfmpeg::of(&downloaded)
            .await
            .map_err(|error| failed(ServerToolError::Install)(&error))?;
        let swapped = {
            // Nothing starts during the swap when nothing runs. Else it isn't waited for
            // (a conversion lasts hours, and what comes after would wait too): on Windows
            // the binary is missing for the instant between two renames, never on unix.
            let _lock = FFMPEG_LOCK.try_write();
            let _probe_lock = FFPROBE_LOCK.try_write();
            staged.swap().await
        };
        swapped.map_err(|error| failed(ServerToolError::Install)(&error))?;
        staged.clean().await;
        log_info(LogServiceType::Other, "Updated FFmpeg".to_string());
        Ok(())
    }

    #[cfg(target_os = "windows")]
    async fn fetch_in(temp_dir: &Path) -> VideoToolsResult<DownloadedFfmpeg> {
        #[cfg(target_arch = "x86_64")]
        const PLATFORM: &str = "win64";
        #[cfg(target_arch = "aarch64")]
        const PLATFORM: &str = "winarm64";
        let url = latest_ffmpeg_builds_url(PLATFORM, "zip").await?;

        let client = ffmpeg_download_client()?;
        let archive = DownloadTemp(temp_file_in(Some(temp_dir)).await?);
        download_to(&client, &url, &archive.0).await?;
        let extracted = DownloadTemp(temp_file_in(Some(temp_dir)).await?);
        tokio::fs::create_dir_all(&extracted.0).await?;
        compression::unpack_zip(archive.0.clone(), extracted.0.clone()).await?;
        let bin = first_folder(&extracted.0).await?.join("bin");
        Ok(DownloadedFfmpeg {
            ffmpeg: bin.join("ffmpeg.exe"),
            ffprobe: bin.join("ffprobe.exe"),
            _folder: extracted,
        })
    }

    #[cfg(target_os = "macos")]
    async fn fetch_in(temp_dir: &Path) -> VideoToolsResult<DownloadedFfmpeg> {
        let client = ffmpeg_download_client()?;
        let ffmpeg_url = latest_evermeet_url(&client, "ffmpeg").await?;
        let ffprobe_url = latest_evermeet_url(&client, "ffprobe").await?;

        let extracted = DownloadTemp(temp_file_in(Some(temp_dir)).await?);
        tokio::fs::create_dir_all(&extracted.0).await?;
        for url in [ffmpeg_url, ffprobe_url] {
            let archive = DownloadTemp(temp_file_in(Some(temp_dir)).await?);
            download_to(&client, &url, &archive.0).await?;
            compression::unpack_7z(archive.0.clone(), extracted.0.clone()).await?;
        }
        Ok(DownloadedFfmpeg {
            ffmpeg: extracted.0.join("ffmpeg"),
            ffprobe: extracted.0.join("ffprobe"),
            _folder: extracted,
        })
    }

    #[cfg(target_os = "linux")]
    async fn fetch_in(temp_dir: &Path) -> VideoToolsResult<DownloadedFfmpeg> {
        #[cfg(target_arch = "x86_64")]
        const PLATFORM: &str = "linux64";
        #[cfg(target_arch = "aarch64")]
        const PLATFORM: &str = "linuxarm64";
        let url = latest_ffmpeg_builds_url(PLATFORM, "tar.xz").await?;

        let client = ffmpeg_download_client()?;
        let archive = DownloadTemp(temp_file_in(Some(temp_dir)).await?);
        download_to(&client, &url, &archive.0).await?;
        let extracted = DownloadTemp(temp_file_in(Some(temp_dir)).await?);
        tokio::fs::create_dir_all(&extracted.0).await?;
        compression::unpack_tar_xz(&archive.0, extracted.0.clone()).await?;
        let bin = first_folder(&extracted.0).await?.join("bin");
        Ok(DownloadedFfmpeg {
            ffmpeg: bin.join("ffmpeg"),
            ffprobe: bin.join("ffprobe"),
            _folder: extracted,
        })
    }

    #[cfg(any(target_os = "windows", target_os = "macos", target_os = "linux"))]
    pub async fn download() -> VideoToolsResult<()> {
        Self::download_in(&default_temp_dir()).await
    }

    #[cfg(target_os = "windows")]
    pub fn get_ffmpeg_path() -> PathBuf {
        let mut exec_dir = executable_dir().unwrap_or(PathBuf::from("./"));
        exec_dir.push("ffmpeg.exe");
        exec_dir
    }

    #[cfg(not(target_os = "windows"))]
    pub fn get_ffmpeg_path() -> PathBuf {
        let mut exec_dir = executable_dir().unwrap_or(PathBuf::from("./"));
        exec_dir.push("ffmpeg");
        exec_dir
    }

    #[cfg(target_os = "windows")]
    pub fn get_ffprobe_path() -> PathBuf {
        let mut exec_dir = executable_dir().unwrap_or(PathBuf::from("./"));
        exec_dir.push("ffprobe.exe");
        exec_dir
    }

    #[cfg(not(target_os = "windows"))]
    pub fn get_ffprobe_path() -> PathBuf {
        let mut exec_dir = executable_dir().unwrap_or(PathBuf::from("./"));
        exec_dir.push("ffprobe");
        exec_dir
    }

    /// `run_file` kills ffmpeg and fails once `token` is cancelled.
    pub fn set_cancel(&mut self, token: tokio_util::sync::CancellationToken) {
        self.cancel = Some(token);
    }

    pub fn set_progress(&mut self, sender: Sender<f64>) {
        self.progress = Some(sender);
    }

    pub async fn get_probe_result(&mut self) -> VideoToolsResult<FfprobeResult> {
        if let Some(probe) = &self.probe {
            Ok(probe.clone())
        } else {
            let cancel = self.cancel.clone().unwrap_or_default();
            let probe = probe_video_until(&self.path, &cancel).await?;
            self.probe = Some(probe.clone());
            Ok(probe)
        }
    }

    pub fn add_input<S: Into<String>>(&mut self, path: S) -> &mut Self {
        self.inputs.push(path.into());
        self.current_input += 1;
        self
    }

    pub fn has_cuda_support(&self) -> bool {
        self.nvenc.cuda
    }

    /// Decodes the input's stream `stream` (its index) on the GPU (NVDEC) into frames of
    /// `format` (`nv12`, `p010le`) that stay there for an NVENC encoder; first of the video
    /// effects, before [`Self::set_video_codec`]. FFmpeg fails on a source NVDEC can't
    /// decode.
    pub fn decode_on_gpu(&mut self, format: &str, stream: isize) -> &mut Self {
        self.current_effect_input = format!("0:{stream}");
        self.add_input_option("-hwaccel")
            .add_input_option("cuda")
            .add_input_option("-hwaccel_output_format")
            .add_input_option("cuda");
        self.add_video_effect(format!("scale_cuda=format={format}"));
        self.gpu_frames = true;
        self
    }

    pub fn add_input_option<S: Into<String>>(&mut self, value: S) -> &mut Self {
        self.input_options.push(value.into());
        self
    }

    pub fn add_out_option<S: Into<String>>(&mut self, value: S) -> &mut Self {
        self.output_options.push(value.into());
        self
    }

    pub fn add_video_effect<S: Into<String>>(&mut self, value: S) -> &mut Self {
        let line: String = value.into();

        self.current_effect_count += 1;
        let line = if line.contains("#input#") {
            line.replace("#input#", &self.current_effect_input)
        } else {
            format!("[{}]{}", self.current_effect_input, line)
        };
        let line = if self.current_effect_count > 1 {
            format!("[{}];{}", self.current_effect_input, line)
        } else {
            line
        };

        self.current_effect_input = format!("rs{}", self.current_effect_count);
        self.video_effects.push(line);
        self
    }

    pub async fn set_request(
        &mut self,
        request: VideoConvertRequest,
    ) -> VideoToolsResult<&mut Self> {
        self.set_intervals(request.intervals);

        if let Some(denoise) = request.denoise {
            self.add_video_effect(format!("hqdn3d={}", hqdn3d_params(denoise)));
        }

        self.set_size(request.width, request.height);

        if let (Some(width), Some(height)) = (request.crop_width, request.crop_height) {
            self.set_crop(width, height);
        }
        if let Some(aspect_ratio) = request.aspect_ratio {
            self.set_aspect_ratio(
                aspect_ratio,
                request
                    .aspect_ratio_alignment
                    .unwrap_or(VideoAlignment::Center),
            )?;
        }
        if let Some(framerate) = request.framerate {
            self.set_framerate(framerate);
        }

        if request.no_audio {
            self.remove_audio();
        }

        if let Some(overlay) = request.overlay {
            self.add_overlay(overlay);
        }
        if let Some(overlays) = request.texts {
            if !overlays.is_empty() {
                self.add_text_overlay(overlays).await?;
            }
        }
        self.format = Some(request.format);
        self.set_video_codec(request.codec, request.crf).await;

        Ok(self)
    }

    /// Ex: 500x500^
    pub fn set_size(&mut self, width: Option<String>, height: Option<String>) -> &mut Self {
        if width.is_some() || height.is_some() {
            self.picture_changed = true;
            self.add_video_effect(format!(
                "scale={}:{}",
                width.unwrap_or("-1".to_owned()),
                height.unwrap_or("-1".to_owned())
            ));
        }
        self
    }

    /// Scale video to fit within width x height while preserving aspect ratio,
    /// then pad with black bars to exactly width x height, centering the video.
    pub fn set_pad_to_resolution(&mut self, width: u32, height: u32) -> &mut Self {
        self.picture_changed = true;
        self.add_video_effect(format!(
            "scale={}:{}:force_original_aspect_ratio=decrease,pad={}:{}:(ow-iw)/2:(oh-ih)/2:color=black",
            width, height, width, height
        ));
        self
    }

    pub fn set_crf(&mut self, crf: u16) -> &mut Self {
        self.add_out_option("-crf");
        self.add_out_option(crf.to_string());
        self
    }

    pub fn set_framerate(&mut self, fr: u16) -> &mut Self {
        self.picture_changed = true;
        self.add_video_effect(format!("tblend=all_mode=average,fps={}", fr));
        self
    }

    pub fn remove_audio(&mut self) -> &mut Self {
        self.add_out_option("-an");
        self
    }

    pub fn set_audio_codec_aac(&mut self, bitrate: &str) -> &mut Self {
        self.add_out_option("-c:a");
        self.add_out_option("aac");
        self.add_out_option("-b:a");
        self.add_out_option(bitrate);
        self
    }

    pub fn copy_audio(&mut self) -> &mut Self {
        self.add_out_option("-c:a");
        self.add_out_option("copy");
        self
    }

    /// Whether the output is known to fit level 5.1 by `fits` ([`fits_hevc_level_51`],
    /// [`fits_av1_level_51`]): the source's picture, unchanged, and fitting.
    async fn output_fits_level_51(&mut self, fits: fn(u32, u32, Option<f64>) -> bool) -> bool {
        if self.picture_changed {
            return false;
        }
        match self.get_probe_result().await {
            Ok(probe) => match probe.converted_video_stream() {
                Some(stream) => match (stream.width, stream.height) {
                    (Some(width), Some(height)) => fits(width, height, stream.fps()),
                    _ => false,
                },
                None => false,
            },
            Err(_) => false,
        }
    }

    pub async fn set_video_codec(
        &mut self,
        codec: Option<RsVideoCodec>,
        crf: Option<u16>,
    ) -> &mut Self {
        match codec {
            Some(RsVideoCodec::H265) => {
                self.add_out_option("-c:v");

                if self.nvenc.hevc {
                    let cq = crf.unwrap_or(HEVC_NVENC_DEFAULT_CQ);
                    let level_51 = self.output_fits_level_51(fits_hevc_level_51).await;
                    for arg in hevc_nvenc_args(cq, &self.nvenc, self.gpu_frames, level_51) {
                        self.add_out_option(arg);
                    }
                } else {
                    let cq = crf.unwrap_or(default_crf(&RsVideoCodec::H265, &self.nvenc));

                    self.add_out_option("libx265");

                    self.add_out_option("-preset:v");
                    self.add_out_option("fast");

                    self.add_out_option("-crf:v");
                    self.add_out_option(cq.to_string());

                    self.add_out_option("-pix_fmt");
                    self.add_out_option("yuv420p10le");

                    self.add_out_option("-profile:v");
                    self.add_out_option("main10");

                    self.add_out_option("-x265-params");
                    self.add_out_option("asm=avx2:rc-lookahead=20:aq-mode=2:aq-strength=1.0:bframes=6:ref=4:keyint=250:min-keyint=25:scenecut=40");

                    self.add_out_option("-tag:v");
                    self.add_out_option("hvc1");

                    self.add_out_option("-movflags");
                    self.add_out_option("+faststart");
                }
                if self.format.is_none() {
                    self.add_out_option("-movflags");
                    self.add_out_option("faststart");
                    self.format = Some(RsVideoFormat::Mp4);
                }
            }
            Some(RsVideoCodec::H264) => {
                let cq = crf.unwrap_or(default_crf(&RsVideoCodec::H264, &self.nvenc));
                self.add_out_option("-c:v");
                if self.nvenc.cuda {
                    self.add_out_option("h264_nvenc");
                    self.add_out_option("-preset:v");
                    self.add_out_option("p7");
                    self.add_out_option("-tune:v");
                    self.add_out_option("hq");
                    self.add_out_option("-rc:v");
                    self.add_out_option("vbr");
                    self.add_out_option("-cq:v");
                    self.add_out_option(cq.to_string());
                    self.add_out_option("-b:v");
                    self.add_out_option("0");
                    self.add_out_option("-profile:v");
                    self.add_out_option("high");
                } else {
                    self.add_out_option("libx264");

                    self.add_out_option("-crf:v");
                    self.add_out_option(cq.to_string());
                }

                if self.format.is_none() {
                    self.add_out_option("-movflags");
                    self.add_out_option("faststart");
                    self.format = Some(RsVideoFormat::Mp4);
                }
            }
            Some(RsVideoCodec::AV1) => {
                let cq = crf.unwrap_or(default_crf(&RsVideoCodec::AV1, &self.nvenc));
                self.add_out_option("-c:v");
                if self.nvenc.av1 {
                    let level_51 = self.output_fits_level_51(fits_av1_level_51).await;
                    for arg in av1_nvenc_args(cq, self.gpu_frames, level_51) {
                        self.add_out_option(arg);
                    }
                } else {
                    self.add_out_option("libsvtav1");

                    self.add_out_option("-preset");
                    self.add_out_option("10");

                    self.add_out_option("-crf");
                    self.add_out_option(cq.to_string());

                    self.add_out_option("-g");
                    self.add_out_option("240");

                    self.add_out_option("-pix_fmt");
                    self.add_out_option("yuv420p10le");

                    self.add_out_option("-svtav1-params");
                    self.add_out_option("tune=0:film-grain=8");
                }

                if self.format.is_none() {
                    self.add_out_option("-movflags");
                    self.add_out_option("faststart");
                    self.format = Some(RsVideoFormat::Mp4);
                }
            }
            Some(RsVideoCodec::Custom(custom)) => {
                self.add_out_option("-c:v");
                self.add_out_option(custom);
            }
            Some(RsVideoCodec::Unknown) => (),
            None => {
                self.add_out_option("-c:v");
                self.add_out_option("copy");
            }
            _ => {
                self.add_out_option("-c:v");
                self.add_out_option("copy");
            }
        }
        self
    }

    pub fn set_aspect_ratio(
        &mut self,
        aspect_ratio: String,
        alignment: VideoAlignment,
    ) -> VideoToolsResult<&mut Self> {
        self.picture_changed = true;
        let mut splitted = aspect_ratio.split('/');
        let num = splitted.next().ok_or(VideoToolsError::Message(format!(
            "Unable to parse ratio {}",
            aspect_ratio
        )))?;
        let denum = splitted.next().ok_or(VideoToolsError::Message(format!(
            "Unable to parse ratio {}",
            aspect_ratio
        )))?;
        let num: u16 = num.parse().map_err(|_| {
            VideoToolsError::Message(format!("Unable to parse ratio numerator {}", aspect_ratio))
        })?;
        let denum: u16 = denum.parse().map_err(|_| {
            VideoToolsError::Message(format!(
                "Unable to parse ratio denumerator {}",
                aspect_ratio
            ))
        })?;
        if num == denum {
            self.add_video_effect("[#input#]crop='min(iw, ih)':'min(iw, ih)'".to_string());
        } else {
            let crop_expr = match alignment {
                VideoAlignment::Center => format!(
                    "[#input#]crop='if(gte(iw,ih),ih*({num}/{denum}),iw):if(gte(iw, ih),ih,iw*({denum}/{num}))'"
                ),
                VideoAlignment::Left => format!(
                    "[#input#]crop='if(gte(iw,ih),ih*({num}/{denum}),iw):if(gte(iw,ih),ih,iw*({denum}/{num})):0:0'"
                ),
                VideoAlignment::Right => format!(
                    "[#input#]crop='if(gte(iw,ih),ih*({num}/{denum}),iw):if(gte(iw,ih),ih,iw*({denum}/{num})):if(gte(iw,ih),iw - ih*({num}/{denum}),0):0'"
                ),
            };
            log_debug(
                LogServiceType::Other,
                format!("align {:?}, crop: {}", alignment, crop_expr),
            );
            self.add_video_effect(crop_expr);
        }
        Ok(self)
    }

    pub fn set_crop(&mut self, width: u16, height: u16) -> &mut Self {
        self.add_video_effect(format!("[#input#]crop={}:{}", width, height));
        self
    }

    pub fn add_overlay(&mut self, overlay: VideoOverlay) -> &mut Self {
        self.add_input(overlay.path);
        self.add_video_effect(format!("[#input#]split=2[rs1a][rs1b];[{}][rs1a]scale='rw*{}':-1[logo];[logo]format=argb,colorchannelmixer=aa={}[logotrsp];[rs1b][logotrsp]overlay='{}'", self.current_input, overlay.ratio, overlay.opacity, overlay.position.as_filter(overlay.margin.unwrap_or(0.02))));

        self
    }

    pub fn rgb_to_bgr(rgb: &str) -> VideoToolsResult<String> {
        if rgb.chars().count() != 6 {
            return Err(VideoToolsError::Message(format!(
                "RGB Color must be exactly 6 characters long, but found {} characters",
                rgb.chars().count()
            )));
        }

        // Assumes the string is exactly 6 characters long (i.e. RRGGBB)
        let red = &rgb[0..2];
        let green = &rgb[2..4];
        let blue = &rgb[4..6];
        Ok(format!("{}{}{}", blue, green, red))
    }

    async fn generate_ass_file(
        &mut self,
        overlays: Vec<VideoTextOverlay>,
    ) -> VideoToolsResult<String> {
        let probe = self.get_probe_result().await?;
        let (width, height) = probe.size();
        let width = width.unwrap_or(1920);
        let height = height.unwrap_or(1080);
        let mut formats = vec![];
        let mut subs = vec![];
        for overlay in overlays {
            let start = overlay
                .start
                .map(|v| v.to_hms())
                .unwrap_or("0:00:00".to_string());
            let end = overlay
                .end
                .map(|v| v.to_hms())
                .unwrap_or("99:59:59".to_string());
            let id = nanoid!();

            let opacity = if let Some(opacity) = overlay.opacity {
                format!("{:02X}", (255.0 * (1.0 - opacity)) as i32)
            } else {
                String::from("00")
            };
            let shadow_color =
                Self::rgb_to_bgr(&overlay.shadow_color.unwrap_or("000000".to_string()))?;
            let text_color = Self::rgb_to_bgr(&overlay.font_color.unwrap_or("FFFFFF".to_string()))?;
            let alignment = overlay.position.as_ass_alignment();
            formats.push(
                format!("Style:  {}, Arial, {}, &H{opacity}{text_color}, &H{opacity}{shadow_color}, -1, 0, 0, 0, 100, 100, 0, 0, 1, 1, 0, {alignment}, {}, {}, {}, 1
                ", id, overlay.font_size, overlay.margin_horizontal.unwrap_or(0), overlay.margin_horizontal.unwrap_or(0), overlay.margin_vertical.unwrap_or(0)));
            subs.push(format!(
                "
            Dialogue: 0,{start}.00,{end}.00,{id},,,{}",
                overlay.text
            ));
        }
        Ok(format!("[Script Info]
            ; Generated by a TypeScript script
            Title: Generated Subtitles
            ScriptType: v4.00+
            WrapStyle: 0
            PlayResX: {width}
            PlayResY: {height}
            ScaledBorderAndShadow: yes

            [V4+ Styles]
            Format: Name, Fontname, Fontsize, PrimaryColour, OutlineColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
            ; Set Alignment to 1 for bottom left. Adjust MarginL and MarginV to control exact placement.
            Style: Default, Arial, 32, &H00FFFFFF, &H00000000, -1, 0, 0, 0, 100, 100, 0, 0, 1, 2, 0, 1, 20, 20, 20, 20, 1
            {}

            [Events]
            Format: Layer, Start, End, Style, Name, Effect, Text
            {}", formats.join(""), subs.join("")))
    }

    pub async fn add_text_overlay(
        &mut self,
        overlays: Vec<VideoTextOverlay>,
    ) -> VideoToolsResult<&mut Self> {
        let ass_content = self.generate_ass_file(overlays).await?;
        let path = temp_file_in(self.temp_dir.as_deref()).await?;
        tokio::fs::write(&path, ass_content).await?;
        let path = path.to_str().ok_or(VideoToolsError::Message(
            "Unable to get temp path for subtitle file".to_string(),
        ))?;
        let ffpath = path.replace("\\", "/").replace(":", "\\:");
        self.add_video_effect(format!("subtitles='{}'", ffpath));
        self.cleanup_files.push(path.to_string());

        Ok(self)
    }

    pub fn set_intervals(&mut self, intervals: Vec<VideoConvertInterval>) -> &mut Self {
        match intervals.len() {
            0 => self,
            1 => {
                let first = intervals.first().unwrap();
                log_debug(LogServiceType::Other, format!("set interval {:?}", first));
                self.add_input_option("-ss")
                    .add_input_option(first.start.to_string());
                self.expected_start = Some(first.start);
                if let Some(duration) = first.duration {
                    self.add_out_option("-t")
                        .add_out_option((duration).to_string());
                    self.expected_duration = Some(duration)
                }

                self
            }
            _ => self,
        }
    }

    pub async fn clean(&mut self) -> VideoToolsResult<()> {
        let cleaning = self.cleanup_files.clone();
        self.cleanup_files.clear();
        for path in cleaning {
            remove_file(path).await?;
        }
        Ok(())
    }

    /// Apply common FFmpeg args: input options, inputs, filter complex, output options.
    fn apply_common_args(&mut self) {
        for input in &self.input_options {
            self.cmd.arg(input);
        }

        self.cmd.arg("-i").arg(&self.path);

        for input in &self.inputs {
            self.cmd.arg("-i").arg(input);
        }

        if !self.video_effects.is_empty() {
            self.cmd
                .arg("-filter_complex")
                .arg(self.video_effects.join(""));
        }

        for arg in &self.output_options {
            self.cmd.arg(arg);
        }
    }

    /// Build an FFmpeg command configured for HLS output (VOD event mode).
    /// Applies all builder settings (codec, filters, overlays) but outputs
    /// to HLS segments instead of a single file.
    pub fn build_command_for_hls(
        &mut self,
        output_dir: &Path,
        playlist_path: &Path,
        segment_duration: u32,
    ) -> &mut Command {
        self.apply_common_args();

        let segment_pattern = output_dir.join("seg_%05d.ts");

        self.cmd
            .arg("-y")
            .args(["-f", "hls"])
            .args(["-hls_time", &segment_duration.to_string()])
            .args(["-hls_playlist_type", "event"])
            .args(["-hls_flags", "temp_file+append_list"])
            .args(["-hls_segment_filename", &segment_pattern.to_string_lossy()])
            .args(["-hls_allow_cache", "1"])
            .arg(playlist_path.to_string_lossy().as_ref())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());

        &mut self.cmd
    }

    pub async fn run_file(&mut self, to: &str) -> VideoToolsResult<()> {
        let path = self.path.to_string();
        let probe = self.get_probe_result().await.ok();
        let mut frames = probe.as_ref().and_then(|p| p.number_of_video_frames());
        let duration = probe.and_then(|p: FfprobeResult| p.duration());

        log_debug(
            LogServiceType::Other,
            format!(
                "{:?} / {:?} / {:?}",
                duration, frames, self.expected_duration
            ),
        );
        if let (Some(duration), Some(all_frames), Some(expected_duration)) =
            (duration, frames, self.expected_duration)
        {
            frames = Some((all_frames as f64 * (expected_duration / duration)) as isize);
        } else if let (Some(duration), Some(all_frames), Some(expected_start)) =
            (duration, frames, self.expected_start)
        {
            let expected_duration = duration - expected_start;
            frames = Some((all_frames as f64 * (expected_duration / duration)) as isize);
        }

        log_debug(LogServiceType::Other, format!("=> {:?}", frames));
        self.apply_common_args();

        if let Some(format) = &self.format {
            self.cmd.arg("-f").arg(format.to_string());
        }

        self.cmd
            .arg("-y")
            // Progress from `-progress` only: the stats line on stderr isn't `key=value`.
            .arg("-nostats")
            .arg("-progress")
            .arg("pipe:1")
            // Output file
            .arg(to)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            // A dropped run stops ffmpeg.
            .kill_on_drop(true);

        let command = format!(
            "Video command: {}",
            without_query(&self.cmd.printable().to_string(), &path)
        );
        log_debug(LogServiceType::Other, command.clone());

        // Run the child command
        let mut child = self.cmd.spawn()?;

        // Take ownership of stdout and stderr from child.
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();

        // Wrap them up and merge them.
        let stdout = LinesStream::new(BufReader::new(stdout).lines());
        let stderr = LinesStream::new(BufReader::new(stderr).lines());
        let mut merged = StreamExt::merge(stdout, stderr);

        let mut lines: Vec<String> = vec![];
        let cancel = self.cancel.clone().unwrap_or_default();
        // Iterate through the stream line-by-line.
        loop {
            let line = tokio::select! {
                line = merged.next() => line,
                _ = cancel.cancelled() => None,
            };
            let Some(line) = line else {
                break;
            };
            let line = without_query(&line?, &path);

            if line.contains("error") {
                log_error(LogServiceType::Other, format!("ffmpeg error: {}", line));
            }
            let line_spit = line.split('=').collect::<Vec<&str>>();

            // `-progress` lines are one `key=value`; ffmpeg's stats line on stderr
            // ("frame=  100 fps= 29 ...") is not progress.
            if line_spit.len() == 2 && line_spit[0] == "frame" {
                if let Some(frames) = frames {
                    let frame_number = line_spit[1].parse::<isize>();
                    if let Ok(frame_number) = frame_number {
                        let percent = frame_number as f64 / frames as f64;
                        if let Some(sender) = &self.progress {
                            let _ = sender.send(percent).await;
                        } else {
                            log_debug(
                                LogServiceType::Other,
                                format!("Progress: {}%", round(percent * 100_f64, 1)),
                            );
                        }
                    } else {
                        log_error(
                            LogServiceType::Other,
                            format!("ffmpeg error parsing progress: {}", line),
                        );
                    }
                }
            }
            lines.push(line);
        }
        if cancel.is_cancelled() {
            let _ = child.kill().await;
            self.clean().await?;
            return Err(VideoToolsError::Message("Conversion canceled".to_string()));
        }
        let status = child.wait().await?;
        self.clean().await?;
        if !status.success() {
            log_error(LogServiceType::Other, command);
            for line in lines {
                log_error(LogServiceType::Other, line);
            }
            Err(VideoToolsError::Message(
                "Unable to process video".to_string(),
            ))
        } else {
            Ok(())
        }
    }

    /// Need refactoring!! do not use
    pub async fn run<'a, W>(&mut self, format: &str, _writer: &'a mut W) -> VideoToolsResult<()>
    where
        W: AsyncWrite + Unpin + ?Sized,
    {
        let probe = self.get_probe_result().await.ok();
        let frames = probe.as_ref().and_then(|p| p.number_of_video_frames());

        let mut child = self
            .cmd
            .arg(format!("{}:-", format))
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;

        // Take ownership of stdout and stderr from child.
        let stdout = child.stdout.take().unwrap();
        let stderr = child.stderr.take().unwrap();

        // Wrap them up and merge them.
        let stdout = LinesStream::new(BufReader::new(stdout).lines());
        let stderr = LinesStream::new(BufReader::new(stderr).lines());
        let mut merged = StreamExt::merge(stdout, stderr);

        // Iterate through the stream line-by-line.
        while let Some(line) = merged.next().await {
            let line = line?;
            let line_spit = line.split("=").collect::<Vec<&str>>();
            if line_spit[0] == "frame" {
                if let Some(frames) = frames {
                    let frame_number = line_spit[1].parse::<isize>().unwrap();
                    let percent = frame_number as f64 / frames as f64 * 100 as f64;
                    log_debug(
                        LogServiceType::Other,
                        format!("Progress: {}%", round(percent, 1)),
                    );
                } else {
                    log_debug(
                        LogServiceType::Other,
                        format!("Progress: {} frames", line_spit[1]),
                    );
                }
            }
        }
        child.wait().await.expect("oops");

        Ok(())
    }
}

pub async fn video_hardware() -> VideoToolsResult<Vec<String>> {
    let _lock = FFMPEG_LOCK.read().await;
    let mut child = Command::new(VideoCommandBuilder::get_ffmpeg_path())
        .arg("-hide_banner")
        .arg("-init_hw_device")
        .arg("list")
        .stdout(Stdio::piped())
        .spawn()?;

    let mut results = vec![];
    let stdout = child.stdout.take().unwrap();
    let reader = BufReader::new(stdout);
    let mut lines = reader.lines();
    while let Some(line) = lines.next_line().await.expect("msg") {
        results.push(line.trim().to_string());
    }
    Ok(results)
}

/// [`probe_video`], stopped once `cancel` is cancelled (a source by URL may stall).
pub async fn probe_video_until(
    uri: &str,
    cancel: &tokio_util::sync::CancellationToken,
) -> VideoToolsResult<FfprobeResult> {
    tokio::select! {
        probe = probe_video(uri) => probe,
        _ = cancel.cancelled() => Err(VideoToolsError::Message("Conversion canceled".to_string())),
    }
}

pub async fn probe_video(uri: &str) -> VideoToolsResult<FfprobeResult> {
    let _lock = FFPROBE_LOCK.read().await;
    let output = Command::new(VideoCommandBuilder::get_ffprobe_path())
        .arg("-v")
        .arg("error")
        .arg("-show_streams")
        .arg("-show_entries")
        .arg("format")
        .arg("-of")
        .arg("json")
        .arg(uri)
        // A dropped probe stops ffprobe.
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|_| VideoToolsError::Message("unable to probe video".to_owned()))?;
    // FFprobe also writes decoder complaints on stderr, like "SPS 0 does not exist"
    // for an HEVC stream that does not start with its parameter sets, and still
    // gives a good result: only a failed run or an unreadable result is an error.
    let stderr = without_query(String::from_utf8_lossy(&output.stderr).trim(), uri);
    let probe = if output.status.success() {
        str::from_utf8(&output.stdout)
            .ok()
            .and_then(|stdout| serde_json::from_str::<FfprobeResult>(stdout.trim_end()).ok())
    } else {
        None
    };
    match probe {
        Some(probe) => {
            if !stderr.is_empty() {
                // The URL carries a temporary token in its query.
                let file = uri.split('?').next().unwrap_or(uri);
                log_warn(
                    LogServiceType::Other,
                    format!("ffprobe warnings for {}: {}", file, stderr),
                );
            }
            Ok(probe)
        }
        None if !stderr.is_empty() => Err(VideoToolsError::Message(stderr)),
        None => Err(VideoToolsError::Message("unable to probe video".to_owned())),
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, PartialEq, strum_macros::Display)]
#[strum(serialize_all = "camelCase")]
#[serde(rename_all = "camelCase")]
pub enum VideoTime {
    Seconds(f64),
    Percent(u32),
}

impl VideoTime {
    pub fn position(&self, duration: f64) -> f64 {
        match self {
            VideoTime::Seconds(s) => {
                if s > &duration {
                    duration
                } else {
                    *s
                }
            }
            VideoTime::Percent(p) => duration * (*p as f64 / 100.0),
        }
    }
}

pub async fn thumb_video(uri: &str, at_time: VideoTime) -> VideoToolsResult<Vec<u8>> {
    thumb_video_png(uri, at_time, None).await
}

/// The frame [`thumb_video`] returns, scaled down by FFmpeg to fit in a square of
/// `size` pixels, in a PNG that is hardly compressed. For a frame that is used at
/// that size and not kept: a full 4K picture is slow to write, to pass and to decode.
///
/// A frame more than four times taller than wide is cut to its top square before
/// it is scaled, as `resize_image_reader` does: scaled whole, that square would be
/// left with a few pixels.
pub async fn thumb_video_scaled(
    uri: &str,
    at_time: VideoTime,
    size: u32,
) -> VideoToolsResult<Vec<u8>> {
    thumb_video_png(uri, at_time, Some(size)).await
}

/// With a `size` the frame is scaled down to fit in that square, never up, and the
/// PNG is written fast rather than small.
async fn thumb_video_png(
    uri: &str,
    at_time: VideoTime,
    size: Option<u32>,
) -> VideoToolsResult<Vec<u8>> {
    let ss = match at_time {
        VideoTime::Seconds(s) => s,
        VideoTime::Percent(_) => {
            let duration = get_duration(uri).await?.ok_or(VideoToolsError::Message(
                "Unable to get video duration".to_owned(),
            ))?;
            at_time.position(duration)
        }
    };
    let _lock = FFMPEG_LOCK.read().await;
    let mut command = Command::new(VideoCommandBuilder::get_ffmpeg_path());
    command
        // The caller that gives up, cancelled or timed out, does not leave FFmpeg running.
        .kill_on_drop(true)
        .arg("-ss")
        .arg(ss.to_string())
        .arg("-i")
        .arg(uri)
        .arg("-vframes")
        .arg("1")
        .arg("-f")
        .arg("image2pipe")
        .arg("-vcodec")
        .arg("png");
    if let Some(size) = size {
        // `area` averages the pixels a scaled one covers, like the scaling of a
        // thumbnail does.
        command
            .arg("-vf")
            .arg(format!(
                "crop=iw:'if(lt(iw*4,ih),iw,ih)':0:0,scale='min({size},iw)':'min({size},ih)':force_original_aspect_ratio=decrease:flags=area"
            ))
            .arg("-compression_level")
            .arg("1");
    }
    let output = command.arg("pipe:1").output().await.map_err(|error| {
        VideoToolsError::Message(format!("unable to get video thumb ffmpeg: {:?}", error))
    })?;

    Ok(output.stdout)
}

pub async fn get_number_of_frames(uri: &str) -> Option<isize> {
    if let Ok(probe) = probe_video(uri).await {
        probe.number_of_video_frames()
    } else {
        None
    }
}

pub async fn get_duration(uri: &str) -> VideoToolsResult<Option<f64>> {
    let probe = probe_video(uri).await?;
    Ok(probe.duration())
}

pub async fn convert(uri: &str, to: &str, args: Option<Vec<String>>) {
    let frames = get_number_of_frames(uri).await;
    let _lock = FFMPEG_LOCK.read().await;
    let ffmpegpath = VideoCommandBuilder::get_ffmpeg_path();
    let mut command = Command::new(ffmpegpath);
    command
        .arg("-i")
        .arg(uri)
        .arg("-y")
        .arg("-progress")
        .arg("pipe:1")
        // Output file
        .arg(to)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    if let Some(args) = args {
        command.args(args);
    }
    // Run the child command
    let mut child = command.spawn().unwrap();

    let stdout = child.stdout.take().unwrap();
    let reader = BufReader::new(stdout);
    let mut lines = reader.lines();
    while let Some(line) = lines.next_line().await.expect("msg") {
        let line_spit = line.split("=").collect::<Vec<&str>>();
        if line_spit[0] == "frame" {
            if let Some(frames) = frames {
                let frame_number = line_spit[1].parse::<isize>().unwrap();
                let percent = frame_number as f64 / frames as f64 * 100 as f64;
                log_debug(
                    LogServiceType::Other,
                    format!("Progress: {}%", round(percent, 1)),
                );
            } else {
                log_debug(
                    LogServiceType::Other,
                    format!("Progress: {} frames", line_spit[1]),
                );
            }
        }
    }
    child.wait().await.expect("oops");
}

fn round(x: f64, decimals: u32) -> f64 {
    let y = 10i32.pow(decimals) as f64;
    (x * y).round() / y
}

/// Concatenate multiple video segment files into a single output file using
/// FFmpeg's concat demuxer. All segments must have matching codecs, resolution,
/// and stream parameters. Uses `-c copy` (no re-encoding).
pub async fn concat_videos_in(
    segments: &[String],
    output: &str,
    temp_dir: &Path,
) -> VideoToolsResult<()> {
    let list_path = temp_file_in(Some(temp_dir)).await?;
    let list_path_str = list_path.to_str().ok_or(VideoToolsError::Message(
        "Invalid temp file path for concat list".to_string(),
    ))?;

    let mut content = String::new();
    for segment in segments {
        // Escape single quotes in file paths for the concat demuxer format
        let escaped = segment.replace('\'', "'\\''");
        content.push_str(&format!("file '{}'\n", escaped));
    }
    tokio::fs::write(&list_path, &content).await?;

    let ffmpeg = VideoCommandBuilder::get_ffmpeg_path();
    let mut cmd = Command::new(ffmpeg);
    cmd.arg("-f")
        .arg("concat")
        .arg("-safe")
        .arg("0")
        .arg("-i")
        .arg(list_path_str)
        .arg("-c")
        .arg("copy")
        .arg("-y")
        .arg(output)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    log_debug(LogServiceType::Other, format!("Concat command: {:?}", cmd));

    let mut child = cmd
        .spawn()
        .map_err(|e| VideoToolsError::Message(format!("Failed to spawn ffmpeg concat: {:?}", e)))?;

    let stderr = child.stderr.take().unwrap();
    let reader = BufReader::new(stderr);
    let mut lines = reader.lines();
    let mut messages = vec![];
    while let Some(line) = lines.next_line().await.unwrap_or(None) {
        messages.push(line);
    }

    let status = child.wait().await?;
    let _ = tokio::fs::remove_file(&list_path).await;

    if !status.success() {
        for message in messages {
            log_error(LogServiceType::Other, format!("ffmpeg concat: {message}"));
        }
        Err(VideoToolsError::Message("FFmpeg concat failed".to_string()))
    } else {
        Ok(())
    }
}

/// Concatenate multiple video segment files into a single output file using
/// FFmpeg's concat demuxer with the default temporary directory.
pub async fn concat_videos(segments: &[String], output: &str) -> VideoToolsResult<()> {
    concat_videos_in(segments, output, &default_temp_dir()).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_binary_is_installed_whole_over_the_old_one() {
        let root = tempfile::tempdir().unwrap();
        let downloaded = root.path().join("downloaded");
        let target = root.path().join("ffmpeg");
        std::fs::write(&downloaded, b"new").unwrap();
        std::fs::write(&target, b"old").unwrap();

        let staged = StagedBinary::of(&downloaded, target.clone()).await.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"old");
        staged.swap().await.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");

        // A failed copy keeps the FFmpeg there was, and one not used is removed.
        let missing = root.path().join("missing");
        assert!(StagedBinary::of(&missing, target.clone()).await.is_err());
        drop(StagedBinary::of(&downloaded, target.clone()).await.unwrap());
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(!root.path().join("ffmpeg.new").exists());
    }

    #[tokio::test]
    async fn a_binary_that_runs_is_replaced_and_removed_once_it_ends() {
        let root = tempfile::tempdir().unwrap();
        let name = if cfg!(windows) {
            "ffmpeg.exe"
        } else {
            "ffmpeg"
        };
        let target = root.path().join(name);
        let program = if cfg!(windows) {
            PathBuf::from(std::env::var("SystemRoot").unwrap()).join("System32/ping.exe")
        } else {
            PathBuf::from("/bin/sleep")
        };
        std::fs::copy(program, &target).unwrap();
        let mut command = Command::new(&target);
        if cfg!(windows) {
            command.args(["-n", "60", "127.0.0.1"]);
        } else {
            command.arg("60");
        }
        let mut run = command
            .stdout(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let downloaded = root.path().join("downloaded");
        std::fs::write(&downloaded, b"new").unwrap();

        let staged = StagedBinary::of(&downloaded, target.clone()).await.unwrap();
        staged.swap().await.unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"new");
        assert!(run.try_wait().unwrap().is_none(), "its run goes on");

        run.kill().await.unwrap();
        super::remove_replaced_in(root.path()).await;
        let mut left: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .map(|file| file.unwrap().file_name().into_string().unwrap())
            .collect();
        left.sort();
        assert_eq!(left, ["downloaded", name]);
    }

    #[tokio::test]
    async fn what_ffmpeg_can_do_is_looked_again_once_another_is_installed() {
        let known = KnownOfFfmpeg::new();
        let failed = known
            .get_or_look(|| async { Err::<u32, _>(std::io::Error::other("busy")) })
            .await;
        assert!(failed.is_err(), "a failed look is not kept");
        assert_eq!(known.get_or_look(|| async { Ok(1) }).await.unwrap(), 1);
        FFMPEG_GENERATION.fetch_add(1, Ordering::SeqCst);
        assert_eq!(known.get_or_look(|| async { Ok(2) }).await.unwrap(), 2);
        assert_eq!(known.get_or_look(|| async { Ok(3) }).await.unwrap(), 2);
    }

    /// Run with `cargo test -p redseat-video ffmpeg_is_updated -- --ignored --nocapture`:
    /// installs FFmpeg beside the test binary.
    #[tokio::test]
    #[ignore = "downloads FFmpeg"]
    async fn ffmpeg_is_updated() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let temp = tempfile::tempdir().unwrap();
        for _ in 0..2 {
            VideoCommandBuilder::update_in(temp.path()).await.unwrap();
            println!("{:?}", VideoCommandBuilder::version().await.unwrap());
        }
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
        let installed = std::fs::metadata(VideoCommandBuilder::get_ffmpeg_path()).unwrap();
        assert!(installed.modified().unwrap().elapsed().unwrap() < Duration::from_secs(60));
    }

    #[test]
    fn a_failed_download_leaves_no_temp_file() {
        let root = tempfile::tempdir().unwrap();
        let archive = root.path().join("archive");
        let extracted = root.path().join("extracted");
        std::fs::write(&archive, b"part").unwrap();
        std::fs::create_dir_all(extracted.join("bin")).unwrap();
        drop(super::DownloadTemp(archive.clone()));
        drop(super::DownloadTemp(extracted.clone()));
        assert!(!archive.exists() && !extracted.exists());
    }

    fn has_pair(args: &[String], name: &str, value: &str) -> bool {
        args.windows(2).any(|w| w[0] == name && w[1] == value)
    }

    #[test]
    fn hevc_nvenc_keeps_its_constant_quality() {
        let all = NvencSupport {
            cuda: true,
            hevc: true,
            hevc_10bit: true,
            hevc_temporal_aq: true,
            hevc_b_frames: true,
            av1: true,
        };
        let args = hevc_nvenc_args(31, &all, false, true);
        assert_eq!(args[0], "hevc_nvenc");
        assert!(has_pair(&args, "-cq:v", "31"));
        assert!(has_pair(&args, "-rc:v", "vbr"));
        assert!(has_pair(&args, "-b:v", "0"));
        assert!(has_pair(&args, "-multipass", "fullres"));
        assert!(has_pair(&args, "-temporal-aq", "1"));
        assert!(has_pair(&args, "-profile:v", "main10"));
        assert!(has_pair(&args, "-pix_fmt", "p010le"));
        assert!(has_pair(&args, "-bf", "3"));
        assert!(has_pair(&args, "-b_ref_mode", "middle"));
        assert!(has_pair(&args, "-tag:v", "hvc1"));
        assert!(has_pair(&args, "-level", "5.1"));
        // Nothing pinning the quality, nothing hevc_nvenc doesn't have, no option twice.
        for absent in [
            "-qmin",
            "-qmax",
            "-b_strategy",
            "-i_qfactor",
            "-b_qfactor",
            "-qcomp",
            "-qblur",
            "-sc_threshold",
            "-keyint_min",
            "-bufsize",
        ] {
            assert!(!args.iter().any(|a| a == absent), "{absent}");
        }
        let options: Vec<&String> = args.iter().filter(|a| a.starts_with('-')).collect();
        let mut unique = options.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), options.len(), "{options:?}");
    }

    #[test]
    fn hevc_nvenc_leaves_out_what_the_gpu_cant_do() {
        // A Maxwell GPU: 8-bit HEVC only, no temporal AQ, no B-frames.
        let maxwell = NvencSupport {
            cuda: true,
            hevc: true,
            ..Default::default()
        };
        let args = hevc_nvenc_args(28, &maxwell, false, true);
        assert!(has_pair(&args, "-profile:v", "main"));
        assert!(has_pair(&args, "-pix_fmt", "nv12"));
        assert!(has_pair(&args, "-bf", "0"));
        assert!(
            !args
                .iter()
                .any(|a| a == "-temporal-aq" || a == "-b_ref_mode")
        );
        assert!(!args.iter().any(|a| a == "main10" || a == "p010le"));
        // Frames decoded by the GPU keep their format.
        let args = hevc_nvenc_args(28, &maxwell, true, true);
        assert!(!args.iter().any(|a| a == "-pix_fmt"));
        // A picture beyond level 5.1 gets the level NVENC picks.
        let args = hevc_nvenc_args(28, &maxwell, false, false);
        assert!(!args.iter().any(|a| a == "-level"));
    }

    #[test]
    fn av1_nvenc_keeps_its_constant_quality() {
        let args = av1_nvenc_args(40, false, true);
        assert_eq!(args[0], "av1_nvenc");
        assert!(has_pair(&args, "-cq:v", "40"));
        assert!(has_pair(&args, "-rc:v", "vbr"));
        assert!(has_pair(&args, "-b:v", "0"));
        assert!(has_pair(&args, "-pix_fmt", "p010le"));
        assert!(has_pair(&args, "-level", "5.1"));
        assert!(!args.iter().any(|a| a == "-qmin" || a == "-qmax"));
        let options: Vec<&String> = args.iter().filter(|a| a.starts_with('-')).collect();
        let mut unique = options.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), options.len(), "{options:?}");
        // Frames decoded by the GPU keep their format; beyond 5.1, NVENC's level.
        let args = av1_nvenc_args(40, true, false);
        assert!(!args.iter().any(|a| a == "-pix_fmt" || a == "-level"));
    }

    #[test]
    fn a_crf_moves_to_the_other_encoder() {
        let moved = |codec: RsVideoCodec, crf, from_hw, to_hw| {
            crf_for_encoder(crf, (&codec, from_hw), (&codec, to_hw))
        };
        assert_eq!(moved(RsVideoCodec::H265, 22, false, true), 29);
        assert_eq!(moved(RsVideoCodec::H265, 29, true, false), 22);
        assert_eq!(moved(RsVideoCodec::H265, 29, true, true), 29);
        assert_eq!(moved(RsVideoCodec::H265, 22, false, false), 22);
        assert_eq!(moved(RsVideoCodec::H264, 20, false, true), 25);
        assert_eq!(moved(RsVideoCodec::AV1, 30, false, true), 30);
        // Below what the search tries, within the encoder's scale.
        assert_eq!(moved(RsVideoCodec::H265, 20, true, false), 13);
        assert_eq!(moved(RsVideoCodec::H265, 5, true, false), 1);
        assert_eq!(moved(RsVideoCodec::H265, 50, false, true), 51);
        // Measured in H.265 for an AV1 GPU, on AV1's longer scale.
        let (h265, av1) = (RsVideoCodec::H265, RsVideoCodec::AV1);
        assert_eq!(crf_for_encoder(30, (&h265, true), (&av1, true)), 40);
        assert_eq!(crf_for_encoder(51, (&h265, true), (&av1, true)), 61);
    }

    #[test]
    fn an_av1_of_another_gpu_is_measured_in_h265_by_one_without_av1() {
        let hevc = NvencSupport {
            cuda: true,
            hevc: true,
            ..Default::default()
        };
        let av1 = NvencSupport { av1: true, ..hevc };
        let measured = |nvenc, to_hw| measuring_codec(&RsVideoCodec::AV1, nvenc, to_hw);
        assert_eq!(measured(&hevc, true), RsVideoCodec::H265);
        assert_eq!(measured(&av1, true), RsVideoCodec::AV1);
        assert_eq!(measured(&hevc, false), RsVideoCodec::AV1);
        assert_eq!(measured(&NvencSupport::default(), true), RsVideoCodec::AV1);
    }

    #[test]
    fn a_token_is_left_out_of_a_logged_line() {
        let uri = "http://localhost:8080/medias/1?sharetoken=abc";
        assert_eq!(
            without_query(&format!("{uri}: Server returned 404"), uri),
            "http://localhost:8080/medias/1: Server returned 404"
        );
        assert_eq!(without_query("a.mp4: bad", "a.mp4"), "a.mp4: bad");
    }

    #[test]
    fn level_51_holds_up_to_4k_at_60_fps() {
        assert!(fits_hevc_level_51(1920, 1080, Some(120.0)));
        assert!(fits_hevc_level_51(3840, 2160, Some(60.0)));
        assert!(fits_hevc_level_51(2160, 3840, None));
        assert!(!fits_hevc_level_51(3840, 2160, Some(120.0)));
        assert!(!fits_hevc_level_51(5312, 2988, Some(30.0)));
        assert!(!fits_hevc_level_51(7680, 4320, Some(24.0)));
        // Counted in whole blocks of 64: just past 4096x2176.
        assert!(fits_hevc_level_51(4096, 2160, Some(60.0)));
        assert!(!fits_hevc_level_51(4098, 2160, Some(30.0)));
        assert!(!fits_av1_level_51(4098, 2160, Some(30.0)));
        // Few samples, a side too long.
        assert!(!fits_hevc_level_51(9000, 900, Some(30.0)));
        // AV1 also caps the width at 8192 and the height at 4352.
        assert!(fits_av1_level_51(3840, 2160, Some(60.0)));
        assert!(fits_av1_level_51(2160, 3840, None));
        assert!(fits_hevc_level_51(1440, 5120, Some(30.0)));
        assert!(!fits_av1_level_51(1440, 5120, Some(30.0)));
        // Rotated by the conversion, it would be 1440x5120.
        assert!(!fits_av1_level_51(5120, 1440, Some(30.0)));
    }

    #[test]
    fn the_newest_ffmpeg_release_is_picked() {
        let names = [
            "checksums.sha256",
            "ffmpeg-master-latest-win64-gpl.zip",
            "ffmpeg-n8.1-latest-win64-gpl-8.1.zip",
            "ffmpeg-n9.1-latest-win64-gpl-shared-9.1.zip",
            "ffmpeg-n9.1-latest-win64-lgpl-9.1.zip",
            "ffmpeg-n9.1-latest-winarm64-gpl-9.1.zip",
            "ffmpeg-n9.1-latest-win64-gpl-9.1.zip",
            "ffmpeg-n10.0-latest-linux64-gpl-10.0.tar.xz",
        ];
        assert_eq!(
            super::newest_ffmpeg_builds_asset(&names, "win64", "zip").as_deref(),
            Some("ffmpeg-n9.1-latest-win64-gpl-9.1.zip")
        );
        assert_eq!(
            super::newest_ffmpeg_builds_asset(&names, "linux64", "tar.xz").as_deref(),
            Some("ffmpeg-n10.0-latest-linux64-gpl-10.0.tar.xz")
        );
        assert_eq!(
            super::newest_ffmpeg_builds_asset(&names, "linuxarm64", "tar.xz"),
            None
        );
    }

    /// Run with `cargo test -p redseat-video the_latest_ffmpeg_release_is_found -- --ignored`.
    #[cfg(not(target_os = "macos"))]
    #[tokio::test]
    #[ignore = "needs the network"]
    async fn the_latest_ffmpeg_release_is_found() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        for (platform, extension) in [
            ("win64", "zip"),
            ("winarm64", "zip"),
            ("linux64", "tar.xz"),
            ("linuxarm64", "tar.xz"),
        ] {
            let url = super::latest_ffmpeg_builds_url(platform, extension)
                .await
                .unwrap();
            println!("{url}");
            assert!(url.starts_with("https://"));
            assert!(url.contains("/ffmpeg-n"));
            assert!(url.contains(&format!("-latest-{platform}-gpl-")));
            assert!(url.ends_with(extension));
        }
    }

    #[tokio::test]
    async fn convert() {
        //convert_to_pipe("C:/Users/arnau/Downloads/IMG_5020.mov", None).await;
    }

    /// A conversion whose token is cancelled stops ffmpeg at once and fails.
    /// Downloads FFmpeg beside the test binary when missing.
    /// Run with `cargo test -p redseat-video a_cancelled_conversion_stops -- --ignored`.
    #[tokio::test]
    #[ignore = "needs FFmpeg"]
    async fn a_cancelled_conversion_stops() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        if VideoCommandBuilder::version().await.unwrap().is_none() {
            VideoCommandBuilder::download().await.unwrap();
        }
        let directory = tempfile::tempdir().unwrap();
        let video = directory.path().join("long.mp4");
        let made = Command::new(VideoCommandBuilder::get_ffmpeg_path())
            .args([
                "-f",
                "lavfi",
                "-i",
                "testsrc2=duration=120:size=1280x720:rate=30",
            ])
            .args([
                "-c:v",
                "libx264",
                "-preset",
                "ultrafast",
                "-pix_fmt",
                "yuv420p",
            ])
            .arg(&video)
            .output()
            .await
            .unwrap();
        assert!(made.status.success());

        let mut builder = VideoCommandBuilder::new(video.to_string_lossy().to_string()).await;
        let cancel = tokio_util::sync::CancellationToken::new();
        builder.set_cancel(cancel.clone());
        builder
            .set_request(VideoConvertRequest {
                codec: Some(RsVideoCodec::H265),
                crf: Some(20),
                ..Default::default()
            })
            .await
            .unwrap();
        let canceller = cancel.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(1)).await;
            canceller.cancel();
        });
        let started = std::time::Instant::now();
        let output = directory.path().join("out.mp4");
        let result = builder.run_file(&output.to_string_lossy()).await;
        assert!(result.is_err(), "a cancelled conversion fails");
        assert!(
            started.elapsed() < Duration::from_secs(20),
            "it stopped instead of converting two minutes of video: {:?}",
            started.elapsed()
        );
    }

    /// A frame scaled by FFmpeg must be the frame read the usual way, at the size
    /// asked: the same picture as scaling it afterwards, and never scaled up.
    /// Downloads FFmpeg beside the test binary when missing.
    /// Run with `cargo test -p redseat-video scaled_thumb_is_the_same_picture -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "needs FFmpeg"]
    async fn scaled_thumb_is_the_same_picture() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        if VideoCommandBuilder::version().await.unwrap().is_none() {
            VideoCommandBuilder::download().await.unwrap();
        }
        let directory = tempfile::tempdir().unwrap();
        // The last one is more than four times taller than wide: its top square.
        for (source, expected) in [
            ("1280x720", (512, 288)),
            ("320x180", (320, 180)),
            ("160x1280", (160, 160)),
        ] {
            let video = directory.path().join(format!("{source}.mp4"));
            let made = Command::new(VideoCommandBuilder::get_ffmpeg_path())
                .args(["-f", "lavfi", "-i"])
                .arg(format!("testsrc2=duration=2:size={source}:rate=10"))
                .args(["-pix_fmt", "yuv420p"])
                .arg(&video)
                .output()
                .await
                .unwrap();
            assert!(made.status.success());
            let uri = video.to_string_lossy().to_string();

            for seconds in [0.25, 1.0, 1.75] {
                let at = || VideoTime::Seconds(seconds);
                let full = image::load_from_memory(&thumb_video(&uri, at()).await.unwrap());
                let scaled = thumb_video_scaled(&uri, at(), 512).await.unwrap();
                let scaled = image::load_from_memory(&scaled).unwrap().to_rgb8();
                assert_eq!(scaled.dimensions(), expected);

                // Cut and scaled afterwards, as embeddings did before: close, not equal.
                let full = full.unwrap();
                let cut = if full.width() * 4 < full.height() {
                    full.crop_imm(0, 0, full.width(), full.width())
                } else {
                    full
                };
                let usual = cut.thumbnail(expected.0, expected.1).to_rgb8();
                let difference = usual
                    .as_raw()
                    .iter()
                    .zip(scaled.as_raw())
                    .map(|(a, b)| f64::from(a.abs_diff(*b)))
                    .sum::<f64>()
                    / usual.as_raw().len() as f64;
                println!("{source} at {seconds} s: mean difference {difference:.2} of 255");
                assert!(difference < 6.0, "mean difference {difference}");
            }
        }
    }
}
