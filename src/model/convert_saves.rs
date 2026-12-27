//! The files converter plugins made, brought into the library. Each in a task of its own,
//! so the other jobs go on meanwhile. See docs/MEDIA_FILES.md "Video conversions".

use std::collections::HashMap;
use std::io;
use std::pin::Pin;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll};

use nanoid::nanoid;
use rs_plugin_common_interfaces::{RsRequest, video::RsVideoTranscodeStatus};
use tokio::{
    io::{AsyncRead, ReadBuf},
    sync::Semaphore,
};
use tokio_util::sync::{CancellationToken, WaitForCancellationFutureOwned};

use super::{ModelController, error::Error, medias::public_message, users::ConnectedUser};
use crate::{
    domain::{
        MediaElement,
        media::{ConvertMessage, ConvertProgress, Media, MediaForUpdate},
        plugin_convert_queue::{
            PluginConvertQueueForUpdate, PluginConvertQueueItem, PluginConvertQueueStatus,
        },
        progress::{RsProgress, RsProgressType},
    },
    error::{RsError, RsResult},
    plugins::sources::{SourceRead, error::SourcesError},
    tools::log::{LogServiceType, log_error, log_warn},
};

const PLUGIN_CONVERT_FINALIZATION_ERROR: &str = "Unable to save converted video";
/// How many converted files are downloaded at once: more would only share the connection.
const SAVES_AT_ONCE: usize = 2;
/// How many times a file is asked before its job fails.
const SAVE_ATTEMPTS: usize = 3;

/// The plugin jobs whose file is being saved, or waits for its turn, by id: what stops
/// each. A job stays there until its row says it ended, or is gone.
#[derive(Debug)]
pub struct PluginConvertSaves {
    running: Mutex<HashMap<String, CancellationToken>>,
    slots: Semaphore,
}

impl Default for PluginConvertSaves {
    fn default() -> Self {
        Self {
            running: Default::default(),
            slots: Semaphore::new(SAVES_AT_ONCE),
        }
    }
}

impl PluginConvertSaves {
    fn running(&self) -> MutexGuard<'_, HashMap<String, CancellationToken>> {
        self.running.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The jobs being saved. Read it before the jobs' rows: one that ends in between is
    /// then read as ended, never as one to save again.
    pub fn ids(&self) -> Vec<String> {
        self.running().keys().cloned().collect()
    }

    /// `None` when the job is being saved already.
    fn start(&self, id: &str) -> Option<CancellationToken> {
        let mut running = self.running();
        if running.contains_key(id) {
            return None;
        }
        let cancel = CancellationToken::new();
        running.insert(id.to_string(), cancel.clone());
        Some(cancel)
    }

    pub fn contains(&self, id: &str) -> bool {
        self.running().contains_key(id)
    }

    /// Forgets the job `id`, its row ended or gone, and stops its save if it is under way.
    pub fn remove(&self, id: &str) {
        if let Some(cancel) = self.running().remove(id) {
            cancel.cancel();
        }
    }
}

/// Reads `inner` until `cancel`: then a read fails, as on a lost connection, and what was
/// written is removed. Once read to its end, a cancel no longer changes anything.
struct UntilCancelled<R> {
    inner: R,
    cancelled: Pin<Box<WaitForCancellationFutureOwned>>,
}

impl<R> UntilCancelled<R> {
    fn new(inner: R, cancel: &CancellationToken) -> Self {
        Self {
            inner,
            cancelled: Box::pin(cancel.clone().cancelled_owned()),
        }
    }
}

impl<R: AsyncRead + Unpin> AsyncRead for UntilCancelled<R> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.cancelled.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(io::Error::other("canceled")));
        }
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

fn canceled() -> RsError {
    RsError::Error("canceled".to_string())
}

