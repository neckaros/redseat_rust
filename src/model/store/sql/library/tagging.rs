//! What each image classification model did to each media of the library, and the
//! settings of a model in the library (its start date). See `docs/TAGGING.md`
//! "The tagging pass".

use rusqlite::{OptionalExtension, params};

use super::{Result, SqliteLibraryStore};
use crate::{
    domain::{
        deleted::{RsDeleted, RsDeletedExt},
        tag::Tag,
    },
    tools::get_time,
};

pub use crate::domain::tagging::MediaTaggingCounts;

/// The version of the rows written for the medias a library held when tagging started
/// to be tracked: they were tagged at import. Never outdated.
pub const LEGACY_VERSION: &str = "legacy";

/// Medias a model can tag: photos and videos.
const TAGGABLE_TYPES: &str = "('photo', 'video')";

/// Condition on `media_tagging t` of a row saying the model `?1` tagged the media, in
/// any of its versions: a model that changes does not tag the library again by itself
/// (see `docs/TAGGING.md` "Re-tagging").
const DONE: &str = "t.version IS NOT NULL";

/// Condition on a done `media_tagging t` row of the model in its version `?2`: tagged
/// by an older version. A legacy row is never outdated.
const OUTDATED: &str = "t.version IS NOT NULL AND t.version NOT IN (?2, 'legacy')";

/// The start date of the model `?1` in the library, NULL when it has none.
const START: &str = "(SELECT s.start FROM tagging_models s WHERE s.model = ?1)";

/// Condition on `medias m` for the medias a pass of the model `?1` in its version `?2`
/// still has to tag, with `?3` max attempts and `?4` retry-failed-before (ms). Failures
/// count per version: a new version tries the medias given up on again.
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

/// Condition on `media_tag_mapping mt` of a score given by a model: 2 to 100. None or 1
/// is a person's choice, and nothing else (0, -1) is a model's.
const AI_SCORE: &str = "mt.confidence BETWEEN 2 AND 100";

/// The `otherids` of `tags t` as a JSON array, NULL when they are none or not one (as
/// `get_tag_by_otherids`: `json_each` fails on malformed JSON, the CASE never reaches it).
const OTHERIDS: &str = "CASE WHEN json_valid(t.otherids) THEN
    CASE json_type(t.otherids) WHEN 'array' THEN t.otherids END END";

/// Condition on `tags t`: it holds an id of the model whose prefix is `?1`
/// (`<prefix>:<tag id>`, an exact text element of its `otherids`).
const HAS_MODEL_ID: &str = "EXISTS (SELECT 1 FROM json_each(CASE WHEN json_valid(t.otherids) THEN
    CASE json_type(t.otherids) WHEN 'array' THEN t.otherids END END) e
    WHERE e.type = 'text' AND substr(e.value, 1, length(?1) + 1) = ?1 || ':')";

/// Condition on `tags t`: every id it holds is one of the model whose prefix is `?1`,
/// or it holds none (`otherids` NULL or empty). `otherids` that are not a JSON array
/// (malformed, or another JSON value) may hold anything: never the model's alone.
const ONLY_MODEL_IDS: &str = "(t.otherids IS NULL OR trim(t.otherids) = ''
    OR (json_valid(t.otherids) AND json_type(t.otherids) = 'array'
        AND NOT EXISTS (SELECT 1 FROM json_each(CASE WHEN json_valid(t.otherids) THEN
            CASE json_type(t.otherids) WHEN 'array' THEN t.otherids END END) e
            WHERE e.type != 'text' OR substr(e.value, 1, length(?1) + 1) != ?1 || ':')))";

/// Condition on `tags t`: no media, book, channel, movie or show has it, and no tag is
/// under it. Lists read once per query (only the medias' mappings have an index on
/// their tag), not once per tag.
const UNUSED: &str = "t.id NOT IN (SELECT tag_ref FROM media_tag_mapping WHERE tag_ref IS NOT NULL)
    AND t.id NOT IN (SELECT tag_ref FROM book_tag_mapping)
    AND t.id NOT IN (SELECT tag_ref FROM channel_tag_mapping)
    AND t.id NOT IN (SELECT tag_ref FROM movie_tag_mapping)
    AND t.id NOT IN (SELECT tag_ref FROM serie_tag_mapping)
    AND t.id NOT IN (SELECT parent FROM tags WHERE parent IS NOT NULL)";

const TAG_COLUMNS: &str = "t.id, t.name, t.parent, t.type, t.alt, t.thumb, t.params, t.modified,
    t.added, t.generated, t.path, t.otherids";

/// Condition on `tags t` of the tags whose mappings are a model's: an id of the model
/// whose prefix is `?1`, and none of the prefixes in the JSON array `?2` (the other
/// models assigned to the library: one of them may have given the tag).
fn model_tag_filter() -> String {
    format!(
        "{HAS_MODEL_ID} AND NOT EXISTS (SELECT 1 FROM json_each({OTHERIDS}) e, json_each(?2) o
            WHERE e.type = 'text' AND substr(e.value, 1, length(o.value) + 1) = o.value || ':')"
    )
}

