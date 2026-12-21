pub mod attachments;
pub mod ledgers;
pub mod provider;
pub mod sessions;

use std::sync::Arc;

use axum::Json;
use axum::extract::{Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use luoyin_ledger::LedgerError;
use luoyin_runtime::AttachmentStore;
use serde::{Deserialize, Serialize};
use serde_json::json;

use crate::engine::{OperatorInstructionsView, WorkspaceStatus};
use crate::error::DaemonError;
use crate::server::DaemonState;

#[derive(Debug, Serialize)]
pub struct ApiErrorBody {
    pub ok: bool,
    pub error: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub code: Option<&'static str>,
}

pub fn api_error(status: StatusCode, code: Option<&'static str>, msg: impl Into<String>) -> Response {
    (
        status,
        Json(ApiErrorBody {
            ok: false,
            error: msg.into(),
            code,
        }),
    )
        .into_response()
}

pub(crate) fn map_daemon_error(err: DaemonError) -> Response {
    match &err {
        DaemonError::Ledger(LedgerError::VerificationFailed(report)) => (
            StatusCode::UNPROCESSABLE_ENTITY,
            Json(json!({
                "ok": false,
                "code": "verification_failed_blocked",
                "error": format!(
                    "红灯阻断（FAIL）：确定性验真存在失败项，禁止落印合入 main（{}）",
                    report.summary_trailer()
                ),
                "report": report,
            })),
        )
            .into_response(),
        DaemonError::Ledger(LedgerError::UnverifiedRequiresAcknowledgement(report)) => (
            StatusCode::PRECONDITION_REQUIRED,
            Json(json!({
                "ok": false,
                "code": "unverified_requires_ack",
                "error": format!(
                    "黄灯告警（UNVERIFIED）：{}，需人类显式知情确认（acknowledge_unverified=true）后方可落印合入",
                    report.summary_trailer()
                ),
                "report": report,
            })),
        )
            .into_response(),
        DaemonError::Ledger(LedgerError::PolicyDenied(reason)) => (
            StatusCode::FORBIDDEN,
            Json(json!({
                "ok": false,
                "code": "policy_denied",
                "error": format!("策略钩子拒绝落印合入（GatePolicy）：{reason}"),
            })),
        )
            .into_response(),
        _ => {
            let (status, code) = err.classify();
            api_error(status, Some(code), err.to_string())
        }
    }
}

pub fn attachment_store(state: &DaemonState) -> Result<AttachmentStore, Response> {
    state.engine.attachment_store().map_err(map_daemon_error)
}

pub async fn workspace_status(State(state): State<Arc<DaemonState>>) -> Json<WorkspaceStatus> {
    Json(state.engine.workspace_status())
}

#[derive(Debug, Default, Deserialize)]
pub struct SessionScopeQuery {
    #[serde(default)]
    pub ledger_id: Option<String>,
    #[serde(default)]
    pub branch: Option<String>,
    #[serde(default)]
    pub session_id: Option<String>,
}

pub async fn get_operator_instructions(
    State(state): State<Arc<DaemonState>>,
    Query(q): Query<SessionScopeQuery>,
) -> Json<OperatorInstructionsView> {
    Json(state.engine.read_operator_instructions(
        q.ledger_id.as_deref(),
        q.branch.as_deref(),
        q.session_id.as_deref(),
    ))
}

#[derive(Debug, Deserialize)]
pub struct UpdateOperatorInstructionsRequest {
    pub content: String,
}

pub async fn update_operator_instructions(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<UpdateOperatorInstructionsRequest>,
) -> Response {
    match state.engine.write_operator_instructions(&req.content) {
        Ok(res) => Json(json!({
            "ok": true,
            "path": res.path,
            "exists": res.exists,
            "cleared": res.cleared,
            "bytes": res.bytes,
            "requires_new_session": res.requires_new_session,
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

pub async fn reload_mcp(State(state): State<Arc<DaemonState>>) -> Response {
    state.engine.reload_mcp().await;
    Json(json!({
        "ok": true,
        "mcp_enabled": luoyin_runtime::MCP_ENABLED,
        "mcp_tool_count": state.engine.mcp_tool_count(),
        "warnings": state.engine.mcp_warnings(),
    }))
    .into_response()
}
