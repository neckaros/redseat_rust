//! The management of a tagging model's tags in a library: the ids of the model the
//! library's tags hold, and the ids of its list no tag holds (`GET .../tags`), moving a
//! model's id to a tag (`PUT .../tags/{id}`), and copying the choices people made on
//! another model's tags (`POST .../tags/copy`). See `docs/TAGGING.md` "Managing a
//! model's tags".

use std::{
    cmp::Reverse,
    collections::{HashMap, HashSet},
    sync::Arc,
};

use rs_plugin_common_interfaces::PluginType;

use super::{
    ModelController,
    embeddings::check_library_wide_access,
    error::Error as ModelError,
    store::sql::library::tagging::{ModelIdHolder, OtherIdsChange},
    tagging::{ITEMS_AN_EVENT, model_tag_id_of, tag_folder, tagging_model_id_prefix},
    users::ConnectedUser,
};
use crate::{
    domain::{
        ElementAction,
        library::LibraryRole,
        plugin::Plugin,
        tag::{TagMessage, TagWithAction},
    },
    error::RsResult,
    plugins::sources::error::SourcesError,
    tools::{
        log::{LogServiceType, log_error, log_info},
        tagging::{BuiltinTagger, TagList, normalize_tag_name},
    },
};

pub use crate::domain::tagging::{
    ModelTag, ModelTagCopyItem, ModelTagCounts, ModelTagHolder, ModelTagState,
    ModelTagsCopyRequest, ModelTagsCopyResult, ModelTagsPage, ModelTagsQuery,
};

/// Rows of a page when the query sets no limit.
pub const MODEL_TAGS_DEFAULT_LIMIT: u32 = 100;
/// The largest page.
pub const MODEL_TAGS_MAX_LIMIT: u32 = 500;

fn holder_of(holder: &ModelIdHolder) -> ModelTagHolder {
    ModelTagHolder {
        id: holder.id.clone(),
        name: holder.name.clone(),
        path: holder.path.clone(),
    }
}

/// The state of a model's id held by `holder`. `own_folder` is the folder the model
/// makes its tags in (`ai/<model id>` for a built-in model, `ai` for a model installed
/// by hand), when it exists.
fn holder_state(holder: &ModelIdHolder, own_folder: Option<&str>) -> ModelTagState {
    if holder.generated {
        ModelTagState::Generated
    } else if own_folder.is_some() && holder.parent.as_deref() == own_folder {
        ModelTagState::Validated
    } else {
        ModelTagState::Merged
    }
}

/// The rule of a move, one for the move and the rows that tell it: moving a model's id
/// merges its holder into the target when the holder is the model's own tag (generated
/// or validated), holding only that id, without child tags. Any other holder only loses
/// the id.
fn merges_on_move(holder: &ModelIdHolder, own_folder: Option<&str>) -> bool {
    holder_state(holder, own_folder) != ModelTagState::Merged
        && holder.only_this_id
        && !holder.has_children
}

/// The rows of a model in a library: one per tag and id of the model it holds, and with
/// `all` one per id of the model's list held by no tag.
fn model_tag_rows(
    holders: &[ModelIdHolder],
    list: Option<&TagList>,
    own_folder: Option<&str>,
    all: bool,
) -> Vec<ModelTag> {
    let name_of = |id: &str| {
        list.and_then(|list| list.get(id))
            .map(|tag| tag.name.clone())
    };
    let mut rows: Vec<ModelTag> = holders
        .iter()
        .map(|holder| ModelTag {
            id: holder.model_id.clone(),
            name: name_of(&holder.model_id),
            state: holder_state(holder, own_folder),
            tag: Some(holder_of(holder)),
            medias: holder.medias,
            merges: merges_on_move(holder, own_folder),
        })
        .collect();
    if all && let Some(list) = list {
        let held: HashSet<&str> = holders.iter().map(|h| h.model_id.as_str()).collect();
        rows.extend(
            list.tags()
                .iter()
                .filter(|tag| !held.contains(tag.id.as_str()))
                .map(|tag| ModelTag {
                    id: tag.id.clone(),
                    name: Some(tag.name.clone()),
                    state: ModelTagState::Absent,
                    tag: None,
                    medias: 0,
                    merges: false,
                }),
        );
    }
    rows
}

/// The page the query asks for: `q` and `state` applied, most medias first, then by
/// name. The counts are of the whole model with `q` applied, not `state`.
fn model_tags_page(
    rows: Vec<ModelTag>,
    query: &ModelTagsQuery,
    list_available: bool,
) -> RsResult<ModelTagsPage> {
    let limit = query.limit.unwrap_or(MODEL_TAGS_DEFAULT_LIMIT);
    if limit > MODEL_TAGS_MAX_LIMIT {
        return Err(ModelError::InvalidPaginationLimit {
            requested: limit,
            maximum: MODEL_TAGS_MAX_LIMIT,
        }
        .into());
    }
    let q = query
        .q
        .as_deref()
        .map(|q| q.trim().to_lowercase())
        .filter(|q| !q.is_empty());
    let matches_q = |row: &ModelTag| {
        let Some(q) = &q else {
            return true;
        };
        let has = |text: &str| text.to_lowercase().contains(q.as_str());
        row.name.as_deref().is_some_and(has)
            || row
                .tag
                .as_ref()
                .is_some_and(|tag| has(&tag.name) || has(&tag.path))
    };
    let mut counts = ModelTagCounts::default();
    let mut kept = Vec::new();
    for row in rows.into_iter().filter(|row| matches_q(row)) {
        match row.state {
            ModelTagState::Generated => counts.generated += 1,
            ModelTagState::Validated => counts.validated += 1,
            ModelTagState::Merged => counts.merged += 1,
            ModelTagState::Absent => counts.absent += 1,
        }
        if query.state.is_none_or(|state| state == row.state) {
            kept.push(row);
        }
    }
    let sort_name = |row: &ModelTag| {
        row.name
            .clone()
            .or_else(|| row.tag.as_ref().map(|tag| tag.name.clone()))
            .unwrap_or_default()
            .to_lowercase()
    };
    kept.sort_by_cached_key(|row| {
        (
            Reverse(row.medias),
            sort_name(row),
            row.id.clone(),
            row.tag.as_ref().map(|tag| tag.id.clone()),
        )
    });
    let total = kept.len() as u64;
    let tags = kept
        .into_iter()
        .skip(query.offset.unwrap_or(0) as usize)
        .take(limit as usize)
        .collect();
    Ok(ModelTagsPage {
        tags,
        total,
        counts,
        list_available,
    })
}

/// What a copy of another model's choices does, before it is written.
#[derive(Debug, Default)]
struct CopyPlan {
    copied: Vec<ModelTagCopyItem>,
    merged: Vec<ModelTagCopyItem>,
    conflicts: Vec<ModelTagCopyItem>,
    unmatched: Vec<ModelTagCopyItem>,
    /// The target ids to add, each to a person's tag.
    adds: Vec<(String, String)>,
    /// The target ids to take out of a generated tag that keeps other ids or has
    /// children: only the id moves.
    removes: Vec<(String, String)>,
    /// The target model's own tags to merge, each into a person's tag, in order.
    merges: Vec<(String, String)>,
}

/// A tag holding a target id, as the plan goes.
#[derive(Debug, Clone)]
struct PlannedHolder {
    tag: ModelTagHolder,
    generated: bool,
    /// The id is the only one the tag holds, and it has no children: merged whole.
    mergeable: bool,
}

