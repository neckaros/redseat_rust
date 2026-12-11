//! The ONNX Runtime environment every model session of the process is built on.
//!
//! Free of `crate::model`, routes and store imports, like `tools::embedding` that uses it.

use std::sync::Mutex;

use ort::{
    environment::Environment,
    session::{Session, builder::SessionBuilder},
};

static ENVIRONMENT: Mutex<Option<Environment>> = Mutex::new(None);

/// The process's ONNX Runtime environment, made on first use and kept for the life of
/// the process.
pub fn environment() -> ort::Result<Environment> {
    let mut environment = ENVIRONMENT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(environment) = environment.as_ref() {
        return Ok(environment.clone());
    }
    let created = ort::init().with_name("redseat").build()?;
    *environment = Some(created.clone());
    Ok(created)
}

/// A session builder on the process's environment.
pub fn session_builder() -> ort::Result<SessionBuilder> {
    Session::builder(&environment()?)
}
