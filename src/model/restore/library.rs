//! What a library to restore is known by: its backups, the list of their files, its settings
//! and its database.

use std::{
    collections::{HashMap, HashSet},
    path::{Path, PathBuf},
};

use futures::TryStreamExt;
use redseat_crypto::v2::BackupKey;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::{
    Found, FoundKeys, Result, failed, log_restore, open_stored, read_files, staging::Place,
};
use crate::{
    domain::{
        ElementAction,
        backup::{Backup, BackupFile, BackupFileInfos, RestoreFailure, RestorePhase},
        library::{LibraryLimits, LibraryRole, ServerLibrary},
    },
    error::{RsError, RsResult},
    model::{
        ModelController,
        backup_crypt::{FoundFile, backup_key_id},
        error::Error,
        libraries::ServerLibraryForAdd,
        library_crypt::FileKeys,
        users::ConnectedUser,
    },
    plugins::sources::{AsyncReadPinBox, is_missing_file_error},
    server::get_server_file_path_array,
    tools::scheduler::encryption_upgrade::{EncryptionUpgradeTask, UPGRADE_START_DELAY},
};

/// More than the settings of any library and its keyring.
const MAX_SETTINGS_SIZE: usize = 64 * 1024 * 1024;

/// The package of a library: its settings, its database left to read.
async fn read_package(stream: &mut AsyncReadPinBox) -> RsResult<ServerLibraryForAdd> {
    let size = usize::try_from(stream.read_i32_le().await?)
        .ok()
        .filter(|size| *size <= MAX_SETTINGS_SIZE)
        .ok_or_else(|| RsError::Error("The package of the library is damaged".to_string()))?;
    let mut settings = vec![0; size];
    stream.read_exact(&mut settings).await?;
    Ok(serde_json::from_slice(&settings)?)
}

fn no_package() -> RsError {
    failed(
        RestoreFailure::NothingFound,
        "The backup has no database of the library",
    )
}

/// A file found at `path`, as the list of a backup has it, and its key.
fn listed(path: String, file: FoundFile) -> (BackupKey, BackupFile) {
    let listed = BackupFile {
        backup: file.infos.backup,
        library: file.infos.library,
        file: file.infos.file,
        id: file.id,
        path,
        hash: String::new(),
        sourcehash: file.infos.sourcehash,
        size: file.infos.size.unwrap_or_default(),
        modified: file.infos.modified,
        added: file.infos.added,
        iv: None,
        key: Some(backup_key_id(&file.key)),
        thumb_size: None,
        info_size: None,
        error: None,
    };
    (file.key, listed)
}

async fn database_path(library_id: &str) -> Result<PathBuf> {
    (get_server_file_path_array(vec!["dbs", &format!("db-{library_id}.db")]).await)
        .map_err(|_| Error::CannotOpenDatabase)
}

impl ModelController {
    /// The backups of a library.
    async fn library_backups(&self, library_id: &str) -> Result<Vec<Backup>> {
        let mut backups = self.store.get_backups().await?;
        backups.retain(|backup| backup.library.as_deref() == Some(library_id));
        Ok(backups)
    }

    /// Adds the files of an encrypted backup the server doesn't know to its list, which is as
    /// old as the last backup of the server. Those it knows aren't read again: stopped, it
    /// goes on. The files of a backup in clear don't say what they are.
    async fn find_backup_files(&self, status: &Option<String>, backup: &Backup) -> RsResult<()> {
        let storage = (self.plugin_manager)
            .provider_for_backup(backup.clone(), self.clone())
            .await?;
        let mut paths = match storage.list().await {
            Ok(paths) => paths,
            // Lost too: another backup may have the library.
            Err(error) if is_missing_file_error(&error) => {
                log_restore(format!("the place of backup {} is gone", backup.id));
                return Ok(());
            }
            Err(error) => return Err(error),
        };
        let known: HashSet<String> = (self.store.get_backup_backup_files(&backup.id).await?)
            .into_iter()
            .map(|file| file.path)
            .collect();
        paths.retain(|path| !known.contains(path));
        let keys = FoundKeys::of(self, backup).await?;
        self.restore_phase(status, RestorePhase::Listing, paths.len());
        let mut files = std::pin::pin!(read_files(self, &*storage, &keys, &paths));
        while let Some(file) = files.try_next().await? {
            if self.restores.is_stopping(status) {
                return Ok(());
            }
            self.change_restore(status, |status| status.current += 1);
            let Some((path, Found::File(file))) = file else {
                continue;
            };
            if file.infos.backup != backup.id || file.infos.library != backup.library {
                continue;
            }
            self.keep_found_file(backup, listed(path, *file)).await?;
        }
        Ok(())
    }