/// Plans the copy of the choices people made on the source model's tags to the target
/// model, matching ids by name only (see `docs/TAGGING.md` "Copying another model's
/// choices"). `candidates` are the tags holding a source id that are not generated;
/// `target_holders` the tags holding an id of the target model.
fn plan_copy(
    candidates: &[ModelIdHolder],
    source_list: Option<&TagList>,
    target_list: &TagList,
    target_holders: &[ModelIdHolder],
) -> CopyPlan {
    let mut plan = CopyPlan::default();
    let target_ids = target_list.ids_by_name();
    let mut source_ids_of_tag: HashMap<&str, usize> = HashMap::new();
    for candidate in candidates {
        *source_ids_of_tag.entry(candidate.id.as_str()).or_default() += 1;
    }

    // The candidates matched, by target id, in their order.
    let mut matched: Vec<(String, &ModelIdHolder, String)> = Vec::new();
    for candidate in candidates {
        let names: Vec<String> = match source_list {
            Some(list) => list
                .get(&candidate.model_id)
                .map(|tag| tag.all_names())
                .unwrap_or_default(),
            // Without the source's list, a tag holding one source id only is named for
            // it.
            None if source_ids_of_tag.get(candidate.id.as_str()) == Some(&1) => {
                std::iter::once(candidate.name.clone())
                    .chain(candidate.alt.iter().cloned())
                    .collect()
            }
            None => Vec::new(),
        };
        let found = names.iter().find_map(|name| {
            target_ids
                .get(&normalize_tag_name(name))
                .map(|id| (name.clone(), id.clone()))
        });
        match found {
            Some((name, target_id)) => matched.push((target_id, candidate, name)),
            None => plan.unmatched.push(ModelTagCopyItem {
                tag: holder_of(candidate),
                source_id: candidate.model_id.clone(),
                target_id: None,
                name: names.into_iter().next(),
                conflict_with: None,
            }),
        }
    }

    // Who holds each target id now, kept in step with the merges planned.
    let mut holders: HashMap<String, Vec<PlannedHolder>> = HashMap::new();
    let mut held_by_tag: HashMap<String, Vec<String>> = HashMap::new();
    for holder in target_holders {
        holders
            .entry(holder.model_id.clone())
            .or_default()
            .push(PlannedHolder {
                tag: holder_of(holder),
                generated: holder.generated,
                mergeable: holder.only_this_id && !holder.has_children,
            });
        held_by_tag
            .entry(holder.id.clone())
            .or_default()
            .push(holder.model_id.clone());
    }

    let mut by_target: Vec<(String, Vec<(&ModelIdHolder, String)>)> = Vec::new();
    for (target_id, candidate, name) in matched {
        match by_target.iter_mut().find(|(id, _)| *id == target_id) {
            Some((_, list)) => {
                // A tag matching one target id through two source ids gets it once.
                if !list.iter().any(|(other, _)| other.id == candidate.id) {
                    list.push((candidate, name));
                }
            }
            None => by_target.push((target_id, vec![(candidate, name)])),
        }
    }
    by_target.sort_by(|a, b| a.0.cmp(&b.0));

    for (target_id, mut tags) in by_target {
        let item = |candidate: &ModelIdHolder, name: &str, with: Option<ModelTagHolder>| {
            ModelTagCopyItem {
                tag: holder_of(candidate),
                source_id: candidate.model_id.clone(),
                target_id: Some(target_id.clone()),
                name: Some(name.to_string()),
                conflict_with: with,
            }
        };
        let current = holders.get(&target_id).cloned().unwrap_or_default();
        // Already on one of them: that one is done, the others are conflicts.
        if let Some(has) = tags
            .iter()
            .find(|(candidate, _)| current.iter().any(|h| h.tag.id == candidate.id))
            .map(|(candidate, _)| holder_of(candidate))
        {
            for (candidate, name) in &tags {
                if candidate.id != has.id {
                    plan.conflicts
                        .push(item(candidate, name, Some(has.clone())));
                }
            }
            continue;
        }
        // On another tag of a person's: theirs, every candidate is a conflict.
        if let Some(person) = current.iter().find(|h| !h.generated) {
            for (candidate, name) in &tags {
                plan.conflicts
                    .push(item(candidate, name, Some(person.tag.clone())));
            }
            continue;
        }
        // The tag with the most medias gets it.
        tags.sort_by(|(a, _), (b, _)| {
            b.medias
                .cmp(&a.medias)
                .then_with(|| a.name.cmp(&b.name))
                .then_with(|| a.id.cmp(&b.id))
        });
        let (winner, winner_name) = (tags[0].0, tags[0].1.clone());
        for (candidate, name) in &tags[1..] {
            plan.conflicts
                .push(item(candidate, name, Some(holder_of(winner))));
        }
        let generated: Vec<PlannedHolder> = current.into_iter().filter(|h| h.generated).collect();
        if generated.is_empty() {
            plan.copied.push(item(winner, &winner_name, None));
            plan.adds.push((winner.id.clone(), target_id.clone()));
            holders
                .entry(target_id.clone())
                .or_default()
                .push(PlannedHolder {
                    tag: holder_of(winner),
                    generated: false,
                    mergeable: false,
                });
            continue;
        }
        // The rule of a move: a generated tag holding only that id and without children
        // is merged into the person's tag, from any other only the id moves.
        let (merged_whole, id_only): (Vec<PlannedHolder>, Vec<PlannedHolder>) =
            generated.into_iter().partition(|h| h.mergeable);
        if !id_only.is_empty() {
            if merged_whole.is_empty() {
                plan.copied.push(item(winner, &winner_name, None));
            }
            plan.adds.push((winner.id.clone(), target_id.clone()));
            let list = holders.entry(target_id.clone()).or_default();
            for holder in &id_only {
                plan.removes
                    .push((holder.tag.id.clone(), target_id.clone()));
                list.retain(|h| h.tag.id != holder.tag.id);
                if let Some(ids) = held_by_tag.get_mut(&holder.tag.id) {
                    ids.retain(|id| *id != target_id);
                }
            }
            if !list.iter().any(|h| h.tag.id == winner.id) {
                list.push(PlannedHolder {
                    tag: holder_of(winner),
                    generated: false,
                    mergeable: false,
                });
            }
        }
        for merged in merged_whole {
            plan.merged.push(item(winner, &winner_name, None));
            plan.merges.push((merged.tag.id.clone(), winner.id.clone()));
            // Every id the merged tag held is now the person's tag's.
            for id in held_by_tag.remove(&merged.tag.id).unwrap_or_default() {
                let list = holders.entry(id).or_default();
                list.retain(|h| h.tag.id != merged.tag.id);
                if !list.iter().any(|h| h.tag.id == winner.id) {
                    list.push(PlannedHolder {
                        tag: holder_of(winner),
                        generated: false,
                        mergeable: false,
                    });
                }
            }
        }
    }
    plan
}

impl ModelController {
    /// An image classification plugin of the server, assigned to the library or not.
    async fn tagging_model_plugin(&self, plugin_id: &str, action: &str) -> RsResult<Plugin> {
        Ok(self
            .store
            .get_plugin(plugin_id)
            .await?
            .filter(|plugin| {
                plugin
                    .capabilities
                    .contains(&PluginType::ImageClassification)
            })
            .ok_or_else(|| {
                SourcesError::UnableToFindPlugin(plugin_id.to_string(), action.to_string())
            })?)
    }

    /// The model's tag list, or why it can't be read.
    async fn model_tag_list(&self, plugin: &Plugin) -> Result<Arc<TagList>, String> {
        self.tagging
            .backend
            .tag_list(plugin)
            .await
            .map_err(|error| format!("{error:#}"))
    }

    /// The model's tag list when it can be read; logged when it can't.
    async fn model_tag_list_if_any(&self, plugin: &Plugin) -> Option<Arc<TagList>> {
        match self.model_tag_list(plugin).await {
            Ok(list) => Some(list),
            Err(error) => {
                log_error(
                    LogServiceType::Plugin,
                    format!("Unable to read the tag list of {}: {error}", plugin.path),
                );
                None
            }
        }
    }

    /// The model's tag list, needed to go on.
    async fn required_model_tag_list(&self, plugin: &Plugin) -> RsResult<Arc<TagList>> {
        self.model_tag_list(plugin).await.map_err(|reason| {
            ModelError::TaggingModelTagListUnavailable(plugin.name.clone(), reason).into()
        })
    }

    /// The folder the model of `plugin` makes its AI tags in, in the library.
    async fn model_own_folder(
        &self,
        library_id: &str,
        plugin: &Plugin,
    ) -> RsResult<Option<String>> {
        let folders = self
            .store
            .get_library_store(library_id)?
            .get_model_folders(tag_folder(&plugin.path).map(str::to_string))
            .await?;
        Ok(folders
            .own(BuiltinTagger::from_path(&plugin.path).is_some())
            .map(str::to_string))
    }

