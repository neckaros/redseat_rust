use nanoid::nanoid;
use rusqlite::{OptionalExtension, Row, ToSql, params, params_from_iter};

use super::Result;
use crate::{
    domain::backup::{Backup, BackupError, BackupFile, BackupForUpdate},
    error::RsError,
    model::{backup_crypt::StoredBackupKey, store::SqliteStore},
};

pub struct BackupInfos {
    pub size: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupMediaState {
    pub file: String,
    pub source_hash: String,
    /// The key its latest file is encrypted with.
    pub key: Option<String>,
}

const BACKUP_FILE_QUERY_ELEMENTS: &str = "backup, library, file, id, path, hash, sourcehash, size, modified, added, iv, infoSize, thumbsize, error, key";

impl SqliteStore {
    fn backup_file_from_row(row: &Row) -> rusqlite::Result<BackupFile> {
        Ok(BackupFile {
            backup: row.get(0)?,
            library: row.get(1)?,
            file: row.get(2)?,
            id: row.get(3)?,
            path: row.get(4)?,
            hash: row.get(5)?,
            sourcehash: row.get(6)?,
            size: row.get(7)?,
            modified: row.get(8)?,
            added: row.get(9)?,
            iv: row.get(10)?,
            info_size: row.get(11)?,
            thumb_size: row.get(12)?,
            error: row.get(13)?,
            key: row.get(14)?,
        })
    }

    fn backup_error_from_row(row: &Row) -> rusqlite::Result<BackupError> {
        Ok(BackupError {
            id: row.get(0)?,
            backup: row.get(1)?,
            library: row.get(2)?,
            file: row.get(3)?,
            date: row.get(4)?,
            error: row.get(5)?,
        })
    }

    pub async fn get_backups(&self) -> Result<Vec<Backup>> {
        let row = self.server_store.call( move |conn| {
            let mut query = conn.prepare("SELECT id, source, credentials, library, path, schedule, filter, last, password, size, plugin, name, maxVersions, maxDatabaseVersions FROM Backups")?;
            let rows = query.query_map(
            [],
            |row| {
                Ok(Backup {
                    id: row.get(0)?,
                    source: row.get(1)?,
                    credentials:  row.get(2)?,
                    library:  row.get(3)?,
                    path:  row.get(4)?,
                    schedule:  row.get(5)?,
                    filter:  row.get(6)?,
                    last:  row.get(7)?,
                    password:  row.get(8)?,
                    size:  row.get(9)?,
                    plugin:  row.get(10)?,
                    name:  row.get(11)?,
                    max_versions: row.get(12)?,
                    max_database_versions: row.get(13)?,

                })
            },
            )?;
            let backups:Vec<Backup> = rows.collect::<std::result::Result<Vec<Backup>, rusqlite::Error>>()?;
            Ok(backups)
        }).await?;
        Ok(row)
    }

    pub async fn get_backup(&self, credential_id: &str) -> Result<Option<Backup>> {
        let credential_id = credential_id.to_string();
        let row = self.server_store.call( move |conn| {
            let mut query = conn.prepare("SELECT id, source, credentials, library, path, schedule, filter, last, password, size, plugin, name, maxVersions, maxDatabaseVersions FROM Backups WHERE id = ?")?;
            let row = query.query_row(
            [credential_id],
            |row| {
                Ok(Backup {
                    id: row.get(0)?,
                    source: row.get(1)?,
                    credentials:  row.get(2)?,
                    library:  row.get(3)?,
                    path:  row.get(4)?,
                    schedule:  row.get(5)?,
                    filter:  row.get(6)?,
                    last:  row.get(7)?,
                    password:  row.get(8)?,
                    size:  row.get(9)?,
                    plugin:  row.get(10)?,
                    name:  row.get(11)?,
                    max_versions: row.get(12)?,
                    max_database_versions: row.get(13)?,
                })
            },
            ).optional()?;
            Ok(row)
        }).await?;
        Ok(row)
    }

