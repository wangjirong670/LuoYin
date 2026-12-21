use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::json;

use crate::server::DaemonState;

use super::map_daemon_error;

#[derive(Debug, Deserialize, Default)]
pub struct SessionScopeQuery {
    #[serde(default)]
    pub ledger_id: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
}

pub async fn list_sessions(State(state): State<Arc<DaemonState>>) -> Response {
    match state.engine.list_sessions() {
        Ok(sessions) => Json(json!({ "ok": true, "sessions": sessions })).into_response(),
        Err(err) => map_daemon_error(err),
    }
}

pub async fn get_session_transcript(
    State(state): State<Arc<DaemonState>>,
    AxumPath(session_id): AxumPath<String>,
) -> Response {
    match state.engine.load_session_transcript(&session_id) {
        Ok(loaded) => Json(json!({
            "ok": true,
            "session_id": session_id,
            "records": loaded.records,
            "skipped_corrupt_lines": loaded.skipped_corrupt_lines,
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

pub async fn restore_session_transcript(
    State(state): State<Arc<DaemonState>>,
    AxumPath(session_id): AxumPath<String>,
    Query(q): Query<SessionScopeQuery>,
) -> Response {
    match state
        .engine
        .restore_session(q.ledger_id.as_deref(), q.branch.as_deref(), &session_id)
    {
        Ok(res) => Json(json!({
            "ok": true,
            "session_id": res.session_id,
            "records": res.loaded.records,
            "skipped_corrupt_lines": res.loaded.skipped_corrupt_lines,
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

pub async fn delete_session(
    State(state): State<Arc<DaemonState>>,
    AxumPath(session_id): AxumPath<String>,
    Query(q): Query<SessionScopeQuery>,
) -> Response {
    match state
        .engine
        .delete_session(q.ledger_id.as_deref(), q.branch.as_deref(), &session_id)
    {
        Ok(()) => Json(json!({
            "ok": true,
            "session_id": session_id,
            "deleted": true,
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

#[derive(Debug, Deserialize, Default)]
pub struct CompactSessionRequest {
    #[serde(default)]
    pub ledger_id: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub instruction: Option<String>,
}

pub async fn compact_session(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<CompactSessionRequest>,
) -> Response {
    match state.engine.compact_session(
        req.ledger_id.as_deref(),
        req.branch.as_deref(),
        req.session_id.as_deref(),
        req.instruction.as_deref(),
    ) {
        Ok(res) => Json(json!({
            "ok": true,
            "compacted": res.compacted,
            "epoch": res.epoch,
            "folded_messages": res.folded_messages,
            "kept_messages": res.kept_messages,
            "summary": res.summary,
            "message": res.message,
            "transcript_warning": res.transcript_warning,
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}
