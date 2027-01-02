pub mod backup_crypt;
pub mod backups;
pub mod blockers;
pub mod credentials;
pub mod error;
pub mod libraries;
pub mod library_stats;
pub mod plugins;
pub mod server;
pub mod server_tools;
pub mod store;
pub mod users;

pub mod books;
pub mod channels;
mod convert_progress;
mod convert_quality;
mod convert_saves;
pub mod deleted;
pub mod embeddings;
mod encrypted_medias;
pub mod entity_images;
pub mod entity_people;
pub mod entity_search;
pub mod entity_tags;
pub mod episodes;
pub mod gps_repair;
pub mod history;
pub mod image_files;
pub(crate) mod library_crypt;
pub mod library_crypt_upgrade;
pub mod media_progresses;
pub mod media_ratings;
pub mod medias;
pub mod model_tags;
pub mod movies;
pub mod people;
pub mod person_follows;
pub mod person_links;
pub mod person_lookups;
mod plain_infos;
pub mod restore;
pub mod series;
pub mod shared_requests;
pub mod site_sessions;
pub mod tagging;
pub mod tags;

use crate::{
    domain::{
        backup::BackupProcessStatus,
        library::{LibraryMessage, LibraryRole, LibraryStatusMessage, ServerLibrary},
        media::ConvertProgress,
    },
    error::{RsError, RsResult},
    plugins::{
        PluginManager,
        medias::{imdb::ImdbContext, trakt::TraktContext},
        sources::{
            AsyncReadPinBox, FileStreamResult, GuardedSource, Source, SourceRead,
            error::SourcesError, local_provider_for_library, path_provider::PathProvider,
        },
    },
    tools::{
        clock::SECONDS_IN_HOUR,
        image_tools::{self, ImageSize, resize_image_reader, with_sniffed_image_mime},
        log::log_info,
        scheduler::{
            self, RsScheduler, RsTaskType, embedding::EmbeddingTask,
            face_recognition::FaceRecognitionTask, iptv_refresh::IptvRefreshTask,
            refresh::RefreshTask, request_progress::RequestProgressTask,
        },
    },
};
use futures::lock::Mutex;
use nanoid::nanoid;
use rs_plugin_common_interfaces::{
    ImageType, RsRequest,
    video::{RsVideoCapabilities, RsVideoTranscodeStatus, VideoConvertRequest},
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::Read,
    path::PathBuf,
    pin::Pin,
    sync::{Arc, RwLock as StdRwLock},
    thread::JoinHandle,
};
use strum::IntoEnumIterator;

use self::{
    library_crypt::{FileKeys, decrypt_stream, image_subject},
    medias::CRYPTO_HEADER_SIZE,
    store::SqliteStore,
    users::{ConnectedUser, ServerUser, UserRole},
};
use error::{Error, Result};
use tokio::{
    fs::{self, File, remove_file},
    io::{AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader, copy},
    sync::{RwLock, broadcast},
};
use tokio_util::sync::CancellationToken;

use crate::routes::sse::SseEvent;

/// Seconds between two background passes embedding new medias.
const EMBEDDING_TASK_INTERVAL: u64 = 600;
/// Seconds between two recurring tagging passes.
const TAGGING_TASK_INTERVAL: u64 = 600;

#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct VideoConvertQueueElement {
    request: VideoConvertRequest,
    library: String,
    media: String,
    user: ConnectedUser,
    id: String,
    plugin_id: Option<String>,
    status: ConvertProgress,
}

/// The server's conversion under way, and what stops it.
#[derive(Debug, Clone)]
pub struct RunningConvert {
    pub library: String,
    pub id: String,
    /// The media converted: a file-scoped share token may only cancel its own.
    pub media: String,
    pub cancel: CancellationToken,
}

/// The quality measure of a plugin's job (its request's `vmaf`), before the plugin gets it.
#[derive(Debug, Clone)]
pub struct PluginConvertMeasure {
    pub plugin: String,
    pub cancel: CancellationToken,
    /// Whether it ended, whatever came of it: the job can be given to its plugin.
    pub done: bool,
}

impl VideoConvertQueueElement {
    pub fn new(
        library: String,
        plugin_id: Option<String>,
        media: String,
        filename: String,
        user: ConnectedUser,
        request: VideoConvertRequest,
    ) -> VideoConvertQueueElement {
        VideoConvertQueueElement {
            id: request.id.clone(),
            plugin_id,
            status: ConvertProgress {
                measuring: false,
                gain: None,
                id: request.id.clone(),
                filename,
                converted_id: None,
                done: false,
                percent: 0f64,
                status: RsVideoTranscodeStatus::Pending,
                remaining_secondes: None,
                request: Some(request.clone()),
            },
            request,
            library,
            media,
            user,
        }
    }
}

