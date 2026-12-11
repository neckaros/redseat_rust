use crate::Result;
use axum::{Json, Router, routing::get};
use serde_json::{Value, json};

pub fn routes() -> Router {
    Router::new().route("/", get(handler_ping))
}

async fn handler_ping() -> Result<Json<Value>> {
    let body = Json(json!({
        "result": {
            "success": true
        }
    }));

    Ok(body)
}
