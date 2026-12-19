use crate::{
    domain::plugin::Plugin,
    error::{RsError, RsResult},
    model::{
        ModelController,
        embeddings::is_undecodable_media,
        tagging::{
            MediaTagger, ModelTagging, TAGGING_MAX_ATTEMPTS, TaggingPassState,
            TaggingProgressMessage, tagging_model_version,
        },
        users::ConnectedUser,
    },
    tools::{
        get_time,
        log::{LogServiceType, log_error, log_info},
    },
};
use axum::async_trait;
use futures::StreamExt;
use serde::{Deserialize, Serialize};
use tokio_util::task::AbortOnDropHandle;

use super::RsSchedulerTask;

/// Medias read per query of the queue.
const CHUNK_SIZE: usize = 20;
/// Medias whose images are being read while the model is on another one.
const READ_AHEAD: usize = 2;
/// That many failures in a row point at the model or the storage, not at the medias:
/// the pass leaves the model so they are not all given up on.
const MAX_CONSECUTIVE_FAILURES: u32 = 5;

/// Tags the photos and videos each image classification model assigned to a library
/// has not tagged yet (see `docs/TAGGING.md` "The tagging pass").
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct TaggingTask {
    pub specific_library: Option<String>,
}

/// Counters of a pass of one model over one library. Kept by the caller, so they are
/// known however the pass ends.
struct ModelPass {
    library: String,
    plugin: Plugin,
    version: String,
    /// Medias the pass covers, see `TaggingProgressMessage::total`.
    total: u64,
    processed: u64,
    tagged: u64,
    /// Set when the pass leaves the library before its pending medias are done.
    stopped: Option<TaggingPassState>,
}

impl ModelPass {
    fn progress(&self, state: TaggingPassState) -> TaggingProgressMessage {
        TaggingProgressMessage {
            library: self.library.clone(),
            model: self.plugin.path.clone(),
            state,
            processed: self.processed,
            tagged: self.tagged,
            total: self.total,
        }
    }
}

#[async_trait]
impl RsSchedulerTask for TaggingTask {
    async fn execute(&self, mc: ModelController) -> RsResult<()> {
        // A manual run and the recurring one must not tag the same medias twice.
        if !mc.try_start_tagging_pass() {
            // The running pass goes over every library once more when it is done, so
            // the library asked for now is not left to the recurring pass. Asked, then
            // tried again: a pass that ended in between has not seen the request.
            mc.request_tagging_rerun();
            if !mc.try_start_tagging_pass() {
                log_info(
                    LogServiceType::Scheduler,
                    "Media tagging already running, asked it to run again".to_string(),
                );
                return Ok(());
            }
        }
        let mut specific = self.specific_library.clone();
        loop {
            let result = {
                // Released however the pass ends, a panic included.
                let _running = TaggingPassRunning(&mc);
                self.tag_libraries(&mc, specific.as_deref()).await
            };
            if !mc.take_tagging_rerun() {
                return result;
            }
            if !mc.try_start_tagging_pass() {
                // Another pass started meanwhile: the request is now its own.
                mc.request_tagging_rerun();
                return result;
            }
            if let Err(error) = result {
                log_error(
                    LogServiceType::Scheduler,
                    format!("Media tagging failed: {error:#}"),
                );
            }
            specific = None;
        }
    }
}

/// Marks the tagging pass as over when dropped.
struct TaggingPassRunning<'a>(&'a ModelController);

impl Drop for TaggingPassRunning<'_> {
    fn drop(&mut self) {
        self.0.finish_tagging_pass();
    }
}

impl TaggingTask {
    async fn tag_libraries(&self, mc: &ModelController, specific: Option<&str>) -> RsResult<()> {
        let libraries = mc.get_libraries(&ConnectedUser::ServerAdmin).await?;
        for library in libraries {
            if let Some(specific) = specific {
                if library.id != specific {
                    continue;
                }
            }
            // The server cannot read the files of these libraries.
            if mc.cache_get_library_crypt(&library.id).await {
                continue;
            }
            let models = match mc.library_tagging_models(&library.id).await {
                Ok(models) => models,
                Err(error) => {
                    log_error(
                        LogServiceType::Scheduler,
                        format!(
                            "Unable to read the tagging models of library {}: {error:#}",
                            library.name
                        ),
                    );
                    continue;
                }
            };
            // One model at a time, let go once its pass is over (the GPU is shared).
            for plugin in models {
                if let Err(error) = self.tag_library_with(mc, &library.id, plugin).await {
                    log_error(
                        LogServiceType::Scheduler,
                        format!(
                            "Media tagging of library {} failed: {error:#}",
                            library.name
                        ),
                    );
                }
            }
        }
        Ok(())
    }

