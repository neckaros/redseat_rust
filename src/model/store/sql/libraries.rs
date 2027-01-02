use std::str::FromStr;

use super::{Result, deserialize_from_row};
use crate::domain::library::LibraryRole;
use crate::{
    domain::library::{LibraryLimits, LibraryType, ServerLibrary, ServerLibrarySettings},
    model::{
        libraries::{ServerLibraryForUpdate, ServerLibraryInvitation},
        store::{SqliteStore, from_comma_separated, to_comma_separated},
        users::{ConnectedUser, ServerUser},
    },
};
use rusqlite::{
    OptionalExtension, ToSql, params, params_from_iter,
    types::{FromSql, FromSqlError, FromSqlResult, ToSqlOutput, ValueRef},
};

impl SqliteStore {
    // region:    --- Libraries
    pub async fn get_library(&self, library_id: &str) -> Result<Option<ServerLibrary>> {
        let library_id = library_id.to_string();
        let row = self.server_store.call( move |conn| {
                let row = conn.query_row(
                "SELECT id, name, source, root, type, crypt, settings, credentials, plugin, password, keyring FROM Libraries WHERE id = ?1",
                [&library_id],
                |row| {
                    Ok(ServerLibrary {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        source:  row.get(2)?,
                        root:  row.get(3)?,
                        kind:  row.get(4)?,
                        crypt:  row.get(5)?,
                        settings:  row.get(6)?,
                        credentials:  row.get(7)?,
                        plugin:  row.get(8)?,
                        password:  row.get(9)?,
                        keyring:  row.get(10)?,

                        ..Default::default()
                    })
                },
                ).optional()?;

                Ok(row)
        }).await?;
        Ok(row)
    }

    pub async fn get_libraries(&self) -> Result<Vec<ServerLibrary>> {
        let row = self.server_store.call( move |conn| {
            let mut query = conn.prepare("SELECT id, name, source, root, type, crypt, settings, credentials, plugin, password, keyring FROM Libraries")?;
            let rows = query.query_map(
            [],
            |row| {
                Ok(ServerLibrary {
                    id: row.get(0)?,
                    name: row.get(1)?,
                    source:  row.get(2)?,
                    root:  row.get(3)?,
                    kind:  row.get(4)?,
                    crypt:  row.get(5)?,
                    settings:  row.get(6)?,
                    credentials:  row.get(7)?,
                    plugin:  row.get(8)?,
                    password:  row.get(9)?,
                    keyring:  row.get(10)?,

                    ..Default::default()
                })
            },
            )?;
            let libraries:Vec<ServerLibrary> = rows.collect::<std::result::Result<Vec<ServerLibrary>, rusqlite::Error>>()?;
            Ok(libraries)
        }).await?;
        Ok(row)
    }

