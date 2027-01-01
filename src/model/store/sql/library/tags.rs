use nanoid::nanoid;
use rs_plugin_common_interfaces::domain::other_ids::OtherIds;
use rusqlite::{OptionalExtension, Row, params, params_from_iter};

use super::{Result, SqliteLibraryStore};
use crate::model::Error;
use crate::{
    domain::tag::{Tag, TagForUpdate},
    model::{
        store::{
            from_pipe_separated_optional,
            sql::{OrderBuilder, QueryBuilder, QueryWhereType, SqlOrder, pagination_clause},
            to_pipe_separated_optional,
        },
        tags::{TagForAdd, TagForInsert, TagQuery},
    },
    tools::array_tools::replace_add_remove_from_array,
};

/// Prefixes of the AI tag ids written among alternative names before they moved to
/// `otherids`. Ids under another prefix (a custom model named after its file) are moved
/// when `get_ai_tag` finds them.
pub(super) const KNOWN_AI_ID_PREFIXES: [&str; 3] = ["wd-v1-4-tags", "wd-v3", "ram-plus"];

/// `<prefix>:<digits>`, one of `prefixes`: an AI tag id kept among alternative names.
/// The prefix is all before the last `:` (a model's file stem may hold one).
fn is_ai_id_of(entry: &str, prefixes: &[&str]) -> bool {
    let Some((prefix, number)) = entry.rsplit_once(':') else {
        return false;
    };
    prefixes.contains(&prefix) && !number.is_empty() && number.bytes().all(|b| b.is_ascii_digit())
}

/// `<known prefix>:<digits>`: an AI tag id kept among alternative names.
fn is_known_ai_id(entry: &str) -> bool {
    is_ai_id_of(entry, &KNOWN_AI_ID_PREFIXES)
}

/// The `otherids` column of a tag: NULL, empty or blank hold none; anything else is
/// read as a JSON array of text.
pub(super) fn otherids_column(row: &Row, index: usize) -> rusqlite::Result<Option<OtherIds>> {
    let text: Option<String> = row.get(index)?;
    match text.as_deref().map(str::trim) {
        None | Some("") => Ok(None),
        Some(_) => row.get(index),
    }
}

/// The `alt` column of a list of alternative names: empty segments dropped, `NULL` when
/// none is left (never an empty string or a lone separator).
fn alts_column(alts: Vec<String>) -> Option<String> {
    let alts: Vec<String> = alts
        .into_iter()
        .filter(|alt| !alt.trim().is_empty())
        .collect();
    (!alts.is_empty()).then(|| alts.join("|"))
}

/// Migration step: every alternative name that is an AI tag id under a known prefix
/// moves into the tag's `otherids`, appended when missing. The other alternative names
/// stay in their order, empty segments dropped, `NULL` when none is left. A tag whose
/// `otherids` cannot be read is left as it is. Returns the number of tags changed.
pub(super) fn move_ai_ids_to_otherids(conn: &rusqlite::Connection) -> rusqlite::Result<usize> {
    move_model_ai_ids_to_otherids(conn, &KNOWN_AI_ID_PREFIXES)
}

/// [`move_ai_ids_to_otherids`] for the ids of the models of `prefixes` (a custom model's
/// ids the migration did not know): run before a model's tags are re-tagged or removed,
/// which find them by id.
pub(super) fn move_model_ai_ids_to_otherids(
    conn: &rusqlite::Connection,
    prefixes: &[&str],
) -> rusqlite::Result<usize> {
    if prefixes.is_empty() {
        return Ok(0);
    }
    // `instr`, not `LIKE`: a custom model's prefix is a file name, never a pattern.
    let conditions = (1..=prefixes.len())
        .map(|i| format!("instr(alt, ?{i}) > 0"))
        .collect::<Vec<_>>()
        .join(" OR ");
    let needles: Vec<String> = prefixes.iter().map(|prefix| format!("{prefix}:")).collect();
    let candidates = {
        let mut query = conn.prepare(&format!(
            "SELECT id, alt, otherids FROM tags
             WHERE id IS NOT NULL AND alt IS NOT NULL AND ({conditions})"
        ))?;
        let rows = query.query_map(rusqlite::params_from_iter(needles.iter()), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, Option<String>>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        })?;
        rows.collect::<rusqlite::Result<Vec<_>>>()?
    };
    let mut update = conn.prepare("UPDATE tags SET alt = ?, otherids = ? WHERE id = ?")?;
    let mut changed = 0;
    for (id, alt, otherids) in candidates {
        let alts: Vec<String> = from_pipe_separated_optional(alt).unwrap_or_default();
        let (ids, kept): (Vec<String>, Vec<String>) =
            alts.into_iter().partition(|alt| is_ai_id_of(alt, prefixes));
        if ids.is_empty() {
            continue;
        }
        let mut otherids = match otherids.as_deref().map(str::trim) {
            None | Some("") => vec![],
            Some(json) => match serde_json::from_str::<Vec<String>>(json) {
                Ok(otherids) => otherids,
                Err(_) => continue,
            },
        };
        for ai_id in ids {
            if !otherids.contains(&ai_id) {
                otherids.push(ai_id);
            }
        }
        update.execute(params![alts_column(kept), OtherIds::from(otherids), id])?;
        changed += 1;
    }
    Ok(changed)
}

/// What has a tag: what a change moving it to another tag must tell of.
#[derive(Debug, Default)]
pub struct TagHolders {
    pub medias: Vec<String>,
    pub books: Vec<String>,
    pub people: Vec<String>,
}

/// What a merge of a tag into another changed (see `SqliteLibraryStore::merge_tag`).
#[derive(Debug, Default)]
pub struct MergedTag {
    /// What had the merged tag, now on the target.
    pub holders: TagHolders,
    /// The merged tag, deleted.
    pub deleted: Vec<Tag>,
    /// Its descendants, now under the target (their paths changed).
    pub moved: Vec<Tag>,
}

impl SqliteLibraryStore {
    pub(super) fn row_to_tag(row: &Row) -> rusqlite::Result<Tag> {
        Ok(Tag {
            id: row.get(0)?,
            name: row.get(1)?,
            parent: row.get(2)?,
            kind: row.get(3)?,
            alt: from_pipe_separated_optional(row.get(4)?),
            thumb: row.get(5)?,
            params: row.get(6)?,
            modified: row.get(7)?,
            added: row.get(8)?,
            generated: row.get(9)?,
            path: row.get(10)?,
            otherids: otherids_column(row, 11)?,
        })
    }

    pub async fn get_tag_descendants(&self, tag_id: &str) -> Result<Vec<Tag>> {
        let tag_id = tag_id.to_string();
        let tags = self.connection.call(move |conn| {
            let mut query = conn.prepare("WITH RECURSIVE descendants(id) AS (
                SELECT id FROM tags WHERE parent = ?1
                UNION
                SELECT tags.id FROM tags JOIN descendants ON tags.parent = descendants.id
            ) SELECT id, name, parent, type, alt, thumb, params, modified, added, generated, path, otherids
              FROM tags WHERE id IN (SELECT id FROM descendants) AND id != ?1")?;
            let rows = query.query_map([tag_id], Self::row_to_tag)?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        }).await?;
        Ok(tags)
    }

