use rs_plugin_common_interfaces::{
    domain::{other_ids::OtherIds, rs_ids::RsIds},
    url::RsLink,
};
use rusqlite::{OptionalExtension, Row, params, params_from_iter, types::FromSqlError};

use super::{Result, SqliteLibraryStore};
use crate::model::Error;
use crate::{
    domain::people::{FaceBBox, FaceEmbedding, Person, UnassignedFace},
    model::{
        people::{PeopleQuery, PersonForInsert, PersonForUpdate},
        store::{
            from_pipe_separated_optional,
            sql::{
                OrderBuilder, QueryBuilder, QueryWhereType, RsQueryBuilder, SqlOrder, SqlWhereType,
                deserialize_from_row, pagination_clause,
            },
            to_pipe_separated_optional,
        },
    },
    plugins::sources::error::SourcesError,
    tools::{array_tools::replace_add_remove_from_array, serialization::optional_serde_to_string},
};

/// What a person's merge into another moved: their faces, the medias they were on, their
/// tags.
#[derive(Debug, Default)]
pub struct TransferredPerson {
    pub faces: usize,
    pub medias: Vec<String>,
    /// Whether the person merged into got tags of theirs.
    pub tagged: bool,
}

impl SqliteLibraryStore {
    const PEOPLE_COLUMNS: [&str; 21] = [
        "id",
        "name",
        "socials",
        "type",
        "alt",
        "portrait",
        "params",
        "birthday",
        "modified",
        "added",
        "posterv",
        "generated",
        "imdb",
        "slug",
        "tmdb",
        "trakt",
        "death",
        "gender",
        "country",
        "bio",
        "otherids",
    ];
    /// How many columns [`Self::people_fields`] selects.
    pub(super) const PEOPLE_FIELDS_COUNT: usize = Self::PEOPLE_COLUMNS.len() + 1;

    /// What [`Self::row_to_person`] reads, of the table `people` under the name `table`:
    /// its columns, then the person's tags.
    pub(super) fn people_fields(table: &str) -> String {
        let columns = Self::PEOPLE_COLUMNS
            .map(|column| format!("{table}.{column}"))
            .join(", ");
        format!(
            "{columns}, (SELECT GROUP_CONCAT(tag_ref) FROM people_tag_mapping WHERE people_ref = {table}.id)"
        )
    }

    pub(super) fn row_to_person(row: &Row) -> rusqlite::Result<Person> {
        Ok(Person {
            id: row.get(0)?,
            name: row.get(1)?,
            socials: deserialize_from_row(row, 2)?,
            kind: row.get(3)?,
            alt: from_pipe_separated_optional(row.get(4)?),
            portrait: row.get(5)?,
            params: row.get(6)?,
            birthday: row.get(7)?,
            modified: row.get(8)?,
            added: row.get(9)?,
            posterv: row.get(10)?,
            generated: row.get(11)?,

            imdb: row.get(12)?,
            slug: row.get(13)?,
            tmdb: row.get(14)?,
            trakt: row.get(15)?,

            death: row.get(16)?,
            gender: row.get(17)?,
            country: row.get(18)?,
            bio: row.get(19)?,
            otherids: row.get(20)?,
            tags: row
                .get::<_, Option<String>>(21)?
                .map(|tags| tags.split(',').map(str::to_string).collect()),
        })
    }

    /// Puts tags on a person, in the caller's transaction: those the library has, while
    /// it still has the person.
    fn add_person_tags(
        tx: &rusqlite::Transaction,
        person_id: &str,
        tags: &[String],
    ) -> rusqlite::Result<()> {
        let mut add = tx.prepare(
            "INSERT OR IGNORE INTO people_tag_mapping (people_ref, tag_ref)
             SELECT ?1, id FROM tags WHERE id = ?2
             AND EXISTS (SELECT 1 FROM people WHERE id = ?1)",
        )?;
        for tag in tags {
            add.execute([person_id, tag])?;
        }
        Ok(())
    }