    pub async fn update_backup(&self, credential_id: &str, update: BackupForUpdate) -> Result<()> {
        let credential_id = credential_id.to_string();
        self.server_store
            .call(move |conn| {
                let mut columns: Vec<String> = Vec::new();
                let mut values: Vec<Box<dyn ToSql>> = Vec::new();
                super::add_for_sql_update(update.source, "source", &mut columns, &mut values);
                super::add_for_sql_update(update.plugin, "plugin", &mut columns, &mut values);
                super::add_for_sql_update(
                    update.credentials,
                    "credentials",
                    &mut columns,
                    &mut values,
                );
                super::add_for_sql_update(
                    update.max_database_versions.map(|value| value.max(1)),
                    "maxDatabaseVersions",
                    &mut columns,
                    &mut values,
                );
                super::add_for_sql_update(update.library, "library", &mut columns, &mut values);
                super::add_for_sql_update(update.path, "path", &mut columns, &mut values);
                super::add_for_sql_update(update.schedule, "schedule", &mut columns, &mut values);
                super::add_for_sql_update(update.filter, "filter", &mut columns, &mut values);
                super::add_for_sql_update(update.last, "last", &mut columns, &mut values);
                super::add_for_sql_update(update.password, "password", &mut columns, &mut values);
                super::add_for_sql_update(update.size, "size", &mut columns, &mut values);
                super::add_for_sql_update(update.name, "name", &mut columns, &mut values);
                super::add_for_sql_update(
                    update.max_versions.map(|value| value.max(1)),
                    "maxVersions",
                    &mut columns,
                    &mut values,
                );

                if columns.len() > 0 {
                    values.push(Box::new(credential_id));
                    let update_sql =
                        format!("UPDATE Backups SET {} WHERE id = ?", columns.join(", "));
                    conn.execute(&update_sql, params_from_iter(values))?;
                }
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn add_backup(&self, backup: Backup) -> Result<()> {
        self.server_store.call( move |conn| {

            conn.execute("INSERT INTO Backups (id, source, credentials, library, path, schedule, filter, last, password, size, plugin, name, maxVersions, maxDatabaseVersions)
            VALUES (?, ?, ? ,?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", params![
                backup.id,
                backup.source,
                backup.credentials,
                backup.library,
                backup.path,
                backup.schedule,
                backup.filter,
                backup.last,
                backup.password,
                backup.size,
                backup.plugin,
                backup.name,
                backup.max_versions.max(1),
                backup.max_database_versions.max(1),
            ])?;

            Ok(())
        }).await?;
        Ok(())
    }

    /// Removes a backup, with the list of its files and its keys. The files stay in their
    /// storage.
    pub async fn remove_backup(&self, credential_id: String) -> Result<()> {
        self.server_store
            .call(move |conn| {
                let transaction = conn.transaction()?;
                for query in [
                    "DELETE FROM Backups_Files WHERE backup = ?",
                    "DELETE FROM Backups_Errors WHERE backup = ?",
                    "DELETE FROM Backups_Keys WHERE backup = ?",
                    "DELETE FROM Backups WHERE id = ?",
                ] {
                    transaction.execute(query, [&credential_id])?;
                }
                transaction.commit()?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// The key a backup has for this password, once one was made.
    pub async fn get_backup_key(
        &self,
        backup_id: &str,
        password: &str,
    ) -> Result<Option<StoredBackupKey>> {
        self.backup_key_by("password", backup_id, password).await
    }

    /// The key of a backup with this id.
    pub async fn get_backup_key_named(
        &self,
        backup_id: &str,
        id: &str,
    ) -> Result<Option<StoredBackupKey>> {
        self.backup_key_by("id", backup_id, id).await
    }

    /// Every key a backup had.
    pub async fn get_backup_keys(&self, backup_id: &str) -> Result<Vec<StoredBackupKey>> {
        let backup_id = backup_id.to_owned();
        let keys = self
            .server_store
            .call(move |conn| {
                let mut query =
                    conn.prepare("SELECT id, key, slot FROM Backups_Keys WHERE backup = ?")?;
                let keys = query.query_map([backup_id], |row| {
                    Ok(StoredBackupKey {
                        id: row.get(0)?,
                        key: row.get(1)?,
                        slot: row.get(2)?,
                    })
                })?;
                Ok(keys.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        Ok(keys)
    }

    async fn backup_key_by(
        &self,
        column: &'static str,
        backup_id: &str,
        value: &str,
    ) -> Result<Option<StoredBackupKey>> {
        let values = [backup_id.to_owned(), value.to_owned()];
        let key = self
            .server_store
            .call(move |conn| {
                let query = format!(
                    "SELECT id, key, slot FROM Backups_Keys WHERE backup = ? AND {column} = ?
                     ORDER BY rowid DESC LIMIT 1"
                );
                let key = conn
                    .query_row(&query, values, |row| {
                        Ok(StoredBackupKey {
                            id: row.get(0)?,
                            key: row.get(1)?,
                            slot: row.get(2)?,
                        })
                    })
                    .optional()?;
                Ok(key)
            })
            .await?;
        Ok(key)
    }

    /// Keeps the key a backup has for a password, and gives the one kept: the first one.
    pub async fn add_backup_key(
        &self,
        backup_id: &str,
        password: &str,
        key: StoredBackupKey,
    ) -> Result<StoredBackupKey> {
        let values = (backup_id.to_owned(), password.to_owned());
        let made = key.clone();
        self.server_store
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO Backups_Keys (backup, password, id, key, slot)
                     SELECT ?1, ?2, ?3, ?4, ?5 WHERE NOT EXISTS
                     (SELECT 1 FROM Backups_Keys WHERE backup = ?1 AND password = ?2)",
                    params![values.0, values.1, made.id, made.key, made.slot],
                )?;
                Ok(())
            })
            .await?;
        let kept = self.get_backup_key(backup_id, password).await?;
        Ok(kept.unwrap_or(key))
    }

    /// Keeps the key of files found in the storage of a backup. The next ones are encrypted
    /// with it, also when the backup had made one for the same password.
    pub async fn add_found_backup_key(
        &self,
        backup_id: &str,
        password: &str,
        key: StoredBackupKey,
    ) -> Result<()> {
        let values = (backup_id.to_owned(), password.to_owned());
        self.server_store
            .call(move |conn| {
                conn.execute(
                    "INSERT OR IGNORE INTO Backups_Keys (backup, password, id, key, slot)
                     VALUES (?, ?, ?, ?, ?)",
                    params![values.0, values.1, key.id, key.key, key.slot],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    // BACKUP FILE ============================
    pub async fn get_backup_file(&self, backup_file_id: &str) -> Result<Option<BackupFile>> {
        let backup_file_id = backup_file_id.to_owned();
        let row = self
            .server_store
            .call(move |conn| {
                let mut query = conn.prepare(&format!(
                    "SELECT {BACKUP_FILE_QUERY_ELEMENTS} FROM Backups_Files WHERE id = ?"
                ))?;
                let row = query
                    .query_row([backup_file_id], Self::backup_file_from_row)
                    .optional()?;
                Ok(row)
            })
            .await?;
        Ok(row)
    }

    /// Recover all the existing files for a backup
    pub async fn get_backup_backup_files(&self, backup_id: &str) -> Result<Vec<BackupFile>> {
        let backup_id = backup_id.to_owned();
        let row = self.server_store.call( move |conn| {
            let mut query = conn.prepare(&format!("SELECT {BACKUP_FILE_QUERY_ELEMENTS} FROM Backups_Files WHERE backup = ? ORDER BY added DESC, rowid DESC"))?;
            let rows = query.query_map(
            [backup_id],Self::backup_file_from_row,
            )?;
            let files:Vec<BackupFile> = rows.collect::<std::result::Result<Vec<BackupFile>, rusqlite::Error>>()?;
            Ok(files)
        }).await?;
        Ok(row)
    }

    pub async fn get_backup_media_states(
        &self,
        backup_id: &str,
        library_id: &str,
    ) -> Result<Vec<BackupMediaState>> {
        let backup_id = backup_id.to_owned();
        let library_id = library_id.to_owned();
        let states = self
            .server_store
            .call(move |conn| {
                let mut query = conn.prepare(
                    "SELECT file, sourcehash, key
                     FROM (
                         SELECT file, sourcehash, key,
                                ROW_NUMBER() OVER (
                                    PARTITION BY file
                                    ORDER BY added DESC, rowid DESC
                                ) AS version_rank
                         FROM Backups_Files
                         WHERE backup = ? AND library = ? AND file <> 'db' AND error IS NULL
                     )
                     WHERE version_rank = 1",
                )?;
                let rows = query.query_map(params![backup_id, library_id], |row| {
                    Ok(BackupMediaState {
                        file: row.get(0)?,
                        source_hash: row.get(1)?,
                        key: row.get(2)?,
                    })
                })?;
                let states =
                    rows.collect::<std::result::Result<Vec<BackupMediaState>, rusqlite::Error>>()?;
                Ok(states)
            })
            .await?;
        Ok(states)
    }

    /// For a specific media id get all the files for a specific backup
    pub async fn get_backup_media_backup_files(
        &self,
        backup_id: &str,
        media_id: &str,
    ) -> Result<Vec<BackupFile>> {
        let media_id = media_id.to_owned();
        let backup_id = backup_id.to_owned();
        let row = self.server_store.call( move |conn| {
            let mut query = conn.prepare(&format!("SELECT {BACKUP_FILE_QUERY_ELEMENTS} FROM Backups_Files WHERE file = ? and backup = ? ORDER BY added DESC, rowid DESC"))?;
            let rows = query.query_map(
            [media_id, backup_id],Self::backup_file_from_row,
            )?;
            let files:Vec<BackupFile> = rows.collect::<std::result::Result<Vec<BackupFile>, rusqlite::Error>>()?;
            Ok(files)
        }).await?;
        Ok(row)
    }

    /// For a specific media id get all the files whatever the backup
    pub async fn get_library_media_backup_files(
        &self,
        library_id: &str,
        media_id: &str,
    ) -> Result<Vec<BackupFile>> {
        let media_id = media_id.to_owned();
        let library_id = library_id.to_owned();
        let row = self.server_store.call( move |conn| {
            let mut query = conn.prepare(&format!("SELECT {BACKUP_FILE_QUERY_ELEMENTS} FROM Backups_Files WHERE file = ? and library = ? ORDER BY added DESC, rowid DESC"))?;
            let rows = query.query_map(
            [media_id, library_id],Self::backup_file_from_row,
            )?;
            let files:Vec<BackupFile> = rows.collect::<std::result::Result<Vec<BackupFile>, rusqlite::Error>>()?;
            Ok(files)
        }).await?;
        Ok(row)
    }

    /// Get all the backup files for a library, whatever the backup
    pub async fn get_library_backup_files(&self, library_id: &str) -> Result<Vec<BackupFile>> {
        let library_id = library_id.to_owned();
        let row = self.server_store.call( move |conn| {
            let mut query = conn.prepare(&format!("SELECT {BACKUP_FILE_QUERY_ELEMENTS} FROM Backups_Files WHERE library = ? and file <> 'db' ORDER BY added DESC, rowid DESC"))?;
            let rows = query.query_map(
            [library_id],
            Self::backup_file_from_row,
            )?;
            let files:Vec<BackupFile> = rows.collect::<std::result::Result<Vec<BackupFile>, rusqlite::Error>>()?;
            Ok(files)
        }).await?;
        Ok(row)
    }

    pub async fn get_backup_files_infos(&self, backup_id: &str) -> Result<BackupInfos> {
        let backup_id = backup_id.to_owned();
        let row = self
            .server_store
            .call(move |conn| {
                let mut query = conn.prepare(
                    "SELECT SUM(size) FROM Backups_Files WHERE backup = ?  and file <> 'db'",
                )?;

                let row: BackupInfos = query.query_row(params![backup_id], |row| {
                    Ok(BackupInfos { size: row.get(0)? })
                })?;

                Ok(row)
            })
            .await?;
        Ok(row)
    }

    pub async fn add_backup_file(&self, backup: BackupFile) -> Result<()> {
        self.server_store
            .call(move |conn| Ok(Self::insert_backup_file(conn, &backup, "INSERT")?))
            .await?;
        Ok(())
    }

    fn insert_backup_file(
        conn: &rusqlite::Connection,
        backup: &BackupFile,
        insert: &str,
    ) -> rusqlite::Result<()> {
        conn.execute(&format!("{insert} INTO Backups_Files (backup, library, file, id, path, hash, sourcehash, size, modified, added, iv, thumbsize, infoSize, error, key)
            VALUES (?, ?, ? ,?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)"), params![
                backup.backup,
                backup.library,
                backup.file,
                backup.id,
                backup.path,
                backup.hash,
                backup.sourcehash,
                backup.size,
                backup.modified,
                backup.added,
                backup.iv,
                backup.thumb_size,
                backup.info_size,
                backup.error,
                backup.key
            ])?;
        Ok(())
    }

    /// Adds files found in the storage of a backup. They keep the date they were sent at,
    /// which tells the newest version.
    pub async fn add_found_backup_files(&self, files: Vec<BackupFile>) -> Result<()> {
        self.server_store
            .call(move |conn| {
                let changes = conn.transaction()?;
                for file in files {
                    // One is there already when it was copied in the storage.
                    Self::insert_backup_file(&changes, &file, "INSERT OR IGNORE")?;
                    // A trigger wrote the one of now.
                    changes.execute(
                        "UPDATE Backups_Files SET added = ? WHERE id = ?",
                        params![file.added, file.id],
                    )?;
                }
                changes.commit()?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// The files of a library's medias in its backups are no longer as the library has them:
    /// the next backup sends them again. They stay there as former versions.
    pub async fn forget_backup_versions(&self, library_id: &str) -> Result<()> {
        let library_id = library_id.to_owned();
        self.server_store
            .call(move |conn| {
                conn.execute(
                    "UPDATE Backups_Files SET sourcehash = 'version:missing:' || id
                     WHERE library = ? AND file NOT IN ('db', 'config')",
                    [library_id],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn remove_backup_file(&self, id: String) -> Result<()> {
        self.server_store
            .call(move |conn| {
                conn.execute("DELETE FROM Backups_Files WHERE id = ?", &[&id])?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    //ERRORS
    pub async fn get_backup_error(&self, backup_error_id: &str) -> Result<Option<BackupError>> {
        let backup_error_id = backup_error_id.to_owned();
        let row = self.server_store.call( move |conn| {
            let mut query = conn.prepare("SELECT id, backup, library, file, date, error FROM Backups_Errors WHERE id = ?")?;
            let row = query.query_row(
            [backup_error_id],Self::backup_error_from_row,
            ).optional()?;
            Ok(row)

        }).await?;
        Ok(row)
    }

    pub async fn get_backup_errors(&self, backup_id: &str) -> Result<Vec<BackupError>> {
        let backup_id = backup_id.to_owned();
        let row = self.server_store.call( move |conn| {
            let mut query = conn.prepare("SELECT id, backup, library, file, date, error FROM Backups_Errors WHERE backup = ? ORDER BY date DESC")?;
            let rows = query.query_map(
            [backup_id],Self::backup_error_from_row,
            )?;
            let files:Vec<BackupError> = rows.collect::<std::result::Result<Vec<BackupError>, rusqlite::Error>>()?;
            Ok(files)
        }).await?;
        Ok(row)
    }

    pub async fn add_backup_error(&self, error: BackupError) -> Result<()> {
        self.server_store
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO Backups_Errors (id, backup, library, file, date, error)
            VALUES (?, ?, ? ,?, ?, ?)",
                    params![
                        error.id,
                        error.backup,
                        error.library,
                        error.file,
                        error.date,
                        error.error,
                    ],
                )?;

                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn remove_backup_error(&self, id: String) -> Result<()> {
        self.server_store
            .call(move |conn| {
                conn.execute("DELETE FROM Backups_Errors WHERE id = ?", &[&id])?;
                Ok(())
            })
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::store::sql::migrate_database;
    use std::{collections::HashMap, sync::RwLock};
    use tokio_rusqlite::Connection;

    fn backup_file(id: &str, path: &str, source_hash: &str, modified: i64) -> BackupFile {
        BackupFile {
            backup: "backup".to_string(),
            library: Some("library".to_string()),
            file: "media".to_string(),
            id: id.to_string(),
            path: path.to_string(),
            hash: String::new(),
            sourcehash: format!("version:{source_hash}:{id}"),
            size: 1,
            modified,
            added: modified,
            iv: None,
            key: None,
            thumb_size: None,
            info_size: None,
            error: None,
        }
    }

    #[tokio::test]
    async fn summarizes_latest_media_state_without_loading_version_history() {
        let connection = Connection::open_in_memory().await.unwrap();
        migrate_database(&connection).await.unwrap();
        connection
            .call(|connection| {
                connection.execute(
                    "INSERT INTO Libraries (id, name, type, source, root, settings) VALUES ('library', 'Library', 'photos', 'local', '', '{}')",
                    [],
                )?;
                connection.execute(
                    "INSERT INTO Backups (id, source, path, name, size) VALUES ('backup', 'local', '', 'Backup', 0)",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let store = SqliteStore {
            server_store: connection,
            libraries_stores: RwLock::new(HashMap::new()),
        };

        assert_eq!(
            store
                .get_backup("backup")
                .await
                .unwrap()
                .unwrap()
                .max_versions,
            1
        );
        assert_eq!(
            store
                .get_backup("backup")
                .await
                .unwrap()
                .unwrap()
                .max_database_versions,
            3
        );

        store
            .add_backup_file(backup_file("old", "old-path", "old-hash", 10))
            .await
            .unwrap();
        store
            .add_backup_file(backup_file("new", "new-path", "new-hash", 20))
            .await
            .unwrap();

        let versions = store
            .get_backup_media_backup_files("backup", "media")
            .await
            .unwrap();
        assert_eq!(versions.len(), 2);
        assert_eq!(
            store.get_backup_files_infos("backup").await.unwrap().size,
            Some(2)
        );

        let states = store
            .get_backup_media_states("backup", "library")
            .await
            .unwrap();
        assert_eq!(states.len(), 1);
        assert_eq!(states[0].file, "media");
        assert_eq!(states[0].source_hash, "version:new-hash:new");

        store.forget_backup_versions("library").await.unwrap();
        let states = store
            .get_backup_media_states("backup", "library")
            .await
            .unwrap();
        assert_eq!(states[0].source_hash, "version:missing:new");
    }
}