impl ModelController {
    /// Saves the file of the plugin job `item`, done on its plugin as `job_id`, in a task
    /// of its own. Its row keeps an active status until then: a server stopped meanwhile
    /// reads the job as done again, and saves it.
    pub(super) fn start_plugin_convert_save(&self, mut item: PluginConvertQueueItem, job_id: &str) {
        let Some(cancel) = self.plugin_convert_saves.start(&item.id) else {
            return;
        };
        item.progress = 1.0;
        let (mc, job_id) = (self.clone(), job_id.to_string());
        tokio::spawn(async move {
            // In a task of its own: a panic in it still ends the save here.
            let save = {
                let (mc, item) = (mc.clone(), item.clone());
                let (job_id, cancel) = (job_id.clone(), cancel.clone());
                tokio::spawn(async move { mc.save_plugin_convert(&item, &job_id, &cancel).await })
            };
            let saved = save
                .await
                .unwrap_or_else(|error| Err(RsError::Error(error.to_string())));
            if let (Err(error), false) = (&saved, cancel.is_cancelled()) {
                log_error(
                    LogServiceType::Source,
                    format!(
                        "Failed to finalize plugin convert job {}: {}",
                        item.id,
                        public_message(error)
                    ),
                );
                let failed = mc
                    .fail_plugin_convert_queue_item(
                        &item,
                        PLUGIN_CONVERT_FINALIZATION_ERROR.to_string(),
                    )
                    .await;
                if let Err(error) = failed {
                    log_error(
                        LogServiceType::Source,
                        format!("Failed to end plugin convert job {}: {error:#}", item.id),
                    );
                }
            }
            if !cancel.is_cancelled() {
                mc.plugin_convert_saves.remove(&item.id);
            } else if saved.is_err() {
                // Removed: only the plugin's copy is left.
                mc.clean_plugin_convert(&item, &job_id).await;
            }
        });
    }

    async fn save_plugin_convert(
        &self,
        item: &PluginConvertQueueItem,
        job_id: &str,
        cancel: &CancellationToken,
    ) -> RsResult<()> {
        // Removed before its save was known.
        let there = (self.store)
            .get_plugin_convert_queue_item(&item.id)
            .await?
            .is_some_and(|item| item.status.is_active());
        if !there {
            cancel.cancel();
            self.plugin_convert_saves.remove(&item.id);
        }
        if cancel.is_cancelled() {
            return Err(canceled());
        }
        // Encoded: 100%, not where the last read left it.
        self.send_convert_progress(ConvertMessage {
            library: item.library_id.clone(),
            progress: ConvertProgress {
                id: item.id.clone(),
                filename: item.filename.clone(),
                percent: 1.0,
                status: RsVideoTranscodeStatus::Processing,
                request: Some(item.request.clone()),
                ..Default::default()
            },
        });

        let _slot = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(canceled()),
            slot = self.plugin_convert_saves.slots.acquire() => {
                slot.map_err(|error| RsError::Error(error.to_string()))?
            }
        };
        let link = tokio::select! {
            biased;
            _ = cancel.cancelled() => return Err(canceled()),
            link = self.convert_link(job_id, &item.plugin_id) => link?,
        };
        let media = self.add_converted_file(item, link, cancel).await?;

        let store = self.store.get_library_store(&item.library_id)?;
        if let Err(e) = store
            .copy_media_relations(item.media_id.clone(), media.id.clone())
            .await
        {
            log_warn(
                LogServiceType::Source,
                format!("Failed to copy relations to converted media: {e:?}"),
            );
        }
        if let Ok(existing_thumb) = self
            .media_image(
                &item.library_id,
                &item.media_id,
                None,
                &ConnectedUser::ServerAdmin,
            )
            .await
            && let Err(e) = self
                .update_media_image(
                    &item.library_id,
                    &media.id,
                    existing_thumb.stream,
                    &ConnectedUser::ServerAdmin,
                )
                .await
        {
            log_warn(
                LogServiceType::Source,
                format!("Failed to copy thumbnail to converted media: {e:?}"),
            );
        }
        self.clean_plugin_convert(item, job_id).await;

