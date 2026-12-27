//! The programs the server downloads and runs (FFmpeg, yt-dlp, gallery-dl): their
//! versions, and their update when an admin asks (`GET /tools`,
//! `POST /tools/:id/update`). See `docs/SERVER_TOOLS.md`.

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{LazyLock, Mutex, MutexGuard, PoisonError},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use rs_plugin_common_interfaces::domain::server_tool::{ServerTool, ServerToolError, ServerToolId};
use tokio::sync::RwLockReadGuard;

use super::{
    ModelController,
    users::{ConnectedUser, UserRole},
};
use crate::{
    error::{RsError, RsResult},
    server::get_server_folder_path_array,
    tools::{
        gallery_dl,
        log::{LogServiceType, log_error},
        process_tree::version_line,
        video_tools::{VideoCommandBuilder, ytdl::YydlContext},
    },
};

/// How long a program has to tell its version.
const VERSION_TIMEOUT: Duration = Duration::from_secs(20);

/// The update of a program an admin last asked for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Update {
    updating: bool,
    error: Option<ServerToolError>,
}

static UPDATES: LazyLock<Updates> = LazyLock::new(Updates::default);

/// The version each program told, with the date and size of the file asked: asked again
/// only once the file is another.
static VERSIONS: LazyLock<Mutex<HashMap<ServerToolId, (SystemTime, u64, String)>>> =
    LazyLock::new(Mutex::default);

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[derive(Default)]
struct Updates(Mutex<HashMap<ServerToolId, Update>>);

impl Updates {
    fn of(&self, id: ServerToolId) -> Update {
        locked(&self.0).get(&id).copied().unwrap_or_default()
    }

    /// Runs `update` in the background as the update of `id`, unless one is under way.
    fn start<F>(&'static self, id: ServerToolId, update: F)
    where
        F: Future<Output = Result<(), ServerToolError>> + Send + 'static,
    {
        {
            let mut updates = locked(&self.0);
            let known = updates.entry(id).or_default();
            if known.updating {
                return;
            }
            *known = Update {
                updating: true,
                error: None,
            };
        }
        // In a task of its own: one that panics still ends as failed.
        let task = tokio::spawn(update);
        tokio::spawn(async move {
            let error = match task.await {
                Ok(result) => result.err(),
                Err(error) => {
                    log_error(
                        LogServiceType::Other,
                        format!("The update of {} stopped: {error}", id.as_str()),
                    );
                    Some(ServerToolError::Unknown)
                }
            };
            locked(&self.0).insert(
                id,
                Update {
                    updating: false,
                    error,
                },
            );
        });
    }
}

/// The programs this server has: gallery-dl has no executable for some platforms.
fn tools() -> Vec<ServerToolId> {
    let mut tools = vec![ServerToolId::Ffmpeg, ServerToolId::YtDlp];
    if gallery_dl::binary::supported() {
        tools.push(ServerToolId::GalleryDl);
    }
    tools
}

async fn path_of(id: ServerToolId) -> RsResult<PathBuf> {
    match id {
        ServerToolId::Ffmpeg => Ok(VideoCommandBuilder::get_ffmpeg_path()),
        ServerToolId::YtDlp => YydlContext::managed_binary_path().await,
        ServerToolId::GalleryDl => gallery_dl::binary::path()
            .await
            .map_err(|error| RsError::Error(error.to_string())),
        ServerToolId::Unknown => Err(RsError::NotFound("server tool".to_string())),
    }
}

async fn update(id: ServerToolId) -> Result<(), ServerToolError> {
    match id {
        ServerToolId::Ffmpeg => {
            let folder = get_server_folder_path_array(vec![".cache"])
                .await
                .map_err(|_| ServerToolError::Download)?;
            VideoCommandBuilder::update_in(&folder).await
        }
        ServerToolId::YtDlp => YydlContext::update_now().await,
        ServerToolId::GalleryDl => gallery_dl::binary::update_now().await,
        ServerToolId::Unknown => Err(ServerToolError::Unknown),
    }
}

/// The version in the first line a program prints: FFmpeg's has more around it
/// (`ffmpeg version n9.1 Copyright (c) ...`).
fn version_in(id: ServerToolId, line: &str) -> String {
    let version = match id {
        ServerToolId::Ffmpeg => line
            .strip_prefix("ffmpeg version ")
            .and_then(|rest| rest.split_whitespace().next()),
        _ => None,
    };
    version.unwrap_or(line).to_string()
}

/// The date and size of a program's file, when it is there.
async fn file_of(path: &Path) -> Option<(SystemTime, u64)> {
    let file = tokio::fs::metadata(path).await.ok()?;
    Some((file.modified().ok()?, file.len()))
}

/// The version the program told, while its file is the same.
fn known_version(id: ServerToolId, file: (SystemTime, u64)) -> Option<String> {
    locked(&VERSIONS)
        .get(&id)
        .filter(|(date, size, _)| (*date, *size) == file)
        .map(|(_, _, version)| version.clone())
}

/// The right to run a program now. yt-dlp and gallery-dl are never run while they are
/// replaced, nor replaced while they run: `None` then, not waited for (a first download).
/// FFmpeg may be: nothing to hold.
fn try_running(id: ServerToolId) -> Option<Option<RwLockReadGuard<'static, ()>>> {
    match id {
        ServerToolId::YtDlp => YydlContext::try_running().map(Some),
        ServerToolId::GalleryDl => gallery_dl::binary::try_execution_guard().map(Some),
        _ => Some(None),
    }
}

