use rusqlite::params;

use crate::model::store::SqliteStore;

use super::Result;

impl SqliteStore {
    /// The libraries whose protection an earlier version of the server was changing, or
    /// failed to. Nothing writes that table anymore.
    pub async fn unfinished_library_encryptions(&self) -> Result<Vec<String>> {
        Ok(self
            .server_store
            .call(|conn| {
                let mut query = conn.prepare(
                    "SELECT library_id FROM library_encryption_jobs
                     WHERE phase IN ('running', 'failed')",
                )?;
                let rows = query.query_map([], |row| row.get(0))?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await?)
    }

    /// A job as an earlier version of the server wrote it. For tests only.
    #[cfg(test)]
    pub async fn add_library_encryption_job(&self, library_id: &str, phase: &str) {
        let (library_id, phase) = (library_id.to_string(), phase.to_string());
        self.server_store
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO library_encryption_jobs (id, library_id, target_password, phase)
                     VALUES ('job', ?, 'password', ?)",
                    params![library_id, phase],
                )?;
                Ok(())
            })
            .await
            .expect("job written");
    }

    pub async fn set_library_password(
        &self,
        library_id: &str,
        password: Option<String>,
    ) -> Result<()> {
        let library_id = library_id.to_string();
        self.server_store
            .call(move |conn| {
                conn.execute(
                    "UPDATE Libraries SET password = ? WHERE id = ?",
                    params![password, library_id],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }
}
