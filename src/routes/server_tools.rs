//! The programs the server downloads and runs (admins only): see
//! `crate::model::server_tools` and `docs/SERVER_TOOLS.md`.

use crate::{
    Result,
    model::{ModelController, users::ConnectedUser},
};
use axum::{
    Json, Router,
    extract::{Path, State},
    routing::{get, post},
};
use rs_plugin_common_interfaces::domain::server_tool::{ServerTool, ServerToolId};

pub fn routes(mc: ModelController) -> Router {
    Router::new()
        .route("/", get(handler_list))
        .route("/:id/update", post(handler_update))
        .with_state(mc)
}

/// The programs, with their versions.
async fn handler_list(
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Vec<ServerTool>>> {
    Ok(Json(mc.get_server_tools(&user).await?))
}

/// Starts the update of a program: the program, updating.
async fn handler_update(
    Path(id): Path<ServerToolId>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<ServerTool>> {
    Ok(Json(mc.update_server_tool(id, &user).await?))
}

#[cfg(test)]
mod tests {
    use axum::{
        Router,
        body::Body,
        http::{Method, Request, StatusCode},
    };
    use http_body_util::BodyExt;
    use rs_plugin_common_interfaces::domain::server_tool::{ServerTool, ServerToolId};
    use tower::ServiceExt;

    use super::routes;
    use crate::{
        model::{ModelController, users::ConnectedUser},
        tools::auth::{ClaimsLocal, ClaimsLocalType},
    };

    async fn send(
        mc: &ModelController,
        user: ConnectedUser,
        method: Method,
        path: &str,
    ) -> (StatusCode, Vec<u8>) {
        let request = Request::builder().method(method).uri(path);
        let response = Router::new()
            .nest("/tools", routes(mc.clone()))
            .layer(axum::Extension(user))
            .oneshot(request.body(Body::empty()).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (status, body.to_vec())
    }

    #[tokio::test]
    async fn only_admins_see_and_update_the_tools() {
        let mc = ModelController::for_tests("server-tools").await;
        let (get, post) = (Method::GET, Method::POST);
        let file_share = ConnectedUser::Share(ClaimsLocal {
            cr: "test".to_string(),
            kind: ClaimsLocalType::File("library".into(), "media".into()),
            exp: 0,
        });
        // An id that is no program: were the check to fail, nothing would be downloaded.
        for (method, path) in [(&get, "/tools"), (&post, "/tools/other/update")] {
            for user in [ConnectedUser::Anonymous, file_share.clone()] {
                let (status, _) = send(&mc, user.clone(), method.clone(), path).await;
                assert_eq!(status, StatusCode::FORBIDDEN, "{path} {user:?}");
            }
        }
        let (status, body) = send(&mc, ConnectedUser::ServerAdmin, get, "/tools").await;
        assert_eq!(status, StatusCode::OK);
        let tools: Vec<ServerTool> = serde_json::from_slice(&body).unwrap();
        assert_eq!(tools[0].id, ServerToolId::Ffmpeg);
        assert_eq!(tools[1].id, ServerToolId::YtDlp);
        assert!(tools.iter().all(|tool| !tool.updating));
        for id in ["other", "unknown"] {
            let path = format!("/tools/{id}/update");
            let (status, _) = send(&mc, ConnectedUser::ServerAdmin, Method::POST, &path).await;
            assert_eq!(status, StatusCode::NOT_FOUND, "{id}");
        }
    }
}