#[derive(Clone)]
pub struct ModelController {
    pub(crate) store: Arc<SqliteStore>,
    pub plugin_manager: Arc<PluginManager>,
    pub trakt: Arc<TraktContext>,
    pub imdb: Arc<ImdbContext>,
    pub scheduler: Arc<RsScheduler>,

    pub convert_queue: Arc<RwLock<VecDeque<VideoConvertQueueElement>>>,
    pub convert_current: Arc<RwLock<bool>>,
    pub convert_current_process: Arc<RwLock<Option<JoinHandle<()>>>>,
    /// The server's conversion under way. Set and cleared with `convert_queue` held, so
    /// a conversion is always in one or the other for `cancel_convert`.
    pub convert_running: Arc<RwLock<Option<RunningConvert>>>,
    pub plugin_convert_scheduler_running: Arc<RwLock<bool>>,
    /// What each converter plugin can do, and when it said it.
    pub plugin_convert_capabilities:
        Arc<RwLock<HashMap<String, (RsVideoCapabilities, std::time::Instant)>>>,
    /// Quality measures of queued plugin jobs, by job id, until their plugin gets them.
    pub plugin_convert_measures: Arc<RwLock<HashMap<String, PluginConvertMeasure>>>,
    /// Small jobs of measures given up, by job id: their plugin. Each keeps its place there
    /// until it ends.
    pub plugin_convert_leftovers: Arc<RwLock<HashMap<String, String>>>,
    /// Samples converter plugins may download (`/convert-samples/:id`), by an id only they
    /// are told.
    pub convert_samples: Arc<RwLock<HashMap<String, std::path::PathBuf>>>,
    /// Plugin jobs whose status could not be read: failures in a row, since when.
    pub plugin_convert_status_failures: Arc<RwLock<HashMap<String, (usize, std::time::Instant)>>>,
    /// The files of plugin jobs being saved in their library.
    plugin_convert_saves: Arc<convert_saves::PluginConvertSaves>,
    /// The time left of the conversions running, sent with their progress.
    convert_times_left: Arc<convert_progress::ConvertTimesLeft>,

    pub backup_processes: Arc<RwLock<Vec<BackupProcessStatus>>>,

    pub chache_libraries: Arc<RwLock<HashMap<String, ServerLibrary>>>,
    /// The libraries whose plugins have a refused credential: their `signIn`.
    pub library_sign_ins: credentials::LibrarySignIns,
    /// The sites' sessions, by domain: the plugin manager's, the
    /// server's in production ([`site_sessions::SiteSessions::server`]).
    pub site_sessions: site_sessions::SiteSessions,
    /// The restores of backups, and the libraries waiting for theirs.
    pub restores: restore::Restores,
    /// The open blockers and the work waiting on them: the plugin manager's, the
    /// server's in production ([`blockers::Blockers::server`]).
    pub blockers: blockers::Blockers,
    /// Held by a library update from its write to its event, so the cache and the
    /// event never come from an older read than the ones of another update. One
    /// lock for all libraries: updates are rare and short.
    pub library_update_lock: Arc<tokio::sync::Mutex<()>>,
    pub deleting_libraries: Arc<RwLock<HashSet<String>>>,
    /// Held by a pass that converts the files of a library: one at a time for each.
    pub encryption_passes: Arc<RwLock<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    /// How far the changes of protection made since the server started are, by library.
    pub encryption_progress:
        Arc<std::sync::Mutex<HashMap<String, library_crypt_upgrade::EncryptionProgress>>>,
    /// The libraries whose protection an earlier server was changing: see
    /// [`Self::close_unfinished_libraries`].
    pub closed_libraries: Arc<RwLock<HashSet<String>>>,
    /// Held to read or write the files of a library, and alone for a moment to put a
    /// converted file in place or end a change of protection.
    pub library_encryption_gates: Arc<RwLock<HashMap<String, Arc<RwLock<()>>>>>,
    /// One lock per library, held by `get_ai_tag` from its lookups to its writes, so two
    /// medias tagged at once never make the same AI tag or folder twice.
    pub ai_tag_locks: Arc<RwLock<HashMap<String, Arc<tokio::sync::Mutex<()>>>>>,
    /// One gate per library between a model writing what it saw and the removal of a
    /// model's tags: a write holds a read guard from its check that the model is still
    /// assigned to its last record, the removal the write guard (see `model::tagging`).
    pub tagging_write_gates: Arc<RwLock<HashMap<String, Arc<RwLock<()>>>>>,

    /// Broadcast channel for SSE events
    pub sse_tx: broadcast::Sender<SseEvent>,

