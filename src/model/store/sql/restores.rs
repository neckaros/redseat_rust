use rusqlite::{OptionalExtension, params};

use super::Result;
use crate::model::store::SqliteStore;

/// A library to restore.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryRestore {
    pub library: String,
    /// When what the server knows of the library was saved (ms).
    pub saved: i64,
    pub started: bool,
}

impl SqliteStore {
    pub async fn get_library_restores(&self) -> Result<Vec<LibraryRestore>> {
        let restores = self
            .server_connection()
            .call(|conn| {
                let mut query =
                    conn.prepare("SELECT library, saved, started FROM Libraries_Restores")?;
                let restores = query.query_map([], |row| {
                    Ok(LibraryRestore {
                        library: row.get(0)?,
                        saved: row.get(1)?,
                        started: row.get(2)?,
                    })
                })?;
                Ok(restores.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        Ok(restores)
    }

    /// When what the server knows of a library to restore was saved.
    pub async fn library_restore_saved(&self, library_id: &str) -> Result<Option<i64>> {
        let library_id = library_id.to_string();
        let saved = self
            .server_connection()
            .call(move |conn| {
                let query = "SELECT saved FROM Libraries_Restores WHERE library = ?";
                Ok(conn
                    .query_row(query, [library_id], |row| row.get(0))
                    .optional()?)
            })
            .await?;
        Ok(saved)
    }

    /// Starts or stops the restore of a library. `saved` is only for one that had none.
    pub async fn set_library_restore(
        &self,
        library_id: &str,
        saved: i64,
        started: bool,
    ) -> Result<()> {
        let library_id = library_id.to_string();
        self.server_connection()
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO Libraries_Restores (library, saved, started) VALUES (?, ?, ?)
                     ON CONFLICT (library) DO UPDATE SET started = excluded.started",
                    params![library_id, saved, started],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// Keeps the `password` the server had for a library, replaced by the one of its package.
    pub async fn set_library_restore_former(&self, library_id: &str, former: &str) -> Result<()> {
        let values = [former.to_string(), library_id.to_string()];
        self.server_connection()
            .call(move |conn| {
                conn.execute(
                    "UPDATE Libraries_Restores SET former = ? WHERE library = ?",
                    values,
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn library_restore_former(&self, library_id: &str) -> Result<Option<String>> {
        let library_id = library_id.to_string();
        let former = self
            .server_connection()
            .call(move |conn| {
                let query = "SELECT former FROM Libraries_Restores WHERE library = ?";
                let former = conn.query_row(query, [library_id], |row| row.get(0));
                Ok(former.optional()?.flatten())
            })
            .await?;
        Ok(former)
    }

    pub async fn remove_library_restore(&self, library_id: &str) -> Result<()> {
        let library_id = library_id.to_string();
        self.server_connection()
            .call(move |conn| {
                conn.execute(
                    "DELETE FROM Libraries_Restores WHERE library = ?",
                    [library_id],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }
}
