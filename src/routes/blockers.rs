//! The open blockers (admins only): see `crate::model::blockers` and `docs/PLUGINS.md`
//! "Blockers".

use crate::{
    Result,
    model::{ModelController, users::ConnectedUser},
};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{delete, get},
};
use serde_json::{Value, json};

pub fn routes(mc: ModelController) -> Router {
    Router::new()
        .route("/", get(handler_list))
        .route("/:id", delete(handler_dismiss))
        .with_state(mc)
}

/// The open blockers, with the work waiting on each.
async fn handler_list(
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    Ok(Json(json!(mc.get_blockers(&user).await?)))
}

/// Closes the blocker without solving it, its waiting work failing: the blocker closed.
async fn handler_dismiss(
    Path(id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    Ok(Json(json!(mc.dismiss_blocker(&id, &user).await?)))
}
