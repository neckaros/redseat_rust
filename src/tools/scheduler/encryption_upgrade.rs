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
    /// Only this one: it doesn't wait for the others.
    library: Option<String>,
    /// When an admin asked for it, in milliseconds. The scheduler puts a task in the place of
    /// one that has the same parameters, and stops it when it runs: a pass that is asked for
    /// stops none, and no later one takes its place.
    asked: Option<u64>,
}

impl EncryptionUpgradeTask {
    /// Starts a pass in `delay` seconds, on one library or on all.
    pub async fn schedule(mc: &ModelController, library: Option<&str>, delay: u64) -> RsResult<()> {
        let task = Self {
            library: library.map(str::to_string),
            asked: None,
        };
        task.add(mc, delay).await
    }

    /// Starts a pass now on a library, as its admin asks.
    pub async fn ask(mc: &ModelController, library: &str) -> RsResult<()> {
        let task = Self {
            library: Some(library.to_string()),
            asked: Some(get_time().as_millis() as u64),
        };
        task.add(mc, 0).await
    }

    async fn add(self, mc: &ModelController, delay: u64) -> RsResult<()> {
        let at = RsSchedulerWhen::At(get_time().as_secs().saturating_add(delay));
        (mc.scheduler)
            .add(RsTaskType::EncryptionUpgrade, at, self)
            .await
    }
}

#[async_trait]
impl RsSchedulerTask for EncryptionUpgradeTask {
    async fn execute(&self, mc: ModelController) -> RsResult<()> {
        let mut left = Vec::new();
        for library in mc.store.get_libraries().await? {
            if (self.library.as_ref()).is_some_and(|only| *only != library.id) {
                continue;
            }
            match mc.upgrade_library_encryption(&library.id, true).await {
                Ok(Some(totals)) if !totals.complete() => left.push(library.id),
                Ok(_) => {}
                Err(error) => {
                    log_error(
                        LogServiceType::Scheduler,
                        format!(
                            "Unable to convert the files of library {}: {error:#}",
                            library.name
                        ),
                    );
                    left.push(library.id);
                }
            }
            if mc.scheduler.is_cancelled().await {
                return Ok(());
            }
        }
        // Each for itself: the pass of the others, if one is to come, isn't put off.
        for library in left {
            Self::schedule(&mc, Some(&library), RETRY_DELAY).await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::library::ServerLibrary;

    /// A library that can't be converted is tried again the day after, whatever else is to
    /// come: the pass on all of them, and the one its admin just asked for.
    #[tokio::test]
    async fn a_retry_takes_the_place_of_no_other_pass() {
        let root = tempfile::tempdir().unwrap();
        let mc = ModelController::for_tests("library").await;
        let library = ServerLibrary {
            id: "library".into(),
            source: "PathProvider".into(),
            // Away.
            root: Some(root.path().join("disk/library").to_string_lossy().into()),
            password: Some(r#"{"masterKey":"KEY","change":"on"}"#.replace("KEY", &key())),
            ..Default::default()
        };
        mc.store.add_library(library.clone()).await.unwrap();
        mc.cache_update_library(library).await;
        mc.scheduler.start(mc.clone()).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;

        EncryptionUpgradeTask::schedule(&mc, None, UPGRADE_START_DELAY)
            .await
            .unwrap();
        EncryptionUpgradeTask::ask(&mc, "library").await.unwrap();
        let pass = EncryptionUpgradeTask {
            library: Some("library".into()),
            asked: Some(1),
        };
        // As the scheduler keeps it.
        let pass = serde_json::to_string(&pass).unwrap();
        let pass: EncryptionUpgradeTask = serde_json::from_str(&pass).unwrap();
        pass.execute(mc.clone()).await.unwrap();

        let now = get_time().as_secs();
        let mut delays = (mc.scheduler.queued(RsTaskType::EncryptionUpgrade).await)
            .into_iter()
            .map(|at| (at + 30).saturating_sub(now) / 60)
            .collect::<Vec<_>>();
        delays.sort();
        assert_eq!(delays, [0, 3, 24 * 60]);
    }

    fn key() -> String {
        let keys = crate::model::library_crypt::FileKeys::generate(None).unwrap();
        keys.recovery_key().unwrap()
    }
}