    /// The ids of a model in a library: those the library's tags hold, and with `all`
    /// those of its list no tag holds. Library admin; the model need not be assigned (a
    /// model taken off keeps its tags).
    pub async fn get_model_tags(
        &self,
        library_id: &str,
        plugin_id: &str,
        query: ModelTagsQuery,
        requesting_user: &ConnectedUser,
    ) -> RsResult<ModelTagsPage> {
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        let plugin = self
            .tagging_model_plugin(plugin_id, "get_model_tags")
            .await?;
        let list = self.model_tag_list_if_any(&plugin).await;
        let store = self.store.get_library_store(library_id)?;
        let prefix = tagging_model_id_prefix(&plugin.path);
        // Ids still among alternative names first: they are read from `otherids` only.
        store.move_model_ai_ids(vec![prefix.clone()]).await?;
        let holders = store.get_model_id_holders(prefix).await?;
        let own_folder = self.model_own_folder(library_id, &plugin).await?;
        let rows = model_tag_rows(&holders, list.as_deref(), own_folder.as_deref(), query.all);
        model_tags_page(rows, &query, list.is_some())
    }

    /// Moves a model's id to a tag (see `docs/TAGGING.md` "Moving a model's id to a
    /// tag"): the model's own tag holding only that id is merged into it, otherwise only
    /// the id moves. The tag becomes a person's (not generated). Answers the id's row.
    pub async fn move_model_tag(
        &self,
        library_id: &str,
        plugin_id: &str,
        model_tag_id: &str,
        target_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<ModelTag> {
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        let plugin = self
            .tagging_model_plugin(plugin_id, "move_model_tag")
            .await?;
        let prefix = tagging_model_id_prefix(&plugin.path);
        if model_tag_id_of(model_tag_id, &prefix).is_none() {
            return Err(ModelError::InvalidModelTag(format!(
                "{model_tag_id} is no id of {} (they are {prefix}:<tag id>)",
                plugin.name
            ))
            .into());
        }
        // The list is read (a download, maybe) before any lock is taken.
        let list = self.model_tag_list(&plugin).await;
        // No model writes its tags (the write gate) nor makes a tag for the id
        // (`get_ai_tag`) meanwhile. Always the gate first, then the lock.
        let gate = self.tagging_write_gate(library_id).await;
        let _writing = gate.write().await;
        let lock = self.ai_tag_lock(library_id).await;
        let _guard = lock.lock().await;
        let store = self.store.get_library_store(library_id)?;
        store.move_model_ai_ids(vec![prefix.clone()]).await?;
        let target = store
            .get_tag(target_id)
            .await?
            .ok_or_else(|| ModelError::TagNotFound(target_id.to_string()))?;
        let folders = store
            .get_model_folders(tag_folder(&plugin.path).map(str::to_string))
            .await?;
        if folders.ai.as_deref() == Some(target.id.as_str())
            || folders.folder.as_deref() == Some(target.id.as_str())
        {
            return Err(ModelError::InvalidModelTag(format!(
                "{} is a folder of the AI tags: choose a tag",
                target.name
            ))
            .into());
        }
        let own_folder = folders
            .own(BuiltinTagger::from_path(&plugin.path).is_some())
            .map(str::to_string);
        let holders: Vec<ModelIdHolder> = store
            .get_model_id_holders(prefix.clone())
            .await?
            .into_iter()
            .filter(|holder| holder.model_id == model_tag_id)
            .collect();
        let list = if holders.is_empty() {
            let list = list.map_err(|reason| {
                ModelError::TaggingModelTagListUnavailable(plugin.name.clone(), reason)
            })?;
            if list.get(model_tag_id).is_none() {
                return Err(ModelError::InvalidModelTag(format!(
                    "{model_tag_id} is not in the tag list of {}",
                    plugin.name
                ))
                .into());
            }
            Some(list)
        } else {
            list.inspect_err(|error| {
                log_error(
                    LogServiceType::Plugin,
                    format!("Unable to read the tag list of {}: {error}", plugin.path),
                )
            })
            .ok()
        };

        let mut changes = Vec::new();
        let mut merges = Vec::new();
        for holder in holders.iter().filter(|holder| holder.id != target.id) {
            if merges_on_move(holder, own_folder.as_deref()) {
                merges.push(holder.id.clone());
            } else {
                changes.push(OtherIdsChange {
                    tag: holder.id.clone(),
                    remove: vec![model_tag_id.to_string()],
                    ..Default::default()
                });
            }
        }
        if !changes.is_empty() || holders.is_empty() {
            changes.push(OtherIdsChange {
                tag: target.id.clone(),
                add: vec![model_tag_id.to_string()],
                not_generated: true,
                ..Default::default()
            });
            self.write_otherids_changes(library_id, changes).await?;
        }
        for merged in &merges {
            self.merge_tag_locked(
                library_id,
                merged.clone(),
                target.id.clone(),
                requesting_user,
            )
            .await?;
        }
        if !merges.is_empty() || holders.iter().any(|holder| holder.id != target.id) {
            log_info(
                LogServiceType::Other,
                format!(
                    "{model_tag_id} moved to tag {} in library {library_id} ({} merged)",
                    target.id,
                    merges.len()
                ),
            );
        }

        let holders: Vec<ModelIdHolder> = store
            .get_model_id_holders(prefix)
            .await?
            .into_iter()
            .filter(|holder| holder.model_id == model_tag_id && holder.id == target.id)
            .collect();
        model_tag_rows(&holders, list.as_deref(), own_folder.as_deref(), false)
            .into_iter()
            .next()
            .ok_or_else(|| ModelError::TagNotFound(target.id.clone()).into())
    }

    /// Writes changes of `otherids` in one transaction, then sends the tags changed.
    async fn write_otherids_changes(
        &self,
        library_id: &str,
        changes: Vec<OtherIdsChange>,
    ) -> RsResult<()> {
        if changes.is_empty() {
            return Ok(());
        }
        let store = self.store.get_library_store(library_id)?;
        let mut seen = HashSet::new();
        let ids: Vec<String> = changes
            .iter()
            .filter(|change| seen.insert(change.tag.clone()))
            .map(|change| change.tag.clone())
            .collect();
        store.change_tags_otherids(changes).await?;
        let mut tags = Vec::new();
        for id in ids {
            if let Some(tag) = store.get_tag(&id).await? {
                tags.push(tag);
            }
        }
        for tags in tags.chunks(ITEMS_AN_EVENT) {
            self.send_tags(TagMessage {
                library: library_id.to_string(),
                tags: tags
                    .iter()
                    .map(|tag| TagWithAction {
                        tag: tag.clone(),
                        action: ElementAction::Updated,
                    })
                    .collect(),
            });
        }
        Ok(())
    }

    /// Gives the model of `plugin_id` the choices people made on the tags of another
    /// model, matched by name (see `docs/TAGGING.md` "Copying another model's choices").
    /// A dry run writes nothing.
    pub async fn copy_model_tags(
        &self,
        library_id: &str,
        plugin_id: &str,
        request: ModelTagsCopyRequest,
        requesting_user: &ConnectedUser,
    ) -> RsResult<ModelTagsCopyResult> {
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        let target = self
            .tagging_model_plugin(plugin_id, "copy_model_tags")
            .await?;
        let source = self
            .tagging_model_plugin(&request.from, "copy_model_tags")
            .await?;
        let (target_prefix, source_prefix) = (
            tagging_model_id_prefix(&target.path),
            tagging_model_id_prefix(&source.path),
        );
        if source.path == target.path || source_prefix == target_prefix {
            return Err(ModelError::InvalidModelTag(
                "copy the choices of another model, not of the same one".into(),
            )
            .into());
        }
        let target_list = self.required_model_tag_list(&target).await?;
        let source_list = self.model_tag_list_if_any(&source).await;

        let store = self.store.get_library_store(library_id)?;
        let prefixes = vec![source_prefix.clone(), target_prefix];
        // A dry run takes no lock and writes nothing: the holders are read as applying
        // finds them, the ids still among alternative names moved in a transaction rolled
        // back. Applied: the gate first, then the lock (see `move_model_tag`), and the ids
        // moved for good.
        let (mut holders, _locks) = if request.dry_run {
            (store.preview_model_id_holders(prefixes).await?, None)
        } else {
            let gate = self.tagging_write_gate(library_id).await;
            let writing = gate.clone().write_owned().await;
            let lock = self.ai_tag_lock(library_id).await;
            let guard = lock.clone().lock_owned().await;
            store.move_model_ai_ids(prefixes.clone()).await?;
            let mut holders = Vec::new();
            for prefix in prefixes {
                holders.push(store.get_model_id_holders(prefix).await?);
            }
            (holders, Some((writing, guard)))
        };
        let target_holders = holders.pop().unwrap_or_default();
        let candidates: Vec<ModelIdHolder> = holders
            .pop()
            .unwrap_or_default()
            .into_iter()
            .filter(|holder| !holder.generated)
            .collect();
        let plan = plan_copy(
            &candidates,
            source_list.as_deref(),
            &target_list,
            &target_holders,
        );
        if !request.dry_run {
            // The ids added and taken out in one transaction, then the merges.
            let mut changes: Vec<OtherIdsChange> = Vec::new();
            for (tag, id, add) in plan
                .adds
                .iter()
                .map(|(tag, id)| (tag, id, true))
                .chain(plan.removes.iter().map(|(tag, id)| (tag, id, false)))
            {
                let index = match changes.iter().position(|change| &change.tag == tag) {
                    Some(index) => index,
                    None => {
                        changes.push(OtherIdsChange {
                            tag: tag.clone(),
                            ..Default::default()
                        });
                        changes.len() - 1
                    }
                };
                let ids = if add {
                    &mut changes[index].add
                } else {
                    &mut changes[index].remove
                };
                ids.push(id.clone());
            }
            self.write_otherids_changes(library_id, changes).await?;
            for (merged, into) in &plan.merges {
                self.merge_tag_locked(library_id, merged.clone(), into.clone(), requesting_user)
                    .await?;
            }
            log_info(
                LogServiceType::Other,
                format!(
                    "Copied the choices on the tags of {} to {} in library {library_id}: {} copied, {} merged, {} conflicts, {} unmatched",
                    source.path,
                    target.path,
                    plan.copied.len(),
                    plan.merged.len(),
                    plan.conflicts.len(),
                    plan.unmatched.len()
                ),
            );
        }
        let source_assigned = self
            .library_tagging_models(library_id)
            .await?
            .iter()
            .any(|model| {
                model.path == source.path || tagging_model_id_prefix(&model.path) == source_prefix
            });
        Ok(ModelTagsCopyResult {
            copied: plan.copied,
            merged: plan.merged,
            conflicts: plan.conflicts,
            unmatched: plan.unmatched,
            source_assigned,
            applied: !request.dry_run,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use axum::async_trait;
    use rs_plugin_common_interfaces::domain::other_ids::OtherIds;

    use super::*;
    use crate::{
        domain::{
            media::{FileType, MediaForAdd, MediaForAddExt, MediaForUpdate, MediaItemReference},
            plugin::{PluginForAdd, PluginForInsert, PluginForUpdate},
            tag::{Tag, TagForAdd},
        },
        error::RsError,
        model::tagging::{MediaTagger, TaggingBackend, TaggingModelState, TaggingService},
        tools::tagging::{TagListFormat, labels::parse_tag_list},
    };

    const LIBRARY: &str = "model-tags";
    const ADMIN: ConnectedUser = ConnectedUser::ServerAdmin;
    /// A built-in model: its tags in `ai/wd-v3/`.
    const WD: &str = "wd-plugin";
    /// A model installed by hand: its tags in `ai/`.
    const OLD: &str = "old-plugin";
    const WD_LIST: &str =
        "tag_id,name,category,count\n1,dog,0,1\n2,cat,0,1\n3,long_hair,0,1\n4,bird,0,1\n";
    const OLD_LIST: &str = "1,dog,0,1\n2,Cat,0,1\n3,Long_Hair,0,1\n4,zebra,0,1\n5,bird,0,1\n";

    /// Tag lists by plugin path, as WD CSVs; a path without one can't be read.
    #[derive(Default)]
    struct ListBackend {
        lists: Mutex<HashMap<String, String>>,
    }

    #[async_trait]
    impl TaggingBackend for ListBackend {
        async fn prepare(&self, _plugin: &Plugin) -> RsResult<bool> {
            Ok(false)
        }
        async fn state(&self, _plugin: &Plugin) -> RsResult<TaggingModelState> {
            Ok(TaggingModelState::Missing)
        }
        async fn load(&self, _plugin: &Plugin) -> RsResult<Arc<dyn MediaTagger>> {
            Err(RsError::Error("no model".into()))
        }
        async fn tag_list(&self, plugin: &Plugin) -> RsResult<Arc<TagList>> {
            let content = self.lists.lock().unwrap().get(&plugin.path).cloned();
            let content = content.ok_or_else(|| RsError::Error("no tag list".into()))?;
            Ok(Arc::new(TagList::new(parse_tag_list(
                &content,
                TagListFormat::WdCsv,
                &tagging_model_id_prefix(&plugin.path),
            ))))
        }
        async fn images(
            &self,
            _mc: &ModelController,
            _library_id: &str,
            _media_id: &str,
        ) -> RsResult<Vec<Vec<u8>>> {
            Err(RsError::Error("no image".into()))
        }
    }

    async fn add_plugin(mc: &ModelController, id: &str, path: &str) {
        mc.store
            .add_plugin(PluginForInsert {
                id: id.into(),
                plugin: PluginForAdd {
                    name: id.into(),
                    path: path.into(),
                    capabilities: vec![PluginType::ImageClassification],
                    repo: None,
                    repov: None,
                    version: 1,
                    description: String::new(),
                    credential_type: None,
                    settings: Default::default(),
                    libraries: vec![],
                    credential: None,
                    params: vec![],
                },
            })
            .await
            .unwrap();
    }

    /// The library with `tagger:wd-v3` (`WD`) and `old.onnx` (`OLD`), neither assigned,
    /// and their lists.
    async fn controller() -> (ModelController, Arc<ListBackend>) {
        let backend = Arc::new(ListBackend::default());
        {
            let mut lists = backend.lists.lock().unwrap();
            lists.insert("tagger:wd-v3".into(), WD_LIST.into());
            lists.insert("old.onnx".into(), OLD_LIST.into());
        }
        let mut mc = ModelController::for_tests(LIBRARY).await;
        mc.tagging = Arc::new(TaggingService::new(backend.clone()));
        add_plugin(&mc, WD, "tagger:wd-v3").await;
        add_plugin(&mc, OLD, "old.onnx").await;
        (mc, backend)
    }

    /// A tag at `path` (folders made on the way, generated as the tag), holding `ids`.
    async fn tag_at(mc: &ModelController, path: &[&str], generated: bool, ids: &[&str]) -> Tag {
        let tag = mc
            .get_or_create_path(
                LIBRARY,
                path.to_vec(),
                TagForAdd {
                    generated,
                    otherids: (!ids.is_empty())
                        .then(|| OtherIds(ids.iter().map(|id| id.to_string()).collect())),
                    ..Default::default()
                },
                &ADMIN,
            )
            .await
            .unwrap();
        assert_eq!(tag.generated, generated, "{path:?}");
        tag
    }

    /// Tags `count` new medias with the tag (a person's choice).
    async fn on_medias(mc: &ModelController, tag: &Tag, count: usize) {
        let store = mc.store.get_library_store(LIBRARY).unwrap();
        for _ in 0..count {
            let id = nanoid::nanoid!();
            store
                .add_media(
                    MediaForAdd {
                        name: format!("{id}.jpg"),
                        kind: FileType::Photo,
                        ..Default::default()
                    }
                    .into_insert_with_id(id.clone()),
                )
                .await
                .unwrap();
            store
                .update_media(
                    &id,
                    MediaForUpdate {
                        add_tags: Some(vec![MediaItemReference {
                            id: tag.id.clone(),
                            ..Default::default()
                        }]),
                        ..Default::default()
                    },
                    None,
                )
                .await
                .unwrap();
        }
    }

    async fn stored(mc: &ModelController, id: &str) -> Option<Tag> {
        mc.get_tag(LIBRARY, id.to_string(), &ADMIN).await.unwrap()
    }

    fn ids(tag: &Tag) -> Vec<String> {
        tag.otherids.clone().unwrap_or_default().into_vec()
    }

    async fn page(mc: &ModelController, plugin: &str, query: ModelTagsQuery) -> ModelTagsPage {
        mc.get_model_tags(LIBRARY, plugin, query, &ADMIN)
            .await
            .unwrap()
    }

    fn rows(
        page: &ModelTagsPage,
    ) -> Vec<(String, Option<String>, ModelTagState, Option<String>, u64)> {
        page.tags
            .iter()
            .map(|row| {
                (
                    row.id.clone(),
                    row.name.clone(),
                    row.state,
                    row.tag.as_ref().map(|tag| tag.name.clone()),
                    row.medias,
                )
            })
            .collect()
    }

    fn row(
        id: &str,
        name: Option<&str>,
        state: ModelTagState,
        tag: Option<&str>,
        medias: u64,
    ) -> (String, Option<String>, ModelTagState, Option<String>, u64) {
        (
            id.into(),
            name.map(str::to_string),
            state,
            tag.map(str::to_string),
            medias,
        )
    }

    /// `ai/wd-v3/dog` generated on 3 medias, `ai/wd-v3/cat` a person validated on one,
    /// `Pets/Hair` a person's tag holding `wd-v3:3` and a plugin id on 2; `wd-v3:4`
    /// held by no tag.
    async fn wd_library(mc: &ModelController) -> (Tag, Tag, Tag) {
        let dog = tag_at(mc, &["ai", "wd-v3", "dog"], true, &["wd-v3:1"]).await;
        on_medias(mc, &dog, 3).await;
        let cat = tag_at(mc, &["ai", "wd-v3", "cat"], true, &["wd-v3:2"]).await;
        mc.update_tag(
            LIBRARY,
            cat.id.clone(),
            crate::domain::tag::TagForUpdate {
                generated: Some(false),
                ..Default::default()
            },
            &ADMIN,
        )
        .await
        .unwrap();
        on_medias(mc, &cat, 1).await;
        let hair = tag_at(mc, &["Pets", "Hair"], false, &["wd-v3:3", "tmdb:1"]).await;
        on_medias(mc, &hair, 2).await;
        // Another model's id that starts the same: never the model's.
        tag_at(mc, &["near"], true, &["wd-v3x:1"]).await;
        (dog, cat, hair)
    }

    #[tokio::test]
    async fn a_models_ids_are_listed_with_their_state_most_medias_first() {
        let (mc, _) = controller().await;
        wd_library(&mc).await;
        let listed = page(&mc, WD, Default::default()).await;
        assert!(listed.list_available);
        assert_eq!(
            rows(&listed),
            [
                row(
                    "wd-v3:1",
                    Some("dog"),
                    ModelTagState::Generated,
                    Some("dog"),
                    3
                ),
                // Named as an AI tag made from the list's name.
                row(
                    "wd-v3:3",
                    Some("long hair"),
                    ModelTagState::Merged,
                    Some("Hair"),
                    2
                ),
                row(
                    "wd-v3:2",
                    Some("cat"),
                    ModelTagState::Validated,
                    Some("cat"),
                    1
                ),
            ]
        );
        assert_eq!(listed.tags[1].tag.as_ref().unwrap().path, "/Pets/");
        // Moving the id merges the model's own tags holding only it, not a person's tag
        // holding another id.
        assert_eq!(
            listed.tags.iter().map(|row| row.merges).collect::<Vec<_>>(),
            [true, false, true]
        );
        assert_eq!(listed.total, 3);
        assert_eq!(
            listed.counts,
            ModelTagCounts {
                generated: 1,
                validated: 1,
                merged: 1,
                absent: 0
            }
        );

        // With the whole list, the ids no tag holds come last.
        let all = page(
            &mc,
            WD,
            ModelTagsQuery {
                all: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(all.total, 4);
        assert_eq!(all.counts.absent, 1);
        assert_eq!(
            rows(&all)[3],
            row("wd-v3:4", Some("bird"), ModelTagState::Absent, None, 0)
        );
        assert!(!all.tags[3].merges);

        // A state filter keeps the counts of every state.
        let merged = page(
            &mc,
            WD,
            ModelTagsQuery {
                state: Some(ModelTagState::Merged),
                all: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(merged.total, 1);
        assert_eq!(merged.tags[0].id, "wd-v3:3");
        assert_eq!(merged.counts, all.counts);

        // `q`: the list's name, the holding tag's name or its path, ignoring the case.
        for (q, expected) in [
            ("LONG", vec!["wd-v3:3"]),
            ("hair", vec!["wd-v3:3"]),
            ("pets", vec!["wd-v3:3"]),
            ("/ai/wd-v3/", vec!["wd-v3:1", "wd-v3:2"]),
            ("bird", vec!["wd-v3:4"]),
            ("nothing", vec![]),
        ] {
            let found = page(
                &mc,
                WD,
                ModelTagsQuery {
                    q: Some(q.into()),
                    all: true,
                    ..Default::default()
                },
            )
            .await;
            let found: Vec<&str> = found.tags.iter().map(|row| row.id.as_str()).collect();
            assert_eq!(found, expected, "{q}");
        }
        let q = page(
            &mc,
            WD,
            ModelTagsQuery {
                q: Some("a".into()),
                all: true,
                ..Default::default()
            },
        )
        .await;
        // `cat` and `hair` (path `/ai/...` too for the AI tags): counted with `q`.
        assert_eq!(q.counts.absent, 0);
        assert_eq!(q.total, 3);

        // Pages.
        let second = page(
            &mc,
            WD,
            ModelTagsQuery {
                offset: Some(1),
                limit: Some(1),
                all: true,
                ..Default::default()
            },
        )
        .await;
        assert_eq!(second.total, 4);
        assert_eq!(rows(&second).len(), 1);
        assert_eq!(second.tags[0].id, "wd-v3:3");
        assert!(
            mc.get_model_tags(
                LIBRARY,
                WD,
                ModelTagsQuery {
                    limit: Some(MODEL_TAGS_MAX_LIMIT + 1),
                    ..Default::default()
                },
                &ADMIN
            )
            .await
            .is_err()
        );
    }

    #[tokio::test]
    async fn a_row_tells_whether_moving_its_id_merges_its_tag() {
        let (mc, _) = controller().await;
        // The model's own tag holding only its id merges; with a child tag, or holding
        // two ids, only the id moves.
        tag_at(&mc, &["ai", "wd-v3", "dog"], true, &["wd-v3:1"]).await;
        tag_at(&mc, &["ai", "wd-v3", "bird"], true, &["wd-v3:4"]).await;
        tag_at(&mc, &["ai", "wd-v3", "bird", "parrot"], true, &[]).await;
        tag_at(&mc, &["ai", "wd-v3", "pair"], true, &["wd-v3:5", "wd-v3:6"]).await;
        let merges: HashMap<String, bool> = page(&mc, WD, Default::default())
            .await
            .tags
            .into_iter()
            .map(|row| (row.id, row.merges))
            .collect();
        assert_eq!(
            (
                merges["wd-v3:1"],
                merges["wd-v3:4"],
                merges["wd-v3:5"],
                merges["wd-v3:6"]
            ),
            (true, false, false, false)
        );
    }

    #[tokio::test]
    async fn a_model_installed_by_hand_validates_in_ai_and_lists_without_its_file() {
        let (mc, backend) = controller().await;
        let dog = tag_at(&mc, &["ai", "dog"], false, &["old:1"]).await;
        let deeper = tag_at(&mc, &["ai", "wd-v3", "cat"], false, &["old:2"]).await;
        on_medias(&mc, &dog, 2).await;
        on_medias(&mc, &deeper, 1).await;
        let listed = page(&mc, OLD, Default::default()).await;
        assert_eq!(
            rows(&listed),
            [
                row(
                    "old:1",
                    Some("dog"),
                    ModelTagState::Validated,
                    Some("dog"),
                    2
                ),
                row("old:2", Some("Cat"), ModelTagState::Merged, Some("cat"), 1),
            ]
        );
        // Its list gone: the rows from the tags still come, without names.
        backend.lists.lock().unwrap().remove("old.onnx");
        let listed = page(
            &mc,
            OLD,
            ModelTagsQuery {
                all: true,
                ..Default::default()
            },
        )
        .await;
        assert!(!listed.list_available);
        assert_eq!(
            rows(&listed),
            [
                row("old:1", None, ModelTagState::Validated, Some("dog"), 2),
                row("old:2", None, ModelTagState::Merged, Some("cat"), 1),
            ]
        );
        // Not an image classification plugin: refused.
        assert!(
            mc.get_model_tags(LIBRARY, "unknown", Default::default(), &ADMIN)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn moving_an_id_merges_the_models_own_tag_or_moves_only_the_id() {
        let (mc, _) = controller().await;
        let (dog, cat, hair) = wd_library(&mc).await;
        let animals = tag_at(&mc, &["Animals", "Dog"], false, &[]).await;
        on_medias(&mc, &animals, 1).await;

        // The model's own tag holding only that id: merged, its medias follow.
        let moved = mc
            .move_model_tag(LIBRARY, WD, "wd-v3:1", &animals.id, &ADMIN)
            .await
            .unwrap();
        assert_eq!(moved.state, ModelTagState::Merged);
        assert_eq!(moved.tag.as_ref().unwrap().id, animals.id);
        assert_eq!(moved.medias, 4);
        assert_eq!(moved.name.as_deref(), Some("dog"));
        assert!(stored(&mc, &dog.id).await.is_none());
        assert_eq!(ids(&stored(&mc, &animals.id).await.unwrap()), ["wd-v3:1"]);

        // A validated tag of the model, also merged.
        let felines = tag_at(&mc, &["Felines"], true, &[]).await;
        let moved = mc
            .move_model_tag(LIBRARY, WD, "wd-v3:2", &felines.id, &ADMIN)
            .await
            .unwrap();
        assert_eq!(moved.medias, 1);
        assert!(stored(&mc, &cat.id).await.is_none());
        // The target is a person's choice now.
        assert!(!stored(&mc, &felines.id).await.unwrap().generated);

        // A person's tag holding it (and another id): only the id moves.
        let long = tag_at(&mc, &["Long"], false, &[]).await;
        let moved = mc
            .move_model_tag(LIBRARY, WD, "wd-v3:3", &long.id, &ADMIN)
            .await
            .unwrap();
        assert_eq!((moved.state, moved.medias), (ModelTagState::Merged, 0));
        let hair = stored(&mc, &hair.id).await.unwrap();
        assert_eq!(ids(&hair), ["tmdb:1"]);
        assert_eq!(ids(&stored(&mc, &long.id).await.unwrap()), ["wd-v3:3"]);
        // Its medias stay on it.
        let listed = page(
            &mc,
            WD,
            ModelTagsQuery {
                q: Some("long".into()),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(listed.total, 1);
        assert_eq!(listed.tags[0].tag.as_ref().unwrap().id, long.id);

        // Moved to the tag holding it: nothing changes.
        let again = mc
            .move_model_tag(LIBRARY, WD, "wd-v3:3", &long.id, &ADMIN)
            .await
            .unwrap();
        assert_eq!(again.tag.unwrap().id, long.id);

        // An id no tag holds: given to the tag, which becomes a person's.
        let birds = tag_at(&mc, &["Birds"], true, &[]).await;
        let moved = mc
            .move_model_tag(LIBRARY, WD, "wd-v3:4", &birds.id, &ADMIN)
            .await
            .unwrap();
        assert_eq!(moved.state, ModelTagState::Merged);
        let birds = stored(&mc, &birds.id).await.unwrap();
        assert_eq!(ids(&birds), ["wd-v3:4"]);
        assert!(!birds.generated);
    }

    #[tokio::test]
    async fn the_models_own_tag_with_two_ids_or_children_only_loses_the_id() {
        let (mc, _) = controller().await;
        let both = tag_at(&mc, &["ai", "wd-v3", "dog"], true, &["wd-v3:1", "wd-v3:2"]).await;
        on_medias(&mc, &both, 2).await;
        let parent = tag_at(&mc, &["ai", "wd-v3", "bird"], true, &["wd-v3:4"]).await;
        tag_at(&mc, &["ai", "wd-v3", "bird", "chick"], true, &[]).await;
        let mine = tag_at(&mc, &["Mine"], false, &[]).await;
        for id in ["wd-v3:2", "wd-v3:4"] {
            let moved = mc
                .move_model_tag(LIBRARY, WD, id, &mine.id, &ADMIN)
                .await
                .unwrap();
            assert_eq!((moved.state, moved.medias), (ModelTagState::Merged, 0));
        }
        let both = stored(&mc, &both.id).await.unwrap();
        assert_eq!(ids(&both), ["wd-v3:1"]);
        assert!(both.generated);
        assert!(ids(&stored(&mc, &parent.id).await.unwrap()).is_empty());
        assert_eq!(
            ids(&stored(&mc, &mine.id).await.unwrap()),
            ["wd-v3:2", "wd-v3:4"]
        );
    }

    #[tokio::test]
    async fn a_move_checks_the_id_and_the_target() {
        let (mc, backend) = controller().await;
        let (dog, _, _) = wd_library(&mc).await;
        let target = tag_at(&mc, &["Mine"], false, &[]).await;
        let refused = async |id: &str, tag: &str| {
            mc.move_model_tag(LIBRARY, WD, id, tag, &ADMIN)
                .await
                .unwrap_err()
        };
        // Not the model's id, nor one of its list when no tag holds it.
        for id in ["ram-plus:1", "wd-v3x:1", "wd-v3:", "wd-v3:99", "wd-v3:1:2"] {
            assert!(
                matches!(
                    refused(id, &target.id).await,
                    RsError::Model(ModelError::InvalidModelTag(_))
                ),
                "{id}"
            );
        }
        // The folders of the AI tags, and a tag that does not exist.
        let ai = tag_at(&mc, &["ai"], true, &[]).await;
        let folder = stored(&mc, dog.parent.as_deref().unwrap()).await.unwrap();
        for tag in [&ai.id, &folder.id] {
            assert!(matches!(
                refused("wd-v3:1", tag).await,
                RsError::Model(ModelError::InvalidModelTag(_))
            ));
        }
        assert!(matches!(
            refused("wd-v3:1", "nope").await,
            RsError::Model(ModelError::TagNotFound(_))
        ));
        // An id no tag holds while the list can't be read: refused, clearly.
        backend.lists.lock().unwrap().clear();
        assert!(matches!(
            refused("wd-v3:4", &target.id).await,
            RsError::Model(ModelError::TaggingModelTagListUnavailable(..))
        ));
        // A held one still moves.
        assert!(
            mc.move_model_tag(LIBRARY, WD, "wd-v3:1", &target.id, &ADMIN)
                .await
                .is_ok()
        );
        assert!(stored(&mc, &dog.id).await.is_none());
    }

    /// A person's tags holding ids of `old.onnx`: `Doggo` (dog, 5 medias) while the
    /// built-in model's `ai/wd-v3/dog` holds its id; `Kitty` (2) and `Feline` (1) both
    /// `Cat`; `Hair` (Long_Hair); `Zebra` (no such tag in the built-in model); `Bird`
    /// while `Birdie` already holds the built-in model's id. `ai/old` is generated: no
    /// candidate.
    async fn copy_library(mc: &ModelController) -> HashMap<&'static str, Tag> {
        let mut tags = HashMap::new();
        for (name, path, generated, ids, medias) in [
            ("doggo", vec!["Doggo"], false, vec!["old:1"], 5),
            ("dog", vec!["ai", "wd-v3", "dog"], true, vec!["wd-v3:1"], 1),
            ("kitty", vec!["Kitty"], false, vec!["old:2"], 2),
            ("feline", vec!["Feline"], false, vec!["old:2"], 1),
            ("hair", vec!["Hair"], false, vec!["old:3"], 0),
            ("zebra", vec!["Zebra"], false, vec!["old:4"], 0),
            ("bird", vec!["Bird"], false, vec!["old:5"], 0),
            ("birdie", vec!["Birdie"], false, vec!["wd-v3:4"], 0),
            ("generated", vec!["ai", "old"], true, vec!["old:1"], 0),
        ] {
            let tag = tag_at(mc, &path, generated, &ids).await;
            on_medias(mc, &tag, medias).await;
            tags.insert(name, tag);
        }
        tags
    }

    fn items(list: &[ModelTagCopyItem]) -> Vec<(String, String, Option<String>, Option<String>)> {
        let mut items: Vec<_> = list
            .iter()
            .map(|item| {
                (
                    item.tag.name.clone(),
                    item.source_id.clone(),
                    item.target_id.clone(),
                    item.conflict_with.as_ref().map(|tag| tag.name.clone()),
                )
            })
            .collect();
        items.sort();
        items
    }

    fn item(
        tag: &str,
        source: &str,
        target: Option<&str>,
        with: Option<&str>,
    ) -> (String, String, Option<String>, Option<String>) {
        (
            tag.into(),
            source.into(),
            target.map(str::to_string),
            with.map(str::to_string),
        )
    }

    async fn copy(mc: &ModelController, from: &str, dry_run: bool) -> ModelTagsCopyResult {
        mc.copy_model_tags(
            LIBRARY,
            WD,
            ModelTagsCopyRequest {
                from: from.into(),
                dry_run,
            },
            &ADMIN,
        )
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn copying_another_models_choices_matches_names_and_skips_conflicts() {
        let (mc, _) = controller().await;
        let tags = copy_library(&mc).await;

        let planned = copy(&mc, OLD, true).await;
        assert!(!planned.applied);
        assert!(!planned.source_assigned);
        assert_eq!(
            items(&planned.copied),
            [
                item("Hair", "old:3", Some("wd-v3:3"), None),
                item("Kitty", "old:2", Some("wd-v3:2"), None),
            ]
        );
        assert_eq!(
            items(&planned.merged),
            [item("Doggo", "old:1", Some("wd-v3:1"), None)]
        );
        assert_eq!(
            items(&planned.conflicts),
            [
                item("Bird", "old:5", Some("wd-v3:4"), Some("Birdie")),
                item("Feline", "old:2", Some("wd-v3:2"), Some("Kitty")),
            ]
        );
        assert_eq!(
            items(&planned.unmatched),
            [item("Zebra", "old:4", None, None)]
        );
        // The name matched, normalized: `Long_Hair` is `long hair`.
        let hair = planned
            .copied
            .iter()
            .find(|item| item.tag.name == "Hair")
            .unwrap();
        assert_eq!(hair.name.as_deref(), Some("Long Hair"));
        assert_eq!(planned.unmatched[0].name.as_deref(), Some("zebra"));
        // A dry run writes nothing.
        assert_eq!(
            ids(&stored(&mc, &tags["kitty"].id).await.unwrap()),
            ["old:2"]
        );
        assert!(stored(&mc, &tags["dog"].id).await.is_some());

        let applied = copy(&mc, OLD, false).await;
        assert!(applied.applied);
        assert_eq!(items(&applied.copied), items(&planned.copied));
        assert_eq!(items(&applied.merged), items(&planned.merged));
        assert_eq!(items(&applied.conflicts), items(&planned.conflicts));
        // The source id stays, the target id is added.
        assert_eq!(
            ids(&stored(&mc, &tags["kitty"].id).await.unwrap()),
            ["old:2", "wd-v3:2"]
        );
        assert_eq!(
            ids(&stored(&mc, &tags["hair"].id).await.unwrap()),
            ["old:3", "wd-v3:3"]
        );
        // The model's own tag merged into the person's: its medias follow.
        assert!(stored(&mc, &tags["dog"].id).await.is_none());
        let doggo = stored(&mc, &tags["doggo"].id).await.unwrap();
        assert_eq!(ids(&doggo), ["old:1", "wd-v3:1"]);
        assert!(!doggo.generated);
        let listed = page(
            &mc,
            WD,
            ModelTagsQuery {
                q: Some("doggo".into()),
                ..Default::default()
            },
        )
        .await;
        assert_eq!(listed.tags[0].medias, 6);
        // Others untouched.
        assert_eq!(
            ids(&stored(&mc, &tags["feline"].id).await.unwrap()),
            ["old:2"]
        );
        assert_eq!(
            ids(&stored(&mc, &tags["bird"].id).await.unwrap()),
            ["old:5"]
        );

        // Again: what is done stays done, the conflicts are still conflicts.
        let again = copy(&mc, OLD, false).await;
        assert!(again.copied.is_empty() && again.merged.is_empty());
        assert_eq!(items(&again.conflicts), items(&planned.conflicts));

        // Assigned to the library, the source is said to be.
        mc.update_plugin(
            OLD,
            PluginForUpdate {
                add_libraries: Some(vec![LIBRARY.into()]),
                ..Default::default()
            },
            &ADMIN,
        )
        .await
        .unwrap();
        assert!(copy(&mc, OLD, true).await.source_assigned);
    }

    #[tokio::test]
    async fn without_the_source_list_a_tag_holding_one_source_id_is_matched_by_its_names() {
        let (mc, _) = controller().await;
        add_plugin(&mc, "gone-plugin", "gone.onnx").await;
        let pup = mc
            .add_tag(
                LIBRARY,
                TagForAdd {
                    name: "Pup".into(),
                    alt: Some(vec!["dog".into()]),
                    otherids: Some(OtherIds(vec!["gone:1".into()])),
                    ..Default::default()
                },
                &ADMIN,
            )
            .await
            .unwrap();
        tag_at(&mc, &["Two"], false, &["gone:2", "gone:3"]).await;
        let result = copy(&mc, "gone-plugin", false).await;
        assert_eq!(
            items(&result.copied),
            [item("Pup", "gone:1", Some("wd-v3:1"), None)]
        );
        assert_eq!(result.copied[0].name.as_deref(), Some("dog"));
        // Two source ids: no name to go by.
        assert_eq!(
            items(&result.unmatched),
            [
                item("Two", "gone:2", None, None),
                item("Two", "gone:3", None, None),
            ]
        );
        assert!(result.unmatched.iter().all(|item| item.name.is_none()));
        assert_eq!(
            ids(&stored(&mc, &pup.id).await.unwrap()),
            ["gone:1", "wd-v3:1"]
        );
    }

    #[tokio::test]
    async fn a_copy_needs_the_target_list_and_another_model() {
        let (mc, backend) = controller().await;
        copy_library(&mc).await;
        assert!(matches!(
            mc.copy_model_tags(
                LIBRARY,
                WD,
                ModelTagsCopyRequest {
                    from: WD.into(),
                    dry_run: true
                },
                &ADMIN
            )
            .await,
            Err(RsError::Model(ModelError::InvalidModelTag(_)))
        ));
        backend.lists.lock().unwrap().remove("tagger:wd-v3");
        assert!(matches!(
            mc.copy_model_tags(
                LIBRARY,
                WD,
                ModelTagsCopyRequest {
                    from: OLD.into(),
                    dry_run: true
                },
                &ADMIN
            )
            .await,
            Err(RsError::Model(ModelError::TaggingModelTagListUnavailable(
                ..
            )))
        ));
    }

    #[test]
    fn a_copy_merges_only_a_generated_tag_holding_that_id_alone() {
        let holder = |model_id: &str,
                      id: &str,
                      name: &str,
                      generated: bool,
                      only_this_id: bool,
                      has_children: bool| ModelIdHolder {
            model_id: model_id.into(),
            id: id.into(),
            name: name.into(),
            alt: vec![],
            path: "/".into(),
            parent: None,
            generated,
            only_this_id,
            has_children,
            medias: 1,
        };
        let source = TagList::new(parse_tag_list(
            "1,dog,0\n2,cat,0\n3,bird,0\n4,fish,0\n",
            TagListFormat::WdCsv,
            "s",
        ));
        let target = TagList::new(parse_tag_list(
            "7,dog,0\n8,cat,0\n9,bird,0\n10,fish,0\n",
            TagListFormat::WdCsv,
            "t",
        ));
        let plan = plan_copy(
            &[
                holder("s:1", "a", "A", false, true, false),
                holder("s:2", "b", "B", false, true, false),
                holder("s:3", "c", "C", false, true, false),
                holder("s:4", "d", "D", false, true, false),
            ],
            Some(&source),
            &target,
            &[
                // `X` holds two target ids: each id moves alone, `X` stays.
                holder("t:7", "x", "X", true, false, false),
                holder("t:8", "x", "X", true, false, false),
                // `Y` holds only `t:9` but has children: only the id moves.
                holder("t:9", "y", "Y", true, true, true),
                // `Z` holds only `t:10`, no children: merged.
                holder("t:10", "z", "Z", true, true, false),
            ],
        );
        assert_eq!(plan.merges, [("z".to_string(), "d".to_string())]);
        let mut adds = plan.adds.clone();
        adds.sort();
        assert_eq!(
            adds,
            [("a", "t:7"), ("b", "t:8"), ("c", "t:9")]
                .map(|(tag, id)| (tag.to_string(), id.to_string()))
        );
        let mut removes = plan.removes.clone();
        removes.sort();
        assert_eq!(
            removes,
            [("x", "t:7"), ("x", "t:8"), ("y", "t:9")]
                .map(|(tag, id)| (tag.to_string(), id.to_string()))
        );
        assert_eq!(
            items(&plan.copied),
            [
                item("A", "s:1", Some("t:7"), None),
                item("B", "s:2", Some("t:8"), None),
                item("C", "s:3", Some("t:9"), None),
            ]
        );
        assert_eq!(items(&plan.merged), [item("D", "s:4", Some("t:10"), None)]);
        assert!(plan.conflicts.is_empty());
    }

    #[tokio::test]
    async fn a_move_waits_for_the_writes_of_the_models() {
        let (mc, _) = controller().await;
        wd_library(&mc).await;
        let target = tag_at(&mc, &["Mine"], false, &[]).await;
        // A model writing its tags holds the gate: the move waits for it.
        let gate = mc.tagging_write_gate(LIBRARY).await;
        let writing = gate.read().await;
        let moving = {
            let (mc, target) = (mc.clone(), target.id.clone());
            tokio::spawn(async move {
                mc.move_model_tag(LIBRARY, WD, "wd-v3:4", &target, &ADMIN)
                    .await
            })
        };
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!moving.is_finished());
        assert_eq!(
            ids(&stored(&mc, &target.id).await.unwrap()),
            Vec::<String>::new()
        );
        drop(writing);
        let moved = moving.await.unwrap().unwrap();
        assert_eq!(moved.tag.unwrap().id, target.id);
    }

    #[tokio::test]
    async fn ids_left_among_alternative_names_are_listed_moved_and_copied() {
        let (mc, _) = controller().await;
        // A custom model's ids written among alternative names, before ids were kept
        // apart: `old:1` on a person's tag, `old:2` on the model's tag.
        let doggo = tag_at(&mc, &["Doggo"], false, &[]).await;
        let kitty = tag_at(&mc, &["ai", "Kitty"], true, &[]).await;
        let store = mc.store.get_library_store(LIBRARY).unwrap();
        // Alternative names set as they were, the ids out of `otherids`.
        let set_alt = async |tag: &str, alt: &[&str]| {
            store
                .update_tag(
                    tag,
                    crate::domain::tag::TagForUpdate {
                        alt: Some(alt.iter().map(|alt| alt.to_string()).collect()),
                        otherids: Some(OtherIds(vec![])),
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
        };
        set_alt(&doggo.id, &["Pup", "old:1"]).await;
        set_alt(&kitty.id, &["old:2"]).await;
        let listed = page(&mc, OLD, ModelTagsQuery::default()).await;
        let mut held: Vec<(String, Option<String>)> = listed
            .tags
            .iter()
            .map(|row| (row.id.clone(), row.tag.as_ref().map(|tag| tag.name.clone())))
            .collect();
        held.sort();
        assert_eq!(
            held,
            [("old:1", "Doggo"), ("old:2", "Kitty")]
                .map(|(id, tag)| (id.to_string(), Some(tag.to_string())))
        );
        assert_eq!(ids(&stored(&mc, &doggo.id).await.unwrap()), ["old:1"]);
        assert_eq!(
            stored(&mc, &doggo.id).await.unwrap().alt,
            Some(vec!["Pup".to_string()])
        );

        // Moved from a tag that still had it among its alternative names.
        set_alt(&kitty.id, &["old:3"]).await;
        let felines = tag_at(&mc, &["Felines"], false, &[]).await;
        let moved = mc
            .move_model_tag(LIBRARY, OLD, "old:3", &felines.id, &ADMIN)
            .await
            .unwrap();
        assert_eq!(moved.tag.unwrap().id, felines.id);
        // Kitty held only that id: merged.
        assert!(stored(&mc, &kitty.id).await.is_none());

        // The source's ids among alternative names are copied too.
        set_alt(&felines.id, &["old:2"]).await;
        let copied = copy(&mc, OLD, false).await;
        assert_eq!(
            items(&copied.copied),
            [
                item("Doggo", "old:1", Some("wd-v3:1"), None),
                item("Felines", "old:2", Some("wd-v3:2"), None),
            ]
        );
    }

    #[tokio::test]
    async fn a_copy_moves_only_the_id_out_of_a_generated_tag_with_children() {
        let (mc, _) = controller().await;
        let doggo = tag_at(&mc, &["Doggo"], false, &["old:1"]).await;
        let dog = tag_at(&mc, &["ai", "wd-v3", "dog"], true, &["wd-v3:1"]).await;
        let puppy = tag_at(&mc, &["ai", "wd-v3", "dog", "puppy"], true, &[]).await;
        on_medias(&mc, &dog, 2).await;
        let copied = copy(&mc, OLD, false).await;
        assert_eq!(
            items(&copied.copied),
            [item("Doggo", "old:1", Some("wd-v3:1"), None)]
        );
        assert!(copied.merged.is_empty());
        // The generated tag stays with its child and medias, without the id.
        let dog = stored(&mc, &dog.id).await.unwrap();
        assert!(ids(&dog).is_empty());
        assert!(stored(&mc, &puppy.id).await.is_some());
        assert_eq!(
            ids(&stored(&mc, &doggo.id).await.unwrap()),
            ["old:1", "wd-v3:1"]
        );
    }

    #[tokio::test]
    async fn a_merge_tells_the_medias_of_the_tag_merged() {
        let (mc, _) = controller().await;
        let (dog, _, _) = wd_library(&mc).await;
        let animals = tag_at(&mc, &["Animals"], false, &[]).await;
        let mut events = mc.sse_tx.subscribe();
        mc.move_model_tag(LIBRARY, WD, "wd-v3:1", &animals.id, &ADMIN)
            .await
            .unwrap();
        assert!(stored(&mc, &dog.id).await.is_none());
        // The three medias of `dog`, now on `Animals`, each in an update event.
        let mut told = HashSet::new();
        let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(10);
        while told.len() < 3 {
            let event = tokio::time::timeout_at(deadline, events.recv())
                .await
                .expect("the media events")
                .unwrap();
            if let crate::routes::sse::SseEvent::Medias(message) = event {
                for media in message.medias {
                    assert_eq!(media.action, ElementAction::Updated);
                    let tags = media
                        .media
                        .relations
                        .and_then(|r| r.tags)
                        .unwrap_or_default();
                    assert!(tags.iter().any(|tag| tag.id == animals.id));
                    told.insert(media.media.item.id);
                }
            }
        }
    }

    /// What the library's tags hold and when they changed, to see that nothing moved.
    async fn tags_state(
        mc: &ModelController,
    ) -> Vec<(String, Option<Vec<String>>, Vec<String>, u64)> {
        let mut tags: Vec<_> = mc
            .get_tags(LIBRARY, Default::default(), &ADMIN)
            .await
            .unwrap()
            .into_iter()
            .map(|tag| (tag.id.clone(), tag.alt.clone(), ids(&tag), tag.modified))
            .collect();
        tags.sort();
        tags
    }

    #[tokio::test]
    async fn a_dry_run_takes_no_lock_writes_nothing_and_finds_what_applying_finds() {
        let (mc, _) = controller().await;
        // `old:1` still among the alternative names: the preview finds it.
        let doggo = tag_at(&mc, &["Doggo"], false, &[]).await;
        mc.store
            .get_library_store(LIBRARY)
            .unwrap()
            .update_tag(
                &doggo.id,
                crate::domain::tag::TagForUpdate {
                    alt: Some(vec!["old:1".into()]),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
        let before = tags_state(&mc).await;
        // A model writing its tags holds the gate: a dry run does not wait for it.
        let gate = mc.tagging_write_gate(LIBRARY).await;
        let writing = gate.read().await;
        let planned = tokio::time::timeout(std::time::Duration::from_secs(5), copy(&mc, OLD, true))
            .await
            .expect("a dry run waits for no lock");
        drop(writing);
        assert_eq!(
            items(&planned.copied),
            [item("Doggo", "old:1", Some("wd-v3:1"), None)]
        );
        assert_eq!(tags_state(&mc).await, before);
        let applied = copy(&mc, OLD, false).await;
        assert_eq!(items(&applied.copied), items(&planned.copied));
    }
}
