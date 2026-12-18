//! The tagging of medias by the image classification models assigned to their library:
//! what each model did to each media, the background pass over the medias a model has
//! not tagged yet, its status, and the start date of a model in a library ("only for
//! new medias"). See `docs/TAGGING.md` "The tagging pass".

use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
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
    },
    error::{RsError, RsResult},
    plugins::{get_plugin_fodler, sources::error::SourcesError},
    routes::sse::SseEvent,
    server::get_server_local_path,
    tools::{
        array_tools::replace_add_remove_from_array,
        get_time,
        image_tools::convert_image_reader,
        log::{LogServiceType, log_error},
        scheduler::{RsSchedulerWhen, RsTaskType, tagging::TaggingTask},
        tagging::{BuiltinTagger, PredictionTagResult, Readiness, Tagger, TaggingResult},
    },
};

pub use crate::domain::tagging::{
    MediaTaggingModelStatus, MediaTaggingStatus, TaggingModelState, TaggingPassState,
    TaggingProgressMessage,
};

/// Failed attempts after which a media is no longer offered to a model.
pub const TAGGING_MAX_ATTEMPTS: u32 = 3;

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
fn tag_folder(path: &str) -> Option<&'static str> {
    BuiltinTagger::from_path(path).map(BuiltinTagger::id)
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
        self.0.clone().tag_image_async(image).await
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
        let (files, description) = match Self::model(plugin).await? {
            TaggingModel::Custom { files, description } => (files, description),
            TaggingModel::Builtin(tagger) => (
                tagger.tagging_files(&models_dir().await?),
                tagger.description(),
            ),
        };
        let tagger = Tagger::load_async(files, description).await?;
        Ok(Arc::new(OnnxTagger(tagger)))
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
            .library_tagging_models(library_id)
            .await?
            .into_iter()
            .find(|plugin| plugin.id == plugin_id)
            .ok_or_else(|| {
                SourcesError::UnableToFindPlugin(
                    plugin_id.to_string(),
                    "clear_tagging_start".to_string(),
                )
            })?;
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
    ) -> RsResult<Vec<PredictionTagResult>> {
        let result = self
            .write_model_tags(
                library_id,
                media_id,
                plugin,
                tagger,
                images,
                insert_tags,
                notif,
                requesting_user,
            )
            .await;
        if !insert_tags {
            return result;
        }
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
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn write_model_tags(
        &self,
        library_id: &str,
        media_id: &str,
        plugin: &Plugin,
        tagger: &dyn MediaTagger,
        images: &[&[u8]],
        insert_tags: bool,
        notif: bool,
        requesting_user: &ConnectedUser,
    ) -> RsResult<Vec<PredictionTagResult>> {
        let folder = tag_folder(&plugin.path);
        let mut all_predictions = Vec::new();
        for buffer in images {
            // Highest probability first.
            let mut prediction = tagger.tag(buffer.to_vec()).await?;
            if insert_tags {
                for tag in &prediction {
                    let Some(db_tag) = self
                        .get_ai_tag(library_id, tag.tag.clone(), folder, requesting_user)
                        .await?
                    else {
                        continue;
                    };
                    self.update_media(
                        library_id,
                        media_id.to_string(),
                        MediaForUpdate {
                            add_tags: Some(vec![MediaItemReference {
                                id: db_tag.id,
                                // 1 marks a person's choice: a model scores 2 to 100.
                                conf: Some((tag.probability.round() as u16).clamp(2, 100)),
                            }]),
                            ..Default::default()
                        },
                        notif,
                        requesting_user,
                    )
                    .await?;
                }
            }
            all_predictions.append(&mut prediction);
        }
        Ok(all_predictions)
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

    /// Tags every image `dog`; images of the medias in `unreadable` cannot be read.
    #[derive(Default)]
    struct FakeBackend {
        loads: AtomicUsize,
        broken: bool,
        unreadable: Mutex<Vec<String>>,
        /// No image can be read, as while the encryption of the library changes.
        locked: std::sync::atomic::AtomicBool,
    }

    struct FakeTagger;

    #[async_trait]
    impl MediaTagger for FakeTagger {
        async fn tag(&self, _image: Vec<u8>) -> TaggingResult<Vec<PredictionTagResult>> {
            Ok(vec![PredictionTagResult {
                probability: 87.4,
                tag: PredictionTag {
                    id: "fake:1".into(),
                    name: "dog".into(),
                    ..Default::default()
                },
            }])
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
            Ok(Arc::new(FakeTagger))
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
}
