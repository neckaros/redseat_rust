//! What a lost server, or a lost library, gets back from its backups. See `docs/BACKUPS.md`,
//! "Restore".
//!
//! A server is restored from the place of its own backup and its password
//! ([`ModelController::restore_backup`]): its database and identity are prepared beside those
//! in use ([`staging`]), which they replace when the server starts again. Its libraries are
//! then known, without their database: each is restored from its own backups
//! ([`ModelController::restore_library`]), its database then the files that aren't there.

mod files;
mod library;
mod staging;
#[cfg(test)]
mod tests;

use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use futures::{StreamExt, TryStreamExt, stream};

pub use staging::apply_staged_server;

use super::{
    ModelController,
    backup_crypt::{Found, FoundKeys},
    error::{Error, Result},
    users::{ConnectedUser, UserRole},
};
use crate::{
    domain::{
        ElementAction,
        backup::{
            Backup, BackupFileKind, BackupRestoreRequest, RestoreFailure, RestorePhase,
            RestoreStatus,
        },
        library::LibraryMessage,
    },
    error::{RsError, RsResult},
    plugins::sources::{AsyncReadPinBox, Source, is_missing_file_error},
    routes::sse::SseEvent,
    server::{ServerConfig, get_raw_config, get_server_local_path},
    tools::{
        clock::now,
        log::{LogServiceType, log_error, log_info},
    },
};

/// Files of a backup read at once to know what they are: only their start is.
const READS_AT_ONCE: usize = 8;
/// Time between two events of a restore in the same phase.
const EVENT_INTERVAL: Duration = Duration::from_millis(500);
/// For the plugins to be loaded, before the restores a restart stopped go on.
const RESUME_DELAY: Duration = Duration::from_secs(60);

/// The restores, and the libraries waiting for one.
#[derive(Clone, Default)]
pub struct Restores(Arc<Mutex<RestoresState>>);

#[derive(Default)]
struct RestoresState {
    /// The libraries of `Libraries_Restores`.
    libraries: HashSet<String>,
    /// By library; `None` for a backup given by its place.
    statuses: HashMap<Option<String>, RestoreStatus>,
    stopping: HashSet<Option<String>>,
    told: HashMap<Option<String>, Instant>,
}

impl Restores {
    fn state(&self) -> MutexGuard<'_, RestoresState> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Whether a library isn't whole yet.
    pub fn is_waiting(&self, library_id: &str) -> bool {
        self.state().libraries.contains(library_id)
    }

    fn wait(&self, library_id: &str) {
        self.state().libraries.insert(library_id.to_string());
    }

    /// A library removed: a restore at work stops.
    pub(super) fn forget(&self, library_id: &str) {
        let mut state = self.state();
        state.libraries.remove(library_id);
        state.stopping.insert(Some(library_id.to_string()));
    }

    fn statuses(&self) -> Vec<RestoreStatus> {
        let mut statuses: Vec<_> = self.state().statuses.values().cloned().collect();
        statuses.sort_by(|a, b| a.library.cmp(&b.library));
        statuses
    }

    /// Takes the restore of `library`, unless it is at work.
    fn start(&self, library: &Option<String>) -> Result<RestoreStatus> {
        let mut state = self.state();
        let running = state.statuses.get(library);
        if running.is_some_and(|status| status.phase.is_running()) {
            return Err(Error::RestoreInProgress);
        }
        let status = RestoreStatus {
            library: library.clone(),
            ..Default::default()
        };
        state.stopping.remove(library);
        state.statuses.insert(library.clone(), status.clone());
        Ok(status)
    }

    fn is_stopping(&self, library: &Option<String>) -> bool {
        self.state().stopping.contains(library)
    }

    /// Changes a status. Gives it when it is to be told.
    fn change(
        &self,
        library: &Option<String>,
        change: impl FnOnce(&mut RestoreStatus),
    ) -> Option<RestoreStatus> {
        let mut state = self.state();
        let status = state.statuses.get_mut(library)?;
        let phase = status.phase;
        change(status);
        let status = status.clone();
        let told = state.told.get(library);
        if phase == status.phase && told.is_some_and(|told| told.elapsed() < EVENT_INTERVAL) {
            return None;
        }
        state.told.insert(library.clone(), Instant::now());
        Some(status)
    }
}

fn failed(failure: RestoreFailure, reason: impl Into<String>) -> RsError {
    Error::RestoreFailed(failure, reason.into()).into()
}

fn log_restore(message: String) {
    log_info(LogServiceType::Scheduler, format!("Restore: {message}"));
}

/// A file of the storage of a backup, `None` when it is gone.
async fn open_stored(
    mc: &ModelController,
    storage: &dyn Source,
    path: &str,
) -> RsResult<Option<AsyncReadPinBox>> {
    let read = async {
        let file = storage.get_file(path, None).await?;
        let user = &ConnectedUser::ServerAdmin;
        file.into_reader(None, None, None, Some((mc.clone(), user)), None)
            .await
    };
    match read.await {
        Ok(reader) => Ok(Some(reader.stream)),
        Err(error) if is_missing_file_error(&error) => Ok(None),
        Err(error) => Err(error),
    }
}

