use std::{convert::Infallible, time::Duration};

use crate::{
    Error, Result,
    domain::people::{FaceAssign, FaceUnassign},
    error::RsError,
    model::{
        ModelController,
        people::{PeopleQuery, PersonForAdd, PersonForUpdate},
        person_lookups::PersonMediaSearch,
        users::ConnectedUser,
    },
    plugins::sources::error::SourcesError,
};
use axum::{
    Json, Router,
    body::Body,
    debug_handler,
    extract::{Multipart, Path, Query, State},
    response::{
        IntoResponse, Response,
        sse::{Event, KeepAlive, Sse},
    },
    routing::{delete, get, patch, post},
};
use futures::{Stream, TryStreamExt};
use rs_plugin_common_interfaces::{
    ElementType, ExternalImage, ImageType, RsRequest,
    domain::{
        person::Person,
        person_follow::{PersonFollowForAdd, PersonQueueIds},
        rs_ids::RsIds,
    },
    lookup::{RsLookupMovie, RsLookupPerson, RsLookupQuery},
    request::RsGroupDownload,
};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio_util::io::{ReaderStream, StreamReader};

use super::{
    ImageRequestOptions, LookupPagination, RatingUpdateBody, SearchQuery, SearchResultGroup,
    SseLookupSearchEvent, bind_downloads_to_person,
    image_cache::{ImageCache, VersionedImage},
    medias::{UploadOption, spawn_download},
};

pub fn routes(mc: ModelController) -> Router {
    Router::new()
        .route("/", get(handler_list))
        .route("/", post(handler_post))
        .route("/search", get(handler_search_people))
        .route("/searchstream", get(handler_search_people_stream))
        .route("/faces/detect", post(handler_detect_faces_in_media))
        .route("/faces/cluster", post(handler_cluster_unassigned_faces))
        .route("/faces/unassigned", get(handler_get_unassigned_faces))
        .route("/batch-detect", post(handler_batch_detect_faces))
        .route("/merge", post(handler_merge_people))
        .route("/faces/assign", post(handler_assign_face_to_person))
        .route("/faces/unassign", post(handler_unassign_face_from_person))
        .route(
            "/tasks/face-recognition",
            post(handler_start_face_recognition_task),
        )
        .route("/:id", get(handler_get))
        .route("/:id", patch(handler_patch))
        .route("/:id", delete(handler_delete))
        .route("/:id/refresh", get(handler_refresh))
        .route("/:id/search", get(handler_lookup))
        .route("/:id/searchstream", get(handler_lookup_stream))
        .route("/:id/search", post(handler_lookup_add))
        .route("/queue", get(handler_queue))
        .route("/queue/import", post(handler_queue_import))
        .route("/queue/dismiss", post(handler_queue_dismiss))
        .route("/:id/follows", get(handler_follows))
        .route("/:id/follows", post(handler_follow))
        .route("/:id/follows/:follow", delete(handler_unfollow))
        .route("/:id/image", get(handler_image))
        .route("/:id/image", post(handler_post_image))
        .route("/:id/image/search", get(handler_image_search))
        .route("/:id/image/fetch", post(handler_image_fetch))
        .route("/:id/image/refresh", get(handler_image_refresh))
        .route("/:id/rating", get(handler_rating_get))
        .route("/:id/rating", patch(handler_rating_set))
        .route("/:id/faces", get(handler_get_person_faces))
        .route("/faces/:face_id", delete(handler_delete_face))
        .route("/faces/:face_id/image", get(handler_get_face_image))
        .with_state(mc)
}

async fn handler_list(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<PeopleQuery>,
) -> Result<Json<Value>> {
    let libraries = mc.get_people(&library_id, query, &user).await?;
    let body = Json(json!(libraries));
    Ok(body)
}

