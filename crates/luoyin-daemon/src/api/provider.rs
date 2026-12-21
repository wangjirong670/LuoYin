use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use serde_json::json;

use crate::api::map_daemon_error;
use crate::provider_profiles::{
    ProbeProviderInput, UpdateProviderConfigInput, UpsertProviderProfileInput,
};
use crate::server::DaemonState;

pub async fn get_provider_config(State(state): State<Arc<DaemonState>>) -> Response {
    let config = state.engine.provider_config_view();
    Json(json!({
        "ok": true,
        "config": config,
    }))
    .into_response()
}

pub async fn update_provider_config(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<UpdateProviderConfigInput>,
) -> Response {
    match state.engine.update_active_provider_config(req) {
        Ok(config) => Json(json!({
            "ok": true,
            "config": config,
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

pub async fn probe_provider(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<ProbeProviderInput>,
) -> Response {
    match state.engine.probe_provider(req).await {
        Ok(result) => Json(json!({
            "ok": true,
            "reachable": result.reachable,
            "models": result.models,
            "matched_model": result.matched_model,
            "error": result.error,
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

pub async fn list_provider_profiles(State(state): State<Arc<DaemonState>>) -> Response {
    match state.engine.list_provider_profiles() {
        Ok(snapshot) => Json(json!({
            "ok": true,
            "active_profile_id": snapshot.active_profile_id,
            "profiles": snapshot.profiles,
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

pub async fn upsert_provider_profile(
    State(state): State<Arc<DaemonState>>,
    Path(profile_id): Path<String>,
    Json(req): Json<UpsertProviderProfileInput>,
) -> Response {
    match state.engine.upsert_provider_profile(&profile_id, req) {
        Ok(profile) => Json(json!({
            "ok": true,
            "profile": profile,
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

pub async fn delete_provider_profile(
    State(state): State<Arc<DaemonState>>,
    Path(profile_id): Path<String>,
) -> Response {
    match state.engine.delete_provider_profile(&profile_id) {
        Ok(()) => Json(json!({
            "ok": true,
            "deleted": true,
            "profile_id": profile_id,
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

pub async fn activate_provider_profile(
    State(state): State<Arc<DaemonState>>,
    Path(profile_id): Path<String>,
) -> Response {
    match state.engine.activate_provider_profile(&profile_id) {
        Ok(config) => Json(json!({
            "ok": true,
            "active_profile_id": profile_id,
            "config": config,
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}