async fn status(id: ServerToolId) -> RsResult<ServerTool> {
    // Before the file is read: an update ending meanwhile is told at the next read, never
    // as ended with the version before it.
    let Update { updating, error } = UPDATES.of(id);
    let path = path_of(id).await?;
    let mut file = file_of(&path).await;
    let mut version = None;
    if let Some(asked) = file {
        version = known_version(id, asked);
        if version.is_none()
            && let Some(_running) = try_running(id)
        {
            let told = version_line(&path, asks_version(id), VERSION_TIMEOUT).await;
            // FFmpeg is replaced also while it runs: a version is kept only with the file
            // that told it, another one is asked at the next read.
            file = file_of(&path).await;
            match told {
                Ok(line) if file == Some(asked) => {
                    let told = version_in(id, &line);
                    locked(&VERSIONS).insert(id, (asked.0, asked.1, told.clone()));
                    version = Some(told);
                }
                Ok(_) => {}
                Err(error) => log_error(
                    LogServiceType::Other,
                    format!("Unable to read the version of {path:?}: {error}"),
                ),
            }
        }
    }
    Ok(ServerTool {
        id,
        version,
        installed: file
            .and_then(|(date, _)| date.duration_since(UNIX_EPOCH).ok())
            .and_then(|since| i64::try_from(since.as_millis()).ok()),
        updating,
        error,
    })
}

fn asks_version(id: ServerToolId) -> &'static str {
    match id {
        ServerToolId::Ffmpeg => "-version",
        _ => "--version",
    }
}

impl ModelController {
    /// The programs the server downloads and runs, with their versions.
    pub async fn get_server_tools(
        &self,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<ServerTool>> {
        requesting_user.check_role(&UserRole::Admin)?;
        futures::future::try_join_all(tools().into_iter().map(status)).await
    }

    /// Starts the update of a program to its newest version, in the background, unless
    /// one is under way: the program, updating.
    pub async fn update_server_tool(
        &self,
        id: ServerToolId,
        requesting_user: &ConnectedUser,
    ) -> RsResult<ServerTool> {
        requesting_user.check_role(&UserRole::Admin)?;
        if !tools().contains(&id) {
            return Err(RsError::NotFound("server tool".to_string()));
        }
        // Read first: the answer says it is updating even when it ends at once.
        let tool = status(id).await?;
        UPDATES.start(id, update(id));
        Ok(ServerTool {
            updating: true,
            error: None,
            ..tool
        })
    }
}

#[cfg(test)]
mod tests {
    use rs_plugin_common_interfaces::domain::server_tool::{ServerToolError, ServerToolId};
    use tokio::sync::oneshot;

    use super::{Update, Updates, version_in};

    async fn ended(updates: &Updates, id: ServerToolId) -> Update {
        for _ in 0..500 {
            let update = updates.of(id);
            if !update.updating {
                return update;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("still updating");
    }

    #[tokio::test]
    async fn an_update_runs_once_at_a_time_and_tells_how_it_ended() {
        let updates: &'static Updates = Box::leak(Box::default());
        let id = ServerToolId::YtDlp;
        let (end, wait) = oneshot::channel::<()>();
        updates.start(id, async move {
            let _ = wait.await;
            Err(ServerToolError::Download)
        });
        assert!(updates.of(id).updating);
        assert!(!updates.of(ServerToolId::Ffmpeg).updating);
        updates.start(id, async { panic!("a second one never starts") });
        end.send(()).unwrap();
        assert_eq!(
            ended(updates, id).await.error,
            Some(ServerToolError::Download)
        );

        updates.start(id, async { Ok(()) });
        assert_eq!(ended(updates, id).await, Update::default());

        updates.start(id, async { panic!("a bug") });
        assert_eq!(
            ended(updates, id).await.error,
            Some(ServerToolError::Unknown)
        );
    }

    #[test]
    fn the_version_is_read_in_what_a_program_prints() {
        let line = "ffmpeg version n9.1-55-g7b14643730-20261222 Copyright (c) 2000-2026";
        assert_eq!(
            version_in(ServerToolId::Ffmpeg, line),
            "n9.1-55-g7b14643730-20261222"
        );
        assert_eq!(version_in(ServerToolId::YtDlp, "2026.12.12"), "2026.12.12");
    }
}