async fn handler_get(
    Path((library_id, tag_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let library = mc.get_person(&library_id, tag_id, &user).await?;
    let body = Json(json!(library));
    Ok(body)
}

async fn handler_refresh(
    Path((library_id, person_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    Ok(Json(json!(
        mc.refresh_person(&library_id, &person_id, &user).await?
    )))
}

async fn handler_patch(
    Path((library_id, tag_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(update): Json<PersonForUpdate>,
) -> Result<Json<Value>> {
    let new_credential = mc.update_person(&library_id, tag_id, update, &user).await?;
    Ok(Json(json!(new_credential)))
}

async fn handler_delete(
    Path((library_id, tag_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let library = mc.remove_person(&library_id, &tag_id, &user).await?;
    let body = Json(json!(library));
    Ok(body)
}

#[debug_handler]
async fn handler_image(
    Path((library_id, tag_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<ImageRequestOptions>,
    cache: ImageCache,
) -> Result<Response> {
    let version = cache
        .version_of(&mc, &library_id, VersionedImage::Person(&tag_id), &user)
        .await;
    let reader_response = mc
        .person_image(&library_id, &tag_id, query.kind, query.size, &user)
        .await?;
    cache.respond(reader_response, version).await
}

async fn handler_post_image(
    Path((library_id, person_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    mut multipart: Multipart,
) -> Result<Json<Value>> {
    while let Some(field) = multipart.next_field().await.unwrap() {
        let reader = StreamReader::new(field.map_err(|multipart_error| {
            std::io::Error::new(std::io::ErrorKind::Other, multipart_error)
        }));

        mc.update_person_image(&library_id, &person_id, &None, reader, &user)
            .await?;
    }

    Ok(Json(json!({"data": "ok"})))
}

async fn handler_post(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(tag): Json<PersonForAdd>,
) -> Result<Json<Value>> {
    let credential = mc.add_pesron(&library_id, tag, &user).await?;
    let body = Json(json!(credential));
    Ok(body)
}

async fn handler_search_people(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<SearchQuery<RsLookupMovie>>,
) -> Result<Json<Value>> {
    let sources = query.sources();
    let groups = mc
        .search_person(&library_id, query.lookup, sources, &user)
        .await?;
    let body: Vec<SearchResultGroup> = groups
        .into_iter()
        .map(|(source_id, source_name, data)| SearchResultGroup {
            source_id,
            source_name,
            data,
        })
        .collect();
    Ok(Json(json!(body)))
}

async fn handler_search_people_stream(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<SearchQuery<RsLookupMovie>>,
) -> Result<Sse<impl Stream<Item = std::result::Result<Event, Infallible>>>> {
    let sources = query.sources();
    let mut rx = mc
        .search_person_stream(&library_id, query.lookup, sources, &user)
        .await?;

    let stream = async_stream::stream! {
        while let Some((source_id, source_name, batch)) = rx.recv().await {
            if let Ok(data) = serde_json::to_string(&SearchResultGroup {
                source_id,
                source_name,
                data: batch,
            }) {
                yield Ok(Event::default().event("results").data(data));
            }
        }
    };

    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(30))
            .text("ping"),
    ))
}

async fn handler_image_search(
    Path((library_id, person_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(_query): Query<ImageRequestOptions>,
) -> Result<Json<Value>> {
    let person = mc
        .get_person(&library_id, person_id.clone(), &user)
        .await?
        .ok_or(SourcesError::UnableToFindPerson(
            library_id.clone(),
            person_id,
            "handler_image_search".to_string(),
        ))?;
    let ids: RsIds = person.into();
    let lookup_query = RsLookupPerson {
        name: Some(String::new()),
        ids: Some(ids),
        socials: None,
        page_key: None,
    };
    let result = mc
        .get_person_images(lookup_query, Some(library_id), &user)
        .await?;
    Ok(Json(json!(result)))
}

async fn handler_image_fetch(
    Path((library_id, person_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(external_image): Json<ExternalImage>,
) -> Result<Json<Value>> {
    let request = external_image.url;
    let kind = external_image
        .kind
        .ok_or(RsError::Error("Missing image type".to_string()))?;

    let reader = mc.request_to_reader(&library_id, request, &user).await?;

    mc.update_person_image(&library_id, &person_id, &Some(kind), reader.stream, &user)
        .await?;

    Ok(Json(json!({"data": "ok"})))
}

async fn handler_image_refresh(
    Path((library_id, person_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<ImageRequestOptions>,
) -> Result<Json<Value>> {
    let kind = query.kind;
    mc.refresh_person_image(&library_id, &person_id, &kind, &user)
        .await?;
    Ok(Json(json!({"data": "ok"})))
}

async fn handler_rating_get(
    Path((library_id, person_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let rating = mc
        .get_media_rating(&library_id, ElementType::Person, person_id, &user)
        .await?;
    Ok(Json(json!(rating)))
}

async fn handler_rating_set(
    Path((library_id, person_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(body): Json<RatingUpdateBody>,
) -> Result<Json<Value>> {
    let rating = mc
        .set_media_rating(
            &library_id,
            ElementType::Person,
            person_id,
            body.rating,
            &user,
        )
        .await?;
    Ok(Json(json!(rating)))
}

// FACE RECOGNITION

#[derive(Deserialize)]
struct DetectFacesRequest {
    media_ids: Vec<String>,
}

async fn handler_detect_faces_in_media(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(payload): Json<DetectFacesRequest>,
) -> Result<Json<Value>> {
    let mut results = Vec::new();
    for media_id in payload.media_ids {
        let res = mc
            .process_media_faces(&library_id, &media_id, &user, None)
            .await?;
        results.push(json!({ "media_id": media_id, "faces": res }));
    }
    Ok(Json(json!(results)))
}

async fn handler_cluster_unassigned_faces(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let result = mc.cluster_unassigned_faces(&library_id, &user).await?;
    Ok(Json(json!(result)))
}

async fn handler_get_unassigned_faces(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<UnassignedFacesQuery>,
) -> Result<Json<Value>> {
    // Always provide a limit for API calls (default 50)
    let limit = query.limit.or(Some(50));
    let faces = mc
        .get_all_unassigned_faces(&library_id, limit, query.created_before, &user)
        .await?;
    Ok(Json(json!(faces)))
}

async fn handler_batch_detect_faces(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(payload): Json<DetectFacesRequest>,
) -> Result<Json<Value>> {
    let mut results = Vec::new();
    for media_id in payload.media_ids {
        match mc
            .process_media_faces(&library_id, &media_id, &user, None)
            .await
        {
            Ok(faces) => {
                results.push(json!({
                    "media_id": media_id,
                    "status": "success",
                    "faces": faces
                }));
            }
            Err(e) => {
                results.push(json!({
                    "media_id": media_id,
                    "status": "error",
                    "error": e.to_string()
                }));
            }
        }
    }
    Ok(Json(json!(results)))
}

async fn handler_get_person_faces(
    Path((library_id, person_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let faces = mc.get_person_faces(&library_id, &person_id, &user).await?;
    Ok(Json(json!(faces)))
}

async fn handler_delete_face(
    Path((library_id, face_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    mc.delete_face(&library_id, &face_id, &user).await?;
    Ok(Json(json!({"status": "deleted"})))
}

async fn handler_get_face_image(
    Path((library_id, face_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    cache: ImageCache,
) -> Result<Response> {
    let image_bytes = mc.get_face_image(&library_id, &face_id, &user).await?;
    let mut headers = axum::http::HeaderMap::new();
    headers.insert(
        axum::http::header::CONTENT_TYPE,
        crate::tools::image_tools::image_mime(&image_bytes)
            .unwrap_or("application/octet-stream")
            .parse()
            .map_err(|_| crate::Error::GenericRedseatError)?,
    );
    Ok(cache.respond_bytes(headers, image_bytes))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MergePeopleRequest {
    source_person_id: String,
    target_person_id: String,
}

async fn handler_merge_people(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(payload): Json<MergePeopleRequest>,
) -> Result<Json<Value>> {
    let faces_transferred = mc
        .merge_people(
            &library_id,
            &payload.source_person_id,
            &payload.target_person_id,
            &user,
        )
        .await?;
    Ok(Json(json!({
        "status": "merged",
        "faces_transferred": faces_transferred
    })))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct UnassignedFacesQuery {
    limit: Option<usize>,
    created_before: Option<i64>,
}

async fn handler_assign_face_to_person(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(payload): Json<FaceAssign>,
) -> Result<Json<Value>> {
    // First unassign any faces that are already assigned to a person
    let unassigned_count = mc
        .unassign_faces_from_person(&library_id, &payload.face_ids, &user)
        .await?;

    // Then assign all faces to the new person
    let assigned_count = mc
        .assign_unassigned_faces_to_person(
            &library_id,
            &payload.face_ids,
            &payload.person_id,
            &user,
        )
        .await?;

    Ok(Json(json!({
        "status": "assigned",
        "face_ids": payload.face_ids,
        "person_id": payload.person_id,
        "unassigned_count": unassigned_count,
        "assigned_count": assigned_count
    })))
}

async fn handler_unassign_face_from_person(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(payload): Json<FaceUnassign>,
) -> Result<Json<Value>> {
    let unassigned_count = mc
        .unassign_faces_from_person(&library_id, &payload.face_ids, &user)
        .await?;
    Ok(Json(json!({
        "status": "unassigned",
        "faceIds": payload.face_ids,
        "count": unassigned_count
    })))
}

async fn handler_start_face_recognition_task(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    use crate::tools::scheduler::{
        RsSchedulerWhen, RsTaskType, face_recognition::FaceRecognitionTask,
    };

    let task = FaceRecognitionTask {
        specific_library: Some(library_id.clone()),
    };

    mc.scheduler
        .add(RsTaskType::Face, RsSchedulerWhen::At(0), task)
        .await?;

    Ok(Json(json!({
        "status": "started",
        "message": "Face recognition task has been queued to start immediately"
    })))
}

async fn found_person(
    mc: &ModelController,
    library_id: &str,
    person_id: &str,
    user: &ConnectedUser,
    caller: &str,
) -> Result<Person> {
    Ok(mc
        .get_person(library_id, person_id.to_string(), user)
        .await?
        .ok_or(SourcesError::UnableToFindPerson(
            library_id.to_string(),
            person_id.to_string(),
            caller.to_string(),
        ))?)
}

/// What a lookup of the medias of a person asks for.
fn person_media_search(pagination: &LookupPagination) -> Result<PersonMediaSearch> {
    let (page_key, sources) = pagination.resolve()?;
    Ok(PersonMediaSearch {
        name: pagination.name(),
        page_key,
        sources,
        refresh: pagination.refresh,
    })
}

/// The plugins the person is followed on.
async fn handler_follows(
    Path((library_id, person_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let follows = mc
        .get_person_follows(&library_id, &person_id, &user)
        .await?;
    Ok(Json(json!(follows)))
}

/// The library's import queue: what follows found, waiting for the user.
async fn handler_queue(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let items = mc.get_person_queue(&library_id, &user).await?;
    Ok(Json(json!(items)))
}

/// Imports queued items, in the background: the items being imported.
async fn handler_queue_import(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(ids): Json<PersonQueueIds>,
) -> Result<Json<Value>> {
    let items = mc.import_person_queued(&library_id, ids, &user).await?;
    Ok(Json(json!(items)))
}

/// Takes items out of the import queue: the items dismissed.
async fn handler_queue_dismiss(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(ids): Json<PersonQueueIds>,
) -> Result<Json<Value>> {
    let items = mc.dismiss_person_queued(&library_id, ids, &user).await?;
    Ok(Json(json!(items)))
}

/// Follows the person on a plugin: what it finds new each day is queued or added.
async fn handler_follow(
    Path((library_id, person_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(add): Json<PersonFollowForAdd>,
) -> Result<Json<Value>> {
    let follow = mc
        .add_person_follow(&library_id, &person_id, add, &user)
        .await?;
    Ok(Json(json!(follow)))
}

async fn handler_unfollow(
    Path((library_id, person_id, follow_id)): Path<(String, String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let follow = mc
        .remove_person_follow(&library_id, &person_id, &follow_id, &user)
        .await?;
    Ok(Json(json!(follow)))
}

/// Media of the person found by lookup plugins (photos they posted, ...), kept for a
/// while: see `model::person_lookups`.
async fn handler_lookup(
    Path((library_id, person_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(pagination): Query<LookupPagination>,
) -> Result<Json<Value>> {
    let search = person_media_search(&pagination)?;
    let person = found_person(&mc, &library_id, &person_id, &user, "handler_lookup").await?;
    let mut rx = mc
        .find_person_media(&library_id, person, search, &user)
        .await?;
    let mut results = vec![];
    while let Some(mut source) = rx.recv().await {
        bind_downloads_to_person(&mut source.results, &person_id);
        results.push(source);
    }
    Ok(Json(json!(results)))
}

async fn handler_lookup_stream(
    Path((library_id, person_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(pagination): Query<LookupPagination>,
) -> Result<Sse<impl Stream<Item = std::result::Result<Event, Infallible>>>> {
    let search = person_media_search(&pagination)?;
    let person = found_person(&mc, &library_id, &person_id, &user, "handler_lookup_stream").await?;
    let mut rx = mc
        .find_person_media(&library_id, person, search, &user)
        .await?;

    let stream = async_stream::stream! {
        while let Some(mut batch) = rx.recv().await {
            bind_downloads_to_person(&mut batch.results, &person_id);
            let mut event = SseLookupSearchEvent::new(
                batch.source_id,
                batch.source_name,
                batch.results,
                batch.next_page_key,
            );
            event.checked = batch.checked;
            if let Ok(data) = serde_json::to_string(&event) {
                yield Ok(Event::default().event("results").data(data));
            }
        }
    };

    Ok(Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(30))
            .text("ping"),
    ))
}

/// Adds one found item to the library, tagged with the person.
async fn handler_lookup_add(
    Path((library_id, person_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(option): Query<UploadOption>,
    Json(request): Json<RsRequest>,
) -> Result<Json<Value>> {
    // Media can only be tagged with a person saved in the library: a person only
    // known to metadata plugins (an external id) would be silently dropped.
    let person = mc
        .get_saved_person(&library_id, &person_id, &user)
        .await?
        .ok_or(Error::Error(format!(
            "Save the person {} in the library before adding media to it",
            person_id
        )))?;
    let mut groups = vec![RsGroupDownload {
        requests: vec![request],
        group: false,
        ..Default::default()
    }];
    bind_downloads_to_person(&mut groups, &person.id);
    let group = groups.remove(0);
    if option.spawn {
        return spawn_download(mc, library_id, group, user).await;
    }
    let added = match mc.download_library_url(&library_id, group, &user).await {
        Ok(added) => added,
        // A post holding several files: the client resends the request with `selectedFile`.
        Err(crate::Error::Model(crate::model::error::Error::NeedFileSelection(request))) => {
            return Ok(Json(
                json!({ "needFileSelection": true, "request": request }),
            ));
        }
        Err(e) => return Err(e),
    };
    let added = added
        .into_iter()
        .next()
        .ok_or(Error::Error("No media added".to_string()))?;
    Ok(Json(json!(added)))
}
