//! The marker and the reads of the repair of photo positions whose hemisphere was
//! lost (`src/model/gps_repair.rs`, `docs/MAP.md` "Positions of photos read before").

use rusqlite::{OptionalExtension, params};

use super::{super::Result, SqliteLibraryStore};

/// A media whose stored position the file may correct.
#[derive(Debug, Clone, PartialEq)]
pub struct GpsRepairCandidate {
    pub id: String,
    pub name: String,
    pub mimetype: Option<String>,
    pub lat: f64,
    pub long: f64,
}

impl SqliteLibraryStore {
    /// The id of the last media the repair checked (empty before the first), `None`
    /// once the repair is done for this library or it never needed one.
    pub async fn gps_repair_cursor(&self) -> Result<Option<String>> {
        let cursor = self
            .connection
            .call(|conn| {
                Ok(conn
                    .query_row("SELECT after FROM gps_repair_pending LIMIT 1", [], |row| {
                        row.get(0)
                    })
                    .optional()?)
            })
            .await?;
        Ok(cursor)
    }

    /// Up to `limit` medias after `after` (by id) with a position a lost hemisphere
    /// could have made: a positive latitude or longitude. Both negative was never read
    /// from such a file.
    pub async fn gps_repair_candidates(
        &self,
        after: String,
        limit: usize,
    ) -> Result<Vec<GpsRepairCandidate>> {
        let candidates = self
            .connection
            .call(move |conn| {
                let mut query = conn.prepare(
                    "SELECT id, name, mimetype, lat, long FROM medias
                     WHERE id > ?1 AND lat IS NOT NULL AND long IS NOT NULL
                       AND (lat > 0 OR long > 0) AND type IS NOT 'video'
                     ORDER BY id LIMIT ?2",
                )?;
                let rows = query.query_map(params![after, limit as i64], |row| {
                    Ok(GpsRepairCandidate {
                        id: row.get(0)?,
                        name: row.get::<_, Option<String>>(1)?.unwrap_or_default(),
                        mimetype: row.get(2)?,
                        lat: row.get(3)?,
                        long: row.get(4)?,
                    })
                })?;
                Ok(rows.collect::<std::result::Result<Vec<_>, _>>()?)
            })
            .await?;
        Ok(candidates)
    }

    /// Records the last media checked, so that the repair resumes after it.
    pub async fn set_gps_repair_cursor(&self, after: String) -> Result<()> {
        self.connection
            .call(move |conn| {
                conn.execute("UPDATE gps_repair_pending SET after = ?1", [after])?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// The repair of this library is done: it never runs again.
    pub async fn finish_gps_repair(&self) -> Result<()> {
        self.connection
            .call(|conn| {
                conn.execute("DELETE FROM gps_repair_pending", [])?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// Stores the corrected position of a media, only while it still has the position
    /// the repair read: one changed meanwhile (a person, an app) is left as it is.
    /// Its `modified` moves forward. Returns whether it was written.
    pub async fn correct_media_position(
        &self,
        id: String,
        read: (f64, f64),
        corrected: (f64, f64),
    ) -> Result<bool> {
        let written = self
            .connection
            .call(move |conn| {
                Ok(conn.execute(
                    "UPDATE medias SET lat = ?1, long = ?2 WHERE id = ?3 AND lat = ?4 AND long = ?5",
                    params![corrected.0, corrected.1, id, read.0, read.1],
                )? > 0)
            })
            .await?;
        Ok(written)
    }
}

#[cfg(test)]
impl SqliteLibraryStore {
    /// Runs SQL on the library database, for tests of other modules.
    pub(crate) async fn execute_test_batch(&self, sql: String) {
        self.connection
            .call(move |conn| {
                conn.execute_batch(&sql)?;
                Ok(())
            })
            .await
            .unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn store() -> SqliteLibraryStore {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        SqliteLibraryStore::new(connection).await.unwrap()
    }

    #[tokio::test]
    async fn a_new_library_needs_no_repair() {
        assert_eq!(store().await.gps_repair_cursor().await.unwrap(), None);
    }

    #[tokio::test]
    async fn candidates_resume_after_the_cursor_and_skip_what_cannot_be_wrong() {
        let store = store().await;
        store
            .connection
            .call(|conn| {
                conn.execute_batch(
                    "INSERT INTO gps_repair_pending (after) VALUES ('');
                     INSERT INTO medias (id, name, type, mimetype, lat, long, modified) VALUES
                         ('a', 'a.jpg', 'photo', 'image/jpeg', 46.5, 1.8, 1),
                         ('b', 'b.jpg', 'photo', 'image/jpeg', -33.8, -70.6, 1),
                         ('c', 'c.mp4', 'video', 'video/mp4', 46.5, 1.8, 1),
                         ('d', 'd.heic', 'photo', 'image/heic', 46.5, -1.8, 1),
                         ('e', 'e.jpg', 'photo', 'image/jpeg', NULL, NULL, 1),
                         ('f', 'f.jpg', NULL, NULL, -1.0, 2.0, 1);",
                )?;
                Ok(())
            })
            .await
            .unwrap();
        assert_eq!(
            store.gps_repair_cursor().await.unwrap().as_deref(),
            Some("")
        );

        let ids = |candidates: Vec<GpsRepairCandidate>| {
            candidates.into_iter().map(|c| c.id).collect::<Vec<_>>()
        };
        let first = store.gps_repair_candidates(String::new(), 2).await.unwrap();
        assert_eq!(ids(first), ["a", "d"]);
        store.set_gps_repair_cursor("d".into()).await.unwrap();
        let cursor = store.gps_repair_cursor().await.unwrap().unwrap();
        assert_eq!(
            ids(store.gps_repair_candidates(cursor, 2).await.unwrap()),
            ["f"]
        );

        // Only the position read is corrected, and the media's modified moves.
        assert!(
            !store
                .correct_media_position("d".into(), (46.5, 1.8), (46.5, -1.8))
                .await
                .unwrap()
        );
        assert!(
            store
                .correct_media_position("a".into(), (46.5, 1.8), (46.5, -1.8))
                .await
                .unwrap()
        );
        let (lat, long, modified): (f64, f64, i64) = store
            .connection
            .call(|conn| {
                Ok(conn.query_row(
                    "SELECT lat, long, modified FROM medias WHERE id = 'a'",
                    [],
                    |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                )?)
            })
            .await
            .unwrap();
        assert_eq!((lat, long), (46.5, -1.8));
        assert!(modified > 1);

        store.finish_gps_repair().await.unwrap();
        assert_eq!(store.gps_repair_cursor().await.unwrap(), None);
    }
}