    /// HLS session manager: key = "library:channel:quality"
    pub hls_sessions: Arc<RwLock<HashMap<String, crate::tools::hls_session::HlsSession>>>,
    /// IPTV HLS sessions per library: library_id → set of channel_ids currently streaming
    pub active_streams: Arc<RwLock<HashMap<String, HashSet<String>>>>,
    /// IPTV MPEG2-TS proxy streams per library: they share the library's stream slots
    /// with the HLS sessions in `active_streams`
    pub proxy_streams: Arc<crate::tools::stream_slots::ProxyStreams>,

    /// Media HLS sessions: key = "library:media:convert_hash"
    pub media_hls_sessions:
        Arc<RwLock<HashMap<String, crate::tools::media_hls_session::MediaHlsSession>>>,

    /// Media embeddings: loaded model and per-library search indexes
    pub embeddings: Arc<embeddings::EmbeddingService>,

    /// Media tagging: whether a pass runs, how models are loaded
    pub tagging: Arc<tagging::TaggingService>,
}

// Constructor
impl ModelController {
    /// The controller with nothing started: no plugin loaded, no scheduler, no cache of
    /// the libraries. [`ModelController::new`] starts them; tests use it as it is.
    fn unstarted(store: SqliteStore, plugin_manager: PluginManager) -> Self {
        let (sse_tx, _) = broadcast::channel::<SseEvent>(1024);
        Self {
            site_sessions: plugin_manager.site_sessions.clone(),
            blockers: plugin_manager.blockers.clone(),
            store: Arc::new(store),
            plugin_manager: Arc::new(plugin_manager),
            trakt: Arc::new(TraktContext::from_env()),
            imdb: Arc::new(ImdbContext::new()),
            scheduler: Arc::new(RsScheduler::new()),
            chache_libraries: Arc::new(RwLock::new(HashMap::new())),
            library_sign_ins: Default::default(),
            restores: Default::default(),
            library_update_lock: Arc::new(tokio::sync::Mutex::new(())),
            deleting_libraries: Arc::new(RwLock::new(HashSet::new())),
            encryption_passes: Default::default(),
            encryption_progress: Default::default(),
            closed_libraries: Default::default(),
            library_encryption_gates: Arc::new(RwLock::new(HashMap::new())),
            ai_tag_locks: Arc::new(RwLock::new(HashMap::new())),
            tagging_write_gates: Arc::new(RwLock::new(HashMap::new())),
            convert_queue: Arc::new(RwLock::new(VecDeque::new())),
            convert_current: Arc::new(RwLock::new(false)),
            convert_current_process: Arc::new(RwLock::new(None)),
            convert_running: Arc::new(RwLock::new(None)),
            plugin_convert_scheduler_running: Arc::new(RwLock::new(false)),
            plugin_convert_capabilities: Arc::new(RwLock::new(HashMap::new())),
            plugin_convert_measures: Arc::new(RwLock::new(HashMap::new())),
            plugin_convert_leftovers: Arc::new(RwLock::new(HashMap::new())),
            convert_samples: Arc::new(RwLock::new(HashMap::new())),
            plugin_convert_status_failures: Arc::new(RwLock::new(HashMap::new())),
            plugin_convert_saves: Default::default(),
            convert_times_left: Default::default(),

            backup_processes: Arc::new(RwLock::new(vec![])),
            sse_tx,

            hls_sessions: Arc::new(RwLock::new(HashMap::new())),
            active_streams: Arc::new(RwLock::new(HashMap::new())),
            proxy_streams: Arc::new(Default::default()),

            media_hls_sessions: Arc::new(RwLock::new(HashMap::new())),

            embeddings: Arc::new(embeddings::EmbeddingService::default()),
            tagging: Arc::new(tagging::TaggingService::default()),
        }
    }

    /// A controller on an in-memory server database and one in-memory library,
    /// `library_id`, with nothing started. For tests only.
    #[cfg(test)]
    pub async fn for_tests(library_id: &str) -> Self {
        Self::for_tests_on(SqliteStore::in_memory(library_id).await).await
    }

    /// The same on another database.
    #[cfg(test)]
    pub async fn for_tests_on(store: SqliteStore) -> Self {
        let mut plugin_manager = PluginManager::new().await.expect("plugin manager");
        // Its own sessions: a test never changes the server's.
        plugin_manager.site_sessions = site_sessions::SiteSessions::default();
        plugin_manager.blockers = blockers::Blockers::default();
        Self::unstarted(store, plugin_manager)
    }

