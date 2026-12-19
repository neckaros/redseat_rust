use crate::domain::tag::TagForUpdate;
use crate::{
    Result,
    model::{
        ModelController,
        embeddings::check_library_wide_access,
        tags::{TagForAdd, TagQuery},
        users::ConnectedUser,
    },
};
use axum::{
    Json, Router,
    extract::{Path, Query, State},
    routing::{delete, get, patch, post},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

pub fn routes(mc: ModelController) -> Router {
    Router::new()
        .route("/", get(handler_list))
        .route("/", post(handler_post))
        .route("/:id", get(handler_get))
        .route("/:id", patch(handler_patch))
        .route("/:id/merge", patch(handler_merge))
        .route("/:id", delete(handler_delete))
        .with_state(mc)
}

async fn handler_list(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Query(query): Query<TagQuery>,
) -> Result<Json<Value>> {
    // A share link to one file gets that file's tags with the file, never the library's.
    check_library_wide_access(&user)?;
    let libraries = mc.get_tags(&library_id, query, &user).await?;
    let body = Json(json!(libraries));
    Ok(body)
}

async fn handler_get(
    Path((library_id, tag_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    check_library_wide_access(&user)?;
    let library = mc.get_tag(&library_id, tag_id, &user).await?;
    let body = Json(json!(library));
    Ok(body)
}

async fn handler_patch(
    Path((library_id, tag_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(mut update): Json<TagForUpdate>,
) -> Result<Json<Value>> {
    // A person's edit makes the tag theirs: no longer generated, unless the edit says.
    // (The store keeps `generated` when left out.)
    update.generated.get_or_insert(false);
    let new_credential = mc.update_tag(&library_id, tag_id, update, &user).await?;
    Ok(Json(json!(new_credential)))
}

#[derive(Debug, Serialize, Deserialize, Clone, Default)]
struct MergeOption {
    pub into: String,
}

async fn handler_merge(
    Path((library_id, tag_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(update): Json<MergeOption>,
) -> Result<Json<Value>> {
    let new_credential = mc
        .merge_tag(&library_id, tag_id, update.into, &user)
        .await?;
    Ok(Json(json!(new_credential)))
}

async fn handler_delete(
    Path((library_id, tag_id)): Path<(String, String)>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
) -> Result<Json<Value>> {
    let library = mc.remove_tag(&library_id, &tag_id, &user).await?;
    let body = Json(json!(library));
    Ok(body)
}

async fn handler_post(
    Path(library_id): Path<String>,
    State(mc): State<ModelController>,
    user: ConnectedUser,
    Json(tag): Json<TagForAdd>,
) -> Result<Json<Value>> {
    println!("insert");
    let credential = mc.add_tag(&library_id, tag, &user).await?;
    let body = Json(json!(credential));
    Ok(body)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::auth::{ClaimsLocal, ClaimsLocalType};
    use axum::{
        body::Body,
        http::{Request, StatusCode},
    };
    use tower::ServiceExt;

    const LIBRARY: &str = "tags-routes";

    /// A share link to one file lists none of the library's tags, nor reads one.
    #[tokio::test]
    async fn a_share_link_to_one_file_reads_none_of_the_librarys_tags() {
        let mc = ModelController::for_tests(LIBRARY).await;
        let tag = mc
            .add_tag(
                LIBRARY,
                TagForAdd {
                    name: "Dog".into(),
                    ..Default::default()
                },
                &ConnectedUser::ServerAdmin,
            )
            .await
            .unwrap();
        let app = |user: ConnectedUser| {
            Router::new()
                .nest("/libraries/:libraryid/tags", routes(mc.clone()))
                .layer(axum::Extension(user))
        };
        let share = ConnectedUser::Share(ClaimsLocal {
            cr: "c".into(),
            kind: ClaimsLocalType::File(LIBRARY.into(), "media".into()),
            exp: u64::MAX,
        });
        for uri in [
            format!("/libraries/{LIBRARY}/tags"),
            format!("/libraries/{LIBRARY}/tags/{}", tag.id),
        ] {
            let request = || Request::get(&uri).body(Body::empty()).unwrap();
            let refused = app(share.clone()).oneshot(request()).await.unwrap();
            assert_ne!(refused.status(), StatusCode::OK, "{uri}");
            assert!(refused.status().is_client_error(), "{uri}");
            let read = app(ConnectedUser::ServerAdmin)
                .oneshot(request())
                .await
                .unwrap();
            assert_eq!(read.status(), StatusCode::OK, "{uri}");
        }
    }
}
