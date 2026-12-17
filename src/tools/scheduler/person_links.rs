use axum::async_trait;
use serde::{Deserialize, Serialize};

use super::RsSchedulerTask;
use crate::{error::RsResult, model::ModelController};

/// Reads the plain links of people again when what reads them changed: see
/// `model::person_links`.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PersonLinksTask {}

#[async_trait]
impl RsSchedulerTask for PersonLinksTask {
    async fn execute(&self, mc: ModelController) -> RsResult<()> {
        mc.read_plain_links().await
    }
}
