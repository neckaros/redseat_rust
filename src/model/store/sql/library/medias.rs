use crate::domain::media::MediaForAddExt;
use std::u64;

use chrono::Utc;
use rs_plugin_common_interfaces::{
    domain::{other_ids::OtherIds, rs_ids::RsIds},
    url::RsLink,
};
use rusqlite::{
    OptionalExtension, Row, ToSql, params, params_from_iter,
    types::{FromSql, FromSqlError, FromSqlResult, ToSqlOutput, ValueRef},
};
use serde::{Deserialize, Serialize};
use stream_map_any::StreamMapAnyVariant;

use rs_plugin_common_interfaces::domain::{ItemWithRelations, Relations};

use super::{Result, SqliteLibraryStore};
use crate::model::Error;
use crate::model::encrypted_medias::names_in_clear;
use crate::{
    domain::{
        library::LibraryLimits,
        media::{
            self, FileEpisode, FileType, Media, MediaForInsert, MediaForUpdate, MediaGeoCell,
            MediaItemReference,
        },
        tag::TagForUpdate,
    },
    error::RsResult,
    model::{
        medias::{MediaQuery, MediaSource, RsSort},
        people::PeopleQuery,
        series::SerieQuery,
        store::{
            from_comma_separated_optional, from_pipe_separated_optional,
            sql::{
                OrderBuilder, QueryBuilder, QueryWhereType, RsQueryBuilder, SqlOrder, SqlWhereType,
            },
            to_comma_separated_optional, to_pipe_separated_optional,
        },
        tags::{TagForInsert, TagQuery},
    },
    plugins::sources::error::SourcesError,
    tools::{
        array_tools::AddOrSetArray,
        file_tools::{file_type_from_mime_or_filename, get_mime_from_filename},
        log::{LogServiceType, log_info},
        text_tools::{extract_people, extract_tags},
    },
};

/// A media's tags column: `tag|confidence|model` joined by the unit separator
/// (char 31), which no tag id, score or model id holds. Nothing is trimmed: a
/// model id is kept exactly as written.
fn media_tags_column(text: Option<String>) -> Option<Vec<MediaItemReference>> {
    let text = text?;
    Some(
        text.split('\u{1f}')
            .filter(|s| !s.is_empty())
            .filter_map(|s| s.parse::<MediaItemReference>().ok())
            .collect(),
    )
}

/// Page size of the listing when the query gives none.
pub const MEDIA_QUERY_DEFAULT_LIMIT: usize = 200;
/// Most cells `get_medias_geo` returns, the most crowded first.
pub const MEDIA_GEO_MAX_CELLS: usize = 10_000;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MediaBackup {
    pub id: String,
    pub name: String,
    pub size: Option<u64>,
    pub source_hash: Option<String>,
}

/// A media and its file ([`SqliteLibraryStore::get_media_files`]).
pub struct MediaFile {
    pub id: String,
    pub name: String,
    pub source: String,
    pub mimetype: Option<String>,
    pub md5: Option<String>,
    /// Encrypted by its client, with what opens its file and only this one.
    pub has_record: bool,
}

/// What [`SqliteLibraryStore::replace_media_file`] writes.
pub struct ReplacedFile {
    /// The media's `modified` when its client read it.
    pub modified: i64,
    pub source: String,
    pub size: u64,
    pub name: String,
    pub mimetype: String,
    pub md5: String,
    pub original_hash: Option<String>,
    pub record: String,
}

pub trait RsSortExt {
    fn to_media_query(&self) -> String;
}

impl RsSortExt for RsSort {
    fn to_media_query(&self) -> String {
        match self {
            RsSort::Rating => "rating".to_owned(),
            // One without a duration is as the shortest: a page key can go past it.
            RsSort::Duration => "IFNULL(m.duration, 0)".to_owned(),
            _ => format!("m.{}", self),
        }
    }
}

const MEDIA_QUERY: &str = "SELECT
            m.id, m.source, m.name, m.description, m.type, m.mimetype, m.size,
            art.rating as rating,
            m.md5, m.params,
            m.width, m.height, m.phash, m.thumbhash, m.focal, m.iso, m.colorSpace, m.sspeed, m.orientation, m.duration,
            m.acodecs, m.achan, m.vcodecs, m.fps, m.bitrate, m.long, m.lat, m.model, m.pages, m.progress,
            m.thumb, m.thumbv, m.thumbsize, m.iv, m.origin, m.movie, m.book, m.lang, m.uploader, m.uploadkey, m.modified,
            m.added, m.created
			,(select GROUP_CONCAT(mtm.tag_ref || '|' || IFNULL(mtm.confidence, 100) || '|' || IFNULL(mtm.model, ''), char(31)) from media_tag_mapping mtm where mtm.media_ref = m.id and (mtm.confidence != -1 or mtm.confidence IS NULL)) as tags
			,(select GROUP_CONCAT(people_ref ) from media_people_mapping where media_ref = m.id) as people
			,(select GROUP_CONCAT(serie_ref || '|' || printf('%04d', season) || '|' || printf('%04d', episode)) from media_serie_mapping where media_ref = m.id) as series,
            m.fnumber, m.icc, m.mp,
			m.progress as user_progress,
			art.rating as user_rating,
            m.originalhash, m.originalid, m.face_recognition_error,
            m.record, m.recordv

            FROM medias as m
            LEFT JOIN
					(SELECT
							ref,
							AVG(rating) AS rating
						FROM
							ratings
						WHERE type = 'media'
						GROUP BY
							ref
					) as art
				ON
					art.ref = m.id
        ";

