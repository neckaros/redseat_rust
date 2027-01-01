use std::{io::Cursor, path::PathBuf, str::FromStr};

use super::{
    ImageRequestOptions, ImageUploadOptions, file_etag,
    image_cache::{ImageCache, VersionedImage},
    mw_range::RangeDefinition,
};
use crate::{
    Error, Result,
    domain::{
        ElementAction,
        embedding::{MediaEmbeddingProcessResult, MediaEmbeddingProcessStatus},
        library::{LibraryRole, LibraryType},
        media::{
            self, ConvertMessage, ConvertProgress, FileType, ItemWithRelations, MediaForUpdate,
            MediaGeoCell, MediaGeoQuery, MediaItemReference, MediaWithAction, MediasMessage,
            VideoMergeRequest,
        },
        tagging::{
            MediaTaggingProcessResult, MediaTaggingProcessStatus, ModelTagMove,
            ModelTagsCopyRequest, ModelTagsQuery,
        },
    },
    error::RsError,
    model::{
        self, ModelController,
        embeddings::MediaEmbeddingSearchQuery,
        image_files::MAX_IMAGE_BYTES,
        medias::{MediaFileQuery, MediaQuery},
        series::{SerieForUpdate, SerieQuery},
        users::ConnectedUser,
    },
    plugins::sources::{SourceRead, error::SourcesError},
    tools::log::{LogServiceType, log_error, log_info},
};
use axum::{
    Json, Router,
    body::Body,
    debug_handler,
    extract::{Multipart, Path, State, multipart::Field},
    http::HeaderMap,
    response::{IntoResponse, Response},
    routing::{delete, get, patch, post, put},
};
use axum_extra::extract::Query;
use futures::TryStreamExt;
use hyper::{StatusCode, header::ACCEPT_RANGES};
use rs_plugin_common_interfaces::{
    domain::{media::MediaFileReplacement, request_processing::MediaReadiness},
    request::{RsGroupDownload, RsRequest},
    video::{RsVideoTranscodeStatus, VideoConvertRequest},
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio_util::io::{ReaderStream, StreamReader};

pub fn routes(mc: ModelController) -> Router {
    Router::new()
        .route("/", get(handler_list))
        .route("/count", get(handler_count))
        .route("/geo", get(handler_geo))
        .route("/", delete(handler_multi_delete))
        .route("/", post(handler_post))
        .route("/", patch(handler_multi_patch))
        .route("/exist", get(handler_exist))
        .route("/download", post(handler_download))
        .route("/merge", post(handler_merge))
        .route("/request", post(handler_add_request))
        .route("/embeddings/status", get(handler_embeddings_status))
        .route("/embeddings/search", get(handler_embeddings_search))
        .route("/embeddings/process", post(handler_embeddings_process))
        .route("/embeddings/pause", post(handler_embeddings_pause))
        .route("/embeddings/resume", post(handler_embeddings_resume))
        .route("/tagging/status", get(handler_tagging_status))
        .route("/tagging/process", post(handler_tagging_process))
        .route(
            "/tagging/models/:plugin_id/start",
            delete(handler_tagging_clear_start),
        )
        .route(
            "/tagging/models/:plugin_id/retag",
            post(handler_tagging_retag),
        )
        .route(
            "/tagging/models/:plugin_id/tags",
            delete(handler_tagging_remove_tags).get(handler_model_tags),
        )
        .route(
            "/tagging/models/:plugin_id/tags/copy",
            post(handler_model_tags_copy),
        )
        .route(
            "/tagging/models/:plugin_id/tags/:model_tag_id",
            put(handler_model_tag_move),
        )
        .route("/transfert/:destination", post(handler_transfert))
        .route("/:id/split", get(handler_split))
        .route("/:id/metadata", get(handler_get))
        .route("/:id/readiness", get(handler_readiness))
        .route("/:id/metadata/refresh", get(handler_refresh))
        .route("/:id/sharetoken", get(handler_sharetoken))
        .route("/:id/predict", get(handler_predict))
        .route("/:id/similar", get(handler_similar))
        .route("/convert/:convert_id", delete(handler_cancel_convert))
        .route("/:id/convert", post(handler_convert))
        .route(
            "/:id/convert/plugin/:plugin_id",
            post(handler_convert_plugin),
        )
        .route("/:id/hls", post(handler_media_hls_start))
        .route("/:id/hls", delete(handler_media_hls_stop))
        .route("/:id/hls/playlist.m3u8", get(handler_media_hls_playlist))
        .route("/:id/hls/:segment", get(handler_media_hls_segment))
        .route("/:id", get(handler_get_file))
        .route("/:id/backup/last", get(handler_get_last_backup))
        .route("/:id/backup/:backupid", get(handler_get_backup))
        .route("/:id/backup/metadatas", get(handler_get_backup_medata))
        .route("/:id", patch(handler_patch))
        .route("/:id/progress", patch(handler_patch_progress))
        .route("/:id/rating", patch(handler_patch_rating))
        .route("/:id", delete(handler_delete))
        .route("/:id/file", put(handler_put_file))
        .route("/:id/image", get(handler_image))
        .route("/:id/image", post(handler_post_image))
        .route("/:id/faces", get(handler_get_media_faces))
        .route("/:id/faces", post(handler_process_media_faces))
        .with_state(mc.clone())
        .nest("/:id/", super::episodes::routes(mc))
}

async fn handler_list(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<MediaQuery>,
) -> Result<Json<Value>> {
    if let Some(filter) = &query.filter {
        let old_query = serde_json::from_str::<MediaQuery>(filter)?;
        //old_query.page_key = query.page_key;
        let libraries = mc.get_medias(&library_id, old_query, &user).await?;
        let body = Json(json!(libraries));
        Ok(body)
    } else {
        let libraries = mc.get_medias(&library_id, query, &user).await?;
        let body = Json(json!(libraries));
        Ok(body)
    }
}

async fn handler_count(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<MediaQuery>,
) -> Result<Json<Value>> {
    if let Some(filter) = &query.filter {
        let old_query = serde_json::from_str::<MediaQuery>(filter)?;
        //old_query.page_key = query.page_key;
        let count = mc.count_medias(&library_id, old_query, &user).await?;
        let body = Json(json!({"count": count}));
        Ok(body)
    } else {
        let count = mc.count_medias(&library_id, query, &user).await?;
        let body = Json(json!({"count": count}));
        Ok(body)
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct ExistQuery {
    pub hash: String,
}

async fn handler_exist(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<ExistQuery>,
) -> Result<Json<Value>> {
    let media = mc
        .get_media_by_hash(&library_id, query.hash, true, &user)
        .await?;

    let body = Json(json!({"exist": media.is_some(), "media": media}));
    Ok(body)
}

/// The medias of a library with a position, grouped into the cells of a map grid
/// (`MediaGeoQuery::cell`, in degrees). The query also takes the filters of the media
/// list, as fields or as one JSON `filter`, `gpsSquare` for the area shown.
async fn handler_geo(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<MediaQuery>,
    Query(geo): Query<MediaGeoQuery>,
) -> Result<Json<Vec<MediaGeoCell>>> {
    let query = match &query.filter {
        Some(filter) => serde_json::from_str::<MediaQuery>(filter)?,
        None => query,
    };
    let cells = mc
        .get_medias_geo(&library_id, query, geo.cell, &user)
        .await?;
    Ok(Json(cells))
}

#[derive(Debug, Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct MediasTransfertRequest {
    ids: Vec<String>,
    #[serde(default)]
    delete_original: bool,
}

async fn handler_transfert(
    Path((library_id, destination)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(query): Json<MediasTransfertRequest>,
) -> Result<Json<Value>> {
    user.check_library_role(&library_id, LibraryRole::Read)?;
    user.check_library_role(&destination, LibraryRole::Write)?;
    if library_id == destination {
        return Err(Error::InvalidParams(
            "The medias are in this library already".to_owned(),
        ));
    }
    // The server can't encrypt again what its clients encrypted, nor for them.
    mc.cache_check_library_notcrypt(&library_id).await?;
    mc.cache_check_library_notcrypt(&destination).await?;
    let mut new_medias = vec![];
    for id in query.ids {
        let existing = mc.get_media(&library_id, id.clone(), &user).await?.ok_or(
            SourcesError::UnableToFindMedia(
                library_id.to_string(),
                id.to_string(),
                "handler_transfert".to_string(),
            ),
        )?;
        let reader = mc
            .library_file(
                &library_id,
                &id,
                None,
                // As it is: the destination encrypts it with its own password.
                MediaFileQuery::default(),
                &user,
            )
            .await?
            .into_reader(
                Some(&library_id),
                None,
                None,
                Some((mc.clone(), &user)),
                None,
            )
            .await?;
        let media = mc
            .upload_library_file(
                &destination,
                &existing.item.name,
                Some(existing.item.clone().into()),
                reader.stream,
                &user,
            )
            .await?;
        new_medias.push(media)
    }
    let body = Json(json!(new_medias));
    Ok(body)
}

#[derive(Debug, Serialize, Deserialize)]
struct SplitQuery {
    pub from: u32,
    pub to: u32,
}
async fn handler_split(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<SplitQuery>,
) -> Result<Json<Value>> {
    let media = mc
        .split_media(&library_id, media_id, query.from, query.to, &user)
        .await?;
    let body = Json(json!(media));
    Ok(body)
}

/// Query of `GET /:id/metadata`.
#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct MediaGetQuery {
    /// Adds the media's search vector, when it has one (`Media::embedding`).
    #[serde(default)]
    embedding: bool,
}

async fn handler_get(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<MediaGetQuery>,
) -> Result<Json<Value>> {
    let mut library = mc.get_media(&library_id, media_id.clone(), &user).await?;
    if query.embedding {
        if let Some(media) = library.as_mut() {
            mc.add_media_embeddings(&library_id, std::slice::from_mut(media))
                .await?;
        }
    }
    if let Some(ref mut media) = library {
        let faces = mc.get_media_faces(&library_id, &media_id, &user).await?;
        media.item.faces = Some(faces);
        let backups = mc
            .get_library_media_backup_files(&library_id, &media_id, &user)
            .await?;
        media.item.backups = Some(backups);
    }
    let body = Json(json!(library));
    Ok(body)
}

async fn handler_refresh(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    mc.update_file_infos(&library_id, &media_id, &user, true)
        .await?;
    mc.process_media(&library_id, &media_id, false, true, &user)
        .await?;
    let media = mc.get_media(&library_id, media_id, &user).await?;
    let body = Json(json!(media));
    Ok(body)
}

async fn handler_sharetoken(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<String> {
    let sharetoken = mc
        .get_file_share_token(&library_id, &media_id, 6 * 60 * 60, &user)
        .await?;
    Ok(sharetoken)
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
struct PredictOption {
    #[serde(default)]
    pub tag: bool,
}

/// `spawn`: answer at once (`{"downloading": true}`), the download reported by its
/// events, instead of answering what it added once done. Either way the download runs
/// on its own: a caller that stops waiting doesn't stop it.
#[derive(Debug, Serialize, Deserialize, Clone, Default)]
pub(crate) struct UploadOption {
    #[serde(default)]
    pub spawn: bool,
}

/// Starts a download without waiting for it: the answer of a `spawn` request,
/// `{"downloading": true, "medias": [...]}`, the ids of the medias it will add (an
/// album one), given up front: the `upload_progress` events of the download name them.
pub(crate) async fn spawn_download(
    mc: ModelController,
    library_id: String,
    mut download: RsGroupDownload,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    user.check_library_role(&library_id, crate::domain::library::LibraryRole::Write)?;
    let medias = mc.give_media_ids(&library_id, &mut download).await;
    tokio::spawn(async move {
        if let Err(error) = mc.download_given(&library_id, download, &user).await {
            log_error(
                LogServiceType::Source,
                format!("Unable to download media request: {:#}", error),
            );
        }
    });
    Ok(Json(json!({"downloading": true, "medias": medias})))
}

async fn handler_predict(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<PredictOption>,
) -> Result<Json<Value>> {
    let prediction = mc
        .prediction(&library_id, &media_id, query.tag, &user, true)
        .await?;
    let body = Json(json!(prediction));
    //println!("BODY {:?}", body);
    Ok(body)
}

async fn handler_embeddings_status(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let status = mc.get_media_embeddings_status(&library_id, &user).await?;
    Ok(Json(json!(status)))
}

async fn handler_embeddings_search(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<MediaEmbeddingSearchQuery>,
) -> Result<Json<Value>> {
    let results = mc.search_medias_by_text(&library_id, query, &user).await?;
    Ok(Json(json!(results)))
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct EmbeddingsProcessQuery {
    /// Also try again the medias that were given up on.
    #[serde(default)]
    pub retry_failed: bool,
}

async fn handler_embeddings_process(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<EmbeddingsProcessQuery>,
) -> Result<Json<Value>> {
    let started = mc
        .start_media_embedding_task(&library_id, query.retry_failed, &user)
        .await?;
    Ok(Json(json!(if started {
        MediaEmbeddingProcessResult {
            status: MediaEmbeddingProcessStatus::Started,
            message: "Media embedding task has been queued to start immediately".into(),
        }
    } else {
        MediaEmbeddingProcessResult {
            status: MediaEmbeddingProcessStatus::AlreadyRunning,
            message: "A media embedding pass is already running, this library is handled by it or by the next one".into(),
        }
    })))
}

async fn handler_tagging_status(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let status = mc.get_media_tagging_status(&library_id, &user).await?;
    Ok(Json(json!(status)))
}

async fn handler_tagging_process(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<EmbeddingsProcessQuery>,
) -> Result<Json<Value>> {
    let started = mc
        .start_media_tagging_task(&library_id, query.retry_failed, &user)
        .await?;
    Ok(Json(json!(if started {
        MediaTaggingProcessResult {
            status: MediaTaggingProcessStatus::Started,
            message: "Media tagging task has been queued to start immediately".into(),
        }
    } else {
        MediaTaggingProcessResult {
            status: MediaTaggingProcessStatus::AlreadyRunning,
            message: "A media tagging pass is already running, this library is handled by it or by the next one".into(),
        }
    })))
}

async fn handler_tagging_clear_start(
    Path((library_id, plugin_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let status = mc
        .clear_tagging_start(&library_id, &plugin_id, &user)
        .await?;
    Ok(Json(json!(status)))
}

#[derive(Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct TaggingRetagQuery {
    /// Every media the model tagged, not only those of an older version.
    #[serde(default)]
    pub all: bool,
}

async fn handler_tagging_retag(
    Path((library_id, plugin_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<TaggingRetagQuery>,
) -> Result<Json<Value>> {
    let status = mc
        .retag_media_tagging(&library_id, &plugin_id, query.all, &user)
        .await?;
    Ok(Json(json!(status)))
}

async fn handler_tagging_remove_tags(
    Path((library_id, plugin_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let status = mc
        .remove_tagging_model_tags(&library_id, &plugin_id, &user)
        .await?;
    Ok(Json(json!(status)))
}

async fn handler_model_tags(
    Path((library_id, plugin_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<ModelTagsQuery>,
) -> Result<Json<Value>> {
    let page = mc
        .get_model_tags(&library_id, &plugin_id, query, &user)
        .await?;
    Ok(Json(json!(page)))
}

async fn handler_model_tag_move(
    Path((library_id, plugin_id, model_tag_id)): Path<(String, String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(body): Json<ModelTagMove>,
) -> Result<Json<Value>> {
    let row = mc
        .move_model_tag(&library_id, &plugin_id, &model_tag_id, &body.tag, &user)
        .await?;
    Ok(Json(json!(row)))
}

async fn handler_model_tags_copy(
    Path((library_id, plugin_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(body): Json<ModelTagsCopyRequest>,
) -> Result<Json<Value>> {
    let result = mc
        .copy_model_tags(&library_id, &plugin_id, body, &user)
        .await?;
    Ok(Json(json!(result)))
}

async fn handler_embeddings_pause(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let status = mc
        .set_media_embeddings_paused(&library_id, true, &user)
        .await?;
    Ok(Json(json!(status)))
}

async fn handler_embeddings_resume(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let status = mc
        .set_media_embeddings_paused(&library_id, false, &user)
        .await?;
    Ok(Json(json!(status)))
}

async fn handler_similar(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<MediaEmbeddingSearchQuery>,
) -> Result<Json<Value>> {
    let results = mc
        .search_similar_medias(&library_id, &media_id, query, &user)
        .await?;
    Ok(Json(json!(results)))
}

async fn handler_convert(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(query): Json<VideoConvertRequest>,
) -> Result<Json<Value>> {
    mc.convert(&library_id, &media_id, query.clone(), None, &user)
        .await?;

    Ok(Json(json!(query)))
}
async fn handler_cancel_convert(
    Path((library_id, convert_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    mc.cancel_convert(&library_id, &convert_id, &user).await?;
    Ok(Json(json!({"canceled": true})))
}

async fn handler_convert_plugin(
    Path((library_id, media_id, plugin_id)): Path<(String, String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(query): Json<VideoConvertRequest>,
) -> Result<Json<Value>> {
    mc.convert(
        &library_id,
        &media_id,
        query.clone(),
        Some(plugin_id),
        &user,
    )
    .await?;

    Ok(Json(json!(query)))
}

async fn handler_merge(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(request): Json<VideoMergeRequest>,
) -> Result<Json<Value>> {
    if request.items.len() < 2 {
        return Err(Error::Error("Merge requires at least 2 items".to_string()));
    }
    user.check_library_role(&library_id, LibraryRole::Write)?;
    mc.cache_check_library_notcrypt(&library_id).await?;

    let response_id = request.id.clone();
    let request_id = request.id.clone();
    let library_id_clone = library_id.clone();
    let mc_clone = mc.clone();
    let user_clone = user.clone();

    tokio::spawn(async move {
        if let Err(e) = mc_clone
            .merge_videos(&library_id_clone, request, &user_clone)
            .await
        {
            log_error(
                crate::tools::log::LogServiceType::Other,
                format!("Merge failed: {:?}", e),
            );
            mc_clone.send_convert_progress(ConvertMessage {
                library: library_id_clone,
                progress: ConvertProgress {
                    measuring: false,
                    gain: None,
                    id: request_id,
                    filename: String::new(),
                    converted_id: None,
                    done: true,
                    percent: 0.0,
                    status: RsVideoTranscodeStatus::Failed,
                    remaining_secondes: None,
                    request: None,
                },
            });
        }
    });

    Ok(Json(json!({"id": response_id})))
}

async fn handler_get_file(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    range: Option<RangeDefinition>,
    headers: HeaderMap,
    Query(query): Query<MediaFileQuery>,
) -> Result<Response> {
    // Being prepared: a 409 with the progress, before any file work (an archive's page
    // reads the archive), starting nothing (as any other not ready).
    user.check_file_role(
        &library_id,
        &media_id,
        crate::domain::library::LibraryRole::Read,
    )?;
    if let Some(processing) = mc.media_preparing(&library_id, &media_id).await? {
        return Err(
            crate::model::error::Error::NotReady(MediaReadiness::Preparing { processing }).into(),
        );
    }
    let version = mc
        .media_file_version(&library_id, &media_id, &query)
        .await?;
    file_etag::respond(version.as_deref(), &headers, range, async |range| {
        let reader = mc
            .library_file(&library_id, &media_id, range.clone(), query.clone(), &user)
            .await?;
        reader
            .into_response(&library_id, range, None, Some((mc.clone(), &user)))
            .await
    })
    .await
}

/// Whether a media can be read now: the app asks before playing a virtual media.
async fn handler_readiness(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let readiness = mc.media_readiness(&library_id, &media_id, &user).await?;
    Ok(Json(json!(readiness)))
}

async fn handler_get_last_backup(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Response<Body>> {
    let reader = mc
        .get_backup_media(&library_id, &media_id, None, &user)
        .await?;
    let response = reader
        .into_response(&library_id, None, None, Some((mc.clone(), &user)))
        .await?;
    Ok(response)
}

async fn handler_get_backup(
    Path((library_id, media_id, backup_file_id)): Path<(String, String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Response<Body>> {
    let reader = mc
        .get_backup_media(&library_id, &media_id, Some(&backup_file_id), &user)
        .await?;
    let response = reader
        .into_response(&library_id, None, None, Some((mc.clone(), &user)))
        .await?;
    Ok(response)
}

async fn handler_get_backup_medata(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let reader = mc
        .get_library_media_backup_files(&library_id, &media_id, &user)
        .await?;
    Ok(Json(json!(reader)))
}

async fn handler_patch(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(update): Json<MediaForUpdate>,
) -> Result<Json<Value>> {
    mc.check_own_upload(&library_id, &media_id, &user).await?;
    let new_credential = mc
        .update_media(&library_id, media_id, update, true, &user)
        .await?;
    Ok(Json(json!(new_credential)))
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
struct MediaProgressUpdateQuery {
    #[serde(default)]
    pub progress: u64,
}

async fn handler_patch_progress(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    body: Json<MediaProgressUpdateQuery>,
) -> Result<Json<Value>> {
    let new_credential = mc
        .set_media_progress(&library_id, media_id, body.progress, &user)
        .await?;
    Ok(Json(json!(new_credential)))
}

async fn handler_patch_rating(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(update): Json<MediaForUpdate>,
) -> Result<Json<Value>> {
    mc.check_own_upload(&library_id, &media_id, &user).await?;
    let new_credential = mc
        .update_media(&library_id, media_id, update, true, &user)
        .await?;
    Ok(Json(json!(new_credential)))
}

async fn handler_delete(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let library = mc.remove_media(&library_id, &media_id, &user).await?;
    let body = Json(json!(library));
    Ok(body)
}

async fn handler_post(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    mut multipart: Multipart,
) -> Result<Json<Value>> {
    user.check_library_role(&library_id, LibraryRole::Write)?;
    if mc.library_keyring(&library_id).await?.is_some() {
        let mut parts = EncryptedParts::new();
        let file = loop {
            if let Some(file) = parts.read(multipart.next_field().await?).await? {
                break file;
            }
        };
        let (info, thumb) = parts.info()?;
        let size = part_size(&file);
        let media = mc
            .add_encrypted_media(&library_id, info, thumb, part_reader(file), size, &user)
            .await?;
        return Ok(Json(json!(media)));
    }
    let mut info: MediaForUpdate = MediaForUpdate::default();
    while let Some(field) = multipart.next_field().await.unwrap() {
        let name = field.name().unwrap().to_string();
        if name == "info" {
            let text = &field.text().await?;
            info = serde_json::from_str(&text)?;
        } else if name == "file" {
            let filename = field.file_name().unwrap().to_string();
            let mime = if info.mimetype.is_none() {
                field.content_type().map(|c| c.to_owned())
            } else {
                info.mimetype
            };
            let size = part_size(&field);

            info.name = info.name.or(Some(filename.clone()));
            info.mimetype = mime;
            info.size = size;

            let media = mc
                .upload_library_file(
                    &library_id,
                    &filename,
                    Some(info),
                    part_reader(field),
                    &user,
                )
                .await?;
            return Ok(Json(json!(media)));
        }
    }
    Err(Error::Error("No media provided".to_owned()))
}

/// The size a part of a form says it has.
fn part_size(part: &Field<'_>) -> Option<u64> {
    part.headers()
        .get("Content-Length")
        .and_then(|len| len.to_str().ok())
        .and_then(|len| len.parse().ok())
}

fn part_reader(part: Field<'_>) -> impl AsyncRead + Send + Unpin + '_ {
    StreamReader::new(part.map_err(std::io::Error::other))
}

/// A part of a form kept in memory, of `max` bytes at most.
async fn read_part(part: Field<'_>, max: u64) -> Result<Vec<u8>> {
    let mut data = Vec::new();
    part_reader(part)
        .take(max + 1)
        .read_to_end(&mut data)
        .await?;
    if data.len() as u64 > max {
        return Err(Error::InvalidParams(format!(
            "A part of more than {max} bytes"
        )));
    }
    Ok(data)
}

/// The largest `info`: the longest record, and the rest.
const MAX_INFO_BYTES: u64 = 2 * 1024 * 1024;

/// A file sent to a library with a keyring: its JSON (`info`), its thumbnail (`thumb`) if it
/// has one, then the file (`file`), left to read.
struct EncryptedParts<T> {
    info: Option<T>,
    thumb: Option<Vec<u8>>,
}

impl<T: DeserializeOwned> EncryptedParts<T> {
    fn new() -> Self {
        Self {
            info: None,
            thumb: None,
        }
    }

    /// Keeps the next part of the form, or gives it back when it is the file.
    async fn read<'a>(&mut self, part: Option<Field<'a>>) -> Result<Option<Field<'a>>> {
        let part = part.ok_or_else(|| Error::InvalidParams("No file provided".to_owned()))?;
        match part.name() {
            Some("info") => {
                self.info = Some(serde_json::from_slice(
                    &read_part(part, MAX_INFO_BYTES).await?,
                )?)
            }
            Some("thumb") => self.thumb = Some(read_part(part, MAX_IMAGE_BYTES).await?),
            Some("file") => return Ok(Some(part)),
            _ => {}
        }
        Ok(None)
    }

    fn info(self) -> Result<(T, Option<Vec<u8>>)> {
        let info =
            (self.info).ok_or_else(|| Error::InvalidParams("No info provided".to_owned()))?;
        Ok((info, self.thumb))
    }
}

/// Replaces the file of a media and all that is known about it, in a library with a keyring
/// ([`MediaFileReplacement`]).
async fn handler_put_file(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    mut multipart: Multipart,
) -> Result<Json<Value>> {
    user.check_file_replacement(&library_id)?;
    let mut parts = EncryptedParts::new();
    let file = loop {
        if let Some(file) = parts.read(multipart.next_field().await?).await? {
            break file;
        }
    };
    let (info, thumb): (MediaFileReplacement, _) = parts.info()?;
    let size = part_size(&file);
    let media = mc
        .replace_media_file(
            &library_id,
            &media_id,
            info,
            thumb,
            part_reader(file),
            size,
            &user,
        )
        .await?;
    Ok(Json(json!(media)))
}

#[derive(Debug, Serialize, Deserialize, Clone)]
struct MediasRemoveRequest {
    ids: Vec<String>,
}

async fn handler_multi_delete(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    requesting_user: ConnectedUser,
    Json(updates): Json<MediasRemoveRequest>,
) -> Result<Json<Value>> {
    let mut removed = vec![];
    for id in updates.ids {
        let removed_media = mc.remove_media(&library_id, &id, &requesting_user).await;
        if let Err(RsError::Model(model::error::Error::MediaNotFound(media_id))) = removed_media {
            log_info(
                crate::tools::log::LogServiceType::Other,
                format!("Media id {} not delete (not found)", media_id),
            );
        } else if let Err(error) = removed_media {
            // Refused (rights, storage): told, not taken for a deletion. Those removed
            // before were told by `remove_media`.
            return Err(error);
        } else if let Ok(media) = removed_media {
            removed.push(media);
        }
    }
    mc.send_media(MediasMessage {
        library: library_id.to_string(),
        medias: removed
            .iter()
            .map(|m| MediaWithAction {
                media: ItemWithRelations {
                    item: m.clone(),
                    relations: None,
                },
                action: ElementAction::Deleted,
            })
            .collect(),
    });
    Ok(Json(json!(removed)))
}
#[derive(Debug, Serialize, Deserialize, Clone)]
struct MediasUpdateRequest {
    ids: Vec<String>,
    update: MediaForUpdate,
}

async fn handler_multi_patch(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    requesting_user: ConnectedUser,
    Json(updates): Json<MediasUpdateRequest>,
) -> Result<Json<Value>> {
    // A missing media is skipped, as by the delete of several medias: the answer lists
    // those updated.
    let mut updated = vec![];
    for id in updates.ids {
        let result = mc
            .update_media(
                &library_id,
                id,
                updates.update.clone(),
                true,
                &requesting_user,
            )
            .await;
        match result {
            Ok(media) => updated.push(media),
            Err(RsError::Model(model::error::Error::MediaNotFound(media_id))) => log_info(
                crate::tools::log::LogServiceType::Other,
                format!("Media id {} not updated (not found)", media_id),
            ),
            Err(error) => return Err(error),
        }
    }
    mc.send_media(MediasMessage {
        library: library_id.to_string(),
        medias: updated
            .iter()
            .map(|m| MediaWithAction {
                media: ItemWithRelations {
                    item: m.clone(),
                    relations: None,
                },
                action: ElementAction::Updated,
            })
            .collect(),
    });

    Ok(Json(json!(updated)))
}

async fn handler_download(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<UploadOption>,
    Json(download): Json<RsGroupDownload>,
) -> Result<Json<Value>> {
    if query.spawn {
        spawn_download(mc, library_id, download, user).await
    } else {
        match mc.download_library_url(&library_id, download, &user).await {
            Ok(body) => Ok(Json(json!(body))),
            Err(crate::Error::Model(crate::model::error::Error::NeedFileSelection(request))) => {
                Ok(Json(json!({
                    "needFileSelection": true,
                    "request": request
                })))
            }
            Err(e) => Err(e),
        }
    }
}

async fn handler_add_request(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(request): Json<RsRequest>,
) -> Result<Json<Value>> {
    let group_thumbnail = request.thumbnail.as_deref().cloned();
    let group_filename = request.filename.clone();
    let group_mime = request.mime.clone();

    let group = RsGroupDownload {
        requests: vec![request],
        group: false,
        group_thumbnail,
        group_filename,
        group_mime,
        ..Default::default()
    };
    let added = mc.download_library_url(&library_id, group, &user).await?;
    let added = added
        .into_iter()
        .next()
        .ok_or(Error::Error("No media added".to_string()))?;

    Ok(Json(json!(added)))
}

async fn handler_image(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<ImageRequestOptions>,
    cache: ImageCache,
) -> Result<Response> {
    let version = cache
        .version_of(&mc, &library_id, VersionedImage::Media(&media_id), &user)
        .await;
    let reader_response = mc
        .media_image(&library_id, &media_id, query.size, &user)
        .await?;
    cache.respond(reader_response, version).await
}

#[debug_handler]
async fn handler_post_image(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    mut multipart: Multipart,
) -> Result<Json<Value>> {
    mc.check_own_upload(&library_id, &media_id, &user).await?;
    let mut thumbnail_updated = false;
    while let Some(field) = multipart.next_field().await.unwrap() {
        let mut reader = StreamReader::new(field.map_err(|multipart_error| {
            std::io::Error::new(std::io::ErrorKind::Other, multipart_error)
        }));

        // Read all bytes from the field into a buffer
        let mut data = Vec::new();
        tokio::io::copy(&mut reader, &mut data).await?;
        let reader = Box::pin(Cursor::new(data));
        mc.update_media_image(&library_id, &media_id, Box::pin(reader), &user)
            .await?;
        thumbnail_updated = true;
    }

    if thumbnail_updated {
        let media = mc
            .get_media(&library_id, media_id.clone(), &user)
            .await?
            .ok_or(model::error::Error::MediaNotFound(media_id.clone()))?;
        // A video's faces and tags are read again from it: not in a library its clients
        // encrypt, which the server cannot read.
        if media.item.kind != FileType::Video || mc.cache_get_library_crypt(&library_id).await {
            return Ok(Json(json!({"data": "ok"})));
        }

        let library = mc
            .get_library(&library_id, &user)
            .await?
            .ok_or(model::error::Error::LibraryNotFound(library_id.clone()))?;
        let predict = library.kind == LibraryType::Photos;
        tokio::spawn(async move {
            if let Err(e) = mc
                .reprocess_video_after_thumbnail_change(&library_id, &media_id, predict, &user)
                .await
            {
                log_error(
                    LogServiceType::Other,
                    format!(
                        "Failed to reprocess video {} after its thumbnail changed: {}",
                        media_id, e
                    ),
                );
            }
        });
    }

    Ok(Json(json!({"data": "ok"})))
}

async fn handler_get_media_faces(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let faces = mc.get_media_faces(&library_id, &media_id, &user).await?;
    Ok(Json(json!(faces)))
}

async fn handler_process_media_faces(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    // Get all existing faces for this media (both recognized and unrecognized)
    let existing_faces = mc.get_media_faces(&library_id, &media_id, &user).await?;

    // Delete each existing face (best effort - continue even if some fail)
    for face in &existing_faces {
        if let Err(e) = mc.delete_face(&library_id, &face.id, &user).await {
            log_error(
                crate::tools::log::LogServiceType::Other,
                format!(
                    "Failed to delete face {} for media {}: {}",
                    face.id, media_id, e
                ),
            );
        }
    }

    // Start new face recognition process
    let detected_faces = mc
        .process_media_faces(&library_id, &media_id, &user, None)
        .await?;

    Ok(Json(json!(detected_faces)))
}

// -- Media HLS handlers --

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct MediaHlsStartRequest {
    convert: Option<VideoConvertRequest>,
}

#[derive(Debug, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
struct MediaHlsQuery {
    /// Session key returned by the start endpoint, used to look up the right session
    /// when multiple transcode variants exist for the same media
    session: Option<String>,
}

/// Look up a media HLS session by exact key or by library:media prefix.
/// Touches the session to reset inactivity timeout.
fn find_media_hls_session<'a>(
    sessions: &'a std::collections::HashMap<
        String,
        crate::tools::media_hls_session::MediaHlsSession,
    >,
    query_key: &Option<String>,
    library_id: &str,
    media_id: &str,
) -> Option<&'a crate::tools::media_hls_session::MediaHlsSession> {
    let session = if let Some(session_key) = query_key {
        sessions.get(session_key)
    } else {
        let prefix = format!("{}:{}:", library_id, media_id);
        sessions.values().find(|s| s.key.starts_with(&prefix))
    };
    if let Some(s) = session {
        s.touch();
    }
    session
}

async fn handler_media_hls_start(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(body): Json<MediaHlsStartRequest>,
) -> Result<Json<Value>> {
    let key = mc
        .get_or_create_media_hls_session(&library_id, &media_id, body.convert, &user)
        .await?;

    Ok(Json(json!({
        "key": key,
        "playlistUrl": format!("/libraries/{}/medias/{}/hls/playlist.m3u8?session={}", library_id, media_id, key)
    })))
}

async fn handler_media_hls_playlist(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    Query(query): Query<MediaHlsQuery>,
) -> Result<Response> {
    use crate::tools::media_hls_session::MEDIA_PLAYLIST_READY_TIMEOUT_MS;
    use http::header::{CACHE_CONTROL, CONTENT_TYPE};

    // Find the session
    let (playlist_path, key) = {
        let sessions = mc.media_hls_sessions.read().await;
        let session = find_media_hls_session(&sessions, &query.session, &library_id, &media_id)
            .ok_or_else(|| Error::NotFound("Media HLS session not found".to_string()))?;
        (session.playlist_path.clone(), session.key.clone())
    };

    // Wait for the playlist file to be created by FFmpeg
    let deadline = tokio::time::Instant::now()
        + std::time::Duration::from_millis(MEDIA_PLAYLIST_READY_TIMEOUT_MS);

    loop {
        if let Ok(meta) = tokio::fs::metadata(&playlist_path).await {
            if meta.len() > 0 {
                break;
            }
        }
        if tokio::time::Instant::now() >= deadline {
            return Err(Error::Error(
                "Timed out waiting for HLS playlist to be ready".to_string(),
            ));
        }
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }

    // Read and rewrite the playlist
    let content = tokio::fs::read_to_string(&playlist_path)
        .await
        .map_err(|e| Error::Error(format!("Failed to read HLS playlist: {}", e)))?;

    // Rewrite segment filenames to proxy URLs
    let rewritten: String = content
        .lines()
        .map(|line| {
            if line.ends_with(".ts") && !line.starts_with('#') {
                format!(
                    "/libraries/{}/medias/{}/hls/{}?session={}",
                    library_id, media_id, line, key
                )
            } else {
                line.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join("\n");

    let response = Response::builder()
        .header(CONTENT_TYPE, "application/vnd.apple.mpegurl")
        .header(CACHE_CONTROL, "no-cache, no-store")
        .body(Body::from(rewritten))
        .map_err(|e| Error::Error(format!("Failed to build response: {}", e)))?;

    Ok(response)
}

async fn handler_media_hls_segment(
    Path((library_id, media_id, segment)): Path<(String, String, String)>,
    State(mc): State<ModelController>,
    Query(query): Query<MediaHlsQuery>,
) -> Result<Response> {
    use http::header::{CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};

    // Validate segment filename to prevent path traversal
    let is_valid = segment.len() == 12
        && segment.starts_with("seg_")
        && segment.ends_with(".ts")
        && segment[4..9].bytes().all(|b| b.is_ascii_digit());
    if !is_valid {
        return Err(Error::NotFound(format!("Invalid segment: {}", segment)));
    }

    let output_dir = {
        let sessions = mc.media_hls_sessions.read().await;
        let session = find_media_hls_session(&sessions, &query.session, &library_id, &media_id)
            .ok_or_else(|| Error::NotFound("Media HLS session not found".to_string()))?;
        session.output_dir.clone()
    };

    let segment_path = output_dir.join(&segment);
    let file = tokio::fs::File::open(&segment_path)
        .await
        .map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => {
                Error::NotFound(format!("Segment not found: {}", segment))
            }
            _ => Error::Error(format!("Failed to open segment: {}", e)),
        })?;

    let file_size = file.metadata().await.map(|m| m.len()).unwrap_or(0);

    let stream = ReaderStream::new(file);
    let body = Body::from_stream(stream);

    // VOD segments are immutable — cache for 1 hour
    let mut response_builder = Response::builder()
        .header(CONTENT_TYPE, "video/mp2t")
        .header(CACHE_CONTROL, "public, max-age=3600");
    if file_size > 0 {
        response_builder = response_builder.header(CONTENT_LENGTH, file_size);
    }
    let response = response_builder
        .body(body)
        .map_err(|e| Error::Error(format!("Failed to build response: {}", e)))?;

    Ok(response)
}

async fn handler_media_hls_stop(
    Path((library_id, media_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    user.check_library_role(&library_id, crate::domain::library::LibraryRole::Read)?;
    mc.stop_media_hls_session(&library_id, &media_id).await?;
    Ok(Json(json!({"status": "ok"})))
}
