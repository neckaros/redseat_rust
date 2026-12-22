use crate::domain::deleted::RsDeletedExt;
pub use crate::domain::tag::{TagForAdd, TagQuery};
use std::{sync::Arc, vec};

use crate::domain::tag::TagForUpdate;
use nanoid::nanoid;
use rs_plugin_common_interfaces::domain::{media::MediaItemReference, other_ids::OtherIds};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use x509_parser::nom::branch::alt;

use crate::{
    domain::{
        ElementAction,
        book::{BookWithAction, BooksMessage},
        deleted::RsDeleted,
        library::LibraryRole,
        tag::{self, Tag, TagMessage, TagWithAction},
    },
    error::RsResult,
    plugins::sources::error::SourcesError,
    tools::{
        log::{LogServiceType, log_error, log_info},
        tagging::PredictionTag,
    },
};

use super::{
    ModelController,
    embeddings::check_library_wide_access,
    error::{Error, Result},
    users::ConnectedUser,
};
use crate::routes::sse::SseEvent;

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
pub struct TagForInsert {
    pub id: String,
    pub name: String,
    pub parent: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub alt: Option<Vec<String>>,
    pub thumb: Option<String>,
    pub params: Option<Value>,
    pub generated: bool,
    pub otherids: Option<OtherIds>,
}

impl Default for TagForInsert {
    fn default() -> Self {
        TagForInsert {
            id: nanoid!(), // Génère un ID aléatoire
            name: nanoid!(),
            parent: None,
            kind: None,
            alt: None,
            thumb: None,
            params: None,
            generated: false,
            otherids: None,
        }
    }
}

