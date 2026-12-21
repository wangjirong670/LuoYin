use std::convert::Infallible;
use std::sync::Arc;

use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode, header};
use axum::middleware::{self, Next};
use axum::response::sse::{Event, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post, put};
use axum::{Json, Router};
use futures::stream;
use luoyin_runtime::attachments::MAX_ATTACHMENT_BYTES;
use luoyin_runtime::{ChatMessage, Provider, ReasoningEffort, StreamEvent};
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::api;
use crate::config::DaemonConfig;
use crate::engine::{ChatAttachmentRefInput, ChatTurnInput, DaemonEngine};

/// Response header carrying the active session identifier for `/api/chat` SSE streams.
pub const SESSION_ID_HEADER: &str = "x-luoyin-session-id";

/// Shared HTTP/SSE adapter state wrapping the transport-agnostic [`DaemonEngine`].
pub struct DaemonState {
    pub engine: Arc<DaemonEngine>,
}

impl DaemonState {
    pub fn new(config: DaemonConfig, provider: Arc<dyn Provider>) -> Arc<Self> {
        Arc::new(Self {
            engine: DaemonEngine::new(config, provider),
        })
    }

    pub fn from_engine(engine: Arc<DaemonEngine>) -> Arc<Self> {
        Arc::new(Self { engine })
    }

    pub fn current_config(&self) -> DaemonConfig {
        self.engine.current_config()
    }

    pub fn current_provider(&self) -> Arc<dyn Provider> {
        self.engine.current_provider()
    }

    pub fn update_provider(&self, config: DaemonConfig, provider: Arc<dyn Provider>) {
        self.engine.update_provider(config, provider);
    }

    pub fn history_snapshot(&self) -> Vec<ChatMessage> {
        self.engine.history_snapshot()
    }

    pub fn session_history_snapshot(
        &self,
        ledger_id: Option<&str>,
        branch: Option<&str>,
        session_id: &str,
    ) -> Vec<ChatMessage> {
        self.engine
            .session_history_snapshot(ledger_id, branch, session_id)
    }

    pub fn is_turn_active(&self) -> bool {
        self.engine.is_turn_active()
    }

    pub fn session_epoch(&self) -> u64 {
        self.engine.session_epoch()
    }
}

/// RAII guard owned by the SSE response stream.
///
/// Dropping the HTTP response (client disconnect / Stop) immediately cancels the upstream
/// provider token and releases the session's `active_turn` slot without waiting for unwinding.
struct StreamDropGuard {
    engine: Arc<DaemonEngine>,
    session_key: String,
    turn_id: u64,
    cancel: CancellationToken,
    terminal_seen: bool,
}

impl Drop for StreamDropGuard {
    fn drop(&mut self) {
        if !self.terminal_seen {
            self.cancel.cancel();
            self.engine.release_turn(&self.session_key, self.turn_id);
        }
    }
}

