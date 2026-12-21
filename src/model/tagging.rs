//! The tagging of medias by the image classification models assigned to their library:
//! what each model did to each media, the background pass over the medias a model has
//! not tagged yet, its status, and the start date of a model in a library ("only for
//! new medias"). See `docs/TAGGING.md` "The tagging pass".

use std::{
    collections::HashSet,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use axum::async_trait;
use rs_plugin_common_interfaces::PluginType;

use super::{
    ModelController,
    embeddings::check_library_wide_access,
    error::Error as ModelError,
    plugins::{PluginQuery, taggers::TaggingModel},
    store::sql::library::tagging::MediaTaggingCounts,
    users::ConnectedUser,
};
use crate::{
    domain::{
        ElementAction,
        library::LibraryRole,
        media::{FileType, MediaForUpdate, MediaItemReference, MediaWithAction, MediasMessage},
        plugin::{Plugin, PluginForUpdate},
        tag::{TagMessage, TagWithAction},
    },
    error::{RsError, RsResult},
    plugins::{get_plugin_fodler, sources::error::SourcesError},
    routes::sse::SseEvent,
    server::{get_server_local_path, tagging_on_cpu},
    tools::{
        array_tools::replace_add_remove_from_array,
        get_time,
        image_tools::convert_image_reader,
        log::{LogServiceType, log_error, log_info},
        scheduler::{RsSchedulerWhen, RsTaskType, tagging::TaggingTask},
        tagging::{
            BuiltinTagger, PredictionTagResult, Readiness, TagList, Tagger, TaggingDevice,
            TaggingResult, read_tag_list_async,
        },
    },
};

pub use crate::domain::tagging::{
    MediaTaggingModelStatus, MediaTaggingStatus, TaggingModelState, TaggingPassState,
    TaggingProgressMessage,
};

/// Tags, or medias, in one event of a bulk change (removing a model's tags).
pub(super) const ITEMS_AN_EVENT: usize = 100;

/// Failed attempts after which a media is no longer offered to a model.
pub const TAGGING_MAX_ATTEMPTS: u32 = 3;

/// What a model's run on a media came to ([`ModelController::tag_media_with_model`]).
#[derive(Debug)]
pub enum ModelTagging {
    /// What the model saw: written, and recorded, when its tags were to be inserted.
    Tagged(Vec<PredictionTagResult>),
    /// The model was taken off the library while it ran: what it saw (none when it
    /// failed) is neither written nor recorded.
    NoLongerAssigned(Vec<PredictionTagResult>),
}

impl ModelTagging {
    /// What the model saw, written or not.
    pub fn into_predictions(self) -> Vec<PredictionTagResult> {
        match self {
            Self::Tagged(predictions) | Self::NoLongerAssigned(predictions) => predictions,
        }
    }
}

/// The version of every model installed by hand: replacing its file does not have the
/// medias tagged again.
pub const CUSTOM_VERSION: &str = "custom";

/// The version a media tagged by the model of this plugin path is recorded with.
pub fn tagging_model_version(path: &str) -> String {
    match BuiltinTagger::from_path(path) {
        Some(tagger) => tagger.version(),
        None => CUSTOM_VERSION.to_string(),
    }
}

/// The folder of a model's tags under `ai/`: its id for a built-in model, none for a
/// model installed by hand (`ai/<name>`).
pub(super) fn tag_folder(path: &str) -> Option<&'static str> {
    BuiltinTagger::from_path(path).map(BuiltinTagger::id)
}

/// Runs a model on every image of a media, highest probability first per image. A
/// model that fails on one of them gives nothing: the media is left as it was.
async fn run_model(
    tagger: &dyn MediaTagger,
    images: &[&[u8]],
) -> RsResult<Vec<PredictionTagResult>> {
    let mut predictions = Vec::new();
    for buffer in images {
        predictions.append(&mut tagger.tag(buffer.to_vec()).await?);
    }
    Ok(predictions)
}

/// The start of the ids of the tags a model gives (`<prefix>:<tag id>`): its id for a
/// built-in model, its file name for a model installed by hand (as
/// `TaggingModel::of_plugin` names them).
pub fn tagging_model_id_prefix(path: &str) -> String {
    match BuiltinTagger::from_path(path) {
        Some(tagger) => tagger.id().to_string(),
        None => std::path::Path::new(path)
            .file_stem()
            .map(|stem| stem.to_string_lossy().to_string())
            .unwrap_or_else(|| path.to_string()),
    }
}

/// The tag id of a model's id `<prefix>:<tag id>`, one plain rule everywhere a model's
/// ids are recognized: the tag id is not empty and holds no `:`. A model whose file
/// stem holds a `:` (`foo:bar`) thus never shares ids with the model `foo`.
pub fn model_tag_id_of<'a>(id: &'a str, prefix: &str) -> Option<&'a str> {
    id.strip_prefix(prefix)?
        .strip_prefix(':')
        .filter(|tag| !tag.is_empty() && !tag.contains(':'))
}

/// A loaded model.
#[async_trait]
pub trait MediaTagger: Send + Sync {
    /// The tags kept for an encoded image, highest probability first.
    async fn tag(&self, image: Vec<u8>) -> TaggingResult<Vec<PredictionTagResult>>;
}

struct OnnxTagger(Arc<Tagger>);

#[async_trait]
impl MediaTagger for OnnxTagger {
    async fn tag(&self, image: Vec<u8>) -> TaggingResult<Vec<PredictionTagResult>> {
        let tags = self.0.clone().tag_image_async(image).await;
        report_device(&self.0);
        tags
    }
}

/// What was last logged about where the models run: logged again only when it changes
/// (a model is loaded for each media).
static TAGGING_DEVICE: std::sync::Mutex<Option<String>> = std::sync::Mutex::new(None);

fn report_device(tagger: &Tagger) {
    let state = if tagger.on_gpu() {
        "Tagging on the GPU".to_string()
    } else if let Some(error) = tagger.gpu_error() {
        format!("Tagging on the CPU, the GPU failed: {error}")
    } else {
        "Tagging on the CPU".to_string()
    };
    let mut last = TAGGING_DEVICE.lock().unwrap_or_else(|e| e.into_inner());
    if last.as_deref() != Some(state.as_str()) {
        log_info(LogServiceType::Scheduler, state.clone());
        *last = Some(state);
    }
}

/// How models are loaded and medias read for them. Tests put a fake one in its place.
#[async_trait]
pub trait TaggingBackend: Send + Sync {
    /// Whether the model of this plugin row can run now. A built-in model whose files
    /// are missing starts their download and answers false.
    async fn prepare(&self, plugin: &Plugin) -> RsResult<bool>;
    /// Where the model stands, for the status. Starts nothing.
    async fn state(&self, plugin: &Plugin) -> RsResult<TaggingModelState>;
    async fn load(&self, plugin: &Plugin) -> RsResult<Arc<dyn MediaTagger>>;
    /// The model's tag list, read without loading the model. A built-in model not
    /// downloaded fetches only its tag list file; the model stays not downloaded.
    async fn tag_list(&self, plugin: &Plugin) -> RsResult<Arc<TagList>>;
    /// The encoded images a media is tagged from.
    async fn images(
        &self,
        mc: &ModelController,
        library_id: &str,
        media_id: &str,
    ) -> RsResult<Vec<Vec<u8>>>;
}

/// The ONNX models: built in (files in `<config dir>/models`) or installed by hand in
/// the plugins folder.
pub struct OnnxTaggingBackend;

impl OnnxTaggingBackend {
    async fn model(plugin: &Plugin) -> RsResult<TaggingModel> {
        Ok(TaggingModel::of_plugin(plugin, &get_plugin_fodler().await?))
    }
}

async fn models_dir() -> RsResult<std::path::PathBuf> {
    Ok(get_server_local_path().await?.join("models"))
}

#[async_trait]
impl TaggingBackend for OnnxTaggingBackend {
    async fn prepare(&self, plugin: &Plugin) -> RsResult<bool> {
        Ok(match Self::model(plugin).await? {
            TaggingModel::Custom { .. } => true,
            // Skipped while its files download (logged when it starts).
            TaggingModel::Builtin(tagger) => {
                tagger.prepare(&models_dir().await?) == Readiness::Ready
            }
        })
    }

    async fn state(&self, plugin: &Plugin) -> RsResult<TaggingModelState> {
        Ok(match Self::model(plugin).await? {
            TaggingModel::Custom { files, .. } => {
                // Both are needed to load it.
                if files.model.exists() && files.tags.exists() {
                    TaggingModelState::Available
                } else {
                    TaggingModelState::Missing
                }
            }
            TaggingModel::Builtin(tagger) => {
                if tagger.files_present(&models_dir().await?) {
                    TaggingModelState::Available
                } else if tagger.downloading() {
                    TaggingModelState::Downloading
                } else {
                    TaggingModelState::Missing
                }
            }
        })
    }

    async fn load(&self, plugin: &Plugin) -> RsResult<Arc<dyn MediaTagger>> {
        let (files, description, device) = match Self::model(plugin).await? {
            TaggingModel::Custom { files, description } => {
                (files, description, TaggingDevice::Auto)
            }
            TaggingModel::Builtin(tagger) => (
                tagger.tagging_files(&models_dir().await?),
                tagger.description(),
                tagger.device(),
            ),
        };
        let device = if tagging_on_cpu() {
            TaggingDevice::Cpu
        } else {
            device
        };
        let tagger = Tagger::load_async(files, description, device).await?;
        report_device(&tagger);
        Ok(Arc::new(OnnxTagger(tagger)))
    }

    async fn tag_list(&self, plugin: &Plugin) -> RsResult<Arc<TagList>> {
        let (path, description) = match Self::model(plugin).await? {
            TaggingModel::Custom { files, description } => (files.tags, description),
            TaggingModel::Builtin(tagger) => (
                tagger.ensure_tag_list(&models_dir().await?).await?,
                tagger.description(),
            ),
        };
        Ok(read_tag_list_async(path, description.tag_list, description.id_prefix).await?)
    }

