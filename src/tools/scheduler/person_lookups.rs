use axum::async_trait;
use serde::{Deserialize, Serialize};

use super::RsSchedulerTask;
use crate::{error::RsResult, model::ModelController};

/// Drops what was kept long enough of the medias found online of people: see
/// `model::person_lookups`.
#[derive(Debug, Serialize, Deserialize, Clone)]
pub struct PersonLookupsTask {}

#[async_trait]
impl RsSchedulerTask for PersonLookupsTask {
    async fn execute(&self, mc: ModelController) -> RsResult<()> {
        mc.clean_person_lookups().await
    }
}