/// What the files at `paths` say they are, as they come. Those that aren't of an encrypted
/// backup, or of another one, give nothing.
fn read_files<'a>(
    mc: &'a ModelController,
    storage: &'a dyn Source,
    keys: &'a FoundKeys,
    paths: &[String],
) -> impl futures::Stream<Item = RsResult<Option<(String, Found)>>> + 'a {
    stream::iter(paths.to_vec())
        .map(move |path| async move {
            let Some(stored) = open_stored(mc, storage, &path).await? else {
                return Ok(None);
            };
            Ok(Some((path, keys.read(stored).await?)))
        })
        .buffer_unordered(READS_AT_ONCE)
}

impl ModelController {
    /// The restores made since the server started.
    pub fn restore_statuses(&self, requesting_user: &ConnectedUser) -> Result<Vec<RestoreStatus>> {
        requesting_user.check_role(&UserRole::Admin)?;
        Ok(self.restores.statuses())
    }

    fn change_restore(
        &self,
        library: &Option<String>,
        change: impl FnOnce(&mut RestoreStatus),
    ) -> RestorePhase {
        let mut phase = RestorePhase::default();
        let told = self.restores.change(library, |status| {
            change(status);
            phase = status.phase;
        });
        if let Some(status) = told {
            self.broadcast_sse(SseEvent::Restores(status));
        }
        phase
    }

    /// A new phase, of `total` files or medias.
    fn restore_phase(&self, library: &Option<String>, phase: RestorePhase, total: usize) {
        self.change_restore(library, |status| {
            status.phase = phase;
            status.current = 0;
            status.total = total as u64;
        });
    }

    /// Says how a restore ended.
    fn end_restore(&self, library: &Option<String>, result: RsResult<RestorePhase>) {
        let what = library.as_deref().unwrap_or("a backup");
        match &result {
            Ok(phase) => log_restore(format!("{what}: {phase:?}")),
            Err(error) => log_error(
                LogServiceType::Scheduler,
                format!("Restore of {what} failed: {error:#}"),
            ),
        }
        self.change_restore(library, |status| match result {
            Ok(phase) => status.phase = phase,
            Err(error) => {
                status.phase = RestorePhase::Failed;
                status.failure = Some(match &error {
                    RsError::Model(Error::RestoreFailed(failure, _)) => *failure,
                    _ => RestoreFailure::Other,
                });
                status.error = Some(match error {
                    RsError::Model(Error::RestoreFailed(_, reason)) => reason,
                    RsError::Model(error) => error.public_message(),
                    error => format!("{error:#}"),
                });
            }
        });
    }

    /// Restores what a backup holds, from its place and its password: a server, which starts
    /// again with it, or a library, added with its backup to be restored
    /// ([`Self::restore_library`]).
    pub async fn restore_backup(
        &self,
        request: BackupRestoreRequest,
        requesting_user: &ConnectedUser,
    ) -> RsResult<RestoreStatus> {
        requesting_user.check_role(&UserRole::Admin)?;
        if request.password.is_empty() {
            return Err(Error::RestoreRefused("the password is missing".to_string()).into());
        }
        let status = self.restores.start(&None)?;
        let (mc, user) = (self.clone(), requesting_user.clone());
        tokio::spawn(async move {
            let result = async {
                let folder = get_server_local_path().await?;
                let config = get_raw_config().await?;
                mc.restore_place(request, &user, &folder, config).await
            };
            let result = result.await;
            let restarting = matches!(result, Ok(RestorePhase::Restarting));
            mc.end_restore(&None, result);
            if restarting {
                // The apps are told first.
                tokio::time::sleep(Duration::from_secs(1)).await;
                crate::routes::infos::restart().await;
            }
        });
        Ok(status)
    }

