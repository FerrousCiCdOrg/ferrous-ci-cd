//! REST API implementation

use crate::application::Application;
use axum::{routing::get, Router};

/// Create the API server
// Kept `async`: server construction is expected to await application state
// (database, agents) once implemented, and `main` already awaits it.
#[allow(clippy::unused_async)]
pub async fn create_server(_app: Application) -> crate::Result<Router> {
    // Create router
    let router = Router::new().route("/health", get(health_check));

    Ok(router)
}

/// Health check endpoint
async fn health_check() -> &'static str {
    "OK"
}