/// Deletes tags found [`UNUSED`] in the same transaction, each with its deletion record
/// (as `add_deleted` writes them). Their delete triggers run as for any tag: with no
/// relation nor child tag, they have nothing to clean (and skip the scan of the tree).
fn delete_unused_tags(tx: &rusqlite::Transaction, tags: &[Tag]) -> rusqlite::Result<()> {
    let mut delete = tx.prepare("DELETE FROM tags WHERE id = ?1")?;
    let mut deleted =
        tx.prepare("INSERT OR REPLACE INTO deleted (type, id, date) VALUES (?, ?, ?)")?;
    for tag in tags {
        delete.execute(params![tag.id])?;
        let record = RsDeleted::tag(tag.id.clone());
        deleted.execute(params![record.kind, record.id, record.date])?;
    }
    Ok(())
}

/// Forgets the failures of `model`, so the medias given up on are tried again.
fn forget_tagging_errors(tx: &rusqlite::Transaction, model: &str) -> rusqlite::Result<()> {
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
    Ok(())
}

/// What removing a model's tags from a library changed.
#[derive(Debug, Default)]
pub struct RemovedModelTags {
    /// The medias that lost tags.
    pub medias: Vec<String>,
    /// The tags deleted, folders last.
    pub tags: Vec<Tag>,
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
    /// saying it tagged them (in any version), added after its start date when it has
    /// one, and not given up on with this version. This is the work queue.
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