    /// `folder` and `config` are those of this server.
    async fn restore_place(
        &self,
        request: BackupRestoreRequest,
        user: &ConnectedUser,
        folder: &Path,
        config: ServerConfig,
    ) -> RsResult<RestorePhase> {
        let place = Backup {
            id: String::new(),
            name: String::new(),
            source: request.source,
            plugin: request.plugin,
            credentials: request.credentials,
            library: None,
            path: request.path,
            schedule: None,
            filter: None,
            last: None,
            password: Some(request.password.clone()),
            size: 0,
            max_versions: 1,
            max_database_versions: 3,
        };
        let storage = (self.plugin_manager)
            .provider_for_backup(place.clone(), self.clone())
            .await?;
        let nothing = || failed(RestoreFailure::NothingFound, "The place has no backup");
        let paths = match storage.list().await {
            Ok(paths) => paths,
            Err(error) if is_missing_file_error(&error) => return Err(nothing()),
            Err(error) => return Err(error),
        };
        self.restore_phase(&None, RestorePhase::Listing, paths.len());
        let keys = FoundKeys::new(&request.password);

        // Any file tells whose backup it is.
        let mut other_password = false;
        let mut first = None;
        {
            let mut files = std::pin::pin!(read_files(self, &*storage, &keys, &paths));
            while let Some(file) = files.try_next().await? {
                self.change_restore(&None, |status| status.current += 1);
                match file {
                    Some((_, Found::File(file))) => {
                        first = Some(file);
                        break;
                    }
                    Some((_, Found::OtherPassword)) => other_password = true,
                    _ => {}
                }
            }
        }
        let Some(first) = first else {
            return Err(if other_password {
                failed(
                    RestoreFailure::WrongPassword,
                    "The password isn't the one of this backup",
                )
            } else {
                nothing()
            });
        };
        self.restore_phase(&None, RestorePhase::Listing, paths.len());
        let found = staging::Place {
            storage: &*storage,
            keys: &keys,
            paths: &paths,
        };
        if matches!(
            first.infos.kind,
            BackupFileKind::Media | BackupFileKind::Library
        ) {
            self.add_found_library(place, found, &first.infos, user)
                .await?;
            return Ok(RestorePhase::Done);
        }
        let admin = match user {
            ConnectedUser::Server(user) => Some(user.clone()),
            _ => None,
        };
        self.stage_server(found, folder, config, request.copy, admin)
            .await?;
        Ok(RestorePhase::Restarting)
    }

    /// Restores a library from its backups: its database when it has none, then the files that
    /// aren't there. Those that are stay as they are. Also for a library in use that lost
    /// files.
    pub async fn restore_library(
        &self,
        library_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<RestoreStatus> {
        requesting_user.check_role(&UserRole::Admin)?;
        let library = (self.store.get_library(library_id).await?)
            .ok_or_else(|| Error::LibraryNotFound(library_id.to_string()))?;
        self.ensure_library_encryption_writable(library_id).await?;
        // The folder of another system would be made in the folder of the server.
        let root = library.root.as_deref().unwrap_or_default();
        if library.source == "PathProvider" && !Path::new(root).is_absolute() {
            return Err(Error::RestoreRefused(
                "the folder of the library isn't one of this server: change it first".to_string(),
            )
            .into());
        }
        let status = self.restores.start(&Some(library_id.to_string()))?;
        let started = (self.store)
            .set_library_restore(library_id, now().timestamp_millis(), true)
            .await;
        if let Err(error) = started {
            let result = Err(RsError::Error(error.to_string()));
            self.end_restore(&Some(library_id.to_string()), result);
            return Err(error.into());
        }
        self.restores.wait(library_id);
        self.run_library_restore(library_id.to_string());
        Ok(status)
    }

    /// Stops the restore of a library, once the files being written are. What is there stays.
    pub async fn stop_library_restore(
        &self,
        library_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        requesting_user.check_role(&UserRole::Admin)?;
        if self.restores.is_waiting(library_id) {
            (self.store)
                .set_library_restore(library_id, now().timestamp_millis(), false)
                .await?;
            let mut state = self.restores.state();
            state.stopping.insert(Some(library_id.to_string()));
        }
        Ok(())
    }

    /// Reads the libraries to restore, and goes on with the restores the server stopped.
    pub(super) async fn start_restores(&self) -> RsResult<()> {
        let mut started = Vec::new();
        for restore in self.store.get_library_restores().await? {
            self.restores.wait(&restore.library);
            if restore.started {
                started.push(restore.library);
            }
        }
        if !started.is_empty() {
            let mc = self.clone();
            tokio::spawn(async move {
                tokio::time::sleep(RESUME_DELAY).await;
                for library in started {
                    // Stopped, or started again by an admin meanwhile.
                    let key = Some(library.clone());
                    if !mc.restores.is_stopping(&key) && mc.restores.start(&key).is_ok() {
                        mc.run_library_restore(library);
                    }
                }
            });
        }
        Ok(())
    }

    fn run_library_restore(&self, library_id: String) {
        let mc = self.clone();
        tokio::spawn(async move {
            let key = Some(library_id.clone());
            let result = mc.restore_library_files(&library_id).await;
            if matches!(result, Ok(RestorePhase::Done))
                && let Err(error) = mc.end_library_restore(&library_id).await
            {
                return mc.end_restore(&key, Err(error));
            }
            mc.end_restore(&key, result);
        });
    }

    /// The library is whole: it is as any other.
    async fn end_library_restore(&self, library_id: &str) -> RsResult<()> {
        self.store.remove_library_restore(library_id).await?;
        self.restores.state().libraries.remove(library_id);
        self.tell_restored_library(library_id, ElementAction::Updated)
            .await?;
        self.convert_restored_library(library_id).await
    }

    async fn tell_restored_library(&self, library_id: &str, action: ElementAction) -> RsResult<()> {
        if let Some(library) = self.store.get_library(library_id).await? {
            self.send_library(LibraryMessage { action, library });
        }
        Ok(())
    }
}
