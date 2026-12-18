use crate::domain::deleted::RsDeletedExt;
pub use crate::domain::tag::{TagForAdd, TagQuery};
use std::vec;

use crate::domain::tag::TagForUpdate;
use nanoid::nanoid;
use rs_plugin_common_interfaces::domain::{media::MediaItemReference, other_ids::OtherIds};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use x509_parser::nom::branch::alt;

use crate::{
    domain::{
        ElementAction,
        deleted::RsDeleted,
        library::LibraryRole,
        tag::{self, Tag, TagMessage, TagWithAction},
    },
    error::RsResult,
    plugins::sources::error::SourcesError,
    tools::tagging::PredictionTag,
};

use super::{
    ModelController,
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
    /// 2. else the tag whose name or alternative name is the id (ids were written among
    ///    alternative names before): the id moves to its `otherids`;
    /// 3. else the tag at `ai/<name>` (a custom model) or `ai/<folder>/<name>` (a
    ///    built-in model, `folder` its id), made with the id, or given it when it was made
    ///    before ids were written.
    pub async fn get_ai_tag(
        &self,
        library_id: &str,
        tag: PredictionTag,
        folder: Option<&str>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Tag> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let store = self.store.get_library_store(library_id)?;
        if let Some(found) = store
            .get_tag_by_otherids(OtherIds(vec![tag.id.clone()]))
            .await?
        {
            return Ok(found);
        }
        if let Some(found) = self
            .get_tag_by_names(library_id, vec![tag.id.clone()], requesting_user)
            .await?
        {
            return self.give_ai_id(library_id, found, tag.id).await;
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
            return Ok(found);
        }
        // An AI tag made before ids were written: given its id, so it is found by it
        // once merged.
        self.give_ai_id(library_id, found, tag.id).await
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
            }));
        }

        // 2. OtherIds overlap
        if let Some(ids) = otherids {
            if !ids.0.is_empty() {
                if let Some(tag) = store.get_tag_by_otherids(ids).await? {
                    return Ok(Some(MediaItemReference {
                        id: tag.id,
                        conf: None,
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
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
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

            let tag_by_name_and_parent = self
                .get_tags(
                    &library_id,
                    TagQuery::new_with_name_and_parent(element, previous_parent.clone()),
                    &requesting_user,
                )
                .await?
                .into_iter()
                .nth(0);
            parent = if let Some(parent) = tag_by_name_and_parent {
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

        for name in all_names {
            let tag_by_name_and_parent = self
                .get_tags(
                    &library_id,
                    TagQuery::new_with_name_and_parent(
                        &name,
                        parent.as_ref().and_then(|t| Some(t.id.clone())),
                    ),
                    &requesting_user,
                )
                .await?
                .into_iter()
                .nth(0);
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
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        let store = self.store.get_library_store(library_id)?;
        store.update_tag(&tag_id, update.clone()).await?;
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
        Ok(tag)
    }

    pub async fn merge_tag(
        &self,
        library_id: &str,
        old_id: String,
        into: String,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Tag> {
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        let old_tag = self
            .get_tag(library_id, old_id.to_owned(), requesting_user)
            .await?
            .ok_or(Error::TagNotFound(old_id.to_owned()))?;
        let new_tag = self
            .get_tag(library_id, into.to_owned(), requesting_user)
            .await?
            .ok_or(Error::TagNotFound(into.to_owned()))?;
        let store = self.store.get_library_store(library_id)?;
        if old_tag.name.to_lowercase() != new_tag.name.to_lowercase() {
            store
                .update_tag(
                    &into,
                    TagForUpdate {
                        add_alts: Some(vec![old_tag.name.to_owned()]),
                        ..Default::default()
                    },
                )
                .await?
        }
        if let Some(alts) = old_tag.alt {
            store
                .update_tag(
                    &into,
                    TagForUpdate {
                        add_alts: Some(alts),
                        ..Default::default()
                    },
                )
                .await?
        }
        // Its ids too, each appended when missing: the target can hold several ids of one
        // model (AI tags) or of one plugin, and is found by any of them.
        if let Some(otherids) = old_tag.otherids.filter(|ids| !ids.as_slice().is_empty()) {
            store
                .update_tag(
                    &into,
                    TagForUpdate {
                        add_otherids: Some(otherids.into_vec()),
                        ..Default::default()
                    },
                )
                .await?
        }
        store
            .update_tag(
                &old_id,
                TagForUpdate {
                    migrate_to: Some(into.to_owned()),
                    ..Default::default()
                },
            )
            .await?;
        self.remove_tag(library_id, &old_id, requesting_user)
            .await?;

        let new_tag = self
            .get_tag(library_id, into, requesting_user)
            .await?
            .ok_or(Error::TagNotFound(old_id.to_owned()))?;

        self.send_tags(TagMessage {
            library: library_id.to_string(),
            tags: vec![TagWithAction {
                tag: new_tag.clone(),
                action: ElementAction::Updated,
            }],
        });

        Ok(new_tag)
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

        let mut children = self
            .get_tags(
                library_id,
                TagQuery::new_with_path(existing.childs_path()),
                requesting_user,
            )
            .await?;
        children.push(existing.clone());
        store.remove_tag(tag_id.to_string()).await?;
        self.add_deleted(
            library_id,
            RsDeleted::serie(tag_id.to_owned()),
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
        // `otherids` replaced and added through an update, as before.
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
        assert_eq!(ids(&stored(&mc, &tag.id).await), ["tmdb:18", "trakt:drama"]);
        // An AI tag lookup leaves it alone.
        let ai = ai_tag(&mc, "wd-v3:9", "drama", Some("wd-v3")).await;
        assert_ne!(ai.id, tag.id);
        assert_eq!(ids(&stored(&mc, &tag.id).await), ["tmdb:18", "trakt:drama"]);
    }
}
