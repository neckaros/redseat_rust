//! A model's tag list read on its own, without loading the model: what the management of
//! a model's tags reads (names by id, ids by name). Parsed lists are kept per file and
//! read again once the file changes (WD v3 has about 10,000 tags).

use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::{Arc, LazyLock, Mutex},
    time::SystemTime,
};

use super::{PredictionTag, TaggingError, TaggingResult, description::TagListFormat, labels};

/// The tags of a model's list, with their index by id.
#[derive(Debug, Default)]
pub struct TagList {
    tags: Vec<PredictionTag>,
    by_id: HashMap<String, usize>,
}

impl TagList {
    /// The tags of a parsed list; a line naming nothing is left out, and an id given
    /// twice keeps its first tag.
    pub fn new(parsed: Vec<Option<PredictionTag>>) -> Self {
        let mut list = Self::default();
        for tag in parsed.into_iter().flatten() {
            if list.by_id.contains_key(&tag.id) {
                continue;
            }
            list.by_id.insert(tag.id.clone(), list.tags.len());
            list.tags.push(tag);
        }
        list
    }

    pub fn get(&self, id: &str) -> Option<&PredictionTag> {
        self.by_id.get(id).map(|index| &self.tags[*index])
    }

    pub fn tags(&self) -> &[PredictionTag] {
        &self.tags
    }

    /// The ids by normalized name ([`normalize_tag_name`]): each tag's name first, then
    /// its alternative names for the names no tag has as its own. A name two tags have
    /// keeps the first.
    pub fn ids_by_name(&self) -> HashMap<String, String> {
        let mut ids = HashMap::new();
        for tag in &self.tags {
            ids.entry(normalize_tag_name(&tag.name))
                .or_insert_with(|| tag.id.clone());
        }
        for tag in &self.tags {
            for alt in &tag.alts {
                ids.entry(normalize_tag_name(alt))
                    .or_insert_with(|| tag.id.clone());
            }
        }
        ids.remove("");
        ids
    }
}

/// A tag name as names of two models are compared: trimmed, lowercase, `_` as a space.
pub fn normalize_tag_name(name: &str) -> String {
    name.replace('_', " ").trim().to_lowercase()
}

struct Cached {
    format: TagListFormat,
    id_prefix: String,
    modified: Option<SystemTime>,
    len: u64,
    list: Arc<TagList>,
}

/// Lists kept, beyond which the cache starts over: a server has a few models.
const CACHED_LISTS: usize = 16;

static CACHE: LazyLock<Mutex<HashMap<PathBuf, Cached>>> = LazyLock::new(Default::default);

/// The tag list at `path`, parsed once per version of the file. Blocking: prefer
/// [`read_tag_list_async`].
pub fn read_tag_list(
    path: &Path,
    format: TagListFormat,
    id_prefix: &str,
) -> TaggingResult<Arc<TagList>> {
    let metadata = match std::fs::metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            return Err(TaggingError::TagListNotFound(path.to_path_buf()));
        }
        Err(error) => return Err(error.into()),
    };
    let (modified, len) = (metadata.modified().ok(), metadata.len());
    {
        let cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = cache.get(path).filter(|cached| {
            cached.format == format
                && cached.id_prefix == id_prefix
                && cached.modified == modified
                && cached.len == len
        }) {
            return Ok(cached.list.clone());
        }
    }
    let content = std::fs::read_to_string(path)?;
    let list = Arc::new(TagList::new(labels::parse_tag_list(
        &content, format, id_prefix,
    )));
    let mut cache = CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if cache.len() >= CACHED_LISTS && !cache.contains_key(path) {
        cache.clear();
    }
    cache.insert(
        path.to_path_buf(),
        Cached {
            format,
            id_prefix: id_prefix.to_string(),
            modified,
            len,
            list: list.clone(),
        },
    );
    Ok(list)
}

pub async fn read_tag_list_async(
    path: PathBuf,
    format: TagListFormat,
    id_prefix: String,
) -> TaggingResult<Arc<TagList>> {
    tokio::task::spawn_blocking(move || read_tag_list(&path, format, &id_prefix)).await?
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_by_id_and_ids_by_normalized_name() {
        let list = TagList::new(labels::parse_tag_list(
            "tag_id,name,category,count\n1,long_hair,0,1\n2,Dog|puppy,0,1\n1,again,0,1\n3,dog,0,1\n",
            TagListFormat::WdCsv,
            "wd",
        ));
        assert_eq!(list.tags().len(), 3);
        // Named as an AI tag made from it: `_` as a space.
        assert_eq!(list.get("wd:1").unwrap().name, "long hair");
        assert!(list.get("wd:9").is_none());
        let ids = list.ids_by_name();
        assert_eq!(ids["long hair"], "wd:1");
        // A name first, then the alternative names, the first tag winning.
        assert_eq!(ids["dog"], "wd:2");
        assert_eq!(ids["puppy"], "wd:2");
        assert_eq!(normalize_tag_name("  Long_Hair "), "long hair");
    }

    #[test]
    fn a_list_is_read_again_once_its_file_changes() {
        let dir = std::env::temp_dir().join(format!("rs-tag-list-{}", nanoid::nanoid!()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("tags.txt");
        assert!(matches!(
            read_tag_list(&path, TagListFormat::PlainList, "ram"),
            Err(TaggingError::TagListNotFound(_))
        ));
        std::fs::write(&path, "cat\ndog\n").unwrap();
        let first = read_tag_list(&path, TagListFormat::PlainList, "ram").unwrap();
        let again = read_tag_list(&path, TagListFormat::PlainList, "ram").unwrap();
        assert!(Arc::ptr_eq(&first, &again));
        assert_eq!(first.get("ram:1").unwrap().name, "dog");
        // Another prefix is another list.
        let other = read_tag_list(&path, TagListFormat::PlainList, "other").unwrap();
        assert_eq!(other.get("other:0").unwrap().name, "cat");
        std::fs::write(&path, "cat\ndog\nbird house\n").unwrap();
        let changed = read_tag_list(&path, TagListFormat::PlainList, "ram").unwrap();
        assert_eq!(changed.get("ram:2").unwrap().name, "bird house");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
