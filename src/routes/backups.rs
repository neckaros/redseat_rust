use crate::{
    Result,
    domain::backup::{
        BackupFile, BackupForAdd, BackupForUpdate, BackupRestoreRequest, BackupWithStatus,
    },
    model::{ModelController, backups::sqlite_backup_reader, users::ConnectedUser},
    plugins::sources::{SourceRead, error::SourcesError},
    tools::scheduler::{RsSchedulerWhen, RsTaskType, backup::BackupTask},
};
use axum::{
    Json, Router,
    body::Body,
    extract::{Path, Query, State},
    http::{HeaderValue, StatusCode, header},
    response::Response,
    routing::{delete, get, patch, post},
};
use serde::Deserialize;
use serde_json::{Value, json};

pub fn routes(mc: ModelController) -> Router {
    Router::new()
        .route("/", get(handler_list))
        .route("/", post(handler_post))
        .route("/restore", get(handler_restores))
        .route("/restore", post(handler_restore))
        .route("/:id", get(handler_get))
        .route("/:id", patch(handler_patch))
        .route("/:id", delete(handler_delete))
        .route(
            "/:id/medias/:media_id",
            get(handler_get_latest_backup_media),
        )
        .route("/:id/start", get(handler_backup))
        .with_state(mc)
}

async fn handler_list(
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let backups = mc.get_backups_with_status(&user).await?;
    let body = Json(json!(backups));
    Ok(body)
}

async fn handler_restores(
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    Ok(Json(json!(mc.restore_statuses(&user)?)))
}

/// Answers once it started: how it goes is in `GET /backups/restore` and the `restores` event.
async fn handler_restore(
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(request): Json<BackupRestoreRequest>,
) -> Result<(StatusCode, Json<Value>)> {
    let status = mc.restore_backup(request, &user).await?;
    Ok((StatusCode::ACCEPTED, Json(json!(status))))
}

async fn handler_get(
    Path(backup_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let backup = mc.get_backup_with_status(&backup_id, &user).await?.ok_or(
        SourcesError::UnableToFindBackup(backup_id, "handler_get".to_string()),
    )?;
    let body = Json(json!(backup));
    Ok(body)
}

async fn handler_patch(
    Path(backup_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(update): Json<BackupForUpdate>,
) -> Result<Json<Value>> {
    let new_credential = mc.update_backup(&backup_id, update, &user).await?;
    Ok(Json(json!(new_credential)))
}

async fn handler_delete(
    Path(backup_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let library = mc.remove_backup(&backup_id, &user).await?;
    let body = Json(json!(library));
    Ok(body)
}

async fn handler_post(
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(backup): Json<BackupForAdd>,
) -> Result<Json<Value>> {
    let credential = mc.add_backup(backup, &user).await?;
    let body = Json(json!(credential));
    Ok(body)
}

#[derive(Default, Deserialize)]
struct BackupDownloadQuery {
    #[serde(default)]
    sqlite: bool,
}

async fn handler_get_latest_backup_media(
    Path((backup_id, media_id)): Path<(String, String)>,
    Query(query): Query<BackupDownloadQuery>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Response<Body>> {
    let backups = mc
        .get_backup_media_backup_files(&backup_id, &media_id, &user)
        .await?;
    let latest = latest_backup_file(&backups).ok_or(SourcesError::UnableToFindBackup(
        backup_id,
        "handler_get_latest_backup_media".to_string(),
    ))?;
    let reader = mc.get_backup_file_reader(&latest.id, &user).await?;
    let reader = if query.sqlite && latest.file == "db" {
        let stream = reader
            .into_reader(
                latest.library.as_deref(),
                None,
                None,
                Some((mc.clone(), &user)),
                None,
            )
            .await?;
        SourceRead::Stream(sqlite_backup_reader(stream, latest.library.is_some()).await?)
    } else {
        reader
    };
    let mut response = reader
        .into_response("nope", None, None, Some((mc.clone(), &user)))
        .await?;
    if query.sqlite && latest.file == "db" {
        response
            .headers_mut()
            .insert(header::ACCEPT_RANGES, HeaderValue::from_static("none"));
    }
    if latest.file == "db" && latest.library.is_some() && !query.sqlite {
        response.headers_mut().insert(
            header::CONTENT_DISPOSITION,
            HeaderValue::from_static("attachment; filename=\"library.rslibrary\""),
        );
    }
    Ok(response)
}

async fn handler_backup(
    Path(backup_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    mc.get_backup(&backup_id, &user)
        .await?
        .ok_or(SourcesError::UnableToFindBackup(
            backup_id.clone(),
            "handler_backup".to_string(),
        ))?;
    mc.scheduler
        .add(
            RsTaskType::Backup,
            RsSchedulerWhen::At(0),
            BackupTask {
                specific_backup: Some(backup_id),
            },
        )
        .await?;
    mc.scheduler.tick(mc.clone()).await;
    Ok(Json(json!({"data": "ok"})))
}

fn latest_backup_file(backups: &[BackupFile]) -> Option<&BackupFile> {
    backups.iter().max_by_key(|backup| backup.added)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backup_file(id: &str, added: i64) -> BackupFile {
        BackupFile {
            backup: "backup".to_string(),
            library: None,
            file: "db".to_string(),
            id: id.to_string(),
            path: id.to_string(),
            hash: String::new(),
            sourcehash: String::new(),
            size: 0,
            modified: added,
            added,
            iv: None,
            key: None,
            thumb_size: None,
            info_size: None,
            error: None,
        }
    }

    #[test]
    fn latest_backup_file_uses_added_timestamp_instead_of_result_order() {
        let backups = vec![
            backup_file("middle", 200),
            backup_file("oldest", 100),
            backup_file("latest", 300),
        ];

        assert_eq!(
            latest_backup_file(&backups).map(|backup| backup.id.as_str()),
            Some("latest")
        );
        assert!(latest_backup_file(&[]).is_none());
    }
}