/// Build the composable Axum [`Router`] exposing pure JSON/SSE `/api/*` syscall endpoints.
///
/// Downstream distributions can mount additional routes or layers onto this router while
/// reusing the kernel fact-ledger and cognitive runtime syscalls verbatim.
pub fn build_router(state: Arc<DaemonState>) -> Router {
    Router::new()
        .route("/api/health", get(health))
        .route("/api/workspace/status", get(api::workspace_status))
        .route(
            "/api/operator",
            get(api::get_operator_instructions).put(api::update_operator_instructions),
        )
        .route("/api/mcp/reload", post(api::reload_mcp))
        .route(
            "/api/provider/config",
            get(api::provider::get_provider_config).post(api::provider::update_provider_config),
        )
        .route("/api/provider/probe", post(api::provider::probe_provider))
        .route(
            "/api/provider/profiles",
            get(api::provider::list_provider_profiles),
        )
        .route(
            "/api/provider/profiles/{profile_id}",
            put(api::provider::upsert_provider_profile)
                .delete(api::provider::delete_provider_profile),
        )
        .route(
            "/api/provider/profiles/{profile_id}/activate",
            post(api::provider::activate_provider_profile),
        )
        .route("/api/chat", post(chat))
        .route("/api/reset", post(reset))
        .route(
            "/api/ledgers",
            get(api::ledgers::list_ledgers).post(api::ledgers::create_ledger),
        )
        .route("/api/ledgers/{ledger_id}", get(api::ledgers::get_ledger_detail))
        .route(
            "/api/ledgers/{ledger_id}/timeline",
            get(api::ledgers::get_ledger_timeline),
        )
        .route(
            "/api/ledgers/{ledger_id}/notes/{commit_oid}",
            get(api::ledgers::get_verify_note),
        )
        .route(
            "/api/ledgers/{ledger_id}/export",
            get(api::ledgers::export_ledger_main),
        )
        .route(
            "/api/ledgers/{ledger_id}/branches",
            get(api::ledgers::list_branches).post(api::ledgers::create_branch),
        )
        .route(
            "/api/ledgers/{ledger_id}/branches/{branch}",
            delete(api::ledgers::delete_branch),
        )
        .route(
            "/api/ledgers/{ledger_id}/branches/{branch}/files",
            get(api::ledgers::get_branch_files).post(api::ledgers::write_branch_file),
        )
        .route(
            "/api/ledgers/{ledger_id}/branches/{branch}/diff",
            get(api::ledgers::get_branch_diff),
        )
        .route(
            "/api/ledgers/{ledger_id}/branches/{branch}/proposal",
            put(api::ledgers::put_branch_proposal),
        )
        .route(
            "/api/ledgers/{ledger_id}/branches/{branch}/preview",
            post(api::ledgers::preview_branch_merge),
        )
        .route(
            "/api/ledgers/{ledger_id}/branches/{branch}/merge",
            post(api::ledgers::confirm_and_merge_branch),
        )
        .route("/api/sources", get(api::ledgers::list_sources))
        .route(
            "/api/sources/mounts",
            get(api::ledgers::list_source_mounts).post(api::ledgers::add_source_mount),
        )
        .route(
            "/api/sources/mounts/{alias}",
            delete(api::ledgers::remove_source_mount),
        )
        .route("/api/sources/context", get(api::ledgers::get_source_context))
        .route("/api/sessions", get(api::sessions::list_sessions))
        .route(
            "/api/sessions/{session_id}",
            get(api::sessions::get_session_transcript).delete(api::sessions::delete_session),
        )
        .route(
            "/api/sessions/{session_id}/restore",
            post(api::sessions::restore_session_transcript),
        )
        .route("/api/sessions/compact", post(api::sessions::compact_session))
        .route(
            "/api/attachments",
            post(api::attachments::upload_attachment)
                .layer(DefaultBodyLimit::max(MAX_ATTACHMENT_BYTES)),
        )
        .route(
            "/api/attachments/{id}",
            get(api::attachments::get_attachment),
        )
        .layer(middleware::from_fn(local_cors_middleware))
        .with_state(state)
}

/// Strictly permits loopback dev servers and desktop webview origins; never returns `*`.
pub fn is_allowed_local_origin(origin: &str) -> bool {
    let Ok(parsed) = url::Url::parse(origin) else {
        return false;
    };
    match parsed.scheme() {
        "tauri" => parsed.host_str() == Some("localhost"),
        "http" | "https" => matches!(
            parsed.host_str(),
            Some("localhost" | "127.0.0.1" | "[::1]" | "tauri.localhost")
        ),
        _ => false,
    }
}

async fn local_cors_middleware(req: Request, next: Next) -> Response {
    let allowed_origin = req
        .headers()
        .get(header::ORIGIN)
        .and_then(|v| v.to_str().ok())
        .filter(|origin| is_allowed_local_origin(origin))
        .and_then(|origin| HeaderValue::from_str(origin).ok());

    if req.method() == Method::OPTIONS
        && let Some(origin_hdr) = allowed_origin
    {
        let mut resp = StatusCode::NO_CONTENT.into_response();
        let headers = resp.headers_mut();
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin_hdr);
        headers.append(header::VARY, HeaderValue::from_static("Origin"));
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, PUT, DELETE, OPTIONS"),
        );
        headers.insert(
            header::ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("content-type, authorization"),
        );
        headers.insert(
            header::ACCESS_CONTROL_MAX_AGE,
            HeaderValue::from_static("600"),
        );
        return resp;
    }

    let mut resp = next.run(req).await;
    if let Some(origin_hdr) = allowed_origin {
        let headers = resp.headers_mut();
        headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin_hdr);
        headers.append(header::VARY, HeaderValue::from_static("Origin"));
        headers.insert(
            header::ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static(SESSION_ID_HEADER),
        );
    }
    resp
}

#[derive(Debug, Serialize)]
struct HealthResponse {
    ok: bool,
    abi_version: &'static str,
    provider: String,
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    base_url: Option<String>,
    mcp_enabled: bool,
    data_dir_configured: bool,
    source_dir_configured: bool,
}