    pub async fn new(store: SqliteStore, plugin_manager: PluginManager) -> crate::Result<Self> {
        let mc = Self::unstarted(store, plugin_manager);

        let pm_forload = mc.plugin_manager.clone();
        tokio::spawn(async move {
            pm_forload.reload().await.unwrap();
        });
        // The gallery-dl sites added as plugins: from the saved list of sites at once,
        // again once gallery-dl and its list are downloaded or refreshed.
        let mc_gallery_dl = mc.clone();
        tokio::spawn(async move {
            crate::tools::gallery_dl::load_saved_sites().await;
            mc_gallery_dl.load_gallery_dl_plugins().await;
            if let Err(error) = crate::tools::gallery_dl::initialize().await {
                crate::tools::log::log_error(
                    crate::tools::log::LogServiceType::Register,
                    format!("We were not able to prepare gallery-dl: {error}"),
                );
            }
            mc_gallery_dl.load_gallery_dl_plugins().await;
        });

        mc.load_site_sessions().await?;
        mc.start_blockers().await?;
        mc.close_unfinished_libraries().await?;
        mc.give_library_keys().await?;
        mc.cache_update_all_libraries().await?;
        mc.start_credential_refusals().await?;
        mc.start_restores().await?;
        mc.migrate_history_ids().await?;

        let scheduler = &mc.scheduler;
        scheduler.start(mc.clone()).await?;

        scheduler
            .add(
                RsTaskType::Refresh,
                scheduler::RsSchedulerWhen::Every(SECONDS_IN_HOUR),
                RefreshTask {
                    specific_library: None,
                },
            )
            .await?;
        scheduler
            .add(
                RsTaskType::RequestProgress,
                scheduler::RsSchedulerWhen::Every(30),
                RequestProgressTask::new(),
            )
            .await?;
        // People followed on a lookup plugin: one check per plugin each pass.
        scheduler
            .add(
                RsTaskType::PersonFollows,
                scheduler::RsSchedulerWhen::Every(person_follows::FOLLOWS_TASK_INTERVAL),
                scheduler::person_follows::PersonFollowsTask {},
            )
            .await?;
        // Links of people no plugin read: again when the plugins or the sites change.
        scheduler
            .add(
                RsTaskType::PersonLinks,
                scheduler::RsSchedulerWhen::Every(person_links::LINKS_TASK_INTERVAL),
                scheduler::person_links::PersonLinksTask {},
            )
            .await?;
        // What was found online of people, kept for a day: what is past it, dropped.
        scheduler
            .add(
                RsTaskType::PersonLookups,
                scheduler::RsSchedulerWhen::Every(SECONDS_IN_HOUR),
                scheduler::person_lookups::PersonLookupsTask {},
            )
            .await?;
        scheduler
            .add(
                RsTaskType::IptvRefresh,
                scheduler::RsSchedulerWhen::Every(SECONDS_IN_HOUR * 24),
                IptvRefreshTask {
                    specific_library: None,
                },
            )
            .await?;
        // Only acts on libraries with the `embeddings` setting; idle passes are one count query each.
        scheduler
            .add(
                RsTaskType::Embedding,
                scheduler::RsSchedulerWhen::Every(EMBEDDING_TASK_INTERVAL),
                EmbeddingTask::new(),
            )
            .await?;
        // Tags the medias the models assigned to a library have not tagged yet; idle
        // passes are one count query per model and library.
        scheduler
            .add(
                RsTaskType::Tagging,
                scheduler::RsSchedulerWhen::Every(TAGGING_TASK_INTERVAL),
                scheduler::tagging::TaggingTask::default(),
            )
            .await?;
        // Converts the AVIF images stored before the move to WebP; a pass with
        // nothing left to convert only lists the image folders.
        scheduler
            .add(
                RsTaskType::WebpImages,
                scheduler::RsSchedulerWhen::At(
                    crate::tools::get_time()
                        .as_secs()
                        .saturating_add(scheduler::webp_images::WEBP_IMAGES_START_DELAY),
                ),
                scheduler::webp_images::WebpImagesTask::default(),
            )
            .await?;
        // Files encrypted before the second version of the format, encrypted again, and the
        // changes of protection not finished; nothing is read of a library that has none.
        scheduler::encryption_upgrade::EncryptionUpgradeTask::schedule(
            &mc,
            None,
            scheduler::encryption_upgrade::UPGRADE_START_DELAY,
        )
        .await?;
        // Photo positions read before their hemisphere was kept, read again from the
        // files once per library; a library done only has its marker read.
        scheduler
            .add(
                RsTaskType::GpsRepair,
                scheduler::RsSchedulerWhen::At(
                    crate::tools::get_time()
                        .as_secs()
                        .saturating_add(scheduler::gps_repair::GPS_REPAIR_START_DELAY),
                ),
                scheduler::gps_repair::GpsRepairTask::default(),
            )
            .await?;
        // What a stopped write left in the temporary folders, untouched for a day.
        scheduler
            .add(
                RsTaskType::TempFiles,
                scheduler::RsSchedulerWhen::Every(scheduler::temp_files::TEMP_FILES_INTERVAL),
                scheduler::temp_files::TempFilesTask::default(),
            )
            .await?;
        mc.initialize_backup_schedules().await?;
        //scheduler.add(RsTaskType::Face, scheduler::RsSchedulerWhen::Every(SECONDS_IN_HOUR * 3), FaceRecognitionTask {specific_library:None} ).await?;
        //scheduler.add(RsTaskType::Refresh, scheduler::RsSchedulerWhen::At(0), RefreshTask {specific_library:None} ).await?;
        //scheduler.tick(mc.clone()).await;

        // Clean up orphaned HLS directories from previous crashes
        tokio::spawn(async {
            crate::tools::hls_session::cleanup_orphaned_dirs().await;
        });

        // Spawn HLS session cleanup loop (channels)
        let mc_cleanup = mc.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(10)).await;
                let released =
                    crate::tools::hls_session::cleanup_stale_sessions(&mc_cleanup.hls_sessions)
                        .await;
                for (library_id, channel_id) in released {
                    mc_cleanup
                        .release_stream_slot(&library_id, &channel_id)
                        .await;
                }
            }
        });

        // Spawn media HLS session cleanup loop
        let mc_media_cleanup = mc.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(std::time::Duration::from_secs(30)).await;
                crate::tools::media_hls_session::cleanup_stale_sessions(
                    &mc_media_cleanup.media_hls_sessions,
                )
                .await;
            }
        });

        mc.start_plugin_convert_scheduler();

        Ok(mc)
    }
}

