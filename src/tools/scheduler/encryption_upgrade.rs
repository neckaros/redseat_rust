//! Encrypts again, in the second version of the format, the files the server protected
//! before. See `docs/MEDIA_FILES.md`, "Conversion of the files of the first version".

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
pub struct EncryptionUpgradeTask {}

impl EncryptionUpgradeTask {
    /// Starts a pass in `delay` seconds.
    pub async fn schedule(mc: &ModelController, delay: u64) -> RsResult<()> {
        mc.scheduler
            .add(
                RsTaskType::EncryptionUpgrade,
                RsSchedulerWhen::At(get_time().as_secs().saturating_add(delay)),
                Self::default(),
            )
            .await
    }
}

#[async_trait]
impl RsSchedulerTask for EncryptionUpgradeTask {
    async fn execute(&self, mc: ModelController) -> RsResult<()> {
        let mut left = false;
        for library in mc.store.get_libraries().await? {
            match mc.upgrade_library_encryption(&library.id, true).await {
                Ok(totals) => left |= totals.is_some_and(|totals| !totals.complete()),
                Err(error) => {
                    left = true;
                    log_error(
                        LogServiceType::Scheduler,
                        format!(
                            "Unable to encrypt again the files of library {}: {error:#}",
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
            Self::schedule(&mc, RETRY_DELAY).await?;
        }
        Ok(())
    }
}
