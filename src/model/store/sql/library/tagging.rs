//! What each image classification model did to each media of the library, and the
//! settings of a model in the library (its start date). See `docs/TAGGING.md`
//! "The tagging pass".

use rusqlite::{OptionalExtension, params};

use super::{Result, SqliteLibraryStore};
use crate::tools::get_time;

pub use crate::domain::tagging::MediaTaggingCounts;

/// The version of the rows written for the medias a library held when tagging started
/// to be tracked: they were tagged at import. Done, whatever the model's version.
pub const LEGACY_VERSION: &str = "legacy";

/// Medias a model can tag: photos and videos.
const TAGGABLE_TYPES: &str = "('photo', 'video')";

/// Condition on `media_tagging t` of a row saying the model `?1` tagged the media in
/// its version `?2`. A legacy row is done whatever the version.
const DONE: &str = "t.version IN (?2, 'legacy')";

/// The start date of the model `?1` in the library, NULL when it has none.
const START: &str = "(SELECT s.start FROM tagging_models s WHERE s.model = ?1)";

/// Condition on `medias m` for the medias a pass of the model `?1` in its version `?2`
/// still has to tag, with `?3` max attempts and `?4` retry-failed-before (ms).
fn pending_filter() -> String {
    format!(
        "m.type IN {TAGGABLE_TYPES}
         AND ({START} IS NULL OR ifnull(m.added, 0) > {START})
         AND NOT EXISTS (SELECT 1 FROM media_tagging t
              WHERE t.media_ref = m.id AND t.model = ?1
                AND ({DONE}
                  OR (t.attempt_version = ?2 AND (t.attempts >= ?3 OR t.attempted >= ?4))))"
    )
}