fn file_keys_error(error: RsError) -> Error {
    Error::Other(format!("{error:#}"))
}

impl ModelController {
    pub async fn cache_get_library(&self, library: &str) -> Option<ServerLibrary> {
        let cache = self.chache_libraries.read().await;
        cache.get(library).cloned()
    }
    pub async fn cache_get_library_crypt(&self, library: &str) -> bool {
        let cache = self.chache_libraries.read().await;
        cache.get(library).and_then(|r| r.crypt).unwrap_or(false)
    }
    pub async fn cache_check_library_notcrypt(&self, library: &str) -> RsResult<()> {
        if self.cache_get_library_crypt(library).await {
            Err(crate::Error::UnavailableForCryptedLibraries)
        } else {
            Ok(())
        }
    }

    /// Closes the libraries whose protection a server before this one was changing: some of
    /// their files are encrypted, some aren't, and only that server knows which.
    pub async fn close_unfinished_libraries(&self) -> Result<()> {
        for library_id in self.store.unfinished_library_encryptions().await? {
            crate::tools::log::log_error(
                crate::tools::log::LogServiceType::Other,
                format!(
                    "Library {library_id} is closed: an earlier version of the server was changing its protection. Finish it with that version, then update the server again"
                ),
            );
            self.closed_libraries.write().await.insert(library_id);
        }
        Ok(())
    }

    /// Gives a library its new keys, or none: in the database, then for its next reads and
    /// writes. Called with [`Self::library_update_lock`] held.
    pub(crate) async fn set_library_keys(
        &self,
        library_id: &str,
        keys: Option<&FileKeys>,
    ) -> RsResult<ServerLibrary> {
        let stored = keys.map(FileKeys::stored).transpose()?;
        self.store.set_library_password(library_id, stored).await?;
        let library = (self.store.get_library(library_id).await?)
            .ok_or_else(|| Error::LibraryNotFound(library_id.to_string()))?;
        self.cache_update_library(library.clone()).await;
        Ok(library)
    }

    pub async fn ensure_library_encryption_writable(&self, library_id: &str) -> Result<()> {
        if self.closed_libraries.read().await.contains(library_id) {
            return Err(Error::LibraryEncryptionInProgress(library_id.to_string()));
        }
        Ok(())
    }

    pub async fn ensure_library_encryption_readable(&self, library_id: &str) -> Result<()> {
        if self.closed_libraries.read().await.contains(library_id) {
            return Err(Error::LibraryEncryptionUnavailable(library_id.to_string()));
        }
        Ok(())
    }

    pub async fn library_encryption_gate(&self, library_id: &str) -> Arc<RwLock<()>> {
        let mut gates = self.library_encryption_gates.write().await;
        Arc::clone(
            gates
                .entry(library_id.to_string())
                .or_insert_with(|| Arc::new(RwLock::new(()))),
        )
    }

