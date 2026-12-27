//! The gallery-dl executable and its list of sites, in the server's `tools` folder:
//! downloaded when missing, refreshed in the background when a week old (a failed
//! attempt is retried after 15 minutes), or when an admin asks ([`update_now`]). The list
//! is saved parsed, as JSON.

use std::{
    path::{Path, PathBuf},
    sync::{
        LazyLock,
        atomic::{AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use nanoid::nanoid;
use redseat_log::{LogServiceType, log_error, log_info};
use rs_plugin_common_interfaces::domain::{
    gallery_dl::GalleryDlSite, server_tool::ServerToolError,
};
use tokio::{
    fs,
    sync::{Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard},
};

use super::{GalleryDlError, GalleryDlResult, local_file_path, matcher, sites};

const FILE_NAME: &str = if cfg!(target_os = "windows") {
    "gallery-dl.exe"
} else {
    "gallery-dl"
};
const SITES_FILE_NAME: &str = "gallery-dl-sites.json";

const BINARY_URL: Option<&str> = if cfg!(target_os = "windows") {
    Some("https://github.com/gdl-org/builds/releases/latest/download/gallery-dl_windows.exe")
} else if cfg!(all(target_os = "linux", target_arch = "x86_64")) {
    Some("https://github.com/gdl-org/builds/releases/latest/download/gallery-dl_linux")
} else if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
    Some("https://github.com/gdl-org/builds/releases/latest/download/gallery-dl_macos")
} else {
    None
};
const SITES_URL: &str =
    "https://codeberg.org/mikf/gallery-dl/raw/branch/master/docs/supportedsites.md";

const UPDATE_INTERVAL: Duration = Duration::from_secs(7 * 24 * 60 * 60);
const UPDATE_RETRY_INTERVAL: Duration = Duration::from_secs(15 * 60);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(5 * 60);
/// How long a downloaded executable has to tell its version (an antivirus reads it first).
const CHECK_TIMEOUT: Duration = Duration::from_secs(60);
/// How long an update an admin asked for waits for the runs to end.
const IDLE_TIMEOUT: Duration = Duration::from_secs(5 * 60);

/// Held by every run (read) and by a replacement of the executable (write).
static EXECUTION_LOCK: LazyLock<RwLock<()>> = LazyLock::new(|| RwLock::new(()));
/// Raised each time the executable is replaced: what gallery-dl answered before is
/// forgotten ([`matcher`]).
static GENERATION: AtomicU64 = AtomicU64::new(0);
static UPDATE_STATE: LazyLock<Mutex<UpdateState>> =
    LazyLock::new(|| Mutex::new(UpdateState::default()));

#[derive(Debug, Default)]
struct UpdateState {
    last_attempt: Option<Instant>,
    last_error: Option<String>,
}

/// Loads the saved list of sites, then downloads what is missing or a week old. Run
/// in the background at start.
pub async fn initialize(local_dir: &Path) -> GalleryDlResult<()> {
    load_saved_sites(local_dir).await;
    update(local_dir).await
}

/// Loads the list of sites saved by the last download, if any.
pub async fn load_saved_sites(local_dir: &Path) {
    let Ok(path) = sites_path(local_dir).await else {
        return;
    };
    let Ok(saved) = fs::read(&path).await else {
        return;
    };
    match serde_json::from_slice::<Vec<GalleryDlSite>>(&saved) {
        Ok(saved) => sites::set_sites(saved),
        Err(error) => log_error(
            LogServiceType::Other,
            format!("Unable to read the gallery-dl sites {path:?}: {error}"),
        ),
    }
}

/// The executable, with the list of sites. When both are there, a week-old one is
/// refreshed in the background (runs go on meanwhile); else the download is waited for.
pub async fn ensure_ready(local_dir: &Path) -> GalleryDlResult<PathBuf> {
    let binary = binary_path(local_dir).await?;
    let sites_file = sites_path(local_dir).await?;
    if sites::sites().is_none() {
        load_saved_sites(local_dir).await;
    }
    if fs::metadata(&binary).await.is_ok() && sites::sites().is_some() {
        if needs_update(&binary).await || needs_update(&sites_file).await {
            let local_dir = local_dir.to_path_buf();
            tokio::spawn(async move {
                let _ = update(&local_dir).await;
            });
        }
        return Ok(binary);
    }
    let result = update(local_dir).await;
    if fs::metadata(&binary).await.is_ok() {
        return Ok(binary);
    }
    Err(match result {
        Err(error) => error,
        Ok(()) => GalleryDlError::internal("gallery-dl is not downloaded yet"),
    })
}

/// Alias for [`ensure_ready`].
pub async fn ensure_binary(local_dir: &Path) -> GalleryDlResult<PathBuf> {
    ensure_ready(local_dir).await
}

/// Downloads what is missing or a week old, one update at a time (runs don't wait for
/// it, only for the swap of the executable). A failed attempt is tried again after 15
/// minutes: until then, its error.
async fn update(local_dir: &Path) -> GalleryDlResult<()> {
    let binary = binary_path(local_dir).await?;
    let sites_file = sites_path(local_dir).await?;
    let mut state = UPDATE_STATE.lock().await;
    let binary_old = needs_update(&binary).await;
    let sites_old = needs_update(&sites_file).await || sites::sites().is_none();
    if !binary_old && !sites_old {
        return Ok(());
    }
    if state
        .last_attempt
        .is_some_and(|attempt| attempt.elapsed() < UPDATE_RETRY_INTERVAL)
    {
        return match &state.last_error {
            Some(error) => Err(GalleryDlError::internal(format!(
                "gallery-dl could not be downloaded: {error}"
            ))),
            None => Ok(()),
        };
    }
    state.last_attempt = Some(Instant::now());
    state.last_error = None;

    let mut errors = vec![];
    if sites_old && let Err(error) = download_sites(&sites_file).await {
        errors.push(format!("site list: {error}"));
    }
    if binary_old {
        match download_binary(&binary).await {
            Ok(()) => log_info(
                LogServiceType::Other,
                format!("Updated gallery-dl at {binary:?}"),
            ),
            Err(error) => errors.push(format!("executable: {error}")),
        }
    }
    if errors.is_empty() {
        return Ok(());
    }
    let error = errors.join("; ");
    log_error(
        LogServiceType::Other,
        format!("Unable to update gallery-dl: {error}"),
    );
    state.last_error = Some(error.clone());
    Err(GalleryDlError::internal(format!(
        "gallery-dl could not be downloaded: {error}"
    )))
}

/// Downloads the newest executable and list of sites, whatever the age of those there,
/// as an admin asked. The executable must tell its version before it replaces the old
/// one, once nothing runs: runs start as usual meanwhile, and after [`IDLE_TIMEOUT`] the
/// update gives up. A failure keeps the old one; one of the list alone is only logged,
/// the list there still used and refreshed weekly.
pub async fn update_now(local_dir: &Path) -> Result<(), ServerToolError> {
    let failed = |step: ServerToolError, error: GalleryDlError| {
        log_error(
            LogServiceType::Other,
            format!("Unable to update gallery-dl ({step:?}): {error}"),
        );
        step
    };
    let paths = async { Ok((binary_path(local_dir).await?, sites_path(local_dir).await?)) };
    let (binary, sites_file) = paths
        .await
        .map_err(|error| failed(ServerToolError::Install, error))?;
    // A weekly update keeps the state while it waits for the runs, however long they are.
    let Ok(mut state) = tokio::time::timeout(IDLE_TIMEOUT, UPDATE_STATE.lock()).await else {
        let error = GalleryDlError::internal("another update waits for what runs");
        return Err(failed(ServerToolError::Busy, error));
    };
    let content = fetch_binary(&binary)
        .await
        .map_err(|error| failed(ServerToolError::Download, error))?;
    let staged = stage(&binary, &content, true)
        .await
        .map_err(|error| failed(ServerToolError::Install, error))?;
    let result = async {
        redseat_process::version_line(&staged, "--version", CHECK_TIMEOUT)
            .await
            .map_err(|error| failed(ServerToolError::Run, error.into()))?;
        let Some(execution) = idle(&EXECUTION_LOCK, IDLE_TIMEOUT).await else {
            let error = GalleryDlError::internal("still running");
            return Err(failed(ServerToolError::Busy, error));
        };
        swap_executable(&staged, &binary, &execution)
            .await
            .map_err(|error| failed(ServerToolError::Install, error))
    }
    .await;
    if result.is_err() {
        let _ = fs::remove_file(&staged).await;
        return result;
    }
    log_info(
        LogServiceType::Other,
        format!("Updated gallery-dl at {binary:?}"),
    );
    if let Err(error) = download_sites(&sites_file).await {
        log_error(
            LogServiceType::Other,
            format!("Unable to update the list of gallery-dl sites: {error}"),
        );
    }
    state.last_error = None;
    Ok(())
}

/// The execution `lock` once nothing runs, asked again every second for `limit` at most:
/// never waited for, as the runs to come would then wait too.
async fn idle(lock: &RwLock<()>, limit: Duration) -> Option<RwLockWriteGuard<'_, ()>> {
    let start = Instant::now();
    loop {
        if let Ok(execution) = lock.try_write() {
            return Some(execution);
        }
        if start.elapsed() >= limit {
            return None;
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Whether gallery-dl has an executable for this platform.
pub fn supported() -> bool {
    BINARY_URL.is_some()
}

/// The executable when it is there with the list of sites (a week-old one refreshed in
/// the background), else their download started in the background and an error at once
/// (503): for what can't wait minutes.
pub async fn ready_now(local_dir: &Path) -> GalleryDlResult<PathBuf> {
    let binary = binary_path(local_dir).await?;
    if sites::sites().is_none() {
        load_saved_sites(local_dir).await;
    }
    if fs::metadata(&binary).await.is_ok() && sites::sites().is_some() {
        return ensure_ready(local_dir).await;
    }
    let local_dir = local_dir.to_path_buf();
    tokio::spawn(async move {
        let _ = update(&local_dir).await;
    });
    Err(GalleryDlError::new(503, "gallery-dl is not downloaded yet"))
}

/// How many times the executable was replaced since the server started.
pub fn generation() -> u64 {
    GENERATION.load(Ordering::SeqCst)
}

/// Held while gallery-dl runs, so the executable isn't replaced meanwhile.
pub async fn execution_guard() -> RwLockReadGuard<'static, ()> {
    EXECUTION_LOCK.read().await
}

/// Where the executable is, downloaded or not.
pub async fn binary_path(local_dir: &Path) -> GalleryDlResult<PathBuf> {
    Ok(local_file_path(local_dir, &["tools", FILE_NAME]).await?)
}

async fn sites_path(local_dir: &Path) -> GalleryDlResult<PathBuf> {
    Ok(local_file_path(local_dir, &["tools", SITES_FILE_NAME]).await?)
}

/// Missing or a week old. A date in the future (a clock corrected) counts as fresh.
async fn needs_update(path: &Path) -> bool {
    let modified = fs::metadata(path)
        .await
        .ok()
        .and_then(|metadata| metadata.modified().ok());
    match modified {
        Some(modified) => SystemTime::now()
            .duration_since(modified)
            .is_ok_and(|age| age >= UPDATE_INTERVAL),
        None => true,
    }
}

async fn download(url: &str) -> GalleryDlResult<bytes::Bytes> {
    let client = reqwest::Client::builder()
        .timeout(DOWNLOAD_TIMEOUT)
        .build()?;
    Ok(client
        .get(url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?)
}

/// Writes `content` beside `target`: the file written.
async fn stage(target: &Path, content: &[u8], executable: bool) -> GalleryDlResult<PathBuf> {
    let temporary = target.with_file_name(format!(".{}.{}", nanoid!(), FILE_NAME));
    fs::write(&temporary, content).await?;
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755)).await?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    Ok(temporary)
}

/// Moves the executable `staged` onto `target`, nothing running (`_execution`).
async fn swap_executable(
    staged: &Path,
    target: &Path,
    _execution: &RwLockWriteGuard<'static, ()>,
) -> GalleryDlResult<()> {
    // gallery-dl kept running to tell the site of links runs the old one: stopped
    // first, the old file can be deleted.
    matcher::stop();
    replace(staged, target).await?;
    GENERATION.fetch_add(1, Ordering::SeqCst);
    Ok(())
}

/// Writes `content` beside `target`, then moves it in place. The executable's swap
/// waits for the runs (the execution lock), not its download.
async fn install(target: &Path, content: &[u8], executable: bool) -> GalleryDlResult<()> {
    let temporary = stage(target, content, executable).await?;
    let result = if executable {
        let execution = EXECUTION_LOCK.write().await;
        swap_executable(&temporary, target, &execution).await
    } else {
        replace(&temporary, target).await
    };
    if result.is_err() {
        let _ = fs::remove_file(&temporary).await;
    }
    result
}

/// Moves `source` onto `target`. On Windows a file still mapped by a process can't be
/// replaced, but it can be renamed: the old one is moved aside first (put back if the
/// move fails), then deleted when it can be.
async fn replace(source: &Path, target: &Path) -> GalleryDlResult<()> {
    #[cfg(windows)]
    if fs::metadata(target).await.is_ok() {
        let backup = target.with_extension("old");
        let _ = fs::remove_file(&backup).await;
        fs::rename(target, &backup).await?;
        if let Err(error) = fs::rename(source, target).await {
            let _ = fs::rename(&backup, target).await;
            return Err(error.into());
        }
        let _ = fs::remove_file(&backup).await;
        return Ok(());
    }
    fs::rename(source, target).await?;
    Ok(())
}

async fn download_binary(target: &Path) -> GalleryDlResult<()> {
    let content = fetch_binary(target).await?;
    install(target, &content, true).await
}

/// The newest executable, to be put at `target`.
async fn fetch_binary(target: &Path) -> GalleryDlResult<bytes::Bytes> {
    let url = BINARY_URL.ok_or_else(|| {
        GalleryDlError::internal("gallery-dl has no executable for this platform")
    })?;
    log_info(
        LogServiceType::Other,
        format!("Downloading gallery-dl to {target:?}"),
    );
    download(url).await
}

async fn download_sites(target: &Path) -> GalleryDlResult<()> {
    let content = download(SITES_URL).await?;
    let parsed = sites::parse_supported_sites(&String::from_utf8_lossy(&content));
    if parsed.is_empty() {
        return Err(GalleryDlError::internal(
            "gallery-dl's list of sites has no site: its format changed",
        ));
    }
    install(target, &serde_json::to_vec(&parsed)?, false).await?;
    log_info(
        LogServiceType::Other,
        format!(
            "Updated the list of gallery-dl sites: {} sites",
            parsed.len()
        ),
    );
    sites::set_sites(parsed);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Run with `cargo test -p redseat-gallery-dl gallery_dl_is_updated -- --ignored --nocapture`.
    #[tokio::test]
    #[ignore = "downloads gallery-dl"]
    async fn gallery_dl_is_updated_once_nothing_runs() {
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let dir = tempfile::tempdir().unwrap();
        let binary = binary_path(dir.path()).await.unwrap();
        // One there already, too recent for the weekly update.
        fs::write(&binary, b"old").await.unwrap();
        let run = execution_guard().await;
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_secs(20)).await;
            drop(run);
        });
        let before = generation();
        update_now(dir.path()).await.unwrap();
        assert_eq!(generation(), before + 1);
        let version = redseat_process::version_line(&binary, "--version", CHECK_TIMEOUT).await;
        println!("{version:?}");
        assert!(version.is_ok());
        println!("sites: {:?}", sites::sites().map(|sites| sites.len()));
        let mut left = std::fs::read_dir(binary.parent().unwrap()).unwrap();
        assert!(left.all(|file| {
            let name = file.unwrap().file_name().into_string().unwrap();
            [FILE_NAME, SITES_FILE_NAME].contains(&name.as_str())
        }));
    }

    #[tokio::test]
    async fn a_run_under_way_is_not_replaced_and_lets_others_start() {
        // A lock of its own: the other tests run gallery-dl.
        let lock: &'static RwLock<()> = Box::leak(Box::default());
        let run = lock.read().await;
        let waiting = tokio::spawn(idle(lock, Duration::from_secs(1)));
        tokio::time::sleep(Duration::from_millis(100)).await;
        let other = lock.try_read();
        assert!(other.is_ok(), "another run starts meanwhile");
        assert!(waiting.await.unwrap().is_none());
        drop((run, other));
        assert!(idle(lock, Duration::ZERO).await.is_some());
    }
}
