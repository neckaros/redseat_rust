use std::str::FromStr;

use crate::{
    ModelController, Result,
    domain::{
        library::LibraryRole,
        plugin::{PluginForAdd, PluginForInstall, PluginForUpdate},
        plugin_convert_queue::PluginConvertQueueStatus,
    },
    model::{person_lookups::is_link_picture, plugins::PluginQuery, users::ConnectedUser},
    tools::image_tools::image_mime,
};
use axum::{
    Json, Router,
    extract::{DefaultBodyLimit, Path, Query, State},
    http::header,
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post},
};
use rs_plugin_common_interfaces::{
    PluginType,
    request::{RsRequest, RsRequestStatus},
    url::RsLink,
    video::VideoConvertPlugin,
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::mw_range::RangeDefinition;

/// The largest body these routes take: a request as JSON (its manifest's data at most
/// `ytdl::MANIFEST_DATA_MAX`) is far smaller. The server takes any size elsewhere
/// (uploads).
pub const BODY_LIMIT: usize = 1024 * 1024;

pub fn routes(mc: ModelController) -> Router {
    Router::new()
        .route("/pages", get(handler_page_plugins))
        .route("/url/parse", get(handler_parse))
        .route("/url/expand", post(handler_expand))
        .route("/requests/process", post(handler_request_process))
        .route(
            "/requests/process/stream",
            post(handler_request_process_stream),
        )
        .route("/requests/url", get(handler_request_url))
        .route("/requests/url/stream", get(handler_request_url_stream))
        .route(
            "/requests/url/sharetoken",
            get(handler_request_url_sharetoken),
        )
        .route("/requests/sharetoken", post(handler_request_sharetoken))
        .route(
            "/requests/shared/stream",
            get(handler_shared_request_stream),
        )
        .route("/requests/thumbnail", get(handler_request_thumbnail))
        // Request processing routes
        .route("/requests/check-instant", post(handler_check_instant))
        .route("/requests/add", post(handler_request_add))
        .route("/requests/processing", get(handler_list_processing))
        .route("/requests/processing/:id", get(handler_get_processing))
        .route(
            "/requests/processing/:id/progress",
            get(handler_get_processing_progress),
        )
        .route(
            "/requests/processing/:id/pause",
            post(handler_pause_processing),
        )
        .route(
            "/requests/processing/:id",
            delete(handler_remove_processing),
        )
        .route("/videoconvert", get(handler_list_video_convert))
        .route(
            "/videoconvert/:plugin_id/capabilities",
            get(handler_video_convert_caps),
        )
        .route("/videoconvert/jobs", get(handler_list_video_convert_jobs))
        .route(
            "/videoconvert/jobs/:id",
            delete(handler_remove_video_convert_job),
        )
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(mc)
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct ExpandQuery {
    pub url: String,
}

/// The library's plugins reading the pages of some sites, with their sites.
async fn handler_page_plugins(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let plugins = mc.get_page_plugins(&library_id, &user).await?;
    Ok(Json(json!(plugins)))
}

async fn handler_parse(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<ExpandQuery>,
) -> Result<Json<Value>> {
    user.check_role(&crate::model::users::UserRole::Read)?;
    user.check_library_role(&library_id, crate::domain::library::LibraryRole::Read)?;
    let wasm = mc.read_person_link(&library_id, &query.url).await?;
    let body = Json(json!(wasm));
    Ok(body)
}
async fn handler_expand(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(link): Json<RsLink>,
) -> Result<Json<Value>> {
    user.check_role(&crate::model::users::UserRole::Read)?;

    let wasm = mc.exec_expand(Some(library_id), link, &user).await?;

    let body = Json(json!(wasm));
    Ok(body)
}

async fn handler_request_url(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<ExpandQuery>,
) -> Result<Json<Value>> {
    let request = RsRequest {
        url: query.url,
        ..Default::default()
    };
    let wasm = mc
        .exec_request(request, Some(library_id), false, None, &user, None)
        .await?;
    let body = match wasm {
        crate::plugins::sources::SourceRead::Stream(_) => {
            return Err(crate::Error::Error(
                "Request processing returned a stream instead of request info".to_string(),
            ));
        }
        crate::plugins::sources::SourceRead::Request(r) => Json(json!(r)),
        crate::plugins::sources::SourceRead::Guarded(_, _) => Json(json!({"stream": true})),
    };
    Ok(body)
}

async fn handler_request_url_stream(
    Path(library_id): Path<String>,
    range: Option<RangeDefinition>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<ExpandQuery>,
) -> Result<Response> {
    let request = RsRequest {
        url: query.url,
        ..Default::default()
    };
    let wasm = mc
        .exec_request(request, Some(library_id.clone()), false, None, &user, None)
        .await?;
    wasm.into_response(&library_id, range, None, Some((mc.clone(), &user)))
        .await
}

async fn handler_request_url_sharetoken(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<ExpandQuery>,
) -> Result<String> {
    let request = RsRequest {
        url: query.url,
        ..Default::default()
    };
    let sharetoken = mc
        .get_request_share_token(&library_id, &request, 6 * 60 * 60, &user)
        .await?;
    Ok(sharetoken)
}

/// A share token for a processed request (its body): see `model::shared_requests`.
async fn handler_request_sharetoken(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(request): Json<RsRequest>,
) -> Result<String> {
    let sharetoken = mc
        .share_request(&library_id, request, 6 * 60 * 60, &user)
        .await?;
    Ok(sharetoken)
}

/// Streams the request a share token of `/requests/sharetoken` names, as it is: no
/// plugin runs (it is processed).
async fn handler_shared_request_stream(
    Path(library_id): Path<String>,
    range: Option<RangeDefinition>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Response> {
    let request = mc.shared_request(&library_id, &user)?;
    let wasm = mc
        .exec_request(request, Some(library_id.clone()), false, None, &user, None)
        .await?;
    wasm.into_response(&library_id, range, None, Some((mc.clone(), &user)))
        .await
}

#[derive(Debug, Deserialize)]
struct ThumbnailQuery {
    /// The thumbnail's `RsRequest` as JSON (`RsRequest::thumbnail_request`).
    request: String,
}

/// The server's copy of a thumbnail (`RsRequest::saved_picture`).
fn saved_picture_response(picture: Vec<u8>) -> Response {
    let mime = image_mime(&picture).unwrap_or("application/octet-stream");
    ([(header::CONTENT_TYPE, mime)], picture).into_response()
}

/// A thumbnail that loads only with headers (`RsRequest::thumbnail_request`): fetched
/// as it is, with its headers, cookies and referer (no plugin runs), so a client can
/// show it as an image.
async fn handler_request_thumbnail(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<ThumbnailQuery>,
) -> Result<Response> {
    let request: RsRequest = serde_json::from_str(&query.request).map_err(|error| {
        crate::Error::InvalidParams(format!("Invalid thumbnail request: {error}"))
    })?;
    if let Some(picture) = mc.saved_picture(&library_id, &request, &user).await {
        return Ok(saved_picture_response(picture));
    }
    // A link's picture not found: its link is a page, not a picture.
    if is_link_picture(&request) {
        return Err(crate::Error::NotFound(
            "This link has no picture".to_string(),
        ));
    }
    let request = RsRequest {
        status: RsRequestStatus::FinalPrivate,
        ..request
    };
    mc.request_to_source(&library_id, request, &user)
        .await?
        .into_response(&library_id, None, None, Some((mc.clone(), &user)))
        .await
}

async fn handler_request_process(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(request): Json<RsRequest>,
) -> Result<Json<Value>> {
    let wasm = mc
        .exec_request(request, Some(library_id), false, None, &user, None)
        .await?;
    let body = match wasm {
        crate::plugins::sources::SourceRead::Stream(_) => {
            return Err(crate::Error::Error(
                "Request processing returned a stream instead of request info".to_string(),
            ));
        }
        crate::plugins::sources::SourceRead::Request(r) => Json(json!(r)),
        crate::plugins::sources::SourceRead::Guarded(_, _) => Json(json!({"stream": true})),
    };
    Ok(body)
}

async fn handler_request_process_stream(
    Path(library_id): Path<String>,
    range: Option<RangeDefinition>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(request): Json<RsRequest>,
) -> Result<Response> {
    if let Some(picture) = mc.saved_picture(&library_id, &request, &user).await {
        return Ok(saved_picture_response(picture));
    }
    // A link's picture not found: its link is a page, not a picture.
    if is_link_picture(&request) {
        return Err(crate::Error::NotFound(
            "This link has no picture".to_string(),
        ));
    }
    let wasm = mc
        .exec_request(request, Some(library_id.clone()), false, None, &user, None)
        .await?;
    wasm.into_response(&library_id, range, None, Some((mc.clone(), &user)))
        .await
}

async fn handler_list_video_convert(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    user.check_role(&crate::model::users::UserRole::Read)?;
    let wasm = mc
        .get_plugins_with_credential(PluginQuery {
            kind: Some(PluginType::VideoConvert),
            library: Some(library_id),
            ..Default::default()
        })
        .await?;
    let plugins = wasm
        .into_iter()
        .map(|p| VideoConvertPlugin {
            id: p.plugin.id,
            name: p.plugin.name,
            credential: p.credential.map(|c| c.name),
            capabilities: None,
        })
        .collect::<Vec<VideoConvertPlugin>>();
    let body = Json(json!(plugins));
    Ok(body)
}
async fn handler_video_convert_caps(
    Path((library_id, plugin_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    user.check_role(&crate::model::users::UserRole::Read)?;
    let wasm = mc.get_plugin_with_credential(&plugin_id).await?;
    let caps = mc.plugin_manager.get_convert_capabilities(wasm).await?;
    let body = Json(json!(caps));
    Ok(body)
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
#[serde(rename_all = "camelCase")]
struct VideoConvertJobsQuery {
    plugin_id: Option<String>,
    status: Option<String>,
}

async fn handler_list_video_convert_jobs(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<VideoConvertJobsQuery>,
) -> Result<Json<Value>> {
    let status = query
        .status
        .as_deref()
        .map(PluginConvertQueueStatus::from_str)
        .transpose()
        .map_err(|_| crate::Error::Error("Invalid plugin convert status".to_string()))?;
    let jobs = mc
        .list_plugin_convert_jobs(&library_id, query.plugin_id, status, &user)
        .await?;
    Ok(Json(json!(jobs)))
}

async fn handler_remove_video_convert_job(
    Path((library_id, id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    mc.remove_plugin_convert_job(&library_id, &id, &user)
        .await?;
    Ok(Json(json!({"removed": true})))
}

async fn handler_video_convert_status(
    Path((library_id, plugin_id, encode_id)): Path<(String, String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    user.check_role(&crate::model::users::UserRole::Read)?;
    let wasm = mc.get_plugin_with_credential(&plugin_id).await?;
    let status = mc.plugin_manager.convert_status(wasm, &encode_id).await?;
    let body = Json(json!(status));
    Ok(body)
}

// ============== Request Processing Handlers ==============

async fn handler_check_instant(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(request): Json<RsRequest>,
) -> Result<Json<Value>> {
    let result = mc
        .exec_check_instant(request, &library_id, &user, None)
        .await?;
    Ok(Json(json!({ "instant": result })))
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct RequestAddBody {
    request: RsRequest,
    media_ref: Option<String>,
}

async fn handler_request_add(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(body): Json<RequestAddBody>,
) -> Result<Json<Value>> {
    let result = mc
        .exec_request_add(body.request, &library_id, body.media_ref, &user, None)
        .await?;
    Ok(Json(json!(result)))
}

async fn handler_list_processing(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let processings = mc.list_request_processings(&library_id, &user).await?;
    Ok(Json(json!(processings)))
}

async fn handler_get_processing(
    Path((library_id, id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let processing = mc.get_request_processing(&library_id, &id, &user).await?;
    Ok(Json(json!(processing)))
}

async fn handler_get_processing_progress(
    Path((library_id, id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let result = mc.get_processing_progress(&library_id, &id, &user).await?;
    Ok(Json(json!(result)))
}

async fn handler_pause_processing(
    Path((library_id, id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let result = mc.pause_processing(&library_id, &id, &user).await?;
    Ok(Json(json!(result)))
}

async fn handler_remove_processing(
    Path((library_id, id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    mc.remove_processing(&library_id, &id, &user).await?;
    Ok(Json(json!({"status": "ok"})))
}

#[cfg(test)]
mod body_limit_tests {
    use super::*;
    use axum::{body::Body, http::Request};
    use tower::ServiceExt;

    /// These routes take at most [`BODY_LIMIT`], even under the server's layer that
    /// lifts the limit (uploads).
    #[tokio::test]
    async fn a_request_body_is_at_most_the_limit() {
        let plugins = Router::new()
            .route(
                "/requests/sharetoken",
                post(|Json(_): Json<Value>| async { "ok" }),
            )
            .layer(DefaultBodyLimit::max(BODY_LIMIT));
        let app = Router::new()
            .nest("/libraries/:libraryid/plugins", plugins)
            .layer(DefaultBodyLimit::disable());
        let post_json = |size: usize| {
            let body = format!("\"{}\"", "a".repeat(size));
            Request::post("/libraries/lib/plugins/requests/sharetoken")
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap()
        };
        let small = app.clone().oneshot(post_json(1000)).await.unwrap();
        assert_eq!(small.status(), 200);
        let big = app.oneshot(post_json(BODY_LIMIT + 1)).await.unwrap();
        assert_eq!(big.status(), 413);
    }
}
