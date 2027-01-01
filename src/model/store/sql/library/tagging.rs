//! What each image classification model did to each media of the library, and the
//! settings of a model in the library (its start date). See `docs/TAGGING.md`
//! "The tagging pass".

use rusqlite::{OptionalExtension, params};

use rs_plugin_common_interfaces::domain::other_ids::OtherIds;

use std::collections::{HashMap, HashSet};

use super::{Result, SqliteLibraryStore};
use crate::model::{
    error::Error,
    tagging::{model_tag_id_of, tagging_model_id_prefix},
};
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

/// The `otherids` of `tags t` as a JSON array, NULL when they are none or not one (as
/// `get_tag_by_otherids`: `json_each` fails on malformed JSON, the CASE never reaches it).
const OTHERIDS: &str = "CASE WHEN json_valid(t.otherids) THEN
    CASE json_type(t.otherids) WHEN 'array' THEN t.otherids END END";

/// Condition on a `json_each` entry `e`: an id of the model whose prefix is `?1`, one
/// plain rule (as [`crate::model::tagging::model_tag_id_of`]): `<prefix>:<tag id>`, the
/// tag id not empty and without `:`. `foo` never matches `foo:bar:7`, an id of a model
/// `foo:bar`, nor `foox:7`.
macro_rules! model_id_entry {
    () => {
        "(e.type = 'text' AND substr(e.value, 1, length(?1) + 1) = ?1 || ':'
            AND length(e.value) > length(?1) + 1
            AND instr(substr(e.value, length(?1) + 2), ':') = 0)"
    };
}
const MODEL_ID_ENTRY: &str = model_id_entry!();

/// Condition on `tags t`: it holds an id of the model whose prefix is `?1` (an exact
/// text element of its `otherids`, see [`model_id_entry`]).
const HAS_MODEL_ID: &str = concat!(
    "EXISTS (SELECT 1 FROM json_each(CASE WHEN json_valid(t.otherids) THEN
    CASE json_type(t.otherids) WHEN 'array' THEN t.otherids END END) e WHERE ",
    model_id_entry!(),
    ")"
);

