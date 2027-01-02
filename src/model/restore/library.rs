//! What a library to restore is known by: its backups, the list of their files, its settings
//! and its database.

use std::{
    collections::{HashMap, HashSet},
    path::{Component, Path, PathBuf},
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

/// Files found in a backup added to its list together.
const LISTED_AT_ONCE: usize = 500;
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

/// The `password` of a library of a package: one of an earlier server has no key to write with.
fn with_key(password: Option<String>) -> RsResult<Option<String>> {
    let Some(password) = password else {
        return Ok(None);
    };
    match FileKeys::with_master_key(&password)? {
        Some(keys) => keys.stored().map(Some),
        None => Ok(Some(password)),
    }
}

/// Whether what a backup says is a name can be one of a file, and not a path.
pub(super) fn is_one_name(name: &str) -> bool {
    let mut parts = Path::new(name).components();
    matches!(parts.next(), Some(Component::Normal(part)) if part == name) && parts.next().is_none()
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
    pub(super) async fn library_backups(&self, library_id: &str) -> Result<Vec<Backup>> {
        let mut backups = self.store.get_backups().await?;
        backups.retain(|backup| backup.library.as_deref() == Some(library_id));
        Ok(backups)
    }

    /// Adds the files of an encrypted backup the server doesn't know to its list, which is as
    /// old as the last backup of the server. Those it knows aren't read again: stopped, it
    /// goes on. The files of a backup in clear don't say what they are.
    async fn find_backup_files(&self, status: &Option<String>, backup: &Backup) -> RsResult<()> {
        let keys = FoundKeys::of(self, backup).await?;
        if backup.password.is_none() && keys.is_empty().await {
            return Ok(());
        }
        let storage = (self.plugin_manager)
            .provider_for_backup(backup.clone(), self.clone())
            .await?;
        let mut paths = match storage.list().await {
            Ok(paths) => paths,
            // Those the server knows are read all the same.
            Err(RsError::NotImplemented(reason)) => {
                log_restore(format!("backup {}: {reason}", backup.id));
                return Ok(());
            }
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
        self.restore_phase(status, RestorePhase::Listing, paths.len());
        let files = read_files(self, &*storage, &keys, &paths);
        let mut files = std::pin::pin!(files);
        let mut found = Vec::new();
        let read = async {
            while let Some(file) = files.try_next().await? {
                if self.restores.is_stopping(status) {
                    break;
                }
                self.change_restore(status, |status| status.current += 1);
                if let Some((path, Found::File(file))) = file
                    && file.infos.backup == backup.id
                    && file.infos.library == backup.library
                {
                    found.push(listed(path, *file));
                    if found.len() >= LISTED_AT_ONCE {
                        self.keep_found_files(backup, std::mem::take(&mut found))
                            .await?;
                    }
                }
            }
            Ok(())
        };
        let read: RsResult<()> = read.await;
        // Not read again, whatever stopped it.
        self.keep_found_files(backup, found).await?;
        read
    }

    async fn keep_found_files(
        &self,
        backup: &Backup,
        files: Vec<(BackupKey, BackupFile)>,
    ) -> RsResult<()> {
        let mut kept = HashSet::new();
        for (key, _) in &files {
            if let Some(password) = &backup.password
                && kept.insert(backup_key_id(key))
            {
                self.keep_backup_key(&backup.id, password, key).await?;
            }
        }
        let files = files.into_iter().map(|(_, file)| file).collect();
        Ok(self.store.add_found_backup_files(files).await?)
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
        // It names the file of its database.
        if !is_one_name(&library_id) {
            return Err(no_package());
        }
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
            if let Some(stored) = open_stored(self, found.storage, &file.path, None).await?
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
            password: with_key(package.password)?,
            keyring: package.keyring,
            ..Default::default()
        };
        // Before the library: without its backup it would be restored empty. The one of a
        // library removed here may be left.
        self.store.remove_backup(backup.id.clone()).await?;
        self.store.add_backup(backup.clone()).await?;
        self.store.add_library(library.clone()).await?;
        if let Ok(user) = user.user_id() {
            let (id, limits) = (library_id.clone(), LibraryLimits::default());
            (self
                .store
                .add_library_rights(id, user, vec![LibraryRole::Admin], limits))
            .await?;
        }
        // Those left by a server stopped here are found again with the library's restore.
        self.keep_found_files(&backup, files).await?;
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
        // A pass converting its files stops as the library waits: the keys don't change after.
        drop(self.encryption_pass(library_id).await.lock().await);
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
        let keys = self.backups_keys(library_id, &backups).await?;
        self.restore_media_files(library_id, keys).await
    }

    /// What the library was protected with at the last run of each of its backups.
    async fn backups_keys(
        &self,
        library_id: &str,
        backups: &[Backup],
    ) -> RsResult<HashMap<String, Option<FileKeys>>> {
        let packages = (self.store)
            .get_library_media_backup_files(library_id, "db")
            .await?;
        let mut keys = HashMap::new();
        for backup in backups {
            let of_backup = (packages.iter()).filter(|file| file.backup == backup.id);
            let of_backup: Vec<_> = of_backup.collect();
            if let Some((_, mut stream)) = self.open_newest(of_backup).await? {
                let password = read_package(&mut stream).await?.password;
                let password = password.as_deref().map(FileKeys::parse).transpose()?;
                keys.insert(backup.id.clone(), password);
            }
        }
        Ok(keys)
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
            if let Err(error) = write_database(&mut stream, &partial).await {
                let _ = tokio::fs::remove_file(&partial).await;
                return Err(error);
            }
            // Before the database: it is what says that this was done.
            self.restore_library_keys(library_id, &package, newest.added)
                .await?;
            tokio::fs::rename(&partial, &path).await?;
        }
        self.store.add_library_to_store(library_id).await?;
        self.tell_restored_library(library_id, ElementAction::Updated)
            .await
    }

    /// The keys of a library as it was last: what the server saved, or its package when it was
    /// sent later. The files it still has are read with them, those of its backup too once
    /// written ([`RestoredKeys`](crate::model::library_crypt::RestoredKeys)). What else the
    /// server knows of it stays: an admin may have changed its folder to restore it.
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
        if newer && library.password != package.password {
            // Before it is replaced, and once: stopped after, the library has the one of the
            // package already.
            let former = self.store.library_restore_former(library_id).await?;
            if let (None, Some(password)) = (former, &library.password) {
                (self.store.set_library_restore_former(library_id, password)).await?;
            }
            let password = with_key(package.password.clone())?;
            (self.store.set_library_password(library_id, password)).await?;
        }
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
pub(super) async fn write_database(stream: &mut AsyncReadPinBox, path: &Path) -> RsResult<()> {
    let mut file = tokio::fs::File::create(path).await?;
    tokio::io::copy(stream, &mut file).await?;
    file.shutdown().await?;
    file.sync_all().await?;
    drop(file);
    let path = path.to_path_buf();
    let check = tokio::task::spawn_blocking(move || -> rusqlite::Result<String> {
        let database = rusqlite::Connection::open(path)?;
        // An empty file is a database too.
        match database.query_row("PRAGMA user_version", [], |row| row.get(0))? {
            0 => Ok("empty".to_string()),
            _ => database.query_row("PRAGMA quick_check(1)", [], |row| row.get(0)),
        }
    });
    match check.await? {
        Ok(check) if check == "ok" => Ok(()),
        _ => Err(RsError::Error(
            "The database of the library is damaged in its backup".to_string(),
        )),
    }
}
