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
    /// (`<model>:<tag id>`) among its alternative names, so:
    /// 1. the tag whose name or alternative name is the id comes first, wherever it is:
    ///    an AI tag, or a tag of the user's an AI tag was merged into (a merge copies the
    ///    alternative names);
    /// 2. else the tag at `ai/<name>` (a custom model) or `ai/<folder>/<name>` (a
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
        let existing_tag = self
            .get_tag_by_names(library_id, vec![tag.id.clone()], requesting_user)
            .await?;
        if let Some(existing_tag) = existing_tag {
            return Ok(existing_tag);
        }
        let mut path = vec!["ai"];
        path.extend(folder);
        path.push(&tag.name);
        let mut alt = tag.alts.clone();
        alt.push(tag.id.clone());
        let found = self
            .get_or_create_path(
                library_id,
                path,
                TagForAdd {
                    alt: Some(alt),
                    generated: true,
                    ..Default::default()
                },
                requesting_user,
            )
            .await?;
        let has_id = found
            .alt
            .iter()
            .flatten()
            .any(|alt| alt.eq_ignore_ascii_case(&tag.id));
        if has_id {
            return Ok(found);
        }
        // An AI tag made before ids were written: given its id, so it is found by it
        // once merged.
        let store = self.store.get_library_store(library_id)?;
        store
            .update_tag(
                &found.id,
                TagForUpdate {
                    add_alts: Some(vec![tag.id]),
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
    use crate::{
        domain::tag::{Tag, TagForAdd},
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

    async fn ai_tags(mc: &ModelController) -> Vec<Tag> {
        mc.get_tags(LIBRARY, Default::default(), &ADMIN)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_new_ai_tag_carries_its_id() {
        let mc = ModelController::for_tests(LIBRARY).await;
        let tag = mc
            .get_ai_tag(LIBRARY, prediction("wd-v1-4-tags:12", "dog"), None, &ADMIN)
            .await
            .unwrap();
        assert_eq!(tag.name, "dog");
        assert_eq!(tag.path, "/ai/");
        assert_eq!(alts(&tag), ["dog alt", "wd-v1-4-tags:12"]);
        // Found again by its id.
        let again = mc
            .get_ai_tag(LIBRARY, prediction("wd-v1-4-tags:12", "dog"), None, &ADMIN)
            .await
            .unwrap();
        assert_eq!(again.id, tag.id);
        // The `ai` folder carries none of its alternative names.
        let folder = ai_tags(&mc)
            .await
            .into_iter()
            .find(|tag| tag.name == "ai")
            .unwrap();
        assert!(alts(&folder).is_empty());
    }

    #[tokio::test]
    async fn a_tag_merged_into_one_of_the_user_s_keeps_receiving_the_model_s_tag() {
        let mc = ModelController::for_tests(LIBRARY).await;
        let ai = mc
            .get_ai_tag(
                LIBRARY,
                prediction("wd-v3:212816", "dog"),
                Some("wd-v3"),
                &ADMIN,
            )
            .await
            .unwrap();
        let mine = mc
            .add_tag(
                LIBRARY,
                TagForAdd {
                    name: "My dog".into(),
                    ..Default::default()
                },
                &ADMIN,
            )
            .await
            .unwrap();
        mc.merge_tag(LIBRARY, ai.id.clone(), mine.id.clone(), &ADMIN)
            .await
            .unwrap();

        let found = mc
            .get_ai_tag(
                LIBRARY,
                prediction("wd-v3:212816", "dog"),
                Some("wd-v3"),
                &ADMIN,
            )
            .await
            .unwrap();
        assert_eq!(found.id, mine.id);
        assert!(
            !ai_tags(&mc).await.iter().any(|tag| tag.name == "dog"),
            "no new ai tag"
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

        let tag = mc
            .get_ai_tag(LIBRARY, prediction("wd-v1-4-tags:12", "dog"), None, &ADMIN)
            .await
            .unwrap();
        assert_eq!(tag.id, old.id);
        assert_eq!(alts(&tag), ["dog alt", "wd-v1-4-tags:12"]);
        let stored = mc.get_tag(LIBRARY, old.id, &ADMIN).await.unwrap().unwrap();
        assert_eq!(alts(&stored), ["dog alt", "wd-v1-4-tags:12"]);
    }

    #[tokio::test]
    async fn each_builtin_model_has_its_folder_and_custom_models_none() {
        let mc = ModelController::for_tests(LIBRARY).await;
        let wd = mc
            .get_ai_tag(
                LIBRARY,
                prediction("wd-v3:212816", "dog"),
                Some("wd-v3"),
                &ADMIN,
            )
            .await
            .unwrap();
        let ram = mc
            .get_ai_tag(
                LIBRARY,
                prediction("ram-plus:17", "dog"),
                Some("ram-plus"),
                &ADMIN,
            )
            .await
            .unwrap();
        let custom = mc
            .get_ai_tag(LIBRARY, prediction("wd-v1-4-tags:12", "dog"), None, &ADMIN)
            .await
            .unwrap();
        assert_eq!(wd.path, "/ai/wd-v3/");
        assert_eq!(ram.path, "/ai/ram-plus/");
        assert_eq!(custom.path, "/ai/");
        // Three tags: two models never share one by name.
        assert_ne!(wd.id, ram.id);
        assert_ne!(wd.id, custom.id);
        assert!(alts(&ram).contains(&"ram-plus:17".to_string()));
        for folder in ai_tags(&mc)
            .await
            .iter()
            .filter(|tag| ["ai", "wd-v3", "ram-plus"].contains(&tag.name.as_str()))
        {
            assert!(alts(folder).is_empty(), "{folder:?}");
        }
    }
}
