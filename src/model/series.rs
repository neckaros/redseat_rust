use crate::domain::deleted::RsDeletedExt;
use std::{collections::HashMap, io::Cursor};

use async_recursion::async_recursion;
use nanoid::nanoid;
use rs_plugin_common_interfaces::{
    domain::{
        media::MediaItemReference, rs_ids::RsIds, serie::SerieStatus, ItemWithRelations, Relations,
    },
    lookup::{
        RsLookupMetadataResult, RsLookupMetadataResultWrapper, RsLookupMetadataResults,
        RsLookupMovie, RsLookupQuery, RsLookupSerie,
    },
    ExternalImage, ImageType,
};
use rusqlite::{
    types::{FromSql, FromSqlError, FromSqlResult, ToSqlOutput, ValueRef},
    ToSql,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{
    domain::{
        deleted::RsDeleted,
        episode::{Episode, EpisodeExt},
        library::{LibraryRole, LibraryType},
        serie::{Serie, SerieExt, SerieWithAction, SeriesMessage},
        ElementAction, MediaElement,
    },
    error::RsResult,
    plugins::sources::{error::SourcesError, AsyncReadPinBox, FileStreamResult},
    tools::image_tools::{convert_image_reader, ImageSize},
};

use super::{
    entity_images::EntityImageConfig,
    entity_search::merge_result_ids,
    episodes::{EpisodeForUpdate, EpisodeQuery},
    error::{Error, Result},
    medias::{MediaQuery, RsSort},
    store::sql::SqlOrder,
    users::ConnectedUser,
    ModelController,
};
use crate::routes::sse::SseEvent;

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct SerieQuery {
    pub person: Option<String>,
    pub role: Option<crate::domain::people::PersonType>,
    pub after: Option<i64>,

    pub name: Option<String>,

    #[serde(default)]
    pub sort: RsSort,
    #[serde(default)]
    pub order: SqlOrder,
    pub limit: Option<u32>,
    pub offset: Option<u32>,
}

impl SerieQuery {
    pub fn new_empty() -> SerieQuery {
        SerieQuery {
            after: None,
            ..Default::default()
        }
    }
    pub fn from_after(after: i64) -> SerieQuery {
        SerieQuery {
            after: Some(after),
            ..Default::default()
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone, Default, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct SerieForUpdate {
    pub add_tags: Option<Vec<MediaItemReference>>,
    pub remove_tags: Option<Vec<String>>,
    pub name: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub status: Option<SerieStatus>,
    pub alt: Option<Vec<String>>,
    pub add_alts: Option<Vec<String>>,
    pub remove_alts: Option<Vec<String>>,

    pub params: Option<Value>,
    pub imdb: Option<String>,
    pub slug: Option<String>,
    pub tmdb: Option<u64>,
    pub trakt: Option<u64>,
    pub tvdb: Option<u64>,
    pub otherids: Option<String>,
    pub openlibrary_work_id: Option<String>,
    pub anilist_manga_id: Option<u64>,
    pub mangadex_manga_uuid: Option<String>,
    pub myanimelist_manga_id: Option<u64>,

    pub imdb_rating: Option<f32>,
    pub imdb_votes: Option<u64>,
    pub trakt_rating: Option<f32>,
    pub trakt_votes: Option<u64>,

    pub trailer: Option<String>,

    pub year: Option<u16>,
    pub max_created: Option<i64>,

    pub lang: Option<String>,
    pub original: Option<String>,
    pub overview: Option<String>,
}

enum ExternalSerieImageFallback {
    ReturnRawError,
    RetryWithResolvedLocalId(String),
    RetryWithEnrichedLookup { name: String, ids: RsIds },
}

fn episode_imdb_update(episode: &Episode) -> EpisodeForUpdate {
    EpisodeForUpdate {
        imdb_rating: episode.imdb_rating,
        imdb_votes: episode.imdb_votes,
        ..Default::default()
    }
}

fn external_serie_image_fallback(
    requested_id: &str,
    requested_ids: RsIds,
    resolved_serie: Option<ItemWithRelations<Serie>>,
) -> ExternalSerieImageFallback {
    let Some(serie) = resolved_serie else {
        return ExternalSerieImageFallback::ReturnRawError;
    };

    if serie.item.id != requested_id && !RsIds::is_id(&serie.item.id) {
        return ExternalSerieImageFallback::RetryWithResolvedLocalId(serie.item.id);
    }

    let name = serie.item.name.clone();

    ExternalSerieImageFallback::RetryWithEnrichedLookup {
        name,
        ids: RsIds::from(serie.item),
    }
}

impl SerieForUpdate {
    pub fn from_refresh(existing: &Serie, incoming: Serie) -> serde_json::Result<Self> {
        let mut update = Self::default();
        if existing.name != incoming.name {
            update.name = Some(incoming.name);
        }
        if existing.kind != incoming.kind {
            update.kind = incoming.kind.map(|kind| kind.to_string());
        }
        if let Some(returned) = incoming.alt {
            let stored = existing.alt.as_deref().unwrap_or_default();
            let mut added = Vec::new();
            for alias in returned {
                if !stored.contains(&alias) && !added.contains(&alias) {
                    added.push(alias);
                }
            }
            if !added.is_empty() {
                update.add_alts = Some(added);
            }
        }
        if existing.status != incoming.status {
            update.status = incoming.status;
        }
        if existing.params != incoming.params {
            update.params = incoming.params;
        }
        if existing.imdb != incoming.imdb {
            update.imdb = incoming.imdb;
        }
        if existing.slug != incoming.slug {
            update.slug = incoming.slug;
        }
        if existing.tmdb != incoming.tmdb {
            update.tmdb = incoming.tmdb;
        }
        if existing.trakt != incoming.trakt {
            update.trakt = incoming.trakt;
        }
        if existing.tvdb != incoming.tvdb {
            update.tvdb = incoming.tvdb;
        }
        if existing.openlibrary_work_id != incoming.openlibrary_work_id {
            update.openlibrary_work_id = incoming.openlibrary_work_id;
        }
        if existing.anilist_manga_id != incoming.anilist_manga_id {
            update.anilist_manga_id = incoming.anilist_manga_id;
        }
        if existing.mangadex_manga_uuid != incoming.mangadex_manga_uuid {
            update.mangadex_manga_uuid = incoming.mangadex_manga_uuid;
        }
        if existing.myanimelist_manga_id != incoming.myanimelist_manga_id {
            update.myanimelist_manga_id = incoming.myanimelist_manga_id;
        }
        if existing.imdb_rating != incoming.imdb_rating {
            update.imdb_rating = incoming.imdb_rating;
        }
        if existing.imdb_votes != incoming.imdb_votes {
            update.imdb_votes = incoming.imdb_votes;
        }
        if existing.trakt_rating != incoming.trakt_rating {
            update.trakt_rating = incoming.trakt_rating;
        }
        if existing.trakt_votes != incoming.trakt_votes {
            update.trakt_votes = incoming.trakt_votes;
        }
        if existing.trailer != incoming.trailer {
            update.trailer = incoming.trailer;
        }
        if existing.year != incoming.year {
            update.year = incoming.year;
        }
        if existing.lang != incoming.lang {
            update.lang = incoming.lang;
        }
        if existing.original != incoming.original {
            update.original = incoming.original;
        }
        if existing.overview != incoming.overview {
            update.overview = incoming.overview;
        }
        let ids = crate::domain::merge_refresh_ids(
            existing.otherids.as_ref(),
            incoming.otherids.as_ref(),
        );
        if ids != existing.otherids {
            update.otherids = ids.as_ref().map(serde_json::to_string).transpose()?;
        }
        Ok(update)
    }

    pub fn has_update(&self) -> bool {
        self != &SerieForUpdate::default()
    }
}

impl ModelController {
    async fn lookup_serie_metadata(
        &self,
        library_id: &str,
        query: RsLookupSerie,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<Serie>> {
        Ok(self
            .lookup_serie_metadata_with_relations(library_id, query, requesting_user)
            .await?
            .map(|(metadata, _)| metadata))
    }

    async fn lookup_serie_metadata_with_relations(
        &self,
        library_id: &str,
        query: RsLookupSerie,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<(Serie, Option<Relations>)>> {
        let lookup_ids = query.ids.clone().unwrap_or_default();
        let mut groups = self
            .exec_lookup_metadata_grouped(
                RsLookupQuery::Serie(query),
                Some(library_id.to_string()),
                requesting_user,
                None,
                None,
            )
            .await?;
        merge_result_ids(&mut groups);

        Ok(groups
            .into_iter()
            .flat_map(|(_, _, r)| r.results)
            .find_map(|result| match result.metadata {
                RsLookupMetadataResult::Serie(serie) => {
                    let result_ids: RsIds = serie.clone().into();
                    if lookup_ids.as_all_external_ids().is_empty()
                        || result_ids.has_common_id(&lookup_ids)
                    {
                        Some((serie, result.relations))
                    } else {
                        None
                    }
                }
                _ => None,
            }))
    }

    pub async fn get_series(
        &self,
        library_id: &str,
        query: SerieQuery,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<ItemWithRelations<Serie>>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let store = self.store.get_library_store(library_id)?;
        let people = store.get_series(query).await?;

        Ok(people)
    }

    pub async fn get_serie(
        &self,
        library_id: &str,
        serie_id: String,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<ItemWithRelations<Serie>>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let store = self.store.get_library_store(library_id)?;

        if RsIds::is_id(&serie_id) {
            let id: RsIds = serie_id.clone().try_into().map_err(|_| {
                SourcesError::UnableToFindSerie(
                    library_id.to_string(),
                    format!("{:?}", serie_id),
                    "get_serie".to_string(),
                )
            })?;
            let serie = store.get_serie_by_external_id(id.clone()).await?;
            if let Some(serie) = serie {
                Ok(Some(serie))
            } else {
                let lookup_query = RsLookupSerie {
                    name: None,
                    ids: Some(id.clone()),
                    page_key: None,
                    ..Default::default()
                };
                if let Some(mut serie) = self
                    .lookup_serie_metadata(library_id, lookup_query, requesting_user)
                    .await?
                {
                    // External lookup results have no stored rating yet.
                    serie.fill_imdb_ratings(&self.imdb).await;
                    return Ok(Some(ItemWithRelations {
                        item: serie,
                        relations: Some(rs_plugin_common_interfaces::domain::Relations {
                            people_details: Some(Vec::new()),
                            tags: Some(Vec::new()),
                            ..Default::default()
                        }),
                    }));
                }
                Err(SourcesError::UnableToFindSerie(
                    library_id.to_string(),
                    format!("{:?}", id),
                    "get_serie".to_string(),
                )
                .into())
            }
        } else {
            let serie = store.get_serie(&serie_id).await?;
            Ok(serie)
        }
    }

    pub async fn get_serie_by_external_id(
        &self,
        library_id: &str,
        ids: RsIds,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<ItemWithRelations<Serie>>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let store = self.store.get_library_store(library_id)?;
        let serie = store.get_serie_by_external_id(ids).await?;
        Ok(serie)
    }

    /// Find a serie in the library by matching its local ID, any external identifier, or name/alt.
    pub async fn get_serie_by_any_id(
        &self,
        library_id: &str,
        serie: &Serie,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<Serie>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let store = self.store.get_library_store(library_id)?;

        // 1. Exact local ID
        if let Some(found) = store.get_serie(&serie.id).await? {
            return Ok(Some(found.item));
        }

        // 2. Any external ID
        let ids: RsIds = serie.clone().into();
        if let Some(found) = store.get_serie_by_external_id(ids).await? {
            return Ok(Some(found.item));
        }

        // 3. Name / alt fallback
        let mut names = vec![serie.name.clone()];
        if let Some(alts) = &serie.alt {
            names.extend(alts.clone());
        }
        for name in &names {
            if let Some(found) = store
                .get_series(SerieQuery {
                    name: Some(name.clone()),
                    ..Default::default()
                })
                .await?
                .into_iter()
                .next()
            {
                return Ok(Some(found.item));
            }
        }

        Ok(None)
    }

    pub async fn get_serie_ids(
        &self,
        library_id: &str,
        serie_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<RsIds> {
        let serie = self
            .get_serie(library_id, serie_id.to_string(), requesting_user)
            .await?
            .ok_or(Error::LibraryStoreNotFoundFor(
                library_id.to_string(),
                "get_serie_ids".to_string(),
            ))?;
        let ids: RsIds = serie.item.into();
        Ok(ids)
    }

    pub async fn trending_shows(&self) -> RsResult<Vec<Serie>> {
        Err(crate::Error::NotImplemented(
            "series trending must come from a metadata plugin".to_string(),
        ))
    }

    pub async fn search_serie(
        &self,
        library_id: &str,
        query: RsLookupMovie,
        sources: Option<Vec<String>>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<(String, String, RsLookupMetadataResults)>> {
        let lookup_query = RsLookupQuery::Serie(RsLookupSerie {
            name: query.name,
            ids: query.ids,
            people: query.people,
            series: query.series,
            tags: query.tags,
            page_key: query.page_key,
        });
        self.search_entity(
            library_id,
            lookup_query,
            |r| matches!(r.metadata, RsLookupMetadataResult::Serie(_)),
            None,
            sources,
            requesting_user,
        )
        .await
    }

    pub async fn search_serie_stream(
        &self,
        library_id: &str,
        query: RsLookupMovie,
        sources: Option<Vec<String>>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<tokio::sync::mpsc::Receiver<(String, String, RsLookupMetadataResults)>> {
        let lookup_query = RsLookupQuery::Serie(RsLookupSerie {
            name: query.name,
            ids: query.ids,
            people: query.people,
            series: query.series,
            tags: query.tags,
            page_key: query.page_key,
        });
        self.search_entity_stream(
            library_id,
            lookup_query,
            |r| matches!(r.metadata, RsLookupMetadataResult::Serie(_)),
            None,
            sources,
            requesting_user,
        )
        .await
    }

    pub async fn update_serie(
        &self,
        library_id: &str,
        serie_id: String,
        update: SerieForUpdate,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Serie> {
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        if RsIds::is_id(&serie_id) {
            return Err(Error::InvalidIdForAction("udpate".to_string(), serie_id).into());
        }
        if update.has_update() {
            let store = self.store.get_library_store(library_id)?;
            let old_serie = store
                .get_serie(&serie_id)
                .await?
                .ok_or(SourcesError::UnableToFindSerie(
                    library_id.to_string(),
                    serie_id.clone(),
                    "get_serie".to_string(),
                ))?
                .item;
            let mut updated_serie = old_serie.clone();
            if let Some(imdb) = &update.imdb {
                updated_serie.imdb = Some(imdb.clone());
            }
            self.migrate_series_history_ids(&old_serie, &updated_serie)
                .await?;
            store.update_serie(&serie_id, update).await?;
            let serie = store
                .get_serie(&serie_id)
                .await?
                .ok_or(SourcesError::UnableToFindSerie(
                    library_id.to_string(),
                    serie_id,
                    "get_serie".to_string(),
                ))?
                .item;
            self.send_serie(SeriesMessage {
                library: library_id.to_string(),
                series: vec![SerieWithAction {
                    action: ElementAction::Updated,
                    serie: rs_plugin_common_interfaces::domain::ItemWithRelations {
                        item: serie.clone(),
                        relations: None,
                    },
                }],
            })
            .await;
            Ok(serie)
        } else {
            let serie = self
                .get_serie(library_id, serie_id.clone(), requesting_user)
                .await?
                .ok_or(SourcesError::UnableToFindSerie(
                    library_id.to_string(),
                    serie_id,
                    "get_serie".to_string(),
                ))?
                .item;
            Ok(serie)
        }
    }

    pub async fn send_serie(&self, mut message: SeriesMessage) {
        match self
            .title_relation_snapshots(
                &message.library,
                super::entity_people::PeopleEntity::Serie,
                message
                    .series
                    .iter()
                    .map(|entry| entry.serie.item.id.clone())
                    .collect(),
            )
            .await
        {
            Ok(mut snapshots) => {
                for entry in &mut message.series {
                    entry.serie.relations = snapshots.remove(&entry.serie.item.id);
                }
            }
            Err(error) => crate::tools::log::log_warn(
                crate::tools::log::LogServiceType::Source,
                format!("Unable to load serie event credits: {error}"),
            ),
        }
        self.broadcast_sse(SseEvent::Series(message));
    }

    pub async fn add_serie(
        &self,
        library_id: &str,
        new_serie: Serie,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Serie> {
        self.add_serie_internal(library_id, new_serie, None, requesting_user)
            .await
    }

    async fn add_serie_internal(
        &self,
        library_id: &str,
        mut new_serie: Serie,
        relations: Option<Relations>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Serie> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let ids: RsIds = new_serie.clone().into();
        let existing = self
            .get_serie_by_external_id(library_id, ids, requesting_user)
            .await?;
        if let Some(existing) = existing {
            return Err(Error::Duplicate(
                existing.item.id.to_owned(),
                MediaElement::Serie(existing.item),
            )
            .into());
        }
        let store = self.store.get_library_store(library_id)?;
        let id = nanoid!();
        new_serie.id = id.clone();
        store.add_serie(new_serie).await?;
        let relation_result: RsResult<()> = async {
            if let Some(relations) = &relations {
                store.replace_serie_title_relations(&id, relations).await?;
                if let Some(credits) = &relations.people_details {
                    self.refresh_entity_people(
                        library_id,
                        super::entity_people::PeopleEntity::Serie,
                        &id,
                        credits.clone(),
                        requesting_user,
                    )
                    .await?;
                }
            }
            Ok(())
        }
        .await;
        if let Err(error) = relation_result {
            if let Err(cleanup_error) = store
                .rollback_created_title(super::entity_people::PeopleEntity::Serie, &id)
                .await
            {
                crate::tools::log::log_warn(
                    crate::tools::log::LogServiceType::Source,
                    format!("Unable to roll back failed series creation {id}: {cleanup_error}"),
                );
            }
            return Err(error);
        }
        let inserted_serie = self
            .get_serie(library_id, id.clone(), requesting_user)
            .await?
            .ok_or(SourcesError::UnableToFindSerie(
                library_id.to_string(),
                id,
                "add_serie".to_string(),
            ))?
            .item;
        self.send_serie(SeriesMessage {
            library: library_id.to_string(),
            series: vec![SerieWithAction {
                action: ElementAction::Added,
                serie: rs_plugin_common_interfaces::domain::ItemWithRelations {
                    item: inserted_serie.clone(),
                    relations: None,
                },
            }],
        })
        .await;

        let mc = self.clone();
        let inserted_serie_id = inserted_serie.id.clone();
        let library_id = library_id.to_string();
        let requesting_user = requesting_user.clone();
        tokio::spawn(async move {
            mc.refresh_serie(&library_id, &inserted_serie_id, &requesting_user)
                .await
                .unwrap();
            mc.refresh_episodes(&library_id, &inserted_serie_id, &requesting_user)
                .await
                .unwrap();
            let _ = mc
                .enrich_serie_ids(&library_id, &inserted_serie_id, &requesting_user)
                .await;
        });
        Ok(inserted_serie)
    }

    pub async fn add_serie_with_relations(
        &self,
        library_id: &str,
        item: ItemWithRelations<Serie>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<ItemWithRelations<Serie>> {
        let relations = item.relations;
        let serie = self
            .add_serie_internal(library_id, item.item, relations, requesting_user)
            .await?;
        self.get_serie(library_id, serie.id, requesting_user)
            .await?
            .ok_or_else(|| {
                Error::ServiceError("Created series disappeared".to_string(), None).into()
            })
    }

    pub async fn enrich_serie_ids(
        &self,
        library_id: &str,
        serie_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        let serie = self
            .get_serie(library_id, serie_id.to_string(), requesting_user)
            .await?
            .ok_or(SourcesError::UnableToFindSerie(
                library_id.to_string(),
                serie_id.to_string(),
                "enrich_serie_ids".to_string(),
            ))?
            .item;
        let ids: RsIds = serie.clone().into();
        if ids.as_all_external_ids().is_empty() {
            return Ok(());
        }

        let lookup_query = RsLookupQuery::Serie(RsLookupSerie {
            name: None,
            ids: Some(ids.clone()),
            page_key: None,
            ..Default::default()
        });
        let mut groups = self
            .exec_lookup_metadata_grouped(
                lookup_query,
                Some(library_id.to_string()),
                requesting_user,
                None,
                None,
            )
            .await?;
        merge_result_ids(&mut groups);

        let matched = groups
            .into_iter()
            .flat_map(|(_, _, r)| r.results)
            .find_map(|result| {
                if let RsLookupMetadataResult::Serie(s) = result.metadata {
                    let result_ids: RsIds = s.clone().into();
                    if result_ids.has_common_id(&ids) {
                        Some(s)
                    } else {
                        None
                    }
                } else {
                    None
                }
            });

        if let Some(matched) = matched {
            let mut updates = SerieForUpdate::default();
            if serie.imdb.is_none() {
                updates.imdb = matched.imdb;
            }
            if serie.tmdb.is_none() {
                updates.tmdb = matched.tmdb;
            }
            if serie.trakt.is_none() {
                updates.trakt = matched.trakt;
            }
            if serie.tvdb.is_none() {
                updates.tvdb = matched.tvdb;
            }
            if serie.slug.is_none() {
                updates.slug = matched.slug;
            }
            if serie.openlibrary_work_id.is_none() {
                updates.openlibrary_work_id = matched.openlibrary_work_id;
            }
            if serie.anilist_manga_id.is_none() {
                updates.anilist_manga_id = matched.anilist_manga_id;
            }
            if serie.mangadex_manga_uuid.is_none() {
                updates.mangadex_manga_uuid = matched.mangadex_manga_uuid;
            }
            if serie.myanimelist_manga_id.is_none() {
                updates.myanimelist_manga_id = matched.myanimelist_manga_id;
            }
            if serie.year.is_none() {
                updates.year = matched.year;
            }
            if serie.status.is_none() {
                updates.status = matched.status;
            }
            if updates.has_update() {
                self.update_serie(
                    library_id,
                    serie_id.to_string(),
                    updates,
                    &ConnectedUser::ServerAdmin,
                )
                .await?;
            }
        }
        Ok(())
    }

    pub async fn remove_serie(
        &self,
        library_id: &str,
        serie_id: &str,
        delete_medias: bool,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Serie> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        if RsIds::is_id(serie_id) {
            return Err(
                Error::InvalidIdForAction("remove".to_string(), serie_id.to_string()).into(),
            );
        }
        let store = self.store.get_library_store(library_id)?;
        let existing = store
            .get_serie(serie_id)
            .await?
            .ok_or(SourcesError::UnableToFindSerie(
                library_id.to_string(),
                serie_id.to_string(),
                "remove_serie".to_string(),
            ))?
            .item;

        if delete_medias {
            self.remove_matching_medias(
                library_id,
                MediaQuery {
                    series: vec![existing.id.clone()],
                    ..Default::default()
                },
                requesting_user,
            )
            .await?;
        }

        store.remove_serie(serie_id.to_string()).await?;
        self.add_deleted(
            library_id,
            RsDeleted::serie(serie_id.to_owned()),
            requesting_user,
        )
        .await?;
        self.send_serie(SeriesMessage {
            library: library_id.to_string(),
            series: vec![SerieWithAction {
                action: ElementAction::Deleted,
                serie: rs_plugin_common_interfaces::domain::ItemWithRelations {
                    item: existing.clone(),
                    relations: None,
                },
            }],
        })
        .await;
        Ok(existing)
    }

    pub async fn refresh_serie(
        &self,
        library_id: &str,
        serie_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Serie> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let ids = self
            .get_serie_ids(library_id, serie_id, requesting_user)
            .await?;
        let serie = self
            .get_serie(library_id, serie_id.to_string(), requesting_user)
            .await?
            .ok_or(SourcesError::UnableToFindSerie(
                library_id.to_string(),
                serie_id.to_string(),
                "remove_serie".to_string(),
            ))?
            .item;
        let lookup_query = RsLookupSerie {
            name: Some(serie.name.clone()),
            ids: Some(ids.clone()),
            page_key: None,
            ..Default::default()
        };
        let (new_serie, relations) = if let Some(serie) = self
            .lookup_serie_metadata_with_relations(library_id, lookup_query, requesting_user)
            .await?
        {
            serie
        } else {
            return Err(SourcesError::UnableToFindSerie(
                library_id.to_string(),
                serie_id.to_string(),
                "refresh_serie".to_string(),
            )
            .into());
        };
        let mut new_serie = new_serie;
        if new_serie.imdb.is_none() {
            new_serie.imdb = serie.imdb.clone();
        }
        new_serie.fill_imdb_ratings(&self.imdb).await;
        let updates = SerieForUpdate::from_refresh(&serie, new_serie)?;

        let new_serie = self
            .update_serie(library_id, serie_id.to_string(), updates, requesting_user)
            .await?;
        if let Some(mut relations) = relations {
            let store = self.store.get_library_store(library_id)?;
            let resolved_tags = self
                .resolve_refresh_tags(library_id, &relations, requesting_user)
                .await?;
            let changed_tags = if resolved_tags.as_ref().is_some_and(|tags| !tags.is_empty()) {
                let existing_tags = store
                    .get_people_relations_batch(
                        super::entity_people::PeopleEntity::Serie,
                        vec![serie_id.to_string()],
                    )
                    .await?
                    .remove(serie_id)
                    .and_then(|relations| relations.tags)
                    .unwrap_or_default();
                super::entity_tags::changed_refresh_tags(resolved_tags, &existing_tags)
            } else {
                Vec::new()
            };
            let tags_changed = !changed_tags.is_empty();
            if tags_changed {
                store
                    .update_serie(
                        serie_id,
                        SerieForUpdate {
                            add_tags: Some(changed_tags),
                            ..Default::default()
                        },
                    )
                    .await?;
            }
            // Refresh results from one plugin must not remove tags contributed
            // by another plugin. Explicit API removals remain unchanged.
            relations.tags = None;
            let title_relations_changed = store
                .replace_serie_title_relations(serie_id, &relations)
                .await?;
            let people_changed = if let Some(people) = relations.people_details {
                self.refresh_entity_people(
                    library_id,
                    super::entity_people::PeopleEntity::Serie,
                    serie_id,
                    people,
                    requesting_user,
                )
                .await?
            } else {
                false
            };
            if title_relations_changed || people_changed || tags_changed {
                let updated = store
                    .get_serie(serie_id)
                    .await?
                    .map(|value| value.item)
                    .ok_or_else(|| {
                        Error::ServiceError("Refreshed entity disappeared".to_string(), None)
                    })?;
                self.send_serie(SeriesMessage {
                    library: library_id.to_string(),
                    series: vec![SerieWithAction {
                        action: ElementAction::Updated,
                        serie: rs_plugin_common_interfaces::domain::ItemWithRelations {
                            item: updated.clone(),
                            relations: None,
                        },
                    }],
                })
                .await;
                return Ok(updated);
            }
        }
        Ok(new_serie)
    }

    pub async fn refresh_series_imdb(
        &self,
        library_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        let store = self.store.get_library_store(library_id)?;
        let all_series: Vec<Serie> = self
            .get_series(&library_id, SerieQuery::default(), &requesting_user)
            .await?
            .into_iter()
            .map(|iwr| iwr.item)
            .collect();
        //Imdb rating
        for mut serie in all_series {
            let existing_rating = (serie.imdb_rating, serie.imdb_votes);
            serie.fill_imdb_ratings(&self.imdb).await;
            let serieid = serie.id.clone();
            if existing_rating != (serie.imdb_rating, serie.imdb_votes) {
                self.update_serie(
                    library_id,
                    serie.id,
                    SerieForUpdate {
                        imdb_rating: serie.imdb_rating,
                        imdb_votes: serie.imdb_votes,
                        ..Default::default()
                    },
                    &ConnectedUser::ServerAdmin,
                )
                .await?;
            }
            // Compare the stored values with the latest IMDb dataset values.
            let episodes = store
                .get_episodes(EpisodeQuery {
                    serie_ref: Some(serieid.clone()),
                    ..Default::default()
                })
                .await?;
            for mut episode in episodes {
                let existing_votes = episode.imdb_votes.unwrap_or(0);
                episode.fill_imdb_ratings(&self.imdb).await;
                if existing_votes != episode.imdb_votes.unwrap_or(0) {
                    self.update_episode(
                        library_id,
                        serieid.clone(),
                        episode.season,
                        episode.number,
                        episode_imdb_update(&episode),
                        &ConnectedUser::ServerAdmin,
                    )
                    .await?;
                }
            }
        }
        Ok(())
    }

    pub async fn import_serie(
        &self,
        library_id: &str,
        serie_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Serie> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        if let Ok(ids) = RsIds::try_from(serie_id.to_string()) {
            let existing = self
                .get_serie_by_external_id(library_id, ids.clone(), requesting_user)
                .await?;
            if let Some(existing) = existing {
                Err(Error::Duplicate(
                    existing.item.id.to_owned(),
                    MediaElement::Serie(existing.item),
                )
                .into())
            } else {
                let lookup_query = RsLookupSerie {
                    name: None,
                    ids: Some(ids.clone()),
                    page_key: None,
                    ..Default::default()
                };
                let mut new_serie = if let Some(serie) = self
                    .lookup_serie_metadata(library_id, lookup_query, requesting_user)
                    .await?
                {
                    serie
                } else {
                    return Err(SourcesError::UnableToFindSerie(
                        library_id.to_string(),
                        serie_id.to_string(),
                        "import_serie".to_string(),
                    )
                    .into());
                };
                new_serie.fill_imdb_ratings(&self.imdb).await;
                let imported_serie = self
                    .add_serie(library_id, new_serie, requesting_user)
                    .await?;
                Ok(imported_serie)
            }
        } else {
            Err(Error::InvalidIdForAction("import".to_string(), serie_id.to_string()).into())
        }
    }

    #[async_recursion]
    pub async fn serie_image(
        &self,
        library_id: &str,
        serie_id: &str,
        kind: Option<ImageType>,
        size: Option<ImageSize>,
        requesting_user: &ConnectedUser,
    ) -> crate::Result<FileStreamResult<AsyncReadPinBox>> {
        let kind = kind.unwrap_or(ImageType::Poster);
        let config = EntityImageConfig {
            folder: ".series",
            cache_prefix: "serie",
        };
        if RsIds::is_id(serie_id) {
            let serie_ids: RsIds = serie_id.to_string().try_into()?;
            let store = self.store.get_library_store(library_id)?;
            let existing_serie = store.get_serie_by_external_id(serie_ids.clone()).await?;
            if let Some(existing_serie) = existing_serie {
                return self
                    .serie_image(
                        library_id,
                        &existing_serie.item.id,
                        Some(kind),
                        size,
                        requesting_user,
                    )
                    .await;
            }
            let raw_lookup_query = RsLookupQuery::Serie(RsLookupSerie {
                name: None,
                ids: Some(serie_ids.clone()),
                page_key: None,
                ..Default::default()
            });
            let raw_result = self
                .serve_cached_entity_image(
                    library_id,
                    serie_id,
                    raw_lookup_query,
                    &kind,
                    &config,
                    requesting_user,
                )
                .await;
            if raw_result.is_ok() {
                return raw_result;
            }

            let resolved_serie = self
                .get_serie(library_id, serie_id.to_string(), requesting_user)
                .await?;
            match external_serie_image_fallback(serie_id, serie_ids, resolved_serie) {
                ExternalSerieImageFallback::ReturnRawError => raw_result,
                ExternalSerieImageFallback::RetryWithResolvedLocalId(local_id) => {
                    self.serie_image(library_id, &local_id, Some(kind), size, requesting_user)
                        .await
                }
                ExternalSerieImageFallback::RetryWithEnrichedLookup { name, ids } => {
                    let lookup_query = RsLookupQuery::Serie(RsLookupSerie {
                        name: Some(name),
                        ids: Some(ids),
                        page_key: None,
                        ..Default::default()
                    });
                    self.serve_cached_entity_image(
                        library_id,
                        serie_id,
                        lookup_query,
                        &kind,
                        &config,
                        requesting_user,
                    )
                    .await
                }
            }
        } else {
            self.serve_local_entity_image(
                library_id,
                serie_id,
                &kind,
                size,
                &config,
                requesting_user,
                self.refresh_serie_image(library_id, serie_id, &kind, requesting_user),
            )
            .await
        }
    }

    pub async fn refresh_serie_image(
        &self,
        library_id: &str,
        serie_id: &str,
        kind: &ImageType,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        let serie = self
            .get_serie(library_id, serie_id.to_string(), requesting_user)
            .await?
            .ok_or(SourcesError::UnableToFindSerie(
                library_id.to_string(),
                serie_id.to_string(),
                "refresh_serie_image".to_string(),
            ))?;
        let serie_name = serie.item.name.clone();
        let ids: RsIds = serie.item.into();
        let lookup_query = RsLookupQuery::Serie(RsLookupSerie {
            name: Some(serie_name),
            ids: Some(ids),
            page_key: None,
            ..Default::default()
        });
        let reader = self
            .download_entity_image(
                lookup_query,
                Some(library_id.to_string()),
                kind,
                requesting_user,
            )
            .await?;
        self.update_serie_image(
            library_id,
            serie_id,
            kind,
            reader,
            &ConnectedUser::ServerAdmin,
        )
        .await?;
        Ok(())
    }

    pub async fn get_serie_image_url(
        &self,
        query: RsLookupSerie,
        library_id: Option<String>,
        kind: &ImageType,
        _lang: &Option<String>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<rs_plugin_common_interfaces::RsRequest>> {
        self.get_entity_image_url(
            RsLookupQuery::Serie(query),
            library_id,
            kind,
            requesting_user,
        )
        .await
    }

    pub async fn get_serie_images(
        &self,
        query: RsLookupSerie,
        library_id: Option<String>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<ExternalImage>> {
        self.get_entity_images(RsLookupQuery::Serie(query), library_id, requesting_user)
            .await
    }

    pub async fn download_serie_image(
        &self,
        query: RsLookupSerie,
        library_id: Option<String>,
        kind: &ImageType,
        _lang: &Option<String>,
        requesting_user: &ConnectedUser,
    ) -> crate::Result<AsyncReadPinBox> {
        self.download_entity_image(
            RsLookupQuery::Serie(query),
            library_id,
            kind,
            requesting_user,
        )
        .await
    }

    pub async fn update_serie_image(
        &self,
        library_id: &str,
        serie_id: &str,
        kind: &ImageType,
        mut reader: AsyncReadPinBox,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        if RsIds::is_id(serie_id) {
            return Err(Error::InvalidIdForAction(
                "udpate image".to_string(),
                serie_id.to_string(),
            )
            .into());
        }

        let converted =
            convert_image_reader(reader, image::ImageFormat::Avif, Some(60), false).await?;
        let converted_reader = Cursor::new(converted);

        self.update_library_image(
            library_id,
            ".series",
            serie_id,
            &Some(kind.clone()),
            &None,
            converted_reader,
            requesting_user,
        )
        .await?;

        let store = self.store.get_library_store(library_id)?;
        store
            .update_serie_image(serie_id.to_string(), kind.clone())
            .await;

        let serie = self
            .get_serie(library_id, serie_id.to_owned(), requesting_user)
            .await?
            .ok_or(SourcesError::UnableToFindSerie(
                library_id.to_string(),
                serie_id.to_string(),
                "update_serie_image".to_string(),
            ))?
            .item;
        self.send_serie(SeriesMessage {
            library: library_id.to_string(),
            series: vec![SerieWithAction {
                serie: rs_plugin_common_interfaces::domain::ItemWithRelations {
                    item: serie,
                    relations: None,
                },
                action: ElementAction::Updated,
            }],
        })
        .await;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::{episode_imdb_update, external_serie_image_fallback, ExternalSerieImageFallback};
    use crate::domain::{episode::Episode, serie::Serie};
    use rs_plugin_common_interfaces::domain::{rs_ids::RsIds, ItemWithRelations};

    #[test]
    fn external_serie_image_fallback_returns_raw_error_when_resolution_fails() {
        let fallback = external_serie_image_fallback("tmdb:203744", RsIds::from_tmdb(203744), None);

        assert!(matches!(
            fallback,
            ExternalSerieImageFallback::ReturnRawError
        ));
    }

    #[test]
    fn external_serie_image_fallback_retries_with_local_id_when_entity_exists_locally() {
        let resolved = ItemWithRelations {
            item: Serie {
                id: "local-serie-id".to_string(),
                name: "Sugar".to_string(),
                tmdb: Some(203744),
                tvdb: Some(421070),
                ..Default::default()
            },
            relations: None,
        };

        let fallback =
            external_serie_image_fallback("tmdb:203744", RsIds::from_tmdb(203744), Some(resolved));

        match fallback {
            ExternalSerieImageFallback::RetryWithResolvedLocalId(local_id) => {
                assert_eq!(local_id, "local-serie-id");
            }
            _ => panic!("expected local-id retry"),
        }
    }

    #[test]
    fn external_serie_image_fallback_retries_with_enriched_ids_for_external_results() {
        let resolved = ItemWithRelations {
            item: Serie {
                id: "tmdb:203744".to_string(),
                name: "Sugar".to_string(),
                tmdb: Some(203744),
                tvdb: Some(421070),
                ..Default::default()
            },
            relations: None,
        };

        let fallback =
            external_serie_image_fallback("tmdb:203744", RsIds::from_tmdb(203744), Some(resolved));

        match fallback {
            ExternalSerieImageFallback::RetryWithEnrichedLookup { name, ids } => {
                assert_eq!(name, "Sugar");
                assert_eq!(ids.tmdb(), Some(203744));
                assert_eq!(ids.tvdb(), Some(421070));
            }
            _ => panic!("expected enriched lookup retry"),
        }
    }

    #[test]
    fn episode_imdb_update_uses_the_episode_rating() {
        let episode = Episode {
            imdb_rating: Some(7.8),
            imdb_votes: Some(1_234),
            ..Default::default()
        };

        let update = episode_imdb_update(&episode);

        assert_eq!(update.imdb_rating, episode.imdb_rating);
        assert_eq!(update.imdb_votes, episode.imdb_votes);
    }
}