fn media_query(user_id: &Option<String>) -> String {
    if let Some(user_id) = user_id {
        format!("SELECT
            m.id, m.source, m.name, m.description, m.type, m.mimetype, m.size,
            art.rating as rating,
            m.md5, m.params,
            m.width, m.height, m.phash, m.thumbhash, m.focal, m.iso, m.colorSpace, m.sspeed, m.orientation, m.duration,
            m.acodecs, m.achan, m.vcodecs, m.fps, m.bitrate, m.long, m.lat, m.model, m.pages, m.progress,
            m.thumb, m.thumbv, m.thumbsize, m.iv, m.origin, m.movie, m.book, m.lang, m.uploader, m.uploadkey, m.modified,
            m.added, m.created
			,(select GROUP_CONCAT(mtm.tag_ref || '|' || IFNULL(mtm.confidence, 100) || '|' || IFNULL(mtm.model, ''), char(31)) from media_tag_mapping mtm where mtm.media_ref = m.id and (mtm.confidence != -1 or mtm.confidence IS NULL)) as tags
			,(select GROUP_CONCAT(people_ref ) from media_people_mapping where media_ref = m.id) as people
			,(select GROUP_CONCAT(serie_ref || '|' || printf('%04d', season) || '|' || printf('%04d', episode)) from media_serie_mapping where media_ref = m.id) as series,
            m.fnumber, m.icc, m.mp,
			mp.progress as user_progress,
			rt.rating as user_rating,
            m.originalhash, m.originalid, m.face_recognition_error,
            m.record, m.recordv

            FROM medias as m
            LEFT JOIN
					media_progress mp
				ON
					mp.media_ref = m.id and mp.user_ref = '{}'
			LEFT JOIN
					ratings rt
				ON
					rt.ref = m.id and rt.type = 'media' and rt.user_ref = '{}'
			LEFT JOIN
					(SELECT
							ref,
							AVG(rating) AS rating
						FROM
							ratings
						WHERE type = 'media'
						GROUP BY
							ref
					) as art
				ON
					art.ref = m.id


                    ", user_id, user_id)
    } else {
        MEDIA_QUERY.to_string()
    }
}

/// Computed columns the filters and the order of `query` refer to, for a query that
/// selects from `medias AS m` alone, without the joins of the listing.
fn media_filter_fields(query: &MediaQuery) -> String {
    let mut filter_fields = Vec::new();
    if query.min_rating.is_some() || query.max_rating.is_some() || query.sort == RsSort::Rating {
        filter_fields.push(
            ", (SELECT AVG(rating) FROM ratings WHERE type = 'media' AND ref = m.id) AS rating",
        );
    }
    if !query.people.is_empty() {
        filter_fields.push(
            ", (SELECT GROUP_CONCAT(people_ref) FROM media_people_mapping WHERE media_ref = m.id) AS people",
        );
    }
    if !query.series.is_empty() {
        filter_fields.push(
            ", (SELECT GROUP_CONCAT(serie_ref || '|' || printf('%04d', season) || '|' || printf('%04d', episode)) FROM media_serie_mapping WHERE media_ref = m.id) AS series",
        );
    }
    filter_fields.concat()
}

/// Adds a tag to a media (`?1` media, `?2` tag, `?3` confidence, `?4` the id prefix of
/// the model whose score it is, NULL for a person's choice or an import's). One row per
/// media and tag:
/// - a model's score never replaces a row without a model (a person's, an import's),
///   and between two models the higher score stays, with its model, so a second model,
///   or a second frame of a video, never lowers it;
/// - a write without a model replaces a model's row (a person validating a model's
///   tag); against a row without a model, a confidence of none or 1 (a person's choice)
///   is written as given, and no other score replaces it, the higher score staying.
///
/// The rule is in the query itself, so it holds for a tag given twice in one update and
/// for updates that run at the same time.
pub(super) const ADD_MEDIA_TAG: &str =
    "INSERT OR REPLACE INTO media_tag_mapping (media_ref, tag_ref, confidence, model)
    SELECT ?1, ?2, ?3, ?4
    WHERE EXISTS (SELECT 1 FROM medias WHERE id = ?1)
    AND EXISTS (SELECT 1 FROM tags WHERE id = ?2)
    AND CASE WHEN ?4 IS NULL THEN ?3 IS NULL OR ?3 = 1 OR NOT EXISTS (
            SELECT 1 FROM media_tag_mapping WHERE media_ref = ?1 AND tag_ref = ?2
            AND model IS NULL AND (confidence IS NULL OR confidence = 1 OR confidence >= ?3))
        ELSE NOT EXISTS (
            SELECT 1 FROM media_tag_mapping WHERE media_ref = ?1 AND tag_ref = ?2
            AND (model IS NULL OR confidence >= ?3)) END";

fn media_backup_query(query: &MediaQuery) -> String {
    format!(
        "SELECT m.id, m.name, m.size,
                m.md5 AS source_hash{}
         FROM medias AS m",
        media_filter_fields(query)
    )
}

impl SqliteLibraryStore {
    fn row_to_mediasource(row: &Row) -> rusqlite::Result<MediaSource> {
        Ok(MediaSource {
            id: row.get(0)?,
            source: row.get(1)?,
            name: row.get(2)?,
            kind: row.get(3)?,
            thumb_size: row.get(4)?,
            size: row.get(5)?,
            mime: row.get(6)?,
            encrypted_object: row.get(7)?,
        })
    }

    fn row_to_media(row: &Row) -> rusqlite::Result<ItemWithRelations<Media>> {
        let tags: Option<String> = row.get(43)?;
        let people: Option<String> = row.get(44)?;
        let series: Option<String> = row.get(45)?;
        let movie: Option<String> = row.get(35)?;
        let book: Option<String> = row.get(36)?;

        let tags = media_tags_column(tags);
        let people = from_comma_separated_optional::<MediaItemReference>(people);
        let series = from_comma_separated_optional::<FileEpisode>(series);
        let movies = movie.map(|m| vec![m]);
        let books = book.map(|b| vec![b]);

        let has_relations = tags.is_some()
            || people.is_some()
            || series.is_some()
            || movies.is_some()
            || books.is_some();
        let relations = has_relations.then(|| Relations {
            tags,
            people,
            series,
            movies,
            books,
            ..Default::default()
        });

        Ok(ItemWithRelations {
            item: Media {
                id: row.get(0)?,
                source: row.get(1)?,
                name: row.get(2)?,
                description: row.get(3)?,

                kind: row.get(4)?,
                mimetype: row.get(5)?,
                size: row.get(6)?,

                avg_rating: row.get(7)?,
                md5: row.get(8)?,

                params: row.get(9)?,

                width: row.get(10)?,
                height: row.get(11)?,
                phash: row.get(12)?,
                thumbhash: row.get(13)?,
                focal: row.get(14)?,
                iso: row.get(15)?,
                color_space: row.get(16)?,
                sspeed: row.get(17)?,
                orientation: row.get(18)?,

                duration: row.get(19)?,
                acodecs: from_pipe_separated_optional(row.get(20)?),
                achan: from_pipe_separated_optional(row.get(21)?),
                vcodecs: from_pipe_separated_optional(row.get(22)?),
                fps: row.get(23)?,
                bitrate: row.get(24)?,

                long: row.get(25)?,
                lat: row.get(26)?,
                model: row.get(27)?,

                pages: row.get(28)?,

                progress: row.get(49)?,
                thumb: row.get(30)?,
                thumbv: row.get(31)?,

                thumbsize: row.get(32)?,
                iv: row.get(33)?,

                origin: row.get(34)?,
                lang: row.get(37)?,
                uploader: row.get(38)?,
                uploadkey: row.get(39)?,

                modified: row.get(40)?,
                added: row.get(41)?,
                created: row.get(42)?,

                faces: None,
                backups: None,
                embedding: None,

                f_number: row.get(46)?,
                icc: row.get(47)?,
                mp: row.get(48)?,

                rating: row.get(50)?,

                original_hash: row.get(51)?,
                original_id: row.get(52)?,
                face_recognition_error: row.get(53)?,

                record: row.get(54)?,
                record_revision: row.get(55)?,
            },
            relations,
        })
    }

    fn build_media_query(mut query: MediaQuery, limits: LibraryLimits) -> RsQueryBuilder {
        let mut where_query = RsQueryBuilder::new();

        if let Some(text) = query.text {
            let text = format!("%{}%", text);
            where_query.add_where(SqlWhereType::Or(vec![
                SqlWhereType::Like("name".to_owned(), Box::new(text.clone())),
                SqlWhereType::Like("description".to_owned(), Box::new(text.clone())),
            ]));
        }
        let sort = query.sort.to_media_query();

        let mut pagination_handled = false;

        if let Some(page_key_str) = query.page_key {
            //println!("page key {}", page_key_str);
            // Try to split the key into [primary_cursor, id_cursor]
            if let Some((primary, secondary)) = page_key_str.split_once('|') {
                // 1. Process Primary Cursor (Standard behavior)
                if let Ok(primary_val) = primary.parse::<i64>() {
                    // Determine operator based on sort order
                    let op = if query.order == SqlOrder::DESC {
                        "<"
                    } else {
                        ">"
                    };

                    // Construct Tuple Comparison: (sort < val) OR (sort = val AND id < sec_val)
                    // We inject `primary_val` directly (safe as it is an integer)
                    // We bind `secondary` via the parameter (?)
                    let sql = format!(
                        "({col} {op} {val} OR ({col} = {val} AND m.id {op} ?))",
                        col = sort,
                        op = op,
                        val = primary_val
                    );

                    where_query
                        .add_where(SqlWhereType::Custom(sql, Box::new(secondary.to_string())));

                    pagination_handled = true;
                }
                // Mark that we need the secondary sort
            } else {
                // Fallback: No separator, use original logic (single integer)
                if let Ok(val) = page_key_str.parse::<i64>() {
                    if query.order == SqlOrder::DESC {
                        query.before = Some(val);
                    } else {
                        query.after = Some(val);
                    }
                }
            }
        }

        if let Some(q) = query.after {
            if query.sort == RsSort::Added
                || query.sort == RsSort::Modified
                || query.sort == RsSort::Created
            {
                where_query.add_where(SqlWhereType::After(sort.clone(), Box::new(q)));
            } else {
                where_query.add_where(SqlWhereType::After("m.modified".to_owned(), Box::new(q)));
            }
        } else if let Some(q) = query.before {
            if query.sort == RsSort::Added
                || query.sort == RsSort::Modified
                || query.sort == RsSort::Created
            {
                where_query.add_where(SqlWhereType::Before(sort.clone(), Box::new(q)));
            } else {
                where_query.add_where(SqlWhereType::Before("m.modified".to_owned(), Box::new(q)));
            }
        }

        let limit = if let Some(minutes) = limits.delay {
            Some(Utc::now().timestamp_millis() - (minutes * 60000))
        } else {
            None
        };
        if let Some(added) = query.added_before {
            let added = if let Some(limit) = limit {
                added.min(limit)
            } else {
                added
            };
            where_query.add_where(SqlWhereType::Before("m.added".to_owned(), Box::new(added)));
        } else if let Some(limit) = limit {
            where_query.add_where(SqlWhereType::Before("m.added".to_owned(), Box::new(limit)));
        }
        if let Some(added) = query.added_after {
            where_query.add_where(SqlWhereType::After("m.added".to_owned(), Box::new(added)));
        }

        if let Some(added) = query.created_before {
            where_query.add_where(SqlWhereType::Before(
                "m.created".to_owned(),
                Box::new(added),
            ));
        }
        if let Some(added) = query.created_after {
            where_query.add_where(SqlWhereType::After("m.created".to_owned(), Box::new(added)));
        }

        if let Some(added) = query.modified_before {
            where_query.add_where(SqlWhereType::Before(
                "m.modified".to_owned(),
                Box::new(added),
            ));
        }
        if let Some(added) = query.modified_after {
            where_query.add_where(SqlWhereType::After(
                "m.modified".to_owned(),
                Box::new(added),
            ));
        }

        if let Some(long) = query.long {
            let distance = query.distance.map(|d| d * 0.008).unwrap_or(0.1);
            where_query.add_where(SqlWhereType::Between(
                "long".to_owned(),
                Box::new(long - distance),
                Box::new(long + distance),
            ));
        }
        if let Some(lat) = query.lat {
            let distance = query.distance.map(|d| d * 0.008).unwrap_or(0.1);
            where_query.add_where(SqlWhereType::Between(
                "lat".to_owned(),
                Box::new(lat - distance),
                Box::new(lat + distance),
            ));
        }

        if let [west, south, east, north] = query.gps_square[..] {
            where_query.add_where(SqlWhereType::Between(
                "lat".to_owned(),
                Box::new(south),
                Box::new(north),
            ));
            if west <= east {
                where_query.add_where(SqlWhereType::Between(
                    "long".to_owned(),
                    Box::new(west),
                    Box::new(east),
                ));
            } else {
                // The area crosses the 180th meridian. `long IS NOT NULL` lets SQLite
                // read the index of the medias with a position.
                where_query.add_where(SqlWhereType::Static("long IS NOT NULL".to_owned()));
                where_query.add_where(SqlWhereType::Or(vec![
                    SqlWhereType::GreaterOrEqual("long".to_owned(), Box::new(west)),
                    SqlWhereType::SmallerOrEqual("long".to_owned(), Box::new(east)),
                ]));
            }
        }

        if !query.types.is_empty() {
            let mut types = vec![];
            for kind in query.types {
                types.push(SqlWhereType::Equal("m.type".to_owned(), Box::new(kind)));
            }
            where_query.add_where(SqlWhereType::Or(types));
        }

        for person in query.people {
            where_query.add_where(SqlWhereType::InStringList(
                "people".to_owned(),
                ",".to_owned(),
                Box::new(person),
            ));
        }

        //let series_formated = &query.series.iter().map(|s| format!("{}|", s)).collect::<Vec<String>>();
        for serie in query.series {
            if serie.contains('|') {
                where_query.add_where(SqlWhereType::Custom(
                    "series like '%' || ? || '%'".to_owned(),
                    Box::new(serie),
                ));
            } else {
                where_query.add_where(SqlWhereType::Custom(
                    "(',' || series || ',' LIKE '%,' || ? || '|%')".to_owned(),
                    Box::new(serie),
                ));
            }
        }

        if let Some(movie) = query.movie {
            where_query.add_where(SqlWhereType::Equal("movie".to_string(), Box::new(movie)));
        }
        if let Some(book) = query.book {
            where_query.add_where(SqlWhereType::Equal("book".to_string(), Box::new(book)));
        }

        if let Some(duration) = query.min_duration {
            where_query.add_where(SqlWhereType::After(
                "duration".to_string(),
                Box::new(duration),
            ));
        }
        if let Some(duration) = query.max_duration {
            where_query.add_where(SqlWhereType::Before(
                "duration".to_string(),
                Box::new(duration),
            ));
        }

        if let Some(size) = query.min_size {
            where_query.add_where(SqlWhereType::GreaterOrEqual(
                "size".to_string(),
                Box::new(size),
            ));
        }
        if let Some(size) = query.max_size {
            where_query.add_where(SqlWhereType::SmallerOrEqual(
                "size".to_string(),
                Box::new(size),
            ));
        }

        if let Some(rating) = query.min_rating {
            where_query.add_where(SqlWhereType::GreaterOrEqual(
                "rating".to_string(),
                Box::new(rating),
            ));
        }
        if let Some(rating) = query.max_rating {
            where_query.add_where(SqlWhereType::SmallerOrEqual(
                "rating".to_string(),
                Box::new(rating),
            ));
        }

        if let Some(codec) = query.vcodec {
            where_query.add_where(SqlWhereType::SeparatedContain(
                "vcodecs".to_string(),
                ",".to_string(),
                Box::new(codec),
            ));
        }

        if let Some(key) = query.uploadkey {
            where_query.add_where(SqlWhereType::Equal("uploadkey".to_string(), Box::new(key)));
        }

        where_query.add_oder(OrderBuilder::new(sort.to_owned(), query.order.clone()));
        if sort == "rating" {
            where_query.add_oder(OrderBuilder::new("m.added".to_owned(), SqlOrder::DESC));
        }

        where_query.add_oder(OrderBuilder::new("m.id".to_owned(), query.order));

        let tag_filter = query
            .tags_confidence
            .map(|conf| format!(" and (IFNULL(confidence, 100) >= {conf})"))
            // A tag refused on a media (-1) is not on it.
            .unwrap_or_else(|| " and (IFNULL(confidence, 100) != -1)".to_owned());
        let wanted = query.tags.into_iter().map(|tag| (tag, "IN"));
        let excluded = query.excluded_tags.into_iter().map(|tag| (tag, "NOT IN"));
        for (tag, is_in) in wanted.chain(excluded) {
            // On the media, or on a person of it: a person's tags have no confidence.
            let tags = where_query.add_subtree("tags", Box::new(tag));
            where_query.add_where(SqlWhereType::Static(format!(
                "m.id {is_in} (SELECT media_ref FROM media_tag_mapping WHERE tag_ref IN {tags}{tag_filter}
                 UNION ALL
                 SELECT media_ref FROM media_people_mapping WHERE people_ref IN (
                     SELECT people_ref FROM people_tag_mapping WHERE tag_ref IN {tags}))"
            )));
        }

        where_query
    }

    pub async fn get_medias(
        &self,
        query: MediaQuery,
        limits: LibraryLimits,
    ) -> Result<Vec<ItemWithRelations<Media>>> {
        let row = self
            .connection
            .call(move |conn| {
                let media_raw_query = media_query(&limits.user_id);

                let limit = query.limit.unwrap_or(MEDIA_QUERY_DEFAULT_LIMIT);
                let mut where_query = Self::build_media_query(query, limits);

                let mut query = conn.prepare(&format!(
                    "
            {}
            {}
            {}
            {}
             LIMIT {}",
                    where_query.format_recursive(),
                    media_raw_query,
                    where_query.format(),
                    where_query.format_order(),
                    limit
                ))?;

                //println!("query {:?}", query.expanded_sql());

                let rows = query.query_map(where_query.values(), Self::row_to_media)?;
                let backups: Vec<ItemWithRelations<Media>> = rows
                    .collect::<std::result::Result<Vec<ItemWithRelations<Media>>, rusqlite::Error>>(
                    )?;
                Ok(backups)
            })
            .await?;
        Ok(row)
    }

    /// Ids of every media the listing returns for `query` and `limits`, in its order.
    /// The page limit of the query is not applied.
    pub async fn get_media_ids(
        &self,
        query: MediaQuery,
        limits: LibraryLimits,
    ) -> Result<Vec<String>> {
        let fields = media_filter_fields(&query);
        let ids = self
            .connection
            .call(move |conn| {
                let mut where_query = Self::build_media_query(query, limits);
                let mut query = conn.prepare(&format!(
                    "{} SELECT m.id{} FROM medias AS m {} {}",
                    where_query.format_recursive(),
                    fields,
                    where_query.format(),
                    where_query.format_order(),
                ))?;
                let rows = query.query_map(where_query.values(), |row| row.get::<_, String>(0))?;
                Ok(rows.collect::<std::result::Result<Vec<_>, rusqlite::Error>>()?)
            })
            .await?;
        Ok(ids)
    }

    /// The medias among `ids` that the listing would return for `query` and `limits`,
    /// in no particular order.
    pub async fn get_medias_by_ids(
        &self,
        ids: Vec<String>,
        query: MediaQuery,
        limits: LibraryLimits,
    ) -> Result<Vec<ItemWithRelations<Media>>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let row = self
            .connection
            .call(move |conn| {
                let media_raw_query = media_query(&limits.user_id);
                let mut where_query = Self::build_media_query(query, limits);
                where_query.add_where(SqlWhereType::In(
                    "m.id".to_owned(),
                    ids.into_iter()
                        .map(|id| Box::new(id) as Box<dyn ToSql>)
                        .collect(),
                ));

                let mut query = conn.prepare(&format!(
                    "{} {} {}",
                    where_query.format_recursive(),
                    media_raw_query,
                    where_query.format(),
                ))?;
                let rows = query.query_map(where_query.values(), Self::row_to_media)?;
                Ok(rows.collect::<std::result::Result<Vec<_>, rusqlite::Error>>()?)
            })
            .await?;
        Ok(row)
    }

    pub async fn count_medias(&self, query: MediaQuery, limits: LibraryLimits) -> Result<u64> {
        let row = self
            .connection
            .call(move |conn| {
                let limit = query.limit.unwrap_or(200);
                let mut where_query = Self::build_media_query(query, limits);

                let mut query = conn.prepare(&format!(
                    "
            {}
            SELECT
            count(m.id)

            FROM medias as m
             {}
                          {}
             LIMIT {}",
                    where_query.format_recursive(),
                    where_query.format(),
                    where_query.format_order(),
                    limit
                ))?;

                //println!("query {:?}", query.expanded_sql());

                let row: u64 = query.query_row(where_query.values(), |row| row.get(0))?;

                Ok(row)
            })
            .await?;
        Ok(row)
    }

    pub async fn get_media(
        &self,
        media_id: &str,
        user_id: Option<String>,
    ) -> Result<Option<ItemWithRelations<Media>>> {
        let media_id = media_id.to_string();
        let row = self
            .connection
            .call(move |conn| {
                let media_raw_query = media_query(&user_id);
                let mut query = conn.prepare(&format!("{} WHERE id = ?", media_raw_query))?;
                let row = query.query_row([media_id], Self::row_to_media).optional()?;
                Ok(row)
            })
            .await?;
        Ok(row)
    }

    pub async fn get_media_by_hash(
        &self,
        hash: String,
        check_original: bool,
    ) -> Option<ItemWithRelations<Media>> {
        let row = self
            .connection
            .call(move |conn| {
                let media_raw_query = media_query(&None);
                let mut query = if check_original {
                    conn.prepare(&format!(
                        "{} WHERE md5 = ? or originalhash = ?",
                        media_raw_query
                    ))?
                } else {
                    conn.prepare(&format!("{} WHERE md5 = ?", media_raw_query))?
                };
                let row = if check_original {
                    query.query_row(params![hash, hash], Self::row_to_media)?
                } else {
                    query.query_row(params![hash], Self::row_to_media)?
                };
                Ok(row)
            })
            .await;
        row.ok()
    }

    pub async fn get_media_by_origin(&self, origin: RsLink) -> Option<ItemWithRelations<Media>> {
        let origin = origin.to_owned();
        let row = self.connection.call( move |conn| {
            let query_elements = if let Some(file) = origin.file {
                (vec![origin.platform.to_owned(), origin.id.to_owned(), file], "where json_extract(origin, '$.platform') = ? and json_extract(origin, '$.id') = ? and json_extract(origin, '$.file') = ?")
            } else {
                (vec![origin.platform.to_owned(), origin.id.to_owned()], "where json_extract(origin, '$.platform') = ? and json_extract(origin, '$.id') = ?")
            };
            let media_raw_query = media_query(&None);

            let mut query = conn.prepare(&format!("{} {}", media_raw_query,query_elements.1))?;
            //println!("q {:?}", query.expanded_sql());
            let row = query.query_row(
                params_from_iter(query_elements.0) ,Self::row_to_media)?;
            Ok(row)
        }).await;
        row.ok()
    }

    /// The origin of each media of the person whose origin has one of these ids, with how
    /// many files it holds when it is an album.
    pub async fn get_media_origins(
        &self,
        person: &str,
        ids: Vec<String>,
    ) -> Result<Vec<(RsLink, Option<usize>)>> {
        let person = person.to_string();
        let ids = serde_json::to_string(&ids)?;
        let origins = self
            .connection
            .call(move |conn| {
                let mut query = conn.prepare(
                    "SELECT origin, CASE WHEN type = ? THEN pages END
                    FROM medias
                    WHERE id IN (SELECT media_ref FROM media_people_mapping WHERE people_ref = ?)
                    AND json_valid(origin)
                    AND json_extract(origin, '$.id') IN (SELECT value FROM json_each(?))",
                )?;
                let rows = query.query_map(params![FileType::Album, person, ids], |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?;
                Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?;
        Ok(origins)
    }

    pub async fn get_media_source(&self, media_id: &str) -> Result<Option<MediaSource>> {
        let media_id = media_id.to_string();
        let row = self
            .connection
            .call(move |conn| {
                let mut query = conn.prepare(
                    "SELECT
            id, source, name, type, thumbsize, size, mimetype, record IS NOT NULL
            FROM medias
            WHERE id = ?",
                )?;
                let row = query
                    .query_row([media_id], Self::row_to_mediasource)
                    .optional()?;
                Ok(row)
            })
            .await?;
        Ok(row)
    }

    pub async fn get_media_ids_for_book(&self, book_id: &str) -> Result<Vec<String>> {
        let book_id = book_id.to_string();
        Ok(self
            .connection
            .call(move |conn| {
                let mut query = conn.prepare("SELECT id FROM medias WHERE book = ? ORDER BY id")?;
                let rows = query.query_map([book_id], |row| row.get(0))?;
                Ok(rows.collect::<std::result::Result<Vec<String>, rusqlite::Error>>()?)
            })
            .await?)
    }

    pub async fn get_media_ids_for_movie(&self, movie_id: &str) -> Result<Vec<String>> {
        let movie_id = movie_id.to_string();
        Ok(self
            .connection
            .call(move |conn| {
                let mut query =
                    conn.prepare("SELECT id FROM medias WHERE movie = ? ORDER BY id")?;
                let rows = query.query_map([movie_id], |row| row.get(0))?;
                Ok(rows.collect::<std::result::Result<Vec<String>, rusqlite::Error>>()?)
            })
            .await?)
    }

    pub async fn get_all_sources(&self) -> Result<Vec<String>> {
        let rows = self
            .connection
            .call(move |conn| {
                let mut query = conn.prepare("SELECT distinct(source) as sourcs from medias")?;
                let rows = query.query_map(params![], |row| {
                    let s: String = row.get(0)?;
                    Ok(s)
                })?;
                let rows: Vec<String> =
                    rows.collect::<std::result::Result<Vec<String>, rusqlite::Error>>()?;
                Ok(rows)
            })
            .await?;
        Ok(rows)
    }

    /// Returns all (media_id, source) pairs for encryption migration
    pub async fn get_all_media_id_sources(&self) -> Result<Vec<(String, String)>> {
        let rows = self
            .connection
            .call(move |conn| {
                let mut query = conn.prepare("SELECT id, source FROM medias")?;
                let rows = query.query_map(params![], |row| {
                    let id: String = row.get(0)?;
                    let source: String = row.get(1)?;
                    Ok((id, source))
                })?;
                let rows: Vec<(String, String)> =
                    rows.collect::<std::result::Result<Vec<(String, String)>, rusqlite::Error>>()?;
                Ok(rows)
            })
            .await?;
        Ok(rows)
    }

    /// The medias that have a file, and what tells which file.
    pub async fn get_media_files(&self) -> Result<Vec<MediaFile>> {
        Ok(self
            .connection
            .call(|conn| {
                let mut query = conn.prepare(
                    "SELECT id, name, source, mimetype, md5, record IS NOT NULL FROM medias
                     WHERE source IS NOT NULL AND source <> '' ORDER BY id",
                )?;
                let files = query.query_map([], |row| {
                    Ok(MediaFile {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        source: row.get(2)?,
                        mimetype: row.get(3)?,
                        md5: row.get(4)?,
                        has_record: row.get(5)?,
                    })
                })?;
                Ok(files.collect::<rusqlite::Result<Vec<_>>>()?)
            })
            .await?)
    }

    /// Whether a thumbnail was ever written for a media.
    pub async fn has_thumbnails(&self) -> Result<bool> {
        Ok(self
            .connection
            .call(|conn| {
                Ok(conn.query_row(
                    "SELECT EXISTS(SELECT 1 FROM medias WHERE thumbv IS NOT NULL)",
                    [],
                    |row| row.get(0),
                )?)
            })
            .await?)
    }

    /// Gives the media whose file is `old_source` the file `new_source`: 0 when no media
    /// has it anymore.
    pub async fn replace_source(&self, old_source: &str, new_source: &str) -> Result<usize> {
        let old_source = old_source.to_string();
        let new_source = new_source.to_string();
        Ok(self
            .connection
            .call(move |conn| {
                Ok(conn.execute(
                    "UPDATE medias SET source = ? WHERE source = ?",
                    params![new_source, old_source],
                )?)
            })
            .await?)
    }

    /// What the file of a media holds, once it has another content.
    pub async fn set_media_content(&self, id: &str, md5: &str, size: Option<u64>) -> Result<()> {
        let (id, md5) = (id.to_string(), md5.to_string());
        self.connection
            .call(move |conn| {
                conn.execute(
                    "UPDATE medias SET md5 = ?, size = ? WHERE id = ?",
                    params![md5, size, id],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// The medias with a position that the listing returns for `query` and `limits`,
    /// grouped into the cells of a world grid of `cell` degrees, from latitude -90 and
    /// longitude -180. Each cell gives the average position of its medias, their number
    /// and its most recent media; the most crowded cells come first, at most
    /// `MEDIA_GEO_MAX_CELLS`.
    pub async fn get_medias_geo(
        &self,
        mut query: MediaQuery,
        cell: f64,
        limits: LibraryLimits,
    ) -> Result<Vec<MediaGeoCell>> {
        if !cell.is_finite() || cell <= 0.0 {
            return Err(Error::ServiceError(
                format!("invalid map cell size: {cell}"),
                None,
            ));
        }
        // The listing's page and order mean nothing here. An order by date picks the
        // date that `after` and `before` read, any other reads `modified`, as the
        // default order does.
        query.page_key = None;
        query.limit = None;
        if !matches!(
            query.sort,
            RsSort::Added | RsSort::Modified | RsSort::Created
        ) {
            query.sort = RsSort::Modified;
        }
        // The last cell of each axis also holds latitude 90 and longitude 180, and a
        // position outside the world goes to the cell at its edge.
        let last_lat = ((180.0 / cell).ceil() as i64 - 1).max(0);
        let last_long = ((360.0 / cell).ceil() as i64 - 1).max(0);
        let fields = media_filter_fields(&query);
        let cells = self
            .connection
            .call(move |conn| {
                let mut where_query = Self::build_media_query(query, limits);
                where_query.add_where(SqlWhereType::Static(
                    "m.lat IS NOT NULL AND m.long IS NOT NULL".to_owned(),
                ));
                // `cell` is a finite float above 0, checked above, never text from the
                // request; `last_lat` and `last_long` are integers. A media with neither
                // date comes after every dated one.
                let mut query = conn.prepare(&format!(
                    "{recursive}
                    SELECT AVG(lat), AVG(long), COUNT(*), id,
                        MAX(COALESCE(created, added, {min}))
                    FROM (SELECT m.id, m.lat, m.long, m.created, m.added{fields}
                        FROM medias AS m {wheres})
                    GROUP BY MIN(MAX(CAST((lat + 90.0) / {cell:?} AS INTEGER), 0), {last_lat}),
                        MIN(MAX(CAST((long + 180.0) / {cell:?} AS INTEGER), 0), {last_long})
                    ORDER BY COUNT(*) DESC
                    LIMIT {MEDIA_GEO_MAX_CELLS}",
                    recursive = where_query.format_recursive(),
                    wheres = where_query.format(),
                    min = i64::MIN,
                ))?;
                let rows = query.query_map(where_query.values(), |row| {
                    Ok(MediaGeoCell {
                        lat: row.get(0)?,
                        long: row.get(1)?,
                        count: row.get(2)?,
                        media: row.get(3)?,
                    })
                })?;
                Ok(rows.collect::<std::result::Result<Vec<_>, rusqlite::Error>>()?)
            })
            .await?;
        Ok(cells)
    }

    pub async fn get_all_medias_to_backup(&self, query: MediaQuery) -> Result<Vec<MediaBackup>> {
        //println!("mediaquery: {:?}", query);
        let backup_query = media_backup_query(&query);
        let rows = self
            .connection
            .call(move |conn| {
                let mut where_query = Self::build_media_query(query, LibraryLimits::default());
                let mut query = conn.prepare(&format!(
                    "
        {}
        {}
        {}
        ORDER BY m.id ASC",
                    where_query.format_recursive(),
                    backup_query,
                    where_query.format()
                ))?;
                //format!("query: {:?}", query.expanded_sql());
                let rows = query.query_map(where_query.values(), |row| {
                    let s: MediaBackup = MediaBackup {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        size: row.get(2)?,
                        source_hash: row.get(3)?,
                    };
                    Ok(s)
                })?;
                let rows: Vec<MediaBackup> =
                    rows.collect::<std::result::Result<Vec<MediaBackup>, rusqlite::Error>>()?;
                Ok(rows)
            })
            .await?;
        Ok(rows)
    }

    pub async fn update_media_thumb(&self, media_id: String) -> Result<()> {
        self.connection
            .call(move |conn| {
                conn.execute(
                    "update medias set thumbv = ifnull(thumbv, 0) + 1 WHERE id = ?",
                    params![media_id],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn update_media(
        &self,
        media_id: &str,
        mut update: MediaForUpdate,
        user_id: Option<String>,
    ) -> Result<()> {
        let changed = Error::ChangedSinceRead(media_id.to_string());
        let in_clear = !names_in_clear(&update).is_empty();
        let id = media_id.to_string();
        let existing = self
            .get_media(media_id, user_id.clone())
            .await?
            .ok_or_else(|| {
                SourcesError::UnableToFindMedia(
                    "store".to_string(),
                    media_id.to_string(),
                    "update_media".to_string(),
                )
            })?;

        if let Some(rename) = &update.name {
            if let Some(mime) = get_mime_from_filename(&rename) {
                update.mimetype = Some(mime.clone());
                update.kind = Some(file_type_from_mime_or_filename(&mime, rename));
            }
        }

        if let Some(gps) = &update.gps {
            let splited: Vec<&str> = gps.split(',').map(|t| t.trim()).collect();
            let lat =
                splited
                    .first()
                    .and_then(|s| s.parse::<f64>().ok())
                    .ok_or(Error::ServiceError(
                        "updating media".to_owned(),
                        Some(format!("invalid latitude: {}", gps)),
                    ))?;
            let long =
                splited
                    .get(1)
                    .and_then(|s| s.parse::<f64>().ok())
                    .ok_or(Error::ServiceError(
                        "updating media".to_owned(),
                        Some(format!("invalid longitude: {}", gps)),
                    ))?;
            update.lat = Some(lat);
            update.long = Some(long);
        }

        //add tags in description to lookups
        if let Some(description) = &update.description {
            let parsed_tags = extract_tags(&description);
            if parsed_tags.len() > 0 {
                update.tags_lookup.add_or_set(parsed_tags);
            }
        }
        //add people in description to lookups
        if let Some(description) = &update.description {
            let parsed_people = extract_people(&description);
            if parsed_people.len() > 0 {
                update.people_lookup.add_or_set(parsed_people);
            }
        }
        // Find tags with lookup
        if let Some(mut lookup_tags) = update.tags_lookup.clone() {
            if let Some(people) = &update.people_lookup {
                for person in people {
                    let person = if person.contains("@") {
                        person.to_string()
                    } else {
                        format!("@{}", person)
                    };
                    lookup_tags.push(person);
                }
            }
            let mut found_tags: Vec<MediaItemReference> = vec![];
            //println!("lookup tags: {:?}", lookup_tags);
            for lookup_tag in lookup_tags {
                let found = self
                    .get_tags(TagQuery::new_with_name(&lookup_tag.replace('#', "")))
                    .await?;
                if let Some(tag) = found.first() {
                    found_tags.push(MediaItemReference {
                        id: tag.id.clone(),
                        conf: Some(100),
                        model: None,
                    });
                } else {
                    let tag = self
                        .get_or_create_path(
                            vec!["imported", &lookup_tag.replace('#', "")],
                            TagForUpdate {
                                generated: Some(true),
                                ..Default::default()
                            },
                        )
                        .await?;
                    found_tags.push(MediaItemReference {
                        id: tag.id.clone(),
                        conf: Some(100),
                        model: None,
                    });
                }
            }

            //println!("found tags: {:?}", found_tags);
            if found_tags.len() > 0 {
                update.add_tags.add_or_set(found_tags);
            }
        }

        // The people of the account that posted it.
        if let Some(origin) = &update.origin {
            let people: Vec<MediaItemReference> = (self.origin_people(origin).await?)
                .into_iter()
                .map(|id| MediaItemReference {
                    id,
                    conf: Some(100),
                    model: None,
                })
                .collect();
            if !people.is_empty() {
                update.add_people.add_or_set(people);
            }
        }

        // Find people with lookup
        if let Some(lookup_people) = update.people_lookup {
            let mut found_people: Vec<MediaItemReference> = vec![];
            for lookup_tag in lookup_people {
                let found = self.get_people(PeopleQuery::from_name(&lookup_tag)).await?;
                if let Some(person) = found.first() {
                    found_people.push(MediaItemReference {
                        id: person.id.clone(),
                        conf: Some(100),
                        model: None,
                    });
                }
            }
            if !found_people.is_empty() {
                update.add_people.add_or_set(found_people);
            }
        }

        // Find serie with lookup
        if let Some(lookup_series) = update.series_lookup {
            println!("looking for series {:?}", lookup_series);
            let mut found_series: Vec<FileEpisode> = vec![];
            for lookup_serie in lookup_series {
                let found = self
                    .get_series(SerieQuery {
                        name: Some(lookup_serie),
                        ..Default::default()
                    })
                    .await?;
                if let Some(serie) = found.first() {
                    found_series.push(FileEpisode {
                        id: serie.item.id.to_string(),
                        season: update.season,
                        episode: update.episode,
                        episode_to: None,
                    });
                }
            }
            println!("Found Series {:?}", found_series);
            if !found_series.is_empty() {
                update.add_series.add_or_set(found_series);
            }
        }

        // Resolve plugin IDs (containing ':') in add_people/add_tags/book to internal IDs.
        // Plugins like nhentai provide both lookup names (people_lookup/tags_lookup) which resolve
        // correctly above, AND add_people/add_tags with plugin-specific IDs (e.g. "nhentai-artist:X")
        // that get merged in. These plugin IDs don't exist in the people/tags/books tables and would
        // create broken references in the mapping tables.
        if let Some(ref mut add_people) = update.add_people {
            let mut resolved = Vec::new();
            for person in add_people.drain(..) {
                if !person.id.contains(':') {
                    resolved.push(person);
                } else {
                    let mut ids = RsIds::default();
                    let parts: Vec<&str> = person.id.splitn(2, ':').collect();
                    if parts.len() == 2 {
                        ids.set(parts[0], parts[1]);
                    }
                    if let Ok(Some(found)) = self.get_person_by_external_id(ids).await {
                        resolved.push(MediaItemReference {
                            id: found.id,
                            conf: person.conf,
                            model: None,
                        });
                    }
                }
            }
            *add_people = resolved;
        }

        if let Some(ref mut add_tags) = update.add_tags {
            let mut resolved = Vec::new();
            for tag in add_tags.drain(..) {
                if !tag.id.contains(':') {
                    resolved.push(tag);
                } else {
                    let other_ids = OtherIds::from(vec![tag.id.clone()]);
                    if let Ok(Some(found)) = self.get_tag_by_otherids(other_ids).await {
                        resolved.push(MediaItemReference {
                            id: found.id,
                            conf: tag.conf,
                            model: None,
                        });
                    }
                }
            }
            *add_tags = resolved;
        }

        if let Some(ref book_id) = update.book {
            if book_id.contains(':') {
                let existing = self.get_book(book_id).await?;
                if existing.is_none() {
                    let mut ids = RsIds::default();
                    let parts: Vec<&str> = book_id.splitn(2, ':').collect();
                    if parts.len() == 2 {
                        ids.set(parts[0], parts[1]);
                    }
                    if let Ok(Some(found)) = self.get_book_by_external_id(ids).await {
                        update.book = Some(found.item.id);
                    } else {
                        update.book = None;
                    }
                }
            }
        }

        let written = self.connection.call( move |conn| {
            // All or nothing.
            let tx = conn.transaction()?;
            // Its file may have been replaced by an encrypted one since it was read: what is
            // in clear must not come back beside its record.
            if in_clear
                && tx
                    .query_row(
                        "SELECT record IS NOT NULL FROM medias WHERE id = ?",
                        params![id],
                        |row| row.get(0),
                    )
                    .optional()?
                    .unwrap_or(false)
            {
                return Ok(false);
            }
            if let Some(record) = &update.record {
                let written = tx.execute(
                    "UPDATE medias SET record = ?, recordv = recordv + 1
                    WHERE id = ? AND record IS NOT NULL AND recordv = ?",
                    params![record, id, update.record_revision],
                )?;
                if written == 0 {
                    return Ok(false);
                }
            }

            let mut where_query = QueryBuilder::new();


            where_query.add_update(&update.name, "name");
            where_query.add_update(&update.description, "description");
            where_query.add_update(&update.mimetype, "mimetype");
            where_query.add_update(&update.kind, "type");
            where_query.add_update(&update.size, "size");
            where_query.add_update(&update.md5, "md5");
            where_query.add_update(&update.created, "created");

            where_query.add_update(&update.width, "width");
            where_query.add_update(&update.height, "height");
            where_query.add_update(&update.color_space, "colorSpace");
            where_query.add_update(&update.icc, "icc");
            where_query.add_update(&update.mp, "mp");
            where_query.add_update(&update.fps, "fps");
            where_query.add_update(&update.bitrate, "bitrate");
            where_query.add_update(&update.orientation, "orientation");
            where_query.add_update(&update.iso, "iso");
            where_query.add_update(&update.focal, "focal");
            where_query.add_update(&update.sspeed, "sspeed");
            where_query.add_update(&update.f_number, "fnumber");
            where_query.add_update(&update.model, "model");
            where_query.add_update(&update.pages, "pages");

            let v = to_comma_separated_optional(update.vcodecs);
            where_query.add_update(&v, "vcodecs");
            let v = to_comma_separated_optional(update.acodecs);
            where_query.add_update(&v, "acodecs");


            where_query.add_update(&update.duration, "duration");

            //where_query.add_update(&update.progress, "progress");


            where_query.add_update(&update.long, "long");
            where_query.add_update(&update.lat, "lat");

            where_query.add_update(&update.origin, "origin");
            where_query.add_update(&update.movie, "movie");
            where_query.add_update(&update.book, "book");
            // A removal applies to the media's own movie or book, and a new one wins.
            let relations = existing.relations.as_ref();
            let has = |ids: Option<&Vec<String>>, id: &Option<String>| {
                id.as_ref().is_some_and(|id| ids.is_some_and(|ids| ids.contains(id)))
            };
            if update.movie.is_none() && has(relations.and_then(|r| r.movies.as_ref()), &update.remove_movie) {
                where_query.add_nullify("movie");
            }
            if update.book.is_none() && has(relations.and_then(|r| r.books.as_ref()), &update.remove_book) {
                where_query.add_nullify("book");
            }

            where_query.add_update(&update.lang, "lang");

            where_query.add_update(&update.uploader, "uploader");
            where_query.add_update(&update.uploadkey, "uploadkey");

            where_query.add_update(&update.original_hash, "originalhash");
            where_query.add_update(&update.original_id, "originalid");

            where_query.add_where(QueryWhereType::Equal("id", &id));
            if !where_query.columns_update.is_empty() {
                let update_sql = format!("UPDATE medias SET {} {}", where_query.format_update(), where_query.format());
                tx.execute(&update_sql, where_query.values())?;
            }


           /*  if let Some(user_id) = user_id {
                if let Some(rating) = update.rating {
                    tx.execute("INSERT OR REPLACE INTO ratings (media_ref, user_ref, rating) VALUES (? ,? , ?)", params![id, user_id, rating])?;
                }
                if let Some(progress) = update.progress {
                    tx.execute("INSERT OR REPLACE INTO media_progress (media_ref, user_ref, progress) VALUES (? ,? , ?)", params![id, user_id, progress])?;
                }
            }*/



            let all_tags: Vec<String> = existing.relations.as_ref().and_then(|r| r.tags.as_ref()).cloned().unwrap_or_default().into_iter().filter(|t| t.conf.unwrap_or(1) == 1).map(|t| t.id).collect();
            if let Some(add_tags) = update.add_tags {
                for tag in add_tags {
                    if !all_tags.contains(&tag.id) {
                        // A client's or an import's add: never a model's score.
                        let r = tx.execute(ADD_MEDIA_TAG, params![id, tag.id, tag.conf, Option::<String>::None]);
                        if let Err(error) = r {
                            log_info(LogServiceType::Source, format!("unable to add tag {:?}: {:?}", tag, error));
                        }
                    }
                }
            }
            if let Some(remove_tags) = update.remove_tags {
                for tag in remove_tags {
                    tx.execute("DELETE FROM media_tag_mapping WHERE media_ref = ? and tag_ref = ?", params![id, tag])?;
                }
            }



            let all_people: Vec<String> = existing.relations.as_ref().and_then(|r| r.people.as_ref()).cloned().unwrap_or_default().into_iter().map(|t| t.id).collect();
            if let Some(add_people) = update.add_people {
                for person in add_people {
                    if !all_people.contains(&person.id)  {
                        // Only a person the library has: an id is never a name.
                        let r = tx.execute("INSERT OR REPLACE INTO media_people_mapping (media_ref, people_ref, confidence) SELECT ?, id, ? FROM people WHERE id = ?", params![id, person.conf, person.id]);
                        if let Err(error) = r {
                            log_info(LogServiceType::Source, format!("unable to add person {:?}: {:?}", person, error));
                        }
                    }
                }
            }
            if let Some(remove_people) = update.remove_people {
                for person in remove_people {
                    tx.execute("DELETE FROM media_people_mapping WHERE media_ref = ? and people_ref = ?", params![id, person])?;
                }
            }


            let all_series: Vec<FileEpisode> = existing.relations.as_ref().and_then(|r| r.series.as_ref()).cloned().unwrap_or_default();
            if let Some(add_serie) = update.add_series {
                for file_episode in add_serie {
                    if !all_series.contains(&file_episode) {
                        let mut current_episode = file_episode.episode.clone();
                        loop {
                            let r = tx.execute("INSERT INTO media_serie_mapping (media_ref, serie_ref, season, episode) VALUES (? ,? , ?, ?) ", params![id, file_episode.id, file_episode.season, current_episode]);
                            if let Err(error) = r {
                                log_info(LogServiceType::Source, format!("unable to add serie {:?}: {:?}", file_episode, error));
                            }
                            if let (Some(current), Some(to)) = (current_episode, file_episode.episode_to) {
                                if current < to {
                                    current_episode = Some(current + 1);
                                } else {
                                    break;
                                }
                            } else {
                                break;
                            }
                        }
                    }
                }
            }
            if let Some(remove_series) = update.remove_series {
                for file_serie in remove_series {
                    if let Some(season) = file_serie.season {
                        if let Some(episode) = file_serie.episode {
                            tx.execute("DELETE FROM media_serie_mapping WHERE media_ref = ? and serie_ref = ? and season = ? and episode = ?", params![id, file_serie.id, season, episode])?;
                        } else {
                            tx.execute("DELETE FROM media_serie_mapping WHERE media_ref = ? and serie_ref = ? and season = ?", params![id, file_serie.id, season])?;
                        }
                    } else if let Some(episode) = file_serie.episode {
                        tx.execute("DELETE FROM media_serie_mapping WHERE media_ref = ? and serie_ref = ? and episode = ?", params![id, file_serie.id, episode])?;
                    } else {
                        tx.execute("DELETE FROM media_serie_mapping WHERE media_ref = ? and serie_ref = ?", params![id, file_serie.id])?;
                    }

                }
            }

            tx.commit()?;
            Ok(true)
        }).await?;

        if written { Ok(()) } else { Err(changed) }
    }

    /// Gives a media another file with its record, and forgets all that was known of the
    /// former one, but its dates, type, dimensions, duration and relations: see
    /// `MediaFileReplacement`. Answers the former file, or nothing when the media changed
    /// since `file.modified`, which is then left as it is.
    pub async fn replace_media_file(
        &self,
        media_id: String,
        file: ReplacedFile,
    ) -> Result<Option<Option<String>>> {
        let former = self
            .connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                let former: Option<Option<String>> = tx
                    .query_row(
                        "SELECT source FROM medias WHERE id = ? AND ifnull(modified, 0) = ?",
                        params![media_id, file.modified],
                        |row| row.get(0),
                    )
                    .optional()?;
                if former.is_some() {
                    tx.execute(
                        "UPDATE medias SET source = ?, size = ?, name = ?, mimetype = ?, md5 = ?,
                            originalhash = ?, record = ?, recordv = ifnull(recordv, 0) + 1,
                            iv = NULL, thumbsize = NULL, description = NULL, params = NULL,
                            thumb = NULL, phash = NULL, thumbhash = NULL, focal = NULL,
                            iso = NULL, colorSpace = NULL, icc = NULL, mp = NULL, sspeed = NULL,
                            fnumber = NULL, orientation = NULL, acodecs = NULL, achan = NULL,
                            vcodecs = NULL, fps = NULL, bitrate = NULL, long = NULL, lat = NULL,
                            model = NULL, pages = NULL, origin = NULL, lang = NULL,
                            originalid = NULL
                        WHERE id = ?",
                        params![
                            file.source,
                            file.size,
                            file.name,
                            file.mimetype,
                            file.md5,
                            file.original_hash,
                            file.record,
                            media_id
                        ],
                    )?;
                }
                tx.commit()?;
                Ok(former)
            })
            .await?;
        Ok(former)
    }

    pub async fn add_media(&self, insert: MediaForInsert) -> Result<()> {
        self.connection.call( move |conn| {
            conn.execute("INSERT INTO medias (
            id, source, name, description, type, mimetype, size, md5, params, width,
            height, phash, thumbhash, focal, iso, colorSpace, icc, mp, sspeed, fnumber, orientation, duration, acodecs,
            achan, vcodecs, fps, bitrate, long, lat, model, pages, progress, thumb,
            thumbv, thumbsize, iv, origin, movie, book, lang, uploader, uploadkey, originalhash, originalid,
            record, recordv
            )
            VALUES (?, ?, ? ,?, ?, ?, ?, ?, ?, ?,
                ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?,
                ?, ?)", params![
                insert.id,
                insert.media.source,
                insert.media.name,
                insert.media.description,
                insert.media.kind,
                insert.media.mimetype,
                insert.media.size,
                insert.media.md5,
                insert.media.params,
                insert.media.width,

                insert.media.height,
                insert.media.phash,
                insert.media.thumbhash,
                insert.media.focal,
                insert.media.iso,
                insert.media.color_space,
                insert.media.icc,
                insert.media.mp,
                insert.media.sspeed,
                insert.media.f_number,
                insert.media.orientation,
                insert.media.duration,
                to_pipe_separated_optional(insert.media.acodecs),

                to_pipe_separated_optional(insert.media.achan),
                to_pipe_separated_optional(insert.media.vcodecs),
                insert.media.fps,
                insert.media.bitrate,
                insert.media.long,
                insert.media.lat,
                insert.media.model,
                insert.media.pages,
                insert.media.progress,
                insert.media.thumb,

                insert.media.thumbv,
                insert.media.thumbsize,
                insert.media.iv,
                insert.media.origin,
                insert.media.movie,
                insert.media.book,
                insert.media.lang,
                insert.media.uploader,
                insert.media.uploadkey,

                insert.media.original_hash,
                insert.media.original_id,

                insert.media.record,
                insert.media.record.as_ref().map(|_| 1)
            ])?;

            Ok(())
        }).await?;
        Ok(())
    }

    /// Writes a model's scores on a media (`ADD_MEDIA_TAG` with the model's id prefix),
    /// in one transaction, next to the scores it gave before.
    pub async fn add_media_model_tags(
        &self,
        media_id: String,
        model: String,
        tags: Vec<(String, u16)>,
    ) -> Result<usize> {
        let (_, written) = self
            .write_media_model_tags(media_id, model, tags, false)
            .await?;
        Ok(written)
    }

    /// A model tagging a media: the scores it gave it before are taken off and its new
    /// scores written (`ADD_MEDIA_TAG` with the model's id prefix), in one transaction, so
    /// a media tagged again keeps only what the model gives now. A media or tag deleted
    /// meanwhile gets nothing. Returns the mappings removed and written.
    pub async fn replace_media_model_tags(
        &self,
        media_id: String,
        model: String,
        tags: Vec<(String, u16)>,
    ) -> Result<(usize, usize)> {
        self.write_media_model_tags(media_id, model, tags, true)
            .await
    }

    async fn write_media_model_tags(
        &self,
        media_id: String,
        model: String,
        tags: Vec<(String, u16)>,
        replace: bool,
    ) -> Result<(usize, usize)> {
        let written = self
            .connection
            .call(move |conn| {
                let tx = conn.transaction()?;
                let removed = if replace {
                    tx.execute(
                        "DELETE FROM media_tag_mapping WHERE media_ref = ?1 AND model = ?2",
                        params![media_id, model],
                    )?
                } else {
                    0
                };
                let mut written = 0;
                {
                    let mut add = tx.prepare(ADD_MEDIA_TAG)?;
                    for (tag, confidence) in &tags {
                        written += add.execute(params![media_id, tag, confidence, model])?;
                    }
                }
                tx.commit()?;
                Ok((removed, written))
            })
            .await?;
        Ok(written)
    }

    pub async fn copy_media_relations(&self, source_id: String, target_id: String) -> Result<()> {
        self.connection
            .call(move |conn| {
                conn.execute(
                    "INSERT OR IGNORE INTO media_tag_mapping (media_ref, tag_ref, confidence, model)
                 SELECT ?, tag_ref, confidence, model FROM media_tag_mapping WHERE media_ref = ?",
                    params![target_id, source_id],
                )?;
                conn.execute(
                    "INSERT OR IGNORE INTO media_people_mapping (media_ref, people_ref, confidence)
                 SELECT ?, people_ref, confidence FROM media_people_mapping WHERE media_ref = ?",
                    params![target_id, source_id],
                )?;
                conn.execute(
                "INSERT OR IGNORE INTO media_serie_mapping (media_ref, serie_ref, season, episode)
                 SELECT ?, serie_ref, season, episode FROM media_serie_mapping WHERE media_ref = ?",
                params![target_id, source_id],
            )?;
                conn.execute(
                    "UPDATE medias SET
                    movie = COALESCE((SELECT movie FROM medias WHERE id = ?1), movie),
                    book = COALESCE((SELECT book FROM medias WHERE id = ?1), book)
                 WHERE id = ?2",
                    params![source_id, target_id],
                )?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    pub async fn remove_media(&self, media_id: String) -> Result<()> {
        self.connection
            .call(move |conn| {
                conn.execute(
                    "DELETE FROM ratings WHERE type = 'media' AND ref = ?",
                    params![media_id],
                )?;
                conn.execute(
                    "DELETE FROM media_tag_mapping WHERE media_ref = ?",
                    params![media_id],
                )?;
                conn.execute(
                    "DELETE FROM media_serie_mapping WHERE media_ref = ?",
                    params![media_id],
                )?;
                conn.execute(
                    "DELETE FROM media_people_mapping WHERE media_ref = ?",
                    params![media_id],
                )?;
                conn.execute("DELETE FROM shares WHERE media_ref = ?", params![media_id])?;
                conn.execute(
                    "DELETE FROM unassigned_faces WHERE media_ref = ?",
                    params![media_id],
                )?;
                conn.execute(
                    "DELETE FROM people_faces WHERE media_ref = ?",
                    params![media_id],
                )?;
                conn.execute("DELETE FROM medias WHERE id = ?", params![media_id])?;

                Ok(())
            })
            .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{SqliteLibraryStore, media_backup_query};
    use crate::domain::media::MediaForAddExt;
    use crate::domain::media::{FileType, MediaForAdd};
    use crate::model::{
        medias::{MediaQuery, RsSort},
        store::sql::SqlOrder,
    };

    #[test]
    fn default_backup_inventory_skips_relation_subqueries() {
        let query = media_backup_query(&MediaQuery::default());
        assert!(!query.contains("FROM ratings"));
        assert!(!query.contains("media_people_mapping"));
        assert!(!query.contains("media_serie_mapping"));

        let filtered = media_backup_query(&MediaQuery {
            min_rating: Some(3.0),
            people: vec!["person".to_string()],
            series: vec!["series".to_string()],
            sort: RsSort::Rating,
            ..Default::default()
        });
        assert!(filtered.contains("FROM ratings"));
        assert!(filtered.contains("media_people_mapping"));
        assert!(filtered.contains("media_serie_mapping"));
    }

    #[tokio::test]
    async fn backup_query_handles_migrated_ratings_and_missing_hash() {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        store
            .add_media(
                MediaForAdd {
                    name: "backup.jpg".to_string(),
                    size: Some(123),
                    md5: Some("source-hash".to_string()),
                    ..Default::default()
                }
                .into_insert_with_id("backup-media".to_string()),
            )
            .await
            .unwrap();

        let backups = store
            .get_all_medias_to_backup(MediaQuery::default())
            .await
            .unwrap();
        assert_eq!(backups.len(), 1);
        assert_eq!(backups[0].id, "backup-media");
        assert_eq!(backups[0].name, "backup.jpg");
        assert_eq!(backups[0].size, Some(123));
        assert_eq!(backups[0].source_hash.as_deref(), Some("source-hash"));
    }

    #[tokio::test]
    async fn the_medias_of_a_person_are_found_by_origin() {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        let origin = |id: &str, file: &str| rs_plugin_common_interfaces::url::RsLink {
            platform: "link".to_string(),
            id: id.to_string(),
            file: Some(file.to_string()),
            ..Default::default()
        };
        for (media, origin) in [
            ("m1", Some(origin("https://site.example/a", "1.jpg"))),
            ("m2", Some(origin("https://site.example/a", "2.jpg"))),
            ("m3", Some(origin("https://site.example/b", "1.jpg"))),
            ("m4", None),
        ] {
            let add = MediaForAdd {
                name: "photo.jpg".to_string(),
                kind: if media == "m2" {
                    FileType::Album
                } else {
                    FileType::Photo
                },
                pages: Some(3),
                origin,
                ..Default::default()
            };
            store
                .add_media(add.into_insert_with_id(media.to_string()))
                .await
                .unwrap();
        }
        let person = crate::model::people::PersonForInsert {
            id: "alice".to_string(),
            person: crate::domain::people::PersonForAdd {
                name: "Alice O'Neill".to_string(),
                ..Default::default()
            },
        };
        store.add_person(person).await.unwrap();
        // By their name, quote included.
        for media in ["m1", "m2", "m3", "m4"] {
            let update = crate::domain::media::MediaForUpdate {
                people_lookup: Some(vec!["Alice O'Neill".to_string()]),
                ..Default::default()
            };
            store.update_media(media, update, None).await.unwrap();
        }
        let ids = ["https://site.example/a", "it's \"none\""].map(String::from);
        let mut found = store
            .get_media_origins("alice", ids.to_vec())
            .await
            .unwrap();
        found.sort_by_key(|(origin, _)| origin.file.clone());
        let expected = [("1.jpg", None), ("2.jpg", Some(3))]
            .map(|(file, held)| (origin("https://site.example/a", file), held));
        assert_eq!(found, expected);
        for (person, ids) in [("alice", vec![]), ("bob", ids.to_vec())] {
            let found = store.get_media_origins(person, ids).await.unwrap();
            assert!(found.is_empty());
        }
    }

    #[tokio::test]
    async fn media_book_column_and_filter_roundtrip() {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        let media_id = "media-book-link-test".to_string();

        store
            .add_media(
                MediaForAdd {
                    name: "chapter.cbz".to_string(),
                    kind: FileType::Archive,
                    mimetype: "application/vnd.comicbook+zip".to_string(),
                    book: Some("book-42".to_string()),
                    ..Default::default()
                }
                .into_insert_with_id(media_id.clone()),
            )
            .await
            .unwrap();

        let media = store.get_media(&media_id, None).await.unwrap().unwrap();
        assert_eq!(
            media
                .relations
                .as_ref()
                .and_then(|r| r.books.as_ref())
                .and_then(|b| b.first())
                .map(|s| s.as_str()),
            Some("book-42")
        );

        let by_book = store
            .get_medias(
                MediaQuery {
                    book: Some("book-42".to_string()),
                    sort: crate::model::medias::RsSort::Added,
                    order: SqlOrder::ASC,
                    ..Default::default()
                },
                crate::domain::library::LibraryLimits::default(),
            )
            .await
            .unwrap();
        assert_eq!(by_book.len(), 1);
        assert_eq!(by_book[0].item.id, media_id);
    }

    #[tokio::test]
    async fn an_update_removes_the_media_s_movie_or_book() {
        use crate::domain::media::MediaForUpdate;

        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        let id = "media-remove-links".to_string();
        store
            .add_media(
                MediaForAdd {
                    name: "film.mkv".to_string(),
                    movie: Some("film-1".to_string()),
                    book: Some("book-1".to_string()),
                    ..Default::default()
                }
                .into_insert_with_id(id.clone()),
            )
            .await
            .unwrap();
        async fn links(store: &SqliteLibraryStore, id: &str) -> (Option<String>, Option<String>) {
            let media = store.get_media(id, None).await.unwrap().unwrap();
            let relations = media.relations.unwrap_or_default();
            let first = |ids: Option<Vec<String>>| ids.and_then(|ids| ids.into_iter().next());
            (first(relations.movies), first(relations.books))
        }
        let update = |update: MediaForUpdate| store.update_media(&id, update, None);

        // Another movie or book than the media's: nothing changes.
        update(MediaForUpdate {
            remove_movie: Some("film-2".to_string()),
            remove_book: Some("book-2".to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
        let both = (Some("film-1".into()), Some("book-1".into()));
        assert_eq!(links(&store, &id).await, both);

        // A new book wins over the removal.
        update(MediaForUpdate {
            remove_movie: Some("film-1".to_string()),
            book: Some("book-3".to_string()),
            remove_book: Some("book-1".to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(links(&store, &id).await, (None, Some("book-3".into())));

        update(MediaForUpdate {
            remove_book: Some("book-3".to_string()),
            ..Default::default()
        })
        .await
        .unwrap();
        assert_eq!(links(&store, &id).await, (None, None));
    }

    #[tokio::test]
    async fn an_update_tags_people_the_library_has_and_those_of_its_account() {
        use crate::{
            domain::{
                media::{MediaForUpdate, MediaItemReference},
                people::PersonForAdd,
            },
            model::people::PersonForInsert,
        };
        use rs_plugin_common_interfaces::url::{RsLink, RsLinkType};

        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        let person = PersonForAdd {
            name: "Alice A.".into(),
            ..Default::default()
        };
        let id = "p1".to_string();
        store
            .add_person(PersonForInsert { id, person })
            .await
            .unwrap();
        let id = "media-account".to_string();
        let media = MediaForAdd {
            name: "post.mp4".to_string(),
            ..Default::default()
        };
        store
            .add_media(media.into_insert_with_id(id.clone()))
            .await
            .unwrap();

        let reference = |id: &str| MediaItemReference {
            id: id.into(),
            conf: Some(100),
            model: None,
        };
        let update = MediaForUpdate {
            // A name given as a person id: no person of the library.
            add_people: Some(vec![reference("Alice A.")]),
            origin: Some(RsLink {
                platform: "site".into(),
                kind: Some(RsLinkType::Post),
                id: "1".into(),
                user: Some("alice".into()),
                user_name: Some("Alice A.".into()),
                ..Default::default()
            }),
            ..Default::default()
        };
        store.update_media(&id, update, None).await.unwrap();
        let media = store.get_media(&id, None).await.unwrap().unwrap();
        let people = media.relations.and_then(|r| r.people).unwrap_or_default();
        let people: Vec<&str> = people.iter().map(|p| p.id.as_str()).collect();
        assert_eq!(people, ["p1"]);
    }

    #[tokio::test]
    async fn media_ids_follow_the_listing() {
        use crate::{domain::library::LibraryLimits, model::tags::TagForInsert};

        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        for (id, name, description, kind) in [
            ("m1", "beach.jpg", None, FileType::Photo),
            (
                "m2",
                "IMG_0002.jpg",
                Some("a day at the beach"),
                FileType::Photo,
            ),
            ("m3", "IMG_0003.mp4", None, FileType::Video),
            ("m4", "notes.zip", None, FileType::Archive),
        ] {
            store
                .add_media(
                    MediaForAdd {
                        name: name.to_string(),
                        description: description.map(str::to_string),
                        kind,
                        ..Default::default()
                    }
                    .into_insert_with_id(id.to_string()),
                )
                .await
                .unwrap();
        }
        store
            .add_tag(TagForInsert {
                id: "holidays".to_string(),
                name: "holidays".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        store
            .connection
            .call(|conn| {
                conn.execute(
                    "INSERT INTO media_tag_mapping (media_ref, tag_ref)
                     VALUES ('m2', 'holidays'), ('m3', 'holidays')",
                    [],
                )?;
                conn.execute(
                    "INSERT INTO media_people_mapping (media_ref, people_ref) VALUES ('m3', 'alice')",
                    [],
                )?;
                Ok(())
            })
            .await
            .unwrap();

        let text = |text: &str| MediaQuery {
            text: Some(text.to_string()),
            ..Default::default()
        };
        // Filters and orders that need a computed column are in: people, rating.
        let queries = [
            (MediaQuery::default(), 4),
            (text("beach"), 2),
            (
                MediaQuery {
                    types: vec![FileType::Photo],
                    sort: RsSort::Name,
                    order: SqlOrder::ASC,
                    ..Default::default()
                },
                2,
            ),
            (
                MediaQuery {
                    tags: vec!["holidays".to_string()],
                    ..Default::default()
                },
                2,
            ),
            (
                MediaQuery {
                    people: vec!["alice".to_string()],
                    ..Default::default()
                },
                1,
            ),
            (
                MediaQuery {
                    sort: RsSort::Rating,
                    ..Default::default()
                },
                4,
            ),
            (
                MediaQuery {
                    tags: vec!["holidays".to_string()],
                    ..text("beach")
                },
                1,
            ),
        ];
        for (query, expected) in queries {
            let listed: Vec<String> = store
                .get_medias(query.clone(), LibraryLimits::default())
                .await
                .unwrap()
                .into_iter()
                .map(|media| media.item.id)
                .collect();
            let ids = store
                .get_media_ids(query.clone(), LibraryLimits::default())
                .await
                .unwrap();
            assert_eq!(ids, listed, "{:?}", query);
            assert_eq!(ids.len(), expected, "{:?}", query);
        }

        // The page limit of the query is left out, the limits of the user are not.
        let unpaged = MediaQuery {
            limit: Some(1),
            ..Default::default()
        };
        assert_eq!(
            store
                .get_media_ids(unpaged, LibraryLimits::default())
                .await
                .unwrap()
                .len(),
            4
        );
        let delayed = LibraryLimits {
            delay: Some(60),
            ..Default::default()
        };
        assert!(
            store
                .get_media_ids(MediaQuery::default(), delayed)
                .await
                .unwrap()
                .is_empty()
        );
    }

    async fn add_with_source(
        store: &SqliteLibraryStore,
        id: &str,
        source: &str,
    ) -> super::Result<()> {
        let media = MediaForAdd {
            name: format!("{id}.jpg"),
            source: Some(source.to_string()),
            ..Default::default()
        };
        store.add_media(media.into_insert_with_id(id.into())).await
    }

    #[tokio::test]
    async fn a_file_is_one_medias() {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        add_with_source(&store, "first", "2026/photo.jpg")
            .await
            .unwrap();
        assert!(
            add_with_source(&store, "second", "2026/photo.jpg")
                .await
                .is_err()
        );
        // Medias without a file, and the links of a virtual library.
        for source in ["", "https://site.example/video|a.mp4", "magnet:?xt=a"] {
            for id in ["a", "b"] {
                add_with_source(&store, &format!("{id}{source}"), source)
                    .await
                    .unwrap();
            }
        }
    }

    /// The medias that had the same file before the database refused it.
    #[tokio::test]
    async fn medias_with_the_same_file_become_one() {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        (store.connection)
            .call(|conn| Ok(conn.execute_batch("DROP INDEX idx_medias_one_per_file;")?))
            .await
            .unwrap();
        for (id, source) in [
            ("kept", "photo.jpg"),
            ("extra", "photo.jpg"),
            ("third", "photo.jpg"),
            ("alone", "other.jpg"),
            ("link1", "https://site.example/a"),
            ("link2", "https://site.example/a"),
        ] {
            add_with_source(&store, id, source).await.unwrap();
        }
        (store.connection)
            .call(|conn| {
                Ok(conn.execute_batch(
                    "UPDATE medias SET added = 1, created = 50 WHERE id = 'kept';
                     UPDATE medias SET added = 2, created = 20, movie = 'film' WHERE id = 'extra';
                     UPDATE medias SET added = 3, created = 30, face_processed = 1 WHERE id = 'third';
                     INSERT INTO media_tag_mapping (media_ref, tag_ref, confidence, model) VALUES
                        ('kept', 'both', 40, 'm'), ('extra', 'both', 100, NULL),
                        ('kept', 'mine', 100, NULL), ('extra', 'mine', 30, 'm'),
                        ('third', 'new', 60, 'm');
                     INSERT INTO people (id, name) VALUES ('ana', 'Ana');
                     INSERT INTO people_faces (id, people_ref, embedding, media_ref)
                        VALUES ('face', 'ana', x'00', 'third');
                     INSERT INTO media_people_mapping (media_ref, people_ref, people_face_ref)
                        VALUES ('third', 'ana', 'face');
                     INSERT INTO media_serie_mapping (media_ref, serie_ref, season, episode) VALUES
                        ('kept', 's', 1, NULL), ('extra', 's', 1, NULL), ('extra', 's', 1, 2);
                     INSERT INTO ratings (type, ref, user_ref, rating) VALUES
                        ('media', 'kept', 'u', 1), ('media', 'extra', 'u', 4), ('media', 'extra', 'v', 3),
                        ('media', 'third', 'u', 5);
                     INSERT INTO media_progress (media_ref, user_ref, progress) VALUES
                        ('kept', 'u', 7), ('extra', 'u', 8), ('third', 'u', 9);
                     DROP TRIGGER updated_ratings; DROP TRIGGER updated_media_progress;
                     UPDATE ratings SET modified = CASE ref
                        WHEN 'kept' THEN 10 WHEN 'extra' THEN 20 ELSE 30 END;
                     UPDATE media_progress SET modified = CASE media_ref
                        WHEN 'kept' THEN 30 WHEN 'extra' THEN 10 ELSE 20 END;
                     PRAGMA user_version = 78;",
                )?)
            })
            .await
            .unwrap();
        store.migrate().await.unwrap();

        let rows = |sql: &'static str| {
            let connection = store.connection.clone();
            async move {
                connection
                    .call(move |conn| {
                        let mut query = conn.prepare(sql)?;
                        let rows = query.query_map([], |row| row.get::<_, String>(0))?;
                        Ok(rows.collect::<rusqlite::Result<Vec<_>>>()?.join(" "))
                    })
                    .await
                    .unwrap()
            }
        };
        assert_eq!(
            rows("SELECT id FROM medias ORDER BY id").await,
            "alone kept link1 link2"
        );
        assert_eq!(
            rows("SELECT movie || created || face_processed FROM medias WHERE id = 'kept'").await,
            "film201"
        );
        assert_eq!(
            rows(
                "SELECT media_ref || ':' || tag_ref || confidence || coalesce(model, '')
                 FROM media_tag_mapping ORDER BY tag_ref"
            )
            .await,
            "kept:both100 kept:mine100 kept:new60m"
        );
        assert_eq!(
            rows("SELECT media_ref || people_face_ref FROM media_people_mapping").await,
            "keptface"
        );
        assert_eq!(rows("SELECT media_ref FROM people_faces").await, "kept");
        assert_eq!(
            rows(
                "SELECT media_ref || season || coalesce(episode, '') FROM media_serie_mapping
                 ORDER BY episode"
            )
            .await,
            "kept1 kept12"
        );
        assert_eq!(
            rows(
                "SELECT ref || user_ref || CAST(rating AS INTEGER) FROM ratings ORDER BY user_ref"
            )
            .await,
            "keptu5 keptv3"
        );
        assert_eq!(
            rows("SELECT media_ref || progress FROM media_progress").await,
            "kept7"
        );
        assert_eq!(
            rows("SELECT id FROM deleted WHERE type = 'media' ORDER BY id").await,
            "extra third"
        );
        assert!(add_with_source(&store, "again", "photo.jpg").await.is_err());
    }

    #[tokio::test]
    async fn a_score_names_its_model_and_a_persons_choice_wins() {
        use crate::domain::media::{MediaForUpdate, MediaItemReference};
        use crate::model::tags::TagForInsert;

        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        let id = "tagged".to_string();
        store
            .add_media(
                MediaForAdd {
                    name: "cat.jpg".to_string(),
                    ..Default::default()
                }
                .into_insert_with_id(id.clone()),
            )
            .await
            .unwrap();
        store
            .add_tag(TagForInsert {
                id: "cat".to_string(),
                name: "cat".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        let by_model = |model: &str, conf: u16| {
            store.add_media_model_tags(id.clone(), model.to_string(), vec![("cat".into(), conf)])
        };
        let by_person = |conf: Option<u16>, model: Option<&str>| {
            store.update_media(
                &id,
                MediaForUpdate {
                    add_tags: Some(vec![MediaItemReference {
                        id: "cat".to_string(),
                        conf,
                        // A client's write never names a model.
                        model: model.map(str::to_string),
                    }]),
                    ..Default::default()
                },
                None,
            )
        };
        async fn row(store: &SqliteLibraryStore) -> Option<(Option<u16>, Option<String>)> {
            use rusqlite::OptionalExtension;
            store
                .connection
                .call(|conn| {
                    Ok(conn
                        .query_row(
                            "SELECT confidence, model FROM media_tag_mapping
                             WHERE media_ref = 'tagged' AND tag_ref = 'cat'",
                            [],
                            |row| Ok((row.get(0)?, row.get(1)?)),
                        )
                        .optional()?)
                })
                .await
                .unwrap()
        }
        async fn read(store: &SqliteLibraryStore) -> MediaItemReference {
            let media = store.get_media("tagged", None).await.unwrap().unwrap();
            media.relations.unwrap().tags.unwrap().remove(0)
        }

        by_model("wd-v3", 60).await.unwrap();
        assert_eq!(row(&store).await, Some((Some(60), Some("wd-v3".into()))));
        // Between two models, the higher score stays, with its model.
        by_model("ram-plus", 40).await.unwrap();
        assert_eq!(row(&store).await, Some((Some(60), Some("wd-v3".into()))));
        by_model("ram-plus", 100).await.unwrap();
        assert_eq!(
            row(&store).await,
            Some((Some(100), Some("ram-plus".into())))
        );
        // Read back with its model, 100 included.
        let tag = read(&store).await;
        assert_eq!(
            (tag.conf, tag.model.as_deref()),
            (Some(100), Some("ram-plus"))
        );
        // A person's add replaces a model's score, whatever model the client sent.
        by_person(None, Some("ram-plus")).await.unwrap();
        assert_eq!(row(&store).await, Some((None, None)));
        let tag = read(&store).await;
        assert_eq!((tag.conf, tag.model), (None, None));
        // And no model's score replaces a person's choice or an import's.
        by_model("wd-v3", 99).await.unwrap();
        assert_eq!(row(&store).await, Some((None, None)));
        store
            .connection
            .call(|conn| Ok(conn.execute("DELETE FROM media_tag_mapping", [])?))
            .await
            .unwrap();
        by_person(Some(100), None).await.unwrap();
        by_model("wd-v3", 100).await.unwrap();
        assert_eq!(row(&store).await, Some((Some(100), None)));
        assert_eq!(read(&store).await.conf, None);
    }

    #[tokio::test]
    async fn a_scored_tag_keeps_its_higher_confidence() {
        use crate::domain::media::{MediaForUpdate, MediaItemReference};
        use crate::model::tags::TagForInsert;

        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        let id = "tagged".to_string();
        store
            .add_media(
                MediaForAdd {
                    name: "cat.jpg".to_string(),
                    ..Default::default()
                }
                .into_insert_with_id(id.clone()),
            )
            .await
            .unwrap();
        store
            .add_tag(TagForInsert {
                id: "cat".to_string(),
                name: "cat".to_string(),
                ..Default::default()
            })
            .await
            .unwrap();
        let add = |conf: Option<u16>| {
            store.update_media(
                &id,
                MediaForUpdate {
                    add_tags: Some(vec![MediaItemReference {
                        id: "cat".to_string(),
                        conf,
                        model: None,
                    }]),
                    ..Default::default()
                },
                None,
            )
        };
        async fn confidence(store: &SqliteLibraryStore) -> Option<u16> {
            store
                .connection
                .call(|conn| {
                    Ok(conn.query_row(
                        "SELECT confidence FROM media_tag_mapping WHERE media_ref = 'tagged' AND tag_ref = 'cat'",
                        [],
                        |row| row.get::<_, Option<u16>>(0),
                    )?)
                })
                .await
                .unwrap()
        }

        add(Some(80)).await.unwrap();
        assert_eq!(confidence(&store).await, Some(80));
        // A second model, or another frame, scores it lower: the higher stays.
        add(Some(40)).await.unwrap();
        assert_eq!(confidence(&store).await, Some(80));
        add(Some(95)).await.unwrap();
        assert_eq!(confidence(&store).await, Some(95));
        // A person's choice is written as given, and no score replaces it.
        add(None).await.unwrap();
        assert_eq!(confidence(&store).await, None);
        add(Some(99)).await.unwrap();
        assert_eq!(confidence(&store).await, None);
        add(Some(100)).await.unwrap();
        assert_eq!(confidence(&store).await, None);

        // The same tag twice in one update: the person's choice (none or 1) still wins.
        for manual in [None, Some(1)] {
            store
                .connection
                .call(|conn| {
                    Ok(conn.execute(
                        "DELETE FROM media_tag_mapping WHERE media_ref = 'tagged'",
                        [],
                    )?)
                })
                .await
                .unwrap();
            store
                .update_media(
                    &id,
                    MediaForUpdate {
                        add_tags: Some(vec![
                            MediaItemReference {
                                id: "cat".to_string(),
                                conf: manual,
                                model: None,
                            },
                            MediaItemReference {
                                id: "cat".to_string(),
                                conf: Some(80),
                                model: None,
                            },
                        ]),
                        ..Default::default()
                    },
                    None,
                )
                .await
                .unwrap();
            assert_eq!(confidence(&store).await, manual);
        }
    }

    #[tokio::test]
    async fn a_model_id_holding_commas_and_spaces_reads_back_as_written() {
        use crate::model::tags::TagForInsert;

        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        store
            .add_media(
                MediaForAdd {
                    name: "cat.jpg".to_string(),
                    ..Default::default()
                }
                .into_insert_with_id("m".to_string()),
            )
            .await
            .unwrap();
        for id in ["cat", "dog"] {
            store
                .add_tag(TagForInsert {
                    id: id.to_string(),
                    name: id.to_string(),
                    ..Default::default()
                })
                .await
                .unwrap();
        }
        // A model installed by hand is named after its file: anything goes.
        let model = " my, model|v2 ";
        store
            .add_media_model_tags(
                "m".into(),
                model.into(),
                vec![("cat".into(), 60), ("dog".into(), 70)],
            )
            .await
            .unwrap();
        let media = store.get_media("m", None).await.unwrap().unwrap();
        let mut tags: Vec<(String, Option<u16>, Option<String>)> = media
            .relations
            .unwrap()
            .tags
            .unwrap()
            .into_iter()
            .map(|tag| (tag.id, tag.conf, tag.model))
            .collect();
        tags.sort();
        assert_eq!(
            tags,
            [("cat", 60), ("dog", 70)].map(|(id, conf)| (
                id.to_string(),
                Some(conf),
                Some(model.to_string())
            ))
        );
    }

    async fn store_with_positions() -> SqliteLibraryStore {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        for (id, kind, position, created) in [
            ("paris-1", FileType::Photo, Some((48.85, 2.35)), 1_000),
            ("paris-2", FileType::Photo, Some((48.86, 2.34)), 2_000),
            ("new-york", FileType::Video, Some((40.7, -74.0)), 3_000),
            ("fiji", FileType::Photo, Some((-17.7, 178.0)), 4_000),
            ("samoa", FileType::Photo, Some((-14.3, -170.7)), 5_000),
            ("nowhere", FileType::Photo, None, 6_000),
        ] {
            store
                .add_media(
                    MediaForAdd {
                        name: format!("{id}.jpg"),
                        kind,
                        lat: position.map(|(lat, _)| lat),
                        long: position.map(|(_, long)| long),
                        ..Default::default()
                    }
                    .into_insert_with_id(id.to_string()),
                )
                .await
                .unwrap();
            store
                .connection
                .call(move |conn| {
                    conn.execute(
                        "UPDATE medias SET created = ? WHERE id = ?",
                        rusqlite::params![created, id],
                    )?;
                    Ok(())
                })
                .await
                .unwrap();
        }
        store
    }

    #[tokio::test]
    async fn map_cells_group_the_medias_with_a_position() {
        let store = store_with_positions().await;
        let cells = store
            .get_medias_geo(MediaQuery::default(), 1.0, Default::default())
            .await
            .unwrap();
        assert_eq!(cells.len(), 4, "{cells:?}");
        // The most crowded cell first, its cover the most recent media.
        assert_eq!(cells[0].count, 2);
        assert_eq!(cells[0].media, "paris-2");
        assert!((cells[0].lat - 48.855).abs() < 1e-9);
        assert!((cells[0].long - 2.345).abs() < 1e-9);
        assert_eq!(cells.iter().map(|c| c.count).sum::<u64>(), 5);

        // The largest cell, 180 degrees: the western and the eastern halves.
        let cells = store
            .get_medias_geo(MediaQuery::default(), 180.0, Default::default())
            .await
            .unwrap();
        let counts: Vec<u64> = cells.iter().map(|c| c.count).collect();
        assert_eq!(counts, [3, 2], "{cells:?}");
    }

    #[tokio::test]
    async fn the_edges_of_the_world_go_to_its_last_cells() {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        for (id, lat, long) in [
            ("north-east", 90.0, 180.0),
            ("near-north-east", 89.5, 179.5),
            ("south-west", -90.0, -180.0),
            ("past-south-west", -90.5, -180.5),
        ] {
            store
                .add_media(
                    MediaForAdd {
                        name: format!("{id}.jpg"),
                        kind: FileType::Photo,
                        lat: Some(lat),
                        long: Some(long),
                        ..Default::default()
                    }
                    .into_insert_with_id(id.to_string()),
                )
                .await
                .unwrap();
        }
        let cells = store
            .get_medias_geo(MediaQuery::default(), 1.0, Default::default())
            .await
            .unwrap();
        let counts: Vec<u64> = cells.iter().map(|c| c.count).collect();
        assert_eq!(counts, [2, 2], "{cells:?}");
    }

    #[tokio::test]
    async fn map_cells_leave_out_the_page_and_order_of_the_listing() {
        let store = store_with_positions().await;
        let cells = store
            .get_medias_geo(
                MediaQuery {
                    page_key: Some("1".to_owned()),
                    limit: Some(1),
                    sort: RsSort::Rating,
                    ..Default::default()
                },
                1.0,
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(cells.len(), 4, "{cells:?}");
    }

    /// Page after page, each media once: also those without a duration, the shortest.
    #[tokio::test]
    async fn medias_are_paged_by_duration() {
        let connection = tokio_rusqlite::Connection::open_in_memory().await.unwrap();
        let store = SqliteLibraryStore::new(connection).await.unwrap();
        for (id, duration) in [
            ("a", None),
            ("b", Some(90)),
            ("c", Some(5)),
            ("d", None),
            ("e", Some(90)),
        ] {
            let media = MediaForAdd {
                name: id.to_owned(),
                kind: FileType::Video,
                duration,
                ..Default::default()
            };
            let media = media.into_insert_with_id(id.to_owned());
            store.add_media(media).await.unwrap();
        }
        for (order, expected) in [
            (SqlOrder::DESC, ["e", "b", "c", "d", "a"]),
            (SqlOrder::ASC, ["a", "d", "c", "b", "e"]),
        ] {
            let mut page_key = None;
            let mut ids = Vec::new();
            loop {
                let query = MediaQuery {
                    sort: RsSort::Duration,
                    order: order.clone(),
                    limit: Some(1),
                    page_key: page_key.take(),
                    ..Default::default()
                };
                let page = store.get_medias(query, Default::default()).await.unwrap();
                let Some(media) = page.into_iter().next() else {
                    break;
                };
                let media = media.item;
                page_key = Some(format!("{}|{}", media.duration.unwrap_or(0), media.id));
                ids.push(media.id);
            }
            assert_eq!(ids, expected);
        }
    }

    #[tokio::test]
    async fn a_tag_of_the_query_is_never_part_of_the_sql() {
        let store = store_with_positions().await;
        let tag = "a b'); DROP TABLE medias; --".to_owned();
        let ids = store
            .get_media_ids(
                MediaQuery {
                    tags: vec![tag.clone(), tag.clone()],
                    ..Default::default()
                },
                Default::default(),
            )
            .await
            .unwrap();
        assert!(ids.is_empty());
        let query = MediaQuery {
            excluded_tags: vec![tag],
            ..Default::default()
        };
        let ids = store.get_media_ids(query, Default::default()).await;
        assert_eq!(ids.unwrap().len(), 6);
    }

    #[tokio::test]
    async fn map_cells_follow_the_filters_of_the_listing() {
        let store = store_with_positions().await;
        let cells = store
            .get_medias_geo(
                MediaQuery {
                    types: vec![FileType::Video],
                    ..Default::default()
                },
                1.0,
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(cells.len(), 1);
        assert_eq!(cells[0].media, "new-york");
    }

    #[tokio::test]
    async fn an_area_may_cross_the_180th_meridian() {
        let store = store_with_positions().await;
        let ids = |gps_square: Vec<f64>| {
            let store = &store;
            async move {
                let mut ids = store
                    .get_media_ids(
                        MediaQuery {
                            gps_square,
                            ..Default::default()
                        },
                        Default::default(),
                    )
                    .await
                    .unwrap();
                ids.sort();
                ids
            }
        };
        // West 170, east -160: across the Pacific.
        assert_eq!(
            ids(vec![170.0, -30.0, -160.0, 0.0]).await,
            ["fiji", "samoa"]
        );
        // The same longitudes the other way round: everything else in those latitudes.
        assert_eq!(
            ids(vec![-160.0, 30.0, 170.0, 60.0]).await,
            ["new-york", "paris-1", "paris-2"]
        );
        let cells = store
            .get_medias_geo(
                MediaQuery {
                    gps_square: vec![170.0, -30.0, -160.0, 0.0],
                    ..Default::default()
                },
                10.0,
                Default::default(),
            )
            .await
            .unwrap();
        assert_eq!(cells.iter().map(|c| c.count).sum::<u64>(), 2);
    }
}
