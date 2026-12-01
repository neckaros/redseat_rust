pub use rs_plugin_common_interfaces::domain::movie::{
    Movie, MovieForUpdate, MovieQuery, MovieStatus, MovieWithAction, MoviesMessage, RsMovieSort,
};

use crate::plugins::medias::imdb::ImdbContext;

#[async_trait::async_trait]
pub trait MovieExt {
    async fn fill_imdb_ratings(&mut self, imdb_context: &ImdbContext);
}

#[async_trait::async_trait]
impl MovieExt for Movie {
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
