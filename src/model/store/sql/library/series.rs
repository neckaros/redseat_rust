use rs_plugin_common_interfaces::{
    ImageType,
    domain::{ItemWithRelations, rs_ids::RsIds},
};
use rusqlite::{OptionalExtension, Row, params};

use super::{Result, SqliteLibraryStore};
use crate::model::Error;
use crate::{
    domain::serie::Serie,
    model::{
        series::{SerieForUpdate, SerieQuery},
        store::{
            from_pipe_separated_optional,
            sql::{
                OrderBuilder, QueryBuilder, QueryWhereType, RsQueryBuilder, SqlOrder, SqlWhereType,
                pagination_clause,
            },
            to_pipe_separated_optional,
        },
    },
    plugins::sources::error::SourcesError,
    tools::array_tools::replace_add_remove_from_array,
};

const SERIE_SQL_FIELDS: &str = "id, name, type, alt, params, imdb, slug, tmdb, trakt, tvdb, otherids, openlibrary_work_id, anilist_manga_id, mangadex_manga_uuid, myanimelist_manga_id, year, modified, added, imdb_rating, imdb_votes, trailer, maxCreated, trakt_rating, trakt_votes, status, posterv, backgroundv, cardv, lang, original, overview";

impl SqliteLibraryStore {
    fn hydrate_serie_relations(
        conn: &rusqlite::Connection,
        series: &mut [ItemWithRelations<Serie>],
    ) -> rusqlite::Result<()> {
        let mut credits = Self::load_people_relations(
            conn,
            crate::model::entity_people::PeopleEntity::Serie,
            &series
                .iter()
                .map(|item| item.item.id.clone())
                .collect::<Vec<_>>(),
        )?;
        for serie in series {
            if let Some(snapshot) = credits.remove(&serie.item.id) {
                let relations = serie.relations.get_or_insert_default();
                relations.people_details = snapshot.people_details;
                relations.tags = snapshot.tags;
            }
            crate::model::entity_people::ensure_title_relation_fields(&mut serie.relations, false);
        }
        Ok(())
    }

    fn row_to_serie(row: &Row) -> rusqlite::Result<ItemWithRelations<Serie>> {
        Ok(ItemWithRelations {
            item: Serie {
                id: row.get(0)?,
                name: row.get(1)?,
                kind: row.get(2)?,
                alt: from_pipe_separated_optional(row.get(3)?),
                params: row.get(4)?,

                imdb: row.get(5)?,
                slug: row.get(6)?,
                tmdb: row.get(7)?,
                trakt: row.get(8)?,
                tvdb: row.get(9)?,

                otherids: row.get(10)?,
                openlibrary_work_id: row.get(11)?,
                anilist_manga_id: row.get(12)?,
                mangadex_manga_uuid: row.get(13)?,
                myanimelist_manga_id: row.get(14)?,
                year: row.get(15)?,
                modified: row.get(16)?,
                added: row.get(17)?,

                imdb_rating: row.get(18)?,
                imdb_votes: row.get(19)?,

                trailer: row.get(20)?,
                max_created: row.get(21)?,
                trakt_rating: row.get(22)?,
                trakt_votes: row.get(23)?,

                status: row.get(24)?,

                posterv: row.get(25)?,
                backgroundv: row.get(26)?,
                cardv: row.get(27)?,

                lang: row.get(28)?,
                original: row.get(29)?,
                overview: row.get(30)?,
            },
            relations: None,
        })
    }

