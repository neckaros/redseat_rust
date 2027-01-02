use crate::domain::backup::BackupProcessStatusExt;
use std::{
    collections::HashSet,
    future::Future,
    io::Cursor,
    path::PathBuf,
    pin::Pin,
    task::{Context, Poll, ready},
};

use axum::{
    body::Body,
    response::{IntoResponse, Response},
};
use futures::{TryFutureExt, future::ok};
use http::{HeaderMap, header, request};
use nanoid::nanoid;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::{
    fs::{self, File},
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader, DuplexStream, ReadBuf, copy},
    sync::{mpsc, oneshot},
};
use tokio_stream::StreamExt;
use tokio_util::io::{ReaderStream, StreamReader};

use crate::{
    domain::{
        backup::{
            self, Backup, BackupError, BackupFile, BackupFileInfos, BackupFileKind,
            BackupFileProgress, BackupForAdd, BackupForUpdate, BackupMessage, BackupProcessStatus,
            BackupStatus, BackupWithStatus,
        },
        library::{LibraryRole, ServerLibrary},
        media::{self, DEFAULT_MIME, Media, MediaForUpdate},
        progress::{RsProgress, RsProgressType},
    },
    error::{RsError, RsResult},
    model::libraries::ServerLibraryForAdd,
    plugins::sources::{
        AsyncReadPinBox, FileStreamResult, SourceRead, UnsavedFile,
        async_reader_progress::ProgressReader, error::SourcesError, is_missing_file_error,
    },
    routes::mw_range::RangeDefinition,
    tools::{
        clock::now,
        encryption::{AesTokioDecryptStream, derive_key},
        log::{log_error, log_info},
        scheduler::{RsSchedulerWhen, RsTaskType, backup::BackupTask, parse_cron_schedule},
    },
};

use super::{
    ModelController,
    backup_crypt::{BackupObject, backup_key_id, chosen_password, read_backup_object},
    error::{Error, Result},
    medias::{MediaFileQuery, MediaQuery, MediaSource},
    store::{
        DatabaseSnapshot,
        sql::backups::{BackupInfos, BackupMediaState},
    },
    users::{ConnectedUser, UserRole},
};
use crate::routes::sse::SseEvent;

/// Decrypts a backup's file of the first version as it is read. A failure (the storage's, a
/// wrong password, a damaged file) ends the read with an error, never as if the file were
/// complete.
fn decrypted_backup(mut encrypted: AsyncReadPinBox, key: &[u8; 32]) -> Result<AsyncReadPinBox> {
    let (writer, plain) = tokio::io::duplex(256 * 1024);
    let mut decrypter = AesTokioDecryptStream::new(writer, key, None)
        .map_err(|error| Error::Other(error.to_string()))?;
    let (mut ended, outcome) = oneshot::channel();
    tokio::spawn(async move {
        let decrypt = async {
            let mut buffer = vec![0; 64 * 1024];
            loop {
                let read = encrypted.read(&mut buffer).await?;
                if read == 0 {
                    break;
                }
                (decrypter.write_decrypted(&buffer[..read]).await)
                    .map_err(std::io::Error::other)?;
            }
            decrypter.finalize().await.map_err(std::io::Error::other)
        };
        let result = tokio::select! {
            result = decrypt => result,
            // The reader was dropped (a download given up): the storage isn't read further.
            _ = ended.closed() => return,
        };
        let _ = ended.send(result);
    });
    Ok(Box::pin(DecryptedBackup {
        plain,
        outcome: Some(outcome),
    }))
}

/// The reader of [`decrypted_backup`]: once the plain bytes end, it tells how.
struct DecryptedBackup {
    plain: DuplexStream,
    /// `None` once read.
    outcome: Option<oneshot::Receiver<std::io::Result<()>>>,
}

impl AsyncRead for DecryptedBackup {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let this = self.get_mut();
        let filled = buf.filled().len();
        ready!(Pin::new(&mut this.plain).poll_read(cx, buf))?;
        if buf.filled().len() > filled || buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let Some(outcome) = &mut this.outcome else {
            return Poll::Ready(Ok(()));
        };
        let result = ready!(Pin::new(outcome).poll(cx));
        this.outcome = None;
        Poll::Ready(
            result
                .unwrap_or_else(|_| Err(std::io::Error::other("The backup's decryption stopped"))),
        )
    }
}

/// Extract SQLite from a decrypted backup without buffering the database.
/// Library backups have a little-endian i32 metadata length and JSON prefix;
/// server backups already contain plain SQLite.
pub(crate) async fn sqlite_backup_reader(
    mut reader: FileStreamResult<AsyncReadPinBox>,
    library: bool,
) -> RsResult<FileStreamResult<AsyncReadPinBox>> {
    let invalid = || std::io::Error::new(std::io::ErrorKind::InvalidData, "Invalid SQLite backup");
    if library {
        let length = reader.stream.read_i32_le().await?;
        if length < 0 {
            return Err(invalid().into());
        }
        let prefix_size = 4 + length as u64;
        reader.size = reader
            .size
            .map(|size| size.checked_sub(prefix_size).ok_or_else(invalid))
            .transpose()?;
        let skipped = copy(
            &mut (&mut reader.stream).take(length as u64),
            &mut tokio::io::sink(),
        )
        .await?;
        if skipped != length as u64 {
            return Err(invalid().into());
        }
    }
    let mut signature = [0; 16];
    reader.stream.read_exact(&mut signature).await?;
    if &signature != b"SQLite format 3\0" {
        return Err(invalid().into());
    }
    reader.stream = Box::pin(Cursor::new(signature).chain(reader.stream));
    reader.name = Some("database.sqlite".to_string());
    reader.mime = Some("application/vnd.sqlite3".to_string());
    reader.range = None;
    reader.accept_range = false;
    Ok(reader)
}

pub(crate) fn backup_media_version_key(md5: Option<String>, backup_file_id: &str) -> String {
    match md5.filter(|hash| !hash.is_empty()) {
        Some(hash) => format!("version:{hash}:{backup_file_id}"),
        None => format!("version:missing:{backup_file_id}"),
    }
}

pub(crate) fn backup_source_matches(stored: &str, source_hash: &str) -> bool {
    stored == source_hash
        || stored
            .strip_prefix("version:")
            .and_then(|version| version.rsplit_once(':'))
            .map(|(hash, _)| hash == source_hash)
            .unwrap_or(false)
}

