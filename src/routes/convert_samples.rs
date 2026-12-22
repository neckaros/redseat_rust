//! `GET /convert-samples/:id`: the samples of a video a converter plugin encodes to find a
//! conversion's quality (`model::convert_quality`). No sign-in: the plugin's machine only
//! has the link, whose id cannot be guessed and lasts as long as the tries.

use std::{collections::HashMap, path::PathBuf, sync::Arc};

use axum::{
    Router,
    extract::{Path, Request, State},
    response::{IntoResponse, Response},
    routing::get,
};
use http::StatusCode;
use tokio::sync::RwLock;
use tower::ServiceExt;
use tower_http::services::ServeFile;

use crate::model::ModelController;

/// The files served, by id (`ModelController::convert_samples`).
type Samples = Arc<RwLock<HashMap<String, PathBuf>>>;

pub fn routes(mc: ModelController) -> Router {
    router(mc.convert_samples)
}

fn router(samples: Samples) -> Router {
    Router::new()
        .route("/:id", get(handler_samples))
        .with_state(samples)
}

async fn handler_samples(
    State(samples): State<Samples>,
    Path(id): Path<String>,
    request: Request,
) -> Response {
    let Some(file) = samples.read().await.get(&id).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    match ServeFile::new(file).oneshot(request).await {
        Ok(response) => response.into_response(),
        Err(never) => match never {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::{Body, to_bytes};

    #[tokio::test]
    async fn samples_are_served_by_ranges_while_they_are_listed() {
        let folder = tempfile::tempdir().unwrap();
        let file = folder.path().join("samples.mkv");
        std::fs::write(&file, b"0123456789").unwrap();
        let samples = Samples::default();
        samples.write().await.insert("known".to_string(), file);
        let app = Router::new().nest("/convert-samples", router(samples.clone()));
        let get = |id: &str, range: Option<&str>| {
            let mut request = Request::get(format!("/convert-samples/{id}"));
            if let Some(range) = range {
                request = request.header("range", range);
            }
            app.clone().oneshot(request.body(Body::empty()).unwrap())
        };
        let whole = get("known", None).await.unwrap();
        assert_eq!(whole.status(), StatusCode::OK);
        let part = get("known", Some("bytes=4-")).await.unwrap();
        assert_eq!(part.status(), StatusCode::PARTIAL_CONTENT);
        assert_eq!(
            &to_bytes(part.into_body(), 100).await.unwrap()[..],
            b"456789"
        );
        assert_eq!(
            get("other", None).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
        samples.write().await.clear();
        assert_eq!(
            get("known", None).await.unwrap().status(),
            StatusCode::NOT_FOUND
        );
    }
}