        let there = self
            .store
            .update_plugin_convert_queue_item(
                &item.id,
                PluginConvertQueueForUpdate {
                    status: Some(PluginConvertQueueStatus::Completed),
                    progress: Some(1.0),
                    converted_id: Some(media.id.clone()),
                    ..Default::default()
                },
            )
            .await?;
        // Removed meanwhile, too late to stop it: its last event was sent.
        if !there {
            return Ok(());
        }
        self.send_convert_progress(ConvertMessage {
            library: item.library_id.clone(),
            progress: ConvertProgress {
                id: item.id.clone(),
                filename: item.filename.clone(),
                converted_id: Some(media.id),
                done: true,
                percent: 1.0,
                status: RsVideoTranscodeStatus::Completed,
                request: Some(item.request.clone()),
                ..Default::default()
            },
        });
        Ok(())
    }

    /// Downloads `link`, what the job `item` made, as a new media of its library, with the
    /// source's infos, or gives the media that is this file already. Stopped by `cancel` until the file is read.
    async fn add_converted_file(
        &self,
        item: &PluginConvertQueueItem,
        link: RsRequest,
        cancel: &CancellationToken,
    ) -> RsResult<Media> {
        let store = self.store.get_library_store(&item.library_id)?;
        let media = store
            .get_media(&item.media_id, None)
            .await?
            .ok_or(SourcesError::UnableToFindMedia(
                item.library_id.clone(),
                item.media_id.clone(),
                "add_converted_file".to_string(),
            ))?
            .item;
        let mut infos: MediaForUpdate = media.into();
        // One transfer for the apps, whatever the attempts.
        let upload_id = nanoid!();
        infos.upload_id = Some(upload_id.clone());
        let progress =
            self.create_progress_sender(item.library_id.clone(), Some(upload_id.clone()), None);

        let mut transferring = false;
        let mut attempt = 0;
        let added = loop {
            attempt += 1;
            let reading = SourceRead::Request(link.clone()).into_reader(
                Some(&item.library_id),
                None,
                None,
                Some((self.clone(), &ConnectedUser::ServerAdmin)),
                None,
            );
            let reader = tokio::select! {
                biased;
                _ = cancel.cancelled() => Err(canceled()),
                reader = reading => reader,
            };
            let added = match reader {
                Ok(reader) => {
                    transferring = true;
                    let mut infos = infos.clone();
                    infos.size = reader.size;
                    if reader.mime.is_some() {
                        infos.mimetype = reader.mime.clone();
                    }
                    self.add_library_file_telling(
                        &item.library_id,
                        &item.filename,
                        infos,
                        UntilCancelled::new(reader.stream, cancel),
                        progress.clone(),
                        &ConnectedUser::ServerAdmin,
                    )
                    .await
                }
                Err(error) => Err(error),
            };
            match added {
                // There already, as when the server stopped once it was added: its
                // transfer ended with `Duplicate`.
                Err(RsError::Model(Error::Duplicate(_, MediaElement::Media(existing)))) => {
                    return Ok(existing);
                }
                Err(error) if attempt < SAVE_ATTEMPTS && !cancel.is_cancelled() => log_warn(
                    LogServiceType::Source,
                    format!(
                        "Attempt {attempt}/{SAVE_ATTEMPTS} failed for plugin convert {}: {}",
                        item.id,
                        public_message(&error)
                    ),
                ),
                added => break added,
            }
        };
        if let (Err(error), true) = (&added, transferring) {
            // The apps show its transfer: it ends too, after all its progress.
            let reason = match cancel.is_cancelled() {
                true => "canceled".to_string(),
                false => public_message(error),
            };
            let _ = progress
                .send(RsProgress {
                    id: upload_id,
                    filename: Some(item.filename.clone()),
                    kind: RsProgressType::Failed(reason),
                    ..Default::default()
                })
                .await;
        }
        added
    }

    /// Removes what the plugin keeps of a job.
    async fn clean_plugin_convert(&self, item: &PluginConvertQueueItem, job_id: &str) {
        if let Err(e) = self.convert_clean(job_id, &item.plugin_id).await {
            log_error(
                LogServiceType::Source,
                format!("Failed to clean plugin convert job {}: {e:?}", item.id),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;
    use std::time::Duration;

    use axum::{Router, body::Body, routing::get};
    use rs_plugin_common_interfaces::{RsRequestStatus, video::VideoConvertRequest};
    use tokio::io::AsyncReadExt;
    use tokio_stream::StreamExt;

    use super::*;
    use crate::{
        domain::{
            library::{LibraryType, ServerLibrary},
            media::{MediaForAdd, MediaForInsert},
            plugin_convert_queue::PluginConvertQueueForInsert,
        },
        routes::sse::SseEvent,
    };

    /// A controller with the library `library` at `root`, the media `source` in it, and
    /// its job `job` running on a plugin that doesn't exist.
    async fn controller(root: &Path) -> (ModelController, PluginConvertQueueItem) {
        let mc = ModelController::for_tests("library").await;
        let library = ServerLibrary {
            id: "library".into(),
            name: "Library".into(),
            source: "PathProvider".into(),
            root: Some(root.to_string_lossy().to_string()),
            kind: LibraryType::Photos,
            ..Default::default()
        };
        mc.store.add_library(library.clone()).await.unwrap();
        mc.cache_update_library(library).await;
        let store = mc.store.get_library_store("library").unwrap();
        let media = MediaForAdd {
            name: "video.mkv".into(),
            mimetype: "video/x-matroska".into(),
            ..Default::default()
        };
        let id = "source".to_string();
        store.add_media(MediaForInsert { id, media }).await.unwrap();
        mc.store
            .add_plugin_convert_queue_item(PluginConvertQueueForInsert {
                id: "job".into(),
                plugin_id: "plugin".into(),
                library_id: "library".into(),
                media_id: "source".into(),
                filename: "video.mp4".into(),
                request: VideoConvertRequest::default(),
                requested_by: None,
            })
            .await
            .unwrap();
        let running = PluginConvertQueueForUpdate {
            status: Some(PluginConvertQueueStatus::Processing),
            plugin_job_id: Some("remote".into()),
            ..Default::default()
        };
        mc.store
            .update_plugin_convert_queue_item("job", running)
            .await
            .unwrap();
        let item = mc.store.get_plugin_convert_queue_item("job").await.unwrap();
        (mc, item.unwrap())
    }

    /// A server giving a whole file at `/whole`, and at `/stalled` one that stops coming.
    async fn converter() -> String {
        let stalled = || async {
            let first = tokio_stream::once(Ok::<_, io::Error>("start"));
            Body::from_stream(first.chain(tokio_stream::pending()))
        };
        let app = Router::new()
            .route("/whole", get(|| async { "converted" }))
            .route("/stalled", get(stalled));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        url
    }

    /// What a plugin gives for its file `path`: a link read as it is.
    async fn link(path: &str) -> RsRequest {
        RsRequest {
            status: RsRequestStatus::FinalPublic,
            ..RsRequest::from_url(&format!("{}/{path}", converter().await))
        }
    }

    /// The files of a library's folder named as the converted one.
    fn converted_files(root: &Path) -> usize {
        std::fs::read_dir(root)
            .unwrap()
            .flatten()
            .map(|entry| match entry.file_type().unwrap().is_dir() {
                true => converted_files(&entry.path()),
                false => entry.file_name().to_string_lossy().contains("video") as usize,
            })
            .sum()
    }

    async fn converted_files_are(root: &Path, count: usize) {
        let reached = async {
            while converted_files(root) != count {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let reached = tokio::time::timeout(Duration::from_secs(10), reached).await;
        reached.unwrap_or_else(|_| panic!("never {count} converted files"));
    }

    #[tokio::test]
    async fn a_converted_file_is_added_to_the_library() {
        let root = tempfile::tempdir().unwrap();
        let (mc, item) = controller(root.path()).await;
        let link = link("whole").await;
        let media = mc
            .add_converted_file(&item, link, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(media.name, "video.mp4");
        assert_eq!(converted_files(root.path()), 1);
    }

    #[tokio::test]
    async fn a_file_already_added_gives_its_media() {
        let root = tempfile::tempdir().unwrap();
        let (mc, item) = controller(root.path()).await;
        let link = link("whole").await;
        let cancel = CancellationToken::new();
        let added = mc.add_converted_file(&item, link.clone(), &cancel).await;
        let mut events = mc.sse_tx.subscribe();
        let again = mc.add_converted_file(&item, link, &cancel).await;
        let id = added.unwrap().id;
        assert_ne!(id, "source");
        assert_eq!(again.unwrap().id, id);
        converted_files_are(root.path(), 1).await;
        // One transfer, ended once, by the media it is.
        let ended = async {
            loop {
                if let SseEvent::UploadProgress(message) = events.recv().await.unwrap()
                    && message.progress.kind != RsProgressType::Transfert
                {
                    break message.progress.kind;
                }
            }
        };
        let ended = tokio::time::timeout(Duration::from_secs(5), ended).await;
        assert_eq!(ended.unwrap(), RsProgressType::Duplicate(id));
        tokio::time::sleep(Duration::from_millis(100)).await;
        while let Ok(event) = events.try_recv() {
            assert!(!matches!(event, SseEvent::UploadProgress(_)));
        }
    }

    #[tokio::test]
    async fn a_save_cancelled_while_it_downloads_keeps_nothing() {
        let root = tempfile::tempdir().unwrap();
        let (mc, item) = controller(root.path()).await;
        let mut events = mc.sse_tx.subscribe();
        let link = link("stalled").await;
        let cancel = CancellationToken::new();
        let saving = {
            let (mc, cancel) = (mc.clone(), cancel.clone());
            tokio::spawn(async move { mc.add_converted_file(&item, link, &cancel).await })
        };
        // Once some of the file is written.
        converted_files_are(root.path(), 1).await;
        cancel.cancel();
        let ended = tokio::time::timeout(Duration::from_secs(5), saving).await;
        assert!(ended.expect("stopped at once").unwrap().is_err());
        // Removed in the background, once Windows lets go of it.
        converted_files_are(root.path(), 0).await;
        let failed = async {
            loop {
                if let SseEvent::UploadProgress(message) = events.recv().await.unwrap()
                    && let RsProgressType::Failed(reason) = message.progress.kind
                {
                    break reason;
                }
            }
        };
        let failed = tokio::time::timeout(Duration::from_secs(5), failed).await;
        assert_eq!(failed.unwrap(), "canceled");
    }

    #[tokio::test]
    async fn a_read_fails_once_cancelled() {
        let cancel = CancellationToken::new();
        let mut reader = UntilCancelled::new(&b"file"[..], &cancel);
        let mut read = String::new();
        reader.read_to_string(&mut read).await.unwrap();
        assert_eq!(read, "file");
        cancel.cancel();
        let mut reader = UntilCancelled::new(&b"file"[..], &cancel);
        assert!(reader.read_to_string(&mut read).await.is_err());
    }

    /// The statuses told by the events of conversions.
    fn told(
        events: &mut tokio::sync::broadcast::Receiver<SseEvent>,
    ) -> Vec<RsVideoTranscodeStatus> {
        let mut told = vec![];
        while let Ok(event) = events.try_recv() {
            if let SseEvent::ConvertProgress(message) = event {
                told.push(message.progress.status);
            }
        }
        told
    }

    async fn save_ended(mc: &ModelController) {
        let ended = async {
            while !mc.plugin_convert_saves.ids().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        };
        let ended = tokio::time::timeout(Duration::from_secs(5), ended).await;
        ended.expect("the save ends");
    }

    #[tokio::test]
    async fn a_failed_request_never_tells_its_link() {
        let failed = reqwest::get("http://127.0.0.1:1/file?token=secret").await;
        let message = public_message(&RsError::Reqwest(failed.unwrap_err()));
        assert!(message.contains("its link"), "{message}");
        assert!(!message.contains("secret"), "{message}");
    }

    #[tokio::test]
    async fn a_failed_save_fails_its_job_and_frees_its_place() {
        let root = tempfile::tempdir().unwrap();
        let (mc, item) = controller(root.path()).await;
        let mut events = mc.sse_tx.subscribe();
        // No link: its plugin doesn't exist.
        mc.start_plugin_convert_save(item, "remote");
        save_ended(&mc).await;
        let item = mc.store.get_plugin_convert_queue_item("job").await.unwrap();
        assert_eq!(item.unwrap().status, PluginConvertQueueStatus::Failed);
        assert_eq!(
            told(&mut events),
            [
                RsVideoTranscodeStatus::Processing,
                RsVideoTranscodeStatus::Failed
            ]
        );
        assert_eq!(mc.plugin_convert_saves.slots.available_permits(), 2);
    }

    #[tokio::test]
    async fn a_job_removed_as_its_save_starts_tells_nothing_more() {
        let root = tempfile::tempdir().unwrap();
        let (mc, item) = controller(root.path()).await;
        mc.remove_plugin_convert_job("library", "job", &ConnectedUser::ServerAdmin)
            .await
            .unwrap();
        let mut events = mc.sse_tx.subscribe();
        mc.start_plugin_convert_save(item.clone(), "remote");
        save_ended(&mc).await;
        mc.fail_plugin_convert_queue_item(&item, "late".into())
            .await
            .unwrap();
        assert!(told(&mut events).is_empty());
    }

    #[tokio::test]
    async fn a_job_being_saved_is_not_asked_for_again() {
        let root = tempfile::tempdir().unwrap();
        let (mc, _) = controller(root.path()).await;
        // Asking its status fails, its plugin doesn't exist: counted.
        let asked = async || mc.plugin_convert_status_failures.read().await.len();
        let save = mc.plugin_convert_saves.start("job").unwrap();
        assert!(mc.plugin_convert_saves.start("job").is_none());
        mc.tick_plugin_convert_queue().await.unwrap();
        assert_eq!(asked().await, 0);
        // Removed while it is saved: the save stops and the job is gone.
        mc.remove_plugin_convert_job("library", "job", &ConnectedUser::ServerAdmin)
            .await
            .unwrap();
        assert!(save.is_cancelled());
        assert!(!mc.plugin_convert_saves.contains("job"));
        assert!(mc.plugin_convert_saves.ids().is_empty());

        let (mc, _) = controller(root.path()).await;
        mc.tick_plugin_convert_queue().await.unwrap();
        assert_eq!(mc.plugin_convert_status_failures.read().await.len(), 1);
    }
}