impl ModelController {
    pub async fn get_tags(
        &self,
        library_id: &str,
        query: TagQuery,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<Tag>> {
        if let Ok(key) = requesting_user.check_upload_key(library_id) {
            if !key.tags {
                return Err(crate::Error::Forbiden.into());
            }
        } else {
            requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        }
        let store = self.store.get_library_store(library_id)?;
        let tags = store.get_tags(query).await?;
        Ok(tags)
    }

    /// The tag of a model's prediction. Every AI tag carries its model's id
    /// (`<model>:<tag id>`) in its `otherids`, and a tag can carry several (two AI tags
    /// merged into one), so:
    /// 1. the tag whose `otherids` hold the id comes first, wherever it is: an AI tag, or
    ///    a tag of the user's an AI tag was merged into (a merge copies the `otherids`);
    /// 2. else the tag whose name or alternative name is the id, exactly (ids were written
    ///    among alternative names before): the id moves to its `otherids`;
    /// 3. else the tag at `ai/<name>` (a custom model) or `ai/<folder>/<name>` (a
    ///    built-in model, `folder` its id), made with the id, or given it when it was made
    ///    before ids were written. A folder found there (a tag with child tags, such as
    ///    another model's `ai/wd-v3`) is no AI tag: `None`, the prediction skipped.
    ///
    /// One call at a time per library, so two medias tagged at once never make the same
    /// tag or folder twice.
    pub async fn get_ai_tag(
        &self,
        library_id: &str,
        tag: PredictionTag,
        folder: Option<&str>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<Tag>> {
        // A share link to one file never changes the library's tags.
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let lock = self.ai_tag_lock(library_id).await;
        let _guard = lock.lock().await;
        let store = self.store.get_library_store(library_id)?;
        if let Some(found) = store
            .get_tag_by_otherids(OtherIds(vec![tag.id.clone()]))
            .await?
        {
            return Ok(Some(found));
        }
        // The lookup is case-insensitive: only the id itself counts.
        let named_by_id = self
            .get_tag_by_names(library_id, vec![tag.id.clone()], requesting_user)
            .await?
            .filter(|found| {
                found.name == tag.id || found.alt.iter().flatten().any(|alt| alt == &tag.id)
            });
        if let Some(found) = named_by_id {
            return self.give_ai_id(library_id, found, tag.id).await.map(Some);
        }
        let mut path = vec!["ai"];
        path.extend(folder);
        path.push(&tag.name);
        let found = self
            .get_or_create_path(
                library_id,
                path,
                TagForAdd {
                    alt: Some(tag.alts.clone()),
                    otherids: Some(OtherIds(vec![tag.id.clone()])),
                    generated: true,
                    ..Default::default()
                },
                requesting_user,
            )
            .await?;
        let has_id = found
            .otherids
            .as_ref()
            .is_some_and(|ids| ids.as_slice().contains(&tag.id));
        if has_id {
            return Ok(Some(found));
        }
        if store.tag_has_children(&found.id).await? {
            log_info(
                LogServiceType::Other,
                format!(
                    "AI tag {} ({}) skipped: the tag at its path, {}{}, is a folder",
                    tag.id, tag.name, found.path, found.name
                ),
            );
            return Ok(None);
        }
        // An AI tag made before ids were written: given its id, so it is found by it
        // once merged.
        self.give_ai_id(library_id, found, tag.id).await.map(Some)
    }

    /// The lock of `get_ai_tag` for a library.
    pub(super) async fn ai_tag_lock(&self, library_id: &str) -> Arc<tokio::sync::Mutex<()>> {
        let mut locks = self.ai_tag_locks.write().await;
        locks.entry(library_id.to_string()).or_default().clone()
    }

    /// Appends an AI tag id to the tag's `otherids` (never replacing another id of the
    /// same model) and takes it out of its alternative names.
    async fn give_ai_id(&self, library_id: &str, found: Tag, ai_id: String) -> RsResult<Tag> {
        let store = self.store.get_library_store(library_id)?;
        let in_alts: Vec<String> = found
            .alt
            .iter()
            .flatten()
            .filter(|alt| alt.eq_ignore_ascii_case(&ai_id))
            .cloned()
            .collect();
        store
            .update_tag(
                &found.id,
                TagForUpdate {
                    add_otherids: Some(vec![ai_id]),
                    remove_alts: (!in_alts.is_empty()).then_some(in_alts),
                    generated: Some(found.generated),
                    ..Default::default()
                },
            )
            .await?;
        let updated = store
            .get_tag(&found.id)
            .await?
            .ok_or(SourcesError::UnableToFindTag(
                library_id.to_string(),
                found.id.clone(),
                "get_ai_tag".to_string(),
            ))?;
        self.send_tags(TagMessage {
            library: library_id.to_string(),
            tags: vec![TagWithAction {
                tag: updated.clone(),
                action: ElementAction::Updated,
            }],
        });
        Ok(updated)
    }

    pub async fn add_imported_tag(
        &self,
        library_id: &str,
        mut tag: TagForAdd,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Tag> {
        tag.generated = true;
        // A share link to one file never changes the library's tags.
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let tag = self
            .get_or_create_path(
                library_id,
                vec!["imported", &tag.name.clone()],
                tag,
                &requesting_user,
            )
            .await?;

        Ok(tag)
    }

    pub async fn get_tag_by_names(
        &self,
        library_id: &str,
        names: Vec<String>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<Tag>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let store = self.store.get_library_store(library_id)?;
        for name in names {
            let tag = store
                .get_tags(TagQuery::new_with_name(&name))
                .await?
                .into_iter()
                .nth(0);
            if let Some(tag) = tag {
                return Ok(Some(tag));
            }
        }

        Ok(None)
    }

    /// Finds a tag by trying in order:
    /// 1. Exact ID match         → `conf: None`     (treated as 100 by consumers)
    /// 2. OtherIds overlap       → `conf: None`     (treated as 100 by consumers)
    /// 3. Name / alt-name match  → `conf: Some(80)`
    ///
    /// Returns a `MediaItemReference` so the caller gets both the resolved ID and the
    /// confidence derived from the match method, ready to insert into a mapping table.
    pub async fn get_tag_by_external_id(
        &self,
        library_id: &str,
        id: &str,
        names: Vec<String>,
        otherids: Option<OtherIds>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<MediaItemReference>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let store = self.store.get_library_store(library_id)?;

        // 1. Exact ID
        if let Some(tag) = store.get_tag(id).await? {
            return Ok(Some(MediaItemReference {
                id: tag.id,
                conf: None,
                model: None,
            }));
        }

        // 2. OtherIds overlap
        if let Some(ids) = otherids {
            if !ids.0.is_empty() {
                if let Some(tag) = store.get_tag_by_otherids(ids).await? {
                    return Ok(Some(MediaItemReference {
                        id: tag.id,
                        conf: None,
                        model: None,
                    }));
                }
            }
        }

        // 3. Name / alt match (least specific)
        for name in &names {
            if let Some(tag) = store
                .get_tags(TagQuery::new_with_name(name))
                .await?
                .into_iter()
                .next()
            {
                return Ok(Some(MediaItemReference {
                    id: tag.id,
                    conf: Some(80),
                    model: None,
                }));
            }
        }

        Ok(None)
    }

    pub async fn get_tag_by_name(
        &self,
        library_id: &str,
        name: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<Tag>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let store = self.store.get_library_store(library_id)?;
        let tag = store
            .get_tags(TagQuery::new_with_name(name))
            .await?
            .into_iter()
            .nth(0);
        Ok(tag)
    }

    pub async fn get_or_create_path(
        &self,
        library_id: &str,
        mut path: Vec<&str>,
        template: TagForAdd,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Tag> {
        // A share link to one file never changes the library's tags.
        check_library_wide_access(requesting_user)?;
        // It may create tags: a writer's.
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let path_string = path.join("/");
        let tag_by_path = self
            .get_tags(
                &library_id,
                TagQuery::new_with_path(path_string),
                &requesting_user,
            )
            .await?
            .into_iter()
            .nth(0);
        if let Some(tag) = tag_by_path {
            return Ok(tag);
        }
        let mut parent: Option<Tag> = None;

        let last_element = path
            .pop()
            .ok_or(Error::ServiceError("Empty path".into(), None))?;

        for element in path {
            let previous_parent = parent.as_ref().and_then(|t| Some(t.id.clone()));

            // A folder by its name only (never an alternative name), a root tag first:
            // `ai` finds the root `AI`, never a tag named `ai` elsewhere.
            let folder = self
                .store
                .get_library_store(library_id)?
                .get_child_tag_by_name(previous_parent.clone(), element)
                .await?;
            parent = if let Some(parent) = folder {
                Some(parent.clone())
            } else {
                let new_tag = self
                    .add_tag(
                        &library_id,
                        // A folder: the alternative names are the last element's.
                        TagForAdd {
                            name: element.to_string(),
                            parent: previous_parent,
                            generated: template.generated,
                            ..Default::default()
                        },
                        &requesting_user,
                    )
                    .await?;
                Some(new_tag)
            }
        }

        let mut all_names = template.alt.clone().unwrap_or(vec![]);
        all_names.insert(0, last_element.to_string());

        let parent_id = parent.as_ref().map(|t| t.id.clone());
        for name in all_names {
            // `get_tags` sets no parent condition for `None`: checked here.
            let tag_by_name_and_parent = self
                .get_tags(
                    &library_id,
                    TagQuery::new_with_name_and_parent(&name, parent_id.clone()),
                    &requesting_user,
                )
                .await?
                .into_iter()
                .find(|tag| tag.parent == parent_id);
            if let Some(tag) = tag_by_name_and_parent {
                return Ok(tag);
            }
        }

        let result_tag = self
            .add_tag(
                &library_id,
                TagForAdd {
                    name: last_element.to_string(),
                    parent: parent.and_then(|t| Some(t.id.clone())),
                    generated: template.generated,
                    alt: template.alt.clone(),
                    otherids: template.otherids.clone(),
                    ..Default::default()
                },
                &requesting_user,
            )
            .await?;

        Ok(result_tag)
    }

    pub fn fill_tags_paths(
        current_parent: Option<String>,
        current_path: &str,
        list: &Vec<Tag>,
    ) -> Vec<Tag> {
        let mut output: Vec<Tag> = Vec::new();
        let elements = list
            .clone()
            .into_iter()
            .filter(|x| x.parent == current_parent)
            .collect::<Vec<Tag>>();
        let remaining_list = list
            .clone()
            .into_iter()
            .filter(|x| x.parent != current_parent)
            .collect::<Vec<Tag>>();
        for mut element in elements {
            element.path = current_path.to_string();
            output.push(element.clone());
            let mut sub_outout = ModelController::fill_tags_paths(
                Some(element.id),
                &format!("{}{}/", &current_path, &element.name),
                &remaining_list,
            );
            output.append(&mut sub_outout);
        }
        output
    }

    pub async fn get_tag(
        &self,
        library_id: &str,
        tag_id: String,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Option<Tag>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        let store = self.store.get_library_store(library_id)?;
        let tag = store.get_tag(&tag_id).await?;
        Ok(tag)
    }

    pub async fn update_tag(
        &self,
        library_id: &str,
        tag_id: String,
        update: TagForUpdate,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Tag> {
        // A share link to one file never changes the library's tags.
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        let store = self.store.get_library_store(library_id)?;
        let holders = store.update_tag(&tag_id, update.clone()).await?;
        let tag = store
            .get_tag(&tag_id)
            .await?
            .ok_or(SourcesError::UnableToFindTag(
                library_id.to_string(),
                tag_id.to_string(),
                "update_tag".to_string(),
            ))?;

        let mut all_updated = vec![tag.clone()];
        if update.name.is_some() || update.parent.is_some() || update.params.is_some() {
            let mut updated = store.get_tag_descendants(&tag.id).await?;
            all_updated.append(&mut updated);
        }
        self.send_tags(TagMessage {
            library: library_id.to_string(),
            tags: all_updated
                .iter()
                .map(|t| TagWithAction {
                    action: ElementAction::Updated,
                    tag: t.clone(),
                })
                .collect(),
        });
        self.tell_tag_holders(library_id, holders);
        Ok(tag)
    }

    /// In the background: `people`, `medias` and `books` events (`Updated`) with what had
    /// a tag whose relations moved to another.
    fn tell_tag_holders(
        &self,
        library_id: &str,
        holders: super::store::sql::library::tags::TagHolders,
    ) {
        if holders.people.is_empty() && holders.medias.is_empty() && holders.books.is_empty() {
            return;
        }
        let (mc, library) = (self.clone(), library_id.to_string());
        tokio::spawn(async move {
            mc.send_people_update_events(&library, &holders.people)
                .await;
            mc.send_media_update_events(&library, &holders.medias, &ConnectedUser::ServerAdmin)
                .await;
            mc.send_book_update_events(&library, &holders.books).await;
        });
    }

    /// Merges the tag `old_id` into `into` (a person's request, the tags route). Holds
    /// the library's tagging write gate (write), then its `get_ai_tag` lock, always in
    /// that order: no model writes its tags, makes a tag, nor has its tags removed,
    /// moved or copied meanwhile.
    pub async fn merge_tag(
        &self,
        library_id: &str,
        old_id: String,
        into: String,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Tag> {
        // A share link to one file never changes the library's tags.
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        let gate = self.tagging_write_gate(library_id).await;
        let _writing = gate.write().await;
        let lock = self.ai_tag_lock(library_id).await;
        let _guard = lock.lock().await;
        self.merge_tag_locked(library_id, old_id, into, requesting_user)
            .await
    }

    /// [`Self::merge_tag`] for a caller already holding the gate and the lock (moving a
    /// model's id, copying another model's choices). The store writes the whole merge
    /// in one transaction (`SqliteLibraryStore::merge_tag`). Merges are a person's
    /// requests: the tag receiving one is theirs, no longer generated, as after an edit.
    /// Removing a model's tags keeps it.
    pub(super) async fn merge_tag_locked(
        &self,
        library_id: &str,
        old_id: String,
        into: String,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Tag> {
        // A share link to one file never changes the library's tags.
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        let store = self.store.get_library_store(library_id)?;
        let merged = store.merge_tag(&old_id, &into).await?;
        self.add_deleted(library_id, RsDeleted::tag(old_id.clone()), requesting_user)
            .await?;
        self.send_tags(TagMessage {
            library: library_id.to_string(),
            tags: merged
                .deleted
                .iter()
                .map(|tag| TagWithAction {
                    action: ElementAction::Deleted,
                    tag: tag.clone(),
                })
                .collect(),
        });
        let new_tag = self
            .get_tag(library_id, into.clone(), requesting_user)
            .await?
            .ok_or(Error::TagNotFound(into))?;
        // The target, then the merged tag's descendants now under it.
        let updated: Vec<TagWithAction> = std::iter::once(new_tag.clone())
            .chain(merged.moved.iter().cloned())
            .map(|tag| TagWithAction {
                tag,
                action: ElementAction::Updated,
            })
            .collect();
        for tags in updated.chunks(super::tagging::ITEMS_AN_EVENT) {
            self.send_tags(TagMessage {
                library: library_id.to_string(),
                tags: tags.to_vec(),
            });
        }
        // What had the merged tag has the target now.
        self.tell_tag_holders(library_id, merged.holders);
        Ok(new_tag)
    }

    /// `books` events (`Updated`) with `book_ids`, up to 100 books each, each read just
    /// before its event.
    async fn send_book_update_events(&self, library_id: &str, book_ids: &[String]) {
        let Ok(store) = self.store.get_library_store(library_id) else {
            return;
        };
        for ids in book_ids.chunks(super::tagging::ITEMS_AN_EVENT) {
            let mut books = Vec::new();
            for id in ids {
                match store.get_book(id).await {
                    Ok(Some(book)) => books.push(BookWithAction {
                        action: ElementAction::Updated,
                        book,
                    }),
                    Ok(None) => {}
                    Err(error) => log_error(
                        LogServiceType::Other,
                        format!("Unable to read book {id} for its event: {error:#}"),
                    ),
                }
            }
            if !books.is_empty() {
                self.send_book(BooksMessage {
                    library: library_id.to_string(),
                    books,
                })
                .await;
            }
        }
    }

    pub fn send_tags(&self, message: TagMessage) {
        self.broadcast_sse(SseEvent::Tags(message));
    }

    pub async fn add_tag(
        &self,
        library_id: &str,
        new_tag: TagForAdd,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Tag> {
        // A share link to one file never changes the library's tags.
        check_library_wide_access(requesting_user)?;
        if let Ok(key) = requesting_user.check_upload_key(library_id) {
            if !key.tags {
                return Err(crate::Error::Forbiden.into());
            }
        } else {
            requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        }
        let store = self.store.get_library_store(library_id)?;
        let backup = TagForInsert {
            id: nanoid!(),
            name: new_tag.name,
            parent: new_tag.parent,
            kind: new_tag.kind,
            alt: new_tag.alt,
            thumb: new_tag.thumb,
            params: new_tag.params,
            generated: new_tag.generated,
            otherids: new_tag.otherids,
        };
        store.add_tag(backup.clone()).await?;
        let new_tag = self
            .get_tag(library_id, backup.id.clone(), requesting_user)
            .await?
            .ok_or(SourcesError::UnableToFindTag(
                library_id.to_string(),
                backup.id,
                "add_tag".to_string(),
            ))?;
        self.send_tags(TagMessage {
            library: library_id.to_string(),
            tags: vec![TagWithAction {
                tag: new_tag.clone(),
                action: ElementAction::Added,
            }],
        });
        Ok(new_tag)
    }

    pub async fn remove_tag(
        &self,
        library_id: &str,
        tag_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Tag> {
        // A share link to one file never changes the library's tags.
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        let store = self.store.get_library_store(library_id)?;
        let existing = store
            .get_tag(tag_id)
            .await?
            .ok_or(SourcesError::UnableToFindTag(
                library_id.to_string(),
                tag_id.to_string(),
                "remove_tag".to_string(),
            ))?;

        // The tags deleted with it, by `parent` as the store finds them (never by path).
        let mut children = store.get_tag_descendants(tag_id).await?;
        children.push(existing.clone());
        store.remove_tag(tag_id.to_string()).await?;
        self.add_deleted(
            library_id,
            RsDeleted::tag(tag_id.to_owned()),
            requesting_user,
        )
        .await?;
        self.send_tags(TagMessage {
            library: library_id.to_string(),
            tags: children
                .iter()
                .map(|t| TagWithAction {
                    action: ElementAction::Deleted,
                    tag: t.clone(),
                })
                .collect(),
        });
        Ok(existing)
    }
}

#[cfg(test)]
mod ai_tag_tests {
    use rs_plugin_common_interfaces::domain::other_ids::OtherIds;

    use crate::{
        domain::tag::{Tag, TagForAdd, TagForUpdate},
        model::{ModelController, users::ConnectedUser},
        tools::tagging::PredictionTag,
    };

    const LIBRARY: &str = "photos";
    const ADMIN: ConnectedUser = ConnectedUser::ServerAdmin;

    fn prediction(id: &str, name: &str) -> PredictionTag {
        PredictionTag {
            id: id.to_string(),
            name: name.to_string(),
            alts: vec![format!("{name} alt")],
            ..Default::default()
        }
    }

    fn alts(tag: &Tag) -> Vec<String> {
        tag.alt.clone().unwrap_or_default()
    }

    fn ids(tag: &Tag) -> Vec<String> {
        tag.otherids.clone().unwrap_or_default().into_vec()
    }

    async fn all_tags(mc: &ModelController) -> Vec<Tag> {
        mc.get_tags(LIBRARY, Default::default(), &ADMIN)
            .await
            .unwrap()
    }

    async fn stored(mc: &ModelController, id: &str) -> Tag {
        mc.get_tag(LIBRARY, id.to_string(), &ADMIN)
            .await
            .unwrap()
            .unwrap()
    }

    async fn ai_tag(mc: &ModelController, id: &str, name: &str, folder: Option<&str>) -> Tag {
        mc.get_ai_tag(LIBRARY, prediction(id, name), folder, &ADMIN)
            .await
            .unwrap()
            .expect("an AI tag")
    }

    async fn my_tag(mc: &ModelController, name: &str) -> Tag {
        mc.add_tag(
            LIBRARY,
            TagForAdd {
                name: name.into(),
                ..Default::default()
            },
            &ADMIN,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn a_new_ai_tag_carries_its_id_in_otherids() {
        let mc = ModelController::for_tests(LIBRARY).await;
        let tag = ai_tag(&mc, "wd-v1-4-tags:12", "dog", None).await;
        assert_eq!(tag.name, "dog");
        assert_eq!(tag.path, "/ai/");
        assert!(tag.generated);
        assert_eq!(alts(&tag), ["dog alt"]);
        assert_eq!(ids(&tag), ["wd-v1-4-tags:12"]);
        // Found again by its id.
        let again = ai_tag(&mc, "wd-v1-4-tags:12", "dog", None).await;
        assert_eq!(again.id, tag.id);
        // The `ai` folder carries none of its alternative names nor its id.
        let folder = all_tags(&mc)
            .await
            .into_iter()
            .find(|tag| tag.name == "ai")
            .unwrap();
        assert!(alts(&folder).is_empty());
        assert!(ids(&folder).is_empty());
    }

    #[tokio::test]
    async fn an_ai_tag_is_found_by_its_otherids_wherever_it_is() {
        let mc = ModelController::for_tests(LIBRARY).await;
        let mine = mc
            .add_tag(
                LIBRARY,
                TagForAdd {
                    name: "Cat".into(),
                    otherids: Some(OtherIds(vec!["wd-v3:4".into()])),
                    ..Default::default()
                },
                &ADMIN,
            )
            .await
            .unwrap();
        let found = ai_tag(&mc, "wd-v3:4", "cat", Some("wd-v3")).await;
        assert_eq!(found.id, mine.id);
        // A longer id of the same model is another tag.
        let other = ai_tag(&mc, "wd-v3:42", "kitten", Some("wd-v3")).await;
        assert_ne!(other.id, mine.id);
        assert_eq!(ids(&stored(&mc, &mine.id).await), ["wd-v3:4"]);
    }

    #[tokio::test]
    async fn an_id_left_in_the_alternative_names_moves_to_otherids() {
        let mc = ModelController::for_tests(LIBRARY).await;
        // A tag of the user's an AI tag was merged into before ids moved to `otherids`.
        let mine = mc
            .add_tag(
                LIBRARY,
                TagForAdd {
                    name: "My dog".into(),
                    alt: Some(vec!["doggy".into(), "custom-model:7".into()]),
                    otherids: Some(OtherIds(vec!["@someone".into()])),
                    ..Default::default()
                },
                &ADMIN,
            )
            .await
            .unwrap();
        let found = ai_tag(&mc, "custom-model:7", "dog", None).await;
        assert_eq!(found.id, mine.id);
        assert_eq!(alts(&found), ["doggy"]);
        assert_eq!(ids(&found), ["@someone", "custom-model:7"]);
        assert!(!found.generated);
        let stored = stored(&mc, &mine.id).await;
        assert_eq!(alts(&stored), ["doggy"]);
        assert_eq!(ids(&stored), ["@someone", "custom-model:7"]);
        // Next time by `otherids`.
        assert_eq!(ai_tag(&mc, "custom-model:7", "dog", None).await.id, mine.id);
    }

    #[tokio::test]
    async fn a_tag_merged_into_one_of_the_user_s_keeps_receiving_the_model_s_tag() {
        let mc = ModelController::for_tests(LIBRARY).await;
        let ai = ai_tag(&mc, "wd-v3:212816", "dog", Some("wd-v3")).await;
        let mine = my_tag(&mc, "My dog").await;
        mc.merge_tag(LIBRARY, ai.id.clone(), mine.id.clone(), &ADMIN)
            .await
            .unwrap();

        let found = ai_tag(&mc, "wd-v3:212816", "dog", Some("wd-v3")).await;
        assert_eq!(found.id, mine.id);
        assert_eq!(ids(&found), ["wd-v3:212816"]);
        assert!(!alts(&found).contains(&"wd-v3:212816".to_string()));
        assert!(
            !all_tags(&mc).await.iter().any(|tag| tag.name == "dog"),
            "no new ai tag"
        );
    }

    #[tokio::test]
    async fn two_ids_of_one_model_merged_into_one_tag_are_both_found() {
        let mc = ModelController::for_tests(LIBRARY).await;
        let dog = ai_tag(&mc, "wd-v3:1", "dog", Some("wd-v3")).await;
        let puppy = ai_tag(&mc, "wd-v3:2", "puppy", Some("wd-v3")).await;
        let mine = my_tag(&mc, "Dog").await;
        mc.merge_tag(LIBRARY, dog.id, mine.id.clone(), &ADMIN)
            .await
            .unwrap();
        mc.merge_tag(LIBRARY, puppy.id, mine.id.clone(), &ADMIN)
            .await
            .unwrap();
        assert_eq!(ids(&stored(&mc, &mine.id).await), ["wd-v3:1", "wd-v3:2"]);
        assert_eq!(
            ai_tag(&mc, "wd-v3:1", "dog", Some("wd-v3")).await.id,
            mine.id
        );
        assert_eq!(
            ai_tag(&mc, "wd-v3:2", "puppy", Some("wd-v3")).await.id,
            mine.id
        );
        // Merging a tag whose id the target already holds adds it once.
        let again = mc
            .add_tag(
                LIBRARY,
                TagForAdd {
                    name: "Dog copy".into(),
                    otherids: Some(OtherIds(vec!["wd-v3:2".into(), "wd-v3:3".into()])),
                    ..Default::default()
                },
                &ADMIN,
            )
            .await
            .unwrap();
        mc.merge_tag(LIBRARY, again.id, mine.id.clone(), &ADMIN)
            .await
            .unwrap();
        assert_eq!(
            ids(&stored(&mc, &mine.id).await),
            ["wd-v3:1", "wd-v3:2", "wd-v3:3"]
        );
    }

    #[tokio::test]
    async fn an_ai_tag_without_its_id_is_given_it() {
        let mc = ModelController::for_tests(LIBRARY).await;
        // Made before ids were written: `ai/dog` with its alternative names only.
        let old = mc
            .get_or_create_path(
                LIBRARY,
                vec!["ai", "dog"],
                TagForAdd {
                    alt: Some(vec!["dog alt".into()]),
                    generated: true,
                    ..Default::default()
                },
                &ADMIN,
            )
            .await
            .unwrap();
        assert_eq!(alts(&old), ["dog alt"]);
        assert!(ids(&old).is_empty());

        let tag = ai_tag(&mc, "wd-v1-4-tags:12", "dog", None).await;
        assert_eq!(tag.id, old.id);
        assert_eq!(alts(&tag), ["dog alt"]);
        assert_eq!(ids(&tag), ["wd-v1-4-tags:12"]);
        assert!(tag.generated, "still an AI tag");
        let stored = stored(&mc, &old.id).await;
        assert_eq!(ids(&stored), ["wd-v1-4-tags:12"]);
    }

    #[tokio::test]
    async fn each_builtin_model_has_its_folder_and_custom_models_none() {
        let mc = ModelController::for_tests(LIBRARY).await;
        let wd = ai_tag(&mc, "wd-v3:212816", "dog", Some("wd-v3")).await;
        let ram = ai_tag(&mc, "ram-plus:17", "dog", Some("ram-plus")).await;
        let custom = ai_tag(&mc, "wd-v1-4-tags:12", "dog", None).await;
        assert_eq!(wd.path, "/ai/wd-v3/");
        assert_eq!(ram.path, "/ai/ram-plus/");
        assert_eq!(custom.path, "/ai/");
        // Three tags: two models never share one by name.
        assert_ne!(wd.id, ram.id);
        assert_ne!(wd.id, custom.id);
        assert_eq!(ids(&ram), ["ram-plus:17"]);
        for folder in all_tags(&mc)
            .await
            .iter()
            .filter(|tag| ["ai", "wd-v3", "ram-plus"].contains(&tag.name.as_str()))
        {
            assert!(alts(folder).is_empty(), "{folder:?}");
            assert!(ids(folder).is_empty(), "{folder:?}");
        }
    }

    #[tokio::test]
    async fn plugin_ids_in_otherids_work_as_before() {
        let mc = ModelController::for_tests(LIBRARY).await;
        let tag = mc
            .add_tag(
                LIBRARY,
                TagForAdd {
                    name: "Drama".into(),
                    otherids: Some(OtherIds(vec!["tmdb:18".into()])),
                    ..Default::default()
                },
                &ADMIN,
            )
            .await
            .unwrap();
        let found = mc
            .get_tag_by_external_id(
                LIBRARY,
                "unknown",
                vec![],
                Some(OtherIds(vec!["tmdb:18".into()])),
                &ADMIN,
            )
            .await
            .unwrap()
            .unwrap();
        assert_eq!(found.id, tag.id);
        assert_eq!(found.conf, None);
        // `otherids` replaced through an update, as before: the old entries gone.
        mc.update_tag(
            LIBRARY,
            tag.id.clone(),
            TagForUpdate {
                otherids: Some(OtherIds(vec!["tmdb:19".into(), "imdb:tt1".into()])),
                ..Default::default()
            },
            &ADMIN,
        )
        .await
        .unwrap();
        assert_eq!(ids(&stored(&mc, &tag.id).await), ["tmdb:19", "imdb:tt1"]);
        let by_external_id = |id: &'static str| {
            let mc = mc.clone();
            async move {
                mc.get_tag_by_external_id(
                    LIBRARY,
                    "unknown",
                    vec![],
                    Some(OtherIds(vec![id.into()])),
                    &ADMIN,
                )
                .await
                .unwrap()
                .map(|found| found.id)
            }
        };
        assert_eq!(by_external_id("tmdb:18").await, None, "replaced");
        assert_eq!(by_external_id("imdb:tt1").await, Some(tag.id.clone()));
        // And added to, as before.
        mc.update_tag(
            LIBRARY,
            tag.id.clone(),
            TagForUpdate {
                add_otherids: Some(vec!["trakt:drama".into()]),
                ..Default::default()
            },
            &ADMIN,
        )
        .await
        .unwrap();
        assert_eq!(
            ids(&stored(&mc, &tag.id).await),
            ["tmdb:19", "imdb:tt1", "trakt:drama"]
        );
        // An AI tag lookup leaves it alone.
        let ai = ai_tag(&mc, "wd-v3:9", "drama", Some("wd-v3")).await;
        assert_ne!(ai.id, tag.id);
        assert_eq!(
            ids(&stored(&mc, &tag.id).await),
            ["tmdb:19", "imdb:tt1", "trakt:drama"]
        );
    }

    async fn child(mc: &ModelController, name: &str, parent: Option<&str>, alt: &[&str]) -> Tag {
        mc.add_tag(
            LIBRARY,
            TagForAdd {
                name: name.into(),
                parent: parent.map(str::to_string),
                alt: (!alt.is_empty()).then(|| alt.iter().map(|a| a.to_string()).collect()),
                ..Default::default()
            },
            &ADMIN,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn path_folders_are_found_by_name_only_and_from_the_root() {
        let mc = ModelController::for_tests(LIBRARY).await;
        // Tags that are not the `ai` folder: one elsewhere named "ai", a root tag whose
        // alternative name is "AI".
        let topics = child(&mc, "Topics", None, &[]).await;
        let nested_ai = child(&mc, "ai", Some(&topics.id), &[]).await;
        let other_root = child(&mc, "Artificial", None, &["AI"]).await;
        // The user's root folder, named `AI`.
        let root_ai = child(&mc, "AI", None, &[]).await;

        // A custom model's leaf tag named "ai" goes under the root `AI`.
        let leaf_ai = ai_tag(&mc, "custom-model:1", "ai", None).await;
        assert_eq!(leaf_ai.parent.as_deref(), Some(root_ai.id.as_str()));
        assert_eq!(leaf_ai.path, "/AI/");
        // The next tags still go under the root `AI`, never under the leaf "ai".
        let dog = ai_tag(&mc, "custom-model:2", "dog", None).await;
        assert_eq!(dog.parent.as_deref(), Some(root_ai.id.as_str()));
        let wd = ai_tag(&mc, "wd-v3:3", "cat", Some("wd-v3")).await;
        assert_eq!(wd.path, "/AI/wd-v3/");
        for tag in [&nested_ai, &other_root] {
            assert!(
                !all_tags(&mc)
                    .await
                    .iter()
                    .any(|t| t.parent.as_deref() == Some(tag.id.as_str())),
                "nothing under {tag:?}"
            );
        }
        let ai_folders = all_tags(&mc)
            .await
            .into_iter()
            .filter(|t| t.name.eq_ignore_ascii_case("ai") && t.parent.is_none())
            .count();
        assert_eq!(ai_folders, 1, "no second root folder");
    }

    #[tokio::test]
    async fn medias_tagged_at_once_make_each_ai_tag_and_folder_once() {
        let mc = ModelController::for_tests(LIBRARY).await;
        let calls = (0..8).map(|i| {
            let mc = mc.clone();
            async move {
                let (id, name) = if i % 2 == 0 {
                    ("wd-v3:1", "dog")
                } else {
                    ("wd-v3:2", "cat")
                };
                mc.get_ai_tag(LIBRARY, prediction(id, name), Some("wd-v3"), &ADMIN)
                    .await
                    .unwrap()
                    .unwrap()
                    .id
            }
        });
        let found = futures::future::join_all(calls).await;
        let tags = all_tags(&mc).await;
        for name in ["ai", "wd-v3", "dog", "cat"] {
            assert_eq!(
                tags.iter().filter(|t| t.name == name).count(),
                1,
                "{name}: {tags:?}"
            );
        }
        assert!(found.iter().step_by(2).all(|id| id == &found[0]));
        assert!(found.iter().skip(1).step_by(2).all(|id| id == &found[1]));
    }

    #[tokio::test]
    async fn an_id_among_alternative_names_is_matched_exactly() {
        let mc = ModelController::for_tests(LIBRARY).await;
        // `_` is no wildcard, and the case counts.
        let dashed = child(&mc, "Dashed", None, &["my-model:1"]).await;
        let upper = child(&mc, "Upper", None, &["MY_MODEL:2"]).await;
        let first = ai_tag(&mc, "my_model:1", "dog", None).await;
        assert_ne!(first.id, dashed.id);
        assert_eq!(first.path, "/ai/");
        let second = ai_tag(&mc, "my_model:2", "cat", None).await;
        assert_ne!(second.id, upper.id);
        for (tag, alt) in [(&dashed, "my-model:1"), (&upper, "MY_MODEL:2")] {
            let stored = stored(&mc, &tag.id).await;
            assert_eq!(alts(&stored), [alt]);
            assert!(ids(&stored).is_empty());
        }
    }

    #[tokio::test]
    async fn a_folder_at_the_path_is_never_an_ai_tag() {
        let mc = ModelController::for_tests(LIBRARY).await;
        ai_tag(&mc, "wd-v3:1", "dog", Some("wd-v3")).await;
        // A custom model's tag named like the built-in model's folder: skipped.
        let found = mc
            .get_ai_tag(LIBRARY, prediction("custom-model:5", "wd-v3"), None, &ADMIN)
            .await
            .unwrap();
        assert!(found.is_none(), "{found:?}");
        let folder = all_tags(&mc)
            .await
            .into_iter()
            .find(|t| t.name == "wd-v3")
            .unwrap();
        assert!(ids(&folder).is_empty());
        assert!(alts(&folder).is_empty());
        // The model's other tags are still made.
        let leaf = ai_tag(&mc, "custom-model:6", "dog", None).await;
        assert_eq!(leaf.path, "/ai/");
    }

    #[tokio::test]
    async fn an_update_without_generated_keeps_it() {
        let mc = ModelController::for_tests(LIBRARY).await;
        let dog = ai_tag(&mc, "wd-v3:1", "dog", Some("wd-v3")).await;
        let cat = ai_tag(&mc, "wd-v3:3", "cat", Some("wd-v3")).await;
        // A store update leaving it out keeps it (giving an id, an alternative name).
        mc.store
            .get_library_store(LIBRARY)
            .unwrap()
            .update_tag(
                &cat.id,
                TagForUpdate {
                    add_alts: Some(vec!["kitty".into()]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let cat = mc.get_tag(LIBRARY, cat.id, &ADMIN).await.unwrap().unwrap();
        assert!(cat.generated);
        // So does any update leaving it out; one setting it changes it.
        let renamed = mc
            .update_tag(
                LIBRARY,
                dog.id.clone(),
                TagForUpdate {
                    name: Some("doggo".into()),
                    ..Default::default()
                },
                &ADMIN,
            )
            .await
            .unwrap();
        assert!(renamed.generated);
        let adopted = mc
            .update_tag(
                LIBRARY,
                dog.id.clone(),
                TagForUpdate {
                    generated: Some(false),
                    ..Default::default()
                },
                &ADMIN,
            )
            .await
            .unwrap();
        assert!(!adopted.generated);
    }

    #[tokio::test]
    async fn a_tag_receiving_a_merge_is_no_longer_generated() {
        let mc = ModelController::for_tests(LIBRARY).await;
        let dog = ai_tag(&mc, "wd-v3:1", "dog", Some("wd-v3")).await;
        let puppy = ai_tag(&mc, "wd-v3:2", "puppy", Some("wd-v3")).await;
        let merged = mc
            .merge_tag(LIBRARY, puppy.id, dog.id.clone(), &ADMIN)
            .await
            .unwrap();
        // A person merged into it: theirs, with both ids.
        assert!(!merged.generated);
        assert_eq!(ids(&merged), ["wd-v3:1", "wd-v3:2"]);
    }

    #[tokio::test]
    async fn an_id_moved_out_of_the_last_alternative_name_leaves_none() {
        let mc = ModelController::for_tests(LIBRARY).await;
        let tag = child(&mc, "My cat", None, &["custom-model:7"]).await;
        let found = ai_tag(&mc, "custom-model:7", "cat", None).await;
        assert_eq!(found.id, tag.id);
        assert_eq!(found.alt, None, "NULL, not an empty string");
        assert_eq!(ids(&found), ["custom-model:7"]);
    }

    #[tokio::test]
    async fn a_merge_into_itself_or_its_descendants_is_refused() {
        let mc = ModelController::for_tests(LIBRARY).await;
        let animals = my_tag(&mc, "Animals").await;
        let dog = mc
            .add_tag(
                LIBRARY,
                TagForAdd {
                    name: "Dog".into(),
                    parent: Some(animals.id.clone()),
                    ..Default::default()
                },
                &ADMIN,
            )
            .await
            .unwrap();
        let puppy = mc
            .add_tag(
                LIBRARY,
                TagForAdd {
                    name: "Puppy".into(),
                    parent: Some(dog.id.clone()),
                    ..Default::default()
                },
                &ADMIN,
            )
            .await
            .unwrap();
        for into in [&animals.id, &dog.id, &puppy.id] {
            let refused = mc
                .merge_tag(LIBRARY, animals.id.clone(), into.clone(), &ADMIN)
                .await;
            assert!(
                matches!(
                    refused,
                    Err(crate::error::RsError::Model(
                        crate::model::error::Error::InvalidIdForAction(..)
                    ))
                ),
                "{into}: {refused:?}"
            );
        }
        // Nothing written.
        assert_eq!(all_tags(&mc).await.len(), 3);
        assert_eq!(stored(&mc, &animals.id).await, animals);
        // A tag that does not exist is named.
        let missing = mc
            .merge_tag(LIBRARY, dog.id.clone(), "nope".into(), &ADMIN)
            .await;
        assert!(matches!(
            missing,
            Err(crate::error::RsError::Model(
                crate::model::error::Error::TagNotFound(id)
            )) if id == "nope"
        ));
    }

    #[tokio::test]
    async fn a_merge_waits_for_the_writes_of_the_models() {
        let mc = ModelController::for_tests(LIBRARY).await;
        let dog = ai_tag(&mc, "wd-v3:1", "dog", None).await;
        let mine = my_tag(&mc, "Mine").await;
        let gate = mc.tagging_write_gate(LIBRARY).await;
        let writing = gate.read().await;
        let merging = {
            let (mc, dog, mine) = (mc.clone(), dog.id.clone(), mine.id.clone());
            tokio::spawn(async move { mc.merge_tag(LIBRARY, dog, mine, &ADMIN).await })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!merging.is_finished());
        assert!(all_tags(&mc).await.iter().any(|tag| tag.id == dog.id));
        drop(writing);
        merging.await.unwrap().unwrap();
        assert_eq!(ids(&stored(&mc, &mine.id).await), ["wd-v3:1"]);
    }

    #[tokio::test]
    async fn merges_tell_the_people_whose_tags_changed() {
        use crate::{domain::people::PersonForAdd, routes::sse::SseEvent};

        async fn told(
            events: &mut tokio::sync::broadcast::Receiver<SseEvent>,
            id: &str,
        ) -> Vec<String> {
            let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
            loop {
                let event = tokio::time::timeout_at(deadline, events.recv())
                    .await
                    .expect("the person's event")
                    .unwrap();
                if let SseEvent::People(message) = event {
                    if message.people[0].person.id == id {
                        return message.people[0].person.tags.clone().unwrap_or_default();
                    }
                }
            }
        }

        let mc = ModelController::for_tests(LIBRARY).await;
        let old = my_tag(&mc, "Old").await;
        let mine = my_tag(&mc, "Mine").await;
        let mut people = Vec::new();
        for (name, tags) in [("Alice", Some(vec![old.id.clone()])), ("Bob", None)] {
            let person = PersonForAdd {
                name: name.into(),
                tags,
                ..Default::default()
            };
            people.push(mc.add_pesron(LIBRARY, person, &ADMIN).await.unwrap());
        }
        assert_eq!(people[0].tags, Some(vec![old.id.clone()]));

        let mut events = mc.sse_tx.subscribe();
        mc.merge_tag(LIBRARY, old.id.clone(), mine.id.clone(), &ADMIN)
            .await
            .unwrap();
        assert_eq!(told(&mut events, &people[0].id).await, [mine.id.clone()]);

        // Relations moved by an edit of the tag tell the same.
        let other = my_tag(&mc, "Other").await;
        for (from, into) in [(&mine, &other), (&other, &mine)] {
            let update = TagForUpdate {
                migrate_to: Some(into.id.clone()),
                ..Default::default()
            };
            mc.update_tag(LIBRARY, from.id.clone(), update, &ADMIN)
                .await
                .unwrap();
            assert_eq!(told(&mut events, &people[0].id).await, [into.id.clone()]);
        }

        mc.merge_people(LIBRARY, &people[0].id, &people[1].id, &ADMIN)
            .await
            .unwrap();
        assert_eq!(told(&mut events, &people[1].id).await, [mine.id.clone()]);
    }

    #[tokio::test]
    async fn who_may_change_people_and_their_tags() {
        use crate::{
            domain::people::{PersonForAdd, PersonForUpdate},
            error::RsError,
            model::error::Error as ModelError,
            tools::auth::{ClaimsLocal, ClaimsLocalType},
        };

        let mc = ModelController::for_tests(LIBRARY).await;
        let mine = my_tag(&mc, "Mine").await;
        let named = |name: &str| PersonForAdd {
            name: name.into(),
            tags: Some(vec![mine.id.clone()]),
            ..Default::default()
        };
        let tagged = || PersonForUpdate {
            remove_tags: Some(vec![mine.id.clone()]),
            add_alts: Some(vec!["Al".into()]),
            ..Default::default()
        };
        let alice = mc
            .add_pesron(LIBRARY, named("Alice"), &ADMIN)
            .await
            .unwrap();

        // An upload key adds a person and names, never tags.
        let key = ConnectedUser::UploadKey(crate::model::users::UploadKey {
            id: "key".into(),
            library: LIBRARY.into(),
            expiry: None,
            tags: false,
            people: true,
        });
        let bob = mc.add_pesron(LIBRARY, named("Bob"), &key).await.unwrap();
        assert_eq!((bob.name.as_str(), bob.tags), ("Bob", None));
        let updated = mc
            .update_person(LIBRARY, alice.id.clone(), tagged(), &key)
            .await
            .unwrap();
        assert_eq!(updated.tags, Some(vec![mine.id.clone()]));
        assert_eq!(updated.alt, Some(vec!["Al".to_string()]));

        // A share link to one file changes nobody.
        let share = ConnectedUser::Share(ClaimsLocal {
            cr: "c".into(),
            kind: ClaimsLocalType::File(LIBRARY.into(), "media".into()),
            exp: u64::MAX,
        });
        fn refused<T>(result: Result<T, RsError>) -> bool {
            matches!(
                result,
                Err(RsError::Model(ModelError::ShareTokenInsufficient))
            )
        }
        assert!(matches!(
            mc.add_pesron(LIBRARY, named("New"), &share).await,
            Err(ModelError::ShareTokenInsufficient)
        ));
        assert!(refused(
            mc.update_person(LIBRARY, alice.id.clone(), tagged(), &share)
                .await
        ));
        assert!(refused(
            mc.merge_people(LIBRARY, &bob.id, &alice.id, &share).await
        ));
        assert!(refused(mc.remove_person(LIBRARY, &alice.id, &share).await));
    }

    #[tokio::test]
    async fn a_merge_tells_the_books_that_had_the_tag() {
        use crate::{domain::book::Book, routes::sse::SseEvent};

        let mc = ModelController::for_tests(LIBRARY).await;
        let old = my_tag(&mc, "Old").await;
        let mine = my_tag(&mc, "Mine").await;
        let store = mc.store.get_library_store(LIBRARY).unwrap();
        store
            .add_book(Book {
                id: "book".into(),
                name: "Book".into(),
                ..Default::default()
            })
            .await
            .unwrap();
        store.add_book_tag("book", &old.id, None).await.unwrap();
        let mut events = mc.sse_tx.subscribe();
        mc.merge_tag(LIBRARY, old.id.clone(), mine.id.clone(), &ADMIN)
            .await
            .unwrap();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let event = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("the book event")
                .unwrap();
            if let SseEvent::Books(message) = event {
                let book = &message.books[0];
                assert_eq!(book.book.item.id, "book");
                let tags = book
                    .book
                    .relations
                    .as_ref()
                    .and_then(|relations| relations.tags.clone())
                    .unwrap_or_default();
                assert!(tags.iter().any(|tag| tag.id == mine.id), "{tags:?}");
                break;
            }
        }
    }

    #[tokio::test]
    async fn a_merged_tags_children_move_under_the_target_with_their_relations() {
        use crate::{
            domain::media::{FileType, MediaForAdd, MediaForAddExt, MediaForUpdate},
            routes::sse::SseEvent,
        };
        use rs_plugin_common_interfaces::domain::media::MediaItemReference;

        let mc = ModelController::for_tests(LIBRARY).await;
        let child = async |name: &str, parent: &Tag| {
            mc.add_tag(
                LIBRARY,
                TagForAdd {
                    name: name.into(),
                    parent: Some(parent.id.clone()),
                    ..Default::default()
                },
                &ADMIN,
            )
            .await
            .unwrap()
        };
        let old = my_tag(&mc, "Old").await;
        let kid = child("Kid", &old).await;
        let grandkid = child("Grandkid", &kid).await;
        let mine = my_tag(&mc, "Mine").await;
        // The target already has a child of that name: both are kept.
        let own_kid = child("Kid", &mine).await;
        let store = mc.store.get_library_store(LIBRARY).unwrap();
        store
            .add_media(
                MediaForAdd {
                    name: "m.jpg".into(),
                    kind: FileType::Photo,
                    ..Default::default()
                }
                .into_insert_with_id("m".into()),
            )
            .await
            .unwrap();
        store
            .update_media(
                "m",
                MediaForUpdate {
                    add_tags: Some(vec![MediaItemReference {
                        id: grandkid.id.clone(),
                        ..Default::default()
                    }]),
                    ..Default::default()
                },
                None,
            )
            .await
            .unwrap();
        let mut events = mc.sse_tx.subscribe();
        mc.merge_tag(LIBRARY, old.id.clone(), mine.id.clone(), &ADMIN)
            .await
            .unwrap();

        let kid = stored(&mc, &kid.id).await;
        assert_eq!(
            (kid.parent.as_deref(), kid.path.as_str()),
            (Some(mine.id.as_str()), "/Mine/")
        );
        let grandkid = stored(&mc, &grandkid.id).await;
        assert_eq!(grandkid.path, "/Mine/Kid/");
        assert_eq!(stored(&mc, &own_kid.id).await.path, "/Mine/");
        // Its relations stay.
        let media = store.get_media("m", None).await.unwrap().unwrap();
        let tags = media.relations.unwrap().tags.unwrap();
        assert!(tags.iter().any(|tag| tag.id == grandkid.id));

        // Deleted: the merged tag alone; updated: the target and the tags moved.
        let (mut deleted, mut updated) = (Vec::new(), Vec::new());
        while let Ok(event) = events.try_recv() {
            if let SseEvent::Tags(message) = event {
                for tag in message.tags {
                    match tag.action {
                        crate::domain::ElementAction::Deleted => deleted.push(tag.tag.id),
                        crate::domain::ElementAction::Updated => updated.push(tag.tag.id),
                        _ => {}
                    }
                }
            }
        }
        assert_eq!(deleted, [old.id.clone()]);
        updated.sort();
        let mut expected = vec![mine.id.clone(), kid.id.clone(), grandkid.id.clone()];
        expected.sort();
        assert_eq!(updated, expected);
    }

    #[tokio::test]
    async fn a_share_link_to_one_file_never_changes_the_librarys_tags() {
        use crate::{
            error::RsError,
            model::error::Error as ModelError,
            tools::auth::{ClaimsLocal, ClaimsLocalType},
        };

        let mc = ModelController::for_tests(LIBRARY).await;
        let dog = my_tag(&mc, "Dog").await;
        let mine = my_tag(&mc, "Mine").await;
        let share = ConnectedUser::Share(ClaimsLocal {
            cr: "c".into(),
            kind: ClaimsLocalType::File(LIBRARY.into(), "media".into()),
            exp: u64::MAX,
        });
        fn refused<T>(result: Result<T, RsError>) -> bool {
            matches!(
                result,
                Err(RsError::Model(ModelError::ShareTokenInsufficient))
            )
        }
        assert!(refused(
            mc.add_tag(
                LIBRARY,
                TagForAdd {
                    name: "New".into(),
                    ..Default::default()
                },
                &share
            )
            .await
        ));
        assert!(refused(
            mc.update_tag(
                LIBRARY,
                dog.id.clone(),
                TagForUpdate {
                    name: Some("Cat".into()),
                    ..Default::default()
                },
                &share
            )
            .await
        ));
        assert!(refused(
            mc.merge_tag(LIBRARY, dog.id.clone(), mine.id.clone(), &share)
                .await
        ));
        assert!(refused(mc.remove_tag(LIBRARY, &dog.id, &share).await));
        assert!(refused(
            mc.get_or_create_path(LIBRARY, vec!["a", "b"], TagForAdd::default(), &share)
                .await
        ));
        assert!(refused(
            mc.get_ai_tag(LIBRARY, prediction("wd-v3:1", "dog"), None, &share)
                .await
        ));
        // Nothing changed.
        assert_eq!(all_tags(&mc).await.len(), 2);
        assert_eq!(stored(&mc, &dog.id).await, dog);
    }

    #[tokio::test]
    async fn only_a_writer_finds_or_makes_a_tag_by_its_path() {
        use crate::{
            domain::library::{LibraryLimits, LibraryRole, LibraryType},
            error::RsError,
            model::{
                error::Error as ModelError,
                users::{ServerUser, ServerUserLibrariesRights, UserRole},
            },
        };

        let mc = ModelController::for_tests(LIBRARY).await;
        let user = |role: LibraryRole| {
            ConnectedUser::Server(ServerUser {
                id: "u".into(),
                name: "u".into(),
                role: UserRole::Read,
                preferences: Default::default(),
                libraries: vec![ServerUserLibrariesRights {
                    id: LIBRARY.into(),
                    name: "photos".into(),
                    kind: LibraryType::Photos,
                    roles: vec![role],
                    limits: LibraryLimits::default(),
                }],
            })
        };
        let reader = user(LibraryRole::Read);
        assert!(matches!(
            mc.get_or_create_path(LIBRARY, vec!["a", "b"], TagForAdd::default(), &reader)
                .await,
            Err(RsError::Model(ModelError::InsufficientLibraryRole { .. }))
        ));
        assert!(all_tags(&mc).await.is_empty());
        let writer = user(LibraryRole::Write);
        let made = mc
            .get_or_create_path(LIBRARY, vec!["a", "b"], TagForAdd::default(), &writer)
            .await
            .unwrap();
        assert_eq!((made.name.as_str(), made.path.as_str()), ("b", "/a/"));
    }
}
