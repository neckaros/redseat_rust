//! The gallery-dl executable and its list of sites, in the server's `tools` folder:
//! downloaded when missing, refreshed when a week old (a failed attempt is retried
//! after 15 minutes), both at the same time. The list is saved parsed, as JSON.

use std::{
    path::{Path, PathBuf},
    sync::LazyLock,
    time::{Duration, Instant, SystemTime},
};

use nanoid::nanoid;
use rs_plugin_common_interfaces::domain::gallery_dl::GalleryDlSite;
use tokio::{
    fs,
    sync::{Mutex, RwLock, RwLockReadGuard},
};

use super::{GalleryDlError, GalleryDlResult, sites};
use crate::{
    server::get_server_file_path_array,
    tools::log::{LogServiceType, log_error, log_info},
};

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

/// Held by every run (read) and by a replacement of the executable (write).
static EXECUTION_LOCK: LazyLock<RwLock<()>> = LazyLock::new(|| RwLock::new(()));
static UPDATE_STATE: LazyLock<Mutex<UpdateState>> =
    LazyLock::new(|| Mutex::new(UpdateState::default()));

#[derive(Debug, Default)]
struct UpdateState {
    last_attempt: Option<Instant>,
    last_error: Option<String>,
}

/// Loads the saved list of sites, then downloads what is missing or a week old. Run
/// in the background at start.
pub async fn initialize() -> GalleryDlResult<()> {
    ensure_ready().await.map(|_| ())
}

/// Loads the list of sites saved by the last download, if any.
pub async fn load_saved_sites() {
    let Ok(path) = sites_path().await else {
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

/// The executable, downloaded or refreshed first when needed, with the list of sites.
pub async fn ensure_ready() -> GalleryDlResult<PathBuf> {
    let binary = binary_path().await?;
    let sites_file = sites_path().await?;
    let mut state = UPDATE_STATE.lock().await;
    if sites::sites().is_none() {
        load_saved_sites().await;
    }
    let binary_old = needs_update(&binary).await;
    let sites_old = needs_update(&sites_file).await || sites::sites().is_none();
    if !binary_old && !sites_old {
        return Ok(binary);
    }
    let binary_exists = fs::metadata(&binary).await.is_ok();
    let attempted_recently = state
        .last_attempt
        .is_some_and(|attempt| attempt.elapsed() < UPDATE_RETRY_INTERVAL);
    if attempted_recently {
        return if binary_exists {
            Ok(binary)
        } else {
            Err(GalleryDlError::internal(format!(
                "gallery-dl is not downloaded yet: {}",
                state
                    .last_error
                    .as_deref()
                    .unwrap_or("download in progress")
            )))
        };
    }
    state.last_attempt = Some(Instant::now());
    state.last_error = None;

    let mut errors = vec![];
    if sites_old && let Err(error) = download_sites(&sites_file).await {
        errors.push(format!("site list: {error}"));
    }
    if binary_old {
        // Runs finish before the executable is replaced.
        let _execution = EXECUTION_LOCK.write().await;
        match download_binary(&binary).await {
            Ok(()) => log_info(
                LogServiceType::Other,
                format!("Updated gallery-dl at {binary:?}"),
            ),
            Err(error) => errors.push(format!("executable: {error}")),
        }
    }
    if !errors.is_empty() {
        let error = errors.join("; ");
        log_error(
            LogServiceType::Other,
            format!("Unable to update gallery-dl: {error}"),
        );
        state.last_error = Some(error.clone());
        if fs::metadata(&binary).await.is_err() {
            return Err(GalleryDlError::internal(format!(
                "gallery-dl could not be downloaded: {error}"
            )));
        }
    }
    Ok(binary)
}

/// Held while gallery-dl runs, so the executable isn't replaced meanwhile.
pub async fn execution_guard() -> RwLockReadGuard<'static, ()> {
    EXECUTION_LOCK.read().await
}

async fn binary_path() -> GalleryDlResult<PathBuf> {
    Ok(get_server_file_path_array(vec!["tools", FILE_NAME]).await?)
}

async fn sites_path() -> GalleryDlResult<PathBuf> {
    Ok(get_server_file_path_array(vec!["tools", SITES_FILE_NAME]).await?)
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

/// Writes `content` beside `target`, then moves it in place.
async fn install(target: &Path, content: &[u8], executable: bool) -> GalleryDlResult<()> {
    let temporary = target.with_file_name(format!(".{}.{}.download", FILE_NAME, nanoid!()));
    fs::write(&temporary, content).await?;
    #[cfg(unix)]
    if executable {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&temporary, std::fs::Permissions::from_mode(0o755)).await?;
    }
    #[cfg(not(unix))]
    let _ = executable;
    if let Err(error) = fs::rename(&temporary, target).await {
        let _ = fs::remove_file(&temporary).await;
        return Err(error.into());
    }
    Ok(())
}

async fn download_binary(target: &Path) -> GalleryDlResult<()> {
    let url = BINARY_URL.ok_or_else(|| {
        GalleryDlError::internal("gallery-dl has no executable for this platform")
    })?;
    log_info(
        LogServiceType::Other,
        format!("Downloading gallery-dl to {target:?}"),
    );
    let content = download(url).await?;
    install(target, &content, true).await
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