impl ModelController {
    pub(crate) async fn create_database_snapshot(
        &self,
        library_id: Option<&str>,
    ) -> RsResult<DatabaseSnapshot> {
        self.store.create_database_snapshot(library_id).await
    }

    fn validate_backup_schedule(schedule: Option<&str>) -> Result<()> {
        if let Some(schedule) = schedule {
            parse_cron_schedule(schedule)
                .map_err(|_| Error::InvalidBackupSchedule(schedule.to_string()))?;
        }
        Ok(())
    }

    async fn sync_backup_schedule(&self, backup: &Backup) -> Result<()> {
        let task = BackupTask {
            specific_backup: Some(backup.id.clone()),
        };

        if let Some(schedule) = &backup.schedule {
            self.scheduler
                .add(
                    RsTaskType::Backup,
                    RsSchedulerWhen::Cron(schedule.clone()),
                    task,
                )
                .await
                .map_err(|error| Error::Other(error.to_string()))?;
        } else {
            self.scheduler
                .remove_recurring(RsTaskType::Backup, &task)
                .await
                .map_err(|error| Error::Other(error.to_string()))?;
        }
        Ok(())
    }

    pub async fn initialize_backup_schedules(&self) -> Result<()> {
        let backups = self.get_backups(&ConnectedUser::ServerAdmin).await?;
        for backup in backups {
            if backup.schedule.is_none() {
                continue;
            }
            if let Err(error) = self.sync_backup_schedule(&backup).await {
                log_error(
                    crate::tools::log::LogServiceType::Scheduler,
                    format!(
                        "Ignoring invalid schedule for backup {}: {}",
                        backup.id, error
                    ),
                );
            }
        }
        Ok(())
    }

    pub fn send_backup_status(&self, message: BackupMessage) {
        self.broadcast_sse(SseEvent::Backups(message));
    }

    pub fn send_backup_file_status(&self, message: BackupFileProgress) {
        self.broadcast_sse(SseEvent::BackupsFiles(message));
    }

    pub async fn set_backup_status(&self, status: BackupProcessStatus) -> RsResult<()> {
        let backup_id = status.backup.clone();
        let mut progresses = self.backup_processes.write().await;
        if let Some(index) = progresses.iter().position(|b| b.backup == status.backup) {
            progresses.remove(index);
        }
        progresses.push(status.clone());
        drop(progresses);

        let backup = self
            .get_backup(&backup_id, &ConnectedUser::ServerAdmin)
            .await?;
        if let Some(backup) = backup {
            let backup_with_status = BackupWithStatus {
                backup,
                status: Some(status),
            };
            let message = BackupMessage {
                action: crate::domain::ElementAction::Updated,
                backup: backup_with_status,
            };
            self.send_backup_status(message);
        }
        Ok(())
    }

    /// Atomically claims a backup so manual and scheduled starts cannot race.
    pub async fn try_start_backup(&self, backup: &Backup) -> bool {
        let status = BackupProcessStatus::new_from_backup(backup, 0, 0, 0, 0);
        let mut progresses = self.backup_processes.write().await;
        if progresses.iter().any(|process| {
            process.backup == backup.id && process.status == BackupStatus::InProgress
        }) {
            return false;
        }
        progresses.retain(|process| process.backup != backup.id);
        progresses.push(status.clone());
        drop(progresses);

        self.send_backup_status(BackupMessage {
            action: crate::domain::ElementAction::Updated,
            backup: BackupWithStatus {
                backup: backup.clone(),
                status: Some(status),
            },
        });
        true
    }
    pub async fn to_backups_with_status(&self, backups: Vec<Backup>) -> Vec<BackupWithStatus> {
        let mut backups_with_status = vec![];
        for backup in backups {
            let backup_id = backup.id.to_owned();
            let backup_with_status = BackupWithStatus {
                backup: backup,
                status: self
                    .backup_processes
                    .read()
                    .await
                    .iter()
                    .find(|b| b.backup == backup_id)
                    .cloned(),
            };
            backups_with_status.push(backup_with_status);
        }
        backups_with_status
    }

    pub async fn to_backup_with_status(&self, backup: Backup) -> BackupWithStatus {
        let backup_id = backup.id.to_owned();
        let backup_with_status = BackupWithStatus {
            backup: backup,
            status: self
                .backup_processes
                .read()
                .await
                .iter()
                .find(|b| b.backup == backup_id)
                .cloned(),
        };
        backup_with_status
    }

    pub async fn get_backups(&self, requesting_user: &ConnectedUser) -> Result<Vec<Backup>> {
        requesting_user.check_role(&UserRole::Admin)?;
        let backups = self.store.get_backups().await?;
        Ok(backups)
    }
    pub async fn get_backups_with_status(
        &self,
        requesting_user: &ConnectedUser,
    ) -> Result<Vec<BackupWithStatus>> {
        requesting_user.check_role(&UserRole::Admin)?;
        let backups: Vec<Backup> = self.get_backups(requesting_user).await?;
        let backups_with_status = self.to_backups_with_status(backups).await;
        Ok(backups_with_status)
    }

    pub async fn get_backup(
        &self,
        backup_id: &str,
        requesting_user: &ConnectedUser,
    ) -> Result<Option<Backup>> {
        requesting_user.check_role(&UserRole::Admin)?;
        let credential = self.store.get_backup(&backup_id).await?;
        Ok(credential)
    }
    pub async fn get_backup_with_status(
        &self,
        backup_id: &str,
        requesting_user: &ConnectedUser,
    ) -> Result<Option<BackupWithStatus>> {
        requesting_user.check_role(&UserRole::Admin)?;
        let backup = if let Some(backup) = self.get_backup(backup_id, requesting_user).await? {
            Some(self.to_backup_with_status(backup).await)
        } else {
            None
        };

        Ok(backup)
    }

    pub async fn get_backup_files_infos(
        &self,
        backup_id: &str,
        requesting_user: &ConnectedUser,
    ) -> Result<BackupInfos> {
        requesting_user.check_role(&UserRole::Admin)?;
        let infos = self.store.get_backup_files_infos(backup_id).await?;
        Ok(infos)
    }

