use axum::async_trait;
use serde::{Deserialize, Serialize};

use super::RsSchedulerTask;
use crate::{error::RsResult, model::ModelController};

/// Checks the people followed on a lookup plugin that are due: see
/// `model::person_follows`.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PersonFollowsTask {}

#[async_trait]
impl RsSchedulerTask for PersonFollowsTask {
    async fn execute(&self, mc: ModelController) -> RsResult<()> {
        mc.check_person_follows().await
    }
}