    pub async fn get_tags(&self, query: TagQuery) -> Result<Vec<Tag>> {
        let pagination = pagination_clause(query.limit, query.offset)?;
        let row = self.connection.call( move |conn| {
            let mut where_query = QueryBuilder::new();

            if let Some(q) = &query.parent {
                where_query.add_where(QueryWhereType::Equal("parent", q));
            }
            if let Some(q) = &query.path {
                where_query.add_where(QueryWhereType::Equal("path", q));
            }
            if let Some(q) = &query.after {
                where_query.add_where(QueryWhereType::After("modified", q));
            }

            if query.after.is_some() || query.limit.is_some() || query.offset.is_some() {
                where_query.add_oder(OrderBuilder::new("modified".to_string(), SqlOrder::ASC));
                where_query.add_oder(OrderBuilder::new("id".to_string(), SqlOrder::ASC));
            }


            if let Some(q) = &query.name {
                where_query.add_where(QueryWhereType::EqualWithAlt("name", "alt", "|", q));
                //println!("q '{}'", q)
            }
            //println!("sql: {}", where_query.format());

            let mut query = conn.prepare(&format!("SELECT id, name, parent, type, alt, thumb, params, modified, added, generated, path, otherids  FROM tags {}{}{}", where_query.format(), where_query.format_order(), pagination))?;

            let rows = query.query_map(
            where_query.values(), Self::row_to_tag,
            )?;
            let backups:Vec<Tag> = rows.collect::<std::result::Result<Vec<Tag>, rusqlite::Error>>()?;
            //println!("results: {:?}", backups);
            Ok(backups)
        }).await?;
        Ok(row)
    }
    pub async fn get_tag(&self, credential_id: &str) -> Result<Option<Tag>> {
        let credential_id = credential_id.to_string();
        let row = self.connection.call( move |conn| {
            let mut query = conn.prepare("SELECT id, name, parent, type, alt, thumb, params, modified, added, generated, path, otherids FROM tags WHERE id = ?")?;
            let row = query.query_row(
            [credential_id],Self::row_to_tag).optional()?;
            Ok(row)
        }).await?;
        Ok(row)
    }

    /// The first tag whose `otherids` hold one of the entries: an exact (case-sensitive)
    /// match of a text element of the stored JSON array, never a pattern. A row whose
    /// `otherids` is not a JSON array is skipped.
    pub async fn get_tag_by_otherids(&self, otherids: OtherIds) -> Result<Option<Tag>> {
        if otherids.0.is_empty() {
            return Ok(None);
        }
        let row = self.connection.call(move |conn| {
            let placeholders = vec!["?"; otherids.0.len()].join(", ");
            // `json_each` and `json_type` fail on malformed JSON: such a row gives NULL,
            // no element, through the CASE (evaluated lazily).
            let sql = format!(
                "SELECT id, name, parent, type, alt, thumb, params, modified, added, generated, path, otherids FROM tags
                 WHERE EXISTS (SELECT 1 FROM json_each(
                     CASE WHEN json_valid(tags.otherids) THEN
                         CASE json_type(tags.otherids) WHEN 'array' THEN tags.otherids END
                     END
                 ) WHERE type = 'text' AND value IN ({placeholders}))
                 ORDER BY added, id LIMIT 1"
            );
            let mut query = conn.prepare(&sql)?;
            let row = query.query_row(params_from_iter(otherids.0.iter()), Self::row_to_tag).optional()?;
            Ok(row)
        }).await?;
        Ok(row)
    }

    /// The folder `name` under `parent` (a root tag when `None`), for a path: matched on
    /// its name only (case-insensitive), never on an alternative name.
    pub async fn get_child_tag_by_name(
        &self,
        parent: Option<String>,
        name: &str,
    ) -> Result<Option<Tag>> {
        let name = name.to_string();
        let row = self.connection.call(move |conn| {
            let mut query = conn.prepare(
                "SELECT id, name, parent, type, alt, thumb, params, modified, added, generated, path, otherids FROM tags
                 WHERE name = ?1 COLLATE NOCASE AND parent IS ?2 ORDER BY added, id LIMIT 1",
            )?;
            Ok(query.query_row(params![name, parent], Self::row_to_tag).optional()?)
        }).await?;
        Ok(row)
    }

