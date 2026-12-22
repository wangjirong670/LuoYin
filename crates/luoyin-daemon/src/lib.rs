//! `luoyin-daemon`: Layer 3 headless HTTP/SSE syscall daemon (`luoyind`) and reusable
//! Axum router (`build_router`).
//!
//! Architecture boundaries:
//! - Exposes pure JSON/SSE `/api/*` syscalls (`/api/ledgers/*`, `/api/chat`, `/api/sessions/*`,
//!   `/api/sources/*`, `/api/attachments/*`, `/api/operator`).
//! - Ring 0 `MainGate` is strictly invoked by human confirm-and-merge HTTP endpoints and NEVER
//!   enters `ToolContext` or LLM-callable `/api/chat` tool execution paths.
//! - Downstream distributions compose custom deterministic evaluators (`CheckEvaluator`) and
//!   LSM-style restrict-only `GatePolicy` hooks via `DaemonEngine::with_extensions` and mount
//!   additional routes onto `build_router`.

pub mod api;
pub mod config;
pub mod engine;
pub mod error;
pub mod provider_profiles;
pub mod server;

use std::io::{self, Write};
use std::sync::Arc;

use tokio::net::TcpListener;

/// Re-exported ledger ABI version exposed by this daemon.
pub const LEDGER_ABI_VERSION: &str = luoyin_runtime::LEDGER_ABI_VERSION;

pub use config::{
    CliProviderKind, CliReasoningEffort, DEFAULT_DAEMON_HOST, DEFAULT_DAEMON_PORT, DaemonCli,
    DaemonCommand, DaemonConfig, DaemonProviderSpec, ServeArgs,
};
pub use engine::{
    BranchFileContent, BranchFilesSnapshot, BranchPreviewResult, ChatAttachmentRefInput,
    ChatTurnInput, CompactSessionResult, DaemonEngine, DualTimelineResult, EchoMockProvider,
    LedgerDetail, LedgerSummary, MainExportResult, MergeBranchInput, OperatorInstructionsView,
    PluginSummary, RestoredSession, SaveProposalInput, SourceListResult, SourceMountEntry,
    SourceMountsOverview, StartedChatTurn, UpdateOperatorInstructionsResult, WorkspaceStatus, build_provider_from_spec,
    build_session_key, parse_compact_command,
};
pub use error::DaemonError;
pub use luoyin_runtime::ToolPolicy;
pub use provider_profiles::{
    PROVIDER_PROFILES_FILENAME, ProbeProviderInput, ProviderConfigView, ProviderProfilesSnapshot,
    UpdateProviderConfigInput, UpsertProviderProfileInput, mask_api_key,
};
pub use server::{DaemonState, SESSION_ID_HEADER, build_router, is_allowed_local_origin};

/// Start serving the headless HTTP/SSE daemon on the configured `host:port` (supporting `--port 0`).
///
/// Prints an explicit machine-readable handshake line (`luoyind listening on http://<addr>`)
/// to stdout and flushes immediately so parent launchers can discover ephemeral ports.
pub async fn run_serve(config: DaemonConfig) -> Result<(), String> {
    let bind_addr = config.bind_addr()?;
    let provider = build_provider_from_spec(&config.provider).map_err(|e| e.to_string())?;
    let engine = DaemonEngine::new(config.clone(), provider);
    engine.reload_mcp().await;

    let listener = TcpListener::bind(bind_addr).await.map_err(|err| {
        if err.kind() == io::ErrorKind::AddrInUse {
            format!("监听地址 {bind_addr} 已被占用，请更换 --port 参数")
        } else {
            format!("绑定监听地址 {bind_addr} 失败: {err}")
        }
    })?;
    let actual_addr = listener
        .local_addr()
        .map_err(|err| format!("获取实际监听地址失败: {err}"))?;
    let startup_url = format!("http://{actual_addr}");

    let state = DaemonState::from_engine(Arc::clone(&engine));
    let router = build_router(state);

    println!("luoyind listening on {startup_url}");
    let _ = io::stdout().flush();

    tracing::info!(
        url = %startup_url,
        abi = %LEDGER_ABI_VERSION,
        provider = %engine.current_provider().name(),
        model = %config.provider.model(),
        mcp_enabled = luoyin_runtime::MCP_ENABLED,
        "luoyind v{} started",
        env!("CARGO_PKG_VERSION")
    );

    let serve_result = axum::serve(listener, router)
        .with_graceful_shutdown(shutdown_signal())
        .await;

    engine.shutdown_mcp().await;
    serve_result.map_err(|err| format!("服务运行异常退出: {err}"))
}

async fn shutdown_signal() {
    if let Err(err) = tokio::signal::ctrl_c().await {
        tracing::warn!(error = %err, "failed to listen for ctrl_c shutdown signal");
    }
}