    pub async fn remove_library(&self, library_id: String) -> Result<()> {
        self.server_store
            .call(move |conn| {
                let transaction = conn.transaction()?;
                transaction.execute(
                    "DELETE FROM Libraries_Users_Rights WHERE library_ref = ?",
                    &[&library_id],
                )?;
                transaction.execute(
                    "DELETE FROM Backups_Files WHERE library = ?",
                    &[&library_id],
                )?;
                transaction.execute("DELETE FROM Invitation WHERE library = ?", &[&library_id])?;
                transaction.execute(
                    "DELETE FROM Libraries_Restores WHERE library = ?",
                    &[&library_id],
                )?;
                transaction.execute("DELETE FROM Libraries WHERE id = ?", &[&library_id])?;
                transaction.commit()?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn add_library(&self, library: ServerLibrary) -> Result<()> {
        self.server_store.call( move |conn| {

            conn.execute("INSERT INTO Libraries (id, name, type, source, root, settings, crypt, credentials, plugin, password, keyring)
            VALUES (?, ?, ? ,?, ?, ?, ?, ?, ?, ?, ?)", params![
                library.id,
                library.name,
                library.kind,
                library.source,
                library.root,
                library.settings,
                library.crypt,
                library.credentials,
                library.plugin,
                library.password,
                library.keyring
            ])?;

            Ok(())
        }).await?;
        Ok(())
    }

    pub async fn set_library_keyring(&self, library_id: &str, keyring: String) -> Result<()> {
        let library_id = library_id.to_string();
        self.server_store
            .call(move |conn| {
                conn.execute(
                    "UPDATE Libraries SET keyring = ? WHERE id = ?",
                    params![keyring, library_id],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn add_library_rights(
        &self,
        library_id: String,
        user_id: String,
        role: Vec<LibraryRole>,
        limits: LibraryLimits,
    ) -> Result<()> {
        self.server_store
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO Libraries_Users_Rights (user_ref, library_ref, roles, limits)
            VALUES (?, ?, ?, ?)",
                    params![&user_id, &library_id, to_comma_separated(role), &limits],
                )?;

                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn update_library(
        &self,
        library_id: &str,
        update: ServerLibraryForUpdate,
    ) -> Result<()> {
        let library_id = library_id.to_string();
        self.server_store
            .call(move |conn| {
                // The settings are read, changed and written under one write lock, so
                // two changes made at the same time are both kept.
                let transaction =
                    conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
                let settings = match update.settings {
                    Some(patch) => transaction
                        .query_row(
                            "SELECT settings FROM Libraries WHERE id = ?1",
                            [&library_id],
                            |row| row.get::<_, ServerLibrarySettings>(0),
                        )
                        .optional()?
                        .map(|mut settings| {
                            settings.apply(patch);
                            settings
                        }),
                    None => None,
                };

                let mut columns: Vec<String> = Vec::new();
                let mut values: Vec<Box<dyn ToSql>> = Vec::new();

                super::add_for_sql_update(update.name, "name", &mut columns, &mut values);
                super::add_for_sql_update(update.source, "source", &mut columns, &mut values);
                super::add_for_sql_update(update.root, "root", &mut columns, &mut values);
                super::add_for_sql_update(settings, "settings", &mut columns, &mut values);
                super::add_for_sql_update(
                    update.credentials,
                    "credentials",
                    &mut columns,
                    &mut values,
                );
                super::add_for_sql_update(update.plugin, "plugin", &mut columns, &mut values);
                if columns.len() > 0 {
                    values.push(Box::new(library_id));
                    let update_sql =
                        format!("UPDATE Libraries SET {} WHERE id = ?", columns.join(", "));
                    transaction.execute(&update_sql, params_from_iter(values))?;
                }
                transaction.commit()?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn get_library_invitation(
        &self,
        code: String,
    ) -> Result<Option<ServerLibraryInvitation>> {
        let row = self
            .server_store
            .call(move |conn| {
                let row = conn.query_row(
                "SELECT code, role, expires, library, limits FROM Invitation WHERE code = ?1",
                [&code],
                |row| {
                    Ok(ServerLibraryInvitation {
                        code: row.get(0)?,
                        roles: from_comma_separated(row.get(1)?),
                        expires:  row.get(2)?,
                        library:  row.get(3)?,
                        limits:  deserialize_from_row(row, 4)?
                    })
                },
                ).optional()?;

                Ok(row)
            })
            .await?;
        Ok(row)
    }

    pub async fn add_library_invitation(&self, invitation: ServerLibraryInvitation) -> Result<()> {
        self.server_store
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO Invitation (code, role, expires, library, limits)
            VALUES (?, ?, ?, ?, ?)",
                    params![
                        &invitation.code,
                        to_comma_separated(invitation.roles),
                        &invitation.expires,
                        &invitation.library,
                        &invitation.limits,
                    ],
                )?;

                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn remove_library_invitation(&self, code: String) -> Result<()> {
        self.server_store
            .call(move |conn| {
                conn.execute("DELETE FROM Invitation WHERE code = ?", [&code])?;

                Ok(())
            })
            .await?;
        Ok(())
    }

    // endregion:    --- Libraries
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::RwLock};

    use rusqlite::Connection;
    use tokio_rusqlite::Connection as TokioConnection;

    use crate::domain::library::LibraryType;
    use crate::model::libraries::ServerLibraryForUpdate;
    use crate::model::store::{SqliteStore, sql::migrate_database};

    /// A store holding the library `library-1` with the given settings.
    async fn store_with_library(settings: &'static str) -> SqliteStore {
        let connection = TokioConnection::open_in_memory().await.unwrap();
        migrate_database(&connection).await.unwrap();
        connection
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO Libraries (id, name, type, source, root, settings)\
                     VALUES ('library-1', 'Movies', 'movies', 'virtual', '', ?1)",
                    [settings],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        SqliteStore {
            server_store: connection,
            libraries_stores: RwLock::new(HashMap::new()),
        }
    }

    fn update(value: serde_json::Value) -> ServerLibraryForUpdate {
        serde_json::from_value(value).unwrap()
    }

    async fn stored_settings(store: &SqliteStore) -> serde_json::Value {
        let settings = store
            .server_store
            .call(|conn| {
                let settings: String = conn.query_row(
                    "SELECT settings FROM Libraries WHERE id = 'library-1'",
                    [],
                    |row| row.get(0),
                )?;
                Ok(settings)
            })
            .await
            .unwrap();
        serde_json::from_str(&settings).unwrap()
    }

    #[tokio::test]
    async fn update_library_merges_settings() {
        let store =
            store_with_library(r#"{"dataPath":"/data","embeddingsPaused":true,"maxStreams":2}"#)
                .await;

        store
            .update_library(
                "library-1",
                update(serde_json::json!({
                    "settings": { "embeddings": true, "maxStreams": null }
                })),
            )
            .await
            .unwrap();
        let merged = serde_json::json!({
            "dataPath": "/data",
            "embeddingsPaused": true,
            "embeddings": true
        });
        assert_eq!(stored_settings(&store).await, merged);

        // Without settings in the update, they are left alone.
        store
            .update_library("library-1", update(serde_json::json!({ "name": "Films" })))
            .await
            .unwrap();
        assert_eq!(stored_settings(&store).await, merged);
        let library = store.get_library("library-1").await.unwrap().unwrap();
        assert_eq!(library.name, "Films");

        // An unknown library is left to the caller to report.
        store
            .update_library(
                "missing",
                update(serde_json::json!({ "settings": { "embeddings": false } })),
            )
            .await
            .unwrap();
        assert_eq!(stored_settings(&store).await, merged);
    }

    #[tokio::test]
    async fn update_library_keeps_settings_changed_at_the_same_time() {
        let store = store_with_library("{}").await;

        let (first, second) = tokio::join!(
            store.update_library(
                "library-1",
                update(serde_json::json!({ "settings": { "epgUrl": "http://epg" } })),
            ),
            store.update_library(
                "library-1",
                update(serde_json::json!({ "settings": { "maxStreams": 3 } })),
            ),
        );
        first.unwrap();
        second.unwrap();

        assert_eq!(
            stored_settings(&store).await,
            serde_json::json!({ "epgUrl": "http://epg", "maxStreams": 3 })
        );
    }

    #[test]
    fn library_type_books_sql_roundtrip() {
        let conn = Connection::open_in_memory().unwrap();
        conn.execute("CREATE TABLE libs (kind TEXT NOT NULL)", [])
            .unwrap();

        conn.execute("INSERT INTO libs (kind) VALUES (?1)", [&LibraryType::Books])
            .unwrap();

        let raw: String = conn
            .query_row("SELECT kind FROM libs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(raw, "books");

        let parsed: LibraryType = conn
            .query_row("SELECT kind FROM libs", [], |row| row.get(0))
            .unwrap();
        assert_eq!(parsed, LibraryType::Books);
    }

    #[tokio::test]
    async fn remove_library_deletes_backup_files_before_library() {
        let connection = TokioConnection::open_in_memory().await.unwrap();
        migrate_database(&connection).await.unwrap();
        connection
            .call(|conn| {
                conn.pragma_update(None, "foreign_keys", true)?;
                conn.execute(
                    "INSERT INTO Libraries (id, name, type, source, root, settings)\
                     VALUES ('library-1', 'Movies', 'movies', 'virtual', '', '{}')",
                    [],
                )?;
                conn.execute(
                    "INSERT INTO Backups (id, source, path, name)\
                     VALUES ('backup-1', 'local', '', 'Backup')",
                    [],
                )?;
                conn.execute(
                    "INSERT INTO Backups_Files (backup, library, file, sourcehash)\
                     VALUES ('backup-1', 'library-1', 'movie-1', 'hash-1')",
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

        store.remove_library("library-1".to_string()).await.unwrap();

        store
            .server_store
            .call(|conn| {
                let libraries: i64 =
                    conn.query_row("SELECT COUNT(*) FROM Libraries", [], |row| row.get(0))?;
                let backup_files: i64 =
                    conn.query_row("SELECT COUNT(*) FROM Backups_Files", [], |row| row.get(0))?;
                assert_eq!(libraries, 0);
                assert_eq!(backup_files, 0);
                Ok(())
            })
            .await
            .unwrap();
    }
}