    pub async fn get_people(&self, query: PeopleQuery) -> Result<Vec<Person>> {
        let pagination = pagination_clause(query.limit, query.offset)?;
        let row = self.connection.call( move |conn| {
            let mut where_query = RsQueryBuilder::new();
            if let Some(q) = query.after {
                where_query.add_where(SqlWhereType::After("modified".to_owned(), Box::new(q)));
            }
            if query.after.is_some() {
                where_query.add_oder(OrderBuilder::new("modified".to_string(), SqlOrder::ASC));
                where_query.add_oder(OrderBuilder::new("id".to_string(), SqlOrder::ASC));
            } else {
                if query.name.is_some() {
                    where_query.add_oder(OrderBuilder::new("score".to_string(), SqlOrder::DESC));
                }
                where_query.add_oder(OrderBuilder::new("name".to_string(), SqlOrder::ASC));
                where_query.add_oder(OrderBuilder::new("id".to_string(), SqlOrder::ASC));
            }


            let mut score = "".to_string();
            if let Some(q) = query.name {
                let quoted = q.replace('\'', "''");
                score = format!(",
(case
when name = '{}' then 100
when socials like '%\"id\":\"{}\"%'  then 20
when (alt like '%|{}|%' or  alt like '{}|%'  or  alt like '%|{}'  or alt = '{}' COLLATE NOCASE ) then 10
else 0 end) as score", quoted, quoted, quoted, quoted, quoted, quoted);
                let name_queries = vec![SqlWhereType::EqualWithAlt("name".to_owned(), "alt".to_owned(), "|".to_owned(), Box::new(q.clone())),
                SqlWhereType::Like("socials".to_owned(), Box::new(format!("%\"id\":\"{}\"%", q)))];
                where_query.add_where(SqlWhereType::Or(name_queries));
            }

            let mut query = conn.prepare(&format!("SELECT {}{}  FROM people {}{}{}", Self::people_fields("people"), score, where_query.format(), where_query.format_order(), pagination))?;

            //println!("sql: {:?}", query.expanded_sql());

            let rows = query.query_map(
            where_query.values(), Self::row_to_person,
            )?;
            let backups:Vec<Person> = rows.collect::<std::result::Result<Vec<Person>, rusqlite::Error>>()?;
            Ok(backups)
        }).await?;
        Ok(row)
    }
    pub async fn get_person(&self, credential_id: &str) -> Result<Option<Person>> {
        let credential_id = credential_id.to_string();
        let row = self
            .connection
            .call(move |conn| Ok(Self::person_in(conn, &credential_id)?))
            .await?;
        Ok(row)
    }

    pub async fn get_person_by_external_id(&self, ids: RsIds) -> Result<Option<Person>> {
        Ok(self
            .connection
            .call(move |conn| Ok(Self::find_person_by_ids(conn, &ids)?))
            .await?)
    }

    pub async fn update_person(&self, person_id: &str, mut update: PersonForUpdate) -> Result<()> {
        let id = person_id.to_string();
        let found = self
            .connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                let Some(existing) = Self::person_in(&tx, &id)? else {
                    return Ok(false);
                };
                // A person made from a group of faces is named: no longer generated.
                if update.generated.is_none()
                    && update
                        .name
                        .as_ref()
                        .is_some_and(|name| *name != existing.name)
                {
                    update.generated = Some(false);
                }
                let mut where_query = QueryBuilder::new();

                where_query.add_update(&update.name, "name");
                where_query.add_update(&update.kind, "type");
                where_query.add_update(&update.portrait, "portrait");
                where_query.add_update(&update.params, "params");
                where_query.add_update(&update.birthday, "birthday");
                where_query.add_update(&update.generated, "generated");

                where_query.add_update(&update.imdb, "imdb");
                where_query.add_update(&update.slug, "slug");
                where_query.add_update(&update.tmdb, "tmdb");
                where_query.add_update(&update.trakt, "trakt");

                where_query.add_update(&update.bio, "bio");
                where_query.add_update(&update.gender, "gender");
                where_query.add_update(&update.death, "death");
                where_query.add_update(&update.country, "country");
                let otherids = replace_add_remove_from_array(
                    existing.otherids.clone().map(|o| o.into_vec()),
                    update.otherids.map(|o| o.into_vec()),
                    update.add_otherids,
                    update.remove_otherids,
                );
                let otherids: Option<OtherIds> = otherids.map(OtherIds::from);
                where_query.add_update(&otherids, "otherids");

                let alts = replace_add_remove_from_array(
                    existing.alt,
                    update.alt,
                    update.add_alts,
                    update.remove_alts,
                );
                let v = to_pipe_separated_optional(alts);
                where_query.add_update(&v, "alt");

                let socials = replace_add_remove_from_array(
                    existing.socials,
                    update.socials,
                    update.add_socials,
                    update.remove_socials,
                );
                let socials = optional_serde_to_string(socials)
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
                where_query.add_update(&socials, "socials");

                where_query.add_where(QueryWhereType::Equal("id", &id));

                // Nothing to set (a change of tags alone): no UPDATE.
                if !where_query.format_update().is_empty() {
                    let update_sql = format!(
                        "UPDATE people SET {} {}",
                        where_query.format_update(),
                        where_query.format()
                    );
                    tx.execute(&update_sql, where_query.values())?;
                }
                Self::add_person_tags(&tx, &id, &update.add_tags.unwrap_or_default())?;
                for tag in update.remove_tags.unwrap_or_default() {
                    tx.execute(
                        "DELETE FROM people_tag_mapping WHERE people_ref = ? AND tag_ref = ?",
                        [&id, &tag],
                    )?;
                }
                tx.commit()?;
                Ok(true)
            })
            .await?;
        if !found {
            return Err(Self::unknown_person(person_id, "update_person"));
        }
        Ok(())
    }

    fn unknown_person(person_id: &str, action: &str) -> Error {
        SourcesError::UnableToFindPerson(
            "store".to_string(),
            person_id.to_string(),
            action.to_string(),
        )
        .into()
    }

    fn person_in(conn: &rusqlite::Connection, id: &str) -> rusqlite::Result<Option<Person>> {
        conn.query_row(
            &format!(
                "SELECT {} FROM people WHERE id = ?",
                Self::people_fields("people")
            ),
            [id],
            Self::row_to_person,
        )
        .optional()
    }

    /// Changes a person's links as they are now, `None` when `change` leaves them as they
    /// are or the person is gone. Whether they changed.
    pub async fn change_socials(
        &self,
        person_id: &str,
        change: impl FnOnce(&[RsLink]) -> Option<Vec<RsLink>> + Send + 'static,
    ) -> Result<bool> {
        let id = person_id.to_string();
        let changed = self
            .connection
            .call(move |conn| {
                let mut query = conn.prepare("SELECT socials FROM people WHERE id = ?")?;
                let socials: Option<Vec<RsLink>> = query
                    .query_row([&id], |row| Ok(deserialize_from_row(row, 0)?))
                    .optional()?
                    .flatten();
                let Some(socials) = change(&socials.unwrap_or_default()) else {
                    return Ok(false);
                };
                let socials = serde_json::to_string(&socials)
                    .map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
                conn.execute(
                    "UPDATE people SET socials = ? WHERE id = ?",
                    [&socials, &id],
                )?;
                Ok(true)
            })
            .await?;
        Ok(changed)
    }

    pub async fn update_person_portrait(&self, id: String) -> Result<()> {
        self.connection
            .call(move |conn| {
                conn.execute(
                    "update people set posterv = ifnull(posterv, 0) + 1 WHERE id = ?",
                    params![id],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn add_person(&self, person: PersonForInsert) -> Result<()> {
        self.connection.call( move |conn| {

            let id = person.id;
            let person = person.person;
            let socials = if let Some(soc) = person.socials {
                Some(serde_json::to_string(&soc).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?)
            } else {
                None
            };

            let tx = conn.transaction()?;
            tx.execute("INSERT INTO people (id, name, socials, type, alt, portrait, params, birthday, generated, imdb, slug, tmdb, trakt, death, gender, country, bio, otherids)
            VALUES (?, ?, ? ,?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", params![
                id,
                person.name,
                socials,
                person.kind,
                to_pipe_separated_optional(person.alt),
                person.portrait,
                person.params,
                person.birthday,
                person.generated,

                person.imdb,
                person.slug,
                person.tmdb,
                person.trakt,

                person.death,
                person.gender,
                person.country,
                person.bio,
                person.otherids

            ])?;
            Self::add_person_tags(&tx, &id, &person.tags.unwrap_or_default())?;
            tx.commit()?;

            Ok(())
        }).await?;
        Ok(())
    }

    pub async fn remove_person(&self, tag_id: String) -> Result<()> {
        self.connection
            .call(move |conn| {
                conn.execute(
                    "DELETE FROM media_people_mapping WHERE people_ref = ?",
                    &[&tag_id],
                )?;
                conn.execute(
                    "DELETE FROM book_people_mapping WHERE people_ref = ?",
                    &[&tag_id],
                )?;
                conn.execute("DELETE FROM people_faces WHERE people_ref = ?", &[&tag_id])?;
                conn.execute(
                    "DELETE FROM person_follow_seen WHERE follow IN (SELECT id FROM person_follows WHERE person = ?)",
                    &[&tag_id],
                )?;
                conn.execute("DELETE FROM person_follows WHERE person = ?", &[&tag_id])?;
                conn.execute("DELETE FROM person_queue WHERE person = ?", &[&tag_id])?;
                conn.execute("DELETE FROM person_lookups WHERE person = ?", &[&tag_id])?;
                conn.execute("DELETE FROM people WHERE id = ?", &[&tag_id])?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    // FACE RECOGNITION

    pub async fn add_unassigned_face(
        &self,
        face_id: String,
        embedding: Vec<f32>,
        media_id: String,
        bbox: FaceBBox,
        confidence: f32,
        pose: Option<(f32, f32, f32)>,
    ) -> Result<()> {
        self.connection.call(move |conn| {
            let embedding_blob = bytemuck::cast_slice::<f32, u8>(&embedding).to_vec();
            let bbox_json = serde_json::to_string(&bbox).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?;
            let pose_json = if let Some(p) = pose {
                Some(serde_json::to_string(&p).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?)
            } else {
                None
            };

            conn.execute(
                "INSERT INTO unassigned_faces (id, embedding, media_ref, bbox, confidence, pose, created)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![face_id, embedding_blob, media_id, bbox_json, confidence, pose_json, chrono::Utc::now().timestamp_millis()]
            )?;
            Ok(())
        }).await?;
        Ok(())
    }

    pub async fn get_unassigned_faces(&self) -> Result<Vec<UnassignedFace>> {
        let res = self
            .connection
            .call(|conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, embedding, media_ref, bbox, confidence, pose, cluster_id, created
                 FROM unassigned_faces WHERE processed = 0",
                )?;

                let rows = stmt.query_map([], |row| {
                    let embedding_blob: Vec<u8> = row.get(1)?;
                    // Safety: Validate blob size is multiple of f32 size
                    let embedding = if embedding_blob.len() % 4 == 0 {
                        bytemuck::cast_slice::<u8, f32>(&embedding_blob).to_vec()
                    } else {
                        // Corrupted data - return empty embedding
                        Vec::new()
                    };

                    let bbox_str: String = row.get(3)?;
                    let bbox: FaceBBox = serde_json::from_str(&bbox_str).unwrap_or_default();

                    let pose_str: Option<String> = row.get(5)?;
                    let pose = pose_str.and_then(|s| serde_json::from_str(&s).ok());

                    Ok(UnassignedFace {
                        id: row.get(0)?,
                        embedding,
                        media_ref: row.get(2)?,
                        bbox,
                        confidence: row.get(4)?,
                        pose,
                        cluster_id: row.get(6)?,
                        created: row.get(7)?,
                    })
                })?;

                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        Ok(res)
    }

    fn row_to_unassigned_face(row: &rusqlite::Row) -> rusqlite::Result<UnassignedFace> {
        let embedding_blob: Vec<u8> = row.get(1)?;
        let embedding = if embedding_blob.len() % 4 == 0 {
            bytemuck::cast_slice::<u8, f32>(&embedding_blob).to_vec()
        } else {
            Vec::new()
        };

        let bbox_str: String = row.get(3)?;
        let bbox: FaceBBox = serde_json::from_str(&bbox_str).unwrap_or_default();
        let pose_str: Option<String> = row.get(5)?;
        let pose = pose_str.and_then(|s| serde_json::from_str(&s).ok());

        Ok(UnassignedFace {
            id: row.get(0)?,
            embedding,
            media_ref: row.get(2)?,
            bbox,
            confidence: row.get(4)?,
            pose,
            cluster_id: row.get(6)?,
            created: row.get(7)?,
        })
    }

    pub async fn get_all_unassigned_faces(
        &self,
        limit: Option<usize>,
        created_before: Option<i64>,
    ) -> Result<Vec<UnassignedFace>> {
        // If both are None, return all faces (for internal calls)
        // Otherwise, use default limit of 50 for API calls
        let get_all = limit.is_none() && created_before.is_none();
        let limit_val = limit.unwrap_or(50);
        let created_before_val = created_before;
        let res = self.connection.call(move |conn| {
            let faces = match (created_before_val, get_all) {
                (Some(created_before_ts), false) => {
                    // Query with WHERE clause and LIMIT for pagination

                    let mut stmt = conn.prepare(
                        "SELECT id, embedding, media_ref, bbox, confidence, pose, cluster_id, created
                            FROM unassigned_faces
                            WHERE created < ?
                            ORDER BY created DESC
                            LIMIT ?"
                    )?;
                    let created_before_param = created_before_ts;
                    let limit_param = limit_val as i64;
                    let rows = stmt.query_map(params![created_before_param, limit_param], Self::row_to_unassigned_face)?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()?

                },
                (None, false) => {
                    // Query without WHERE clause but with LIMIT (first page of API call)
                    let mut stmt = conn.prepare(
                        "SELECT id, embedding, media_ref, bbox, confidence, pose, cluster_id, created
                            FROM unassigned_faces
                            ORDER BY created DESC
                            LIMIT ?"
                    )?;
                    let limit_param = limit_val as i64;
                    let rows = stmt.query_map(params![limit_param], Self::row_to_unassigned_face)?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()?
                },
                (_, true) => {
                    // Query without WHERE clause and without LIMIT (get all faces for internal calls)
                    let mut stmt = conn.prepare(
                        "SELECT id, embedding, media_ref, bbox, confidence, pose, cluster_id, created
                         FROM unassigned_faces
                         ORDER BY created DESC"
                    )?;
                    let rows = stmt.query_map([], Self::row_to_unassigned_face)?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()?
                }
            };

            Ok(faces)
        }).await?;
        Ok(res)
    }

    pub async fn add_face_embedding(
        &self,
        face_id: String,
        person_id: &str,
        embedding: Vec<f32>,
        media_id: Option<String>,
        bbox: Option<FaceBBox>,
        confidence: f32,
        pose: Option<(f32, f32, f32)>,
        similarity: Option<f32>,
    ) -> Result<()> {
        let pid = person_id.to_string();
        let media_id_clone = media_id.clone();
        let confidence_int = (confidence * 100.0) as i32;
        self.connection.call(move |conn| {
            let tx = conn.transaction()?;

            let embedding_blob = bytemuck::cast_slice::<f32, u8>(&embedding).to_vec();
            let bbox_json = if let Some(b) = bbox {
                Some(serde_json::to_string(&b).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?)
            } else {
                None
            };
            let pose_json = if let Some(p) = pose {
                Some(serde_json::to_string(&p).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?)
            } else {
                None
            };

            // Insert into people_faces
            tx.execute(
                "INSERT INTO people_faces (id, people_ref, embedding, media_ref, bbox, confidence, pose, similarity, created)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![face_id, pid.clone(), embedding_blob, media_id_clone.clone(), bbox_json, confidence, pose_json, similarity, chrono::Utc::now().timestamp_millis()]
            )?;

            // Also insert or update media_people_mapping if media_id is provided
            if let Some(ref m_id) = media_id_clone {
                tx.execute(
                    "INSERT OR REPLACE INTO media_people_mapping (media_ref, people_ref, confidence, people_face_ref, similarity) VALUES (?, ?, ?, ?, ?)",
                    params![m_id, pid, confidence_int, face_id.clone(), similarity]
                )?;
            }

            tx.commit()?;
            Ok(())
        }).await?;
        Ok(())
    }

    pub async fn get_person_embeddings(&self, person_id: &str) -> Result<Vec<FaceEmbedding>> {
        let pid = person_id.to_string();
        let res = self
            .connection
            .call(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, embedding, media_ref, bbox, confidence, pose, people_ref
                 FROM people_faces WHERE people_ref = ?",
                )?;

                let rows = stmt.query_map(params![pid], |row| {
                    let embedding_blob: Vec<u8> = row.get(1)?;
                    let embedding = if embedding_blob.len() % 4 == 0 {
                        bytemuck::cast_slice::<u8, f32>(&embedding_blob).to_vec()
                    } else {
                        Vec::new()
                    };

                    let bbox_str: Option<String> = row.get(3)?;
                    let bbox = bbox_str.and_then(|s| serde_json::from_str(&s).ok());

                    let pose_str: Option<String> = row.get(5)?;
                    let pose = pose_str.and_then(|s| serde_json::from_str(&s).ok());

                    Ok(FaceEmbedding {
                        id: row.get(0)?,
                        embedding,
                        media_ref: row.get(2)?,
                        bbox,
                        confidence: row.get(4)?,
                        pose,
                        person_id: Some(row.get(6)?),
                    })
                })?;

                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        Ok(res)
    }

    pub async fn get_highest_confidence_face(
        &self,
        person_id: &str,
    ) -> Result<Option<FaceEmbedding>> {
        let pid = person_id.to_string();
        let res = self
            .connection
            .call(move |conn| {
                let mut stmt = conn.prepare(
                    "SELECT id, embedding, media_ref, bbox, confidence, pose, people_ref
                 FROM people_faces WHERE people_ref = ? ORDER BY confidence DESC LIMIT 1",
                )?;

                let row = stmt
                    .query_row(params![pid], |row| {
                        let embedding_blob: Vec<u8> = row.get(1)?;
                        let embedding = if embedding_blob.len() % 4 == 0 {
                            bytemuck::cast_slice::<u8, f32>(&embedding_blob).to_vec()
                        } else {
                            Vec::new()
                        };

                        let bbox_str: Option<String> = row.get(3)?;
                        let bbox = bbox_str.and_then(|s| serde_json::from_str(&s).ok());

                        let pose_str: Option<String> = row.get(5)?;
                        let pose = pose_str.and_then(|s| serde_json::from_str(&s).ok());

                        Ok(FaceEmbedding {
                            id: row.get(0)?,
                            embedding,
                            media_ref: row.get(2)?,
                            bbox,
                            confidence: row.get(4)?,
                            pose,
                            person_id: Some(row.get(6)?),
                        })
                    })
                    .optional()?;

                Ok(row)
            })
            .await?;
        Ok(res)
    }

    pub async fn get_media_embeddings(&self, media_id: &str) -> Result<Vec<FaceEmbedding>> {
        let media_id_str = media_id.to_string();
        let res = self
            .connection
            .call(move |conn| {
                let mut all_faces = Vec::new();

                // Query assigned faces from people_faces
                {
                    let mut stmt = conn.prepare(
                        "SELECT id, embedding, media_ref, bbox, confidence, pose, people_ref
                     FROM people_faces WHERE media_ref = ?",
                    )?;

                    let rows = stmt.query_map(params![media_id_str.clone()], |row| {
                        let embedding_blob: Vec<u8> = row.get(1)?;
                        let embedding = if embedding_blob.len() % 4 == 0 {
                            bytemuck::cast_slice::<u8, f32>(&embedding_blob).to_vec()
                        } else {
                            Vec::new()
                        };

                        let bbox_str: Option<String> = row.get(3)?;
                        let bbox = bbox_str.and_then(|s| serde_json::from_str(&s).ok());

                        let pose_str: Option<String> = row.get(5)?;
                        let pose = pose_str.and_then(|s| serde_json::from_str(&s).ok());

                        Ok(FaceEmbedding {
                            id: row.get(0)?,
                            embedding,
                            media_ref: row.get(2)?,
                            bbox,
                            confidence: row.get(4)?,
                            pose,
                            person_id: Some(row.get(6)?),
                        })
                    })?;

                    for face in rows {
                        all_faces.push(face?);
                    }
                }

                // Query unassigned faces from unassigned_faces
                {
                    let mut stmt = conn.prepare(
                        "SELECT id, embedding, media_ref, bbox, confidence, pose
                     FROM unassigned_faces WHERE media_ref = ?",
                    )?;

                    let rows = stmt.query_map(params![media_id_str], |row| {
                        let embedding_blob: Vec<u8> = row.get(1)?;
                        let embedding = if embedding_blob.len() % 4 == 0 {
                            bytemuck::cast_slice::<u8, f32>(&embedding_blob).to_vec()
                        } else {
                            Vec::new()
                        };

                        let bbox_str: String = row.get(3)?;
                        let bbox = serde_json::from_str(&bbox_str).ok();

                        let pose_str: Option<String> = row.get(5)?;
                        let pose = pose_str.and_then(|s| serde_json::from_str(&s).ok());

                        Ok(FaceEmbedding {
                            id: row.get(0)?,
                            embedding,
                            media_ref: Some(row.get(2)?),
                            bbox,
                            confidence: Some(row.get(4)?),
                            pose,
                            person_id: None,
                        })
                    })?;

                    for face in rows {
                        all_faces.push(face?);
                    }
                }

                Ok(all_faces)
            })
            .await?;
        Ok(res)
    }

    pub async fn get_all_embeddings(&self) -> Result<Vec<(String, Vec<f32>)>> {
        let res = self
            .connection
            .call(|conn| {
                let mut stmt = conn.prepare("SELECT people_ref, embedding FROM people_faces")?;
                let rows = stmt.query_map([], |row| {
                    let pid: String = row.get(0)?;
                    let embedding_blob: Vec<u8> = row.get(1)?;
                    let embedding = if embedding_blob.len() % 4 == 0 {
                        bytemuck::cast_slice::<u8, f32>(&embedding_blob).to_vec()
                    } else {
                        Vec::new()
                    };
                    Ok((pid, embedding))
                })?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        Ok(res)
    }

    pub async fn delete_face_embedding(&self, face_id: &str) -> Result<()> {
        let fid = face_id.to_string();
        self.connection
            .call(move |conn| {
                let rows_affected =
                    conn.execute("DELETE FROM people_faces WHERE id = ?", params![fid])?;
                if rows_affected == 0 {
                    return Err(rusqlite::Error::QueryReturnedNoRows.into());
                }
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn delete_unassigned_face(&self, face_id: &str) -> Result<()> {
        let fid = face_id.to_string();
        self.connection
            .call(move |conn| {
                let rows_affected =
                    conn.execute("DELETE FROM unassigned_faces WHERE id = ?", params![fid])?;
                if rows_affected == 0 {
                    return Err(rusqlite::Error::QueryReturnedNoRows.into());
                }
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn get_face_by_id(
        &self,
        face_id: &str,
    ) -> Result<Option<(String, Option<FaceBBox>)>> {
        let fid = face_id.to_string();
        let res = self
            .connection
            .call(move |conn| {
                // Try people_faces first
                let mut stmt =
                    conn.prepare("SELECT media_ref, bbox FROM people_faces WHERE id = ?")?;
                let result: Option<(String, Option<FaceBBox>)> = stmt
                    .query_row(params![fid.clone()], |row| {
                        let media_ref: Option<String> = row.get(0)?;
                        let bbox_str: Option<String> = row.get(1)?;
                        let bbox = bbox_str.and_then(|s| serde_json::from_str(&s).ok());
                        Ok((media_ref.unwrap_or_default(), bbox))
                    })
                    .optional()?;

                if result.is_some() {
                    return Ok(result);
                }

                // If not found, try unassigned_faces
                let mut stmt =
                    conn.prepare("SELECT media_ref, bbox FROM unassigned_faces WHERE id = ?")?;
                let result: Option<(String, Option<FaceBBox>)> = stmt
                    .query_row(params![fid], |row| {
                        let media_ref: String = row.get(0)?;
                        let bbox_str: String = row.get(1)?;
                        let bbox = serde_json::from_str(&bbox_str).ok();
                        Ok((media_ref, bbox))
                    })
                    .optional()?;

                Ok(result)
            })
            .await?;
        Ok(res)
    }

    pub async fn assign_cluster_to_faces(
        &self,
        face_ids: Vec<String>,
        cluster_id: String,
    ) -> Result<()> {
        self.connection
            .call(move |conn| {
                // SQLite doesn't support array params, so we iterate or use IN clause construction
                // Since this is likely small batch, transaction is fine
                let tx = conn.transaction()?;
                {
                    let mut stmt = tx.prepare(
                        "UPDATE unassigned_faces SET cluster_id = ?, processed = 1 WHERE id = ?",
                    )?;
                    for fid in face_ids {
                        stmt.execute(params![cluster_id, fid])?;
                    }
                }
                tx.commit()?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn mark_faces_as_processed(&self, face_ids: Vec<String>) -> Result<()> {
        self.connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                {
                    let mut stmt =
                        tx.prepare("UPDATE unassigned_faces SET processed = 1 WHERE id = ?")?;
                    for fid in face_ids {
                        stmt.execute(params![fid])?;
                    }
                }
                tx.commit()?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn promote_cluster_to_person(
        &self,
        cluster_id: String,
        person_id: String,
    ) -> Result<()> {
        // Move faces from unassigned_faces to people_faces
        // Requires selecting, then inserting, then deleting
        let pid = person_id.to_string();
        self.connection.call(move |conn| {
            let tx = conn.transaction()?;

            // 1. Get faces
            let mut faces = Vec::new();
            {
                let mut stmt = tx.prepare("SELECT id, embedding, media_ref, bbox, confidence, pose, created FROM unassigned_faces WHERE cluster_id = ?")?;
                let rows = stmt.query_map(params![cluster_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, Vec<u8>>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, String>(3)?,
                        row.get::<_, f32>(4)?,
                        row.get::<_, Option<String>>(5)?,
                        row.get::<_, i64>(6)?,
                    ))
                })?;
                for r in rows {
                    faces.push(r?);
                }
            }

            // 2. Insert into people_faces
            {
                let mut stmt = tx.prepare("INSERT INTO people_faces (id, people_ref, embedding, media_ref, bbox, confidence, pose, similarity, created) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")?;
                for (id, emb, mref, bbox, conf, pose, created) in &faces {
                    stmt.execute(params![id, pid.clone(), emb, mref, bbox, conf, pose, None::<f32>, created])?;
                }
            }

            // 3. Insert or update media_people_mapping for unique media_refs
            {
                use std::collections::HashMap;
                let mut media_to_face: HashMap<String, String> = HashMap::new();
                // Track first face_id for each media_ref
                for (face_id, _, mref, _, _, _, _) in &faces {
                    media_to_face.entry(mref.clone()).or_insert_with(|| face_id.clone());
                }

                let mut stmt = tx.prepare("INSERT OR REPLACE INTO media_people_mapping (media_ref, people_ref, confidence, people_face_ref, similarity) VALUES (?, ?, ?, ?, ?)")?;
                for (media_ref, face_id) in media_to_face {
                    // Use default confidence of 100 for cluster promotions
                    // Similarity is NULL for cluster promotions (no automatic matching)
                    stmt.execute(params![media_ref, pid.clone(), 100, face_id, None::<f32>])?;
                }
            }

            // 4. Delete from unassigned_faces
            tx.execute("DELETE FROM unassigned_faces WHERE cluster_id = ?", params![cluster_id])?;

            tx.commit()?;
            Ok(())
        }).await?;
        Ok(())
    }

    pub async fn assign_unassigned_face_to_person(
        &self,
        face_id: String,
        person_id: String,
    ) -> Result<()> {
        let fid = face_id.clone();
        let pid = person_id.clone();
        self.connection.call(move |conn| {
            let tx = conn.transaction()?;

            // 1. Get the unassigned face
            let mut face_data: Option<(Vec<u8>, String, String, f32, Option<String>, i64)> = None;
            {
                let mut stmt = tx.prepare("SELECT embedding, media_ref, bbox, confidence, pose, created FROM unassigned_faces WHERE id = ?")?;
                let result = stmt.query_row(params![fid.clone()], |row| {
                    Ok((
                        row.get::<_, Vec<u8>>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, String>(2)?,
                        row.get::<_, f32>(3)?,
                        row.get::<_, Option<String>>(4)?,
                        row.get::<_, i64>(5)?,
                    ))
                }).optional()?;

                if result.is_none() {
                    return Err(rusqlite::Error::QueryReturnedNoRows.into());
                }
                face_data = result;
            }

            let (embedding_blob, media_ref, bbox_str, confidence, pose_json, created) = face_data.unwrap();

            // 2. Insert into people_faces
            {
                let mut stmt = tx.prepare("INSERT INTO people_faces (id, people_ref, embedding, media_ref, bbox, confidence, pose, similarity, created) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")?;
                stmt.execute(params![fid.clone(), pid.clone(), embedding_blob, media_ref.clone(), bbox_str, confidence, pose_json, 1.0, created])?;
            }

            // 3. Insert or update media_people_mapping
            {
                let confidence_int = (confidence * 100.0) as i32;
                tx.execute(
                    "INSERT OR REPLACE INTO media_people_mapping (media_ref, people_ref, confidence, people_face_ref, similarity) VALUES (?, ?, ?, ?, ?)",
                    params![media_ref, pid, confidence_int, fid.clone(), 1.0]
                )?;
            }

            // 4. Delete from unassigned_faces
            tx.execute("DELETE FROM unassigned_faces WHERE id = ?", params![fid])?;

            tx.commit()?;
            Ok(())
        }).await?;
        Ok(())
    }

    pub async fn assign_unassigned_faces_to_person_batch(
        &self,
        face_ids: Vec<String>,
        person_id: String,
    ) -> Result<usize> {
        let pid = person_id.clone();
        let face_ids_clone = face_ids.clone();
        let res = self.connection.call(move |conn| {
            let tx = conn.transaction()?;

            let mut assigned_count = 0;

            // Process each face
            for face_id in &face_ids_clone {
                // 1. Get the unassigned face
                let mut face_data: Option<(Vec<u8>, String, String, f32, Option<String>, i64)> = None;
                {
                    let mut stmt = tx.prepare("SELECT embedding, media_ref, bbox, confidence, pose, created FROM unassigned_faces WHERE id = ?")?;
                    let result = stmt.query_row(params![face_id], |row| {
                        Ok((
                            row.get::<_, Vec<u8>>(0)?,
                            row.get::<_, String>(1)?,
                            row.get::<_, String>(2)?,
                            row.get::<_, f32>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, i64>(5)?,
                        ))
                    }).optional()?;

                    if result.is_none() {
                        continue; // Skip if face not found
                    }
                    face_data = result;
                }

                let (embedding_blob, media_ref, bbox_str, confidence, pose_json, created) = face_data.unwrap();

                // 2. Insert into people_faces
                {
                    let mut stmt = tx.prepare("INSERT INTO people_faces (id, people_ref, embedding, media_ref, bbox, confidence, pose, similarity, created) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?)")?;
                    stmt.execute(params![face_id, pid.clone(), embedding_blob, media_ref.clone(), bbox_str, confidence, pose_json, 1.0, created])?;
                }

                // 3. Insert or update media_people_mapping
                {
                    let confidence_int = (confidence * 100.0) as i32;
                    tx.execute(
                        "INSERT OR REPLACE INTO media_people_mapping (media_ref, people_ref, confidence, people_face_ref, similarity) VALUES (?, ?, ?, ?, ?)",
                        params![media_ref, pid.clone(), confidence_int, face_id, 1.0]
                    )?;
                }

                // 4. Delete from unassigned_faces
                tx.execute("DELETE FROM unassigned_faces WHERE id = ?", params![face_id])?;

                assigned_count += 1;
            }

            tx.commit()?;
            Ok(assigned_count)
        }).await?;
        Ok(res)
    }

    pub async fn unassign_faces_from_person_batch(&self, face_ids: Vec<String>) -> Result<usize> {
        use crate::domain::people::FaceBBox;
        let face_ids_clone = face_ids.clone();
        let res = self.connection.call(move |conn| {
            let tx = conn.transaction()?;

            let mut unassigned_count = 0;

            // Process each face
            for face_id in &face_ids_clone {
                // 1. Get the assigned face from people_faces
                let mut face_data: Option<(Vec<u8>, Option<String>, Option<String>, f32, Option<String>, i64)> = None;
                {
                    let mut stmt = tx.prepare("SELECT embedding, media_ref, bbox, confidence, pose, created FROM people_faces WHERE id = ?")?;
                    let result = stmt.query_row(params![face_id], |row| {
                        Ok((
                            row.get::<_, Vec<u8>>(0)?,
                            row.get::<_, Option<String>>(1)?,
                            row.get::<_, Option<String>>(2)?,
                            row.get::<_, f32>(3)?,
                            row.get::<_, Option<String>>(4)?,
                            row.get::<_, i64>(5)?,
                        ))
                    }).optional()?;

                    if result.is_none() {
                        continue; // Skip if face not found
                    }
                    face_data = result;
                }

                let (embedding_blob, media_ref_opt, bbox_str_opt, confidence, pose_json, created) = face_data.unwrap();

                // Skip if media_ref is None (required in unassigned_faces)
                let media_ref = match media_ref_opt {
                    Some(ref_val) if !ref_val.is_empty() => ref_val,
                    _ => continue, // Skip faces without media_ref
                };

                // Handle bbox - use default if None, deserialize if Some
                let bbox_str = match bbox_str_opt {
                    Some(ref bbox_json) if !bbox_json.is_empty() => {
                        // Validate it's valid JSON, use default if not
                        match serde_json::from_str::<FaceBBox>(bbox_json) {
                            Ok(_) => bbox_json.clone(),
                            Err(_) => {
                                // Invalid JSON, use default
                                serde_json::to_string(&FaceBBox::default()).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?
                            }
                        }
                    },
                    _ => {
                        // None or empty, use default
                        serde_json::to_string(&FaceBBox::default()).map_err(|e| rusqlite::Error::ToSqlConversionFailure(Box::new(e)))?
                    }
                };

                // 2. Insert into unassigned_faces
                {
                    let mut stmt = tx.prepare("INSERT INTO unassigned_faces (id, embedding, media_ref, bbox, confidence, pose, created) VALUES (?, ?, ?, ?, ?, ?, ?)")?;
                    stmt.execute(params![face_id, embedding_blob, media_ref.clone(), bbox_str.clone(), confidence, pose_json, created])?;
                }

                // 3. Delete from media_people_mapping where people_face_ref matches
                tx.execute("DELETE FROM media_people_mapping WHERE people_face_ref = ?", params![face_id])?;

                // 4. Delete from people_faces
                tx.execute("DELETE FROM people_faces WHERE id = ?", params![face_id])?;

                unassigned_count += 1;
            }

            tx.commit()?;
            Ok(unassigned_count)
        }).await?;
        Ok(res)
    }

    pub async fn mark_media_face_processed(&self, media_id: String) -> Result<()> {
        self.connection
            .call(move |conn| {
                conn.execute(
                    "UPDATE medias SET face_processed = 1 WHERE id = ?",
                    params![media_id],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn mark_media_face_error(&self, media_id: String, error: String) -> Result<()> {
        self.connection
            .call(move |conn| {
                conn.execute(
                    "UPDATE medias SET face_recognition_error = ? WHERE id = ?",
                    params![error, media_id],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// Moves everything of a person to another, in one transaction: their faces, their
    /// medias, their credits and their tags. The medias they were on have their `modified` moved
    /// forward (a client syncing on modified dates reads them again) and are answered, for
    /// the events, with the number of faces moved.
    pub async fn transfer_faces_between_people(
        &self,
        source_person_id: &str,
        target_person_id: &str,
    ) -> Result<TransferredPerson> {
        if source_person_id == target_person_id {
            return Ok(TransferredPerson::default());
        }
        let source_id = source_person_id.to_string();
        let target_id = target_person_id.to_string();
        let res = self
            .connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                // Nothing moves to a person who is gone.
                if Self::person_in(&tx, &target_id)?.is_none() {
                    return Ok(None);
                }

                let medias = {
                    let mut query = tx.prepare(
                        "SELECT DISTINCT media_ref FROM media_people_mapping WHERE people_ref = ?",
                    )?;
                    let rows = query.query_map([&source_id], |row| row.get::<_, String>(0))?;
                    rows.collect::<rusqlite::Result<Vec<_>>>()?
                };
                // 1. Update people_faces table
                let faces_affected = tx.execute(
                    "UPDATE people_faces SET people_ref = ? WHERE people_ref = ?",
                    params![target_id.clone(), source_id.clone()],
                )?;

                // 2. Handle media_people_mapping:
                //    - Delete mappings where both source and target exist for the same media (avoid duplicates)
                //    - Update remaining source mappings to target
                tx.execute(
                    "DELETE FROM media_people_mapping
                 WHERE people_ref = ?
                 AND media_ref IN (
                     SELECT media_ref FROM media_people_mapping WHERE people_ref = ?
                 )",
                    params![source_id.clone(), target_id.clone()],
                )?;

                // Update remaining source mappings to target
                tx.execute(
                    "UPDATE media_people_mapping SET people_ref = ? WHERE people_ref = ?",
                    params![target_id, source_id],
                )?;

                // Moving a mapping is an update, which no trigger sees. After the moves (a
                // removed duplicate's trigger sets the clock's time), and always forward, even
                // past a date ahead of the clock.
                tx.execute(
                    "UPDATE medias SET modified = max(
                        round((julianday('now') - 2440587.5)*86400.0 * 1000),
                        ifnull(modified, 0) + 1)
                     WHERE id IN (SELECT value FROM json_each(?))",
                    [serde_json::to_string(&medias).unwrap_or_default()],
                )?;

                // Preserve book/movie/show credits when the source person is merged away.
                for (mapping, reference) in [
                    ("movie_people_mapping", "movie_ref"),
                    ("serie_people_mapping", "serie_ref"),
                    ("book_people_mapping", "book_ref"),
                ] {
                    let confidence = if mapping == "book_people_mapping" { ", confidence" } else { "" };
                    tx.execute(
                        &format!("INSERT INTO {mapping} ({reference}, people_ref, roles, characters, rank{confidence})
                            SELECT {reference}, ?, roles, characters, rank{confidence} FROM {mapping} WHERE people_ref = ?
                            ON CONFLICT({reference}, people_ref) DO UPDATE SET roles =
                            CASE WHEN {mapping}.roles IS NULL AND excluded.roles IS NULL THEN NULL
                            ELSE (SELECT json_group_array(value) FROM (
                                SELECT value FROM json_each({mapping}.roles)
                                UNION SELECT value FROM json_each(excluded.roles) ORDER BY value
                            )) END,
                            characters = CASE WHEN {mapping}.characters IS NULL AND excluded.characters IS NULL THEN NULL
                            ELSE (SELECT json_group_array(value) FROM (
                                SELECT value FROM json_each({mapping}.characters)
                                UNION SELECT value FROM json_each(excluded.characters) ORDER BY value
                            )) END,
                            rank = CASE WHEN {mapping}.rank IS NULL THEN excluded.rank
                                WHEN excluded.rank IS NULL THEN {mapping}.rank
                                ELSE min({mapping}.rank, excluded.rank) END"),
                        params![target_id, source_id],
                    )?;
                    tx.execute(
                        &format!("DELETE FROM {mapping} WHERE people_ref = ?"),
                        [&source_id],
                    )?;
                }

                let tags_added = tx.execute(
                    "INSERT OR IGNORE INTO people_tag_mapping (people_ref, tag_ref)
                     SELECT ?1, tag_ref FROM people_tag_mapping WHERE people_ref = ?2",
                    [&target_id, &source_id],
                )?;
                tx.execute(
                    "DELETE FROM people_tag_mapping WHERE people_ref = ?",
                    [&source_id],
                )?;

                tx.commit()?;
                Ok(Some(TransferredPerson {
                    faces: faces_affected,
                    medias,
                    tagged: tags_added > 0,
                }))
            })
            .await?;
        res.ok_or_else(|| Self::unknown_person(target_person_id, "merge_people"))
    }

    pub async fn update_media_people_mapping(
        &self,
        media_id: String,
        person_id: &str,
    ) -> Result<()> {
        let pid = person_id.to_string();
        self.connection.call(move |conn| {
            conn.execute("INSERT OR IGNORE INTO media_people_mapping (media_ref, people_ref, confidence) SELECT ?, id, 100 FROM people WHERE id = ?", params![media_id, pid])?;
            Ok(())
        }).await?;
        Ok(())
    }

    pub async fn get_medias_for_face_processing(&self, limit: usize) -> Result<Vec<String>> {
        let limit = limit as i64;
        let res = self.connection.call(move |conn| {
            let mut stmt = conn.prepare("SELECT id FROM medias WHERE face_processed = 0 AND (face_recognition_error IS NULL OR face_recognition_error = '') ORDER BY added DESC LIMIT ?")?;
            let rows = stmt.query_map(params![limit], |row| {
                Ok(row.get::<_, String>(0)?)
            })?;
            Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
        }).await?;
        Ok(res)
    }

    pub async fn count_medias_for_face_processing(&self) -> Result<u64> {
        let res = self
            .connection
            .call(move |conn| {
                let mut stmt =
                    conn.prepare("SELECT COUNT(*) FROM medias WHERE face_processed = 0")?;
                let count: u64 = stmt.query_row([], |row| row.get(0))?;
                Ok(count)
            })
            .await?;
        Ok(res)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::people::PersonForAdd;
    use crate::model::store::sql::library::UNDO_MEDIA_RECORD;

    async fn store_with(people: &[(&str, &str, bool)]) -> SqliteLibraryStore {
        let store =
            SqliteLibraryStore::new(tokio_rusqlite::Connection::open_in_memory().await.unwrap())
                .await
                .unwrap();
        for (id, name, generated) in people {
            store
                .add_person(PersonForInsert {
                    id: id.to_string(),
                    person: PersonForAdd {
                        name: name.to_string(),
                        generated: *generated,
                        ..Default::default()
                    },
                })
                .await
                .unwrap();
        }
        store
    }

    async fn generated(store: &SqliteLibraryStore, id: &str) -> bool {
        store.get_person(id).await.unwrap().unwrap().generated
    }

    #[tokio::test]
    async fn a_new_name_makes_a_generated_person_named() {
        let store = store_with(&[("p", "Unknown Person abcde", true)]).await;
        // Their name sent again with another change: still not named.
        let same = PersonForUpdate {
            name: Some("Unknown Person abcde".into()),
            birthday: Some(1),
            ..Default::default()
        };
        store.update_person("p", same).await.unwrap();
        assert!(generated(&store, "p").await);
        let renamed = PersonForUpdate {
            name: Some("Alice".into()),
            ..Default::default()
        };
        store.update_person("p", renamed).await.unwrap();
        assert!(!generated(&store, "p").await);
        // An update saying generated keeps what it says.
        let back = PersonForUpdate {
            name: Some("Unknown Person fghij".into()),
            generated: Some(true),
            ..Default::default()
        };
        store.update_person("p", back).await.unwrap();
        assert!(generated(&store, "p").await);
    }

    #[tokio::test]
    async fn a_version_70_library_names_its_renamed_generated_people() {
        let store = store_with(&[
            ("unknown", "Unknown Person abcde", true),
            ("renamed", "Alice", true),
            ("added", "Bob", false),
        ])
        .await;
        store
            .connection
            .call(|conn| {
                conn.execute_batch(UNDO_MEDIA_RECORD)?;
                Ok(conn.pragma_update(None, "user_version", 70)?)
            })
            .await
            .unwrap();
        store.migrate().await.unwrap();
        assert!(generated(&store, "unknown").await);
        assert!(!generated(&store, "renamed").await);
        assert!(!generated(&store, "added").await);
    }

    /// `alice` on `a1` and `a2`, `bob` on `b1` and `a2`; `mine` tagged `family` itself;
    /// `kids` is under `family`.
    async fn tagged_library() -> SqliteLibraryStore {
        use crate::domain::media::{FileType, MediaForAdd, MediaForAddExt};
        use crate::model::tags::TagForInsert;

        let store = store_with(&[("alice", "Alice", false), ("bob", "Bob", false)]).await;
        for id in ["a1", "a2", "b1", "mine", "none"] {
            store
                .add_media(
                    MediaForAdd {
                        name: format!("{id}.jpg"),
                        kind: FileType::Photo,
                        lat: Some(10.0),
                        long: Some(10.0),
                        ..Default::default()
                    }
                    .into_insert_with_id(id.to_string()),
                )
                .await
                .unwrap();
        }
        for (id, parent) in [("family", None), ("kids", Some("family")), ("work", None)] {
            store
                .add_tag(TagForInsert {
                    id: id.into(),
                    name: id.into(),
                    parent: parent.map(str::to_string),
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        store
            .connection
            .call(|conn| {
                conn.execute_batch(
                    "INSERT INTO media_people_mapping (media_ref, people_ref) VALUES
                        ('a1', 'alice'), ('a2', 'alice'), ('a2', 'bob'), ('b1', 'bob');
                     INSERT INTO media_tag_mapping (media_ref, tag_ref, confidence) VALUES
                        ('mine', 'family', 60);",
                )?;
                Ok(())
            })
            .await
            .unwrap();
        store
    }

    async fn change_tags(store: &SqliteLibraryStore, person: &str, add: &[&str], remove: &[&str]) {
        let list = |tags: &[&str]| Some(tags.iter().map(|tag| tag.to_string()).collect());
        let update = PersonForUpdate {
            add_tags: list(add),
            remove_tags: list(remove),
            ..Default::default()
        };
        store.update_person(person, update).await.unwrap();
    }

    async fn tags_of(store: &SqliteLibraryStore, person: &str) -> Vec<String> {
        let person = store.get_person(person).await.unwrap().unwrap();
        person.tags.unwrap_or_default()
    }

    /// The medias a filter by `tags` finds, the same in the listing, its ids, its count
    /// and the map.
    async fn found(
        store: &SqliteLibraryStore,
        tags: &[&str],
        confidence: Option<u16>,
    ) -> Vec<String> {
        use crate::{domain::library::LibraryLimits, model::medias::MediaQuery};

        let query = MediaQuery {
            tags: tags.iter().map(|tag| tag.to_string()).collect(),
            tags_confidence: confidence,
            ..Default::default()
        };
        let limits = LibraryLimits::default;
        let mut ids = store.get_media_ids(query.clone(), limits()).await.unwrap();
        let listed = store.get_medias(query.clone(), limits()).await.unwrap();
        let listed: Vec<_> = listed.into_iter().map(|media| media.item.id).collect();
        assert_eq!(listed, ids);
        let count = store.count_medias(query.clone(), limits()).await.unwrap();
        assert_eq!(count, ids.len() as u64);
        let cells = store.get_medias_geo(query, 1.0, limits()).await.unwrap();
        let on_map: u64 = cells.iter().map(|cell| cell.count as u64).sum();
        assert_eq!(on_map, ids.len() as u64);
        ids.sort();
        ids
    }

    #[tokio::test]
    async fn a_tag_filter_finds_the_medias_of_the_people_who_have_it() {
        let store = tagged_library().await;
        assert_eq!(found(&store, &["family"], None).await, ["mine"]);

        // A media of two people who have it comes once; a tag under the one asked counts.
        change_tags(&store, "alice", &["kids"], &[]).await;
        change_tags(&store, "bob", &["kids"], &[]).await;
        assert_eq!(
            found(&store, &["family"], None).await,
            ["a1", "a2", "b1", "mine"]
        );
        assert_eq!(found(&store, &["kids"], None).await, ["a1", "a2", "b1"]);
        // The confidence asked is the medias' own tags' only.
        assert_eq!(
            found(&store, &["family"], Some(80)).await,
            ["a1", "a2", "b1"]
        );
        // Every tag asked must match, whoever has it.
        change_tags(&store, "bob", &["work"], &["kids"]).await;
        assert_eq!(found(&store, &["family", "work"], None).await, ["a2"]);
        // Off the person: off their medias at once.
        change_tags(&store, "alice", &[], &["kids"]).await;
        assert_eq!(found(&store, &["family"], None).await, ["mine"]);
        // Nothing was written on the medias.
        let media = store.get_media("a1", None).await.unwrap().unwrap();
        assert!(
            (media.relations.and_then(|relations| relations.tags))
                .unwrap_or_default()
                .is_empty()
        );
    }

    /// Leaving tags out keeps exactly the medias a filter by any of them would not find.
    #[tokio::test]
    async fn excluded_tags_leave_out_what_the_same_tags_find() {
        use crate::model::medias::MediaQuery;

        let store = tagged_library().await;
        change_tags(&store, "alice", &["kids"], &[]).await;
        change_tags(&store, "bob", &["work"], &[]).await;
        let ids = async |query: MediaQuery| {
            let count = store.count_medias(query.clone(), Default::default());
            let count = count.await.unwrap();
            let mut ids = (store.get_media_ids(query, Default::default()).await).unwrap();
            assert_eq!(count, ids.len() as u64);
            ids.sort();
            ids
        };
        let all = ids(MediaQuery::default()).await;
        for confidence in [None, Some(80)] {
            for excluded in [vec!["family"], vec!["kids"], vec!["kids", "work"]] {
                let mut left = all.clone();
                for tag in &excluded {
                    let with_it = found(&store, &[tag], confidence).await;
                    assert!(!with_it.is_empty());
                    left.retain(|id| !with_it.contains(id));
                }
                let query = MediaQuery {
                    excluded_tags: excluded.iter().map(|tag| tag.to_string()).collect(),
                    tags_confidence: confidence,
                    ..Default::default()
                };
                assert_eq!(ids(query).await, left, "{excluded:?} {confidence:?}");
            }
        }
        // With a tag asked too: of the family, but not at work.
        let query = MediaQuery {
            tags: vec!["family".into()],
            excluded_tags: vec!["work".into()],
            ..Default::default()
        };
        let mut left = found(&store, &["family"], None).await;
        let at_work = found(&store, &["work"], None).await;
        left.retain(|id| !at_work.contains(id));
        assert_eq!(ids(query).await, left);
    }

    #[tokio::test]
    async fn a_persons_tags_change_the_person() {
        use crate::model::entity_people::PeopleEntity;

        let store = tagged_library().await;
        // A date ahead of the clock: each change still moves it forward.
        store
            .connection
            .call(|conn| Ok(conn.execute("UPDATE people SET modified = 9000000000000", [])?))
            .await
            .unwrap();
        let mut last = 9_000_000_000_000;
        let modified = async || store.get_person("alice").await.unwrap().unwrap().modified;
        assert_eq!(store.get_person("alice").await.unwrap().unwrap().tags, None);
        // A tag the library lacks is ignored.
        change_tags(&store, "alice", &["family", "work", "unknown"], &[]).await;
        assert_eq!(tags_of(&store, "alice").await, ["family", "work"]);
        assert!(modified().await > last);
        last = modified().await;
        let birthday = PersonForUpdate {
            birthday: Some(1),
            ..Default::default()
        };
        store.update_person("alice", birthday).await.unwrap();
        assert!(modified().await > last);
        let listed = store.get_people(PeopleQuery::new_empty()).await.unwrap();
        assert_eq!(listed[0].tags.as_ref().unwrap().len(), 2);
        assert_eq!(listed[1].tags, None);

        // A person read as a title's credit has them too, beside the credit's own fields.
        store
            .connection
            .call(|conn| {
                Ok(conn.execute("INSERT INTO movies(id, name) VALUES ('movie', 'Movie')", [])?)
            })
            .await
            .unwrap();
        store
            .upsert_entity_person_ranked_credit(
                PeopleEntity::Movie,
                "movie",
                "alice",
                None,
                None,
                Some(3),
            )
            .await
            .unwrap();
        let credits = store
            .get_entity_people(PeopleEntity::Movie, "movie")
            .await
            .unwrap();
        assert_eq!(credits[0].rank, Some(3));
        assert_eq!(credits[0].person.tags.as_ref().unwrap().len(), 2);

        // A tag deleted leaves its people, with the tags under it.
        change_tags(&store, "alice", &["kids"], &[]).await;
        last = modified().await;
        store.remove_tag("family".into()).await.unwrap();
        assert_eq!(tags_of(&store, "alice").await, ["work"]);
        assert!(modified().await > last);

        // A person made with tags; deleted, nothing of them stays.
        store
            .add_person(PersonForInsert {
                id: "carol".into(),
                person: PersonForAdd {
                    name: "Carol".into(),
                    tags: Some(vec!["work".into(), "unknown".into()]),
                    ..Default::default()
                },
            })
            .await
            .unwrap();
        assert_eq!(tags_of(&store, "carol").await, ["work"]);
        store.remove_person("carol".into()).await.unwrap();
        let left: Vec<String> = store
            .connection
            .call(|conn| {
                let mut query = conn.prepare("SELECT people_ref FROM people_tag_mapping")?;
                let rows = query.query_map([], |row| row.get(0))?;
                Ok(rows.collect::<rusqlite::Result<_>>()?)
            })
            .await
            .unwrap();
        assert_eq!(left, ["alice"]);

        // Someone gone gets no tag, and nothing moves to them.
        let tagged = PersonForUpdate {
            add_tags: Some(vec!["work".into()]),
            ..Default::default()
        };
        assert!(store.update_person("carol", tagged).await.is_err());
        assert!(
            store
                .transfer_faces_between_people("alice", "carol")
                .await
                .is_err()
        );
        assert_eq!(tags_of(&store, "alice").await, ["work"]);
        assert_eq!(found(&store, &["work"], None).await, ["a1", "a2"]);
    }

    #[tokio::test]
    async fn a_tag_refused_on_a_media_does_not_find_it() {
        let store = tagged_library().await;
        store
            .connection
            .call(|conn| {
                Ok(conn.execute(
                    "INSERT INTO media_tag_mapping (media_ref, tag_ref, confidence)
                     VALUES ('none', 'family', -1)",
                    [],
                )?)
            })
            .await
            .unwrap();
        assert_eq!(found(&store, &["family"], None).await, ["mine"]);
        assert_eq!(found(&store, &["family"], Some(0)).await, ["mine"]);
    }

    #[tokio::test]
    async fn merges_move_the_tags_of_people() {
        let store = tagged_library().await;
        // A tag merged into another: on its people too, once.
        change_tags(&store, "alice", &["family", "work"], &[]).await;
        change_tags(&store, "bob", &["family"], &[]).await;
        let merged = store.merge_tag("family", "work").await.unwrap();
        assert_eq!(merged.holders.people, ["alice", "bob"]);
        assert_eq!(tags_of(&store, "alice").await, ["work"]);
        assert_eq!(tags_of(&store, "bob").await, ["work"]);

        // A person merged into another: their tags go to them, once.
        change_tags(&store, "bob", &["kids"], &[]).await;
        let moved = store
            .transfer_faces_between_people("bob", "alice")
            .await
            .unwrap();
        assert!(moved.tagged);
        assert_eq!(tags_of(&store, "alice").await, ["kids", "work"]);
        assert!(tags_of(&store, "bob").await.is_empty());
        let again = store
            .transfer_faces_between_people("bob", "alice")
            .await
            .unwrap();
        assert!(!again.tagged);
    }
}
