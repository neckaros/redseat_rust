//! Converts the AVIF images stored before the server moved to WebP, see
//! `docs/MEDIA_FILES.md`, "Stored images".

use std::time::{Duration, Instant};

use axum::async_trait;
use serde::{Deserialize, Serialize};

use crate::{
    domain::library::ServerLibraryForRead,
    error::RsResult,
    model::{
        image_files::{convert_library_images, ImageConversionTotals},
        users::ConnectedUser,
        ModelController,
    },
    tools::{
        get_time,
        log::{log_error, log_info, LogServiceType},
    },
};

use super::{RsSchedulerTask, RsSchedulerWhen, RsTaskType};

/// Seconds after the server starts before the conversion starts.
pub const WEBP_IMAGES_START_DELAY: u64 = 120;
/// Seconds before a pass that left libraries busy (an encryption change) starts again.
const RETRY_DELAY: u64 = 3600;
/// Seconds between two progress lines in the log.
const PROGRESS_LOG_INTERVAL: Duration = Duration::from_secs(60);

/// Converts the `.avif` images of every library to WebP, one library and one image at
/// a time. It starts on its own after each start of the server and has nothing to do
/// once every library is converted.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct WebpImagesTask {}

#[async_trait]
impl RsSchedulerTask for WebpImagesTask {
    async fn execute(&self, mc: ModelController) -> RsResult<()> {
        let libraries = mc.get_libraries(&ConnectedUser::ServerAdmin).await?;
        let mut busy = false;
        for library in libraries_to_convert(libraries) {
            match convert_library(&mc, &library.id, &library.name).await {
                Ok(totals) => busy |= totals.stopped,
                Err(error) => log_error(
                    LogServiceType::Scheduler,
                    format!(
                        "Unable to convert the images of library {} to WebP: {:#}",
                        library.name, error
                    ),
                ),
            }
            if mc.scheduler.is_cancelled().await {
                return Ok(());
            }
        }
        if busy {
            mc.scheduler
                .add(
                    RsTaskType::WebpImages,
                    RsSchedulerWhen::At(get_time().as_secs().saturating_add(RETRY_DELAY)),
                    WebpImagesTask::default(),
                )
                .await?;
        }
        Ok(())
    }
}

/// The libraries whose images the server can convert: not those the clients encrypt,
/// it has no key to their files. Those it encrypts itself are converted with its key.
fn libraries_to_convert(libraries: Vec<ServerLibraryForRead>) -> Vec<ServerLibraryForRead> {
    libraries
        .into_iter()
        .filter(|library| library.crypt != Some(true))
        .collect()
}

async fn convert_library(
    mc: &ModelController,
    library_id: &str,
    name: &str,
) -> RsResult<ImageConversionTotals> {
    let local = mc.library_source_for_library_unchecked(library_id).await?;
    let root = local.root().to_path_buf();
    drop(local);

    let started = Instant::now();
    let mut last_log = Instant::now();
    let mut announced = false;
    let totals = convert_library_images(
        &root,
        move || async move {
            // What an image write holds, so that an encryption change waits for the
            // image being converted and the key stays the same while it is.
            let gate = mc
                .library_encryption_gate(library_id)
                .await
                .read_owned()
                .await;
            let usable = mc.cache_get_library(library_id).await.is_some()
                && mc
                    .ensure_library_encryption_writable(library_id)
                    .await
                    .is_ok()
                && !mc.scheduler.is_cancelled().await;
            if !usable {
                return Ok(None);
            }
            let key = mc.get_library_encryption_key(library_id).await;
            Ok(Some((gate, key)))
        },
        true,
        |totals| {
            if !announced && totals.found > 0 {
                announced = true;
                log_info(
                    LogServiceType::Scheduler,
                    format!(
                        "Converting the {} AVIF images of library {} to WebP",
                        totals.found, name
                    ),
                );
            }
            if last_log.elapsed() >= PROGRESS_LOG_INTERVAL {
                last_log = Instant::now();
                log_info(
                    LogServiceType::Scheduler,
                    format!(
                        "WebP images of library {}: {} of {} done",
                        name,
                        totals.converted + totals.moved + totals.gone + totals.failed,
                        totals.found
                    ),
                );
            }
        },
    )
    .await?;

    if totals.found > 0 {
        log_info(
            LogServiceType::Scheduler,
            format!(
                "WebP images of library {} {} in {}s: {} found, {} converted, {} moved as they were, {} replaced meanwhile, {} failed (kept as AVIF), {} KB before, {} KB after",
                name,
                if totals.stopped { "stopped" } else { "done" },
                started.elapsed().as_secs(),
                totals.found,
                totals.converted,
                totals.moved,
                totals.gone,
                totals.failed,
                totals.bytes_before / 1024,
                totals.bytes_after / 1024,
            ),
        );
    }
    Ok(totals)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn libraries_encrypted_by_their_clients_are_skipped() {
        let library = |id: &str, crypt: Option<bool>| ServerLibraryForRead {
            id: id.to_string(),
            crypt,
            ..Default::default()
        };
        let kept = libraries_to_convert(vec![
            library("plain", None),
            library("crypt", Some(true)),
            library("not-crypt", Some(false)),
        ]);
        let ids: Vec<_> = kept.iter().map(|library| library.id.as_str()).collect();
        assert_eq!(ids, ["plain", "not-crypt"]);
    }
}