    async fn keep_found_file(
        &self,
        backup: &Backup,
        (key, file): (BackupKey, BackupFile),
    ) -> RsResult<()> {
        if let Some(password) = &backup.password {
            self.keep_backup_key(&backup.id, password, &key).await?;
        }
        Ok(self.store.add_found_backup_file(file).await?)
    }

    /// Adds the library whose backup is at `place`, and its backup, to restore. Nothing is
    /// written before the files are all read and the library is known.
    pub(super) async fn add_found_library(
        &self,
        place: Backup,
        found: Place<'_>,
        first: &BackupFileInfos,
        user: &ConnectedUser,
    ) -> RsResult<()> {
        let library_id = first.library.clone().ok_or_else(|| {
            failed(
                RestoreFailure::NothingFound,
                "The backup doesn't say its library",
            )
        })?;
        if self.store.get_library(&library_id).await?.is_some() {
            return Err(failed(
                RestoreFailure::AlreadyThere,
                "The library of this backup is on this server",
            ));
        }
        let mut files = Vec::new();
        {
            let read = read_files(self, found.storage, found.keys, found.paths);
            let mut read = std::pin::pin!(read);
            while let Some(file) = read.try_next().await? {
                self.change_restore(&None, |status| status.current += 1);
                if let Some((path, Found::File(file))) = file
                    && file.infos.backup == first.backup
                    && file.infos.library == first.library
                {
                    files.push(listed(path, *file));
                }
            }
        }
        self.restore_phase(&None, RestorePhase::Database, 0);
        files.sort_by_key(|(_, file)| std::cmp::Reverse(file.added));
        let mut package = None;
        for (_, file) in files.iter().filter(|(_, file)| file.file == "db") {
            if let Some(stored) = open_stored(self, found.storage, &file.path).await?
                && let Found::File(mut file) = found.keys.read(stored).await?
            {
                package = Some(read_package(&mut file.plain).await?);
                break;
            }
        }
        let package = package.ok_or_else(no_package)?;

        // Its next run keeps as many versions as it had: how many isn't in the files.
        let mut versions: HashMap<&str, u32> = HashMap::new();
        for (_, file) in &files {
            *versions.entry(&file.file).or_default() += 1;
        }
        let databases = versions.remove("db").unwrap_or_default();
        let backup = Backup {
            id: first.backup.clone(),
            name: package.name.clone(),
            library: Some(library_id.clone()),
            max_versions: versions.into_values().fold(place.max_versions, u32::max),
            max_database_versions: databases.max(place.max_database_versions),
            ..place
        };

        // First: never a library whose database would be made empty.
        (self.store.set_library_restore(&library_id, 0, false)).await?;
        self.restores.wait(&library_id);
        let library = ServerLibrary {
            id: library_id.clone(),
            name: package.name,
            source: package.source,
            root: package.root,
            kind: package.kind,
            crypt: package.crypt,
            settings: package.settings,
            plugin: package.plugin,
            credentials: package.credentials,
            password: package.password,
            keyring: package.keyring,
            ..Default::default()
        };
        self.store.add_library(library.clone()).await?;
        if let Ok(user) = user.user_id() {
            let (id, limits) = (library_id.clone(), LibraryLimits::default());
            (self
                .store
                .add_library_rights(id, user, vec![LibraryRole::Admin], limits))
            .await?;
        }
        self.store.add_backup(backup.clone()).await?;
        // Those left by a server stopped here are found again with the library's restore.
        for file in files {
            self.keep_found_file(&backup, file).await?;
        }
        self.cache_update_library(library).await;
        self.tell_restored_library(&library_id, ElementAction::Added)
            .await
    }