impl SqliteLibraryStore {
    /// Once per library, on its first start with this version: records the medias it
    /// holds as tagged by `models` (plugin paths), the models assigned to it then, with
    /// the version [`LEGACY_VERSION`]. Returns the rows written, `None` when the library
    /// had nothing to record (created since, or already done). Never runs twice: the
    /// marker of migration 072 is removed in the same transaction.
    pub async fn apply_tagging_legacy(&self, models: Vec<String>) -> Result<Option<usize>> {
        let now = get_time().as_millis() as i64;
        let written = self
            .connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                let pending: bool = tx.query_row(
                    "SELECT EXISTS (SELECT 1 FROM tagging_legacy_pending)",
                    [],
                    |row| row.get(0),
                )?;
                if !pending {
                    return Ok(None);
                }
                let mut written = 0;
                {
                    let mut insert = tx.prepare(&format!(
                        "INSERT OR IGNORE INTO media_tagging (media_ref, model, version, tagged)
                         SELECT id, ?1, ?2, ?3 FROM medias WHERE type IN {TAGGABLE_TYPES}"
                    ))?;
                    for model in &models {
                        written += insert.execute(params![model, LEGACY_VERSION, now])?;
                    }
                }
                tx.execute("DELETE FROM tagging_legacy_pending", [])?;
                tx.commit()?;
                Ok(Some(written))
            })
            .await?;
        Ok(written)
    }

    /// Records that `model` in `version` tagged the media, forgetting its failures.
    /// Returns false, writing nothing, when the media no longer exists.
    pub async fn mark_media_tagged(
        &self,
        media_id: String,
        model: String,
        version: String,
    ) -> Result<bool> {
        let now = get_time().as_millis() as i64;
        let written = self
            .connection
            .call(move |conn| {
                Ok(conn.execute(
                    "INSERT INTO media_tagging (media_ref, model, version, tagged)
                     SELECT ?1, ?2, ?3, ?4 WHERE EXISTS (SELECT 1 FROM medias WHERE id = ?1)
                     ON CONFLICT (media_ref, model) DO UPDATE SET version = excluded.version,
                        tagged = excluded.tagged, attempts = 0, attempt_version = NULL,
                        error = NULL, attempted = NULL",
                    params![media_id, model, version, now],
                )?)
            })
            .await?;
        Ok(written > 0)
    }

    /// Records a failed attempt of `model` in `version` on the media. Attempts made with
    /// another version are forgotten. Returns the attempts so far, 0 when the media no
    /// longer exists (nothing is recorded then). A done row stays done.
    pub async fn mark_media_tagging_error(
        &self,
        media_id: String,
        model: String,
        version: String,
        error: String,
    ) -> Result<u32> {
        let now = get_time().as_millis() as i64;
        let attempts = self
            .connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                tx.execute(
                    "INSERT INTO media_tagging (media_ref, model, attempts, attempt_version, error, attempted)
                     SELECT ?1, ?2, 1, ?3, ?4, ?5 WHERE EXISTS (SELECT 1 FROM medias WHERE id = ?1)
                     ON CONFLICT (media_ref, model) DO UPDATE SET
                        attempts = CASE WHEN attempt_version = excluded.attempt_version
                            THEN attempts + 1 ELSE 1 END,
                        attempt_version = excluded.attempt_version,
                        error = excluded.error, attempted = excluded.attempted",
                    params![media_id, model, version, error, now],
                )?;
                let attempts = tx
                    .query_row(
                        "SELECT attempts FROM media_tagging WHERE media_ref = ? AND model = ?",
                        params![media_id, model],
                        |row| row.get::<_, u32>(0),
                    )
                    .optional()?
                    .unwrap_or(0);
                tx.commit()?;
                Ok(attempts)
            })
            .await?;
        Ok(attempts)
    }

    /// The medias a pass of `model` in `version` still has to tag, newest first: no row
    /// saying it tagged them in that version (or a legacy one), added after its start
    /// date when it has one, and not given up on. This is the work queue.
    ///
    /// A media that failed is offered again until it reaches `max_attempts`, but not
    /// before `retry_failed_before` (ms), so one pass tries it at most once. It comes
    /// after the medias that never failed.
    pub async fn get_medias_pending_tagging(
        &self,
        model: String,
        version: String,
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
                     ORDER BY EXISTS (SELECT 1 FROM media_tagging f
                            WHERE f.media_ref = m.id AND f.model = ?1
                              AND f.attempt_version = ?2 AND f.attempts > 0),
                        m.added DESC, m.id LIMIT ?5",
                    pending_filter()
                ))?;
                let rows = stmt.query_map(
                    params![model, version, max_attempts, retry_failed_before, limit],
                    |row| row.get::<_, String>(0),
                )?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        Ok(res)
    }

    /// How many medias `get_medias_pending_tagging` still offers, with the same
    /// arguments: what is left of a pass.
    pub async fn count_medias_pending_tagging(
        &self,
        model: String,
        version: String,
        max_attempts: u32,
        retry_failed_before: i64,
    ) -> Result<u64> {
        let res = self
            .connection
            .call(move |conn| {
                Ok(conn.query_row(
                    &format!("SELECT COUNT(*) FROM medias m WHERE {}", pending_filter()),
                    params![model, version, max_attempts, retry_failed_before],
                    |row| row.get::<_, u64>(0),
                )?)
            })
            .await?;
        Ok(res)
    }

    /// What `model` in `version` did on the library's photos and videos.
    pub async fn count_media_tagging(
        &self,
        model: String,
        version: String,
        max_attempts: u32,
    ) -> Result<MediaTaggingCounts> {
        let res = self
            .connection
            .call(move |conn| {
                Ok(conn.query_row(
                    &format!(
                        "SELECT COUNT(*), COALESCE(SUM(done), 0), COALESCE(SUM(skipped), 0),
                            COALESCE(SUM(failed), 0)
                         FROM (SELECT done,
                                NOT done AND start IS NOT NULL AND ifnull(added, 0) <= start AS skipped,
                                NOT done AND NOT (start IS NOT NULL AND ifnull(added, 0) <= start)
                                    AND failed AS failed
                            FROM (SELECT m.added AS added, {START} AS start,
                                    EXISTS (SELECT 1 FROM media_tagging t
                                        WHERE t.media_ref = m.id AND t.model = ?1 AND {DONE}) AS done,
                                    EXISTS (SELECT 1 FROM media_tagging t
                                        WHERE t.media_ref = m.id AND t.model = ?1
                                          AND t.attempt_version = ?2 AND t.attempts >= ?3) AS failed
                                FROM medias m WHERE m.type IN {TAGGABLE_TYPES}))"
                    ),
                    params![model, version, max_attempts],
                    |row| {
                        let total: u64 = row.get(0)?;
                        let done: u64 = row.get(1)?;
                        let skipped: u64 = row.get(2)?;
                        let failed: u64 = row.get(3)?;
                        Ok(MediaTaggingCounts {
                            total,
                            done,
                            pending: total.saturating_sub(done + skipped + failed),
                            failed,
                            skipped,
                        })
                    },
                )?)
            })
            .await?;
        Ok(res)
    }

    /// Forgets the failures of `model`, so the medias given up on are tried again.
    pub async fn clear_media_tagging_errors(&self, model: String) -> Result<()> {
        self.connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                tx.execute(
                    "DELETE FROM media_tagging WHERE model = ?1 AND version IS NULL",
                    params![model],
                )?;
                // Only the rows with a failure: the done ones are left untouched.
                tx.execute(
                    "UPDATE media_tagging SET attempts = 0, attempt_version = NULL, error = NULL,
                        attempted = NULL WHERE model = ?1 AND (attempts != 0
                        OR attempt_version IS NOT NULL OR error IS NOT NULL
                        OR attempted IS NOT NULL)",
                    params![model],
                )?;
                tx.commit()?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// The start date (ms) of `model` in the library: only medias added after it are
    /// tagged by it. `None`: every media.
    pub async fn get_tagging_start(&self, model: String) -> Result<Option<i64>> {
        let res = self
            .connection
            .call(move |conn| {
                Ok(conn
                    .query_row(
                        "SELECT start FROM tagging_models WHERE model = ?",
                        params![model],
                        |row| row.get::<_, Option<i64>>(0),
                    )
                    .optional()?
                    .flatten())
            })
            .await?;
        Ok(res)
    }

    /// Sets or clears (`None`: every media) the start date of `model` in the library.
    pub async fn set_tagging_start(&self, model: String, start: Option<i64>) -> Result<()> {
        self.connection
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO tagging_models (model, start) VALUES (?1, ?2)
                     ON CONFLICT (model) DO UPDATE SET start = excluded.start",
                    params![model, start],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::RwLock};

    use rs_plugin_common_interfaces::PluginType;

    use super::*;
    use crate::{
        domain::{
            media::{FileType, MediaForAdd, MediaForAddExt},
            plugin::{PluginForAdd, PluginForInsert},
        },
        model::store::{SqliteStore, sql::migrate_database},
    };

    async fn library_store() -> SqliteLibraryStore {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        SqliteLibraryStore::new(connection).await.unwrap()
    }

    async fn add_media(store: &SqliteLibraryStore, id: &str, kind: FileType, added: i64) {
        store
            .add_media(
                MediaForAdd {
                    name: format!("{id}.file"),
                    kind,
                    ..Default::default()
                }
                .into_insert_with_id(id.to_string()),
            )
            .await
            .unwrap();
        let id = id.to_string();
        store
            .connection
            .call(move |conn| {
                conn.execute(
                    "UPDATE medias SET added = ? WHERE id = ?",
                    params![added, id],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn pending(store: &SqliteLibraryStore, model: &str, version: &str) -> Vec<String> {
        let mut ids = store
            .get_medias_pending_tagging(model.into(), version.into(), 3, i64::MAX, 100)
            .await
            .unwrap();
        ids.sort();
        ids
    }

    /// Brings a library database back to version 71 holding medias, as a library that
    /// existed before tagging was tracked.
    async fn library_at_version_71() -> SqliteLibraryStore {
        let store = library_store().await;
        add_media(&store, "photo", FileType::Photo, 1).await;
        add_media(&store, "video", FileType::Video, 2).await;
        add_media(&store, "album", FileType::Album, 3).await;
        store
            .connection
            .call(|conn| {
                conn.execute_batch(
                    "DROP TRIGGER cleanup_media_tagging;
                     DROP TABLE media_tagging;
                     DROP TABLE tagging_models;
                     DROP TABLE tagging_legacy_pending;
                     PRAGMA user_version = 71;",
                )?;
                Ok(())
            })
            .await
            .unwrap();
        store.migrate().await.unwrap();
        store
    }

    async fn plugin(
        store: &SqliteStore,
        id: &str,
        path: &str,
        kind: PluginType,
        libraries: &[&str],
    ) {
        store
            .add_plugin(PluginForInsert {
                id: id.into(),
                plugin: PluginForAdd {
                    name: id.into(),
                    path: path.into(),
                    capabilities: vec![kind],
                    libraries: libraries.iter().map(|l| l.to_string()).collect(),
                    repo: None,
                    repov: None,
                    version: 1,
                    description: String::new(),
                    credential_type: None,
                    settings: Default::default(),
                    credential: None,
                    params: vec![],
                },
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn the_legacy_step_marks_the_medias_done_for_the_models_assigned_then_once() {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        migrate_database(&connection).await.unwrap();
        let server = SqliteStore {
            server_store: connection,
            libraries_stores: RwLock::new(HashMap::new()),
        };
        plugin(
            &server,
            "wd",
            "wd-v1-4-tags.onnx",
            PluginType::ImageClassification,
            &["lib"],
        )
        .await;
        plugin(
            &server,
            "ram",
            "tagger:ram-plus",
            PluginType::ImageClassification,
            &["lib", "other"],
        )
        .await;
        plugin(
            &server,
            "elsewhere",
            "tagger:wd-v3",
            PluginType::ImageClassification,
            &["other"],
        )
        .await;
        plugin(
            &server,
            "lookup",
            "lookup.wasm",
            PluginType::Lookup,
            &["lib"],
        )
        .await;

        let store = library_at_version_71().await;
        server
            .apply_tagging_legacy("lib", false, &store)
            .await
            .unwrap();
        // Photos and videos, for the two models assigned to the library, as legacy.
        let rows = store
            .connection
            .call(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT media_ref, model, version FROM media_tagging ORDER BY model, media_ref",
                )?;
                let rows = stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await
            .unwrap();
        let expected: Vec<(String, String, String)> = [
            ("photo", "tagger:ram-plus"),
            ("video", "tagger:ram-plus"),
            ("photo", "wd-v1-4-tags.onnx"),
            ("video", "wd-v1-4-tags.onnx"),
        ]
        .into_iter()
        .map(|(media, model)| (media.into(), model.into(), LEGACY_VERSION.into()))
        .collect();
        assert_eq!(rows, expected);
        // Done, the built-in whatever its version, and nothing pending.
        assert!(
            pending(&store, "tagger:ram-plus", "ram-plus/aaaa")
                .await
                .is_empty()
        );
        assert!(
            pending(&store, "wd-v1-4-tags.onnx", "custom")
                .await
                .is_empty()
        );
        // A model assigned only elsewhere has everything to do.
        assert_eq!(
            pending(&store, "tagger:wd-v3", "wd-v3/aaaa").await,
            ["photo", "video"]
        );

        // Never again, on a later start or a model assigned since.
        plugin(
            &server,
            "late",
            "late.onnx",
            PluginType::ImageClassification,
            &["lib"],
        )
        .await;
        assert_eq!(
            store
                .apply_tagging_legacy(vec!["late.onnx".into()])
                .await
                .unwrap(),
            None
        );
        server
            .apply_tagging_legacy("lib", false, &store)
            .await
            .unwrap();
        assert_eq!(
            pending(&store, "late.onnx", "custom").await,
            ["photo", "video"]
        );
        // A crypted library was never tagged: no row, the step only marked done.
        let crypted = library_at_version_71().await;
        server
            .apply_tagging_legacy("lib", true, &crypted)
            .await
            .unwrap();
        assert_eq!(
            pending(&crypted, "wd-v1-4-tags.onnx", "custom").await,
            ["photo", "video"]
        );
        assert_eq!(
            crypted
                .apply_tagging_legacy(vec!["wd-v1-4-tags.onnx".into()])
                .await
                .unwrap(),
            None
        );
        // A library created with this version has nothing to record.
        let new = library_store().await;
        assert_eq!(
            new.apply_tagging_legacy(vec!["wd-v1-4-tags.onnx".into()])
                .await
                .unwrap(),
            None
        );
    }

    #[tokio::test]
    async fn pending_medias_follow_versions_start_dates_and_attempts() {
        let store = library_store().await;
        add_media(&store, "a", FileType::Photo, 100).await;
        add_media(&store, "b", FileType::Video, 200).await;
        add_media(&store, "c", FileType::Photo, 300).await;
        add_media(&store, "album", FileType::Album, 400).await;
        let model = "tagger:wd-v3";

        // No row: every photo and video.
        assert_eq!(pending(&store, model, "v1").await, ["a", "b", "c"]);

        // Tagged in this version: done.
        assert!(
            store
                .mark_media_tagged("a".into(), model.into(), "v1".into())
                .await
                .unwrap()
        );
        assert_eq!(pending(&store, model, "v1").await, ["b", "c"]);
        // Another version (a built-in upgraded): pending again.
        assert_eq!(pending(&store, model, "v2").await, ["a", "b", "c"]);
        // A media deleted meanwhile is not recorded.
        assert!(
            !store
                .mark_media_tagged("gone".into(), model.into(), "v1".into())
                .await
                .unwrap()
        );

        // A start date: only medias added after it.
        store
            .set_tagging_start(model.into(), Some(200))
            .await
            .unwrap();
        assert_eq!(
            store.get_tagging_start(model.into()).await.unwrap(),
            Some(200)
        );
        assert_eq!(pending(&store, model, "v1").await, ["c"]);
        let counts = store
            .count_media_tagging(model.into(), "v1".into(), 3)
            .await
            .unwrap();
        assert_eq!(
            (
                counts.total,
                counts.done,
                counts.pending,
                counts.failed,
                counts.skipped
            ),
            (3, 1, 1, 0, 1)
        );
        // Cleared: the older medias too.
        store.set_tagging_start(model.into(), None).await.unwrap();
        assert_eq!(store.get_tagging_start(model.into()).await.unwrap(), None);
        assert_eq!(pending(&store, model, "v1").await, ["b", "c"]);

        // Attempts: tried once per pass, given up on after 3 of this version.
        for attempt in 1..=3 {
            let attempts = store
                .mark_media_tagging_error("b".into(), model.into(), "v1".into(), "broken".into())
                .await
                .unwrap();
            assert_eq!(attempts, attempt);
            // Not again in the pass that failed it (started before the failure).
            let in_pass = store
                .get_medias_pending_tagging(model.into(), "v1".into(), 3, 0, 100)
                .await
                .unwrap();
            assert_eq!(in_pass, ["c"]);
        }
        assert_eq!(pending(&store, model, "v1").await, ["c"]);
        let counts = store
            .count_media_tagging(model.into(), "v1".into(), 3)
            .await
            .unwrap();
        assert_eq!((counts.done, counts.pending, counts.failed), (1, 1, 1));
        // A new version starts its attempts again.
        assert_eq!(pending(&store, model, "v2").await, ["a", "b", "c"]);
        assert_eq!(
            store
                .mark_media_tagging_error("b".into(), model.into(), "v2".into(), "broken".into())
                .await
                .unwrap(),
            1
        );
        // Forgotten failures: offered again; a success forgets them too.
        store
            .clear_media_tagging_errors(model.into())
            .await
            .unwrap();
        assert_eq!(pending(&store, model, "v1").await, ["b", "c"]);
        store
            .mark_media_tagging_error("c".into(), model.into(), "v1".into(), "x".into())
            .await
            .unwrap();
        store
            .mark_media_tagged("c".into(), model.into(), "v1".into())
            .await
            .unwrap();
        assert_eq!(pending(&store, model, "v1").await, ["b"]);
        // Medias that failed come after the others.
        add_media(&store, "d", FileType::Photo, 50).await;
        store
            .mark_media_tagging_error("b".into(), model.into(), "v1".into(), "x".into())
            .await
            .unwrap();
        let order = store
            .get_medias_pending_tagging(model.into(), "v1".into(), 3, i64::MAX, 100)
            .await
            .unwrap();
        assert_eq!(order, ["d", "b"]);

        // Deleting a media deletes its rows.
        store.remove_media("a".to_string()).await.unwrap();
        let counts = store
            .count_media_tagging(model.into(), "v1".into(), 3)
            .await
            .unwrap();
        assert_eq!((counts.total, counts.done), (3, 1));
    }
}
