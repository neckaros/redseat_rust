use std::{path::PathBuf, time::SystemTime};

use axum::async_trait;
use serde::{Deserialize, Serialize};

use super::RsSchedulerTask;
use crate::{
    error::RsResult,
    model::ModelController,
    plugins::sources::local_provider_for_library,
    server::get_server_local_path,
    tools::{
        log::{LogServiceType, log_error, log_info},
        temp_files::{Removed, TEMP_FILES_MAX_AGE, remove_untouched},
    },
};

/// How often the temporary folders are checked.
pub const TEMP_FILES_INTERVAL: u64 = 3600;

/// Removes what nothing touched for a day in the server's temporary folders: see
/// `tools::temp_files`.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct TempFilesTask {}

#[async_trait]
impl RsSchedulerTask for TempFilesTask {
    async fn execute(&self, mc: ModelController) -> RsResult<()> {
        let folders = temp_folders(&mc).await?;
        let removed = tokio::task::spawn_blocking(move || {
            let now = SystemTime::now();
            folders
                .iter()
                .fold(Removed::default(), |total, (folder, kept)| {
                    let removed = remove_untouched(folder, kept, now, TEMP_FILES_MAX_AGE);
                    Removed {
                        entries: total.entries + removed.entries,
                        bytes: total.bytes + removed.bytes,
                    }
                })
        })
        .await
        .map_err(|error| crate::Error::Error(format!("Temporary files pass stopped: {error}")))?;
        if removed.entries > 0 {
            log_info(
                LogServiceType::Scheduler,
                format!(
                    "Removed {} temporary files or folders untouched for a day ({} bytes)",
                    removed.entries, removed.bytes
                ),
            );
        }
        Ok(())
    }
}

/// The temporary folders, each with the names in it that are no temporary file.
async fn temp_folders(mc: &ModelController) -> RsResult<Vec<(PathBuf, &'static [&'static str])>> {
    let server = get_server_local_path().await?;
    let mut folders: Vec<(PathBuf, &'static [&'static str])> = vec![
        // Conversions, downloads, HLS sessions; the pictures of people's medias found
        // online expire on their own.
        (
            server.join(".cache"),
            &[crate::model::person_lookups::PICTURES_FOLDER],
        ),
        // gallery-dl's run configurations and cookie folders.
        (server.join("gallery-dl").join("runs"), &[]),
    ];
    // Each library's own: uploads to a plugin's storage staged there.
    for library in mc.store.get_libraries().await? {
        match local_provider_for_library(&library).await {
            Ok(local) => folders.push((local.get_full_path(".cache"), &[])),
            Err(error) => log_error(
                LogServiceType::Scheduler,
                format!(
                    "Unable to find the data folder of library {}: {error:#}",
                    library.id
                ),
            ),
        }
    }
    Ok(folders)
}