    /// Whether other tags have this one as their parent (a folder).
    pub async fn tag_has_children(&self, tag_id: &str) -> Result<bool> {
        let tag_id = tag_id.to_string();
        let has = self
            .connection
            .call(move |conn| {
                Ok(conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM tags WHERE parent = ?)",
                    [tag_id],
                    |row| row.get(0),
                )?)
            })
            .await?;
        Ok(has)
    }

    /// Merges the tag `old_id` into `into`, in one transaction: `into` becomes a person's
    /// (not generated) and gets the old tag's name (when it differs), alternative names
    /// and ids; the relations move (`update_tag`'s `migrate_to`); its child tags move
    /// under `into` with their relations (as a tag move: their paths and their
    /// descendants' follow; a name `into` already has among its children is kept beside
    /// it, names are not unique among siblings); the old tag is deleted. Refused for
    /// `into` being the tag itself or one of its descendants. Answers what moved and
    /// what was deleted, for the events.
    pub async fn merge_tag(&self, old_id: &str, into: &str) -> Result<MergedTag> {
        let (old_id, into) = (old_id.to_string(), into.to_string());
        let merged = self
            .connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                let read = |id: &str| {
                    tx.query_row(
                        "SELECT id, name, parent, type, alt, thumb, params, modified, added, generated, path, otherids FROM tags WHERE id = ?",
                        [id],
                        Self::row_to_tag,
                    )
                    .optional()
                };
                let Some(old) = read(&old_id)? else {
                    return Ok(Err(Error::TagNotFound(old_id)));
                };
                let Some(target) = read(&into)? else {
                    return Ok(Err(Error::TagNotFound(into)));
                };
                let descendants: Vec<Tag> = {
                    let mut query = tx.prepare(
                        "WITH RECURSIVE descendants(id) AS (
                            SELECT id FROM tags WHERE parent = ?1
                            UNION
                            SELECT tags.id FROM tags JOIN descendants ON tags.parent = descendants.id
                        ) SELECT id, name, parent, type, alt, thumb, params, modified, added, generated, path, otherids
                          FROM tags WHERE id IN (SELECT id FROM descendants) AND id != ?1",
                    )?;
                    let rows = query.query_map([&old_id], Self::row_to_tag)?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()?
                };
                if into == old_id || descendants.iter().any(|tag| tag.id == into) {
                    return Ok(Err(Error::InvalidIdForAction(
                        "merge a tag into itself or one of its descendants".into(),
                        into,
                    )));
                }
                let mut add_alts = Vec::new();
                if old.name.to_lowercase() != target.name.to_lowercase() {
                    add_alts.push(old.name.clone());
                }
                add_alts.extend(old.alt.clone().unwrap_or_default());
                // Its ids too, each appended when missing: the target can hold several ids
                // of one model (AI tags) or of one plugin, and is found by any of them.
                let add_otherids = old
                    .otherids
                    .clone()
                    .map(|ids| ids.into_vec())
                    .filter(|ids| !ids.is_empty());
                let target = TagForUpdate {
                    generated: Some(false),
                    add_alts: (!add_alts.is_empty()).then_some(add_alts),
                    add_otherids,
                    ..Default::default()
                };
                if let Err(error) = Self::update_tag_tx(&tx, &into, target)? {
                    return Ok(Err(error));
                }
                let relations = TagForUpdate {
                    migrate_to: Some(into.clone()),
                    ..Default::default()
                };
                let holders = match Self::update_tag_tx(&tx, &old_id, relations)? {
                    Ok(holders) => holders,
                    Err(error) => return Ok(Err(error)),
                };
                // Its children move under the target, their subtrees with them.
                for child in descendants.iter().filter(|tag| tag.parent.as_deref() == Some(old_id.as_str())) {
                    let moved = TagForUpdate {
                        parent: Some(into.clone()),
                        ..Default::default()
                    };
                    if let Err(error) = Self::update_tag_tx(&tx, &child.id, moved)? {
                        return Ok(Err(error));
                    }
                }
                let mut moved = Vec::with_capacity(descendants.len());
                for tag in &descendants {
                    if let Some(tag) = read(&tag.id)? {
                        moved.push(tag);
                    }
                }
                Self::remove_tag_tx(&tx, &old_id)?;
                tx.commit()?;
                Ok(Ok(MergedTag {
                    holders,
                    deleted: vec![old],
                    moved,
                }))
            })
            .await??;
        Ok(merged)
    }

    /// Changes a tag. Answers what had it when its relations moved to another tag
    /// (`migrate_to`), nothing otherwise.
    pub async fn update_tag(&self, tag_id: &str, update: TagForUpdate) -> Result<TagHolders> {
        let id = tag_id.to_string();
        let holders = self
            .connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                let holders = match Self::update_tag_tx(&tx, &id, update)? {
                    Ok(holders) => holders,
                    Err(error) => return Ok(Err(error)),
                };
                tx.commit()?;
                Ok(Ok(holders))
            })
            .await??;
        Ok(holders)
    }

    fn tag_holders(tx: &rusqlite::Transaction, id: &str) -> rusqlite::Result<TagHolders> {
        let refs = |table: &str, column: &str| -> rusqlite::Result<Vec<String>> {
            let mut query = tx.prepare(&format!(
                "SELECT DISTINCT {column} FROM {table} WHERE tag_ref = ? AND {column} IS NOT NULL"
            ))?;
            let rows = query.query_map([id], |row| row.get::<_, String>(0))?;
            rows.collect()
        };
        Ok(TagHolders {
            medias: refs("media_tag_mapping", "media_ref")?,
            books: refs("book_tag_mapping", "book_ref")?,
            people: refs("people_tag_mapping", "people_ref")?,
        })
    }

    /// The writes of [`Self::update_tag`], in the caller's transaction.
    fn update_tag_tx(
        tx: &rusqlite::Transaction,
        id: &str,
        update: TagForUpdate,
    ) -> rusqlite::Result<std::result::Result<TagHolders, Error>> {
        {
            let mut holders = TagHolders::default();
            let existing_tag = tx.query_row(
                "SELECT id, name, parent, type, alt, thumb, params, modified, added, generated, path, otherids FROM tags WHERE id = ?",
                [&id], Self::row_to_tag,
            ).optional()?;
            let Some(existing_tag) = existing_tag else {
                return Ok(Err(Error::TagNotFound(id.to_string())));
            };
            // The relations move to another tag, one the library has: they are deleted here.
            if let Some(into) = &update.migrate_to {
                if into == id {
                    return Ok(Err(Error::InvalidIdForAction(
                        "move the relations of a tag to itself".into(),
                        into.clone(),
                    )));
                }
                let exists: bool = tx.query_row(
                    "SELECT EXISTS(SELECT 1 FROM tags WHERE id = ?)",
                    [into],
                    |row| row.get(0),
                )?;
                if !exists {
                    return Ok(Err(Error::TagNotFound(into.clone())));
                }
                holders = Self::tag_holders(tx, id)?;
            }
            // Validate against identities before changing any parent links.
            if let Some(parent_id) = update.parent.as_deref().filter(|id| !id.is_empty()) {
                let cyclic: bool = tx.query_row(
                    "WITH RECURSIVE subtree(id) AS (
                        SELECT id FROM tags WHERE id = ?1
                        UNION
                        SELECT tags.id FROM tags JOIN subtree ON tags.parent = subtree.id
                    ) SELECT EXISTS(SELECT 1 FROM subtree WHERE id = ?2)",
                    params![id, parent_id],
                    |row| row.get(0),
                )?;
                if cyclic {
                    return Ok(Err(Error::InvalidIdForAction(
                        "move tag beneath itself or its descendants".into(),
                        parent_id.into(),
                    )));
                }
            }
            let mut where_query = QueryBuilder::new();
            where_query.add_update(&update.name, "name");
            // An empty parent ID is an explicit move to root. Omission keeps
            // the current parent, preserving the existing PATCH contract.
            if update.parent.as_deref() == Some("") {
                where_query.add_nullify("parent");
            } else {
                where_query.add_update(&update.parent, "parent");
            }
            where_query.add_update(&update.kind, "type");

            let alts = replace_add_remove_from_array(
                existing_tag.alt.clone(),
                update.alt,
                update.add_alts,
                update.remove_alts,
            );
            // Empty segments dropped; no alternative name left: NULL, not "".
            let v = alts.clone().and_then(alts_column);
            if alts.is_some() && v.is_none() {
                where_query.add_nullify("alt");
            } else {
                where_query.add_update(&v, "alt");
            }

            where_query.add_update(&update.thumb, "thumb");
            where_query.add_update(&update.params, "params");

            let otherids = replace_add_remove_from_array(
                existing_tag.otherids.clone().map(|o| o.into_vec()),
                update.otherids.map(|o| o.into_vec()),
                update.add_otherids,
                update.remove_otherids,
            );
            let otherids: Option<OtherIds> = otherids.map(OtherIds::from);
            where_query.add_update(&otherids, "otherids");

            // Left out: kept as it is.
            where_query.add_update(&update.generated, "generated");

            let id_value = id.to_string();
            where_query.add_where(QueryWhereType::Equal("id", &id_value));

            // Nothing to set (a merge's `migrate_to` alone): no UPDATE.
            if !where_query.format_update().is_empty() {
                let update_sql = format!(
                    "UPDATE Tags SET {} {}",
                    where_query.format_update(),
                    where_query.format()
                );
                tx.execute(&update_sql, where_query.values())?;
            }

            if let Some(migrate_to) = &update.migrate_to {
                // Each media's row moves with the precedence of any write (`ADD_MEDIA_TAG`):
                // a person's choice wins over a model's score, between scores the higher.
                // Rows replaced and deleted, never updated, so the triggers bump `modified`.
                {
                    let mut rows = tx.prepare(
                        "SELECT media_ref, confidence, model FROM media_tag_mapping
                         WHERE tag_ref = ? AND media_ref IS NOT NULL",
                    )?;
                    let moved = rows
                        .query_map([&id], |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, Option<i64>>(1)?,
                                row.get::<_, Option<String>>(2)?,
                            ))
                        })?
                        .collect::<rusqlite::Result<Vec<_>>>()?;
                    let mut add = tx.prepare(super::medias::ADD_MEDIA_TAG)?;
                    for (media, confidence, model) in moved {
                        add.execute(params![media, migrate_to, confidence, model])?;
                    }
                }
                tx.execute("DELETE FROM media_tag_mapping WHERE tag_ref = ?", [&id])?;
                // Books: a person's choice (no confidence) wins, between scores the higher.
                tx.execute(
                    "INSERT OR REPLACE INTO book_tag_mapping (book_ref, tag_ref, confidence)
                     SELECT o.book_ref, ?1, o.confidence FROM book_tag_mapping o
                     WHERE o.tag_ref = ?2 AND NOT EXISTS (
                         SELECT 1 FROM book_tag_mapping t WHERE t.book_ref = o.book_ref AND t.tag_ref = ?1
                         AND (t.confidence IS NULL OR (o.confidence IS NOT NULL AND t.confidence >= o.confidence)))",
                    params![&migrate_to, id],
                )?;
                tx.execute("DELETE FROM book_tag_mapping WHERE tag_ref = ?", [&id])?;
                tx.execute(
                    "UPDATE OR IGNORE channel_tag_mapping SET tag_ref = ? WHERE tag_ref = ?",
                    params![&migrate_to, id],
                )?;
                tx.execute("DELETE FROM channel_tag_mapping WHERE tag_ref = ?", [&id])?;
                tx.execute(
                    "UPDATE OR IGNORE movie_tag_mapping SET tag_ref = ? WHERE tag_ref = ?",
                    params![&migrate_to, id],
                )?;
                tx.execute("DELETE FROM movie_tag_mapping WHERE tag_ref = ?", [&id])?;
                tx.execute(
                    "UPDATE OR IGNORE serie_tag_mapping SET tag_ref = ? WHERE tag_ref = ?",
                    params![&migrate_to, id],
                )?;
                tx.execute("DELETE FROM serie_tag_mapping WHERE tag_ref = ?", [&id])?;
                // People: added and deleted, never updated, so the triggers bump `modified`.
                tx.execute(
                    "INSERT OR IGNORE INTO people_tag_mapping (people_ref, tag_ref)
                     SELECT people_ref, ?1 FROM people_tag_mapping WHERE tag_ref = ?2",
                    params![&migrate_to, id],
                )?;
                tx.execute("DELETE FROM people_tag_mapping WHERE tag_ref = ?", [&id])?;
            }

            if update.name.is_some() || update.parent.is_some() {
                let new_path = match update.parent.as_deref() {
                    Some("") => "/".to_string(),
                    Some(parent_id) => {
                        let parent = tx.query_row(
                            "SELECT id, name, parent, type, alt, thumb, params, modified, added, generated, path, otherids FROM tags WHERE id = ?",
                            [parent_id], Self::row_to_tag,
                        )?;
                        parent.childs_path()
                    }
                    None => existing_tag.path.clone(),
                };
                let new_name = update.name.as_deref().unwrap_or(&existing_tag.name);
                let old_prefix = existing_tag.childs_path();
                let new_prefix = format!("{}{}/", new_path, new_name);
                let prefix_length = old_prefix.chars().count() as i64;
                tx.execute(
                    "UPDATE tags SET path = ? WHERE id = ?",
                    params![new_path, &existing_tag.id],
                )?;
                // Parent IDs identify the subtree even when sibling names match.
                // Replace only the leading ancestor path (SQLite counts characters).
                tx.execute(
                    "WITH RECURSIVE descendants(id) AS (
                        SELECT id FROM tags WHERE parent = ?3
                        UNION
                        SELECT tags.id FROM tags JOIN descendants ON tags.parent = descendants.id
                    ) UPDATE tags SET path = ?1 || substr(path, ?2 + 1)
                      WHERE id IN (SELECT id FROM descendants)",
                    params![new_prefix, prefix_length, id],
                )?;
            }

            Ok(Ok(holders))
        }
    }

    pub async fn add_tag(&self, tag: TagForInsert) -> Result<()> {
        self.connection.call( move |conn| {
            let new_path = if let Some(parent) = &tag.parent {
                let mut query_parent = conn.prepare("SELECT id, name, parent, type, alt, thumb, params, modified, added, generated, path, otherids FROM tags WHERE id = ?")?;
                let parent = query_parent.query_row(&[&parent],Self::row_to_tag)?;
                parent.childs_path()
            } else {
                String::from("/")
            };

            conn.execute("INSERT INTO tags (id, name, parent, type, alt, thumb, params, generated, path, otherids)
            VALUES (?, ?, ? ,?, ?, ?, ?, ?, ?, ?)", params![
                tag.id,
                tag.name,
                tag.parent,
                tag.kind,
                to_pipe_separated_optional(tag.alt),
                tag.thumb,
                tag.params,
                tag.generated,
                new_path,
                tag.otherids
            ])?;

            Ok(())
        }).await?;
        Ok(())
    }

    pub async fn get_or_create_path(
        &self,
        mut path: Vec<&str>,
        template: TagForUpdate,
    ) -> Result<Tag> {
        let path_string = path.join("/");
        let tag_by_path = self
            .get_tags(TagQuery::new_with_path(path_string))
            .await?
            .into_iter()
            .nth(0);
        if let Some(tag) = tag_by_path {
            return Ok(tag);
        }
        let mut parent: Option<String> = None;

        let last_element = path
            .pop()
            .ok_or(Error::ServiceError("Empty path".into(), None))?;

        for element in path {
            let previous_parent = parent.clone();

            // A folder by its name only, a root tag first.
            let folder = self
                .get_child_tag_by_name(previous_parent.clone(), element)
                .await?;
            parent = if let Some(parent) = folder {
                Some(parent.id.clone())
            } else {
                let id = nanoid!();
                // A folder: the alternative names are the last element's.
                self.add_tag(TagForInsert {
                    id: id.clone(),
                    name: element.to_string(),
                    parent: previous_parent,
                    generated: template.generated.unwrap_or(false),
                    ..Default::default()
                })
                .await?;
                Some(id)
            }
        }

        let mut all_names = template.alt.clone().unwrap_or(vec![]);
        all_names.insert(0, last_element.to_string());

        for name in all_names {
            // `get_tags` sets no parent condition for `None`: checked here.
            let tag_by_name_and_parent = self
                .get_tags(TagQuery::new_with_name_and_parent(&name, parent.clone()))
                .await?
                .into_iter()
                .find(|tag| tag.parent == parent);
            if let Some(tag) = tag_by_name_and_parent {
                return Ok(tag);
            }
        }
        let new_tag_id = nanoid!();
        self.add_tag(TagForInsert {
            id: new_tag_id.clone(),
            name: last_element.to_string(),
            parent: parent.and_then(|t| Some(t.clone())),
            generated: template.generated.unwrap_or(false),
            alt: template.alt.clone(),
            ..Default::default()
        })
        .await?;
        let result_tag = self
            .get_tag(&new_tag_id)
            .await?
            .ok_or(Error::TagNotFound(new_tag_id.clone()))?;
        Ok(result_tag)
    }

    pub async fn remove_tag(&self, tag_id: String) -> Result<()> {
        self.connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                Self::remove_tag_tx(&tx, &tag_id)?;
                tx.commit()?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// The writes of [`Self::remove_tag`], in the caller's transaction.
    fn remove_tag_tx(tx: &rusqlite::Transaction, tag_id: &str) -> rusqlite::Result<()> {
        {
            {
                // Its descendants by `parent`, never by path: a path names no tag alone (no
                // UNIQUE(parent, name), `/` may be in a name). Their relations go first, then
                // their rows, deepest first: each has no child left when its cascade trigger
                // runs, nor has the tag itself.
                let descendants: Vec<String> = {
                    let mut query = tx.prepare(
                        "WITH RECURSIVE descendants(id, depth) AS (
                        SELECT id, 1 FROM tags WHERE parent = ?1
                        UNION
                        SELECT tags.id, descendants.depth + 1 FROM tags
                            JOIN descendants ON tags.parent = descendants.id
                    ) SELECT id FROM descendants GROUP BY id ORDER BY max(depth) DESC",
                    )?;
                    let rows = query.query_map([&tag_id], |row| row.get(0))?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()?
                };
                {
                    let mut deletes = [
                        "media_tag_mapping",
                        "book_tag_mapping",
                        "channel_tag_mapping",
                        "movie_tag_mapping",
                        "serie_tag_mapping",
                        "tags",
                    ]
                    .iter()
                    .map(|table| {
                        let column = if *table == "tags" { "id" } else { "tag_ref" };
                        tx.prepare(&format!("DELETE FROM {table} WHERE {column} = ?1"))
                    })
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                    for descendant in &descendants {
                        for delete in deletes.iter_mut() {
                            delete.execute([descendant])?;
                        }
                    }
                }

                tx.execute("DELETE FROM tags WHERE id = ?", [&tag_id])?;
                tx.execute("DELETE FROM book_tag_mapping  WHERE tag_ref = ?", [&tag_id])?;
                tx.execute(
                    "DELETE FROM media_tag_mapping  WHERE tag_ref = ?",
                    [&tag_id],
                )?;
                tx.execute(
                    "DELETE FROM channel_tag_mapping WHERE tag_ref = ?",
                    [&tag_id],
                )?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::store::sql::library::UNDO_MEDIA_RECORD;

    async fn tag_root_store() -> SqliteLibraryStore {
        let store =
            SqliteLibraryStore::new(tokio_rusqlite::Connection::open_in_memory().await.unwrap())
                .await
                .unwrap();
        for (id, name, parent) in [
            ("p", "Parent", None),
            ("t", "Tag_%é", Some("p")),
            ("c", "Child", Some("t")),
            ("duplicate", "Tag_%é", Some("p")),
            ("duplicate-child", "Duplicate child", Some("duplicate")),
            ("grandchild", "Grandchild", Some("c")),
            ("other", "TagXXé", Some("p")),
            ("other-child", "Other child", Some("other")),
        ] {
            store
                .add_tag(TagForInsert {
                    id: id.into(),
                    name: name.into(),
                    parent: parent.map(str::to_string),
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        store
    }

    #[tokio::test]
    async fn relations_move_only_to_another_tag_the_library_has() {
        let store = tag_root_store().await;
        store
            .connection
            .call(|conn| {
                conn.execute_batch(
                    "INSERT INTO people(id, name) VALUES ('alice', 'Alice');
                     INSERT INTO people_tag_mapping(people_ref, tag_ref) VALUES ('alice', 't');",
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let move_to = async |into: &str| {
            let update = TagForUpdate {
                migrate_to: Some(into.into()),
                ..Default::default()
            };
            store.update_tag("t", update).await
        };
        let tags = async || store.get_person("alice").await.unwrap().unwrap().tags;
        assert!(move_to("t").await.is_err());
        assert!(move_to("missing").await.is_err());
        assert_eq!(tags().await, Some(vec!["t".to_string()]));
        assert_eq!(move_to("other").await.unwrap().people, ["alice"]);
        assert_eq!(tags().await, Some(vec!["other".to_string()]));
    }

    #[tokio::test]
    async fn tag_merge_retargets_title_relations() {
        let store = tag_root_store().await;
        store
            .connection
            .call(move |conn| {
                conn.execute_batch(
                    "INSERT INTO movies(id,name) VALUES ('movie','Movie');
                INSERT INTO series(id,name) VALUES ('show','Show');
                INSERT INTO movie_tag_mapping(movie_ref,tag_ref) VALUES ('movie','t');
                INSERT INTO serie_tag_mapping(serie_ref,tag_ref) VALUES ('show','t');",
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let (movie_modified, serie_modified): (i64, i64) = store
            .connection
            .call(|conn| {
                Ok((
                    conn.query_row(
                        "SELECT modified FROM movies WHERE id = 'movie'",
                        [],
                        |row| row.get(0),
                    )?,
                    conn.query_row("SELECT modified FROM series WHERE id = 'show'", [], |row| {
                        row.get(0)
                    })?,
                ))
            })
            .await
            .unwrap();

        store
            .update_tag(
                "t",
                TagForUpdate {
                    migrate_to: Some("other".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();

        store
            .connection
            .call(move |conn| {
                let movie: String = conn.query_row(
                    "SELECT tag_ref FROM movie_tag_mapping WHERE movie_ref = 'movie'",
                    [],
                    |row| row.get(0),
                )?;
                let serie: String = conn.query_row(
                    "SELECT tag_ref FROM serie_tag_mapping WHERE serie_ref = 'show'",
                    [],
                    |row| row.get(0),
                )?;
                assert_eq!(movie, "other");
                assert_eq!(serie, "other");
                let updated_movie: i64 = conn.query_row(
                    "SELECT modified FROM movies WHERE id = 'movie'",
                    [],
                    |row| row.get(0),
                )?;
                let updated_serie: i64 =
                    conn.query_row("SELECT modified FROM series WHERE id = 'show'", [], |row| {
                        row.get(0)
                    })?;
                assert!(updated_movie > movie_modified);
                assert!(updated_serie > serie_modified);
                Ok(())
            })
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn tag_root_move_updates_descendants_and_is_retryable() {
        let store = tag_root_store().await;
        for _ in 0..2 {
            store
                .update_tag(
                    "t",
                    TagForUpdate {
                        parent: Some(String::new()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            let tag = store.get_tag("t").await.unwrap().unwrap();
            assert_eq!(tag.parent, None);
            assert_eq!(tag.path, "/");
            let descendants = store.get_tag_descendants(&tag.id).await.unwrap();
            assert_eq!(descendants.len(), 2);
            assert_eq!(
                store.get_tag("grandchild").await.unwrap().unwrap().path,
                "/Tag_%é/Child/"
            );
            assert_eq!(
                store
                    .get_tag("duplicate-child")
                    .await
                    .unwrap()
                    .unwrap()
                    .path,
                "/Parent/Tag_%é/"
            );
            assert_eq!(store.get_tag("c").await.unwrap().unwrap().path, "/Tag_%é/");
            assert_eq!(
                store.get_tag("other-child").await.unwrap().unwrap().path,
                "/Parent/TagXXé/"
            );
        }
    }

    #[tokio::test]
    async fn tag_root_descendant_events_exclude_same_named_siblings() {
        for move_to_root in [false, true] {
            let store = tag_root_store().await;
            if move_to_root {
                store
                    .update_tag(
                        "duplicate",
                        TagForUpdate {
                            parent: Some(String::new()),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            } else {
                store
                    .update_tag(
                        "t",
                        TagForUpdate {
                            name: Some("Unique".into()),
                            ..Default::default()
                        },
                    )
                    .await
                    .unwrap();
            }
            store
                .update_tag(
                    "t",
                    TagForUpdate {
                        parent: move_to_root.then(String::new),
                        name: Some("Tag_%é".into()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();

            let tag = store.get_tag("t").await.unwrap().unwrap();
            let sibling = store.get_tag("duplicate").await.unwrap().unwrap();
            assert_eq!(tag.childs_path(), sibling.childs_path());
            let mut ids: Vec<_> = store
                .get_tag_descendants(&tag.id)
                .await
                .unwrap()
                .into_iter()
                .map(|tag| tag.id)
                .collect();
            ids.sort();
            assert_eq!(ids, vec!["c", "grandchild"]);
            let sibling_descendants = store.get_tag_descendants(&sibling.id).await.unwrap();
            assert_eq!(sibling_descendants.len(), 1);
            assert_eq!(sibling_descendants[0].id, "duplicate-child");
        }
    }

    #[tokio::test]
    async fn tag_root_move_with_rename_updates_descendants_once() {
        let store = tag_root_store().await;
        store
            .update_tag(
                "t",
                TagForUpdate {
                    parent: Some(String::new()),
                    name: Some("Renamed".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(store.get_tag("c").await.unwrap().unwrap().path, "/Renamed/");
    }

    #[tokio::test]
    async fn tag_root_overlapping_rename_and_move_preserve_paths() {
        let store = tag_root_store().await;
        let (rename, move_to_root) = tokio::join!(
            store.update_tag(
                "t",
                TagForUpdate {
                    name: Some("Renamed".into()),
                    ..Default::default()
                }
            ),
            store.update_tag(
                "t",
                TagForUpdate {
                    parent: Some(String::new()),
                    ..Default::default()
                }
            ),
        );
        rename.unwrap();
        move_to_root.unwrap();
        let tag = store.get_tag("t").await.unwrap().unwrap();
        assert_eq!(tag.name, "Renamed");
        assert_eq!(tag.parent, None);
        assert_eq!(
            store.get_tag("c").await.unwrap().unwrap().path,
            tag.childs_path()
        );
        assert_eq!(
            store.get_tag("grandchild").await.unwrap().unwrap().path,
            "/Renamed/Child/"
        );
    }

    #[tokio::test]
    async fn tag_root_move_to_duplicate_siblings_child_is_valid() {
        let store = tag_root_store().await;
        store
            .update_tag(
                "t",
                TagForUpdate {
                    parent: Some("duplicate-child".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            store.get_tag("c").await.unwrap().unwrap().path,
            "/Parent/Tag_%é/Duplicate child/Tag_%é/"
        );
    }

    #[tokio::test]
    async fn tag_root_omission_preserves_parent_and_invalid_moves_roll_back() {
        let store = tag_root_store().await;
        store
            .update_tag(
                "t",
                TagForUpdate {
                    name: Some("Renamed".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            store.get_tag("t").await.unwrap().unwrap().parent.as_deref(),
            Some("p")
        );
        for parent in ["missing", "t", "c"] {
            let error = store
                .update_tag(
                    "t",
                    TagForUpdate {
                        parent: Some(parent.into()),
                        ..Default::default()
                    },
                )
                .await
                .unwrap_err();
            if parent != "missing" {
                assert_eq!(
                    error.client_status_and_error().0,
                    hyper::StatusCode::BAD_REQUEST
                );
            }
            assert_eq!(
                store.get_tag("t").await.unwrap().unwrap().parent.as_deref(),
                Some("p")
            );
        }
        store
            .update_tag(
                "t",
                TagForUpdate {
                    parent: Some("other".into()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        assert_eq!(
            store.get_tag("c").await.unwrap().unwrap().path,
            "/Parent/TagXXé/Renamed/"
        );
    }

    async fn insert_raw_tags(
        store: &SqliteLibraryStore,
        tags: &[(&str, Option<&str>, Option<&str>)],
    ) {
        let tags: Vec<(String, Option<String>, Option<String>)> = tags
            .iter()
            .map(|(id, alt, otherids)| {
                (
                    id.to_string(),
                    alt.map(str::to_string),
                    otherids.map(str::to_string),
                )
            })
            .collect();
        store
            .connection
            .call(move |conn| {
                for (id, alt, otherids) in tags {
                    conn.execute(
                        "INSERT INTO tags (id, name, alt, otherids, path) VALUES (?, ?, ?, ?, '/')",
                        params![id, id, alt, otherids],
                    )?;
                }
                Ok(())
            })
            .await
            .unwrap();
    }

    async fn raw_tags(store: &SqliteLibraryStore) -> Vec<(String, Option<String>, Option<String>)> {
        store
            .connection
            .call(|conn| {
                let mut query = conn.prepare("SELECT id, alt, otherids FROM tags ORDER BY id")?;
                let rows =
                    query.query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await
            .unwrap()
    }

    async fn run_ai_id_migration(store: &SqliteLibraryStore) -> usize {
        store
            .connection
            .call(|conn| Ok(move_ai_ids_to_otherids(conn)?))
            .await
            .unwrap()
    }

    #[test]
    fn known_ai_ids_are_a_known_prefix_and_digits() {
        for id in ["wd-v1-4-tags:475775", "wd-v3:212816", "ram-plus:17"] {
            assert!(is_known_ai_id(id), "{id}");
        }
        for alt in [
            "wd-v3:",
            "wd-v3:12a",
            "custom-model:12",
            "WD-V3:12",
            "dog",
            "wd-v3",
            " wd-v3:12",
        ] {
            assert!(!is_known_ai_id(alt), "{alt}");
        }
    }

    #[test]
    fn a_models_prefix_is_all_before_the_last_colon() {
        assert!(is_ai_id_of("my:model:12", &["my:model"]));
        assert!(!is_ai_id_of("my:model:12", &["my"]));
        assert!(!is_ai_id_of("my:12", &["my:model"]));
        assert!(!is_ai_id_of("my:model:", &["my:model"]));
    }

    #[tokio::test]
    async fn the_migration_moves_known_ai_ids_to_otherids() {
        let store =
            SqliteLibraryStore::new(tokio_rusqlite::Connection::open_in_memory().await.unwrap())
                .await
                .unwrap();
        insert_raw_tags(
            &store,
            &[
                ("a-only-id", Some("wd-v1-4-tags:4939"), None),
                (
                    "b-mixed",
                    Some("0|bathtub|wd-v1-4-tags:8696|wd-v1-4-tags:372"),
                    None,
                ),
                (
                    "c-builtin",
                    Some("wd-v3:5|dog alt|ram-plus:17"),
                    Some("[\"@someone\"]"),
                ),
                ("d-already", Some("ram-plus:17"), Some("[\"ram-plus:17\"]")),
                ("e-other-prefix", Some("custom-model:7|cat"), None),
                ("f-not-an-id", Some("wd-v3:12a|wd-v3:"), Some("[]")),
                ("g-no-alt", None, Some("[\"tmdb:18\"]")),
                ("h-bad-otherids", Some("wd-v3:5"), Some("not json")),
                ("i-empty-segments", Some("|wd-v1-4-tags:4939|"), None),
                ("j-empty-kept", Some("|cat||wd-v3:5|"), None),
            ],
        )
        .await;

        assert_eq!(run_ai_id_migration(&store).await, 6);
        let tags = raw_tags(&store).await;
        let expected: Vec<(String, Option<String>, Option<String>)> = [
            ("a-only-id", None, Some("[\"wd-v1-4-tags:4939\"]")),
            (
                "b-mixed",
                Some("0|bathtub"),
                Some("[\"wd-v1-4-tags:8696\",\"wd-v1-4-tags:372\"]"),
            ),
            (
                "c-builtin",
                Some("dog alt"),
                Some("[\"@someone\",\"wd-v3:5\",\"ram-plus:17\"]"),
            ),
            ("d-already", None, Some("[\"ram-plus:17\"]")),
            ("e-other-prefix", Some("custom-model:7|cat"), None),
            ("f-not-an-id", Some("wd-v3:12a|wd-v3:"), Some("[]")),
            ("g-no-alt", None, Some("[\"tmdb:18\"]")),
            ("h-bad-otherids", Some("wd-v3:5"), Some("not json")),
            ("i-empty-segments", None, Some("[\"wd-v1-4-tags:4939\"]")),
            ("j-empty-kept", Some("cat"), Some("[\"wd-v3:5\"]")),
        ]
        .into_iter()
        .map(|(id, alt, otherids)| (id.into(), alt.map(Into::into), otherids.map(Into::into)))
        .collect();
        assert_eq!(tags, expected);
        // Moved ids are found through `otherids`.
        let found = store
            .get_tag_by_otherids(OtherIds(vec!["wd-v1-4-tags:372".into()]))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.id, "b-mixed");
        // A second run changes nothing.
        assert_eq!(run_ai_id_migration(&store).await, 0);
        assert_eq!(raw_tags(&store).await, expected);
    }

    #[tokio::test]
    async fn the_migration_leaves_a_library_without_ai_ids_untouched() {
        let store =
            SqliteLibraryStore::new(tokio_rusqlite::Connection::open_in_memory().await.unwrap())
                .await
                .unwrap();
        assert_eq!(run_ai_id_migration(&store).await, 0);
        let tags = [
            ("dog", Some("doggy|puppy"), None),
            ("drama", None, Some("[\"tmdb:18\"]")),
            ("empty", Some(""), None),
        ];
        insert_raw_tags(&store, &tags).await;
        let before = raw_tags(&store).await;
        assert_eq!(run_ai_id_migration(&store).await, 0);
        assert_eq!(raw_tags(&store).await, before);
    }

    async fn new_store() -> SqliteLibraryStore {
        SqliteLibraryStore::new(tokio_rusqlite::Connection::open_in_memory().await.unwrap())
            .await
            .unwrap()
    }

    async fn user_version(store: &SqliteLibraryStore) -> usize {
        store
            .connection
            .call(|conn| Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?))
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_version_69_library_moves_its_ai_ids_through_migrate() {
        let store = new_store().await;
        let latest = user_version(&store).await;
        assert!(latest >= 70);
        // Back to version 69, with the ids still among alternative names.
        store
            .connection
            .call(|conn| {
                conn.execute_batch(UNDO_MEDIA_RECORD)?;
                Ok(conn.pragma_update(None, "user_version", 69)?)
            })
            .await
            .unwrap();
        insert_raw_tags(
            &store,
            &[
                (
                    "mixed",
                    Some("0|bathtub|wd-v1-4-tags:8696|wd-v1-4-tags:372"),
                    None,
                ),
                ("only", Some("|ram-plus:17|"), Some("[\"tmdb:18\"]")),
                ("none", Some("doggy|puppy"), None),
            ],
        )
        .await;

        store.migrate().await.unwrap();
        assert_eq!(user_version(&store).await, latest);
        let expected: Vec<(String, Option<String>, Option<String>)> = [
            (
                "mixed",
                Some("0|bathtub"),
                Some("[\"wd-v1-4-tags:8696\",\"wd-v1-4-tags:372\"]"),
            ),
            ("none", Some("doggy|puppy"), None),
            ("only", None, Some("[\"tmdb:18\",\"ram-plus:17\"]")),
        ]
        .into_iter()
        .map(|(id, alt, otherids)| (id.into(), alt.map(Into::into), otherids.map(Into::into)))
        .collect();
        assert_eq!(raw_tags(&store).await, expected);
        let found = store
            .get_tag_by_otherids(OtherIds(vec!["wd-v1-4-tags:8696".into()]))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.id, "mixed");
        // Current: a second migrate changes nothing.
        store.migrate().await.unwrap();
        assert_eq!(raw_tags(&store).await, expected);
    }

    #[tokio::test]
    async fn otherids_match_whole_entries_exactly() {
        let store = new_store().await;
        insert_raw_tags(
            &store,
            &[
                ("builtin", None, Some("[\"wd-v3:1\"]")),
                ("quoted", None, Some(r#"["x", "a\"b:2"]"#)),
                ("number", None, Some("[1]")),
                ("bad", None, Some("not json")),
                ("object", None, Some(r#"{"wd_v3:1": "wd_v3:1"}"#)),
                ("text", None, Some("\"wd_v3:1\"")),
            ],
        )
        .await;
        let store = &store;
        let find = move |id: &str| {
            let otherids = OtherIds(vec![id.to_string()]);
            async move {
                store
                    .get_tag_by_otherids(otherids)
                    .await
                    .unwrap()
                    .map(|tag| tag.id)
            }
        };
        assert_eq!(find("wd-v3:1").await.as_deref(), Some("builtin"));
        // `_` is no wildcard, the case counts, a part of an entry is no entry.
        assert_eq!(find("wd_v3:1").await, None);
        assert_eq!(find("WD-V3:1").await, None);
        assert_eq!(find("wd-v3:").await, None);
        assert_eq!(find("%").await, None);
        // Only text elements.
        assert_eq!(find("1").await, None);
        // JSON escaping is followed.
        assert_eq!(find("a\"b:2").await.as_deref(), Some("quoted"));
        // Any of several entries.
        let any = store
            .get_tag_by_otherids(OtherIds(vec!["x:1".into(), "wd-v3:1".into()]))
            .await
            .unwrap()
            .map(|tag| tag.id);
        assert_eq!(any.as_deref(), Some("builtin"));
    }

    #[tokio::test]
    async fn names_with_alt_match_whole_names_without_wildcards() {
        let store = new_store().await;
        insert_raw_tags(&store, &[("dashed", Some("my-model:1|Doggy"), None)]).await;
        let store = &store;
        let find = move |name: &str| {
            let query = TagQuery::new_with_name(name);
            async move {
                store
                    .get_tags(query)
                    .await
                    .unwrap()
                    .into_iter()
                    .map(|tag| tag.id)
                    .collect::<Vec<_>>()
            }
        };
        assert!(find("my_model:1").await.is_empty());
        assert!(find("my-model:%").await.is_empty());
        assert!(find("model:1").await.is_empty());
        assert_eq!(find("my-model:1").await, ["dashed"]);
        // Case-insensitive, as before.
        assert_eq!(find("doggy").await, ["dashed"]);
        assert_eq!(find("DASHED").await, ["dashed"]);
    }

    #[tokio::test]
    async fn an_update_keeps_generated_and_writes_no_empty_alt() {
        let store = new_store().await;
        store
            .add_tag(TagForInsert {
                id: "t".into(),
                name: "t".into(),
                alt: Some(vec!["a".into(), "".into()]),
                generated: true,
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .update_tag(
                "t",
                TagForUpdate {
                    remove_alts: Some(vec!["a".into()]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let tag = store.get_tag("t").await.unwrap().unwrap();
        assert!(tag.generated);
        assert_eq!(
            raw_tags(&store).await,
            [("t".to_string(), None, None)],
            "alt NULL"
        );
    }

    #[tokio::test]
    async fn a_merge_keeps_a_persons_choice_and_moves_the_books_too() {
        let store = tag_root_store().await;
        store
            .connection
            .call(|conn| {
                conn.execute_batch(
                    "INSERT INTO medias(id,name,modified) VALUES ('m1','m1',1), ('m2','m2',1), ('m3','m3',1);
                     -- m1: a person's choice on the old tag, a model's score on the target.
                     INSERT INTO media_tag_mapping(media_ref,tag_ref,confidence,model) VALUES
                        ('m1','t',NULL,NULL), ('m1','other',60,'wd-v3'),
                     -- m2: a model's score on the old tag, a person's on the target.
                        ('m2','t',90,'wd-v3'), ('m2','other',NULL,NULL),
                     -- m3: only on the old tag.
                        ('m3','t',40,'ram-plus'), (NULL,'t',50,'wd-v3');
                     UPDATE medias SET modified = 1;
                     INSERT INTO books(id,name) VALUES ('b1','B1'), ('b2','B2');
                     INSERT INTO book_tag_mapping(book_ref,tag_ref,confidence) VALUES
                        ('b1','t',NULL), ('b1','other',50), ('b2','t',70);",
                )?;
                Ok(())
            })
            .await
            .unwrap();
        let mut merged = store.merge_tag("t", "other").await.unwrap();
        // An old database's row without a media is skipped, never read.
        merged.holders.medias.sort();
        assert_eq!(merged.holders.medias, ["m1", "m2", "m3"]);
        merged.holders.books.sort();
        assert_eq!(merged.holders.books, ["b1", "b2"]);
        assert_eq!(
            merged
                .deleted
                .iter()
                .map(|tag| tag.id.as_str())
                .collect::<Vec<_>>(),
            ["t"]
        );
        // Its children move under the target, its grandchildren with them.
        let moved: Vec<(&str, Option<&str>, &str)> = merged
            .moved
            .iter()
            .map(|tag| (tag.id.as_str(), tag.parent.as_deref(), tag.path.as_str()))
            .collect();
        assert_eq!(
            moved,
            [
                ("c", Some("other"), "/Parent/TagXXé/"),
                ("grandchild", Some("c"), "/Parent/TagXXé/Child/")
            ]
        );
        let stored = store.get_tag("grandchild").await.unwrap().unwrap();
        assert_eq!(stored.path, "/Parent/TagXXé/Child/");
        let (medias, books, modified) = store
            .connection
            .call(|conn| {
                let mut query = conn.prepare(
                    "SELECT media_ref, tag_ref, confidence, model FROM media_tag_mapping
                     ORDER BY media_ref, tag_ref",
                )?;
                let medias = query
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<i64>>(2)?,
                            row.get::<_, Option<String>>(3)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let mut query = conn.prepare(
                    "SELECT book_ref, tag_ref, confidence FROM book_tag_mapping
                     ORDER BY book_ref, tag_ref",
                )?;
                let books = query
                    .query_map([], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, Option<i64>>(2)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let modified: i64 =
                    conn.query_row("SELECT MIN(modified) FROM medias", [], |row| row.get(0))?;
                Ok((medias, books, modified))
            })
            .await
            .unwrap();
        assert_eq!(
            medias,
            [
                ("m1", None, None),
                ("m2", None, None),
                ("m3", Some(40), Some("ram-plus")),
            ]
            .map(|(media, confidence, model)| (
                media.to_string(),
                "other".to_string(),
                confidence,
                model.map(str::to_string)
            ))
        );
        assert_eq!(
            books,
            [("b1", None), ("b2", Some(70))].map(|(book, confidence)| (
                book.to_string(),
                "other".to_string(),
                confidence
            ))
        );
        // Every media changed is marked modified.
        assert!(modified > 1, "{modified}");
    }
}
