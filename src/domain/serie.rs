pub use rs_plugin_common_interfaces::domain::serie::{
    Serie, SerieForUpdate, SerieQuery, SerieStatus, SerieWithAction, SeriesMessage,
};

use crate::plugins::medias::imdb::ImdbContext;

#[async_trait::async_trait]
pub trait SerieExt {
    async fn fill_imdb_ratings(&mut self, imdb_context: &ImdbContext);
}

#[async_trait::async_trait]
impl SerieExt for Serie {
    async fn fill_imdb_ratings(&mut self, imdb_context: &ImdbContext) {
        if let Some(imdb) = &self.imdb {
            let rating = imdb_context.get_rating(imdb).await.unwrap_or(None);
            if let Some(rating) = rating {
                self.imdb_rating = Some(rating.0);
                self.imdb_votes = Some(rating.1);
            }
        }
    }
}

pub trait SerieForUpdateExt: Sized {
    fn from_refresh(existing: &Serie, incoming: Serie) -> serde_json::Result<Self>;
    fn has_update(&self) -> bool;
}

impl SerieForUpdateExt for SerieForUpdate {
    fn from_refresh(existing: &Serie, incoming: Serie) -> serde_json::Result<Self> {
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

    fn has_update(&self) -> bool {
        self != &SerieForUpdate::default()
    }
}