    /// The pass of one model over one library.
    async fn tag_library_with(
        &self,
        mc: &ModelController,
        library_id: &str,
        plugin: Plugin,
    ) -> RsResult<()> {
        let store = mc.store.get_library_store(library_id)?;
        let version = tagging_model_version(&plugin.path);
        let pending = store
            .count_media_tagging(plugin.path.clone(), version.clone(), TAGGING_MAX_ATTEMPTS)
            .await?
            .pending;
        if pending == 0 {
            return Ok(());
        }
        if !mc.tagging.backend.prepare(&plugin).await? {
            // A built-in model downloading: a later pass carries on.
            log_info(
                LogServiceType::Scheduler,
                format!(
                    "Tagging model {} not ready yet, {} medias of library {} wait for it",
                    plugin.path, pending, library_id
                ),
            );
            return Ok(());
        }
        log_info(
            LogServiceType::Scheduler,
            format!(
                "Tagging {} medias of library {} with {}",
                pending, library_id, plugin.path
            ),
        );
        let mut pass = ModelPass {
            library: library_id.to_string(),
            plugin,
            version,
            total: pending,
            processed: 0,
            tagged: 0,
            stopped: None,
        };
        mc.send_tagging_progress(pass.progress(TaggingPassState::Started));
        // Every way out of the pass is reported, so a listener that saw it start also
        // sees it end.
        let result = self.run(mc, &mut pass).await;
        let state = match &result {
            Err(_) => TaggingPassState::Failed,
            Ok(()) => pass.stopped.unwrap_or(TaggingPassState::Completed),
        };
        mc.send_tagging_progress(pass.progress(state));
        result?;
        log_info(
            LogServiceType::Scheduler,
            format!(
                "Tagged {} of {} medias of library {} with {}",
                pass.tagged, pass.processed, library_id, pass.plugin.path
            ),
        );
        Ok(())
    }

    async fn run(&self, mc: &ModelController, pass: &mut ModelPass) -> RsResult<()> {
        // A model that cannot load stops its pass before any media is charged with it.
        let tagger = mc.tagging.backend.load(&pass.plugin).await?;
        let result = self.tag_pending(mc, pass, tagger.as_ref()).await;
        // Released here, before the next model loads.
        drop(tagger);
        result
    }

