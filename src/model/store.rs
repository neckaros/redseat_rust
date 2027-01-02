use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, RwLock};

use tempfile::TempDir;
use tokio_rusqlite::Connection;

use crate::error::{RsError, RsResult};
use crate::model::store::sql::migrate_database;
use crate::server::get_server_file_path_array;
use crate::tools::log::{LogServiceType, log_info};

use self::sql::library::SqliteLibraryStore;

use super::error::{Error, Result};

pub mod sql;

pub struct SqliteStore {
    server_store: Connection,
    libraries_stores: RwLock<HashMap<String, Arc<SqliteLibraryStore>>>,
}

impl SqliteStore {
    /// An in-memory server database, migrated, with one in-memory library database,
    /// `library_id`. For tests only.
    #[cfg(test)]
    pub async fn in_memory(library_id: &str) -> Self {
        let server_store = Connection::open_in_memory()
            .await
            .expect("in-memory database");
        sql::migrate_database(&server_store)
            .await
            .expect("server database migrated");
        let store = Self {
            server_store,
            libraries_stores: RwLock::new(HashMap::new()),
        };
        store.add_in_memory_library(library_id).await;
        store
    }

    /// The server database at `path`, without its libraries. For tests only.
    #[cfg(test)]
    pub async fn open_server(path: &std::path::Path) -> Self {
        let server_store = Connection::open(path).await.expect("server database");
        Self {
            server_store,
            libraries_stores: RwLock::new(HashMap::new()),
        }
    }

    /// The database of one more library, in memory. For tests only.
    pub async fn add_in_memory_library(&self, library_id: &str) {
        let library = SqliteLibraryStore::new(
            Connection::open_in_memory()
                .await
                .expect("in-memory library database"),
        )
        .await
        .expect("library database migrated");
        (self.libraries_stores.write().expect("library stores"))
            .insert(library_id.to_string(), Arc::new(library));
    }
}

pub(crate) struct DatabaseSnapshot {
    _directory: TempDir,
    path: PathBuf,
}

impl DatabaseSnapshot {
    pub(crate) fn path(&self) -> &std::path::Path {
        &self.path
    }
}

// Constructor
impl SqliteStore {
    pub async fn new() -> Result<Self> {
        let server_db_path = get_server_file_path_array(vec![&"dbs", &"database.db"])
            .await
            .map_err(|_| Error::CannotOpenDatabase)?;
        let connection = Connection::open(server_db_path).await?;

        let version = migrate_database(&connection).await?;

        log_info(
            LogServiceType::Database,
            format!("Current Database version: {}", version),
        );
        let mut new = Self {
            server_store: connection,
            libraries_stores: RwLock::new(HashMap::new()),
        };

        let libraries = new.get_libraries().await?;
        let restores = new.get_library_restores().await?;
        for library in libraries {
            let server_db_path =
                get_server_file_path_array(vec![&"dbs", &format!("db-{}.db", &library.id)])
                    .await
                    .map_err(|_| Error::CannotOpenDatabase)?;
            // Opened once restored: never an empty one in its place.
            if (restores.iter()).any(|restore| restore.library == library.id)
                && !server_db_path.exists()
            {
                log_info(
                    LogServiceType::Database,
                    format!("Library {} waits to be restored", &library.name),
                );
                continue;
            }
            log_info(
                LogServiceType::Database,
                format!("Loading database: {}", &library.name),
            );
            let library_connection = Connection::open(server_db_path).await?;
            let library_store = SqliteLibraryStore::new(library_connection).await?;
            new.apply_tagging_legacy(&library.id, library.crypt == Some(true), &library_store)
                .await?;
            new.libraries_stores
                .write()
                .map_err(|e| {
                    Error::ServiceError(
                        "Failed acquiring lock for libraries stores".to_string(),
                        Some(e.to_string()),
                    )
                })?
                .insert(library.id.to_string(), Arc::new(library_store));
        }

        Ok(new)
    }

    pub fn get_library_store(&self, library_id: &str) -> RsResult<Arc<SqliteLibraryStore>> {
        let value = self.libraries_stores.read().map_err(|e| {
            Error::LibraryStoreNotFoundFor(library_id.to_string(), "update_serie_image".to_string())
        })?;
        value.get(library_id).cloned().ok_or(
            Error::LibraryStoreNotFoundFor(
                library_id.to_string(),
                "update_serie_image".to_string(),
            )
            .into(),
        )
    }
    pub fn get_library_store_optional(&self, library_id: &str) -> Option<Arc<SqliteLibraryStore>> {
        let value = self.libraries_stores.read().ok()?;
        value.get(library_id).cloned()
    }