    pub async fn cache_update_library(&self, library: ServerLibrary) {
        let mut cache = self.chache_libraries.write().await;
        cache.remove(&library.id);
        cache.insert(library.id.clone(), library);
    }
    pub async fn cache_remove_library(&self, library: &str) {
        let mut cache = self.chache_libraries.write().await;
        cache.remove(library);
    }
    pub async fn cache_update_all_libraries(&self) -> RsResult<()> {
        let libraries = self.store.get_libraries().await?;
        for library in libraries {
            self.cache_update_library(library).await;
        }
        Ok(())
    }

    /// Get all (media_id, source) pairs for a library (used by encryption migration task)
    pub async fn get_all_media_id_sources(
        &self,
        library_id: &str,
    ) -> RsResult<Vec<(String, String)>> {
        let store = self.store.get_library_store(library_id)?;
        Ok(store.get_all_media_id_sources().await?)
    }

    pub async fn get_user_unchecked(&self, user_id: &str) -> Result<users::ServerUser> {
        self.store.get_user(user_id).await
    }

    pub async fn get_user(
        &self,
        user_id: &str,
        requesting_user: &ConnectedUser,
    ) -> Result<users::ServerUser> {
        let id = user_id.to_string();
        if let ConnectedUser::Anonymous = requesting_user {
            return Err(Error::UserGetNotAuth {
                user: requesting_user.clone(),
                requested_user: id,
            });
        } else if let ConnectedUser::Server(user) = &requesting_user {
            if user.id != id && user.role != UserRole::Admin {
                return Err(Error::UserGetNotAuth {
                    user: requesting_user.clone(),
                    requested_user: id,
                });
            }
        }

        self.store.get_user(&id).await
    }

    pub async fn add_user(
        &self,
        user: ServerUser,
        requesting_user: &ConnectedUser,
    ) -> Result<ServerUser> {
        requesting_user.check_role(&UserRole::Admin)?;
        let user_id = user.id.clone();
        self.store.add_user(user).await?;
        crate::direct::members_changed();
        self.get_user(&user_id, requesting_user).await
    }

    pub async fn get_users(
        &self,
        requesting_user: &ConnectedUser,
    ) -> Result<Vec<users::ServerUser>> {
        if requesting_user.is_admin() {
            self.store.get_users().await
        } else {
            Err(Error::UserListNotAuth {
                user: requesting_user.clone(),
            })
        }
    }

    pub async fn source_for_library(&self, library_id: &str) -> RsResult<Box<dyn Source>> {
        let guard = self
            .library_encryption_gate(library_id)
            .await
            .read_owned()
            .await;
        self.ensure_library_encryption_readable(library_id).await?;
        let source = self.source_for_library_unchecked(library_id).await?;
        Ok(Box::new(GuardedSource::new(source, guard)))
    }

    pub(crate) async fn source_for_library_unchecked(
        &self,
        library_id: &str,
    ) -> RsResult<Box<dyn Source>> {
        let library = self.store.get_library(library_id).await?.ok_or_else(|| {
            Error::LibraryNotFoundFor(library_id.to_string(), "source_for_library".to_string())
        })?;
        let source = self
            .plugin_manager
            .source_for_library(library, self.clone())
            .await?;
        Ok(source)
    }
    pub async fn library_source_for_library(&self, library_id: &str) -> Result<PathProvider> {
        let guard = self
            .library_encryption_gate(library_id)
            .await
            .read_owned()
            .await;
        self.ensure_library_encryption_readable(library_id).await?;
        Ok(self
            .library_source_for_library_unchecked(library_id)
            .await?
            .with_maintenance_guard(guard))
    }

    pub(crate) async fn library_source_for_library_unchecked(
        &self,
        library_id: &str,
    ) -> Result<PathProvider> {
        let library = self.store.get_library(library_id).await?.ok_or_else(|| {
            Error::LibraryNotFoundFor(
                library_id.to_string(),
                "library_source_for_library".to_string(),
            )
        })?;

        local_provider_for_library(&library)
            .await
            .map_err(|_| crate::model::Error::Other("Unable to get local provider".to_string()))
    }

    /// The image stored at `path` of the library's folder of images, decrypted in a library
    /// the server protects. The keys are read here, once the file is opened: the protection
    /// may be turned on while the folder is held, and the file written after.
    async fn plain_image(
        &self,
        library_id: &str,
        reader: FileStreamResult<AsyncReadPinBox>,
        path: &str,
    ) -> RsResult<FileStreamResult<AsyncReadPinBox>> {
        let Some(keys) = self.library_file_keys(library_id).await? else {
            return Ok(reader);
        };
        let mut reader = decrypt_stream(reader, &keys, &[image_subject(path)]).await?;
        reader.accept_range = false;
        Ok(reader)
    }

