use rs_plugin_common_interfaces::ElementType;

pub use rs_plugin_common_interfaces::domain::deleted::{DeletedQuery, RsDeleted};

use crate::tools::clock::now;

/// Deletion records dated now.
pub trait RsDeletedExt {
    fn now(kind: ElementType, id: String) -> RsDeleted {
        RsDeleted::new(kind, id, now().timestamp_millis())
    }
    fn media(id: String) -> RsDeleted {
        Self::now(ElementType::Media, id)
    }
    fn tag(id: String) -> RsDeleted {
        Self::now(ElementType::Tag, id)
    }
    fn person(id: String) -> RsDeleted {
        Self::now(ElementType::Person, id)
    }
    fn episode(id: String) -> RsDeleted {
        Self::now(ElementType::Episode, id)
    }
    fn serie(id: String) -> RsDeleted {
        Self::now(ElementType::Serie, id)
    }
    fn movie(id: String) -> RsDeleted {
        Self::now(ElementType::Movie, id)
    }
    fn book(id: String) -> RsDeleted {
        Self::now(ElementType::Book, id)
    }
}

impl RsDeletedExt for RsDeleted {}