/// Condition on `tags t`: every id it holds is one of the model whose prefix is `?1`,
/// or it holds none (`otherids` NULL or empty). `otherids` that are not a JSON array
/// (malformed, or another JSON value) may hold anything: never the model's alone.
const ONLY_MODEL_IDS: &str = concat!(
    "(t.otherids IS NULL OR trim(t.otherids) = ''
    OR (json_valid(t.otherids) AND json_type(t.otherids) = 'array'
        AND NOT EXISTS (SELECT 1 FROM json_each(CASE WHEN json_valid(t.otherids) THEN
            CASE json_type(t.otherids) WHEN 'array' THEN t.otherids END END) e
            WHERE NOT ",
    model_id_entry!(),
    ")))"
);

/// Condition on `tags t`: no media, book, channel, movie, show or person has it, and no tag is
/// under it. Lists read once per query (only the medias' mappings have an index on
/// their tag), not once per tag.
const UNUSED: &str = "t.id NOT IN (SELECT tag_ref FROM media_tag_mapping WHERE tag_ref IS NOT NULL)
    AND t.id NOT IN (SELECT tag_ref FROM book_tag_mapping)
    AND t.id NOT IN (SELECT tag_ref FROM channel_tag_mapping)
    AND t.id NOT IN (SELECT tag_ref FROM movie_tag_mapping)
    AND t.id NOT IN (SELECT tag_ref FROM serie_tag_mapping)
    AND t.id NOT IN (SELECT tag_ref FROM people_tag_mapping)
    AND t.id NOT IN (SELECT parent FROM tags WHERE parent IS NOT NULL)";

const TAG_COLUMNS: &str = "t.id, t.name, t.parent, t.type, t.alt, t.thumb, t.params, t.modified,
    t.added, t.generated, t.path, t.otherids";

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

/// Takes the ids of the model whose prefix is `prefix` out of the `otherids` of every
/// tag, the other entries kept in their order (`NULL` once none is left). Returns the
/// tags changed, as they are now.
fn strip_model_ids(tx: &rusqlite::Transaction, prefix: &str) -> rusqlite::Result<Vec<Tag>> {
    let ids = {
        let mut query = tx.prepare(&format!("SELECT t.id FROM tags t WHERE {HAS_MODEL_ID}"))?;
        query
            .query_map(params![prefix], |row| row.get::<_, String>(0))?
            .collect::<rusqlite::Result<Vec<_>>>()?
    };
    tx.execute(
        &format!(
            "UPDATE tags AS t SET otherids = (
                SELECT CASE WHEN count(*) = 0 THEN NULL ELSE json_group_array(
                    CASE WHEN e.type IN ('object', 'array') THEN json(e.value) ELSE e.value END)
                END FROM json_each(t.otherids) e
                WHERE NOT {MODEL_ID_ENTRY})
             WHERE {HAS_MODEL_ID}"
        ),
        params![prefix],
    )?;
    let mut read = tx.prepare(&format!("SELECT {TAG_COLUMNS} FROM tags t WHERE t.id = ?1"))?;
    let mut updated = Vec::new();
    for id in ids {
        // A tag whose other entries are not text cannot be read as a tag: changed all
        // the same, only not announced.
        if let Ok(tag) = read.query_row(params![id], SqliteLibraryStore::row_to_tag) {
            updated.push(tag);
        }
    }
    Ok(updated)
}

/// The model of a score at migration 074, one plain rule: the model whose ids the tag
/// holds when it holds ids of exactly one model (`tag_models`); else the model that
/// tagged the media when exactly one did (`media_models`, with whether its row is
/// `legacy`); when several did, the one among them whose id the tag holds, else the one
/// with a `legacy` row. Anything else is unknown: `None`, kept as a person's.
fn mapping_model(tag_models: &[String], media_models: &[(String, bool)]) -> Option<String> {
    if let [model] = tag_models {
        return Some(model.clone());
    }
    let mut models: Vec<(&str, bool)> = Vec::new();
    for (model, legacy) in media_models {
        match models.iter_mut().find(|(known, _)| known == model) {
            Some((_, known_legacy)) => *known_legacy |= *legacy,
            None => models.push((model, *legacy)),
        }
    }
    let one = |found: Vec<&str>| match found.as_slice() {
        [model] => Some(model.to_string()),
        _ => None,
    };
    match models.as_slice() {
        [] => None,
        [(model, _)] => Some(model.to_string()),
        _ => one(models
            .iter()
            .filter(|(model, _)| tag_models.iter().any(|held| held == model))
            .map(|(model, _)| *model)
            .collect())
        .or_else(|| {
            one(models
                .iter()
                .filter(|(_, legacy)| *legacy)
                .map(|(model, _)| *model)
                .collect())
        }),
    }
}

/// Migration 074: gives the scores there are without a model (confidence 2 to 99; 100, 1
/// and none were always a person's or an import's) the model that gave them
/// ([`mapping_model`]). The models are the known prefixes and those of the models that
/// tagged medias of the library, whose ids still among alternative names move to
/// `otherids` first. Run by the migration, except on a library older than version 72
/// (its legacy marker still there): `apply_tagging_legacy` runs it once the legacy rows
/// are written, with every model that tagged the medias known (the migrations run before
/// it). A row given a model is never changed again; a mapping or tag without an id (an
/// old database's) is skipped. Returns the rows given one.
pub(super) fn backfill_mapping_models(tx: &rusqlite::Transaction) -> rusqlite::Result<usize> {
    let mut prefixes: Vec<String> = super::tags::KNOWN_AI_ID_PREFIXES
        .iter()
        .map(|prefix| prefix.to_string())
        .collect();
    let mut tagged: HashMap<String, Vec<(String, bool)>> = HashMap::new();
    {
        let mut rows = tx.prepare(
            "SELECT media_ref, model, version FROM media_tagging WHERE version IS NOT NULL",
        )?;
        let rows = rows
            .query_map([], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                ))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (media, path, version) in rows {
            let prefix = tagging_model_id_prefix(&path);
            if !prefixes.contains(&prefix) {
                prefixes.push(prefix.clone());
            }
            tagged
                .entry(media)
                .or_default()
                .push((prefix, version == LEGACY_VERSION));
        }
    }
    // A custom model's ids written among alternative names before ids were kept apart.
    let as_str: Vec<&str> = prefixes.iter().map(String::as_str).collect();
    super::tags::move_model_ai_ids_to_otherids(tx, &as_str)?;
    let mut tag_models: HashMap<String, Vec<String>> = HashMap::new();
    {
        let mut rows = tx.prepare(
            "SELECT id, otherids FROM tags WHERE otherids IS NOT NULL AND id IS NOT NULL",
        )?;
        let rows = rows
            .query_map([], |row| {
                Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (tag, otherids) in rows {
            // Otherids that are not a JSON array hold no id that can be read.
            let Some(serde_json::Value::Array(ids)) = otherids
                .as_deref()
                .and_then(|text| serde_json::from_str(text).ok())
            else {
                continue;
            };
            let mut models: Vec<String> = Vec::new();
            for id in ids.iter().filter_map(serde_json::Value::as_str) {
                if let Some(prefix) = prefixes
                    .iter()
                    .find(|prefix| model_tag_id_of(id, prefix).is_some())
                    && !models.contains(prefix)
                {
                    models.push(prefix.clone());
                }
            }
            if !models.is_empty() {
                tag_models.insert(tag, models);
            }
        }
    }
    let scores = {
        let mut rows = tx.prepare(
            "SELECT media_ref, tag_ref FROM media_tag_mapping
             WHERE confidence BETWEEN 2 AND 99 AND model IS NULL
             AND media_ref IS NOT NULL AND tag_ref IS NOT NULL",
        )?;
        rows.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut update = tx.prepare(
        "UPDATE media_tag_mapping SET model = ?1
             WHERE media_ref = ?2 AND tag_ref = ?3 AND model IS NULL",
    )?;
    let mut filled = 0;
    let mut changed: HashSet<String> = HashSet::new();
    for (media, tag) in scores {
        let model = mapping_model(
            tag_models.get(&tag).map(Vec::as_slice).unwrap_or_default(),
            tagged.get(&media).map(Vec::as_slice).unwrap_or_default(),
        );
        if let Some(model) = model
            && update.execute(params![model, media, tag])? > 0
        {
            filled += 1;
            changed.insert(media);
        }
    }
    // An UPDATE of a mapping fires no trigger: the medias whose scores were given their
    // model are marked modified here, in one statement, so clients syncing by `modified`
    // read their tags again (with `model`).
    if !changed.is_empty() {
        let ids = serde_json::to_string(&changed.into_iter().collect::<Vec<_>>())
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
        tx.execute(
            "UPDATE medias SET modified = round((julianday('now') - 2440587.5) * 86400.0 * 1000)
             WHERE id IN (SELECT value FROM json_each(?1))",
            [ids],
        )?;
    }
    Ok(filled)
}

/// The tags holding an id of the model whose prefix is `prefix`: one per tag and id (see
/// `SqliteLibraryStore::get_model_id_holders`). `medias` counts the medias having the
/// tag, a refusal (confidence -1) left out, as the media queries do.
fn model_id_holders(
    conn: &rusqlite::Connection,
    prefix: &str,
) -> rusqlite::Result<Vec<ModelIdHolder>> {
    let mut query = conn.prepare(&format!(
        "SELECT DISTINCT e.value, t.id, t.name, t.alt, t.path, t.parent, t.generated,
            json_array_length(t.otherids) = 1,
            EXISTS (SELECT 1 FROM tags c WHERE c.parent = t.id),
            (SELECT count(*) FROM media_tag_mapping m WHERE m.tag_ref = t.id
                AND (m.confidence IS NULL OR m.confidence != -1))
         FROM tags t, json_each({OTHERIDS}) e
         WHERE t.id IS NOT NULL AND {MODEL_ID_ENTRY}"
    ))?;
    query
        .query_map(params![prefix], |row| {
            let alt: Option<String> = row.get(3)?;
            Ok(ModelIdHolder {
                model_id: row.get(0)?,
                id: row.get(1)?,
                name: row.get(2)?,
                alt: alt
                    .unwrap_or_default()
                    .split('|')
                    .map(str::trim)
                    .filter(|alt| !alt.is_empty())
                    .map(str::to_string)
                    .collect(),
                path: row.get::<_, Option<String>>(4)?.unwrap_or_default(),
                parent: row.get(5)?,
                generated: row.get::<_, Option<bool>>(6)?.unwrap_or(false),
                only_this_id: row.get(7)?,
                has_children: row.get(8)?,
                medias: row.get::<_, i64>(9)?.max(0) as u64,
            })
        })?
        .collect()
}

/// What removing a model's tags from a library changed.
#[derive(Debug, Default)]
pub struct RemovedModelTags {
    /// The medias that lost tags.
    pub medias: Vec<String>,
    /// The tags deleted, folders last.
    pub tags: Vec<Tag>,
    /// The tags kept that lost the model's ids.
    pub updated: Vec<Tag>,
}

/// The folders the models put their tags in: `ai` (the first root tag of that name,
/// ignoring the case) and, for a built-in model, its `folder` under it (`ai/wd-v3`).
fn model_folders(
    conn: &rusqlite::Connection,
    folder: Option<&str>,
) -> rusqlite::Result<ModelFolders> {
    let ai = conn
        .query_row(
            "SELECT id FROM tags WHERE name = 'ai' COLLATE NOCASE AND parent IS NULL
             ORDER BY added, id LIMIT 1",
            [],
            |row| row.get::<_, String>(0),
        )
        .optional()?;
    let folder = match (&ai, folder) {
        (Some(ai), Some(folder)) => conn
            .query_row(
                "SELECT id FROM tags WHERE name = ?1 COLLATE NOCASE AND parent = ?2
                 ORDER BY added, id LIMIT 1",
                params![folder, ai],
                |row| row.get::<_, String>(0),
            )
            .optional()?,
        _ => None,
    };
    Ok(ModelFolders { ai, folder })
}

/// The folders of a model's tags in a library, when they exist.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ModelFolders {
    /// The root `ai` folder.
    pub ai: Option<String>,
    /// A built-in model's own folder under `ai`.
    pub folder: Option<String>,
}

impl ModelFolders {
    /// The folder the model's AI tags are made in: its own for a built-in model, `ai`
    /// for a model installed by hand (`builtin` false).
    pub fn own(&self, builtin: bool) -> Option<&str> {
        if builtin {
            self.folder.as_deref()
        } else {
            self.ai.as_deref()
        }
    }
}

/// A tag holding an id of a model: one per tag and id it holds.
#[derive(Debug, Clone, PartialEq)]
pub struct ModelIdHolder {
    /// The model's id (`wd-v3:444`).
    pub model_id: String,
    pub id: String,
    pub name: String,
    pub alt: Vec<String>,
    pub path: String,
    pub parent: Option<String>,
    pub generated: bool,
    /// The id is the only entry of its `otherids`.
    pub only_this_id: bool,
    pub has_children: bool,
    /// Medias having the tag, a refusal (confidence -1) left out.
    pub medias: u64,
}

/// A change of one tag's `otherids` (see `change_tags_otherids`).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct OtherIdsChange {
    pub tag: String,
    /// Appended when missing (exact match).
    pub add: Vec<String>,
    /// Taken out (exact match).
    pub remove: Vec<String>,
    /// Also makes the tag no longer generated: a person's choice.
    pub not_generated: bool,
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
                // Migration 074 ran before these rows: the scores of the models that
                // tagged the medias at import are theirs (see `backfill_mapping_models`).
                backfill_mapping_models(&tx)?;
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

    /// Takes a model's tags off the library, in one transaction (see `docs/TAGGING.md`
    /// "Removing a model's tags"):
    /// 1. the model's scores (`model` is its id prefix), on every media;
    /// 2. the tags left without any media nor other relation that are its AI tags:
    ///    generated (no person edited them), without child tags, holding no id but the
    ///    model's, and carrying one of its ids or sitting in its `folder` (`ai/<folder>`,
    ///    a built-in model); then that folder and `ai` when left empty, generated and
    ///    holding no other id; each tag deleted with its deletion record;
    /// 3. the model's ids on every tag kept;
    /// 4. what the model did in the library and its start date.
    pub async fn remove_model_tags(
        &self,
        model: String,
        prefix: String,
        other_prefixes: Vec<String>,
        folder: Option<String>,
    ) -> Result<RemovedModelTags> {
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
                // 1. The model's scores.
                let medias = {
                    let mut medias = tx.prepare(
                        "SELECT DISTINCT media_ref FROM media_tag_mapping WHERE model = ?1",
                    )?;
                    let medias = medias
                        .query_map(params![prefix], |row| row.get::<_, String>(0))?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    tx.execute(
                        "DELETE FROM media_tag_mapping WHERE model = ?1",
                        params![prefix],
                    )?;
                    medias
                };

                // 2. Its tags left empty, then its folder and `ai`.
                let ModelFolders {
                    ai,
                    folder: folder_id,
                } = model_folders(&tx, folder.as_deref())?;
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

                // 3. Its ids on the tags kept (a person's, or shared with a model still
                // assigned): assigned again, the model starts as one never assigned.
                let updated = strip_model_ids(&tx, &prefix)?;

                // 4. What it did, and its start date.
                tx.execute("DELETE FROM media_tagging WHERE model = ?1", params![model])?;
                tx.execute(
                    "DELETE FROM tagging_models WHERE model = ?1",
                    params![model],
                )?;
                tx.commit()?;
                Ok(RemovedModelTags {
                    medias,
                    tags,
                    updated,
                })
            })
            .await?;
        Ok(removed)
    }
}