    /// Opens the stored file of an image slot: its `.avif` while it has one, else its
    /// `.webp`, see [`image_files`]. `NotFound` when it has neither.
    async fn open_library_image_file(
        m: &PathProvider,
        folder: &str,
        id: &str,
        kind: &Option<ImageType>,
        size: &Option<ImageSize>,
    ) -> RsResult<(String, SourceRead)> {
        let [legacy, current] = image_files::image_read_paths(folder, id, kind, size);
        match m.get_file(&legacy, None).await {
            Err(RsError::Source(SourcesError::NotFound(_))) => {
                let reader = m.get_file(&current, None).await?;
                Ok((current, reader))
            }
            result => Ok((legacy, result?)),
        }
    }

    /// The image of a slot, stored at `path`, decrypted, with the media type of its bytes.
    async fn library_image_stream(
        &self,
        library_id: &str,
        reader: SourceRead,
        path: &str,
    ) -> RsResult<FileStreamResult<AsyncReadPinBox>> {
        if let SourceRead::Stream(reader) = reader {
            with_sniffed_image_mime(self.plain_image(library_id, reader, path).await?).await
        } else {
            Err(SourcesError::NotFound(Some("library_image - not a stream".to_string())).into())
        }
    }

    pub async fn library_image(
        &self,
        library_id: &str,
        folder: &str,
        id: &str,
        kind: Option<ImageType>,
        size: Option<ImageSize>,
        requesting_user: &ConnectedUser,
    ) -> RsResult<FileStreamResult<AsyncReadPinBox>> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;
        self.cache_check_library_notcrypt(library_id).await?;

        let m = self.library_source_for_library(library_id).await?;
        let reader_response = Self::open_library_image_file(&m, folder, id, &kind, &size).await;