    /// The first of these files that is still in its storage, as the library had it: the list
    /// of a backup may be older than its last run, which removed some.
    pub(super) async fn open_newest<'a>(
        &self,
        files: impl IntoIterator<Item = &'a BackupFile>,
    ) -> RsResult<Option<(&'a BackupFile, AsyncReadPinBox)>> {
        let user = &ConnectedUser::ServerAdmin;
        for file in files {
            let read = async {
                (self.get_backup_file_reader(&file.id, user).await?)
                    .into_reader(
                        file.library.as_deref(),
                        None,
                        None,
                        Some((self.clone(), user)),
                        None,
                    )
                    .await
            };
            match read.await {
                Ok(reader) => return Ok(Some((file, reader.stream))),
                Err(error) if is_missing_file_error(&error) => {}
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    /// The newest package of a library among the files of its backups.
    async fn open_package<'a>(
        &self,
        files: &'a [BackupFile],
    ) -> RsResult<(&'a BackupFile, AsyncReadPinBox)> {
        let mut packages: Vec<_> = files.iter().filter(|file| file.file == "db").collect();
        packages.sort_by_key(|file| std::cmp::Reverse(file.added));
        self.open_newest(packages).await?.ok_or_else(no_package)
    }

    /// Gives a library its database and the files that aren't there.
    pub(super) async fn restore_library_files(&self, library_id: &str) -> RsResult<RestorePhase> {
        let status = Some(library_id.to_string());
        let backups = self.library_backups(library_id).await?;
        for backup in &backups {
            self.find_backup_files(&status, backup).await?;
            if self.restores.is_stopping(&status) {
                return Ok(RestorePhase::Stopped);
            }
        }
        if self.store.get_library_store_optional(library_id).is_none() {
            self.restore_phase(&status, RestorePhase::Database, 0);
            self.restore_library_database(library_id, !backups.is_empty())
                .await?;
        }
        self.restore_media_files(library_id).await
    }

    /// The database of a library, from its newest package. One without any backup starts empty:
    /// it has nothing else to come.
    async fn restore_library_database(&self, library_id: &str, has_backup: bool) -> RsResult<()> {
        let path = database_path(library_id).await?;
        // Put there by a restore stopped right after.
        if has_backup && !path.exists() {
            let files = (self.store)
                .get_library_media_backup_files(library_id, "db")
                .await?;
            let (newest, mut stream) = self.open_package(&files).await?;
            let package = read_package(&mut stream).await?;
            let partial = path.with_extension("db.restoring");
            write_database(&mut stream, &partial).await?;
            // Before the database: it is what says that this was done.
            self.restore_library_keys(library_id, &package, newest.added)
                .await?;
            tokio::fs::rename(&partial, &path).await?;
        }
        self.store.add_library_to_store(library_id).await?;
        self.tell_restored_library(library_id, ElementAction::Updated)
            .await
    }

    /// The keys a library needs for the files it still has and for those of its backup. What
    /// else the server knows of it stays: an admin may have changed its folder to restore it.
    async fn restore_library_keys(
        &self,
        library_id: &str,
        package: &ServerLibraryForAdd,
        sent: i64,
    ) -> RsResult<()> {
        let _update_guard = self.library_update_lock.lock().await;
        let library = (self.store.get_library(library_id).await?)
            .ok_or_else(|| Error::LibraryNotFound(library_id.to_string()))?;
        let saved = self.store.library_restore_saved(library_id).await?;
        let newer = saved.is_some_and(|saved| sent > saved);
        let password = match newer {
            true => package.password.clone(),
            false => {
                FileKeys::of_restored(library.password.as_deref(), package.password.as_deref())?
            }
        };
        (self.store.set_library_password(library_id, password)).await?;
        if let Some(keyring) = &package.keyring {
            if newer || library.keyring.is_none() {
                (self.store.set_library_keyring(library_id, keyring.clone())).await?;
            }
        }
        if let Some(library) = self.store.get_library(library_id).await? {
            self.cache_update_library(library).await;
        }
        Ok(())
    }

    /// Converts the files of a library restored while its protection changed, or from a backup
    /// made before: not done while files were to come back.
    pub(super) async fn convert_restored_library(&self, library_id: &str) -> RsResult<()> {
        let secret = (self.store.get_library(library_id).await?).and_then(|l| l.password);
        let unfinished = match secret.as_deref() {
            Some(secret) => FileKeys::parse(secret)?.unfinished(),
            None => false,
        };
        if unfinished {
            EncryptionUpgradeTask::schedule(self, Some(library_id), UPGRADE_START_DELAY).await?;
        }
        Ok(())
    }
}

/// Writes a database, and checks it: the one of a library is never a part of it.
async fn write_database(stream: &mut AsyncReadPinBox, path: &Path) -> RsResult<()> {
    let mut file = tokio::fs::File::create(path).await?;
    tokio::io::copy(stream, &mut file).await?;
    file.shutdown().await?;
    file.sync_all().await?;
    drop(file);
    let path = path.to_path_buf();
    let check = tokio::task::spawn_blocking(move || -> rusqlite::Result<String> {
        rusqlite::Connection::open(path)?.query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
    });
    match check.await? {
        Ok(check) if check == "ok" => Ok(()),
        _ => Err(RsError::Error(
            "The database of the library is damaged in its backup".to_string(),
        )),
    }
}