impl SqliteLibraryStore {
    /// The folders of a model's tags: `ai`, and the built-in `folder` under it.
    pub async fn get_model_folders(&self, folder: Option<String>) -> Result<ModelFolders> {
        let folders = self
            .connection
            .call(move |conn| Ok(model_folders(conn, folder.as_deref())?))
            .await?;
        Ok(folders)
    }

    /// The tags holding an id of the model whose prefix is `prefix` (`<prefix>:...`, an
    /// exact text element of their `otherids`): one per tag and id.
    pub async fn get_model_id_holders(&self, prefix: String) -> Result<Vec<ModelIdHolder>> {
        let holders = self
            .connection
            .call(move |conn| Ok(model_id_holders(conn, &prefix)?))
            .await?;
        Ok(holders)
    }

    /// The holders of each model of `prefixes` as they are once the models' ids still
    /// among alternative names have moved to `otherids` (`move_model_ai_ids`), without
    /// writing anything: the move is made in a transaction rolled back. For a preview
    /// (a dry run) that matches what applying finds.
    pub async fn preview_model_id_holders(
        &self,
        prefixes: Vec<String>,
    ) -> Result<Vec<Vec<ModelIdHolder>>> {
        let holders = self
            .connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                let as_str: Vec<&str> = prefixes.iter().map(String::as_str).collect();
                super::tags::move_model_ai_ids_to_otherids(&tx, &as_str)?;
                let holders = prefixes
                    .iter()
                    .map(|prefix| model_id_holders(&tx, prefix))
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                tx.rollback()?;
                Ok(holders)
            })
            .await?;
        Ok(holders)
    }

    /// Changes the `otherids` of tags, all in one transaction: ids appended when missing
    /// and taken out, exact matches; a tag left without any has `NULL`. A tag whose
    /// `otherids` is not a JSON array of text is refused (nothing is written), and so is
    /// a tag that does not exist.
    pub async fn change_tags_otherids(&self, changes: Vec<OtherIdsChange>) -> Result<()> {
        self.connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                for change in &changes {
                    let current: Option<Option<String>> = tx
                        .query_row(
                            "SELECT otherids FROM tags WHERE id = ?1",
                            params![change.tag],
                            |row| row.get(0),
                        )
                        .optional()?;
                    let Some(current) = current else {
                        return Ok(Err(Error::TagNotFound(change.tag.clone())));
                    };
                    let mut ids: Vec<String> = match current.as_deref().map(str::trim) {
                        None | Some("") => Vec::new(),
                        Some(text) => match serde_json::from_str(text) {
                            Ok(ids) => ids,
                            Err(_) => {
                                return Ok(Err(Error::InvalidIdForAction(
                                    "change the ids of a tag whose ids cannot be read".into(),
                                    change.tag.clone(),
                                )));
                            }
                        },
                    };
                    ids.retain(|id| !change.remove.contains(id));
                    for id in &change.add {
                        if !ids.contains(id) {
                            ids.push(id.clone());
                        }
                    }
                    let column = if ids.is_empty() {
                        None
                    } else {
                        Some(OtherIds::from(ids))
                    };
                    if change.not_generated {
                        tx.execute(
                            "UPDATE tags SET otherids = ?1, generated = 0 WHERE id = ?2",
                            params![column, change.tag],
                        )?;
                    } else {
                        tx.execute(
                            "UPDATE tags SET otherids = ?1 WHERE id = ?2",
                            params![column, change.tag],
                        )?;
                    }
                }
                tx.commit()?;
                Ok(Ok(()))
            })
            .await??;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::{collections::HashMap, sync::RwLock};

    use rs_plugin_common_interfaces::PluginType;

    use super::*;
    use crate::model::store::sql::library::UNDO_MEDIA_RECORD;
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
                conn.execute_batch(UNDO_MEDIA_RECORD)?;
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

    /// Maps a tag to a media, with the model whose score it is (none: a person's).
    async fn map(
        store: &SqliteLibraryStore,
        media: &str,
        tag: &str,
        confidence: Option<u16>,
        model: Option<&str>,
    ) {
        let (media, tag, model) = (
            media.to_string(),
            tag.to_string(),
            model.map(str::to_string),
        );
        store
            .connection
            .call(move |conn| {
                conn.execute(
                    "INSERT INTO media_tag_mapping (media_ref, tag_ref, confidence, model)
                     VALUES (?, ?, ?, ?)",
                    params![media, tag, confidence, model],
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
        for tag in ["dog", "merged", "shared"] {
            map(&store, "a", tag, Some(80), Some("wd-v3")).await;
        }
        map(&store, "a", "other", Some(80), Some("ram-plus")).await;
        map(&store, "a", "near", Some(80), Some("wd-v3x")).await;
        // A score without a model is a person's or an import's, 100 or not.
        map(&store, "a", "chosen", Some(100), None).await;
        map(&store, "a", "mine", None, None).await;
        map(&store, "b", "dog", Some(80), Some("wd-v3")).await;

        let (removed, written) = store
            .replace_media_model_tags("a".into(), "wd-v3".into(), vec![("dog".into(), 90)])
            .await
            .unwrap();
        assert_eq!((removed, written), (3, 1));
        // A person's choices, other models' scores (a prefix is matched whole) and
        // other medias stay.
        assert_eq!(
            mappings(&store).await,
            pairs(&[
                ("a", "chosen"),
                ("a", "dog"),
                ("a", "mine"),
                ("a", "near"),
                ("a", "other"),
                ("b", "dog"),
            ])
        );
    }

    #[tokio::test]
    async fn removing_a_models_tags_keeps_those_put_on_people() {
        let store = library_store().await;
        tag(&store, "dog", None, true, &["wd-v3:1"]).await;
        tag(&store, "cat", None, true, &["wd-v3:2"]).await;
        store
            .add_person(crate::model::people::PersonForInsert {
                id: "alice".into(),
                person: crate::domain::people::PersonForAdd {
                    name: "Alice".into(),
                    tags: Some(vec!["dog".into()]),
                    ..Default::default()
                },
            })
            .await
            .unwrap();
        store
            .remove_model_tags("plugin".into(), "wd-v3".into(), vec![], None)
            .await
            .unwrap();
        assert_eq!(tag_ids(&store).await, ["dog"]);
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
            ("a", "plugin-id"),
        ] {
            map(&store, media, tag, Some(60), Some("wd-v3")).await;
        }
        // The other model gave the shared tag its score on this media.
        map(&store, "a", "shared", Some(70), Some("ram-plus")).await;
        map(&store, "a", "chosen", Some(100), None).await;
        map(&store, "b", "mine", Some(1), None).await;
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
        // The tags kept lose the model's ids: assigned again, it starts as one never
        // assigned.
        let mut updated: Vec<String> = removed.updated.iter().map(|t| t.id.clone()).collect();
        updated.sort();
        // A tag kept for a person's choice on a media too.
        assert_eq!(
            updated,
            ["chosen", "edited", "plugin-id", "shared", "validated"]
        );
        for (id, left) in [
            ("edited", None),
            ("validated", None),
            ("shared", Some(vec!["ram-plus:4".to_string()])),
            ("plugin-id", Some(vec!["tmdb:5".to_string()])),
            ("chosen", None),
        ] {
            let tag = store.get_tag(id).await.unwrap().unwrap();
            assert_eq!(tag.otherids.map(|ids| ids.into_vec()), left, "{id}");
        }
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
        map(&store, "a", "dog", Some(50), Some("wd-v1-4-tags")).await;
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
        map(&store, "a", "dog", Some(50), Some("wd-v3")).await;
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
        map(&store, "a", "dog", Some(50), Some("wd-v3")).await;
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
        map(&store, "a", "dog", Some(50), Some("my-model")).await;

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

    #[test]
    fn the_model_of_a_score_follows_one_rule() {
        let models = |list: &[&str]| list.iter().map(|m| m.to_string()).collect::<Vec<_>>();
        let tagged = |list: &[(&str, bool)]| {
            list.iter()
                .map(|(m, legacy)| (m.to_string(), *legacy))
                .collect::<Vec<_>>()
        };
        // The tag holds ids of one model.
        assert_eq!(
            mapping_model(&models(&["a"]), &tagged(&[("b", true)])),
            Some("a".into())
        );
        // Else the one model that tagged the media.
        assert_eq!(
            mapping_model(&models(&[]), &tagged(&[("b", false)])),
            Some("b".into())
        );
        assert_eq!(
            mapping_model(&models(&["a", "c"]), &tagged(&[("b", false), ("b", true)])),
            Some("b".into())
        );
        // Several: the one whose id the tag holds, else the legacy one.
        assert_eq!(
            mapping_model(&models(&["a", "c"]), &tagged(&[("a", false), ("b", true)])),
            Some("a".into())
        );
        assert_eq!(
            mapping_model(&models(&[]), &tagged(&[("a", false), ("b", true)])),
            Some("b".into())
        );
        // Unknown: a person's.
        assert_eq!(
            mapping_model(&models(&[]), &tagged(&[("a", false), ("b", false)])),
            None
        );
        assert_eq!(
            mapping_model(&models(&["a", "b"]), &tagged(&[("a", true), ("b", true)])),
            None
        );
        assert_eq!(mapping_model(&models(&[]), &tagged(&[])), None);
    }

    #[tokio::test]
    async fn migration_74_gives_the_scores_there_are_their_model() {
        let store = library_store().await;
        for media in ["m1", "m2", "m3", "m4", "m5"] {
            add_media(&store, media, FileType::Photo, 1).await;
        }
        tag(&store, "only-custom", None, true, &["wd-v1-4-tags:1"]).await;
        tag(&store, "only-v3", None, true, &["wd-v3:1"]).await;
        tag(&store, "both", None, false, &["wd-v3:2", "ram-plus:2"]).await;
        tag(&store, "none", None, false, &[]).await;
        tag(&store, "plugin", None, false, &["tmdb:1"]).await;
        tag(&store, "hand", None, true, &["my-model:3"]).await;
        for (media, model, version) in [
            ("m1", "wd-v1-4-tags.onnx", LEGACY_VERSION),
            ("m2", "tagger:wd-v3", "v1"),
            ("m2", "tagger:ram-plus", "v1"),
            ("m3", "wd-v1-4-tags.onnx", LEGACY_VERSION),
            ("m3", "tagger:wd-v3", "v1"),
            ("m5", "my-model.onnx", "custom"),
        ] {
            store
                .mark_media_tagged(media.into(), model.into(), version.into())
                .await
                .unwrap();
        }
        for (media, tag, confidence) in [
            ("m1", "only-custom", Some(50)),
            ("m1", "none", Some(50)),
            ("m1", "plugin", Some(40)),
            ("m1", "both", Some(100)),
            ("m1", "only-v3", Some(1)),
            ("m1", "hand", None),
            ("m2", "both", Some(60)),
            ("m2", "only-v3", Some(60)),
            ("m2", "none", Some(60)),
            ("m3", "none", Some(70)),
            ("m3", "both", Some(70)),
            ("m4", "none", Some(50)),
            ("m5", "hand", Some(50)),
        ] {
            map(&store, media, tag, confidence, None).await;
        }
        execute(&store, UNDO_MEDIA_RECORD).await;
        execute(
            &store,
            "DROP INDEX idx_media_tag_mapping_model;
             ALTER TABLE media_tag_mapping DROP COLUMN model;
             UPDATE medias SET modified = 1;
             PRAGMA user_version = 73;",
        )
        .await;
        store.migrate().await.unwrap();
        // The medias whose scores got their model are modified, the others not.
        assert_eq!(modified_medias(&store).await, ["m1", "m2", "m3", "m5"]);
        let models = store
            .connection
            .call(|conn| {
                let mut query = conn.prepare(
                    "SELECT media_ref, tag_ref, model FROM media_tag_mapping
                     ORDER BY media_ref, tag_ref",
                )?;
                let rows = query
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<String>>(2)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
            .unwrap();
        let expected: Vec<(String, String, Option<String>)> = [
            ("m1", "both", None),
            ("m1", "hand", None),
            ("m1", "none", Some("wd-v1-4-tags")),
            ("m1", "only-custom", Some("wd-v1-4-tags")),
            ("m1", "only-v3", None),
            ("m1", "plugin", Some("wd-v1-4-tags")),
            ("m2", "both", None),
            ("m2", "none", None),
            ("m2", "only-v3", Some("wd-v3")),
            ("m3", "both", Some("wd-v3")),
            ("m3", "none", Some("wd-v1-4-tags")),
            ("m4", "none", None),
            ("m5", "hand", Some("my-model")),
        ]
        .into_iter()
        .map(|(media, tag, model)| (media.into(), tag.into(), model.map(str::to_string)))
        .collect();
        assert_eq!(models, expected);
    }

    #[tokio::test]
    async fn a_shared_tag_keeps_the_score_another_model_gave() {
        let store = library_store().await;
        add_media(&store, "a", FileType::Photo, 1).await;
        tag(&store, "ai", None, true, &[]).await;
        tag(&store, "cat", Some("ai"), true, &[]).await;
        // Both custom models' ids among its alternative names, from before ids were kept
        // apart: `other-model` gave the score.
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
        map(&store, "a", "cat", Some(50), Some("other-model")).await;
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
        // Only the other model's id is left on it.
        let cat = store.get_tag("cat").await.unwrap().unwrap();
        assert_eq!(
            cat.otherids.map(|ids| ids.into_vec()),
            Some(vec!["other-model:7".to_string()])
        );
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
            map(&store, "m", tag, None, None).await;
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
             INSERT INTO media_tag_mapping (media_ref, tag_ref, confidence, model) VALUES
                ('a', 'zero', 0, NULL), ('a', 'minus', -1, NULL), ('a', 'dog', 2, 'wd-v3');",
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
        // Ids that cannot be read may be anyone's; 0 and -1 without a model are no
        // model's scores.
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
                        "INSERT INTO media_tag_mapping (media_ref, tag_ref, confidence, model) VALUES (?1, ?2, 50, 'wd-v3')",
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

    async fn mapping_models(store: &SqliteLibraryStore) -> Vec<(String, String, Option<String>)> {
        store
            .connection
            .call(|conn| {
                let mut query = conn.prepare(
                    "SELECT media_ref, tag_ref, model FROM media_tag_mapping
                     ORDER BY media_ref, tag_ref",
                )?;
                let rows = query
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_library_older_than_72_gives_its_scores_the_legacy_models_once_recorded() {
        let store = library_store().await;
        add_media(&store, "m1", FileType::Photo, 1).await;
        add_media(&store, "m2", FileType::Photo, 2).await;
        // A custom model's id still among alternative names, another in `otherids`.
        tag(&store, "cat", None, true, &[]).await;
        execute(
            &store,
            "UPDATE tags SET alt = 'Kitty|mine:7' WHERE id = 'cat'",
        )
        .await;
        tag(&store, "dog", None, true, &["mine:8"]).await;
        // A tag shared with a known model: only the model that tagged the media knows.
        tag(&store, "both", None, true, &["wd-v3:1", "mine:9"]).await;
        map(&store, "m1", "both", Some(55), None).await;
        map(&store, "m1", "cat", Some(60), None).await;
        map(&store, "m1", "dog", Some(70), None).await;
        map(&store, "m2", "dog", Some(80), None).await;
        execute(&store, UNDO_MEDIA_RECORD).await;
        execute(
            &store,
            "DROP TRIGGER cleanup_media_tagging;
             DROP TABLE media_tagging;
             DROP TABLE tagging_models;
             DROP TABLE tagging_legacy_pending;
             DROP INDEX idx_media_tag_mapping_model;
             ALTER TABLE media_tag_mapping DROP COLUMN model;
             PRAGMA user_version = 71;",
        )
        .await;
        store.migrate().await.unwrap();
        // The migration leaves the backfill to the legacy step: a model not known yet
        // would make `both` look like `wd-v3`'s alone.
        assert!(
            mapping_models(&store)
                .await
                .iter()
                .all(|(_, _, model)| model.is_none())
        );
        // A score given a model meanwhile keeps it.
        execute(
            &store,
            "UPDATE media_tag_mapping SET model = 'other' WHERE media_ref = 'm2';
             UPDATE medias SET modified = 1;",
        )
        .await;
        store
            .apply_tagging_legacy(vec!["mine.onnx".into()])
            .await
            .unwrap();
        // Only the media whose scores the legacy step attributed is modified.
        assert_eq!(modified_medias(&store).await, ["m1"]);
        let expected: Vec<(String, String, Option<String>)> = [
            ("m1", "both", Some("mine")),
            ("m1", "cat", Some("mine")),
            ("m1", "dog", Some("mine")),
            ("m2", "dog", Some("other")),
        ]
        .into_iter()
        .map(|(media, tag, model)| (media.into(), tag.into(), model.map(str::to_string)))
        .collect();
        assert_eq!(mapping_models(&store).await, expected);
        // The id moved out of the alternative names.
        let cat = store.get_tag("cat").await.unwrap().unwrap();
        assert_eq!(cat.alt, Some(vec!["Kitty".to_string()]));
        assert_eq!(
            cat.otherids.map(|ids| ids.into_vec()),
            Some(vec!["mine:7".to_string()])
        );
    }

    #[tokio::test]
    async fn a_model_id_is_its_prefix_a_colon_and_a_tag_id_without_one() {
        let store = library_store().await;
        tag(&store, "plain", None, true, &["foo:1"]).await;
        tag(&store, "colon", None, true, &["foo:bar:7"]).await;
        tag(&store, "empty", None, true, &["foo:"]).await;
        let held = |holders: Vec<ModelIdHolder>| {
            let mut held: Vec<(String, String)> = holders
                .into_iter()
                .map(|holder| (holder.id, holder.model_id))
                .collect();
            held.sort();
            held
        };
        // `foo:bar:7` is an id of the model `foo:bar`, never of `foo`; `foo:` names none.
        assert_eq!(
            held(store.get_model_id_holders("foo".into()).await.unwrap()),
            [("plain".to_string(), "foo:1".to_string())]
        );
        assert_eq!(
            held(store.get_model_id_holders("foo:bar".into()).await.unwrap()),
            [("colon".to_string(), "foo:bar:7".to_string())]
        );
        // Removing `foo`'s tags leaves `foo:bar`'s, and the tag naming no id.
        let removed = store
            .remove_model_tags("foo.onnx".into(), "foo".into(), vec![], None)
            .await
            .unwrap();
        assert_eq!(
            removed
                .tags
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["plain"]
        );
        assert_eq!(tag_ids(&store).await, ["colon", "empty"]);
    }

    #[tokio::test]
    async fn a_tag_with_blank_otherids_reads_as_holding_none() {
        let store = library_store().await;
        add_media(&store, "a", FileType::Photo, 1).await;
        tag(&store, "dog", None, true, &["wd-v3:1"]).await;
        tag(&store, "blank", None, true, &[]).await;
        tag(&store, "spaces", None, false, &[]).await;
        execute(
            &store,
            "UPDATE tags SET otherids = '' WHERE id = 'blank';
             UPDATE tags SET otherids = '  ' WHERE id = 'spaces';",
        )
        .await;
        map(&store, "a", "dog", Some(50), Some("wd-v3")).await;
        map(&store, "a", "spaces", Some(50), Some("wd-v3")).await;
        assert_eq!(
            store.get_tag("blank").await.unwrap().unwrap().otherids,
            None
        );
        let removed = store
            .remove_model_tags("tagger:wd-v3".into(), "wd-v3".into(), vec![], None)
            .await
            .unwrap();
        assert_eq!(removed.medias, ["a"]);
        assert_eq!(
            removed
                .tags
                .iter()
                .map(|t| t.id.as_str())
                .collect::<Vec<_>>(),
            ["dog"]
        );
        assert_eq!(tag_ids(&store).await, ["blank", "spaces"]);
    }

    #[tokio::test]
    async fn a_model_writes_nothing_on_a_media_or_tag_deleted_meanwhile() {
        let store = library_store().await;
        add_media(&store, "a", FileType::Photo, 1).await;
        tag(&store, "dog", None, true, &["wd-v3:1"]).await;
        map(&store, "a", "dog", Some(50), Some("wd-v3")).await;
        let (removed, written) = store
            .replace_media_model_tags(
                "a".into(),
                "wd-v3".into(),
                vec![("dog".into(), 60), ("gone".into(), 70)],
            )
            .await
            .unwrap();
        assert_eq!((removed, written), (1, 1));
        assert_eq!(mappings(&store).await, pairs(&[("a", "dog")]));
        let (_, written) = store
            .replace_media_model_tags("missing".into(), "wd-v3".into(), vec![("dog".into(), 60)])
            .await
            .unwrap();
        assert_eq!(written, 0);
        assert_eq!(mappings(&store).await, pairs(&[("a", "dog")]));
    }

    #[tokio::test]
    async fn a_holders_medias_leave_out_the_medias_that_refused_the_tag() {
        let store = library_store().await;
        add_media(&store, "a", FileType::Photo, 1).await;
        add_media(&store, "b", FileType::Photo, 2).await;
        tag(&store, "dog", None, true, &["wd-v3:1"]).await;
        map(&store, "a", "dog", Some(50), Some("wd-v3")).await;
        execute(
            &store,
            "INSERT INTO media_tag_mapping (media_ref, tag_ref, confidence) VALUES ('b', 'dog', -1)",
        )
        .await;
        let holders = store.get_model_id_holders("wd-v3".into()).await.unwrap();
        assert_eq!(
            holders
                .iter()
                .map(|h| (h.id.as_str(), h.medias))
                .collect::<Vec<_>>(),
            [("dog", 1)]
        );
    }

    #[tokio::test]
    async fn migration_74_skips_the_mappings_without_a_media_or_tag() {
        let store = library_store().await;
        add_media(&store, "a", FileType::Photo, 1).await;
        tag(&store, "dog", None, true, &["wd-v3:1"]).await;
        map(&store, "a", "dog", Some(50), None).await;
        execute(&store, UNDO_MEDIA_RECORD).await;
        execute(
            &store,
            "INSERT INTO media_tag_mapping (media_ref, tag_ref, confidence) VALUES (NULL, 'dog', 50);
             INSERT INTO media_tag_mapping (media_ref, tag_ref, confidence) VALUES ('a', NULL, 50);
             DROP INDEX idx_media_tag_mapping_model;
             ALTER TABLE media_tag_mapping DROP COLUMN model;
             PRAGMA user_version = 73;",
        )
        .await;
        store.migrate().await.unwrap();
        let rows: Vec<(Option<String>, Option<String>, Option<String>)> = store
            .connection
            .call(|conn| {
                let mut query = conn.prepare(
                    "SELECT media_ref, tag_ref, model FROM media_tag_mapping
                     ORDER BY media_ref, tag_ref",
                )?;
                let rows = query
                    .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok(rows)
            })
            .await
            .unwrap();
        assert_eq!(
            rows,
            [
                (None, Some("dog".to_string()), None),
                (Some("a".to_string()), None, None),
                (
                    Some("a".to_string()),
                    Some("dog".to_string()),
                    Some("wd-v3".to_string())
                ),
            ]
        );
    }

    /// The medias modified since `modified` was set to 1, sorted.
    async fn modified_medias(store: &SqliteLibraryStore) -> Vec<String> {
        store
            .connection
            .call(|conn| {
                let mut query =
                    conn.prepare("SELECT id FROM medias WHERE modified > 1 ORDER BY id")?;
                let ids = query
                    .query_map([], |row| row.get(0))?
                    .collect::<rusqlite::Result<Vec<String>>>()?;
                Ok(ids)
            })
            .await
            .unwrap()
    }
}
