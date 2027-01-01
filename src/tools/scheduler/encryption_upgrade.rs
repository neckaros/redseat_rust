//! Converts the files of the libraries the server protects: those of the first version of
//! the format, and all of them when a protection is turned on or off. See
//! `docs/MEDIA_FILES.md`, "Conversion of the files".

use axum::async_trait;
use serde::{Deserialize, Serialize};

use crate::{
    error::RsResult,
    model::ModelController,
    tools::{
        get_time,
        log::{LogServiceType, log_error},
    },
};

use super::{RsSchedulerTask, RsSchedulerWhen, RsTaskType};

/// Seconds after the server starts before the conversion starts.
pub const UPGRADE_START_DELAY: u64 = 180;
/// Seconds before a pass that left files starts again.
const RETRY_DELAY: u64 = 24 * 3600;

/// Converts the libraries one at a time, and has nothing to do once each is converted.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct EncryptionUpgradeTask {
    /// Only this one, as its admin asked: it doesn't wait for the others.
    library: Option<String>,
}

impl EncryptionUpgradeTask {
    /// Starts a pass in `delay` seconds, on one library or on all.
    pub async fn schedule(mc: &ModelController, library: Option<&str>, delay: u64) -> RsResult<()> {
        mc.scheduler
            .add(
                RsTaskType::EncryptionUpgrade,
                RsSchedulerWhen::At(get_time().as_secs().saturating_add(delay)),
                Self {
                    library: library.map(str::to_string),
                },
            )
            .await
    }
}

#[async_trait]
impl RsSchedulerTask for EncryptionUpgradeTask {
    async fn execute(&self, mc: ModelController) -> RsResult<()> {
        let mut left = false;
        for library in mc.store.get_libraries().await? {
            if (self.library.as_ref()).is_some_and(|only| *only != library.id) {
                continue;
            }
            match mc.upgrade_library_encryption(&library.id, true).await {
                Ok(totals) => left |= totals.is_some_and(|totals| !totals.complete()),
                Err(error) => {
                    left = true;
                    log_error(
                        LogServiceType::Scheduler,
                        format!(
                            "Unable to convert the files of library {}: {error:#}",
                            library.name
                        ),
                    );
                }
            }
            if mc.scheduler.is_cancelled().await {
                return Ok(());
            }
        }
        if left {
            // On all of them: a pass an admin just asked for on one isn't put off.
            Self::schedule(&mc, None, RETRY_DELAY).await?;
        }
        Ok(())
    }
}
