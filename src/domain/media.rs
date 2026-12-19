use nanoid::nanoid;
use serde::{Deserialize, Serialize};

pub use rs_plugin_common_interfaces::domain::ItemWithRelations;
pub use rs_plugin_common_interfaces::domain::media::{
    ConvertMessage, ConvertProgress, DEFAULT_MIME, FileEpisode, FileType, Media, MediaForAdd,
    MediaForUpdate, MediaGeoCell, MediaGeoQuery, MediaItemReference, MediaWithAction,
    MediasMessage, UploadProgressMessage, VideoMergeItem, VideoMergeRequest,
};

use crate::plugins::sources::SourceRead;

impl From<&SourceRead> for MediaForUpdate {
    fn from(value: &SourceRead) -> Self {
        match value {
            SourceRead::Stream(stream) => MediaForUpdate {
                name: stream.name.clone(),
                mimetype: stream.mime.clone(),
                size: stream.size.clone(),
                ..Default::default()
            },
            SourceRead::Request(r) => MediaForUpdate {
                name: r.filename.clone(),
                mimetype: r.mime.clone(),
                size: r.size.clone(),
                ..Default::default()
            },
            SourceRead::Guarded(source, _) => MediaForUpdate::from(source.as_ref()),
        }
    }
}

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct MediaForInsert {
    pub id: String,
    pub media: MediaForAdd,
}

/// Turns a media to add into the row to insert.
pub trait MediaForAddExt {
    fn into_insert(self) -> MediaForInsert;
    fn into_insert_with_id(self, media_id: String) -> MediaForInsert;
}

impl MediaForAddExt for MediaForAdd {
    fn into_insert(self) -> MediaForInsert {
        MediaForInsert {
            id: nanoid!(),
            media: self,
        }
    }
    fn into_insert_with_id(self, media_id: String) -> MediaForInsert {
        MediaForInsert {
            id: media_id,
            media: self,
        }
    }
}