    /// What `model`, now in `version`, did on the library's photos and videos: `done` in
    /// any version, `outdated` the done ones of an older version (not legacy).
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
                            COALESCE(SUM(failed), 0), COALESCE(SUM(outdated), 0)
                         FROM (SELECT done, outdated,
                                NOT done AND start IS NOT NULL AND ifnull(added, 0) <= start AS skipped,
                                NOT done AND NOT (start IS NOT NULL AND ifnull(added, 0) <= start)
                                    AND failed AS failed
                            FROM (SELECT m.added AS added, {START} AS start,
                                    EXISTS (SELECT 1 FROM media_tagging t
                                        WHERE t.media_ref = m.id AND t.model = ?1 AND {DONE}) AS done,
                                    EXISTS (SELECT 1 FROM media_tagging t
                                        WHERE t.media_ref = m.id AND t.model = ?1 AND {OUTDATED}) AS outdated,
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
                        let outdated: u64 = row.get(4)?;
                        Ok(MediaTaggingCounts {
                            total,
                            done,
                            outdated,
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
                forget_tagging_errors(&tx, &model)?;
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

    /// Re-tagging: the medias `model`, now in `version`, tagged become pending again.
    /// Only the outdated ones (tagged by an older version, not legacy), or with `all`
    /// every one. A media added before the model's start date is left as it is: the pass
    /// would not take it. The failures of the model are forgotten too, as with
    /// [`Self::clear_media_tagging_errors`]. Returns the medias made pending.
    ///
    /// The ids still among alternative names of the models of `prefixes` (this model and
    /// the others assigned to the library, see `move_model_ai_ids_to_otherids`) move
    /// first, so the tags the model gave before are found and replaced when it tags the
    /// medias again, and the tags another model also gave are known as shared.
    pub async fn reset_media_tagging(
        &self,
        model: String,
        prefixes: Vec<String>,
        version: String,
        all: bool,
    ) -> Result<usize> {
        let reset = self
            .connection
            .call(move |conn| {
                // `?2` is used by the outdated condition only.
                let which = if all {
                    format!("{DONE} AND ?2 IS NOT NULL")
                } else {
                    OUTDATED.to_string()
                };
                let tx = conn.transaction()?;
                let prefixes: Vec<&str> = prefixes.iter().map(String::as_str).collect();
                super::tags::move_model_ai_ids_to_otherids(&tx, &prefixes)?;
                let reset = tx.execute(
                    &format!(
                        "DELETE FROM media_tagging AS t WHERE t.model = ?1 AND {which}
                         AND t.media_ref IN (SELECT m.id FROM medias m
                            WHERE {START} IS NULL OR ifnull(m.added, 0) > {START})"
                    ),
                    params![model, version],
                )?;
                forget_tagging_errors(&tx, &model)?;
                tx.commit()?;
                Ok(reset)
            })
            .await?;
        Ok(reset)
    }

    /// Moves the ids of the models of `prefixes` still among alternative names to
    /// `otherids` (see `move_model_ai_ids_to_otherids`), in one transaction. Returns the
    /// tags changed.
    pub async fn move_model_ai_ids(&self, prefixes: Vec<String>) -> Result<usize> {
        let moved = self
            .connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                let prefixes: Vec<&str> = prefixes.iter().map(String::as_str).collect();
                let moved = super::tags::move_model_ai_ids_to_otherids(&tx, &prefixes)?;
                tx.commit()?;
                Ok(moved)
            })
            .await?;
        Ok(moved)
    }

    /// Before a model writes the tags it sees on a media: takes off the media the tags
    /// it gave it before, so a media tagged again keeps only what the model gives now.
    /// Only a mapping with a model's score (never a person's choice, a confidence of
    /// none or 1), to a tag holding an id of the model (`<prefix>:...`) and none of the
    /// `other_prefixes` (the other models assigned to the library, which may have given
    /// it). Returns the mappings removed.
    pub async fn remove_media_model_tags(
        &self,
        media_id: String,
        prefix: String,
        other_prefixes: Vec<String>,
    ) -> Result<usize> {
        let others = serde_json::to_string(&other_prefixes).unwrap_or_else(|_| "[]".into());
        let removed = self
            .connection
            .call(move |conn| {
                Ok(conn.execute(
                    &format!(
                        "DELETE FROM media_tag_mapping AS mt WHERE mt.media_ref = ?3
                         AND {AI_SCORE} AND EXISTS (SELECT 1 FROM tags t
                            WHERE t.id = mt.tag_ref AND {})",
                        model_tag_filter()
                    ),
                    params![prefix, others, media_id],
                )?)
            })
            .await?;
        Ok(removed)
    }

    /// Takes a model's tags off the library, in one transaction (see `docs/TAGGING.md`
    /// "Removing a model's tags"):
    /// 1. the mappings with a model's score to the tags holding an id of the model
    ///    (`<prefix>:...`) and none of `other_prefixes` (the models still assigned);
    /// 2. the tags left without any media nor other relation that are its AI tags:
    ///    generated (no person edited them), without child tags, holding no id but the
    ///    model's, and carrying one of its ids or sitting in its `folder` (`ai/<folder>`,
    ///    a built-in model); then that folder and `ai` when left empty, generated and
    ///    holding no other id; each tag deleted with its deletion record;
    /// 3. what the model did in the library and its start date.
    pub async fn remove_model_tags(
        &self,
        model: String,
        prefix: String,
        other_prefixes: Vec<String>,
        folder: Option<String>,
    ) -> Result<RemovedModelTags> {
        let others = serde_json::to_string(&other_prefixes).unwrap_or_else(|_| "[]".into());
        let removed = self
            .connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                // Its ids and the other models' still among alternative names (a custom
                // model's, from before ids were kept apart) are found by id below once
                // moved: the model's tags, and the shared ones another model keeps.
                let prefixes: Vec<&str> = std::iter::once(prefix.as_str())
                    .chain(other_prefixes.iter().map(String::as_str))
                    .collect();
                super::tags::move_model_ai_ids_to_otherids(&tx, &prefixes)?;
                // 1. The model's mappings.
                let medias = {
                    let model_tags =
                        format!("SELECT t.id FROM tags t WHERE {}", model_tag_filter());
                    let mut medias = tx.prepare(&format!(
                        "SELECT DISTINCT mt.media_ref FROM media_tag_mapping mt
                         WHERE {AI_SCORE} AND mt.tag_ref IN ({model_tags})"
                    ))?;
                    let medias = medias
                        .query_map(params![prefix, others], |row| row.get::<_, String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    tx.execute(
                        &format!(
                            "DELETE FROM media_tag_mapping AS mt
                             WHERE {AI_SCORE} AND mt.tag_ref IN ({model_tags})"
                        ),
                        params![prefix, others],
                    )?;
                    medias
                };

                // 2. Its tags left empty, then its folder and `ai`.
                let ai = tx
                    .query_row(
                        "SELECT id FROM tags WHERE name = 'ai' COLLATE NOCASE AND parent IS NULL
                         ORDER BY added, id LIMIT 1",
                        [],
                        |row| row.get::<_, String>(0),
                    )
                    .optional()?;
                let folder_id = match (&ai, &folder) {
                    (Some(ai), Some(folder)) => tx
                        .query_row(
                            "SELECT id FROM tags WHERE name = ?1 COLLATE NOCASE AND parent = ?2
                             ORDER BY added, id LIMIT 1",
                            params![folder, ai],
                            |row| row.get::<_, String>(0),
                        )
                        .optional()?,
                    _ => None,
                };
                let mut tags = {
                    let mut empty = tx.prepare(&format!(
                        "SELECT {TAG_COLUMNS} FROM tags t
                         WHERE t.generated = 1 AND {UNUSED} AND {ONLY_MODEL_IDS}
                           AND ({HAS_MODEL_ID} OR (?2 IS NOT NULL AND t.parent = ?2))"
                    ))?;
                    empty
                        .query_map(params![prefix, folder_id], SqliteLibraryStore::row_to_tag)?
                        .collect::<rusqlite::Result<Vec<_>>>()?
                };
                delete_unused_tags(&tx, &tags)?;
                // The folder, then `ai`, when nothing is left in them and they are still
                // the folders the models made: generated (no person edited them) and
                // holding no id but the model's (`ai` may be a person's own folder).
                for folder in [folder_id, ai].into_iter().flatten() {
                    let left: Option<Tag> = tx
                        .query_row(
                            &format!(
                                "SELECT {TAG_COLUMNS} FROM tags t WHERE t.id = ?2
                                 AND t.generated = 1 AND {ONLY_MODEL_IDS} AND {UNUSED}"
                            ),
                            params![prefix, folder],
                            SqliteLibraryStore::row_to_tag,
                        )
                        .optional()?;
                    match left {
                        Some(folder) => {
                            delete_unused_tags(&tx, std::slice::from_ref(&folder))?;
                            tags.push(folder);
                        }
                        None => break,
                    }
                }

                // 3. What it did, and its start date.
                tx.execute("DELETE FROM media_tagging WHERE model = ?1", params![model])?;
                tx.execute(
                    "DELETE FROM tagging_models WHERE model = ?1",
                    params![model],
                )?;
                tx.commit()?;
                Ok(RemovedModelTags { medias, tags })
            })
            .await?;
        Ok(removed)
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
        // Another version (a built-in upgraded): still done, only outdated.
        assert_eq!(pending(&store, model, "v2").await, ["b", "c"]);
        let counts = store
            .count_media_tagging(model.into(), "v2".into(), 3)
            .await
            .unwrap();
        assert_eq!((counts.done, counts.outdated, counts.pending), (1, 1, 2));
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
        assert_eq!(counts.outdated, 0);
        // A new version starts its attempts again.
        assert_eq!(pending(&store, model, "v2").await, ["b", "c"]);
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
    #[tokio::test]
    async fn outdated_medias_are_counted_and_tagged_again_only_when_asked() {
        let store = library_store().await;
        for (id, added) in [
            ("old", 100),
            ("legacy", 200),
            ("current", 300),
            ("new", 400),
        ] {
            add_media(&store, id, FileType::Photo, added).await;
        }
        let model = "tagger:wd-v3";
        for (media, version) in [
            ("old", "v1"),
            ("legacy", LEGACY_VERSION),
            ("current", "v2"),
            ("new", "v1"),
        ] {
            store
                .mark_media_tagged(media.into(), model.into(), version.into())
                .await
                .unwrap();
        }
        // Done in any version; outdated: an older version, never legacy.
        let counts = store
            .count_media_tagging(model.into(), "v2".into(), 3)
            .await
            .unwrap();
        assert_eq!((counts.done, counts.outdated, counts.pending), (4, 2, 0));
        assert!(pending(&store, model, "v2").await.is_empty());

        // Only the outdated ones, and none added before the start date.
        store
            .set_tagging_start(model.into(), Some(150))
            .await
            .unwrap();
        assert_eq!(
            store
                .reset_media_tagging(model.into(), vec!["wd-v3".into()], "v2".into(), false)
                .await
                .unwrap(),
            1
        );
        assert_eq!(pending(&store, model, "v2").await, ["new"]);
        let counts = store
            .count_media_tagging(model.into(), "v2".into(), 3)
            .await
            .unwrap();
        assert_eq!((counts.done, counts.outdated, counts.pending), (3, 1, 1));

        // Every one, legacy and current version included, failures forgotten.
        store
            .mark_media_tagging_error("new".into(), model.into(), "v2".into(), "x".into())
            .await
            .unwrap();
        store.set_tagging_start(model.into(), None).await.unwrap();
        assert_eq!(
            store
                .reset_media_tagging(model.into(), vec!["wd-v3".into()], "v2".into(), true)
                .await
                .unwrap(),
            3
        );
        assert_eq!(
            store
                .get_medias_pending_tagging(model.into(), "v2".into(), 3, 0, 100)
                .await
                .unwrap()
                .len(),
            4
        );
        // Another model's rows are left alone.
        store
            .mark_media_tagged("old".into(), "other.onnx".into(), "custom".into())
            .await
            .unwrap();
        store
            .reset_media_tagging(model.into(), vec!["wd-v3".into()], "v2".into(), true)
            .await
            .unwrap();
        assert!(pending(&store, "other.onnx", "custom").await.len() == 3);
    }

    async fn tag(
        store: &SqliteLibraryStore,
        id: &str,
        parent: Option<&str>,
        generated: bool,
        otherids: &[&str],
    ) {
        store
            .add_tag(crate::model::tags::TagForInsert {
                id: id.into(),
                name: id.into(),
                parent: parent.map(str::to_string),
                generated,
                otherids: (!otherids.is_empty()).then(|| {
                    rs_plugin_common_interfaces::domain::other_ids::OtherIds(
                        otherids.iter().map(|id| id.to_string()).collect(),
                    )
                }),
                ..Default::default()
            })
            .await
            .unwrap();
    }

    async fn map(store: &SqliteLibraryStore, media: &str, tag: &str, confidence: Option<u16>) {
        let (media, tag) = (media.to_string(), tag.to_string());
        store
            .connection
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO media_tag_mapping (media_ref, tag_ref, confidence) VALUES (?, ?, ?)",
                    params![media, tag, confidence],
                )?;
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn mappings(store: &SqliteLibraryStore) -> Vec<(String, String)> {
        store
            .connection
            .call(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT media_ref, tag_ref FROM media_tag_mapping ORDER BY media_ref, tag_ref",
                )?;
                let rows = stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await
            .unwrap()
    }

    async fn tag_ids(store: &SqliteLibraryStore) -> Vec<String> {
        let mut ids: Vec<String> = store
            .get_tags(Default::default())
            .await
            .unwrap()
            .into_iter()
            .map(|tag| tag.id)
            .collect();
        ids.sort();
        ids
    }

    fn pairs(list: &[(&str, &str)]) -> Vec<(String, String)> {
        list.iter()
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect()
    }

    #[tokio::test]
    async fn a_media_tagged_again_loses_only_the_scores_the_model_gave_it() {
        let store = library_store().await;
        add_media(&store, "a", FileType::Photo, 1).await;
        add_media(&store, "b", FileType::Photo, 2).await;
        tag(&store, "dog", None, true, &["wd-v3:1"]).await;
        tag(&store, "merged", None, false, &["wd-v3:2", "wd-v3:3"]).await;
        tag(&store, "shared", None, true, &["wd-v3:4", "ram-plus:4"]).await;
        tag(&store, "chosen", None, true, &["wd-v3:5"]).await;
        tag(&store, "other", None, true, &["ram-plus:6"]).await;
        tag(&store, "near", None, true, &["wd-v3x:7"]).await;
        tag(&store, "mine", None, false, &[]).await;
        for tag in ["dog", "merged", "shared", "other", "near"] {
            map(&store, "a", tag, Some(80)).await;
        }
        map(&store, "a", "chosen", Some(1)).await;
        map(&store, "a", "mine", None).await;
        map(&store, "b", "dog", Some(80)).await;

        let removed = store
            .remove_media_model_tags("a".into(), "wd-v3".into(), vec!["ram-plus".into()])
            .await
            .unwrap();
        assert_eq!(removed, 2);
        // A person's choices, a tag another assigned model may have given, other
        // models' tags (a prefix is matched whole) and other medias stay.
        assert_eq!(
            mappings(&store).await,
            pairs(&[
                ("a", "chosen"),
                ("a", "mine"),
                ("a", "near"),
                ("a", "other"),
                ("a", "shared"),
                ("b", "dog"),
            ])
        );
        // Without the other model assigned, the shared tag goes too.
        assert_eq!(
            store
                .remove_media_model_tags("a".into(), "wd-v3".into(), vec![])
                .await
                .unwrap(),
            1
        );
    }

    #[tokio::test]
    async fn removing_a_builtin_models_tags_keeps_what_people_made_theirs() {
        let store = library_store().await;
        add_media(&store, "a", FileType::Photo, 1).await;
        add_media(&store, "b", FileType::Video, 2).await;
        tag(&store, "AI", None, true, &[]).await;
        tag(&store, "folder", Some("AI"), true, &[]).await;
        // The folder is named after the model.
        store
            .connection
            .call(|conn| {
                conn.execute("UPDATE tags SET name = 'WD-v3' WHERE id = 'folder'", [])?;
                Ok(())
            })
            .await
            .unwrap();
        tag(&store, "dog", Some("folder"), true, &["wd-v3:1"]).await;
        tag(&store, "no-id", Some("folder"), true, &[]).await;
        tag(&store, "edited", Some("folder"), false, &["wd-v3:2"]).await;
        tag(&store, "validated", None, false, &["wd-v3:3"]).await;
        tag(
            &store,
            "shared",
            Some("folder"),
            true,
            &["wd-v3:4", "ram-plus:4"],
        )
        .await;
        tag(
            &store,
            "plugin-id",
            Some("folder"),
            true,
            &["wd-v3:5", "tmdb:5"],
        )
        .await;
        tag(&store, "elsewhere", None, true, &["wd-v3:6"]).await;
        tag(&store, "chosen", Some("folder"), true, &["wd-v3:7"]).await;
        tag(&store, "mine", None, false, &[]).await;
        for (media, tag) in [
            ("a", "dog"),
            ("b", "dog"),
            ("a", "edited"),
            ("a", "validated"),
            ("a", "shared"),
            ("a", "plugin-id"),
        ] {
            map(&store, media, tag, Some(60)).await;
        }
        map(&store, "a", "chosen", None).await;
        map(&store, "b", "mine", Some(1)).await;
        let model = "tagger:wd-v3";
        store
            .mark_media_tagged("a".into(), model.into(), "v1".into())
            .await
            .unwrap();
        store
            .mark_media_tagged("a".into(), "tagger:ram-plus".into(), "v1".into())
            .await
            .unwrap();
        store
            .set_tagging_start(model.into(), Some(10))
            .await
            .unwrap();

        let removed = store
            .remove_model_tags(
                model.into(),
                "wd-v3".into(),
                vec!["ram-plus".into()],
                Some("wd-v3".into()),
            )
            .await
            .unwrap();
        let mut medias = removed.medias.clone();
        medias.sort();
        assert_eq!(medias, ["a", "b"]);
        let mut deleted: Vec<String> = removed.tags.iter().map(|t| t.id.clone()).collect();
        deleted.sort();
        // Empty and generated, with only the model's ids, its own or in its folder.
        assert_eq!(deleted, ["dog", "elsewhere", "no-id"]);
        assert_eq!(
            mappings(&store).await,
            pairs(&[("a", "chosen"), ("a", "shared"), ("b", "mine")])
        );
        // The folder and `ai` still hold tags.
        assert_eq!(
            tag_ids(&store).await,
            [
                "AI",
                "chosen",
                "edited",
                "folder",
                "mine",
                "plugin-id",
                "shared",
                "validated"
            ]
        );
        // What it did and its start date are gone; another model's rows stay.
        assert_eq!(store.get_tagging_start(model.into()).await.unwrap(), None);
        let counts = store
            .count_media_tagging(model.into(), "v1".into(), 3)
            .await
            .unwrap();
        assert_eq!((counts.done, counts.pending), (0, 2));
        assert!(pending(&store, "tagger:ram-plus", "v1").await == ["b"]);

        // Emptied, the folder goes, then `ai`, but not a folder of another model.
        tag(&store, "ram", Some("AI"), true, &[]).await;
        store
            .connection
            .call(|conn| {
                conn.execute(
                    "DELETE FROM tags WHERE id IN ('chosen', 'edited', 'plugin-id', 'shared')",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let removed = store
            .remove_model_tags(model.into(), "wd-v3".into(), vec![], Some("wd-v3".into()))
            .await
            .unwrap();
        assert_eq!(
            removed
                .tags
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["folder"]
        );
        assert_eq!(tag_ids(&store).await, ["AI", "mine", "ram", "validated"]);
        store.remove_tag("ram".into()).await.unwrap();
        let removed = store
            .remove_model_tags(model.into(), "wd-v3".into(), vec![], Some("wd-v3".into()))
            .await
            .unwrap();
        assert_eq!(
            removed
                .tags
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["AI"]
        );
    }

    #[tokio::test]
    async fn removing_a_custom_models_tags_only_takes_tags_with_its_ids() {
        let store = library_store().await;
        add_media(&store, "a", FileType::Photo, 1).await;
        tag(&store, "ai", None, true, &[]).await;
        tag(&store, "dog", Some("ai"), true, &["wd-v1-4-tags:1"]).await;
        tag(&store, "cat", Some("ai"), true, &[]).await;
        map(&store, "a", "dog", Some(50)).await;
        let removed = store
            .remove_model_tags(
                "wd-v1-4-tags.onnx".into(),
                "wd-v1-4-tags".into(),
                vec![],
                None,
            )
            .await
            .unwrap();
        assert_eq!(removed.medias, ["a"]);
        // A tag without its id under `ai` may be another model's: kept, and `ai` too.
        assert_eq!(
            removed
                .tags
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["dog"]
        );
        assert_eq!(tag_ids(&store).await, ["ai", "cat"]);
        assert!(mappings(&store).await.is_empty());
    }

    #[tokio::test]
    async fn removing_a_models_tags_keeps_the_folders_people_made_theirs() {
        let model = "tagger:wd-v3";
        // `ai` a person's own folder (edited, so not generated): it stays, the model's
        // folder in it goes.
        let store = library_store().await;
        add_media(&store, "a", FileType::Photo, 1).await;
        tag(&store, "ai", None, false, &[]).await;
        tag(&store, "wd-v3", Some("ai"), true, &[]).await;
        tag(&store, "dog", Some("wd-v3"), true, &["wd-v3:1"]).await;
        map(&store, "a", "dog", Some(50)).await;
        store
            .remove_model_tags(model.into(), "wd-v3".into(), vec![], Some("wd-v3".into()))
            .await
            .unwrap();
        assert_eq!(tag_ids(&store).await, ["ai"]);

        // The model's folder holding another plugin's id stays, and `ai` with it.
        let store = library_store().await;
        add_media(&store, "a", FileType::Photo, 1).await;
        tag(&store, "ai", None, true, &[]).await;
        tag(&store, "wd-v3", Some("ai"), true, &["other:5"]).await;
        tag(&store, "dog", Some("wd-v3"), true, &["wd-v3:1"]).await;
        map(&store, "a", "dog", Some(50)).await;
        store
            .remove_model_tags(model.into(), "wd-v3".into(), vec![], Some("wd-v3".into()))
            .await
            .unwrap();
        assert_eq!(tag_ids(&store).await, ["ai", "wd-v3"]);
    }

    #[tokio::test]
    async fn a_custom_models_ids_left_among_alternative_names_are_found() {
        let store = library_store().await;
        add_media(&store, "a", FileType::Photo, 1).await;
        tag(&store, "ai", None, true, &[]).await;
        tag(&store, "dog", Some("ai"), true, &[]).await;
        // Written before ids were kept apart, under a prefix the migration did not know.
        store
            .connection
            .call(|conn| {
                conn.execute(
                    "UPDATE tags SET alt = 'Doggy|my-model:5' WHERE id = 'dog'",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        map(&store, "a", "dog", Some(50)).await;

        // A re-tag moves them, so the model's scores are found and replaced.
        store
            .reset_media_tagging(
                "my-model.onnx".into(),
                vec!["my-model".into()],
                "custom".into(),
                true,
            )
            .await
            .unwrap();
        let dog = store.get_tag("dog").await.unwrap().unwrap();
        assert_eq!(dog.alt, Some(vec!["Doggy".to_string()]));
        assert_eq!(
            dog.otherids.map(|ids| ids.into_vec()),
            Some(vec!["my-model:5".to_string()])
        );

        // So does a removal: its score goes, then the tag and `ai` left empty.
        store
            .connection
            .call(|conn| {
                conn.execute(
                    "UPDATE tags SET alt = 'Doggy|my-model:5', otherids = NULL WHERE id = 'dog'",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let removed = store
            .remove_model_tags("my-model.onnx".into(), "my-model".into(), vec![], None)
            .await
            .unwrap();
        assert_eq!(removed.medias, ["a"]);
        assert!(mappings(&store).await.is_empty());
        assert!(tag_ids(&store).await.is_empty());
    }

    #[tokio::test]
    async fn a_shared_tag_keeps_its_mapping_when_the_other_models_id_is_an_alternative_name() {
        let store = library_store().await;
        add_media(&store, "a", FileType::Photo, 1).await;
        tag(&store, "ai", None, true, &[]).await;
        tag(&store, "cat", Some("ai"), true, &[]).await;
        // Both custom models' ids among its alternative names, from before ids were kept
        // apart: `other-model` is still assigned and may have given it.
        store
            .connection
            .call(|conn| {
                conn.execute(
                    "UPDATE tags SET alt = 'my-model:6|other-model:7' WHERE id = 'cat'",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();
        map(&store, "a", "cat", Some(50)).await;
        let removed = store
            .remove_model_tags(
                "my-model.onnx".into(),
                "my-model".into(),
                vec!["other-model".into()],
                None,
            )
            .await
            .unwrap();
        assert!(removed.medias.is_empty());
        assert_eq!(mappings(&store).await, pairs(&[("a", "cat")]));
        assert_eq!(tag_ids(&store).await, ["ai", "cat"]);
    }

    #[tokio::test]
    async fn a_tag_deleted_takes_only_its_own_children_whatever_its_name() {
        let store = library_store().await;
        tag(&store, "long_hair", None, true, &[]).await;
        tag(&store, "longXhair", None, true, &[]).await;
        tag(&store, "braid", Some("longXhair"), true, &[]).await;
        tag(&store, "100%", None, true, &[]).await;
        tag(&store, "100 percent", None, true, &[]).await;
        tag(&store, "red", Some("100 percent"), true, &[]).await;
        tag(&store, "Ai", None, true, &[]).await;
        tag(&store, "dog", Some("Ai"), true, &[]).await;
        // `_` and `%` are no wildcards: the other tags' children stay.
        store.remove_tag("long_hair".into()).await.unwrap();
        store.remove_tag("100%".into()).await.unwrap();
        assert_eq!(
            tag_ids(&store).await,
            ["100 percent", "Ai", "braid", "dog", "longXhair", "red"]
        );
        // A tag's own children go with it.
        store.remove_tag("Ai".into()).await.unwrap();
        assert_eq!(
            tag_ids(&store).await,
            ["100 percent", "braid", "longXhair", "red"]
        );
    }

    async fn named_tag(
        store: &SqliteLibraryStore,
        id: &str,
        name: &str,
        parent: Option<&str>,
        generated: bool,
    ) {
        store
            .add_tag(crate::model::tags::TagForInsert {
                id: id.into(),
                name: name.into(),
                parent: parent.map(str::to_string),
                generated,
                ..Default::default()
            })
            .await
            .unwrap();
    }

    async fn execute(store: &SqliteLibraryStore, sql: &'static str) {
        store
            .connection
            .call(move |conn| {
                conn.execute_batch(sql)?;
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_tag_deleted_never_takes_another_subtree_sharing_its_path() {
        let store = library_store().await;
        add_media(&store, "m", FileType::Photo, 1).await;
        // A generated root `ai` next to a person's own `AI` holding a tag.
        named_tag(&store, "ai", "ai", None, true).await;
        named_tag(&store, "AI", "AI", None, false).await;
        named_tag(&store, "AI-child", "child", Some("AI"), false).await;
        // An AI tag `a/b` next to a folder `a` holding `b`, holding a tag.
        named_tag(&store, "ab", "a/b", None, true).await;
        named_tag(&store, "a", "a", None, false).await;
        named_tag(&store, "b", "b", Some("a"), false).await;
        named_tag(&store, "b-child", "child", Some("b"), false).await;
        // Duplicate siblings, each holding a tag.
        named_tag(&store, "p", "p", None, false).await;
        named_tag(&store, "dup1", "dup", Some("p"), false).await;
        named_tag(&store, "dup1-child", "child", Some("dup1"), false).await;
        named_tag(&store, "dup2", "dup", Some("p"), false).await;
        named_tag(&store, "dup2-child", "child", Some("dup2"), false).await;
        // A tag `x/y` at the root, next to `x` holding `y` holding `z`.
        named_tag(&store, "x", "x", None, false).await;
        named_tag(&store, "y", "y", Some("x"), false).await;
        named_tag(&store, "z", "z", Some("y"), false).await;
        named_tag(&store, "xy", "x/y", None, false).await;
        named_tag(&store, "xy-child", "child", Some("xy"), false).await;
        for tag in [
            "AI-child",
            "b-child",
            "dup1-child",
            "dup2-child",
            "xy-child",
        ] {
            map(&store, "m", tag, None).await;
        }

        // Childless tags deleted as a model's removal deletes them: their cascade
        // trigger takes nothing else.
        execute(&store, "DELETE FROM tags WHERE id IN ('ai', 'ab')").await;
        assert_eq!(
            tag_ids(&store).await,
            [
                "AI",
                "AI-child",
                "a",
                "b",
                "b-child",
                "dup1",
                "dup1-child",
                "dup2",
                "dup2-child",
                "p",
                "x",
                "xy",
                "xy-child",
                "y",
                "z"
            ]
        );
        // `remove_tag` takes a tag's own descendants, by parent.
        store.remove_tag("dup1".into()).await.unwrap();
        store.remove_tag("x".into()).await.unwrap();
        store.remove_tag("a".into()).await.unwrap();
        assert_eq!(
            tag_ids(&store).await,
            [
                "AI",
                "AI-child",
                "dup2",
                "dup2-child",
                "p",
                "xy",
                "xy-child"
            ]
        );
        assert_eq!(
            mappings(&store).await,
            pairs(&[("m", "AI-child"), ("m", "dup2-child"), ("m", "xy-child")])
        );
        // With their relations.
        store.remove_tag("AI".into()).await.unwrap();
        assert_eq!(
            mappings(&store).await,
            pairs(&[("m", "dup2-child"), ("m", "xy-child")])
        );
    }

    #[tokio::test]
    async fn removing_a_models_tags_keeps_unreadable_ids_and_scores_no_model_gives() {
        let store = library_store().await;
        add_media(&store, "a", FileType::Photo, 1).await;
        tag(&store, "ai", None, true, &[]).await;
        tag(&store, "wd-v3", Some("ai"), true, &[]).await;
        for id in ["malformed", "object", "empty", "zero", "minus", "dog"] {
            tag(&store, id, Some("wd-v3"), true, &[]).await;
        }
        execute(
            &store,
            "UPDATE tags SET otherids = '[\"wd-v3:1\", tmdb:1' WHERE id = 'malformed';
             UPDATE tags SET otherids = '{\"id\": \"tmdb:1\"}' WHERE id = 'object';
             UPDATE tags SET otherids = '[]' WHERE id = 'empty';
             UPDATE tags SET otherids = '[\"wd-v3:2\"]' WHERE id = 'zero';
             UPDATE tags SET otherids = '[\"wd-v3:3\"]' WHERE id = 'minus';
             UPDATE tags SET otherids = '[\"wd-v3:4\"]' WHERE id = 'dog';
             INSERT INTO media_tag_mapping (media_ref, tag_ref, confidence) VALUES
                ('a', 'zero', 0), ('a', 'minus', -1), ('a', 'dog', 2);",
        )
        .await;
        let removed = store
            .remove_model_tags(
                "tagger:wd-v3".into(),
                "wd-v3".into(),
                vec![],
                Some("wd-v3".into()),
            )
            .await
            .unwrap();
        assert_eq!(removed.medias, ["a"]);
        let mut deleted: Vec<String> = removed.tags.iter().map(|t| t.id.clone()).collect();
        deleted.sort();
        // Ids that cannot be read may be anyone's; 0 and -1 are no model's scores.
        assert_eq!(deleted, ["dog", "empty"]);
        assert_eq!(
            mappings(&store).await,
            pairs(&[("a", "minus"), ("a", "zero")])
        );
        // Each tag deleted has its deletion record, written with the removal.
        let mut records: Vec<String> = store
            .get_deleted(Default::default())
            .await
            .unwrap()
            .into_iter()
            .filter(|record| record.kind == rs_plugin_common_interfaces::ElementType::Tag)
            .map(|record| record.id)
            .collect();
        records.sort();
        assert_eq!(records, ["dog", "empty"]);
    }

    /// A library of tens of thousands of medias: the removal stays quick. Slow to set
    /// up, run by hand.
    #[tokio::test]
    #[ignore = "slow: a large library, run by hand"]
    async fn removing_a_models_tags_from_a_large_library_is_quick() {
        let store = library_store().await;
        store
            .connection
            .call(|conn| {
                let tx = conn.transaction()?;
                tx.execute(
                    "INSERT INTO tags (id, name, parent, path, generated) VALUES ('ai', 'ai', NULL, '/', 1),
                        ('f', 'wd-v3', 'ai', '/ai/', 1)",
                    [],
                )?;
                {
                    let mut tag = tx.prepare(
                        "INSERT INTO tags (id, name, parent, path, generated, otherids)
                         VALUES (?1, ?1, 'f', '/ai/wd-v3/', 1, ?2)",
                    )?;
                    for i in 0..5000 {
                        tag.execute(params![format!("t{i}"), format!("[\"wd-v3:{i}\"]")])?;
                    }
                    let mut media = tx.prepare(
                        "INSERT INTO medias (id, name, type, added) VALUES (?1, ?1, 'photo', 1)",
                    )?;
                    let mut mapping = tx.prepare(
                        "INSERT INTO media_tag_mapping (media_ref, tag_ref, confidence) VALUES (?1, ?2, 50)",
                    )?;
                    for i in 0..30000 {
                        let id = format!("m{i}");
                        media.execute(params![id])?;
                        for j in 0..8 {
                            mapping.execute(params![id, format!("t{}", (i * 7 + j * 13) % 5000)])?;
                        }
                    }
                }
                tx.commit()?;
                Ok(())
            })
            .await
            .unwrap();
        let started = std::time::Instant::now();
        let removed = store
            .remove_model_tags(
                "tagger:wd-v3".into(),
                "wd-v3".into(),
                vec![],
                Some("wd-v3".into()),
            )
            .await
            .unwrap();
        let elapsed = started.elapsed();
        assert_eq!(removed.medias.len(), 30000);
        assert_eq!(removed.tags.len(), 5002);
        assert!(mappings(&store).await.is_empty());
        println!("removed in {elapsed:?}");
        assert!(elapsed < std::time::Duration::from_secs(30), "{elapsed:?}");
    }
}