    pub async fn get_series(&self, query: SerieQuery) -> Result<Vec<ItemWithRelations<Serie>>> {
        let pagination = pagination_clause(query.limit, query.offset)?;
        let row = self
            .connection
            .call(move |conn| {
                let mut where_query = RsQueryBuilder::new();
                Self::add_people_filter(
                    &mut where_query,
                    crate::model::entity_people::PeopleEntity::Serie,
                    query.person,
                    query.role,
                );
                if let Some(q) = query.after {
                    where_query.add_where(SqlWhereType::After("modified".to_string(), Box::new(q)));
                }
                if query.after.is_some() {
                    where_query.add_oder(OrderBuilder::new("modified".to_string(), SqlOrder::ASC))
                }

                if let Some(q) = query.name {
                    let name_queries = vec![SqlWhereType::EqualWithAlt(
                        "name".to_owned(),
                        "alt".to_owned(),
                        "|".to_owned(),
                        Box::new(q.clone()),
                    )];
                    where_query.add_where(SqlWhereType::Or(name_queries));
                }

                where_query.add_oder(OrderBuilder::new(query.sort.to_string(), query.order));
                where_query.add_oder(OrderBuilder::new("id".to_string(), SqlOrder::ASC));

                let mut query = conn.prepare(&format!(
                    "SELECT {}  FROM series {}{}{}",
                    SERIE_SQL_FIELDS,
                    where_query.format(),
                    where_query.format_order(),
                    pagination
                ))?;
                let rows = query.query_map(where_query.values(), Self::row_to_serie)?;
                let mut backups: Vec<ItemWithRelations<Serie>> = rows
                    .collect::<std::result::Result<Vec<ItemWithRelations<Serie>>, rusqlite::Error>>(
                    )?;
                Self::hydrate_serie_relations(conn, &mut backups)?;
                Ok(backups)
            })
            .await?;
        Ok(row)
    }
    pub async fn get_serie(&self, credential_id: &str) -> Result<Option<ItemWithRelations<Serie>>> {
        let credential_id = credential_id.to_string();
        let row = self
            .connection
            .call(move |conn| {
                let mut query = conn.prepare(&format!(
                    "SELECT {} FROM series WHERE id = ?",
                    SERIE_SQL_FIELDS
                ))?;
                let row = query
                    .query_row([credential_id], Self::row_to_serie)
                    .optional()?;
                let mut values = row.into_iter().collect::<Vec<_>>();
                Self::hydrate_serie_relations(conn, &mut values)?;
                Ok(values.pop())
            })
            .await?;
        Ok(row)
    }