async fn health(State(state): State<Arc<DaemonState>>) -> Json<HealthResponse> {
    let cfg = state.current_config();
    let provider = state.current_provider();
    Json(HealthResponse {
        ok: true,
        abi_version: luoyin_ledger::KERNEL_ABI_VERSION,
        provider: provider.name().to_string(),
        model: cfg.provider.model().to_string(),
        base_url: cfg.provider.base_url().map(ToOwned::to_owned),
        mcp_enabled: luoyin_runtime::MCP_ENABLED,
        data_dir_configured: cfg.data_dir.is_some(),
        source_dir_configured: cfg.source_dir.is_some(),
    })
}

#[derive(Debug, Deserialize, Default)]
struct ResetRequest {
    #[serde(default)]
    ledger_id: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Debug, Serialize)]
struct ResetResponse {
    ok: bool,
}

async fn reset(
    State(state): State<Arc<DaemonState>>,
    body: Option<Json<ResetRequest>>,
) -> Json<ResetResponse> {
    let req = body.map(|b| b.0).unwrap_or_default();
    state.engine.reset_session(
        req.ledger_id.as_deref(),
        req.branch.as_deref(),
        req.session_id.as_deref(),
    );
    Json(ResetResponse { ok: true })
}

#[derive(Debug, Deserialize, Default)]
struct ChatAttachmentInput {
    id: String,
    #[serde(default)]
    filename: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatTurnRequest {
    #[serde(default)]
    message: String,
    #[serde(default)]
    ledger_id: Option<String>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    enable_tools: Option<bool>,
    #[serde(default)]
    attachments: Vec<ChatAttachmentInput>,
    #[serde(default)]
    reasoning_effort: Option<ReasoningEffort>,
}

async fn chat(State(state): State<Arc<DaemonState>>, Json(req): Json<ChatTurnRequest>) -> Response {
    let input = ChatTurnInput {
        message: req.message,
        ledger_id: req.ledger_id,
        branch: req.branch,
        session_id: req.session_id,
        enable_tools: req.enable_tools,
        attachments: req
            .attachments
            .into_iter()
            .map(|a| ChatAttachmentRefInput {
                id: a.id,
                filename: a.filename,
            })
            .collect(),
        reasoning_effort: req.reasoning_effort,
    };

    let started = match state.engine.start_chat_turn(input) {
        Ok(s) => s,
        Err(err) => return api::map_daemon_error(err),
    };

    let stream = build_sse_stream(
        Arc::clone(&state.engine),
        started.session_key,
        started.turn_id,
        started.cancel,
        started.rx,
    );
    let mut response = Sse::new(stream).into_response();
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response.headers_mut().insert(
        HeaderName::from_static("x-accel-buffering"),
        HeaderValue::from_static("no"),
    );
    if !started.session_id.is_empty()
        && let Ok(val) = HeaderValue::from_str(&started.session_id)
    {
        response
            .headers_mut()
            .insert(HeaderName::from_static(SESSION_ID_HEADER), val);
    }
    response
}

struct ChatSseState {
    cancel: CancellationToken,
    rx: mpsc::Receiver<StreamEvent>,
    finished: bool,
    drop_guard: StreamDropGuard,
}

fn build_sse_stream(
    engine: Arc<DaemonEngine>,
    session_key: String,
    turn_id: u64,
    cancel: CancellationToken,
    rx: mpsc::Receiver<StreamEvent>,
) -> impl futures::Stream<Item = Result<Event, Infallible>> + Send + 'static {
    let init = ChatSseState {
        cancel: cancel.clone(),
        rx,
        finished: false,
        drop_guard: StreamDropGuard {
            engine,
            session_key,
            turn_id,
            cancel,
            terminal_seen: false,
        },
    };

    stream::unfold(init, |mut st| async move {
        if st.finished {
            return None;
        }

        let ev = tokio::select! {
            biased;
            _ = st.cancel.cancelled() => return None,
            maybe_ev = st.rx.recv() => match maybe_ev {
                Some(ev) => ev,
                None => StreamEvent::Error {
                    message: "响应流在未收到 Done/Error/Interrupted 终结事件前意外关闭"
                        .to_string(),
                },
            }
        };

        // Secondary post-select check: suppress any buffered delta racing with cancellation.
        if st.cancel.is_cancelled() {
            return None;
        }

        if ev.is_terminal() {
            st.finished = true;
            st.drop_guard.terminal_seen = true;
        }

        let json = match serde_json::to_string(&ev) {
            Ok(payload) => payload,
            Err(err) => {
                tracing::error!(error = %err, "failed to serialize StreamEvent");
                return None;
            }
        };

        Some((Ok::<Event, Infallible>(Event::default().data(json)), st))
    })
}
