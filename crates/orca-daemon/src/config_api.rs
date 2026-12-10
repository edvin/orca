//! `PATCH /api/v1/config`: config changes from other processes (the CLI's
//! `orca config set`/`import`, the app's remote hosts). The daemon holds the
//! config in memory and saves it whole, so they go through here while it
//! runs, and the daemon's copy is the one changed; see
//! `orca_core::config::ConfigPatch` for the keys that can be set.

use std::sync::Arc;

use axum::extract::State;
use axum::routing::patch;
use axum::{Json, Router};
use orca_core::config::ConfigPatch;

use crate::api::ApiError;
use crate::state::AppState;

pub fn routes() -> Router<Arc<AppState>> {
    Router::new().route("/config", patch(patch_config))
}

async fn patch_config(
    State(state): State<Arc<AppState>>,
    Json(change): Json<ConfigPatch>,
) -> Result<Json<serde_json::Value>, ApiError> {
    let mut cfg = state.config.lock().await;
    // Changed on a copy, so a bad value or a failed save leaves the
    // daemon's config as it was.
    let mut next = cfg.clone();
    change
        .apply(&mut next)
        .map_err(|e| ApiError::bad_request(e.to_string()))?;
    next.save()?;
    *cfg = next;
    Ok(Json(serde_json::json!({ "ok": true })))
}