    async fn images(
        &self,
        mc: &ModelController,
        library_id: &str,
        media_id: &str,
    ) -> RsResult<Vec<Vec<u8>>> {
        mc.media_tagging_images(library_id, media_id).await
    }
}

/// Shared state of the tagging: whether a pass runs, and the backend.
pub struct TaggingService {
    running: AtomicBool,
    /// A pass was asked for while one ran: the running one goes over every library
    /// once more.
    rerun: AtomicBool,
    pub backend: Arc<dyn TaggingBackend>,
    /// The libraries, with the id prefixes of the models assigned then, whose ids still
    /// among alternative names were moved to `otherids` during this server run: the tag
    /// table is read once, not for every media a model writes on.
    moved_ai_ids: tokio::sync::Mutex<HashSet<(String, Vec<String>)>>,
}

impl Default for TaggingService {
    fn default() -> Self {
        Self::new(Arc::new(OnnxTaggingBackend))
    }
}

impl TaggingService {
    pub fn new(backend: Arc<dyn TaggingBackend>) -> Self {
        Self {
            running: AtomicBool::new(false),
            rerun: AtomicBool::new(false),
            backend,
            moved_ai_ids: tokio::sync::Mutex::new(HashSet::new()),
        }
    }
}

impl ModelController {
    /// The image classification models assigned to the library, one per plugin path,
    /// in path order.
    pub async fn library_tagging_models(&self, library_id: &str) -> RsResult<Vec<Plugin>> {
        let mut plugins = self
            .store
            .get_plugins(PluginQuery {
                kind: Some(PluginType::ImageClassification),
                library: Some(library_id.to_string()),
                ..Default::default()
            })
            .await?;
        plugins.sort_by(|a, b| a.path.cmp(&b.path));
        plugins.dedup_by(|a, b| a.path == b.path);
        Ok(plugins)
    }

    /// Whether the model of a pass is still assigned to the library: the library exists
    /// and is not being deleted, the plugin row still has it, as an image
    /// classification model of the same path.
    pub async fn tagging_model_assigned(&self, library_id: &str, model: &Plugin) -> bool {
        if self.deleting_libraries.read().await.contains(library_id)
            || !matches!(self.store.get_library(library_id).await, Ok(Some(_)))
        {
            return false;
        }
        match self.store.get_plugin(&model.id).await {
            Ok(Some(plugin)) => {
                plugin.path == model.path
                    && plugin
                        .capabilities
                        .contains(&PluginType::ImageClassification)
                    && plugin.libraries.iter().any(|library| library == library_id)
            }
            _ => false,
        }
    }

    pub fn send_tagging_progress(&self, message: TaggingProgressMessage) {
        self.broadcast_sse(SseEvent::TaggingProgress(message));
    }

    /// What one model did and has still to do in the library.
    pub async fn media_tagging_model_status(
        &self,
        library_id: &str,
        plugin: &Plugin,
    ) -> RsResult<MediaTaggingModelStatus> {
        let store = self.store.get_library_store(library_id)?;
        let version = tagging_model_version(&plugin.path);
        let counts: MediaTaggingCounts = store
            .count_media_tagging(plugin.path.clone(), version.clone(), TAGGING_MAX_ATTEMPTS)
            .await?;
        Ok(MediaTaggingModelStatus {
            plugin: plugin.id.clone(),
            path: plugin.path.clone(),
            name: plugin.name.clone(),
            version,
            start: store.get_tagging_start(plugin.path.clone()).await?,
            model: self.tagging.backend.state(plugin).await?,
            counts,
        })
    }

    /// Every model of the library with what it has still to do (library stats).
    pub async fn media_tagging_models_status(
        &self,
        library_id: &str,
    ) -> RsResult<Vec<MediaTaggingModelStatus>> {
        let mut models = Vec::new();
        for plugin in self.library_tagging_models(library_id).await? {
            models.push(self.media_tagging_model_status(library_id, &plugin).await?);
        }
        Ok(models)
    }

