//! Runs the one-time repair of photo positions whose hemisphere was lost
//! (`src/model/gps_repair.rs`, `docs/MAP.md` "Positions of photos read before").

use axum::async_trait;
use serde::{Deserialize, Serialize};

use crate::{
    error::RsResult,
    model::{ModelController, gps_repair::GpsRepairOutcome, users::ConnectedUser},
    tools::{
        get_time,
        log::{LogServiceType, log_error},
    },
};

use super::{RsSchedulerTask, RsSchedulerWhen, RsTaskType};

/// Seconds after the server starts before the repair starts.
pub const GPS_REPAIR_START_DELAY: u64 = 180;
/// Seconds before a pass that left libraries unfinished starts again.
const RETRY_DELAY: u64 = 3600;

/// Repairs the photo positions of every library that still has its marker, one
/// library and one photo at a time. It starts after each start of the server; once
/// every library is done it only reads each library's marker.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub struct GpsRepairTask {}

#[async_trait]
impl RsSchedulerTask for GpsRepairTask {
    async fn execute(&self, mc: ModelController) -> RsResult<()> {
        let libraries = mc.get_libraries(&ConnectedUser::ServerAdmin).await?;
        let mut unfinished = false;
        for library in libraries {
            match mc.repair_library_gps(&library.id).await {
                Ok(GpsRepairOutcome::Done) => {}
                Ok(GpsRepairOutcome::Stopped) => unfinished = true,
                Err(error) => {
                    unfinished = true;
                    log_error(
                        LogServiceType::Scheduler,
                        format!(
                            "Unable to repair the photo positions of library {}: {:#}",
                            library.name, error
                        ),
                    );
                }
            }
            if mc.scheduler.is_cancelled().await {
                return Ok(());
            }
        }
        if unfinished {
            mc.scheduler
                .add(
                    RsTaskType::GpsRepair,
                    RsSchedulerWhen::At(get_time().as_secs().saturating_add(RETRY_DELAY)),
                    GpsRepairTask::default(),
                )
                .await?;
        }
        Ok(())
    }
}