    async fn tag_pending(
        &self,
        mc: &ModelController,
        pass: &mut ModelPass,
        tagger: &dyn MediaTagger,
    ) -> RsResult<()> {
        let store = mc.store.get_library_store(&pass.library)?;
        let pass_started = get_time().as_millis() as i64;
        let mut consecutive_failures: u32 = 0;
        let mut previous_ids: Vec<String> = Vec::new();
        loop {
            if !mc.tagging_model_assigned(&pass.library, &pass.plugin).await {
                pass.stopped = Some(TaggingPassState::Stopped);
                return Ok(());
            }
            let media_ids = store
                .get_medias_pending_tagging(
                    pass.plugin.path.clone(),
                    pass.version.clone(),
                    TAGGING_MAX_ATTEMPTS,
                    pass_started,
                    CHUNK_SIZE,
                )
                .await?;
            if media_ids.is_empty() {
                break;
            }
            // The same chunk twice means nothing in it could be tagged or recorded as
            // failed (library unreadable): left to a later pass.
            if media_ids == previous_ids {
                pass.stopped = Some(TaggingPassState::Interrupted);
                break;
            }
            // Medias uploaded or deleted since the pass started change what is left. At
            // least the chunk about to be processed: a media of it tagged or deleted
            // meanwhile is still counted as processed.
            let remaining = store
                .count_medias_pending_tagging(
                    pass.plugin.path.clone(),
                    pass.version.clone(),
                    TAGGING_MAX_ATTEMPTS,
                    pass_started,
                )
                .await?;
            pass.total = pass.processed + remaining.max(media_ids.len() as u64);

            // Each read is its own task, started when the media enters the buffer: it
            // goes on while the model works. Stopped with the buffer.
            let library = pass.library.clone();
            let mut read = futures::stream::iter(media_ids.clone())
                .map(|media_id| {
                    let (mc, library, id) = (mc.clone(), library.clone(), media_id.clone());
                    let images = AbortOnDropHandle::new(tokio::spawn(async move {
                        let backend = mc.tagging.backend.clone();
                        backend.images(&mc, &library, &id).await
                    }));
                    async move {
                        let images = images.await.unwrap_or_else(|error| {
                            Err(RsError::Error(format!("Join error: {}", error)))
                        });
                        (media_id, images)
                    }
                })
                .buffered(READ_AHEAD + 1);
            while let Some((media_id, images)) = read.next().await {
                if !mc.tagging_model_assigned(&pass.library, &pass.plugin).await {
                    pass.stopped = Some(TaggingPassState::Stopped);
                    return Ok(());
                }
                match self.tag_media(mc, pass, tagger, &media_id, images).await {
                    // Taken off the library while it ran: nothing written, and the pass
                    // stops (as its next check would).
                    Ok(ModelTagging::NoLongerAssigned(_)) => {
                        pass.stopped = Some(TaggingPassState::Stopped);
                        return Ok(());
                    }
                    Ok(ModelTagging::Tagged(_)) => {
                        pass.tagged += 1;
                        consecutive_failures = 0;
                        mc.send_media_tagged(&pass.library, &media_id).await;
                    }
                    // A media deleted while the pass ran says nothing about the model or
                    // the storage.
                    Err(_) if matches!(store.get_media_source(&media_id).await, Ok(None)) => {}
                    Err(error) => {
                        log_error(
                            LogServiceType::Scheduler,
                            format!(
                                "Error tagging media {} with {}: {:#}",
                                media_id, pass.plugin.path, error
                            ),
                        );
                        // A file that cannot be decoded says nothing about the model or
                        // the storage: a run of them does not end the pass.
                        if !is_undecodable_media(&error) {
                            consecutive_failures += 1;
                        }
                    }
                }
                pass.processed += 1;
                if consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
                    log_error(
                        LogServiceType::Scheduler,
                        format!(
                            "Stopping media tagging of library {} with {}: {} failures in a row",
                            pass.library, pass.plugin.path, consecutive_failures
                        ),
                    );
                    pass.stopped = Some(TaggingPassState::Interrupted);
                    return Ok(());
                }
                mc.send_tagging_progress(pass.progress(TaggingPassState::Running));
            }
            previous_ids = media_ids;
        }
        Ok(())
    }

    /// Tags one media from its images, or records why it could not (while the model is
    /// still assigned).
    async fn tag_media(
        &self,
        mc: &ModelController,
        pass: &ModelPass,
        tagger: &dyn MediaTagger,
        media_id: &str,
        images: RsResult<Vec<Vec<u8>>>,
    ) -> RsResult<ModelTagging> {
        let images = match images {
            Ok(images) if images.is_empty() => {
                Err(RsError::Error("No image to tag the media from".to_string()))
            }
            other => other,
        };
        let images = match images {
            Ok(images) => images,
            Err(error) => {
                // Recorded only while the model is still assigned (under the library's
                // tagging write gate): none comes back after a removal of its tags.
                if !matches!(
                    error,
                    RsError::Model(crate::model::error::Error::LibraryEncryptionUnavailable(_))
                ) && !mc
                    .record_media_tagging_failure(&pass.library, media_id, &pass.plugin, &error)
                    .await?
                {
                    return Ok(ModelTagging::NoLongerAssigned(vec![]));
                }
                return Err(error);
            }
        };
        let images: Vec<&[u8]> = images.iter().map(Vec::as_slice).collect();
        mc.tag_media_with_model(
            &pass.library,
            media_id,
            &pass.plugin,
            tagger,
            &images,
            true,
            false,
            &ConnectedUser::ServerAdmin,
        )
        .await
    }
}