    pub async fn add_library_to_store(&self, library_id: &str) -> RsResult<()> {
        let library = self
            .get_library(library_id)
            .await?
            .ok_or(Error::LibraryNotFound(library_id.to_string()))?;
        self.libraries_stores
            .write()
            .map_err(|e| {
                Error::ServiceError(
                    "Failed acquiring lock for libraries stores".to_string(),
                    Some(e.to_string()),
                )
            })?
            .remove(library_id);
        log_info(
            LogServiceType::Database,
            format!("Loading database: {}", &library.name),
        );
        let server_db_path =
            get_server_file_path_array(vec![&"dbs", &format!("db-{}.db", &library.id)])
                .await
                .map_err(|_| Error::CannotOpenDatabase)?;
        let library_connection = Connection::open(server_db_path).await.map_err(|e| {
            Error::ServiceError("Unable to open database".to_string(), Some(e.to_string()))
        })?;
        let library_store = SqliteLibraryStore::new(library_connection).await?;
        self.apply_tagging_legacy(&library.id, library.crypt == Some(true), &library_store)
            .await?;
        self.libraries_stores
            .write()
            .map_err(|e| {
                Error::ServiceError(
                    "Failed acquiring lock for libraries stores".to_string(),
                    Some(e.to_string()),
                )
            })?
            .insert(library.id.to_string(), Arc::new(library_store));
        Ok(())
    }

    /// The one-time step of library database version 72, which needs both databases:
    /// the medias a library held before it were tagged at import by the image
    /// classification models assigned to it, so they are recorded as done for those
    /// models (`legacy`). Does nothing on a library already past it, or created since.
    /// The medias of a crypted library were never tagged (the server cannot read
    /// them): none is recorded, the step is only marked done.
    pub(crate) async fn apply_tagging_legacy(
        &self,
        library_id: &str,
        crypt: bool,
        library_store: &SqliteLibraryStore,
    ) -> Result<()> {
        let models: std::collections::BTreeSet<String> = if crypt {
            Default::default()
        } else {
            self.get_plugins(crate::model::plugins::PluginQuery {
                kind: Some(rs_plugin_common_interfaces::PluginType::ImageClassification),
                library: Some(library_id.to_string()),
                ..Default::default()
            })
            .await?
            .into_iter()
            .map(|plugin| plugin.path)
            .collect()
        };
        let count = models.len();
        if let Some(written) = library_store
            .apply_tagging_legacy(models.into_iter().collect())
            .await?
        {
            log_info(
                LogServiceType::Database,
                format!(
                    "Library {library_id}: its medias recorded as tagged by its {count} tagging models ({written} rows)"
                ),
            );
        }
        Ok(())
    }

    pub fn remove_library_from_store(&self, library_id: &str) -> RsResult<()> {
        self.libraries_stores
            .write()
            .map_err(|e| {
                Error::ServiceError(
                    "Failed acquiring lock for libraries stores".to_string(),
                    Some(e.to_string()),
                )
            })?
            .remove(library_id);
        Ok(())
    }

    /// The server database itself.
    pub(crate) fn server_connection(&self) -> &Connection {
        &self.server_store
    }

    pub(crate) async fn create_database_snapshot(
        &self,
        library_id: Option<&str>,
    ) -> RsResult<DatabaseSnapshot> {
        let directory = tempfile::tempdir()?;
        let path = directory.path().join("snapshot.db");

        if let Some(library_id) = library_id {
            self.get_library_store(library_id)?
                .create_database_snapshot(path.clone())
                .await?;
        } else {
            let snapshot_path = path.to_string_lossy().into_owned();
            self.server_store
                .call(move |connection| {
                    connection.execute("VACUUM INTO ?1", [snapshot_path])?;
                    Ok(())
                })
                .await
                .map_err(super::error::Error::from)?;
        }

        Ok(DatabaseSnapshot {
            _directory: directory,
            path,
        })
    }
}

fn from_separated<T: FromStr>(text: String, separator: &str) -> Vec<T> {
    if text == "" {
        return vec![];
    }
    text.split(separator)
        .map(|s| s.trim())
        .filter_map(|s| T::from_str(s).ok())
        .collect::<Vec<T>>()
}
fn to_separated<T: ToString>(elements: Vec<T>, separator: &str) -> String {
    if elements.len() == 0 {
        return "".into();
    }
    elements
        .into_iter()
        .map(|e| e.to_string())
        .collect::<Vec<String>>()
        .join(separator)
}

fn from_comma_separated<T: FromStr>(text: String) -> Vec<T> {
    from_separated(text, ",")
}
fn from_comma_separated_optional<T: FromStr>(text: Option<String>) -> Option<Vec<T>> {
    if let Some(text) = text {
        Some(from_separated(text, ","))
    } else {
        None
    }
}

fn to_comma_separated<T: ToString>(elements: Vec<T>) -> String {
    to_separated(elements, ",")
}
fn to_comma_separated_optional<T: ToString>(elements: Option<Vec<T>>) -> Option<String> {
    if let Some(elements) = elements {
        Some(to_separated(elements, ","))
    } else {
        None
    }
}

fn from_pipe_separated<T: FromStr>(text: String) -> Vec<T> {
    from_separated(text, "|")
}
fn from_pipe_separated_optional<T: FromStr>(text: Option<String>) -> Option<Vec<T>> {
    if let Some(text) = text {
        Some(from_separated(text, "|"))
    } else {
        None
    }
}
fn to_pipe_separated<T: ToString>(elements: Vec<T>) -> String {
    to_separated(elements, "|")
}
fn to_pipe_separated_optional<T: ToString>(elements: Option<Vec<T>>) -> Option<String> {
    if let Some(elements) = elements {
        Some(to_separated(elements, "|"))
    } else {
        None
    }
}
