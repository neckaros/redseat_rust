//! The sites' sessions (admins only): see `crate::model::site_sessions` and
//! `docs/PLUGINS.md` "Site sessions".

use crate::{
    Result,
    domain::blocker::SiteSession,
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
        .route("/", get(handler_list).put(handler_put))
        .route("/:domain", delete(handler_delete))
        .with_state(mc)
}

async fn handler_list(
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    Ok(Json(json!(mc.get_site_sessions(&user).await?)))
}

/// Stores or replaces the session of its domain: the session stored.
async fn handler_put(
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(session): Json<SiteSession>,
) -> Result<Json<Value>> {
    Ok(Json(json!(mc.set_site_session(session, &user).await?)))
}

/// Removes the session of the domain: the session removed.
async fn handler_delete(
    Path(domain): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    Ok(Json(json!(mc.remove_site_session(&domain, &user).await?)))
}