    pub async fn update_backup(
        &self,
        backup_id: &str,
        mut update: BackupForUpdate,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Backup> {
        requesting_user.check_role(&UserRole::Admin)?;
        let schedule_changed = update.schedule.is_some();
        if let Some(schedule) = update.schedule.as_ref() {
            Self::validate_backup_schedule(schedule.as_deref())?;
        }
        if update.encrypt || update.password.is_some() {
            let mut backup = (self.store.get_backup(backup_id).await?)
                .ok_or_else(|| RsError::BackupProcessNotFound(backup_id.to_string()))?;
            update.password = chosen_password(
                update.password,
                backup.password.as_deref(),
                update.encrypt,
                backup.library.is_some(),
            )?;
            if update.password.is_some() {
                // First: a password no key can be made with is refused.
                backup.password = update.password.clone();
                self.backup_key(&backup).await?;
            }
        }
        self.store.update_backup(backup_id, update).await?;
        let backup =
            self.store
                .get_backup(backup_id)
                .await?
                .ok_or(SourcesError::UnableToFindBackup(
                    backup_id.to_string(),
                    "update_backup".to_string(),
                ))?;

        if schedule_changed {
            self.sync_backup_schedule(&backup).await?;
        }

        let backup_with_status = BackupWithStatus {
            backup: backup.clone(),
            status: None,
        };
        let message = BackupMessage {
            action: crate::domain::ElementAction::Updated,
            backup: backup_with_status,
        };
        self.send_backup_status(message);
        Ok(backup)
    }

    pub async fn add_backup(
        &self,
        backup: BackupForAdd,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Backup> {
        requesting_user.check_role(&UserRole::Admin)?;
        Self::validate_backup_schedule(backup.schedule.as_deref())?;
        let password = chosen_password(
            backup.password,
            None,
            backup.encrypt,
            backup.library.is_some(),
        )?;
        let backup = Backup {
            id: nanoid!(),
            name: backup.name,
            source: backup.source,
            credentials: backup.credentials,
            library: backup.library,
            path: backup.path,
            schedule: backup.schedule,
            filter: backup.filter,
            last: backup.last,
            password,
            size: 0,
            plugin: backup.plugin,
            max_versions: backup.max_versions.max(1),
            max_database_versions: backup.max_database_versions.max(1),
        };
        // First: a password no key can be made with is refused.
        self.backup_key(&backup).await?;
        self.store.add_backup(backup.clone()).await?;
        self.sync_backup_schedule(&backup).await?;
        Ok(backup)
    }

    pub async fn remove_backup(
        &self,
        backup_id: &str,
        requesting_user: &ConnectedUser,
    ) -> Result<Backup> {
        requesting_user.check_role(&UserRole::Admin)?;
        let credential =
            self.store
                .get_backup(&backup_id)
                .await?
                .ok_or(SourcesError::UnableToFindBackup(
                    backup_id.to_string(),
                    "remove_backup".to_string(),
                ))?;

        self.store.remove_backup(backup_id.to_string()).await?;
        self.scheduler
            .remove_recurring(
                RsTaskType::Backup,
                &BackupTask {
                    specific_backup: Some(backup_id.to_string()),
                },
            )
            .await
            .map_err(|error| Error::Other(error.to_string()))?;
        Ok(credential)
    }

    /// Get all backup files for a backup
    ///
    /// UNPROTECTED INTERNAL USE ONLY
    pub async fn get_backup_backup_files(&self, backup_id: &str) -> Result<Vec<BackupFile>> {
        let backup_files = self.store.get_backup_backup_files(&backup_id).await?;
        Ok(backup_files)
    }

    /// Get the latest successful backup timestamp for each media in a library backup.
    ///
    /// UNPROTECTED INTERNAL USE ONLY
    pub async fn get_backup_media_states(
        &self,
        backup_id: &str,
        library_id: &str,
    ) -> Result<Vec<BackupMediaState>> {
        self.store
            .get_backup_media_states(backup_id, library_id)
            .await
    }

    /// Get all the backup files for a library, whatever the backup
    pub async fn get_library_backup_files(
        &self,
        library_id: &str,
        requesting_user: &ConnectedUser,
    ) -> Result<Vec<BackupFile>> {
        requesting_user.check_library_role(&library_id, LibraryRole::Admin)?;
        let backup_files = self.store.get_library_backup_files(&library_id).await?;
        Ok(backup_files)
    }

    /// For a specific media id get all the files for a specific backup
    ///
    /// UNPROTECTED INTERNAL USE ONLY
    pub async fn get_backup_media_backup_files(
        &self,
        backup_id: &str,
        media_id: &str,
        requesting_user: &ConnectedUser,
    ) -> Result<Vec<BackupFile>> {
        let backup_files = self
            .store
            .get_backup_media_backup_files(&backup_id, &media_id)
            .await?;
        Ok(backup_files)
    }

    /// For a specific media id get all the files for a specific library whatever the backup
    pub async fn get_library_media_backup_files(
        &self,
        library_id: &str,
        media_id: &str,
        requesting_user: &ConnectedUser,
    ) -> Result<Vec<BackupFile>> {
        requesting_user.check_library_role(&library_id, LibraryRole::Admin)?;
        let backup_files = self
            .store
            .get_library_media_backup_files(&library_id, &media_id)
            .await?;
        Ok(backup_files)
    }

    /// Check if a media with the same hash already exist for this backup
    ///
    /// UNPROTECTED INTERNAL USE ONLY
    pub async fn check_backup_existing_media(
        &self,
        backup_id: &str,
        media_id: &str,
        source_hash: &str,
    ) -> Result<bool> {
        let backup_files = self
            .store
            .get_backup_media_backup_files(&backup_id, &media_id)
            .await?;

        Ok(backup_files
            .into_iter()
            .any(|b| backup_source_matches(&b.sourcehash, source_hash)))
    }

    /// Get a specific backup file from ID
    ///
    /// UNPROTECTED INTERNAL USE ONLY
    pub async fn get_backup_file(&self, backup_file_id: &str) -> RsResult<BackupFile> {
        let backup = self
            .store
            .get_backup_file(backup_file_id)
            .await?
            .ok_or(RsError::BackupFileNotFound(backup_file_id.to_owned()))?;

        Ok(backup)
    }

    /// Get the SourceRead for a backup file
    ///
    /// If no `backup_file_id` is provided, the last backup will be fetched
    pub async fn get_backup_media(
        &self,
        library_id: &str,
        media_id: &str,
        backup_file_id: Option<&str>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<SourceRead> {
        requesting_user.check_library_role(&library_id, LibraryRole::Admin)?;

        let backup_file = if let Some(backup_file_id) = backup_file_id {
            self.get_backup_file(backup_file_id).await?
        } else {
            let backup_files = self
                .get_library_media_backup_files(library_id, media_id, requesting_user)
                .await?;
            backup_files
                .first()
                .ok_or(RsError::BackupNotFound(
                    library_id.to_string(),
                    media_id.to_string(),
                ))
                .cloned()?
        };

        self.open_backup_file(backup_file, requesting_user).await
    }

    /// A file of a backup, decrypted when it is encrypted. The file says how: the password of
    /// its backup may have been set or changed since.
    async fn open_backup_file(
        &self,
        backup_file: BackupFile,
        requesting_user: &ConnectedUser,
    ) -> RsResult<SourceRead> {
        let backup_info = self
            .get_backup(&backup_file.backup, requesting_user)
            .await?
            .ok_or(RsError::BackupProcessNotFound(
                backup_file.backup.to_string(),
            ))?;

        let source = self
            .plugin_manager
            .provider_for_backup(backup_info.clone(), self.clone())
            .await?;
        let source_read = source.get_file(&backup_file.path, None).await?;
        if backup_file.key.is_none() && backup_file.iv.is_none() {
            return Ok(source_read);
        }

        let stored = source_read
            .into_reader(
                backup_file.library.as_deref(),
                None,
                None,
                Some((self.clone(), requesting_user)),
                None,
            )
            .await?
            .stream;
        let stream = match &backup_file.key {
            Some(key) => {
                let key = self.backup_key_named(&backup_info.id, key).await?;
                read_backup_object(stored, &backup_file.id, &key).await?.1
            }
            None => {
                let key = derive_key(backup_info.password.unwrap_or_default());
                decrypted_backup(stored, &key)?
            }
        };
        // A library to restore has no medias yet.
        let media = match &backup_file.library {
            Some(library_id) if self.store.get_library_store_optional(library_id).is_some() => {
                self.get_media(library_id, backup_file.file.clone(), requesting_user)
                    .await?
            }
            _ => None,
        };
        Ok(SourceRead::Stream(FileStreamResult {
            stream,
            // Not the media's: the backup holds the file as it was stored that day.
            size: None,
            accept_range: false,
            range: None,
            mime: media.as_ref().map(|m| m.item.mimetype.to_owned()),
            name: media.as_ref().map(|m| m.item.name.to_owned()),
            cleanup: None,
        }))
    }

    pub async fn check_role_for_backup_id(
        &self,
        backup_file_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        let backup_file = self.get_backup_file(backup_file_id).await?;
        ModelController::check_role_for_backup(&backup_file, requesting_user)
    }

    pub fn check_role_for_backup(
        backup_file: &BackupFile,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        if let Some(library_id) = &backup_file.library {
            requesting_user.check_library_role(&library_id, LibraryRole::Admin)?;
            Ok(())
        } else {
            requesting_user.check_role(&UserRole::Admin)?;
            Ok(())
        }
    }

    /// Get the SourceRead for a backup file
    pub async fn get_backup_file_reader(
        &self,
        backup_file_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<SourceRead> {
        let backup_file = self.get_backup_file(backup_file_id).await?;

        ModelController::check_role_for_backup(&backup_file, requesting_user)?;

        self.open_backup_file(backup_file, requesting_user).await
    }

    pub async fn add_backup_file(
        &self,
        backup: BackupFile,
        requesting_user: &ConnectedUser,
    ) -> Result<BackupFile> {
        requesting_user.check_role(&UserRole::Admin)?;

        self.store.add_backup_file(backup.clone()).await?;
        Ok(backup)
    }

    /// A backup as it is now: a run may last days, and an admin change it meanwhile.
    ///
    /// UNPROTECTED INTERNAL USAGE ONLY
    pub async fn current_backup(&self, backup_id: &str) -> RsResult<Backup> {
        (self.store.get_backup(backup_id).await?)
            .ok_or_else(|| RsError::BackupProcessNotFound(backup_id.to_string()))
    }

    /// Sends a file to a backup, encrypted when the backup has a password. `media` is the one
    /// it is the file of: without it, it is a database or a configuration.
    ///
    /// UNPROTECTED INTERNAL USAGE ONLY
    pub async fn upload_backup(
        &self,
        backup_info: Backup,
        source_read: SourceRead,
        file_id: String,
        sourcehash: String,
        modified: i64,
        media: Option<Media>,
        id: Option<String>,
    ) -> RsResult<BackupFile> {
        let id = id.unwrap_or(nanoid!());

        let key = self.backup_key(&backup_info).await?;
        let added = now().timestamp_millis();

        let initial_message = BackupFileProgress::new(
            file_id.clone(),
            backup_info.id.clone(),
            backup_info.library.clone(),
            source_read.filename(),
            source_read.size(),
            id.to_string(),
            BackupStatus::InProgress,
            0,
            None,
        );
        self.send_backup_file_status(initial_message.clone());
        let tx_progress = self.create_backup_progress_sender(initial_message.clone());

        let provider = self
            .plugin_manager
            .provider_for_backup(backup_info.clone(), self.clone())
            .await?;

        let source_size = source_read.size();
        let source_mime = source_read.mimetype();
        let source_name = source_read.filename();
        let mut reader = source_read
            .into_reader(
                backup_info.library.as_deref(),
                None,
                None,
                Some((self.clone(), &ConnectedUser::ServerAdmin)),
                None,
            )
            .await?;

        // What the storage answers, when it says it, over what the library knew.
        let source_size = reader.size.or(source_size);
        let mut reader = ProgressReader::new(
            reader.stream,
            RsProgress {
                media: None,
                id: id.clone(),
                total: source_size,
                current: Some(0),
                kind: RsProgressType::Transfert,
                filename: source_name.clone(),
            },
            tx_progress.clone(),
        );

        // A file that isn't whole is removed from the storage.
        let (mut file, sent_size) = if let Some(key) = &key {
            let infos = BackupFileInfos {
                kind: match (&media, file_id.as_str(), &backup_info.library) {
                    (Some(_), ..) => BackupFileKind::Media,
                    (None, _, Some(_)) => BackupFileKind::Library,
                    (None, "config", None) => BackupFileKind::Config,
                    (None, _, None) => BackupFileKind::Database,
                },
                backup: backup_info.id.clone(),
                library: backup_info.library.clone(),
                file: file_id.clone(),
                sourcehash: sourcehash.clone(),
                modified,
                added,
                size: source_size,
                media,
            };
            let object = BackupObject::new(&id, key, &infos)?;
            let stored_size = (source_size.map(|size| object.stored_size(size))).transpose()?;
            let (path, writer) = provider
                .writer(&id, stored_size, Some(DEFAULT_MIME.to_string()))
                .await?;
            let file = UnsavedFile::pending(provider, path);
            let mut writer = object.writer(writer).await?;
            let sent_size = copy(&mut reader, &mut writer).await?;
            // Shut down, not only flushed: a plugin's upload sends only a finished file.
            writer.shutdown().await?;
            (file, sent_size)
        } else {
            let name = media.map_or_else(|| file_id.clone(), |media| media.name);
            let (path, mut writer) = provider
                .writer(&name, source_size, source_mime.clone())
                .await?;
            let file = UnsavedFile::pending(provider, path);
            let sent_size = copy(&mut reader, &mut writer).await?;
            writer.shutdown().await?;
            (file, sent_size)
        };
        drop(reader);
        let path = file.source().await?;
        let mut infos = MediaForUpdate::default();
        if key.is_some() {
            file.fill_infos(&path, &mut infos).await?;
            drop(file.saved());
        } else {
            // First kept: named after its media, it may have taken the place of its former file.
            file.saved().fill_infos(&path, &mut infos).await?;
        }

        let mut message = initial_message.clone();
        message.status = BackupStatus::Done;
        message.progress = infos.size.unwrap_or(0);
        message.size = infos.size;
        self.send_backup_file_status(message);
        Ok(BackupFile {
            id,
            backup: backup_info.id,
            library: backup_info.library,
            file: file_id,
            path,
            hash: infos.md5.unwrap_or_default(),
            sourcehash,
            size: sent_size,
            modified,
            added,
            iv: None,
            key: key.as_ref().map(backup_key_id),
            thumb_size: None,
            info_size: None,
            error: None,
        })
    }

    pub async fn upload_backup_media(
        &self,
        backup_id: &str,
        library_id: &str,
        media_id: &str,
        id: Option<String>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<BackupFile> {
        let id = id.unwrap_or(nanoid!());
        let media_info = self
            .get_media(&library_id, media_id.to_string(), requesting_user)
            .await?
            .ok_or(SourcesError::UnableToFindMedia(
                library_id.to_string(),
                media_id.to_string(),
                "upload_backup_media".to_string(),
            ))?
            .item;
        let mut source_read = self
            .library_file(
                &library_id,
                media_id,
                None,
                MediaFileQuery {
                    raw: true,
                    ..Default::default()
                },
                requesting_user,
            )
            .await?;

        let source_hash = backup_media_version_key(media_info.md5.clone(), &id);
        let backup_file = self
            .upload_backup(
                self.current_backup(backup_id).await?,
                source_read,
                media_id.to_string(),
                source_hash,
                media_info.max_date(),
                Some(media_info),
                Some(id),
            )
            .await?;

        Ok(backup_file)
    }

    pub async fn upload_backup_path(
        &self,
        backup_id: &str,
        file_id: &str,
        path: PathBuf,
        name: String,
        library: Option<ServerLibrary>,
    ) -> RsResult<BackupFile> {
        // The settings of the library and its key come before its database, to restore it.
        let settings = match library {
            Some(library) => {
                let settings = serde_json::to_vec(&ServerLibraryForAdd {
                    name: library.name,
                    source: library.source,
                    root: library.root,
                    settings: library.settings,
                    kind: library.kind,
                    crypt: library.crypt,
                    credentials: library.credentials,
                    plugin: library.plugin,
                    password: library.password,
                    keyring: library.keyring,
                })?;
                let mut start = (settings.len() as i32).to_le_bytes().to_vec();
                start.extend_from_slice(&settings);
                start
            }
            None => Vec::new(),
        };
        // A change of either makes a new backup: a former key doesn't open the files.
        let sourcehash = {
            let mut file = File::open(&path).await?;
            let mut hasher = Sha256::new();
            hasher.update(&settings);
            let mut buf = vec![0u8; 1024 * 1024];
            loop {
                let n = tokio::io::AsyncReadExt::read(&mut file, &mut buf).await?;
                if n == 0 {
                    break;
                }
                hasher.update(&buf[..n]);
            }
            format!("{:x}", hasher.finalize())
        };
        let id = nanoid!();
        let backup_info = self.current_backup(backup_id).await?;
        let key = self.backup_key(&backup_info).await?;
        let key = key.as_ref().map(backup_key_id);
        let existing_db_bakcups = self
            .get_backup_media_backup_files(&backup_info.id, file_id, &ConnectedUser::ServerAdmin)
            .await?;

        // The same file of the first version, or with another key, is sent again.
        let exist = existing_db_bakcups
            .into_iter()
            .next()
            .filter(|b| backup_source_matches(&b.sourcehash, &sourcehash) && b.key == key);

        if let Some(exist) = exist {
            log_info(
                crate::tools::log::LogServiceType::Scheduler,
                format!("Backup {} identical already uploaded. Ignoring", file_id),
            );
            Ok(exist)
        } else {
            let mut reader = settings;
            reader.extend_from_slice(&fs::read(path).await?);
            let file_size = reader.len() as u64;

            let async_reader: AsyncReadPinBox = Box::pin(Cursor::new(reader));

            let file_stream = FileStreamResult {
                stream: async_reader,
                size: Some(file_size),
                accept_range: false,
                range: None,
                mime: Some(DEFAULT_MIME.to_string()),
                name: Some(name),
                cleanup: None,
            };
            let source_read = SourceRead::Stream(file_stream);
            let backup_file = self
                .upload_backup(
                    backup_info,
                    source_read,
                    file_id.to_string(),
                    backup_media_version_key(Some(sourcehash), &id),
                    now().timestamp_millis(),
                    None,
                    Some(id),
                )
                .await?;
            let backup_file = self
                .add_backup_file(backup_file, &ConnectedUser::ServerAdmin)
                .await?;
            Ok(backup_file)
        }
    }

    pub async fn remove_backup_file(
        &self,
        backup_file_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        let backup_file = self.get_backup_file(backup_file_id).await?;
        let backup_info = self
            .get_backup(&backup_file.backup, requesting_user)
            .await?
            .ok_or(RsError::BackupProcessNotFound(
                backup_file.backup.to_string(),
            ))?;
        ModelController::check_role_for_backup(&backup_file, requesting_user)?;

        let source = self
            .plugin_manager
            .provider_for_backup(backup_info.clone(), self.clone())
            .await?;

        match source.remove(&backup_file.path).await {
            Ok(()) => {}
            // Already gone from the storage: only the entry is left to remove.
            Err(error) if is_missing_file_error(&error) => log_info(
                crate::tools::log::LogServiceType::Scheduler,
                format!(
                    "Backup file {} of {} was already missing from storage: {}",
                    backup_file.id, backup_file.file, error
                ),
            ),
            Err(error) => return Err(error),
        }
        self.store
            .remove_backup_file(backup_file.id.to_owned())
            .await?;
        Ok(())
    }

    pub async fn remove_backup_storage_file(&self, backup_id: &str, path: &str) -> RsResult<()> {
        let backup_info = self
            .get_backup(backup_id, &ConnectedUser::ServerAdmin)
            .await?
            .ok_or(RsError::BackupProcessNotFound(backup_id.to_string()))?;
        let source = self
            .plugin_manager
            .provider_for_backup(backup_info.clone(), self.clone())
            .await?;

        source.remove(path).await?;
        Ok(())
    }

    pub async fn remove_backup_files_for_media(
        &self,
        backup_id: &str,
        media_id: &str,
        older_than: Option<i64>,
        not_id: Option<String>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<usize> {
        let backup_files = self
            .get_backup_media_backup_files(backup_id, media_id, requesting_user)
            .await?;
        let mut total_deleted = 0usize;
        for backup_file in backup_files {
            if let Some(older_than) = older_than {
                if backup_file.added > older_than {
                    continue;
                }
            }
            if let Some(not_id) = not_id.as_ref() {
                if &backup_file.id == not_id {
                    continue;
                }
            }
            let r = self
                .remove_backup_file(&backup_file.id, requesting_user)
                .await;
            match r {
                Ok(_) => total_deleted += 1,
                Err(error) => log_error(
                    crate::tools::log::LogServiceType::Scheduler,
                    format!(
                        "Could not delete backup {} of file {}: {}",
                        backup_file.id, backup_file.file, error
                    ),
                ),
            }
        }
        Ok(total_deleted)
    }

    /// Keep only the newest configured number of distinct content versions for each file.
    ///
    /// A version that can't be removed is logged and kept for the next run; it never fails
    /// the backup.
    ///
    /// UNPROTECTED INTERNAL USAGE ONLY
    pub async fn prune_backup_versions(&self, backup: &Backup) -> RsResult<usize> {
        let backup_files = self.get_backup_backup_files(&backup.id).await?;
        self.prune_versions(backup, &backup_files).await
    }

    /// [`Self::prune_backup_versions`] for one file, just sent: a backup sent again whole
    /// doesn't take twice its place in the storage.
    ///
    /// UNPROTECTED INTERNAL USAGE ONLY
    pub async fn prune_backup_file_versions(&self, backup: &Backup, file: &str) -> RsResult<usize> {
        let backup_files = self
            .store
            .get_backup_media_backup_files(&backup.id, file)
            .await?;
        self.prune_versions(backup, &backup_files).await
    }

    async fn prune_versions(
        &self,
        backup: &Backup,
        backup_files: &[BackupFile],
    ) -> RsResult<usize> {
        let obsolete = obsolete_backup_versions(
            backup_files,
            backup.max_versions.max(1),
            backup.max_database_versions.max(1),
        );
        let removed_ids: HashSet<&str> = obsolete.iter().map(|file| file.id.as_str()).collect();
        let kept_paths: HashSet<&str> = backup_files
            .iter()
            .filter(|file| !removed_ids.contains(file.id.as_str()))
            .map(|file| file.path.as_str())
            .collect();
        let mut removed = 0;
        for backup_file in &obsolete {
            // A storage may have written the new file in the place of the former one.
            let result = if kept_paths.contains(backup_file.path.as_str()) {
                (self.store.remove_backup_file(backup_file.id.clone()).await).map_err(RsError::from)
            } else {
                self.remove_backup_file(&backup_file.id, &ConnectedUser::ServerAdmin)
                    .await
            };
            match result {
                Ok(()) => removed += 1,
                Err(error) => log_error(
                    crate::tools::log::LogServiceType::Scheduler,
                    format!(
                        "Could not remove obsolete backup {} of file {}: {}",
                        backup_file.id, backup_file.file, error
                    ),
                ),
            }
        }
        Ok(removed)
    }

    pub fn create_backup_progress_sender(
        &self,
        template: BackupFileProgress,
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
                if progress.current == progress.total
                    || last_send == 0
                    || current < last_send
                    || current - last_send > 1000000
                    || Some(&progress.kind) != last_type.as_ref()
                {
                    last_type = Some(progress.kind.clone());
                    last_send = current;
                    let mut message = template.clone();
                    message.status = BackupStatus::InProgress;
                    message.progress = progress.current.unwrap_or_default();
                    mc_progress.send_backup_file_status(message);
                }
            }
        });
        tx_progress
    }

    pub async fn add_backup_error(
        &self,
        error: BackupError,
        requesting_user: &ConnectedUser,
    ) -> Result<()> {
        requesting_user.check_role(&UserRole::Admin)?;

        self.store.add_backup_error(error).await?;
        Ok(())
    }
}

fn backup_content_version(file: &BackupFile) -> String {
    match backup_content_hash(file) {
        Some(hash) => hash.to_string(),
        None => format!("missing:{}", file.id),
    }
}

/// The hash of the content a file of a backup has, when it is known.
pub(super) fn backup_content_hash(file: &BackupFile) -> Option<&str> {
    let sourcehash = file.sourcehash.as_str();
    if sourcehash.is_empty() || sourcehash == "none" || sourcehash.starts_with("version:missing:") {
        return None;
    }
    let version = sourcehash.strip_prefix("version:");
    let hash = version.and_then(|version| version.rsplit_once(':'));
    Some(hash.map_or(sourcehash, |(hash, _)| hash))
}

fn obsolete_backup_versions(
    files: &[BackupFile],
    max_versions: u32,
    max_database_versions: u32,
) -> Vec<BackupFile> {
    use std::collections::HashMap;

    let mut files = files.iter().collect::<Vec<_>>();
    files.sort_by_key(|file| std::cmp::Reverse(file.added));

    let mut retained = HashMap::<(Option<&str>, &str), HashSet<String>>::new();
    files
        .into_iter()
        .filter_map(|file| {
            let versions = retained
                .entry((file.library.as_deref(), file.file.as_str()))
                .or_default();
            let version = backup_content_version(file);
            let limit = if matches!(file.file.as_str(), "db" | "config") {
                max_database_versions
            } else {
                max_versions
            };
            if versions.contains(&version) || versions.len() >= limit.max(1) as usize {
                Some(file.clone())
            } else {
                versions.insert(version);
                None
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::encryption::{AesTokioEncryptStream, random_iv};

    fn backup_stream(data: Vec<u8>, known_size: bool) -> FileStreamResult<AsyncReadPinBox> {
        FileStreamResult {
            size: known_size.then_some(data.len() as u64),
            stream: Box::pin(Cursor::new(data)),
            accept_range: false,
            range: None,
            mime: None,
            name: None,
            cleanup: None,
        }
    }

    /// The package restores a library with its key: a new key makes a new package, though
    /// its database is the same.
    #[tokio::test]
    async fn a_library_with_a_new_key_is_backed_up_again() {
        let folder = tempfile::tempdir().unwrap();
        let mc = ModelController::for_tests("library").await;
        let backup = Backup {
            id: "backup".into(),
            source: "PathProvider".into(),
            library: Some("library".into()),
            path: folder.path().join("backup").to_string_lossy().to_string(),
            ..serde_json::from_value(serde_json::json!({
                "id": "", "name": "", "source": "", "path": "", "size": 0,
                "maxVersions": 2, "maxDatabaseVersions": 2
            }))
            .unwrap()
        };
        let library = ServerLibrary {
            id: "library".into(),
            root: Some("root".into()),
            ..Default::default()
        };
        mc.store.add_library(library).await.unwrap();
        mc.store.add_backup(backup.clone()).await.unwrap();
        let database = folder.path().join("database");
        fs::write(&database, b"the same database").await.unwrap();
        let send = async |password: &str| {
            let library = ServerLibrary {
                id: "library".into(),
                password: Some(password.into()),
                ..Default::default()
            };
            mc.upload_backup_path(
                &backup.id,
                "db",
                database.clone(),
                "db".to_string(),
                Some(library),
            )
            .await
            .unwrap()
            .id
        };
        let first = send("a key").await;
        assert_eq!(send("a key").await, first);
        assert_ne!(send("another key").await, first);
    }

    async fn encrypted_backup(plain: &[u8], key: &[u8; 32]) -> Vec<u8> {
        let iv = random_iv().unwrap();
        let mut writer =
            AesTokioEncryptStream::new(Vec::new(), key, &iv, None, None, None).unwrap();
        writer.write_encrypted(plain).await.unwrap();
        writer.finish().await.unwrap()
    }

    async fn read_backup(encrypted: Vec<u8>, key: &[u8; 32]) -> std::io::Result<Vec<u8>> {
        let mut plain = Vec::new();
        decrypted_backup(Box::pin(Cursor::new(encrypted)), key)
            .unwrap()
            .read_to_end(&mut plain)
            .await?;
        Ok(plain)
    }

    #[tokio::test]
    async fn an_encrypted_backup_is_read_back() {
        let (key, plain) = ([1u8; 32], b"saved".repeat(100_000));
        let encrypted = encrypted_backup(&plain, &key).await;
        assert_eq!(read_backup(encrypted, &key).await.unwrap(), plain);
    }

    /// Never the start of the file as if it were all of it.
    #[tokio::test]
    async fn a_backup_cut_short_ends_with_an_error() {
        let key = [1u8; 32];
        let mut encrypted = encrypted_backup(&b"saved".repeat(100_000), &key).await;
        encrypted.truncate(encrypted.len() - 7);
        assert!(read_backup(encrypted, &key).await.is_err());
    }

    #[tokio::test]
    async fn a_storage_failing_midway_ends_with_an_error() {
        struct Failing(bool);
        impl AsyncRead for Failing {
            fn poll_read(
                mut self: Pin<&mut Self>,
                _: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                if std::mem::replace(&mut self.0, true) {
                    return Poll::Ready(Err(std::io::Error::other("storage gone")));
                }
                buf.put_slice(&[0; 1024]);
                Poll::Ready(Ok(()))
            }
        }
        let mut read = decrypted_backup(Box::pin(Failing(false)), &[1; 32]).unwrap();
        let error = read.read_to_end(&mut Vec::new()).await.unwrap_err();
        assert!(error.to_string().contains("storage gone"));
    }

    /// A download given up frees the storage at once, even one that answers nothing.
    #[tokio::test]
    async fn a_dropped_backup_read_stops_reading_the_storage() {
        struct Stalled(#[allow(dead_code)] oneshot::Sender<()>);
        impl AsyncRead for Stalled {
            fn poll_read(
                self: Pin<&mut Self>,
                _: &mut Context<'_>,
                _: &mut ReadBuf<'_>,
            ) -> Poll<std::io::Result<()>> {
                Poll::Pending
            }
        }
        let (held, released) = oneshot::channel();
        let read = decrypted_backup(Box::pin(Stalled(held)), &[1; 32]).unwrap();
        drop(read);
        // The sender is dropped with the storage's reader.
        tokio::time::timeout(std::time::Duration::from_secs(5), released)
            .await
            .expect("still reading")
            .unwrap_err();
    }

    #[tokio::test]
    async fn sqlite_download_extracts_a_valid_database() {
        let database = tempfile::NamedTempFile::new().unwrap();
        let connection = rusqlite::Connection::open(database.path()).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE example(value TEXT); INSERT INTO example VALUES ('saved');",
            )
            .unwrap();
        drop(connection);
        let sqlite = fs::read(database.path()).await.unwrap();
        let metadata = br#"{"name":"Library"}"#;
        for library in [false, true] {
            for known_size in [false, true] {
                let mut data = Vec::new();
                if library {
                    data.extend_from_slice(&(metadata.len() as i32).to_le_bytes());
                    data.extend_from_slice(metadata);
                }
                data.extend_from_slice(&sqlite);
                let mut reader = sqlite_backup_reader(backup_stream(data, known_size), library)
                    .await
                    .unwrap();
                assert_eq!(reader.size, known_size.then_some(sqlite.len() as u64));
                assert_eq!(reader.name.as_deref(), Some("database.sqlite"));
                assert_eq!(reader.mime.as_deref(), Some("application/vnd.sqlite3"));
                let mut output = Vec::new();
                reader.stream.read_to_end(&mut output).await.unwrap();
                assert_eq!(output, sqlite);
            }
        }
    }

    #[tokio::test]
    async fn sqlite_download_rejects_malformed_backups() {
        for data in [
            vec![],
            (-1_i32).to_le_bytes().to_vec(),
            100_i32.to_le_bytes().to_vec(),
            [0_i32.to_le_bytes().as_slice(), b"not a sqlite db!"].concat(),
        ] {
            for known_size in [false, true] {
                assert!(
                    sqlite_backup_reader(backup_stream(data.clone(), known_size), true)
                        .await
                        .is_err()
                );
            }
        }
        assert!(
            sqlite_backup_reader(backup_stream(vec![0; 16], true), false)
                .await
                .is_err()
        );
    }

    #[test]
    fn media_backup_versions_get_unique_keys_even_for_the_same_content() {
        let first = backup_media_version_key(Some("hash".to_string()), "first-id");
        let second = backup_media_version_key(Some("hash".to_string()), "second-id");
        assert_ne!(first, second);
        assert!(first.contains("hash"));
        assert_eq!(
            backup_media_version_key(None, "first-id"),
            "version:missing:first-id"
        );
        assert_ne!(
            backup_media_version_key(None, "first-id"),
            backup_media_version_key(None, "second-id")
        );
        assert!(backup_source_matches("hash", "hash"));
        assert!(backup_source_matches("version:hash:first-id", "hash"));
        assert!(!backup_source_matches("version:missing:first-id", "hash"));
    }

    #[test]
    fn new_backup_requests_default_max_versions_to_one() {
        let request: BackupForAdd = serde_json::from_value(serde_json::json!({
            "name": "Backup",
            "source": "local",
            "path": "/backup"
        }))
        .unwrap();
        assert_eq!(request.max_versions, 1);
        assert_eq!(request.max_database_versions, 3);
    }

    fn version(id: &str, file: &str, hash: &str, added: i64) -> BackupFile {
        BackupFile {
            backup: "backup".to_string(),
            library: Some("library".to_string()),
            file: file.to_string(),
            id: id.to_string(),
            path: id.to_string(),
            hash: String::new(),
            sourcehash: format!("version:{hash}:{id}"),
            size: 1,
            modified: added,
            added,
            iv: None,
            key: None,
            thumb_size: None,
            info_size: None,
            error: None,
        }
    }

    #[test]
    fn retention_keeps_latest_distinct_versions_per_file() {
        let files = vec![
            version("a-old", "a", "same", 10),
            version("a-duplicate", "a", "same", 20),
            version("a-new", "a", "new", 30),
            version("b-old", "b", "old", 10),
            version("b-new", "b", "new", 20),
        ];

        let obsolete = obsolete_backup_versions(&files, 1, 3)
            .into_iter()
            .map(|file| file.id)
            .collect::<std::collections::HashSet<_>>();

        assert_eq!(obsolete.len(), 3);
        assert!(obsolete.contains("a-old"));
        assert!(obsolete.contains("a-duplicate"));
        assert!(obsolete.contains("b-old"));
        assert!(!obsolete.contains("a-new"));
        assert!(!obsolete.contains("b-new"));
    }

    #[test]
    fn retention_counts_content_hashes_instead_of_backup_rows() {
        let files = vec![
            version("old", "media", "old", 10),
            version("same-old", "media", "new", 20),
            version("latest", "media", "new", 30),
        ];

        let obsolete = obsolete_backup_versions(&files, 2, 3);
        assert_eq!(obsolete.len(), 1);
        assert_eq!(obsolete[0].id, "same-old");
    }

    #[test]
    fn retention_uses_separate_database_snapshot_limit() {
        let files = vec![
            version("media-old", "media", "old", 10),
            version("media-new", "media", "new", 20),
            version("db-1", "db", "one", 10),
            version("db-2", "db", "two", 20),
            version("db-3", "db", "three", 30),
            version("db-4", "db", "four", 40),
            version("config-1", "config", "one", 10),
            version("config-2", "config", "two", 20),
            version("config-3", "config", "three", 30),
            version("config-4", "config", "four", 40),
        ];

        let obsolete = obsolete_backup_versions(&files, 1, 3)
            .into_iter()
            .map(|file| file.id)
            .collect::<std::collections::HashSet<_>>();

        assert_eq!(obsolete.len(), 3);
        assert!(obsolete.contains("media-old"));
        assert!(obsolete.contains("db-1"));
        assert!(obsolete.contains("config-1"));
    }

    #[test]
    fn retention_preserves_legacy_versions_without_hashes() {
        let mut empty_hash = version("empty", "media", "unused", 10);
        empty_hash.sourcehash = String::new();
        let mut none_hash = version("none", "media", "unused", 20);
        none_hash.sourcehash = "none".to_string();
        let missing_hash = version("missing", "media", "missing", 30);

        let obsolete = obsolete_backup_versions(&[empty_hash, none_hash, missing_hash], 3, 3);
        assert!(obsolete.is_empty());
    }

    #[test]
    fn retention_scopes_file_versions_by_library() {
        let old_library_db = version("old-library-db", "db", "old", 10);
        let mut new_library_db = version("new-library-db", "db", "new", 20);
        new_library_db.library = Some("new-library".to_string());

        let obsolete = obsolete_backup_versions(&[old_library_db, new_library_db], 1, 1);
        assert!(obsolete.is_empty());
    }
}
