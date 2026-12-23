use people::Person;
use rs_plugin_common_interfaces::domain::rs_ids::RsIds;

use crate::error::RsResult;

pub use rs_plugin_common_interfaces::domain::MediaElement;

use self::{episode::Episode, media::Media, movie::Movie, serie::Serie};
use rs_plugin_common_interfaces::domain::book::Book;

/// Extension trait for RsIds to get all possible external IDs
pub trait RsIdsExt {
    /// Returns all non-None external IDs as formatted strings
    fn into_all_external(self) -> Vec<String>;
    /// Returns all non-None external IDs plus local redseat ID
    fn into_all_external_or_local(self) -> Vec<String>;
}

impl RsIdsExt for RsIds {
    fn into_all_external(self) -> Vec<String> {
        self.as_all_external_ids()
    }

    fn into_all_external_or_local(self) -> Vec<String> {
        self.as_all_ids()
    }
}

pub mod backup;
pub mod blocker;
pub mod book;
pub mod channel;
pub mod credential;
pub mod deleted;
pub mod embedding;
pub mod episode;
pub use redseat_video::ffmpeg;
pub mod image;
pub mod library;
pub mod library_stats;
pub mod media;
pub mod media_progress;
pub mod media_rating;
pub mod movie;
pub mod people;
pub mod plugin;
pub mod plugin_convert_queue;
pub mod request_processing;
pub mod rs_link;
pub mod serie;
pub mod tag;
pub mod tagging;
pub mod view_progress;
pub mod watched;

pub mod progress;

pub use rs_plugin_common_interfaces::domain::{ElementAction, merge_refresh_ids};