        if let Some(int_size) = size.clone() {
            if let Err(error) = &reader_response {
                if matches!(error, RsError::Source(SourcesError::NotFound(_))) {
                    if let Ok((original_filepath, reader)) =
                        Self::open_library_image_file(&m, folder, id, &kind, &None).await
                    {
                        let source_filepath = image_files::image_path(
                            folder,
                            id,
                            &kind,
                            &size,
                            image_files::IMAGE_EXTENSION,
                        );
                        log_info(
                            crate::tools::log::LogServiceType::Other,
                            format!(
                                "Creating image size: {} {} {} {}. Original: {:?} to:{:?}",
                                folder,
                                id,
                                ImageType::optional_to_filename_element(&kind),
                                int_size,
                                &m.get_full_path(&original_filepath),
                                m.get_full_path(&source_filepath)
                            ),
                        );

                        let reader = reader
                            .into_reader(
                                Some(library_id),
                                None,
                                None,
                                Some((self.clone(), requesting_user)),
                                None,
                            )
                            .await?;
                        let reader = self
                            .plain_image(library_id, reader, &original_filepath)
                            .await?;
                        let image = resize_image_reader(
                            reader.stream,
                            512,
                            image_tools::STORED_IMAGE_FORMAT,
                            Some(image_tools::THUMB_QUALITY),
                            false,
                        )
                        .await?;
                        self.update_library_image_files(
                            library_id,
                            folder,
                            id,
                            &kind,
                            &size,
                            image.as_slice(),
                        )
                        .await?;

                        log_info(
                            crate::tools::log::LogServiceType::Other,
                            format!(
                                "image size created: {} {} {} {}",
                                folder,
                                id,
                                ImageType::optional_to_filename_element(&kind),
                                int_size
                            ),
                        );
                        let reader = m.get_file(&source_filepath, None).await?;
                        return self
                            .library_image_stream(library_id, reader, &source_filepath)
                            .await;
                    }
                }
            }
        }
        let (source_filepath, reader) = reader_response?;
        if reader.size().unwrap_or(200) == 0 {
            m.remove(&source_filepath).await?;
            return Err(RsError::CorruptedImage);
        }
        self.library_image_stream(library_id, reader, &source_filepath)
            .await
    }
    pub async fn has_library_image(
        &self,
        library_id: &str,
        folder: &str,
        id: &str,
        kind: Option<ImageType>,
        requesting_user: &ConnectedUser,
    ) -> Result<bool> {
        requesting_user.check_library_role(library_id, LibraryRole::Read)?;

        let m = self.library_source_for_library(library_id).await?;
        for path in image_files::image_read_paths(folder, id, &kind, &None) {
            if m.exists(&path).await {
                return Ok(true);
            }
        }
        Ok(false)
    }
    pub async fn update_library_image<T: AsyncRead>(
        &self,
        library_id: &str,
        folder: &str,
        id: &str,
        kind: &Option<ImageType>,
        size: &Option<ImageSize>,
        reader: T,
        requesting_user: &ConnectedUser,
    ) -> Result<()> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let gate = self.library_encryption_gate(library_id).await;
        let _migration_guard = gate.read().await;
        self.ensure_library_encryption_writable(library_id).await?;
        self.update_library_image_files(library_id, folder, id, kind, size, reader)
            .await
    }

    async fn update_library_image_files<T: AsyncRead>(
        &self,
        library_id: &str,
        folder: &str,
        id: &str,
        kind: &Option<ImageType>,
        size: &Option<ImageSize>,
        reader: T,
    ) -> Result<()> {
        // Read before taking the lock: the reader may be a download. Bounded, since
        // nothing else limits an upload's or a download's size.
        let mut data = Vec::new();
        tokio::pin!(reader);
        reader
            .take(image_files::MAX_IMAGE_BYTES + 1)
            .read_to_end(&mut data)
            .await?;
        if data.len() as u64 > image_files::MAX_IMAGE_BYTES {
            return Err(Error::Other(format!(
                "An image larger than {} MiB is refused",
                image_files::MAX_IMAGE_BYTES / (1024 * 1024)
            )));
        }

        let m = self
            .library_source_for_library_unchecked(library_id)
            .await?;
        let keys = (self.library_writing_keys(library_id).await).map_err(file_keys_error)?;

        let _lock = image_files::IMAGE_FILES_LOCK.lock().await;
        Self::remove_image_slot_files(&m, folder, id, kind, size).await;

        let source_filepath =
            image_files::image_path(folder, id, kind, size, image_files::IMAGE_EXTENSION);
        if let Some(keys) = keys {
            data =
                (keys.encrypt(&image_subject(&source_filepath), &data)).map_err(file_keys_error)?;
        }
        let (_, mut writer) = m.get_file_write_stream(&source_filepath).await?;
        writer.write_all(&data).await?;
        writer.shutdown().await?;

        Ok(())
    }

    pub async fn remove_library_image(
        &self,
        library_id: &str,
        folder: &str,
        id: &str,
        kind: &Option<ImageType>,
        size: &Option<ImageSize>,
        requesting_user: &ConnectedUser,
    ) -> Result<()> {
        requesting_user.check_library_role(library_id, LibraryRole::Write)?;
        let gate = self.library_encryption_gate(library_id).await;
        let _migration_guard = gate.read().await;
        self.ensure_library_encryption_writable(library_id).await?;

        self.remove_library_image_files(library_id, folder, id, kind, size)
            .await
    }

    pub(crate) async fn remove_library_image_files(
        &self,
        library_id: &str,
        folder: &str,
        id: &str,
        kind: &Option<ImageType>,
        size: &Option<ImageSize>,
    ) -> Result<()> {
        let m = self
            .library_source_for_library_unchecked(library_id)
            .await?;
        let _lock = image_files::IMAGE_FILES_LOCK.lock().await;
        Self::remove_image_slot_files(&m, folder, id, kind, size).await;
        Ok(())
    }

    /// Removes the files of an image slot, `.avif` and `.webp`, and of all its sizes
    /// when `size` is `None`. Called with [`image_files::IMAGE_FILES_LOCK`] held.
    async fn remove_image_slot_files(
        m: &PathProvider,
        folder: &str,
        id: &str,
        kind: &Option<ImageType>,
        size: &Option<ImageSize>,
    ) {
        let mut sizes = vec![size.clone()];
        if size.is_none() {
            sizes.extend(ImageSize::iter().map(Some));
        }
        for size in sizes {
            for source_filepath in image_files::image_read_paths(folder, id, kind, &size) {
                if m.remove(&source_filepath).await.is_ok() {
                    log_info(
                        crate::tools::log::LogServiceType::Other,
                        format!("Deleted image {}", source_filepath),
                    );
                }
            }
        }
    }
}

impl ModelController {
    /// Broadcasts an event to all SSE subscribers
    pub fn broadcast_sse(&self, event: SseEvent) {
        let _ = self.sse_tx.send(event);
    }

    pub fn send_library(&self, message: LibraryMessage) {
        self.broadcast_sse(SseEvent::Library(message));
    }

    pub fn send_library_status(&self, message: LibraryStatusMessage) {
        self.broadcast_sse(SseEvent::LibraryStatus(message));
    }

    pub fn send_request_processing(
        &self,
        message: crate::domain::request_processing::RequestProcessingMessage,
    ) {
        self.broadcast_sse(SseEvent::RequestProcessing(message));
    }
}