    pub async fn get_serie_by_external_id(
        &self,
        ids: RsIds,
    ) -> Result<Option<ItemWithRelations<Serie>>> {
        let row = self.connection.call( move |conn| {
            let mut query = conn.prepare(&format!("SELECT
            {}
            FROM series
            WHERE
            id = ? or imdb = ? or slug = ? or tmdb = ? or trakt = ? or tvdb = ? or openlibrary_work_id = ? or anilist_manga_id = ? or mangadex_manga_uuid = ? or myanimelist_manga_id = ?", SERIE_SQL_FIELDS))?;
            let row = query.query_row(
            params![
                ids.redseat().unwrap_or("zz").to_string(),
                ids.imdb().unwrap_or("zz").to_string(),
                ids.slug().unwrap_or("zz").to_string(),
                ids.tmdb().unwrap_or(0),
                ids.trakt().unwrap_or(0),
                ids.tvdb().unwrap_or(0),
                ids.openlibrary_work_id().unwrap_or("zz").to_string(),
                ids.anilist_manga_id().unwrap_or(0),
                ids.mangadex_manga_uuid().unwrap_or("zz").to_string(),
                ids.myanimelist_manga_id().unwrap_or(0)
            ],Self::row_to_serie).optional()?;
            let mut values = row.into_iter().collect::<Vec<_>>();
            Self::hydrate_serie_relations(conn, &mut values)?;
            Ok(values.pop())
        }).await?;
        Ok(row)
    }

    pub async fn update_serie(&self, serie_id: &str, update: SerieForUpdate) -> Result<()> {
        let id = serie_id.to_string();
        let existing = self.get_serie(serie_id).await?.ok_or_else(|| {
            SourcesError::UnableToFindSerie(
                "store".to_string(),
                serie_id.to_string(),
                "update_serie".to_string(),
            )
        })?;
        self.connection
            .call(move |conn| {
                let mut where_query = QueryBuilder::new();

                where_query.add_update(&update.name, "name");
                where_query.add_update(&update.kind, "type");

                where_query.add_update(&update.params, "params");
                where_query.add_update(&update.status, "status");
                where_query.add_update(&update.trailer, "trailer");

                where_query.add_update(&update.imdb, "imdb");
                where_query.add_update(&update.slug, "slug");
                where_query.add_update(&update.tmdb, "tmdb");
                where_query.add_update(&update.trakt, "trakt");
                where_query.add_update(&update.tvdb, "tvdb");
                where_query.add_update(&update.otherids, "otherids");
                where_query.add_update(&update.openlibrary_work_id, "openlibrary_work_id");
                where_query.add_update(&update.anilist_manga_id, "anilist_manga_id");
                where_query.add_update(&update.mangadex_manga_uuid, "mangadex_manga_uuid");
                where_query.add_update(&update.myanimelist_manga_id, "myanimelist_manga_id");
                where_query.add_update(&update.imdb_rating, "imdb_rating");
                where_query.add_update(&update.imdb_votes, "imdb_votes");
                where_query.add_update(&update.trakt_rating, "trakt_rating");
                where_query.add_update(&update.trakt_votes, "trakt_votes");

                where_query.add_update(&update.year, "year");
                where_query.add_update(&update.max_created, "max_created");
                where_query.add_update(&update.lang, "lang");
                where_query.add_update(&update.original, "original");
                where_query.add_update(&update.overview, "overview");

                let alts = replace_add_remove_from_array(
                    existing.item.alt,
                    update.alt,
                    update.add_alts,
                    update.remove_alts,
                );
                let alts = to_pipe_separated_optional(alts);
                where_query.add_update(&alts, "alt");

                where_query.add_where(QueryWhereType::Equal("id", &id));

                if !where_query.columns_update.is_empty() {
                    let update_sql = format!(
                        "UPDATE series SET {} {}",
                        where_query.format_update(),
                        where_query.format()
                    );
                    conn.execute(&update_sql, where_query.values())?;
                }
                if let Some(tags) = update.add_tags {
                    for tag in tags {
                        conn.execute(
                            "INSERT OR REPLACE INTO serie_tag_mapping (serie_ref, tag_ref, confidence) VALUES (?, ?, ?)",
                            params![id, tag.id, tag.conf],
                        )?;
                    }
                }
                if let Some(tags) = update.remove_tags {
                    for tag in tags {
                        conn.execute("DELETE FROM serie_tag_mapping WHERE serie_ref = ? AND tag_ref = ?", params![id, tag])?;
                    }
                }
                Ok(())
            })
            .await?;

        Ok(())
    }

    pub async fn update_serie_image(&self, serie_id: String, kind: ImageType) -> Result<()> {
        self.connection
            .call(move |conn| {
                match kind {
                    ImageType::Poster => conn.execute(
                        "update series set posterv = ifnull(posterv, 0) + 1 WHERE id = ?",
                        params![serie_id],
                    )?,
                    ImageType::Background => conn.execute(
                        "update series set backgroundv = ifnull(backgroundv, 0) + 1 WHERE id = ?",
                        params![serie_id],
                    )?,
                    ImageType::Still => 0,
                    ImageType::Card => conn.execute(
                        "update series set cardv = ifnull(cardv, 0) + 1 WHERE id = ?",
                        params![serie_id],
                    )?,
                    ImageType::ClearLogo => 0,
                    ImageType::ClearArt => 0,
                    ImageType::Custom(_) => 0,
                };

                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn add_serie(&self, serie: Serie) -> Result<()> {
        self.connection.call( move |conn| {

            conn.execute("INSERT INTO series (id, name, type, alt, params, imdb, slug, tmdb, trakt, tvdb, otherids, openlibrary_work_id, anilist_manga_id, mangadex_manga_uuid, myanimelist_manga_id, year, imdb_rating, imdb_votes, trailer, trakt_rating, trakt_votes, status, lang, original, overview)
            VALUES (?, ?, ? ,?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)", params![
                serie.id,
                serie.name,
                serie.kind,
                to_pipe_separated_optional(serie.alt),
                serie.params,
                serie.imdb,
                serie.slug,
                serie.tmdb,
                serie.trakt,
                serie.tvdb,
                serie.otherids,
                serie.openlibrary_work_id,
                serie.anilist_manga_id,
                serie.mangadex_manga_uuid,
                serie.myanimelist_manga_id,
                serie.year,
                serie.imdb_rating,
                serie.imdb_votes,
                serie.trailer,
                serie.trakt_rating,
                serie.trakt_votes,
                serie.status,
                serie.lang,
                serie.original,
                serie.overview
            ])?;

            Ok(())
        }).await?;
        Ok(())
    }

    pub async fn remove_serie(&self, serie_id: String) -> Result<()> {
        self.connection
            .call(move |conn| {
                conn.execute("DELETE FROM series WHERE id = ?", &[&serie_id])?;
                conn.execute("DELETE FROM episodes WHERE serie_ref = ?", &[&serie_id])?;
                conn.execute(
                    "DELETE FROM media_serie_mapping WHERE serie_ref = ?",
                    &[&serie_id],
                )?;
                conn.execute(
                    "INSERT INTO deleted (id, type) VALUES (?, ?)",
                    &[&serie_id, "serie"],
                )?;

                Ok(())
            })
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::SqliteLibraryStore;
    use crate::{
        domain::serie::Serie,
        model::series::{SerieForUpdate, SerieForUpdateExt},
    };

    #[tokio::test]
    async fn series_book_identity_fields_roundtrip() {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        let serie = Serie {
            id: "serie-books-ids".to_string(),
            name: "One Piece".to_string(),
            anilist_manga_id: Some(30013),
            mangadex_manga_uuid: Some("manga-level-uuid".to_string()),
            myanimelist_manga_id: Some(13),
            openlibrary_work_id: Some("OL123W".to_string()),
            ..Default::default()
        };
        store.add_serie(serie).await.unwrap();
        let inserted = store.get_serie("serie-books-ids").await.unwrap().unwrap();
        assert_eq!(inserted.item.anilist_manga_id, Some(30013));
        assert_eq!(
            inserted.item.mangadex_manga_uuid.as_deref(),
            Some("manga-level-uuid")
        );
        assert_eq!(inserted.item.myanimelist_manga_id, Some(13));
        assert_eq!(inserted.item.openlibrary_work_id.as_deref(), Some("OL123W"));

        store
            .update_serie(
                "serie-books-ids",
                SerieForUpdate {
                    myanimelist_manga_id: Some(99),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let updated = store.get_serie("serie-books-ids").await.unwrap().unwrap();
        assert_eq!(updated.item.myanimelist_manga_id, Some(99));
    }
    #[tokio::test]
    async fn metadata_refresh_series_roundtrip() {
        use rs_plugin_common_interfaces::domain::other_ids::OtherIds;
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        let stored = Serie {
            id: "refresh-series".into(),
            name: "Old".into(),
            alt: Some(vec!["Manual alias".into()]),
            otherids: Some(OtherIds::from(vec!["offline:keep".into()])),
            ..Default::default()
        };
        store.add_serie(stored.clone()).await.unwrap();
        let fresh = Serie {
            name: "New".into(),
            alt: Some(vec!["Provider alias".into(), "Provider alias".into()]),
            year: Some(2026),
            tvdb: Some(42),
            imdb_rating: Some(8.0),
            imdb_votes: Some(100),
            params: Some(serde_json::json!({"overview":"Description"})),
            otherids: Some(OtherIds::from(vec!["provider:123".into()])),
            lang: Some("ko".into()),
            original: Some("\u{C624}\u{C9D5}\u{C5B4} \u{AC8C}\u{C784}".into()),
            overview: Some("Players compete in children's games.".into()),
            ..stored.clone()
        };
        store
            .update_serie(
                &stored.id,
                SerieForUpdate::from_refresh(&stored, fresh).unwrap(),
            )
            .await
            .unwrap();
        let loaded = store.get_serie(&stored.id).await.unwrap().unwrap().item;
        assert_eq!(loaded.name, "New");
        assert_eq!(
            loaded.alt.as_ref().unwrap(),
            &vec!["Manual alias".to_string(), "Provider alias".to_string()]
        );
        for aliases in [vec![], vec!["Provider alias".into()]] {
            let partial = Serie {
                alt: Some(aliases),
                ..loaded.clone()
            };
            assert!(
                !SerieForUpdate::from_refresh(&loaded, partial)
                    .unwrap()
                    .has_update()
            );
        }
        assert_eq!(loaded.year, Some(2026));
        assert_eq!(loaded.tvdb, Some(42));
        assert_eq!(loaded.imdb_rating, Some(8.0));
        assert_eq!(loaded.imdb_votes, Some(100));
        assert_eq!(loaded.lang.as_deref(), Some("ko"));
        assert_eq!(
            loaded.original.as_deref(),
            Some("\u{C624}\u{C9D5}\u{C5B4} \u{AC8C}\u{C784}")
        );
        assert_eq!(
            loaded.overview.as_deref(),
            Some("Players compete in children's games.")
        );
        assert_eq!(
            loaded.params,
            Some(serde_json::json!({"overview":"Description"}))
        );
        assert!(
            loaded
                .otherids
                .as_ref()
                .unwrap()
                .contains("offline", "keep")
        );
        assert!(
            loaded
                .otherids
                .as_ref()
                .unwrap()
                .contains("provider", "123")
        );
        let sparse = Serie {
            name: loaded.name.clone(),
            ..Default::default()
        };
        assert!(
            !SerieForUpdate::from_refresh(&loaded, sparse)
                .unwrap()
                .has_update()
        );
    }
}