    pub async fn get_media_tagging_status(
        &self,
        library_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<MediaTaggingStatus> {
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        Ok(MediaTaggingStatus {
            running: self.tagging.running.load(Ordering::Relaxed),
            models: self.media_tagging_models_status(library_id).await?,
        })
    }

    /// Marks a tagging pass as running. Returns false when one already is.
    pub fn try_start_tagging_pass(&self) -> bool {
        !self.tagging.running.swap(true, Ordering::SeqCst)
    }

    pub fn finish_tagging_pass(&self) {
        self.tagging.running.store(false, Ordering::SeqCst);
    }

    /// Asks the running pass to go over every library once more when it is done.
    pub fn request_tagging_rerun(&self) {
        self.tagging.rerun.store(true, Ordering::SeqCst);
    }

    /// Whether a pass was asked for while one ran, forgetting the request.
    pub fn take_tagging_rerun(&self) -> bool {
        self.tagging.rerun.swap(false, Ordering::SeqCst)
    }

    async fn queue_tagging_pass(&self, library_id: &str) -> RsResult<()> {
        self.scheduler
            .add(
                RsTaskType::Tagging,
                RsSchedulerWhen::At(0),
                TaggingTask {
                    specific_library: Some(library_id.to_string()),
                },
            )
            .await?;
        Ok(())
    }

    /// Queues an immediate tagging pass on one library. `retry_failed` forgets the
    /// failures of its models first. Returns false when a pass is already running: the
    /// library is then handled by that pass, or by the next one.
    pub async fn start_media_tagging_task(
        &self,
        library_id: &str,
        retry_failed: bool,
        requesting_user: &ConnectedUser,
    ) -> RsResult<bool> {
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        self.cache_check_library_notcrypt(library_id).await?;
        let models = self.library_tagging_models(library_id).await?;
        if models.is_empty() {
            return Err(RsError::InvalidParams(
                "No tagging model is assigned to this library".to_string(),
            ));
        }
        if retry_failed {
            let store = self.store.get_library_store(library_id)?;
            for plugin in &models {
                store
                    .clear_media_tagging_errors(plugin.path.clone())
                    .await?;
            }
        }
        let already_running = self.tagging.running.load(Ordering::Relaxed);
        // Queued even then: the running pass may be over before the scheduler ticks.
        self.queue_tagging_pass(library_id).await?;
        Ok(!already_running)
    }

    /// Clears the start date of a model in the library, so its pass also tags the
    /// medias added before it: a full pass, started at once.
    pub async fn clear_tagging_start(
        &self,
        library_id: &str,
        plugin_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<MediaTaggingStatus> {
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        let plugin = self
            .assigned_tagging_model(library_id, plugin_id, "clear_tagging_start")
            .await?;
        let store = self.store.get_library_store(library_id)?;
        store.set_tagging_start(plugin.path.clone(), None).await?;
        if !self.cache_get_library_crypt(library_id).await {
            self.queue_tagging_pass(library_id).await?;
        }
        self.get_media_tagging_status(library_id, requesting_user)
            .await
    }

    /// Before a plugin update assigns an image classification model to libraries:
    /// gives the model its start date in each library it is newly assigned to, now
    /// when `only_new_medias`, else none (every media). Written before the assignment,
    /// so a pass that sees the model on the library always sees its start date too.
    pub(super) async fn set_tagging_starts_for_assignment(
        &self,
        model_path: &str,
        newly_assigned: &[String],
        only_new_medias: bool,
    ) -> super::error::Result<()> {
        let start = only_new_medias.then(|| get_time().as_millis() as i64);
        for library_id in newly_assigned {
            if let Some(store) = self.store.get_library_store_optional(library_id) {
                store
                    .set_tagging_start(model_path.to_string(), start)
                    .await?;
            }
        }
        Ok(())
    }

    /// The libraries a plugin update assigns the plugin to that it was not assigned to,
    /// with the model's path, when the plugin is an image classification model.
    pub(super) async fn tagging_libraries_assigned_by(
        &self,
        plugin_id: &str,
        update: &PluginForUpdate,
    ) -> super::error::Result<Option<(String, Vec<String>)>> {
        let Some(existing) = self.store.get_plugin(plugin_id).await? else {
            return Ok(None);
        };
        // The capabilities after the update.
        if !update
            .capabilities
            .as_ref()
            .unwrap_or(&existing.capabilities)
            .contains(&PluginType::ImageClassification)
        {
            return Ok(None);
        }
        let libraries = replace_add_remove_from_array(
            Some(existing.libraries.clone()),
            update.libraries.clone(),
            update.add_libraries.clone(),
            update.remove_libraries.clone(),
        )
        .unwrap_or_default();
        let newly_assigned: Vec<String> = libraries
            .into_iter()
            .filter(|library| !existing.libraries.contains(library))
            .collect();
        if newly_assigned.is_empty() {
            return Ok(None);
        }
        let path = update.path.clone().unwrap_or(existing.path);
        Ok(Some((path, newly_assigned)))
    }

    /// Refuses a plugin update that would assign an image classification model to a
    /// library that already has a model of the same id prefix (see
    /// [`Self::check_tagging_prefix_free_in`]). Checked on the libraries the update
    /// assigns it to, and on all of them when it changes the path or makes the plugin an
    /// image classification model.
    pub(super) async fn check_tagging_prefix_free(
        &self,
        plugin_id: &str,
        update: &PluginForUpdate,
    ) -> super::error::Result<()> {
        let Some(existing) = self.store.get_plugin(plugin_id).await? else {
            return Ok(());
        };
        if !update
            .capabilities
            .as_ref()
            .unwrap_or(&existing.capabilities)
            .contains(&PluginType::ImageClassification)
        {
            return Ok(());
        }
        let libraries = replace_add_remove_from_array(
            Some(existing.libraries.clone()),
            update.libraries.clone(),
            update.add_libraries.clone(),
            update.remove_libraries.clone(),
        )
        .unwrap_or_default();
        let path = update.path.clone().unwrap_or(existing.path.clone());
        let was_a_model = existing
            .capabilities
            .contains(&PluginType::ImageClassification);
        let checked: Vec<String> = if path != existing.path || !was_a_model {
            libraries
        } else {
            libraries
                .into_iter()
                .filter(|library| !existing.libraries.contains(library))
                .collect()
        };
        self.check_tagging_prefix_free_in(Some(plugin_id), &path, &checked)
            .await
    }

    /// Refuses an image classification model of `path` assigned to `libraries` when one
    /// of them already has a model of the same id prefix (the same path, or another path
    /// of the same prefix: `wd-v3.onnx` and `tagger:wd-v3`), other than the plugin row
    /// `own_id` itself. Two such models would replace each other's scores, and removing
    /// one's tags would take the other's. For a plugin added and a plugin updated, before
    /// anything is written.
    pub(super) async fn check_tagging_prefix_free_in(
        &self,
        own_id: Option<&str>,
        path: &str,
        libraries: &[String],
    ) -> super::error::Result<()> {
        if libraries.is_empty() {
            return Ok(());
        }
        let prefix = tagging_model_id_prefix(path);
        let others = self
            .store
            .get_plugins(PluginQuery {
                kind: Some(PluginType::ImageClassification),
                ..Default::default()
            })
            .await?;
        if let Some(other) = others.iter().find(|other| {
            Some(other.id.as_str()) != own_id
                && (other.path == path || tagging_model_id_prefix(&other.path) == prefix)
                && other
                    .libraries
                    .iter()
                    .any(|library| libraries.contains(library))
        }) {
            return Err(super::error::Error::TaggingModelPrefixAssigned(
                other.name.clone(),
            ));
        }
        Ok(())
    }

    /// After a plugin update assigned a model to libraries: their pass starts at once.
    pub(super) async fn queue_tagging_passes(&self, libraries: &[String]) {
        for library_id in libraries {
            if self.cache_get_library_crypt(library_id).await {
                continue;
            }
            if let Err(error) = self.queue_tagging_pass(library_id).await {
                log_error(
                    LogServiceType::Scheduler,
                    format!("Unable to queue the tagging of library {library_id}: {error:#}"),
                );
            }
        }
    }

    /// The images a media is tagged from, as the import tags it: the stored thumbnail
    /// of a photo, the thumbnail and frames of a video (`video_processing_images`).
    pub async fn media_tagging_images(
        &self,
        library_id: &str,
        media_id: &str,
    ) -> RsResult<Vec<Vec<u8>>> {
        self.cache_check_library_notcrypt(library_id).await?;
        let user = &ConnectedUser::ServerAdmin;
        let store = self.store.get_library_store(library_id)?;
        let source =
            store
                .get_media_source(media_id)
                .await?
                .ok_or(SourcesError::UnableToFindMedia(
                    library_id.to_string(),
                    media_id.to_string(),
                    "media_tagging_images".to_string(),
                ))?;
        if source.kind == FileType::Video {
            Ok(self
                .video_processing_images(library_id, media_id, user)
                .await?
                .into_iter()
                .map(|image| image.buffer)
                .collect())
        } else {
            let reader = self.media_image(library_id, media_id, None, user).await?;
            Ok(vec![
                convert_image_reader(reader.stream, image::ImageFormat::Png, None, true).await?,
            ])
        }
    }

    /// Tags a media with one model, from its images, and records that the model did
    /// (only when its tags are written and it had images to look at). A failure is
    /// recorded against the media, unless the library is briefly unreadable.
    ///
    /// The model runs first. What it saw is written, and recorded, under the library's
    /// tagging write gate, once checked that the model is still assigned to the library:
    /// a model taken off the library, its tags removed while it ran, writes nothing back
    /// ([`ModelTagging::NoLongerAssigned`]).
    #[allow(clippy::too_many_arguments)]
    pub async fn tag_media_with_model(
        &self,
        library_id: &str,
        media_id: &str,
        plugin: &Plugin,
        tagger: &dyn MediaTagger,
        images: &[&[u8]],
        insert_tags: bool,
        notif: bool,
        requesting_user: &ConnectedUser,
    ) -> RsResult<ModelTagging> {
        let predictions = run_model(tagger, images).await;
        if !insert_tags {
            return predictions.map(ModelTagging::Tagged);
        }
        let gate = self.tagging_write_gate(library_id).await;
        let _writing = gate.read().await;
        let assigned = self.library_tagging_models(library_id).await?;
        if !assigned.iter().any(|model| model.path == plugin.path) {
            return Ok(ModelTagging::NoLongerAssigned(
                predictions.unwrap_or_default(),
            ));
        }
        let result = match predictions {
            Ok(predictions) if images.is_empty() => Ok(predictions),
            Ok(predictions) => {
                // The ids of the library's models still among alternative names first:
                // the tags the model gave before, and those another model shares, are
                // found by id.
                match self.move_tagging_ai_ids(library_id, &assigned).await {
                    Ok(()) => self
                        .write_model_tags(
                            library_id,
                            media_id,
                            plugin,
                            &predictions,
                            notif,
                            requesting_user,
                        )
                        .await
                        .map(|()| predictions),
                    Err(error) => Err(error),
                }
            }
            Err(error) => Err(error),
        };
        let store = self.store.get_library_store(library_id)?;
        let version = tagging_model_version(&plugin.path);
        match &result {
            Ok(_) if !images.is_empty() => {
                store
                    .mark_media_tagged(media_id.to_string(), plugin.path.clone(), version)
                    .await?;
            }
            Ok(_) => {}
            Err(RsError::Model(ModelError::LibraryEncryptionUnavailable(_))) => {}
            Err(error) => {
                store
                    .mark_media_tagging_error(
                        media_id.to_string(),
                        plugin.path.clone(),
                        version,
                        format!("{:#}", error),
                    )
                    .await?;
            }
        }
        result.map(ModelTagging::Tagged)
    }

    /// Records a failed attempt of a model on a media whose images could not be read,
    /// under the library's tagging write gate, only while the model is still assigned:
    /// no failure row comes back after a removal of the model's tags. Returns whether it
    /// was recorded.
    pub async fn record_media_tagging_failure(
        &self,
        library_id: &str,
        media_id: &str,
        plugin: &Plugin,
        error: &RsError,
    ) -> RsResult<bool> {
        let gate = self.tagging_write_gate(library_id).await;
        let _writing = gate.read().await;
        if !self
            .library_tagging_models(library_id)
            .await?
            .iter()
            .any(|model| model.path == plugin.path)
        {
            return Ok(false);
        }
        self.store
            .get_library_store(library_id)?
            .mark_media_tagging_error(
                media_id.to_string(),
                plugin.path.clone(),
                tagging_model_version(&plugin.path),
                format!("{:#}", error),
            )
            .await?;
        Ok(true)
    }

    /// Moves the ids of the models `assigned` to the library still among alternative
    /// names to `otherids`, once per library and set of models for the server run (see
    /// `TaggingService::moved_ai_ids`).
    async fn move_tagging_ai_ids(&self, library_id: &str, assigned: &[Plugin]) -> RsResult<()> {
        let mut prefixes: Vec<String> = assigned
            .iter()
            .map(|model| tagging_model_id_prefix(&model.path))
            .collect();
        prefixes.sort();
        prefixes.dedup();
        let key = (library_id.to_string(), prefixes);
        // Held while moving: two medias written at once read the tag table once.
        let mut moved = self.tagging.moved_ai_ids.lock().await;
        if moved.contains(&key) {
            return Ok(());
        }
        self.store
            .get_library_store(library_id)?
            .move_model_ai_ids(key.1.clone())
            .await?;
        moved.insert(key);
        Ok(())
    }

    /// The tagging write gate of a library (see `tagging_write_gates`).
    pub(super) async fn tagging_write_gate(
        &self,
        library_id: &str,
    ) -> Arc<tokio::sync::RwLock<()>> {
        let mut gates = self.tagging_write_gates.write().await;
        gates.entry(library_id.to_string()).or_default().clone()
    }

    /// Writes what a model saw on a media. The scores the model gave the media before
    /// are replaced in the same transaction as the new ones are written
    /// (`replace_media_model_tags`): a media tagged again, by a newer version or by hand,
    /// keeps only what the model gives now.
    async fn write_model_tags(
        &self,
        library_id: &str,
        media_id: &str,
        plugin: &Plugin,
        predictions: &[PredictionTagResult],
        notif: bool,
        requesting_user: &ConnectedUser,
    ) -> RsResult<()> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let store = self.store.get_library_store(library_id)?;
        let prefix = tagging_model_id_prefix(&plugin.path);
        let folder = tag_folder(&plugin.path);
        let mut scores: Vec<(String, u16)> = Vec::new();
        for tag in predictions {
            let Some(db_tag) = self
                .get_ai_tag(library_id, tag.tag.clone(), folder, requesting_user)
                .await?
            else {
                continue;
            };
            // 1 marks a person's choice: a model scores 2 to 100.
            let score = (tag.probability.round() as u16).clamp(2, 100);
            match scores.iter_mut().find(|(id, _)| *id == db_tag.id) {
                Some((_, known)) => *known = (*known).max(score),
                None => scores.push((db_tag.id, score)),
            }
        }
        // The old scores off and the new ones on in one transaction.
        let (removed, added) = store
            .replace_media_model_tags(media_id.to_string(), prefix, scores)
            .await?;
        if notif && (removed > 0 || added > 0) {
            // One event of the media, whatever changed.
            self.send_media_tagged(library_id, media_id).await;
        }
        Ok(())
    }

    /// An image classification model assigned to the library, by its plugin row id.
    async fn assigned_tagging_model(
        &self,
        library_id: &str,
        plugin_id: &str,
        action: &str,
    ) -> RsResult<Plugin> {
        Ok(self
            .library_tagging_models(library_id)
            .await?
            .into_iter()
            .find(|plugin| plugin.id == plugin_id)
            .ok_or_else(|| {
                SourcesError::UnableToFindPlugin(plugin_id.to_string(), action.to_string())
            })?)
    }

    /// Re-tagging, only when asked: the medias the model tagged in an older version (not
    /// legacy), or with `all` every media it tagged, become pending again, their failures
    /// forgotten, and a pass starts at once. Tagged again, a media loses the tags the
    /// model gave it before (`write_model_tags`). A media added before the model's start
    /// date is left as it is.
    pub async fn retag_media_tagging(
        &self,
        library_id: &str,
        plugin_id: &str,
        all: bool,
        requesting_user: &ConnectedUser,
    ) -> RsResult<MediaTaggingStatus> {
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        self.cache_check_library_notcrypt(library_id).await?;
        let plugin = self
            .assigned_tagging_model(library_id, plugin_id, "retag_media_tagging")
            .await?;
        let store = self.store.get_library_store(library_id)?;
        let reset = store
            .reset_media_tagging(
                plugin.path.clone(),
                self.library_tagging_models(library_id)
                    .await?
                    .iter()
                    .map(|model| tagging_model_id_prefix(&model.path))
                    .collect(),
                tagging_model_version(&plugin.path),
                all,
            )
            .await?;
        log_info(
            LogServiceType::Scheduler,
            format!(
                "{reset} medias of library {library_id} to tag again with {}",
                plugin.path
            ),
        );
        self.queue_tagging_pass(library_id).await?;
        self.get_media_tagging_status(library_id, requesting_user)
            .await
    }

    /// Takes the tags of a model off the library, once the model is no longer assigned to
    /// it (taking a model off a library keeps its tags): its scores on the medias, the AI
    /// tags this leaves empty and its folders, and what it did in the library with its
    /// start date (see `docs/TAGGING.md` "Removing a model's tags"). Answers the status
    /// of the models left.
    pub async fn remove_tagging_model_tags(
        &self,
        library_id: &str,
        plugin_id: &str,
        requesting_user: &ConnectedUser,
    ) -> RsResult<MediaTaggingStatus> {
        check_library_wide_access(requesting_user)?;
        requesting_user.check_library_role(library_id, LibraryRole::Admin)?;
        let plugin = self
            .store
            .get_plugin(plugin_id)
            .await?
            .filter(|plugin| {
                plugin
                    .capabilities
                    .contains(&PluginType::ImageClassification)
            })
            .ok_or_else(|| {
                SourcesError::UnableToFindPlugin(
                    plugin_id.to_string(),
                    "remove_tagging_model_tags".to_string(),
                )
            })?;
        // No write of the model goes on meanwhile: one that started before it was taken
        // off the library has written and recorded what it saw, a later one sees it is
        // no longer assigned (`tag_media_with_model`).
        let gate = self.tagging_write_gate(library_id).await;
        let removing = gate.write().await;
        let assigned = self.library_tagging_models(library_id).await?;
        // The removal works by id prefix: a model assigned with the same path, or another
        // path of the same prefix (`wd-v3.onnx` and `tagger:wd-v3`), would lose its tags.
        let prefix = tagging_model_id_prefix(&plugin.path);
        if let Some(model) = assigned.iter().find(|model| {
            model.path == plugin.path || tagging_model_id_prefix(&model.path) == prefix
        }) {
            return Err(super::error::Error::TaggingModelStillAssigned(model.name.clone()).into());
        }
        let others = assigned
            .iter()
            .map(|model| tagging_model_id_prefix(&model.path))
            .collect();
        let store = self.store.get_library_store(library_id)?;
        let removed = store
            .remove_model_tags(
                plugin.path.clone(),
                prefix,
                others,
                tag_folder(&plugin.path).map(str::to_string),
            )
            .await?;
        drop(removing);
        log_info(
            LogServiceType::Other,
            format!(
                "Removed the tags of {} from library {library_id}: {} medias changed, {} tags deleted",
                plugin.path,
                removed.medias.len(),
                removed.tags.len()
            ),
        );
        // A few events, not one per media nor per tag: a model may have tagged tens of
        // thousands of medias with thousands of tags.
        for tags in removed.tags.chunks(ITEMS_AN_EVENT) {
            self.send_tags(TagMessage {
                library: library_id.to_string(),
                tags: tags
                    .iter()
                    .map(|tag| TagWithAction {
                        tag: tag.clone(),
                        action: ElementAction::Deleted,
                    })
                    .collect(),
            });
        }
        for tags in removed.updated.chunks(ITEMS_AN_EVENT) {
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
        if !removed.medias.is_empty() {
            let (mc, library) = (self.clone(), library_id.to_string());
            tokio::spawn(async move {
                mc.send_media_update_events(&library, &removed.medias, &ConnectedUser::ServerAdmin)
                    .await;
            });
        }
        self.get_media_tagging_status(library_id, requesting_user)
            .await
    }

    /// One media event once a pass tagged a media, rather than one per tag.
    pub async fn send_media_tagged(&self, library_id: &str, media_id: &str) {
        match self
            .get_media(
                library_id,
                media_id.to_string(),
                &ConnectedUser::ServerAdmin,
            )
            .await
        {
            Ok(Some(media)) => self.send_media(MediasMessage {
                library: library_id.to_string(),
                medias: vec![MediaWithAction {
                    media,
                    action: ElementAction::Updated,
                }],
            }),
            Ok(None) => {}
            Err(error) => log_error(
                LogServiceType::Scheduler,
                format!("Unable to read media {media_id} once tagged: {error:#}"),
            ),
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Mutex, atomic::AtomicUsize};

    use super::*;
    use crate::{
        domain::{
            library::ServerLibrary,
            media::{FileType, MediaForAdd, MediaForAddExt},
            plugin::{PluginForAdd, PluginForInsert},
        },
        model::medias::VideoProcessingImage,
        tools::{scheduler::RsSchedulerTask, tagging::PredictionTag},
    };

    const LIBRARY: &str = "tagging-library";
    const PLUGIN: &str = "fake-plugin";
    const PATH: &str = "fake.onnx";
    const ADMIN: ConnectedUser = ConnectedUser::ServerAdmin;

    /// Tags every image `dog` (or `predictions`); images of the medias in `unreadable`
    /// cannot be read.
    #[derive(Default)]
    struct FakeBackend {
        loads: AtomicUsize,
        /// The tags `(id, name)` the model gives every image; none: `dog`.
        predictions: Mutex<Vec<(String, String)>>,
        broken: bool,
        unreadable: Mutex<Vec<String>>,
        /// No image can be read, as while the encryption of the library changes.
        locked: std::sync::atomic::AtomicBool,
        /// Set: the model loaded next takes itself off the library as it tags.
        unassign_while_tagging: Mutex<Option<ModelController>>,
    }

    /// Takes the model off the library while it tags the first image, then sees `dog`.
    struct UnassigningTagger(tokio::sync::Mutex<Option<ModelController>>);

    #[async_trait]
    impl MediaTagger for UnassigningTagger {
        async fn tag(&self, image: Vec<u8>) -> TaggingResult<Vec<PredictionTagResult>> {
            if let Some(mc) = self.0.lock().await.take() {
                mc.update_plugin(
                    PLUGIN,
                    PluginForUpdate {
                        remove_libraries: Some(vec![LIBRARY.into()]),
                        ..Default::default()
                    },
                    &ADMIN,
                )
                .await
                .unwrap();
            }
            FakeTagger(vec![("fake:1".into(), "dog".into())])
                .tag(image)
                .await
        }
    }

    struct FakeTagger(Vec<(String, String)>);

    #[async_trait]
    impl MediaTagger for FakeTagger {
        async fn tag(&self, _image: Vec<u8>) -> TaggingResult<Vec<PredictionTagResult>> {
            Ok(self
                .0
                .iter()
                .map(|(id, name)| PredictionTagResult {
                    probability: 87.4,
                    tag: PredictionTag {
                        id: id.clone(),
                        name: name.clone(),
                        ..Default::default()
                    },
                })
                .collect())
        }
    }

    #[async_trait]
    impl TaggingBackend for FakeBackend {
        async fn prepare(&self, _plugin: &Plugin) -> RsResult<bool> {
            Ok(true)
        }
        async fn state(&self, _plugin: &Plugin) -> RsResult<TaggingModelState> {
            Ok(TaggingModelState::Available)
        }
        async fn load(&self, _plugin: &Plugin) -> RsResult<Arc<dyn MediaTagger>> {
            self.loads.fetch_add(1, Ordering::SeqCst);
            if self.broken {
                return Err(RsError::Error("the model cannot load".into()));
            }
            if let Some(mc) = self.unassign_while_tagging.lock().unwrap().take() {
                return Ok(Arc::new(UnassigningTagger(tokio::sync::Mutex::new(Some(
                    mc,
                )))));
            }
            let mut predictions = self.predictions.lock().unwrap().clone();
            if predictions.is_empty() {
                predictions.push(("fake:1".into(), "dog".into()));
            }
            Ok(Arc::new(FakeTagger(predictions)))
        }
        async fn tag_list(&self, _plugin: &Plugin) -> RsResult<Arc<TagList>> {
            Err(RsError::Error("no tag list".into()))
        }
        async fn images(
            &self,
            _mc: &ModelController,
            _library_id: &str,
            media_id: &str,
        ) -> RsResult<Vec<Vec<u8>>> {
            if self.locked.load(Ordering::SeqCst) {
                return Err(super::super::error::Error::LibraryEncryptionUnavailable(
                    LIBRARY.into(),
                )
                .into());
            }
            if self
                .unreadable
                .lock()
                .unwrap()
                .iter()
                .any(|id| id == media_id)
            {
                return Err(RsError::Error("unreadable".into()));
            }
            Ok(vec![vec![1, 2, 3]])
        }
    }

    /// A controller with the library, a fake model row (not assigned yet) and `backend`.
    async fn controller(backend: Arc<FakeBackend>) -> ModelController {
        let mut mc = ModelController::for_tests(LIBRARY).await;
        mc.tagging = Arc::new(TaggingService::new(backend));
        mc.store
            .add_library(ServerLibrary {
                id: LIBRARY.into(),
                name: "Tagging".into(),
                source: "PathProvider".into(),
                root: Some(std::env::temp_dir().to_string_lossy().to_string()),
                ..Default::default()
            })
            .await
            .unwrap();
        mc.store
            .add_plugin(PluginForInsert {
                id: PLUGIN.into(),
                plugin: PluginForAdd {
                    name: "Fake".into(),
                    path: PATH.into(),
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
        mc
    }

    async fn add_media(mc: &ModelController, id: &str, kind: FileType) {
        mc.store
            .get_library_store(LIBRARY)
            .unwrap()
            .add_media(
                MediaForAdd {
                    name: format!("{id}.file"),
                    kind,
                    ..Default::default()
                }
                .into_insert_with_id(id.to_string()),
            )
            .await
            .unwrap();
    }

    async fn assign(mc: &ModelController, only_new_medias: bool) {
        mc.update_plugin(
            PLUGIN,
            PluginForUpdate {
                add_libraries: Some(vec![LIBRARY.into()]),
                only_new_medias,
                ..Default::default()
            },
            &ADMIN,
        )
        .await
        .unwrap();
    }

    async fn model_status(mc: &ModelController) -> MediaTaggingModelStatus {
        let status = mc.get_media_tagging_status(LIBRARY, &ADMIN).await.unwrap();
        assert_eq!(status.models.len(), 1);
        status.models.into_iter().next().unwrap()
    }

    fn counts(status: &MediaTaggingModelStatus) -> (u64, u64, u64, u64, u64) {
        let c = &status.counts;
        (c.total, c.done, c.pending, c.failed, c.skipped)
    }

    async fn media_tags(mc: &ModelController, id: &str) -> Vec<String> {
        let media = mc
            .get_media(LIBRARY, id.to_string(), &ADMIN)
            .await
            .unwrap()
            .unwrap();
        let mut names = Vec::new();
        for tag in media.relations.and_then(|r| r.tags).unwrap_or_default() {
            let tag = mc.get_tag(LIBRARY, tag.id, &ADMIN).await.unwrap().unwrap();
            names.push(tag.name);
        }
        names
    }

    #[tokio::test]
    async fn assigned_only_for_new_medias_the_older_ones_are_skipped() {
        let mc = controller(Arc::new(FakeBackend::default())).await;
        add_media(&mc, "old", FileType::Photo).await;
        assign(&mc, true).await;
        // With the assignment: no moment where the old media is pending.
        let status = model_status(&mc).await;
        assert!(status.start.is_some());
        assert_eq!(status.version, CUSTOM_VERSION);
        assert_eq!(counts(&status), (1, 0, 0, 0, 1));
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        add_media(&mc, "new", FileType::Video).await;
        assert_eq!(counts(&model_status(&mc).await), (2, 0, 1, 0, 1));

        // Updating the plugin again keeps the choice of a library already assigned.
        assign(&mc, false).await;
        assert!(model_status(&mc).await.start.is_some());

        // Cleared by hand: a full pass, the old media too.
        let cleared = mc
            .clear_tagging_start(LIBRARY, PLUGIN, &ADMIN)
            .await
            .unwrap();
        assert_eq!(cleared.models[0].start, None);
        assert_eq!(counts(&cleared.models[0]), (2, 0, 2, 0, 0));
        // Only for a model of the library.
        assert!(
            mc.clear_tagging_start(LIBRARY, "another", &ADMIN)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn assigned_by_default_every_media_is_pending_even_after_an_earlier_choice() {
        let mc = controller(Arc::new(FakeBackend::default())).await;
        add_media(&mc, "old", FileType::Photo).await;
        assign(&mc, true).await;
        // Taken off the library, then assigned again without the option.
        mc.update_plugin(
            PLUGIN,
            PluginForUpdate {
                remove_libraries: Some(vec![LIBRARY.into()]),
                ..Default::default()
            },
            &ADMIN,
        )
        .await
        .unwrap();
        assign(&mc, false).await;
        let status = model_status(&mc).await;
        assert_eq!(status.start, None);
        assert_eq!(counts(&status), (1, 0, 1, 0, 0));
    }

    #[tokio::test]
    async fn import_tagging_records_the_model_as_done() {
        let backend = Arc::new(FakeBackend::default());
        let mc = controller(backend.clone()).await;
        assign(&mc, false).await;
        add_media(&mc, "video", FileType::Video).await;
        add_media(&mc, "preview", FileType::Video).await;
        let images = [VideoProcessingImage {
            buffer: vec![1, 2, 3],
            video_s: None,
        }];

        // Without writing its tags (a preview), the model did not tag the media.
        let predicted = mc
            .prediction_with_video_images(LIBRARY, "preview", false, &ADMIN, false, Some(&images))
            .await
            .unwrap();
        assert_eq!(predicted.len(), 1);
        assert_eq!(counts(&model_status(&mc).await), (2, 0, 2, 0, 0));

        mc.prediction_with_video_images(LIBRARY, "video", true, &ADMIN, false, Some(&images))
            .await
            .unwrap();
        assert_eq!(media_tags(&mc, "video").await, ["dog"]);
        assert_eq!(counts(&model_status(&mc).await), (2, 1, 1, 0, 0));
        // So the pass leaves it alone.
        TaggingTask {
            specific_library: Some(LIBRARY.into()),
        }
        .execute(mc.clone())
        .await
        .unwrap();
        assert_eq!(counts(&model_status(&mc).await), (2, 2, 0, 0, 0));
    }

    #[tokio::test]
    async fn a_reader_of_the_library_cannot_tag_nor_charge_an_attempt() {
        use crate::{
            domain::library::{LibraryLimits, LibraryRole, LibraryType},
            model::users::{ServerUser, ServerUserLibrariesRights, UserRole},
        };
        let backend = Arc::new(FakeBackend::default());
        let mc = controller(backend.clone()).await;
        assign(&mc, false).await;
        add_media(&mc, "photo", FileType::Photo).await;
        let reader = ConnectedUser::Server(ServerUser {
            id: "reader".to_string(),
            name: "reader".to_string(),
            role: UserRole::Read,
            preferences: Default::default(),
            libraries: vec![ServerUserLibrariesRights {
                id: LIBRARY.to_string(),
                name: "Tagging".to_string(),
                kind: LibraryType::Photos,
                roles: vec![LibraryRole::Read],
                limits: LibraryLimits::default(),
            }],
        });
        let images = [VideoProcessingImage {
            buffer: vec![1, 2, 3],
            video_s: None,
        }];
        for insert_tags in [true, true, true, false] {
            assert!(
                mc.prediction_with_video_images(
                    LIBRARY,
                    "photo",
                    insert_tags,
                    &reader,
                    false,
                    Some(&images)
                )
                .await
                .is_err()
            );
        }
        // No model ran, no attempt was charged: the media is still pending.
        assert_eq!(backend.loads.load(Ordering::SeqCst), 0);
        assert!(media_tags(&mc, "photo").await.is_empty());
        assert_eq!(counts(&model_status(&mc).await), (1, 0, 1, 0, 0));
    }

    #[tokio::test]
    async fn a_share_link_to_one_file_neither_tags_nor_changes_the_tagging_of_the_library() {
        use crate::tools::auth::{ClaimsLocal, ClaimsLocalType};
        let backend = Arc::new(FakeBackend::default());
        let mc = controller(backend.clone()).await;
        add_media(&mc, "old", FileType::Photo).await;
        assign(&mc, true).await;
        let shared = ConnectedUser::Share(ClaimsLocal {
            cr: "share".to_string(),
            kind: ClaimsLocalType::File(LIBRARY.to_string(), "old".to_string()),
            exp: ClaimsLocal::generate_seconds(3600),
        });
        let images = [VideoProcessingImage {
            buffer: vec![1, 2, 3],
            video_s: None,
        }];
        assert!(
            mc.prediction_with_video_images(LIBRARY, "old", true, &shared, false, Some(&images))
                .await
                .is_err()
        );
        assert!(
            mc.start_media_tagging_task(LIBRARY, true, &shared)
                .await
                .is_err()
        );
        assert!(
            mc.clear_tagging_start(LIBRARY, PLUGIN, &shared)
                .await
                .is_err()
        );
        // No model ran, the start date is kept and the old media still skipped.
        assert_eq!(backend.loads.load(Ordering::SeqCst), 0);
        let status = model_status(&mc).await;
        assert!(status.start.is_some());
        assert_eq!(counts(&status), (1, 0, 0, 0, 1));
    }

    #[tokio::test]
    async fn a_library_that_cannot_be_read_interrupts_the_pass_and_charges_nothing() {
        let backend = Arc::new(FakeBackend::default());
        let mc = controller(backend.clone()).await;
        for id in ["a", "b"] {
            add_media(&mc, id, FileType::Photo).await;
        }
        backend.locked.store(true, Ordering::SeqCst);
        assign(&mc, false).await;
        let mut events = mc.sse_tx.subscribe();
        TaggingTask {
            specific_library: Some(LIBRARY.into()),
        }
        .execute(mc.clone())
        .await
        .unwrap();
        let mut last = None;
        while let Ok(event) = events.try_recv() {
            if let SseEvent::TaggingProgress(message) = event {
                last = Some(message);
            }
        }
        // Each media tried once: interrupted, never above its total, still pending.
        let last = last.unwrap();
        assert_eq!(last.state, TaggingPassState::Interrupted);
        assert_eq!((last.processed, last.tagged, last.total), (2, 0, 2));
        assert_eq!(counts(&model_status(&mc).await), (2, 0, 2, 0, 0));
    }

    #[tokio::test]
    async fn a_pass_asked_for_while_one_runs_is_run_by_it_once_done() {
        let mc = controller(Arc::new(FakeBackend::default())).await;
        add_media(&mc, "a", FileType::Photo).await;
        assign(&mc, false).await;
        // A pass runs: the one asked for does nothing itself.
        assert!(mc.try_start_tagging_pass());
        TaggingTask {
            specific_library: Some(LIBRARY.into()),
        }
        .execute(mc.clone())
        .await
        .unwrap();
        assert_eq!(counts(&model_status(&mc).await), (1, 0, 1, 0, 0));
        mc.finish_tagging_pass();
        // The running pass, here over another library, goes over every library again.
        TaggingTask {
            specific_library: Some("another-library".into()),
        }
        .execute(mc.clone())
        .await
        .unwrap();
        assert_eq!(counts(&model_status(&mc).await), (1, 1, 0, 0, 0));
        assert!(!mc.take_tagging_rerun());
        assert!(mc.try_start_tagging_pass());
    }

    #[tokio::test]
    async fn the_pass_tags_the_pending_medias_and_records_failures() {
        let backend = Arc::new(FakeBackend::default());
        let mc = controller(backend.clone()).await;
        for id in ["a", "b", "c"] {
            add_media(&mc, id, FileType::Photo).await;
        }
        add_media(&mc, "album", FileType::Album).await;
        backend.unreadable.lock().unwrap().push("c".into());
        let mut events = mc.sse_tx.subscribe();
        assign(&mc, false).await;
        assert_eq!(counts(&model_status(&mc).await), (3, 0, 3, 0, 0));

        let task = TaggingTask {
            specific_library: Some(LIBRARY.into()),
        };
        task.execute(mc.clone()).await.unwrap();
        assert_eq!(media_tags(&mc, "a").await, ["dog"]);
        assert_eq!(media_tags(&mc, "b").await, ["dog"]);
        assert!(media_tags(&mc, "c").await.is_empty());
        // c failed once: pending until it reaches its attempts.
        assert_eq!(counts(&model_status(&mc).await), (3, 2, 1, 0, 0));
        assert_eq!(backend.loads.load(Ordering::SeqCst), 1);

        let mut progress = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let SseEvent::TaggingProgress(message) = event {
                progress.push((message.state, message.processed, message.tagged));
            }
        }
        // Started, one event per media (in the order of the queue), then completed.
        assert_eq!(progress.len(), 5);
        assert_eq!(progress[0], (TaggingPassState::Started, 0, 0));
        for (index, (state, processed, _)) in progress[1..4].iter().enumerate() {
            assert_eq!(
                (*state, *processed),
                (TaggingPassState::Running, index as u64 + 1)
            );
        }
        assert_eq!(progress[4], (TaggingPassState::Completed, 3, 2));

        // Two more passes give up on it; then there is nothing to do, nothing loaded.
        // (A pass retries the failures from before the millisecond it started.)
        for _ in 0..2 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
            task.execute(mc.clone()).await.unwrap();
        }
        assert_eq!(counts(&model_status(&mc).await), (3, 2, 0, 1, 0));
        let loads = backend.loads.load(Ordering::SeqCst);
        task.execute(mc.clone()).await.unwrap();
        assert_eq!(backend.loads.load(Ordering::SeqCst), loads);

        // Tried again on request, and readable now.
        backend.unreadable.lock().unwrap().clear();
        assert!(
            mc.start_media_tagging_task(LIBRARY, true, &ADMIN)
                .await
                .unwrap()
        );
        task.execute(mc.clone()).await.unwrap();
        assert_eq!(counts(&model_status(&mc).await), (3, 3, 0, 0, 0));
    }

    #[tokio::test]
    async fn a_model_that_cannot_load_charges_no_media() {
        let backend = Arc::new(FakeBackend {
            broken: true,
            ..Default::default()
        });
        let mc = controller(backend.clone()).await;
        add_media(&mc, "a", FileType::Photo).await;
        assign(&mc, false).await;
        let mut events = mc.sse_tx.subscribe();
        for _ in 0..4 {
            TaggingTask {
                specific_library: Some(LIBRARY.into()),
            }
            .execute(mc.clone())
            .await
            .unwrap();
        }
        assert_eq!(backend.loads.load(Ordering::SeqCst), 4);
        assert_eq!(counts(&model_status(&mc).await), (1, 0, 1, 0, 0));
        let mut states = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let SseEvent::TaggingProgress(message) = event {
                states.push(message.state);
            }
        }
        assert_eq!(
            states[..2],
            [TaggingPassState::Started, TaggingPassState::Failed]
        );
    }

    /// The tags `(id, name)` the model now gives every image.
    fn sees(backend: &FakeBackend, tags: &[(&str, &str)]) {
        *backend.predictions.lock().unwrap() = tags
            .iter()
            .map(|(id, name)| (id.to_string(), name.to_string()))
            .collect();
    }

    async fn sorted_tags(mc: &ModelController, id: &str) -> Vec<String> {
        let mut names = media_tags(mc, id).await;
        names.sort();
        names
    }

    /// A score the model of id prefix `model` gave the media.
    async fn model_score(mc: &ModelController, media: &str, tag: &str, conf: u16, model: &str) {
        mc.store
            .get_library_store(LIBRARY)
            .unwrap()
            .add_media_model_tags(media.into(), model.into(), vec![(tag.into(), conf)])
            .await
            .unwrap();
    }

    async fn tag_media(mc: &ModelController, media: &str, tag: &str, conf: Option<u16>) {
        mc.update_media(
            LIBRARY,
            media.to_string(),
            MediaForUpdate {
                add_tags: Some(vec![MediaItemReference {
                    id: tag.to_string(),
                    conf,
                    model: None,
                }]),
                ..Default::default()
            },
            false,
            &ADMIN,
        )
        .await
        .unwrap();
    }

    async fn new_tag(
        mc: &ModelController,
        name: &str,
        parent: Option<String>,
        generated: bool,
        ids: &[&str],
    ) -> String {
        mc.add_tag(
            LIBRARY,
            crate::domain::tag::TagForAdd {
                name: name.into(),
                parent,
                generated,
                otherids: (!ids.is_empty()).then(|| {
                    rs_plugin_common_interfaces::domain::other_ids::OtherIds(
                        ids.iter().map(|id| id.to_string()).collect(),
                    )
                }),
                ..Default::default()
            },
            &ADMIN,
        )
        .await
        .unwrap()
        .id
    }

    async fn tag_named(mc: &ModelController, name: &str) -> Option<String> {
        mc.get_tags(LIBRARY, Default::default(), &ADMIN)
            .await
            .unwrap()
            .into_iter()
            .find(|tag| tag.name == name)
            .map(|tag| tag.id)
    }

    fn reader() -> ConnectedUser {
        use crate::{
            domain::library::{LibraryLimits, LibraryType},
            model::users::{ServerUser, ServerUserLibrariesRights, UserRole},
        };
        ConnectedUser::Server(ServerUser {
            id: "reader".to_string(),
            name: "reader".to_string(),
            role: UserRole::Read,
            preferences: Default::default(),
            libraries: vec![ServerUserLibrariesRights {
                id: LIBRARY.to_string(),
                name: "Tagging".to_string(),
                kind: LibraryType::Photos,
                roles: vec![LibraryRole::Read, LibraryRole::Write],
                limits: LibraryLimits::default(),
            }],
        })
    }

    #[tokio::test]
    async fn a_retag_tags_again_the_outdated_medias_or_all_replacing_only_the_models_scores() {
        let backend = Arc::new(FakeBackend::default());
        let mc = controller(backend.clone()).await;
        assign(&mc, false).await;
        for id in ["a", "b"] {
            add_media(&mc, id, FileType::Photo).await;
        }
        let task = TaggingTask {
            specific_library: Some(LIBRARY.into()),
        };
        task.execute(mc.clone()).await.unwrap();
        assert_eq!(sorted_tags(&mc, "a").await, ["dog"]);
        assert_eq!(sorted_tags(&mc, "b").await, ["dog"]);
        // b was tagged by an older version: done, outdated, not tagged again by itself.
        let store = mc.store.get_library_store(LIBRARY).unwrap();
        store
            .mark_media_tagged("b".into(), PATH.into(), "custom-before".into())
            .await
            .unwrap();
        let status = model_status(&mc).await;
        assert_eq!(
            (counts(&status), status.counts.outdated),
            ((2, 2, 0, 0, 0), 1)
        );
        task.execute(mc.clone()).await.unwrap();
        assert_eq!(model_status(&mc).await.counts.outdated, 1);

        // A person's choices on a: the AI tag made theirs, and a tag of their own.
        let dog = tag_named(&mc, "dog").await.unwrap();
        let mine = new_tag(&mc, "mine", None, false, &[]).await;
        tag_media(&mc, "a", &dog, None).await;
        tag_media(&mc, "a", &mine, None).await;

        // The model now sees a cat. By default only the outdated media is tagged again,
        // and keeps only what the model gives now.
        sees(&backend, &[("fake:2", "cat")]);
        let status = mc
            .retag_media_tagging(LIBRARY, PLUGIN, false, &ADMIN)
            .await
            .unwrap();
        let model = &status.models[0];
        assert_eq!((counts(model), model.counts.outdated), ((2, 1, 1, 0, 0), 0));
        task.execute(mc.clone()).await.unwrap();
        assert_eq!(sorted_tags(&mc, "b").await, ["cat"]);
        assert_eq!(sorted_tags(&mc, "a").await, ["dog", "mine"]);

        // Every media, a person's choices kept.
        let status = mc
            .retag_media_tagging(LIBRARY, PLUGIN, true, &ADMIN)
            .await
            .unwrap();
        assert_eq!(counts(&status.models[0]), (2, 0, 2, 0, 0));
        sees(&backend, &[("fake:3", "bird")]);
        task.execute(mc.clone()).await.unwrap();
        assert_eq!(sorted_tags(&mc, "a").await, ["bird", "dog", "mine"]);
        assert_eq!(sorted_tags(&mc, "b").await, ["bird"]);
        assert_eq!(counts(&model_status(&mc).await), (2, 2, 0, 0, 0));

        // Only a model of the library.
        assert!(
            mc.retag_media_tagging(LIBRARY, "another", false, &ADMIN)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn removing_a_models_tags_waits_for_it_to_leave_and_keeps_what_is_not_only_its() {
        let backend = Arc::new(FakeBackend::default());
        let mc = controller(backend.clone()).await;
        assign(&mc, true).await;
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        for id in ["a", "b"] {
            add_media(&mc, id, FileType::Photo).await;
        }
        sees(&backend, &[("fake:1", "dog"), ("fake:2", "cat")]);
        TaggingTask {
            specific_library: Some(LIBRARY.into()),
        }
        .execute(mc.clone())
        .await
        .unwrap();
        assert_eq!(sorted_tags(&mc, "a").await, ["cat", "dog"]);
        // Another model assigned to the library.
        mc.store
            .add_plugin(PluginForInsert {
                id: "other-plugin".into(),
                plugin: PluginForAdd {
                    name: "Other".into(),
                    path: "other.onnx".into(),
                    capabilities: vec![PluginType::ImageClassification],
                    repo: None,
                    repov: None,
                    version: 1,
                    description: String::new(),
                    credential_type: None,
                    settings: Default::default(),
                    libraries: vec![LIBRARY.into()],
                    credential: None,
                    params: vec![],
                },
            })
            .await
            .unwrap();
        let ai = tag_named(&mc, "ai").await.unwrap();
        // A tag the other model gave a score, one a person merged an AI tag into, a
        // person's own tag, an AI tag a person chose, and an empty AI tag.
        let shared = new_tag(&mc, "shared", None, true, &["fake:3", "other:3"]).await;
        let validated = new_tag(&mc, "Validated", None, false, &["fake:4"]).await;
        let mine = new_tag(&mc, "mine", None, false, &[]).await;
        let chosen = new_tag(&mc, "chosen", Some(ai.clone()), true, &["fake:5"]).await;
        new_tag(&mc, "empty", Some(ai), true, &["fake:6"]).await;
        model_score(&mc, "a", &shared, 50, "other").await;
        model_score(&mc, "a", &validated, 60, "fake").await;
        tag_media(&mc, "b", &mine, None).await;
        tag_media(&mc, "b", &chosen, Some(1)).await;

        // Refused while the model is assigned.
        assert!(matches!(
            mc.remove_tagging_model_tags(LIBRARY, PLUGIN, &ADMIN).await,
            Err(RsError::Model(
                super::super::error::Error::TaggingModelStillAssigned(_)
            ))
        ));
        assert_eq!(
            sorted_tags(&mc, "a").await,
            ["Validated", "cat", "dog", "shared"]
        );
        mc.update_plugin(
            PLUGIN,
            PluginForUpdate {
                remove_libraries: Some(vec![LIBRARY.into()]),
                ..Default::default()
            },
            &ADMIN,
        )
        .await
        .unwrap();
        // Taken off the library, its tags stay until removed.
        assert_eq!(
            sorted_tags(&mc, "a").await,
            ["Validated", "cat", "dog", "shared"]
        );

        let mut events = mc.sse_tx.subscribe();
        let status = mc
            .remove_tagging_model_tags(LIBRARY, PLUGIN, &ADMIN)
            .await
            .unwrap();
        assert_eq!(
            status
                .models
                .iter()
                .map(|m| m.path.as_str())
                .collect::<Vec<_>>(),
            ["other.onnx"]
        );
        // The validated tag loses the model's score, not its place.
        assert_eq!(sorted_tags(&mc, "a").await, ["shared"]);
        assert_eq!(sorted_tags(&mc, "b").await, ["chosen", "mine"]);
        assert_eq!(tag_named(&mc, "Validated").await, Some(validated.clone()));
        for gone in ["dog", "cat", "empty"] {
            assert_eq!(tag_named(&mc, gone).await, None, "{gone}");
        }
        // `ai` still holds a tag.
        assert!(tag_named(&mc, "ai").await.is_some());
        // The tags kept lose the model's ids: assigned again, it starts as one never
        // assigned.
        for (id, left) in [
            (&validated, None),
            (&chosen, None),
            (&shared, Some(vec!["other:3".to_string()])),
        ] {
            let tag = mc
                .get_tag(LIBRARY, id.clone(), &ADMIN)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(tag.otherids.map(|ids| ids.into_vec()), left, "{}", tag.name);
        }

        // One tags event with the tags deleted, then medias events with the medias.
        let mut deleted = Vec::new();
        let mut medias = Vec::new();
        let waited = tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while medias.len() < 2 {
                match events.recv().await.unwrap() {
                    SseEvent::Tags(message) => deleted.extend(
                        message
                            .tags
                            .into_iter()
                            .filter(|t| t.action == ElementAction::Deleted)
                            .map(|t| t.tag.name),
                    ),
                    SseEvent::Medias(message) => {
                        medias.extend(message.medias.into_iter().map(|m| m.media.item.id))
                    }
                    _ => {}
                }
            }
        })
        .await;
        assert!(waited.is_ok());
        deleted.sort();
        medias.sort();
        assert_eq!(deleted, ["cat", "dog", "empty"]);
        assert_eq!(medias, ["a", "b"]);

        // What it did and its start date are gone: assigned again, it starts clean.
        let store = mc.store.get_library_store(LIBRARY).unwrap();
        assert_eq!(store.get_tagging_start(PATH.into()).await.unwrap(), None);
        assign(&mc, false).await;
        let status = mc.get_media_tagging_status(LIBRARY, &ADMIN).await.unwrap();
        let fake = status.models.iter().find(|m| m.path == PATH).unwrap();
        assert_eq!(fake.start, None);
        assert_eq!(counts(fake), (2, 0, 2, 0, 0));
        // A model not of image classification, or unknown, is refused.
        assert!(
            mc.remove_tagging_model_tags(LIBRARY, "another", &ADMIN)
                .await
                .is_err()
        );
    }

    #[tokio::test]
    async fn a_model_taken_off_the_library_while_it_ran_writes_nothing_back() {
        let mc = controller(Arc::new(FakeBackend::default())).await;
        add_media(&mc, "a", FileType::Photo).await;
        assign(&mc, false).await;
        let plugin = mc.store.get_plugin(PLUGIN).await.unwrap().unwrap();
        // Taken off (and its tags possibly removed) while it ran on the media.
        mc.update_plugin(
            PLUGIN,
            PluginForUpdate {
                remove_libraries: Some(vec![LIBRARY.into()]),
                ..Default::default()
            },
            &ADMIN,
        )
        .await
        .unwrap();
        let images: [&[u8]; 1] = [&[1, 2, 3]];
        let tagger = FakeTagger(vec![("fake:1".into(), "dog".into())]);
        let predicted = mc
            .tag_media_with_model(LIBRARY, "a", &plugin, &tagger, &images, true, false, &ADMIN)
            .await
            .unwrap();
        // What it saw is answered, nothing written nor recorded.
        assert!(
            matches!(&predicted, ModelTagging::NoLongerAssigned(seen) if seen.len() == 1),
            "{predicted:?}"
        );
        assert!(media_tags(&mc, "a").await.is_empty());
        let counts = mc
            .store
            .get_library_store(LIBRARY)
            .unwrap()
            .count_media_tagging(
                PATH.into(),
                tagging_model_version(PATH),
                TAGGING_MAX_ATTEMPTS,
            )
            .await
            .unwrap();
        assert_eq!((counts.done, counts.failed), (0, 0));
    }

    async fn add_other_model(mc: &ModelController) {
        mc.store
            .add_plugin(PluginForInsert {
                id: "other-plugin".into(),
                plugin: PluginForAdd {
                    name: "Other".into(),
                    path: "other.onnx".into(),
                    capabilities: vec![PluginType::ImageClassification],
                    repo: None,
                    repov: None,
                    version: 1,
                    description: String::new(),
                    credential_type: None,
                    settings: Default::default(),
                    libraries: vec![LIBRARY.into()],
                    credential: None,
                    params: vec![],
                },
            })
            .await
            .unwrap();
    }

    async fn set_alt(mc: &ModelController, tag: &str, alt: &[&str]) {
        mc.store
            .get_library_store(LIBRARY)
            .unwrap()
            .update_tag(
                tag,
                crate::domain::tag::TagForUpdate {
                    alt: Some(alt.iter().map(|alt| alt.to_string()).collect()),
                    ..Default::default()
                },
            )
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn a_model_writing_its_tags_first_finds_the_ids_left_among_alternative_names() {
        let backend = Arc::new(FakeBackend::default());
        let mc = controller(backend.clone()).await;
        add_media(&mc, "a", FileType::Photo).await;
        add_other_model(&mc).await;
        // Written before ids were kept apart, under prefixes the migration did not know:
        // a tag the other model shares (its id an alternative name), and an earlier tag
        // of this model with its id only among alternative names.
        let shared = new_tag(&mc, "shared", None, true, &["fake:1"]).await;
        set_alt(&mc, &shared, &["other:7"]).await;
        let old = new_tag(&mc, "old", None, true, &[]).await;
        set_alt(&mc, &old, &["Old", "fake:3"]).await;
        // A model not assigned gave the shared tag its score (the other one, assigned,
        // replaces its own scores as it tags the media), this one the old tag's.
        model_score(&mc, "a", &shared, 60, "third").await;
        model_score(&mc, "a", &old, 50, "fake").await;

        sees(&backend, &[("fake:2", "cat")]);
        assign(&mc, false).await;
        TaggingTask {
            specific_library: Some(LIBRARY.into()),
        }
        .execute(mc.clone())
        .await
        .unwrap();
        // The shared tag keeps its mapping, the model's earlier tag is replaced.
        assert_eq!(sorted_tags(&mc, "a").await, ["cat", "shared"]);
        let old = mc.get_tag(LIBRARY, old, &ADMIN).await.unwrap().unwrap();
        assert_eq!(old.alt, Some(vec!["Old".to_string()]));
        assert_eq!(
            old.otherids.map(|ids| ids.into_vec()),
            Some(vec!["fake:3".to_string()])
        );
    }

    #[tokio::test]
    async fn a_model_taken_off_while_the_pass_runs_counts_and_announces_nothing() {
        let backend = Arc::new(FakeBackend::default());
        let mc = controller(backend.clone()).await;
        add_media(&mc, "a", FileType::Photo).await;
        assign(&mc, false).await;
        *backend.unassign_while_tagging.lock().unwrap() = Some(mc.clone());
        let mut events = mc.sse_tx.subscribe();
        TaggingTask {
            specific_library: Some(LIBRARY.into()),
        }
        .execute(mc.clone())
        .await
        .unwrap();
        assert!(media_tags(&mc, "a").await.is_empty());
        let mut progress = Vec::new();
        while let Ok(event) = events.try_recv() {
            match event {
                SseEvent::TaggingProgress(message) => {
                    progress.push((message.state, message.processed, message.tagged))
                }
                SseEvent::Medias(message) => panic!("a media event: {message:?}"),
                _ => {}
            }
        }
        assert_eq!(
            progress,
            [
                (TaggingPassState::Started, 0, 0),
                (TaggingPassState::Stopped, 0, 0)
            ]
        );
    }

    #[tokio::test]
    async fn a_tag_an_ai_tag_was_merged_into_stays_when_the_models_tags_are_removed() {
        let backend = Arc::new(FakeBackend::default());
        let mc = controller(backend.clone()).await;
        add_media(&mc, "a", FileType::Photo).await;
        assign(&mc, false).await;
        TaggingTask {
            specific_library: Some(LIBRARY.into()),
        }
        .execute(mc.clone())
        .await
        .unwrap();
        let dog = tag_named(&mc, "dog").await.unwrap();
        // A generated tag of another source, a person merges the AI tag into.
        let imported = new_tag(&mc, "imported", None, true, &[]).await;
        let target = new_tag(&mc, "Dog", Some(imported), true, &[]).await;
        let merged = mc
            .merge_tag(LIBRARY, dog, target.clone(), &ADMIN)
            .await
            .unwrap();
        assert!(!merged.generated);
        mc.update_plugin(
            PLUGIN,
            PluginForUpdate {
                remove_libraries: Some(vec![LIBRARY.into()]),
                ..Default::default()
            },
            &ADMIN,
        )
        .await
        .unwrap();
        mc.remove_tagging_model_tags(LIBRARY, PLUGIN, &ADMIN)
            .await
            .unwrap();
        // The model's score goes, the tag stays.
        assert!(media_tags(&mc, "a").await.is_empty());
        assert_eq!(tag_named(&mc, "Dog").await, Some(target));
    }

    #[tokio::test]
    async fn only_a_library_admin_retags_or_removes_a_models_tags() {
        use crate::tools::auth::{ClaimsLocal, ClaimsLocalType};
        let backend = Arc::new(FakeBackend::default());
        let mc = controller(backend.clone()).await;
        add_media(&mc, "a", FileType::Photo).await;
        assign(&mc, false).await;
        TaggingTask {
            specific_library: Some(LIBRARY.into()),
        }
        .execute(mc.clone())
        .await
        .unwrap();
        let shared = ConnectedUser::Share(ClaimsLocal {
            cr: "share".to_string(),
            kind: ClaimsLocalType::File(LIBRARY.to_string(), "a".to_string()),
            exp: ClaimsLocal::generate_seconds(3600),
        });
        for user in [reader(), shared] {
            for all in [false, true] {
                assert!(
                    mc.retag_media_tagging(LIBRARY, PLUGIN, all, &user)
                        .await
                        .is_err()
                );
            }
            assert!(
                mc.remove_tagging_model_tags(LIBRARY, PLUGIN, &user)
                    .await
                    .is_err()
            );
        }
        mc.update_plugin(
            PLUGIN,
            PluginForUpdate {
                remove_libraries: Some(vec![LIBRARY.into()]),
                ..Default::default()
            },
            &ADMIN,
        )
        .await
        .unwrap();
        assert!(
            mc.remove_tagging_model_tags(LIBRARY, PLUGIN, &reader())
                .await
                .is_err()
        );
        // Nothing changed: the media keeps its tag and is still done.
        assert_eq!(media_tags(&mc, "a").await, ["dog"]);
        let store = mc.store.get_library_store(LIBRARY).unwrap();
        let counts = store
            .count_media_tagging(PATH.into(), CUSTOM_VERSION.into(), TAGGING_MAX_ATTEMPTS)
            .await
            .unwrap();
        assert_eq!(counts.done, 1);
    }

    #[test]
    fn versions_of_the_models() {
        assert_eq!(tagging_model_version("wd-v1-4-tags.onnx"), CUSTOM_VERSION);
        for tagger in BuiltinTagger::ALL {
            assert_eq!(
                tagging_model_version(&tagger.plugin_path()),
                tagger.version()
            );
        }
    }

    #[test]
    fn a_model_id_is_its_prefix_a_colon_and_a_tag_id() {
        assert_eq!(model_tag_id_of("wd-v3:12", "wd-v3"), Some("12"));
        assert_eq!(model_tag_id_of("foo:bar:7", "foo:bar"), Some("7"));
        for (id, prefix) in [
            ("foo:bar:7", "foo"),
            ("foo:", "foo"),
            ("foox:7", "foo"),
            ("foo", "foo"),
            ("wd-v3:1:2", "wd-v3"),
        ] {
            assert_eq!(model_tag_id_of(id, prefix), None, "{id} of {prefix}");
        }
    }

    #[tokio::test]
    async fn a_removal_is_refused_while_a_model_of_the_same_prefix_is_assigned() {
        let mc = controller(Arc::new(FakeBackend::default())).await;
        assign(&mc, false).await;
        add_media(&mc, "a", FileType::Photo).await;
        let dog = new_tag(&mc, "dog", None, true, &["fake:1"]).await;
        model_score(&mc, "a", &dog, 60, "fake").await;
        // Another copy of the model, elsewhere, not assigned: the same prefix.
        mc.store
            .add_plugin(PluginForInsert {
                id: "copy".into(),
                plugin: PluginForAdd {
                    name: "Copy".into(),
                    path: "elsewhere/fake.onnx".into(),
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
        assert!(matches!(
            mc.remove_tagging_model_tags(LIBRARY, "copy", &ADMIN).await,
            Err(RsError::Model(
                super::super::error::Error::TaggingModelStillAssigned(name)
            )) if name == "Fake"
        ));
        assert_eq!(sorted_tags(&mc, "a").await, ["dog"]);
    }

    #[tokio::test]
    async fn a_model_of_a_prefix_already_assigned_is_refused() {
        let mc = controller(Arc::new(FakeBackend::default())).await;
        assign(&mc, false).await;
        for (id, path) in [("copy", "elsewhere/fake.onnx"), ("twin", PATH)] {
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
            let assigning = |libraries: Vec<String>| PluginForUpdate {
                add_libraries: Some(libraries),
                ..Default::default()
            };
            // The same prefix, or the same path: refused, naming the model there.
            assert!(
                matches!(
                    mc.update_plugin(id, assigning(vec![LIBRARY.into()]), &ADMIN).await,
                    Err(crate::model::error::Error::TaggingModelPrefixAssigned(name)) if name == "Fake"
                ),
                "{id}"
            );
            assert!(
                mc.store
                    .get_plugin(id)
                    .await
                    .unwrap()
                    .unwrap()
                    .libraries
                    .is_empty()
            );
            // Another library has no such model.
            mc.update_plugin(id, assigning(vec!["elsewhere".into()]), &ADMIN)
                .await
                .unwrap();
            mc.update_plugin(
                id,
                PluginForUpdate {
                    remove_libraries: Some(vec!["elsewhere".into()]),
                    ..Default::default()
                },
                &ADMIN,
            )
            .await
            .unwrap();
        }
        // Moving an assigned model to a path of that prefix is refused too.
        mc.update_plugin(
            "copy",
            PluginForUpdate {
                path: Some("unique.onnx".into()),
                add_libraries: Some(vec![LIBRARY.into()]),
                ..Default::default()
            },
            &ADMIN,
        )
        .await
        .unwrap();
        assert!(matches!(
            mc.update_plugin(
                "copy",
                PluginForUpdate {
                    path: Some("again/fake.onnx".into()),
                    ..Default::default()
                },
                &ADMIN,
            )
            .await,
            Err(crate::model::error::Error::TaggingModelPrefixAssigned(_))
        ));
    }

    #[tokio::test]
    async fn a_model_added_or_made_a_model_where_its_prefix_is_assigned_is_refused() {
        let mc = controller(Arc::new(FakeBackend::default())).await;
        // Assigned only for new medias: its start date must stay.
        assign(&mc, true).await;
        let store = mc.store.get_library_store(LIBRARY).unwrap();
        let start = store.get_tagging_start(PATH.into()).await.unwrap();
        assert!(start.is_some());
        let model = |path: &str, kind: PluginType, libraries: Vec<String>| PluginForAdd {
            name: "Added".into(),
            path: path.into(),
            capabilities: vec![kind],
            repo: None,
            repov: None,
            version: 1,
            description: String::new(),
            credential_type: None,
            settings: Default::default(),
            libraries,
            credential: None,
            params: vec![],
        };
        // Added already assigned, with the same path or the same prefix: refused before
        // anything is written.
        for path in [PATH, "elsewhere/fake.onnx"] {
            assert!(
                matches!(
                    mc.add_plugin(
                        model(path, PluginType::ImageClassification, vec![LIBRARY.into()]),
                        &ADMIN
                    )
                    .await,
                    Err(RsError::Model(
                        super::super::error::Error::TaggingModelPrefixAssigned(name)
                    )) if name == "Fake"
                ),
                "{path}"
            );
        }
        assert_eq!(store.get_tagging_start(PATH.into()).await.unwrap(), start);
        let plugins = mc.store.get_plugins(Default::default()).await.unwrap();
        assert!(!plugins.iter().any(|plugin| plugin.name == "Added"));

        // A row already listing the library, made an image classification model: refused.
        let lookup = mc
            .add_plugin(
                model("other/fake.onnx", PluginType::Lookup, vec![LIBRARY.into()]),
                &ADMIN,
            )
            .await
            .unwrap();
        assert!(matches!(
            mc.update_plugin(
                &lookup.id,
                PluginForUpdate {
                    capabilities: Some(vec![PluginType::ImageClassification]),
                    ..Default::default()
                },
                &ADMIN,
            )
            .await,
            Err(super::super::error::Error::TaggingModelPrefixAssigned(_))
        ));
        // Elsewhere, a model of another prefix is added.
        mc.add_plugin(
            model(
                "unique.onnx",
                PluginType::ImageClassification,
                vec![LIBRARY.into()],
            ),
            &ADMIN,
        )
        .await
        .unwrap();
    }
}
