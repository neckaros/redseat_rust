use crate::domain::media::MediaForAddExt;
use std::collections::HashMap;

use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::{Result, SqliteLibraryStore};
use crate::tools::get_time;

/// Medias an embedder can process: photos and videos.
const EMBEDDABLE_TYPES: &str = "('photo', 'video')";

/// Condition on `medias m` for the medias a pass still has to embed, with the
/// parameters `?1` embedder, `?2` max attempts and `?3` retry-failed-before (ms).
fn pending_filter() -> String {
    format!(
        "m.type IN {EMBEDDABLE_TYPES}
         AND NOT EXISTS (SELECT 1 FROM media_embeddings e
              WHERE e.media_ref = m.id AND e.embedder = ?1)
         AND NOT EXISTS (SELECT 1 FROM media_embedding_errors f
              WHERE f.media_ref = m.id AND f.embedder = ?1
                AND (f.attempts >= ?2 OR f.modified >= ?3))"
    )
}

pub use crate::domain::embedding::MediaEmbeddingCounts;

impl SqliteLibraryStore {
    /// Stores the vector of a media for an embedder and forgets its earlier failures.
    ///
    /// Returns false, writing nothing, when the media no longer exists: it can be
    /// deleted while its vector is computed, after the delete trigger has run.
    pub async fn add_media_embedding(
        &self,
        media_id: String,
        embedder: String,
        embedding: Vec<u8>,
    ) -> Result<bool> {
        let written = self
            .connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                let written = tx.execute(
                    "INSERT OR REPLACE INTO media_embeddings (media_ref, embedder, embedding)
                     SELECT ?1, ?2, ?3 WHERE EXISTS (SELECT 1 FROM medias WHERE id = ?1)",
                    params![media_id, embedder, embedding],
                )?;
                tx.execute(
                    "DELETE FROM media_embedding_errors WHERE media_ref = ? AND embedder = ?",
                    params![media_id, embedder],
                )?;
                tx.commit()?;
                Ok(written > 0)
            })
            .await?;
        Ok(written)
    }

    pub async fn get_media_embedding(
        &self,
        media_id: String,
        embedder: String,
    ) -> Result<Option<Vec<u8>>> {
        let res = self
            .connection
            .call(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT embedding FROM media_embeddings WHERE media_ref = ? AND embedder = ?",
                        params![media_id, embedder],
                        |row| row.get::<_, Vec<u8>>(0),
                    )
                    .optional()?)
            })
            .await?;
        Ok(res)
    }

    pub async fn remove_media_embedding(&self, media_id: String, embedder: String) -> Result<()> {
        self.connection
            .call(move |conn| {
                conn.execute(
                    "DELETE FROM media_embeddings WHERE media_ref = ? AND embedder = ?",
                    params![media_id, embedder],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// All vectors of an embedder as `(media ids, concatenated prefixes)`: the first
    /// `prefix` bytes of each vector, in id order. Shorter rows are skipped.
    pub async fn get_media_embedding_prefixes(
        &self,
        embedder: String,
        prefix: usize,
    ) -> Result<(Vec<String>, Vec<u8>)> {
        let res = self
            .connection
            .call(move |conn| {
                let count: usize = conn.query_row(
                    "SELECT COUNT(*) FROM media_embeddings WHERE embedder = ?",
                    params![embedder],
                    |row| row.get(0),
                )?;
                let mut ids = Vec::with_capacity(count);
                let mut data = Vec::with_capacity(count * prefix);
                let mut stmt = conn.prepare(
                    "SELECT media_ref, embedding FROM media_embeddings WHERE embedder = ?",
                )?;
                let mut rows = stmt.query(params![embedder])?;
                while let Some(row) = rows.next()? {
                    let embedding = row.get_ref(1)?.as_blob().map_err(rusqlite::Error::from)?;
                    if let Some(embedding) = embedding.get(..prefix) {
                        ids.push(row.get::<_, String>(0)?);
                        data.extend_from_slice(embedding);
                    }
                }
                Ok((ids, data))
            })
            .await?;
        Ok(res)
    }

    /// The first `prefix` bytes of the vectors of these medias for an embedder, by
    /// media id. Medias with no vector, or a shorter one, are left out.
    pub async fn get_media_embedding_prefixes_of(
        &self,
        embedder: String,
        media_ids: Vec<String>,
        prefix: usize,
    ) -> Result<HashMap<String, Vec<u8>>> {
        if media_ids.is_empty() {
            return Ok(HashMap::new());
        }
        let media_ids = serde_json::json!(media_ids);
        let prefix = prefix as i64;
        let res = self
            .connection
            .call(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT e.media_ref, substr(e.embedding, 1, ?3)
                     FROM json_each(?2) requested
                     JOIN media_embeddings e
                       ON e.media_ref = requested.value AND e.embedder = ?1
                     WHERE length(e.embedding) >= ?3",
                )?;
                let rows = stmt.query_map(params![embedder, media_ids, prefix], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
                })?;
                Ok(rows.collect::<rusqlite::Result<HashMap<_, _>>>()?)
            })
            .await?;
        Ok(res)
    }

    /// Photos and videos with no vector for `embedder`, newest first. This is the
    /// work queue: anything that embeds medias claims its work here.
    ///
    /// A media that failed is offered again until it reaches `max_attempts`, but
    /// not before `retry_failed_before` (ms), so one pass tries it at most once.
    /// It comes after the medias that never failed: a pass that stops on failures
    /// in a row must not stop on its retries, with new medias waiting behind them.
    pub async fn get_medias_pending_embedding(
        &self,
        embedder: String,
        max_attempts: u32,
        retry_failed_before: i64,
        limit: usize,
    ) -> Result<Vec<String>> {
        let limit = limit as i64;
        let res = self
            .connection
            .call(move |conn| {
                let mut stmt = conn.prepare(&format!(
                    "SELECT m.id FROM medias m WHERE {}
                     ORDER BY EXISTS (SELECT 1 FROM media_embedding_errors f
                            WHERE f.media_ref = m.id AND f.embedder = ?1),
                        m.added DESC, m.id LIMIT ?4",
                    pending_filter()
                ))?;
                let rows = stmt.query_map(
                    params![embedder, max_attempts, retry_failed_before, limit],
                    |row| row.get::<_, String>(0),
                )?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        Ok(res)
    }

    /// How many medias `get_medias_pending_embedding` still offers, with the same
    /// arguments: what is left of a pass.
    pub async fn count_medias_pending_embedding(
        &self,
        embedder: String,
        max_attempts: u32,
        retry_failed_before: i64,
    ) -> Result<u64> {
        let res = self
            .connection
            .call(move |conn| {
                Ok(conn.query_row(
                    &format!("SELECT COUNT(*) FROM medias m WHERE {}", pending_filter()),
                    params![embedder, max_attempts, retry_failed_before],
                    |row| row.get::<_, u64>(0),
                )?)
            })
            .await?;
        Ok(res)
    }

    pub async fn count_media_embeddings(
        &self,
        embedder: String,
        max_attempts: u32,
    ) -> Result<MediaEmbeddingCounts> {
        let res = self
            .connection
            .call(move |conn| {
                let counts = conn.query_row(
                    &format!(
                        "SELECT COUNT(*),
                            COALESCE(SUM(EXISTS (SELECT 1 FROM media_embeddings e
                                WHERE e.media_ref = m.id AND e.embedder = ?1)), 0),
                            COALESCE(SUM(EXISTS (SELECT 1 FROM media_embedding_errors f
                                WHERE f.media_ref = m.id AND f.embedder = ?1 AND f.attempts >= ?2)
                              AND NOT EXISTS (SELECT 1 FROM media_embeddings e
                                WHERE e.media_ref = m.id AND e.embedder = ?1)), 0)
                         FROM medias m WHERE m.type IN {EMBEDDABLE_TYPES}"
                    ),
                    params![embedder, max_attempts],
                    |row| {
                        let total: u64 = row.get(0)?;
                        let embedded: u64 = row.get(1)?;
                        let failed: u64 = row.get(2)?;
                        Ok(MediaEmbeddingCounts {
                            total,
                            embedded,
                            pending: total.saturating_sub(embedded + failed),
                            failed,
                        })
                    },
                )?;
                Ok(counts)
            })
            .await?;
        Ok(res)
    }

    /// Records a failed attempt. Returns the number of attempts so far, 0 when the
    /// media no longer exists (nothing is recorded then).
    pub async fn mark_media_embedding_error(
        &self,
        media_id: String,
        embedder: String,
        error: String,
    ) -> Result<u32> {
        let now = get_time().as_millis() as i64;
        let res = self
            .connection
            .call(move |conn| {
                let attempts = conn
                    .query_row(
                        "INSERT INTO media_embedding_errors (media_ref, embedder, error, attempts, modified)
                         SELECT ?1, ?2, ?3, 1, ?4 WHERE EXISTS (SELECT 1 FROM medias WHERE id = ?1)
                         ON CONFLICT (media_ref, embedder) DO UPDATE SET
                            error = excluded.error, attempts = attempts + 1, modified = excluded.modified
                         RETURNING attempts",
                        params![media_id, embedder, error, now],
                        |row| row.get::<_, u32>(0),
                    )
                    .optional()?;
                Ok(attempts.unwrap_or(0))
            })
            .await?;
        Ok(res)
    }

    /// Lets failed medias be tried again from scratch.
    pub async fn clear_media_embedding_errors(&self, embedder: String) -> Result<usize> {
        let res = self
            .connection
            .call(move |conn| {
                Ok(conn.execute(
                    "DELETE FROM media_embedding_errors WHERE embedder = ?",
                    params![embedder],
                )?)
            })
            .await?;
        Ok(res)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::media::{FileType, MediaForAdd};

    const EMBEDDER: &str = "test-embedder/v1";
    const MAX_ATTEMPTS: u32 = 2;

    async fn store_with_medias() -> SqliteLibraryStore {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        for (id, kind) in [
            ("photo-1", FileType::Photo),
            ("photo-2", FileType::Photo),
            ("video-1", FileType::Video),
            ("archive-1", FileType::Archive),
        ] {
            store
                .add_media(
                    MediaForAdd {
                        name: id.to_string(),
                        kind,
                        ..Default::default()
                    }
                    .into_insert_with_id(id.to_string()),
                )
                .await
                .unwrap();
        }
        store
    }

    async fn pending(store: &SqliteLibraryStore, retry_failed_before: i64) -> Vec<String> {
        let mut ids = store
            .get_medias_pending_embedding(
                EMBEDDER.to_string(),
                MAX_ATTEMPTS,
                retry_failed_before,
                10,
            )
            .await
            .unwrap();
        // The count of what is left always agrees with the list.
        let left = store
            .count_medias_pending_embedding(EMBEDDER.to_string(), MAX_ATTEMPTS, retry_failed_before)
            .await
            .unwrap();
        assert_eq!(left, ids.len() as u64);
        ids.sort();
        ids
    }

    async fn counts(store: &SqliteLibraryStore) -> MediaEmbeddingCounts {
        store
            .count_media_embeddings(EMBEDDER.to_string(), MAX_ATTEMPTS)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn migration_creates_embedding_tables() {
        let store = store_with_medias().await;
        let tables: Vec<String> = store
            .connection
            .call(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT name FROM sqlite_master WHERE name LIKE 'media_embedding%' ORDER BY name",
                )?;
                let rows = stmt.query_map([], |row| row.get(0))?;
                Ok(rows.collect::<rusqlite::Result<Vec<String>>>()?)
            })
            .await
            .unwrap();
        assert_eq!(tables, vec!["media_embedding_errors", "media_embeddings"]);
    }

    #[tokio::test]
    async fn pending_lists_photos_and_videos_without_a_vector_for_the_embedder() {
        let store = store_with_medias().await;
        assert_eq!(
            pending(&store, i64::MAX).await,
            vec!["photo-1", "photo-2", "video-1"]
        );
        assert_eq!(
            counts(&store).await,
            MediaEmbeddingCounts {
                total: 3,
                embedded: 0,
                pending: 3,
                failed: 0
            }
        );

        store
            .add_media_embedding("photo-1".into(), EMBEDDER.into(), vec![1, 2, 3])
            .await
            .unwrap();
        // A vector from another embedder does not make the media done for this one.
        store
            .add_media_embedding("photo-2".into(), "other/v1".into(), vec![9, 9, 9])
            .await
            .unwrap();

        assert_eq!(pending(&store, i64::MAX).await, vec!["photo-2", "video-1"]);
        let limited = store
            .get_medias_pending_embedding(EMBEDDER.into(), MAX_ATTEMPTS, i64::MAX, 1)
            .await
            .unwrap();
        assert_eq!(limited.len(), 1);
        assert_eq!(counts(&store).await.embedded, 1);
        assert_eq!(counts(&store).await.pending, 2);
    }

    #[tokio::test]
    async fn embeddings_roundtrip_and_load_as_prefixes() {
        let store = store_with_medias().await;
        store
            .add_media_embedding("photo-1".into(), EMBEDDER.into(), vec![1, 2, 3, 4])
            .await
            .unwrap();
        store
            .add_media_embedding("video-1".into(), EMBEDDER.into(), vec![255, 6, 7, 8])
            .await
            .unwrap();
        // Replaced, not duplicated.
        store
            .add_media_embedding("photo-1".into(), EMBEDDER.into(), vec![5, 5, 5, 5])
            .await
            .unwrap();
        store
            .add_media_embedding("photo-2".into(), EMBEDDER.into(), vec![1])
            .await
            .unwrap();
        store
            .add_media_embedding("photo-2".into(), "other/v1".into(), vec![9, 9, 9, 9])
            .await
            .unwrap();

        assert_eq!(
            store
                .get_media_embedding("photo-1".into(), EMBEDDER.into())
                .await
                .unwrap(),
            Some(vec![5, 5, 5, 5])
        );
        assert_eq!(
            store
                .get_media_embedding("archive-1".into(), EMBEDDER.into())
                .await
                .unwrap(),
            None
        );

        // The one-byte row is too short for a prefix of 2 and is left out.
        let (ids, data) = store
            .get_media_embedding_prefixes(EMBEDDER.into(), 2)
            .await
            .unwrap();
        assert_eq!(ids, vec!["photo-1", "video-1"]);
        assert_eq!(data, vec![5, 5, 255, 6]);

        store
            .remove_media_embedding("photo-1".into(), EMBEDDER.into())
            .await
            .unwrap();
        let (ids, _) = store
            .get_media_embedding_prefixes(EMBEDDER.into(), 2)
            .await
            .unwrap();
        assert_eq!(ids, vec!["video-1"]);
    }

    #[tokio::test]
    async fn prefixes_of_the_requested_medias() {
        let store = store_with_medias().await;
        for (id, embedder, vector) in [
            ("photo-1", EMBEDDER, vec![1, 2, 3]),
            ("photo-2", EMBEDDER, vec![4]),
            ("video-1", EMBEDDER, vec![255, 6, 7]),
            ("video-1", "other/v1", vec![9, 9, 9]),
        ] {
            store
                .add_media_embedding(id.into(), embedder.into(), vector)
                .await
                .unwrap();
        }
        let ids = ["photo-1", "photo-2", "video-1", "archive-1", "missing"]
            .map(String::from)
            .to_vec();
        let vectors = store
            .get_media_embedding_prefixes_of(EMBEDDER.into(), ids, 2)
            .await
            .unwrap();
        // photo-2 is too short, archive-1 and missing have none, other/v1 is not asked.
        assert_eq!(
            vectors,
            HashMap::from([
                ("photo-1".to_string(), vec![1, 2]),
                ("video-1".to_string(), vec![255, 6]),
            ])
        );
        let none = store
            .get_media_embedding_prefixes_of(EMBEDDER.into(), vec![], 2)
            .await
            .unwrap();
        assert!(none.is_empty());
    }

    #[tokio::test]
    async fn storing_or_removing_a_vector_moves_the_media_forward() {
        async fn modified(store: &SqliteLibraryStore, id: &str) -> i64 {
            store
                .get_media(id, None)
                .await
                .unwrap()
                .unwrap()
                .item
                .modified
                .unwrap()
        }
        let store = store_with_medias().await;
        let added = modified(&store, "photo-1").await;
        let untouched = modified(&store, "photo-2").await;

        store
            .add_media_embedding("photo-1".into(), EMBEDDER.into(), vec![1, 2])
            .await
            .unwrap();
        let stored = modified(&store, "photo-1").await;
        assert!(stored > added);

        // Replaced.
        store
            .add_media_embedding("photo-1".into(), EMBEDDER.into(), vec![3, 4])
            .await
            .unwrap();
        let replaced = modified(&store, "photo-1").await;
        assert!(replaced > stored);

        store
            .remove_media_embedding("photo-1".into(), EMBEDDER.into())
            .await
            .unwrap();
        assert!(modified(&store, "photo-1").await > replaced);
        assert_eq!(modified(&store, "photo-2").await, untouched);
    }

    #[tokio::test]
    async fn failures_are_retried_once_per_pass_then_given_up() {
        let store = store_with_medias().await;
        let pass_1 = get_time().as_millis() as i64;
        let attempts = store
            .mark_media_embedding_error("photo-1".into(), EMBEDDER.into(), "boom".into())
            .await
            .unwrap();
        assert_eq!(attempts, 1);

        // Not offered again during the pass that just failed it...
        assert_eq!(pending(&store, pass_1).await, vec!["photo-2", "video-1"]);
        // ...but still counted as pending, and offered to a later pass.
        assert_eq!(counts(&store).await.pending, 3);
        assert_eq!(counts(&store).await.failed, 0);
        assert_eq!(
            pending(&store, i64::MAX).await,
            vec!["photo-1", "photo-2", "video-1"]
        );

        let attempts = store
            .mark_media_embedding_error("photo-1".into(), EMBEDDER.into(), "boom again".into())
            .await
            .unwrap();
        assert_eq!(attempts, MAX_ATTEMPTS);
        assert_eq!(pending(&store, i64::MAX).await, vec!["photo-2", "video-1"]);
        assert_eq!(
            counts(&store).await,
            MediaEmbeddingCounts {
                total: 3,
                embedded: 0,
                pending: 2,
                failed: 1
            }
        );

        // Failures are per embedder.
        let other = store
            .get_medias_pending_embedding("other/v1".into(), MAX_ATTEMPTS, i64::MAX, 10)
            .await
            .unwrap();
        assert_eq!(other.len(), 3);

        // A success clears the failure.
        store
            .add_media_embedding("photo-1".into(), EMBEDDER.into(), vec![1])
            .await
            .unwrap();
        assert_eq!(
            counts(&store).await,
            MediaEmbeddingCounts {
                total: 3,
                embedded: 1,
                pending: 2,
                failed: 0
            }
        );

        store
            .mark_media_embedding_error("photo-2".into(), EMBEDDER.into(), "boom".into())
            .await
            .unwrap();
        store
            .mark_media_embedding_error("photo-2".into(), EMBEDDER.into(), "boom".into())
            .await
            .unwrap();
        assert_eq!(counts(&store).await.failed, 1);
        assert_eq!(
            store
                .clear_media_embedding_errors(EMBEDDER.into())
                .await
                .unwrap(),
            1
        );
        assert_eq!(pending(&store, i64::MAX).await, vec!["photo-2", "video-1"]);
    }

    #[tokio::test]
    async fn a_media_that_failed_is_offered_after_the_others() {
        let store = store_with_medias().await;
        let queue = |limit| {
            store.get_medias_pending_embedding(EMBEDDER.into(), MAX_ATTEMPTS, i64::MAX, limit)
        };
        let untouched = queue(10).await.unwrap();
        assert_eq!(untouched.len(), 3);

        // Whatever its place in the queue, a media that failed goes to the end.
        for failed in &untouched {
            store
                .mark_media_embedding_error(failed.clone(), EMBEDDER.into(), "boom".into())
                .await
                .unwrap();
            let offered = queue(10).await.unwrap();
            assert_eq!(offered.len(), 3);
            assert_eq!(offered.last(), Some(failed));
            assert_ne!(queue(1).await.unwrap(), vec![failed.clone()]);
            store
                .clear_media_embedding_errors(EMBEDDER.into())
                .await
                .unwrap();
        }

        // A failure with another embedder does not move it.
        store
            .mark_media_embedding_error(untouched[0].clone(), "other/v1".into(), "boom".into())
            .await
            .unwrap();
        assert_eq!(queue(10).await.unwrap(), untouched);
    }

    #[tokio::test]
    async fn deleting_a_media_removes_its_embedding_rows() {
        let store = store_with_medias().await;
        store
            .add_media_embedding("photo-1".into(), EMBEDDER.into(), vec![1, 2])
            .await
            .unwrap();
        store
            .add_media_embedding("photo-2".into(), EMBEDDER.into(), vec![3, 4])
            .await
            .unwrap();
        store
            .mark_media_embedding_error("video-1".into(), EMBEDDER.into(), "boom".into())
            .await
            .unwrap();

        store.remove_media("photo-1".to_string()).await.unwrap();
        store.remove_media("video-1".to_string()).await.unwrap();

        let (ids, _) = store
            .get_media_embedding_prefixes(EMBEDDER.into(), 2)
            .await
            .unwrap();
        assert_eq!(ids, vec!["photo-2"]);
        let errors: u64 = store
            .connection
            .call(|conn| {
                Ok(
                    conn.query_row("SELECT COUNT(*) FROM media_embedding_errors", [], |row| {
                        row.get(0)
                    })?,
                )
            })
            .await
            .unwrap();
        assert_eq!(errors, 0);
        assert_eq!(counts(&store).await.total, 1);
    }

    #[tokio::test]
    async fn nothing_is_written_for_a_media_deleted_meanwhile() {
        let store = store_with_medias().await;
        store.remove_media("photo-1".to_string()).await.unwrap();

        assert!(
            !store
                .add_media_embedding("photo-1".into(), EMBEDDER.into(), vec![1, 2])
                .await
                .unwrap()
        );
        let attempts = store
            .mark_media_embedding_error("photo-1".into(), EMBEDDER.into(), "boom".into())
            .await
            .unwrap();
        assert_eq!(attempts, 0);
        let rows: u64 = store
            .connection
            .call(|conn| {
                Ok(conn.query_row(
                    "SELECT (SELECT COUNT(*) FROM media_embeddings)
                          + (SELECT COUNT(*) FROM media_embedding_errors)",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await
            .unwrap();
        assert_eq!(rows, 0);

        // A media that is still there is written as before.
        assert!(
            store
                .add_media_embedding("photo-2".into(), EMBEDDER.into(), vec![1, 2])
                .await
                .unwrap()
        );
        let attempts = store
            .mark_media_embedding_error("video-1".into(), EMBEDDER.into(), "boom".into())
            .await
            .unwrap();
        assert_eq!(attempts, 1);
    }
}
