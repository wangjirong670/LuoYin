use std::path::Path;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use luoyin_ledger::{CheckSpec, MainCommitSummary, MergePreview, MergeProposalDraft, VerifyReport};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::engine::{MergeBranchInput, SaveProposalInput};
use crate::server::DaemonState;

use super::map_daemon_error;

fn default_true() -> bool {
    true
}

pub async fn list_ledgers(State(state): State<Arc<DaemonState>>) -> Response {
    match state.engine.list_ledgers() {
        Ok(ledgers) => Json(json!({ "ok": true, "ledgers": ledgers })).into_response(),
        Err(err) => map_daemon_error(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct CreateLedgerRequest {
    pub name: String,
}

pub async fn create_ledger(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<CreateLedgerRequest>,
) -> Response {
    match state.engine.create_ledger(&req.name) {
        Ok(ledger) => (
            StatusCode::CREATED,
            Json(json!({ "ok": true, "ledger": ledger })),
        )
            .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

pub async fn get_ledger_detail(
    State(state): State<Arc<DaemonState>>,
    AxumPath(ledger_id): AxumPath<String>,
) -> Response {
    match state.engine.get_ledger_detail(&ledger_id, 50) {
        Ok(ledger) => Json(json!({ "ok": true, "ledger": ledger })).into_response(),
        Err(err) => map_daemon_error(err),
    }
}

#[derive(Debug, Default, Deserialize)]
pub struct TimelineQuery {
    /// Optional view filter: `"event"` or `"posting"`. Defaults to returning both axes.
    #[serde(default)]
    pub view: Option<String>,
}

pub async fn get_ledger_timeline(
    State(state): State<Arc<DaemonState>>,
    AxumPath(ledger_id): AxumPath<String>,
    Query(q): Query<TimelineQuery>,
) -> Response {
    match state.engine.get_dual_timeline(&ledger_id) {
        Ok(dual) => match q.view.as_deref().map(str::trim) {
            Some("event") => Json(json!({
                "ok": true,
                "ledger_id": dual.ledger_id,
                "view": "event",
                "entries": dual.event_timeline,
            }))
            .into_response(),
            Some("posting") => Json(json!({
                "ok": true,
                "ledger_id": dual.ledger_id,
                "view": "posting",
                "entries": dual.posting_timeline,
            }))
            .into_response(),
            None | Some("") => Json(json!({
                "ok": true,
                "ledger_id": dual.ledger_id,
                "event_timeline": dual.event_timeline,
                "posting_timeline": dual.posting_timeline,
            }))
            .into_response(),
            Some(other) => super::api_error(
                StatusCode::BAD_REQUEST,
                Some("invalid_timeline_view"),
                format!("不支持的 timeline view '{other}'，仅支持 'event' 或 'posting'"),
            ),
        },
        Err(err) => map_daemon_error(err),
    }
}

pub async fn get_verify_note(
    State(state): State<Arc<DaemonState>>,
    AxumPath((ledger_id, commit_oid)): AxumPath<(String, String)>,
) -> Response {
    match state.engine.read_verify_note(&ledger_id, &commit_oid) {
        Ok(report) => Json(json!({
            "ok": true,
            "commit_oid": commit_oid,
            "report": report,
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

pub async fn export_ledger_main(
    State(state): State<Arc<DaemonState>>,
    AxumPath(ledger_id): AxumPath<String>,
) -> Response {
    match state.engine.export_main_markdown(&ledger_id) {
        Ok(export) => Json(json!({
            "ok": true,
            "ledger_id": export.ledger_id,
            "file_count": export.file_count,
            "filename": export.filename,
            "markdown": export.markdown,
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

pub async fn list_branches(
    State(state): State<Arc<DaemonState>>,
    AxumPath(ledger_id): AxumPath<String>,
) -> Response {
    match state.engine.list_branches(&ledger_id) {
        Ok(branches) => Json(json!({ "ok": true, "branches": branches })).into_response(),
        Err(err) => map_daemon_error(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct CreateBranchRequest {
    pub name: String,
}

pub async fn create_branch(
    State(state): State<Arc<DaemonState>>,
    AxumPath(ledger_id): AxumPath<String>,
    Json(req): Json<CreateBranchRequest>,
) -> Response {
    match state.engine.create_branch(&ledger_id, &req.name) {
        Ok(branch) => (
            StatusCode::CREATED,
            Json(json!({ "ok": true, "branch": branch })),
        )
            .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

pub async fn delete_branch(
    State(state): State<Arc<DaemonState>>,
    AxumPath((ledger_id, branch)): AxumPath<(String, String)>,
) -> Response {
    match state.engine.delete_branch(&ledger_id, &branch) {
        Ok(deleted_branch) => Json(json!({
            "ok": true,
            "ledger_id": ledger_id,
            "branch": deleted_branch,
            "deleted": true,
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

pub async fn get_branch_files(
    State(state): State<Arc<DaemonState>>,
    AxumPath((ledger_id, branch)): AxumPath<(String, String)>,
) -> Response {
    match state.engine.get_branch_files(&ledger_id, &branch) {
        Ok(snapshot) => Json(json!({
            "ok": true,
            "branch": snapshot.branch,
            "head_oid": snapshot.head_oid,
            "read_only": snapshot.read_only,
            "files": snapshot.files,
            "proposal_draft": if snapshot.read_only { Value::Null } else { json!(snapshot.proposal_draft) },
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct WriteBranchFileRequest {
    pub path: String,
    pub content: Option<String>,
    #[serde(default)]
    pub delete: bool,
    #[serde(default)]
    pub message: Option<String>,
}

pub async fn write_branch_file(
    State(state): State<Arc<DaemonState>>,
    AxumPath((ledger_id, branch)): AxumPath<(String, String)>,
    Json(req): Json<WriteBranchFileRequest>,
) -> Response {
    match state.engine.write_branch_file(
        &ledger_id,
        &branch,
        &req.path,
        req.content,
        req.delete,
        req.message,
    ) {
        Ok(new_head_oid) => Json(json!({
            "ok": true,
            "branch": branch,
            "new_head_oid": new_head_oid,
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

pub async fn get_branch_diff(
    State(state): State<Arc<DaemonState>>,
    AxumPath((ledger_id, branch)): AxumPath<(String, String)>,
) -> Response {
    match state.engine.branch_diff(&ledger_id, &branch) {
        Ok(diff) => Json(json!({ "ok": true, "diff": diff })).into_response(),
        Err(err) => map_daemon_error(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct PutProposalRequest {
    pub kind: String,
    pub occurred_at: String,
    #[serde(default)]
    pub corrects_commit: Option<String>,
    pub summary: String,
    #[serde(default)]
    pub claims: Vec<CheckSpec>,
}

pub async fn put_branch_proposal(
    State(state): State<Arc<DaemonState>>,
    AxumPath((ledger_id, branch)): AxumPath<(String, String)>,
    Json(req): Json<PutProposalRequest>,
) -> Response {
    match state.engine.save_proposal_draft(
        &ledger_id,
        &branch,
        SaveProposalInput {
            kind: req.kind,
            occurred_at: req.occurred_at,
            corrects_commit: req.corrects_commit,
            summary: req.summary,
            claims: req.claims,
        },
    ) {
        Ok(draft) => Json(json!({
            "ok": true,
            "branch": branch,
            "proposal_draft": draft,
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct PreviewRequest {
    #[serde(default = "default_true")]
    pub run_verification: bool,
}

impl Default for PreviewRequest {
    fn default() -> Self {
        Self {
            run_verification: true,
        }
    }
}

#[derive(Debug, Serialize)]
pub struct PreviewResponseDto {
    pub ok: bool,
    pub preview: MergePreview,
    pub report: Option<VerifyReport>,
    pub proposal_draft: Option<MergeProposalDraft>,
    pub main_history: Vec<MainCommitSummary>,
    pub default_confirmed_by: String,
    pub default_occurred_at: String,
}

pub async fn preview_branch_merge(
    State(state): State<Arc<DaemonState>>,
    AxumPath((ledger_id, branch)): AxumPath<(String, String)>,
    body: Option<Json<PreviewRequest>>,
) -> Response {
    let req = body.map(|b| b.0).unwrap_or_default();
    match state
        .engine
        .preview_branch(&ledger_id, &branch, req.run_verification)
    {
        Ok(p) => Json(PreviewResponseDto {
            ok: true,
            preview: p.preview,
            report: p.report,
            proposal_draft: p.proposal_draft,
            main_history: p.main_history,
            default_confirmed_by: p.default_confirmed_by,
            default_occurred_at: p.default_occurred_at,
        })
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct MergeBranchRequest {
    pub expected_branch_head: String,
    pub expected_main_head: String,
    pub kind: String,
    pub occurred_at: String,
    #[serde(default)]
    pub corrects_commit: Option<String>,
    pub subject: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub confirmed_by: Option<String>,
    #[serde(default)]
    pub session_ref: Option<String>,
    /// Optional downstream `X-<Distro>-*` extension trailers passed verbatim to `MainGate`.
    #[serde(default)]
    pub extra_trailers: Vec<(String, String)>,
    #[serde(default)]
    pub acknowledge_unverified: bool,
    #[serde(default = "default_true")]
    pub delete_branch: bool,
}

pub async fn confirm_and_merge_branch(
    State(state): State<Arc<DaemonState>>,
    AxumPath((ledger_id, branch)): AxumPath<(String, String)>,
    Json(req): Json<MergeBranchRequest>,
) -> Response {
    let input = MergeBranchInput {
        expected_branch_head: req.expected_branch_head,
        expected_main_head: req.expected_main_head,
        kind: req.kind,
        occurred_at: req.occurred_at,
        corrects_commit: req.corrects_commit,
        subject: req.subject,
        body: req.body,
        confirmed_by: req.confirmed_by,
        session_ref: req.session_ref,
        extra_trailers: req.extra_trailers,
        acknowledge_unverified: req.acknowledge_unverified,
        delete_branch: req.delete_branch,
    };
    match state
        .engine
        .confirm_and_merge_branch(&ledger_id, &branch, input)
    {
        Ok(outcome) => Json(json!({ "ok": true, "outcome": outcome })).into_response(),
        Err(err) => map_daemon_error(err),
    }
}

// -----------------------------------------------------------------------------
// Read-Only Source Endpoints (`/api/sources/*`)
// -----------------------------------------------------------------------------

pub async fn list_sources(State(state): State<Arc<DaemonState>>) -> Response {
    match state.engine.list_sources() {
        Ok(res) => Json(res).into_response(),
        Err(err) => map_daemon_error(err),
    }
}

pub async fn list_source_mounts(State(state): State<Arc<DaemonState>>) -> Response {
    Json(json!({
        "ok": true,
        "mounts": state.engine.list_source_mounts(),
    }))
    .into_response()
}

#[derive(Debug, Deserialize)]
pub struct AddSourceMountRequest {
    pub path: String,
    #[serde(default)]
    pub alias: Option<String>,
}

pub async fn add_source_mount(
    State(state): State<Arc<DaemonState>>,
    Json(req): Json<AddSourceMountRequest>,
) -> Response {
    match state
        .engine
        .add_source_mount(Path::new(&req.path), req.alias.as_deref())
    {
        Ok(mount) => (
            StatusCode::CREATED,
            Json(json!({
                "ok": true,
                "mount": mount,
                "mounts": state.engine.list_source_mounts(),
            })),
        )
            .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

pub async fn remove_source_mount(
    State(state): State<Arc<DaemonState>>,
    AxumPath(alias): AxumPath<String>,
) -> Response {
    match state.engine.remove_source_mount(&alias) {
        Ok(removed_path) => Json(json!({
            "ok": true,
            "alias": alias,
            "removed_path": removed_path,
            "mounts": state.engine.list_source_mounts(),
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}

#[derive(Debug, Deserialize)]
pub struct SourceContextQuery {
    pub rel_path: String,
    pub start_line: Option<usize>,
    pub end_line: Option<usize>,
}

pub async fn get_source_context(
    State(state): State<Arc<DaemonState>>,
    Query(q): Query<SourceContextQuery>,
) -> Response {
    match state
        .engine
        .get_source_context(&q.rel_path, q.start_line, q.end_line)
    {
        Ok(res) => Json(json!({
            "ok": true,
            "rel_path": res.rel_path,
            "sha256": res.sha256,
            "encoding": res.encoding,
            "total_lines": res.total_lines,
            "start_line": res.start_line,
            "end_line": res.end_line,
            "lines": res.lines,
        }))
        .into_response(),
        Err(err) => map_daemon_error(err),
    }
}
