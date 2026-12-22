use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};

use chrono::{SecondsFormat, Utc};
use futures::future::BoxFuture;
use luoyin_ledger::{
    BranchDiffAgainstMain, BranchFileOp, BranchInfo, CheckSpec, CompositeCheckEvaluator,
    ConfirmMergeOutcome, ConfirmMergeRequest, CustomCheckHandler, GatePolicy, LedgerRepo,
    LiveSourceSha256, MainCommitSummary, MainMonotonicityStatus, MergePreview, MergeProposalDraft,
    NoopPolicy, PostingKind, ReadLinesResult, SourceError, SourceRoot, TimelineEntry, VerifyReport,
    validate_mount_alias,
};
use luoyin_runtime::tools::optional::PluginAuthorTool;
use luoyin_runtime::{
    ActiveLedgerBinding, AgentRuntime, AgentTranscriptTarget, AttachmentRef, AttachmentStore,
    ChatMessage, ChatRequestOptions, FinishReason, LoadedTranscript, PluginRegistry, Provider,
    ProviderKind, ProviderProbeResult, ReasoningEffort, Role, StreamEvent, TokenUsage, Tool,
    ToolContext, ToolDefinitionSpec, ToolPolicy, ToolRegistry, TranscriptRecord, TranscriptStore,
    build_provider, compact_history_deterministic, probe_models,
};
use serde::Serialize;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::config::{DaemonConfig, DaemonProviderSpec};
use crate::error::DaemonError;
use crate::provider_profiles::{
    ProbeProviderInput, ProviderConfigView, ProviderProfileRecord, ProviderProfilesSnapshot,
    UpdateProviderConfigInput, UpsertProviderProfileInput, default_base_url, is_valid_profile_id,
    load_profiles_readonly, save_profiles_file, spec_from_fields, view_from_spec,
};

pub const DEFAULT_SESSION_KEY: &str = "default";

/// Build a canonical, isolated key for a `(ledger_id, branch, session_id)` slot.
pub fn build_session_key(
    ledger_id: Option<&str>,
    branch: Option<&str>,
    session_id: &str,
) -> String {
    let lid = ledger_id.unwrap_or("-");
    let br = branch.unwrap_or("-");
    format!("{lid}::{br}::{session_id}")
}

/// Best-effort OS username for default `Confirmed-By` suggestions.
pub fn current_os_username() -> String {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "operator".to_string())
}

/// Parse `/compact` or `/compact <focus instruction>` user slash input.
pub fn parse_compact_command(raw: &str) -> Option<Option<&str>> {
    let trimmed = raw.trim();
    if trimmed == "/compact" {
        return Some(None);
    }
    trimmed
        .strip_prefix("/compact ")
        .map(|rest| {
            let focus = rest.trim();
            if focus.is_empty() { None } else { Some(focus) }
        })
}

/// Offline echo provider used when `luoyind serve --provider mock` starts without custom scripts.
#[derive(Debug, Default)]
pub struct EchoMockProvider;

impl Provider for EchoMockProvider {
    fn name(&self) -> &'static str {
        "mock"
    }

    fn stream_chat<'a>(
        &'a self,
        messages: Vec<ChatMessage>,
        _tools: Vec<ToolDefinitionSpec>,
        _options: ChatRequestOptions,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            if cancel.is_cancelled() {
                let _ = tx
                    .send(StreamEvent::Interrupted {
                        reason: "会话已取消".to_string(),
                    })
                    .await;
                return;
            }
            let reply = messages
                .iter()
                .rev()
                .find(|m| m.role == Role::User)
                .map(|m| format!("[mock] {}", m.content))
                .unwrap_or_else(|| "[mock] ok".to_string());
            let _ = tx.send(StreamEvent::ContentDelta { text: reply }).await;
            let _ = tx
                .send(StreamEvent::Done {
                    finish_reason: FinishReason::Stop,
                })
                .await;
        })
    }
}

/// Build the configured [`Provider`] from [`DaemonProviderSpec`].
pub fn build_provider_from_spec(spec: &DaemonProviderSpec) -> Result<Arc<dyn Provider>, DaemonError> {
    match spec {
        DaemonProviderSpec::Mock { .. } => Ok(Arc::new(EchoMockProvider)),
        DaemonProviderSpec::Remote(cfg) => {
            build_provider(cfg.clone()).map_err(DaemonError::ProviderBuild)
        }
    }
}

/// Read-only summary of a ledger repository under `<data_dir>/ledgers/`.
#[derive(Debug, Clone, Serialize)]
pub struct LedgerSummary {
    pub ledger_id: String,
    pub name: String,
    pub main_head: String,
    pub branch_count: usize,
    pub stale_lock_count: usize,
    pub main_monotonicity: MainMonotonicityStatus,
}

/// Detailed view of a single ledger repository.
#[derive(Debug, Clone, Serialize)]
pub struct LedgerDetail {
    pub ledger_id: String,
    pub name: String,
    pub main_head: String,
    pub branches: Vec<BranchInfo>,
    pub main_history: Vec<MainCommitSummary>,
    pub stale_locks: Vec<luoyin_ledger::StaleLockFile>,
    pub main_monotonicity: MainMonotonicityStatus,
}

/// UTF-8 or base64-flagged file entry returned for branch inspection.
#[derive(Debug, Clone, Serialize)]
pub struct BranchFileContent {
    pub path: String,
    pub bytes: usize,
    pub is_binary: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
}

/// Snapshot of files on a branch (or read-only `main`).
#[derive(Debug, Clone, Serialize)]
pub struct BranchFilesSnapshot {
    pub branch: String,
    pub head_oid: String,
    pub read_only: bool,
    pub files: Vec<BranchFileContent>,
    pub proposal_draft: Option<MergeProposalDraft>,
}

/// Outcome returned by `POST /api/ledgers/{id}/branches/{branch}/preview`.
#[derive(Debug, Clone, Serialize)]
pub struct BranchPreviewResult {
    pub preview: MergePreview,
    pub report: Option<VerifyReport>,
    pub proposal_draft: Option<MergeProposalDraft>,
    pub main_history: Vec<MainCommitSummary>,
    pub default_confirmed_by: String,
    pub default_occurred_at: String,
}

/// Input payload for saving a working branch merge-proposal draft (`.git/proposals/`).
#[derive(Debug, Clone)]
pub struct SaveProposalInput {
    pub kind: String,
    pub occurred_at: String,
    pub corrects_commit: Option<String>,
    pub summary: String,
    pub claims: Vec<CheckSpec>,
}

/// Input payload for Ring 0 human confirm-and-merge via `MainGate`.
#[derive(Debug, Clone)]
pub struct MergeBranchInput {
    pub expected_branch_head: String,
    pub expected_main_head: String,
    pub kind: String,
    pub occurred_at: String,
    pub corrects_commit: Option<String>,
    pub subject: String,
    pub body: Option<String>,
    pub confirmed_by: Option<String>,
    pub session_ref: Option<String>,
    pub extra_trailers: Vec<(String, String)>,
    pub acknowledge_unverified: bool,
    pub delete_branch: bool,
}

/// Markdown export of `refs/heads/main`.
#[derive(Debug, Clone, Serialize)]
pub struct MainExportResult {
    pub ledger_id: String,
    pub file_count: usize,
    pub filename: String,
    pub markdown: String,
}

/// Read-only dual-timeline response payload.
#[derive(Debug, Clone, Serialize)]
pub struct DualTimelineResult {
    pub ledger_id: String,
    pub event_timeline: Vec<TimelineEntry>,
    pub posting_timeline: Vec<TimelineEntry>,
}

/// Read-only listing of verifiable source files.
#[derive(Debug, Clone, Serialize)]
pub struct SourceListResult {
    pub ok: bool,
    pub configured: bool,
    pub root: Option<String>,
    pub files: Vec<String>,
}

/// Single named source mount description.
#[derive(Debug, Clone, Serialize)]
pub struct SourceMountEntry {
    pub alias: String,
    pub path: String,
    pub available: bool,
    pub file_count: usize,
}

/// Overview of primary, dynamic, and plugin source mounts.
#[derive(Debug, Clone, Serialize)]
pub struct SourceMountsOverview {
    pub primary_root: Option<String>,
    pub saved_mounts: Vec<SourceMountEntry>,
    pub plugin_mounts: Vec<SourceMountEntry>,
}

/// Read-only summary of a loaded `.claude-plugin`.
#[derive(Debug, Clone, Serialize)]
pub struct PluginSummary {
    pub name: String,
    pub version: Option<String>,
    pub description: Option<String>,
    pub skill_count: usize,
    pub has_sources: bool,
    pub has_mcp_config: bool,
}

/// Read-only status summary of the daemon workspace (NEVER creates directories).
#[derive(Debug, Clone, Serialize)]
pub struct WorkspaceStatus {
    pub ok: bool,
    pub abi_version: &'static str,
    pub mcp_enabled: bool,
    pub data_dir_configured: bool,
    pub source_dir_configured: bool,
    pub ledger_count: usize,
    pub plugins: Vec<PluginSummary>,
    pub plugin_diagnostics: Vec<luoyin_runtime::PluginDiagnostic>,
    pub mcp_tool_count: usize,
    pub mcp_warnings: Vec<String>,
}

/// Read-only view of operator preference file (`OPERATOR.md` or custom configured filename).
#[derive(Debug, Clone, Serialize)]
pub struct OperatorInstructionsView {
    pub ok: bool,
    pub enabled: bool,
    pub filename: Option<String>,
    pub path: Option<String>,
    pub exists: bool,
    pub content: String,
    pub snapshot_taken: bool,
}

/// Outcome of updating or clearing the operator preference file.
#[derive(Debug, Clone, Serialize)]
pub struct UpdateOperatorInstructionsResult {
    pub path: String,
    pub exists: bool,
    pub cleared: bool,
    pub bytes: usize,
    pub requires_new_session: bool,
}

/// Outcome of restoring a saved out-of-repo JSONL session into active memory.
#[derive(Debug, Clone)]
pub struct RestoredSession {
    pub session_id: String,
    pub loaded: LoadedTranscript,
}

/// Outcome of explicit compaction.
#[derive(Debug, Clone, Serialize)]
pub struct CompactSessionResult {
    pub compacted: bool,
    pub epoch: u64,
    pub folded_messages: usize,
    pub kept_messages: usize,
    pub summary: String,
    pub message: Option<String>,
    /// Non-fatal warning if appending `CompactionBoundary` to out-of-repo JSONL failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transcript_warning: Option<String>,
}

/// Input reference to an uploaded attachment for `/api/chat`.
#[derive(Debug, Clone)]
pub struct ChatAttachmentRefInput {
    pub id: String,
    pub filename: Option<String>,
}

/// Input parameters to initiate one streaming chat turn.
#[derive(Debug, Clone)]
pub struct ChatTurnInput {
    pub message: String,
    pub ledger_id: Option<String>,
    pub branch: Option<String>,
    pub session_id: Option<String>,
    pub enable_tools: Option<bool>,
    pub attachments: Vec<ChatAttachmentRefInput>,
    pub reasoning_effort: Option<ReasoningEffort>,
}

/// Handle returned once a chat turn has acquired its session lock and spawned.
pub struct StartedChatTurn {
    pub session_key: String,
    pub session_id: String,
    pub turn_id: u64,
    pub cancel: CancellationToken,
    pub rx: mpsc::Receiver<StreamEvent>,
}

struct ActiveTurn {
    id: u64,
    cancel: CancellationToken,
}

#[derive(Default)]
struct SessionSlot {
    history: Vec<ChatMessage>,
    active_turn: Option<ActiveTurn>,
    session_epoch: u64,
    compaction_epoch: u64,
    last_usage: Option<TokenUsage>,
    /// Byte-stable Prompt Cache prefix captured once on the first turn of this session.
    /// Modifying `OPERATOR.md` on disk never mutates an already-started session's prefix.
    static_system_prompt: Option<String>,
}

#[derive(Default)]
struct SessionStore {
    by_key: HashMap<String, SessionSlot>,
}

/// RAII guard inside the spawned turn task so even a panic releases the session lock immediately.
struct TurnReleaseGuard {
    engine: Arc<DaemonEngine>,
    session_key: String,
    turn_id: u64,
    released: bool,
}

impl TurnReleaseGuard {
    fn mark_released(&mut self) {
        self.released = true;
    }
}

impl Drop for TurnReleaseGuard {
    fn drop(&mut self) {
        if !self.released {
            self.engine.release_turn(&self.session_key, self.turn_id);
        }
    }
}

/// Transport-agnostic orchestration engine backing `luoyin-daemon`.
///
/// Enforces every kernel invariant:
/// - Ring 0 `MainGate` is NEVER exposed to `ToolContext` or `ToolRegistry`.
/// - Kernel extension slots (`custom_evaluators` + restrict-only `gate_policy`) are
///   consistently applied across preview, verification, and confirm-and-merge.
/// - Per-session exclusive turn locks, RAII drop guards, and epoch isolation prevent races.
pub struct DaemonEngine {
    runtime: RwLock<(DaemonConfig, Arc<dyn Provider>)>,
    subagent_providers: RwLock<BTreeMap<String, Arc<dyn Provider>>>,
    active_profile_id: RwLock<Option<String>>,
    profiles_io_lock: Mutex<()>,
    sessions: Mutex<SessionStore>,
    next_turn_id: AtomicU64,
    extra_source_mounts: RwLock<BTreeMap<String, PathBuf>>,
    custom_evaluators: RwLock<Vec<(String, Arc<dyn CustomCheckHandler>)>>,
    gate_policy: RwLock<Arc<dyn GatePolicy>>,
    extra_tools: RwLock<Vec<Arc<dyn Tool>>>,
    tool_policy: Option<Arc<dyn ToolPolicy>>,
    #[cfg(feature = "mcp")]
    mcp_tools: RwLock<Arc<Vec<Arc<luoyin_runtime::McpProxyTool>>>>,
    #[cfg(feature = "mcp")]
    mcp_manager: RwLock<Option<luoyin_runtime::McpManager>>,
    mcp_warnings: RwLock<Vec<String>>,
}

impl DaemonEngine {
    /// Create a new [`DaemonEngine`] with default `NoopPolicy` and no extra evaluators/tools.
    pub fn new(config: DaemonConfig, provider: Arc<dyn Provider>) -> Arc<Self> {
        Self::with_extensions(
            config,
            provider,
            Vec::new(),
            Arc::new(NoopPolicy),
            Vec::new(),
        )
    }

    /// Create a new [`DaemonEngine`] with downstream Kernel slots pre-mounted:
    /// - `custom_evaluators`: deterministic synchronous `CheckSpec::Custom` evaluators;
    /// - `gate_policy`: LSM-style restrict-only `GatePolicy` hook;
    /// - `extra_tools`: optional downstream tools (NEVER carrying `MainGate`).
    pub fn with_extensions(
        config: DaemonConfig,
        provider: Arc<dyn Provider>,
        custom_evaluators: Vec<(String, Arc<dyn CustomCheckHandler>)>,
        gate_policy: Arc<dyn GatePolicy>,
        extra_tools: Vec<Arc<dyn Tool>>,
    ) -> Arc<Self> {
        Self::with_extensions_and_tool_policy(
            config,
            provider,
            custom_evaluators,
            gate_policy,
            extra_tools,
            None,
        )
    }

    /// Same extension slots as [`Self::with_extensions`], plus an optional
    /// host-supplied restrict-only [`ToolPolicy`]. The policy is applied to
    /// the model-visible tool registry before each turn; it cannot add tools
    /// or override any kernel verification/permission invariant.
    pub fn with_extensions_and_tool_policy(
        config: DaemonConfig,
        provider: Arc<dyn Provider>,
        custom_evaluators: Vec<(String, Arc<dyn CustomCheckHandler>)>,
        gate_policy: Arc<dyn GatePolicy>,
        extra_tools: Vec<Arc<dyn Tool>>,
        tool_policy: Option<Arc<dyn ToolPolicy>>,
    ) -> Arc<Self> {
        Arc::new(Self {
            runtime: RwLock::new((config, provider)),
            subagent_providers: RwLock::new(BTreeMap::new()),
            active_profile_id: RwLock::new(None),
            profiles_io_lock: Mutex::new(()),
            sessions: Mutex::new(SessionStore::default()),
            next_turn_id: AtomicU64::new(1),
            extra_source_mounts: RwLock::new(BTreeMap::new()),
            custom_evaluators: RwLock::new(custom_evaluators),
            gate_policy: RwLock::new(gate_policy),
            extra_tools: RwLock::new(extra_tools),
            tool_policy,
            #[cfg(feature = "mcp")]
            mcp_tools: RwLock::new(Arc::new(Vec::new())),
            #[cfg(feature = "mcp")]
            mcp_manager: RwLock::new(None),
            mcp_warnings: RwLock::new(Vec::new()),
        })
    }

    /// Register an additional deterministic `CustomCheckHandler` into Slot 1.
    pub fn register_custom_evaluator(
        &self,
        name: impl Into<String>,
        handler: Arc<dyn CustomCheckHandler>,
    ) {
        let mut guard = self
            .custom_evaluators
            .write()
            .unwrap_or_else(|p| p.into_inner());
        guard.push((name.into(), handler));
    }

    /// Replace the active LSM-style restrict-only `GatePolicy` in Slot 2.
    pub fn set_gate_policy(&self, policy: Arc<dyn GatePolicy>) {
        let mut guard = self.gate_policy.write().unwrap_or_else(|p| p.into_inner());
        *guard = policy;
    }

    /// Register an additional downstream tool (Ring 3 / ReadOnly only).
    pub fn register_extra_tool(&self, tool: Arc<dyn Tool>) {
        let mut guard = self.extra_tools.write().unwrap_or_else(|p| p.into_inner());
        guard.push(tool);
    }

    pub fn current_config(&self) -> DaemonConfig {
        self.runtime
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .0
            .clone()
    }

    pub fn current_provider(&self) -> Arc<dyn Provider> {
        Arc::clone(&self.runtime.read().unwrap_or_else(|p| p.into_inner()).1)
    }

    pub fn update_provider(&self, config: DaemonConfig, provider: Arc<dyn Provider>) {
        let mut guard = self.runtime.write().unwrap_or_else(|p| p.into_inner());
        *guard = (config, provider);
    }

    /// Replace the explicit downstream `subagent` model-alias -> `Provider` map.
    ///
    /// Explicit registrations always take precedence over saved local profiles with the same ID.
    pub fn set_subagent_providers(&self, providers: BTreeMap<String, Arc<dyn Provider>>) {
        let mut guard = self
            .subagent_providers
            .write()
            .unwrap_or_else(|p| p.into_inner());
        *guard = providers;
    }

    /// Register or overwrite a single explicit `subagent` model alias.
    pub fn register_subagent_provider(
        &self,
        alias: impl Into<String>,
        provider: Arc<dyn Provider>,
    ) {
        let key = alias.into();
        let trimmed = key.trim();
        if trimmed.is_empty() {
            return;
        }
        let mut guard = self
            .subagent_providers
            .write()
            .unwrap_or_else(|p| p.into_inner());
        guard.insert(trimmed.to_string(), provider);
    }

    /// Resolve effective `subagent` model-alias providers:
    /// saved local profiles (by `profile_id`) merged with explicit registrations (explicit wins).
    pub fn resolve_subagent_providers(&self) -> BTreeMap<String, Arc<dyn Provider>> {
        let mut merged = BTreeMap::new();
        let cfg = self.current_config();
        if let Ok(file) = load_profiles_readonly(cfg.data_dir.as_deref()) {
            for (profile_id, rec) in file.profiles {
                if let Ok(spec) = rec.to_provider_spec()
                    && let Ok(provider) = build_provider_from_spec(&spec)
                {
                    merged.insert(profile_id, provider);
                }
            }
        }
        let explicit = self
            .subagent_providers
            .read()
            .unwrap_or_else(|p| p.into_inner());
        for (alias, provider) in explicit.iter() {
            merged.insert(alias.clone(), Arc::clone(provider));
        }
        merged
    }

    /// Return a redacted snapshot of the currently active provider configuration.
    ///
    /// Strictly read-only: NEVER creates `<data_dir>` or any file.
    pub fn provider_config_view(&self) -> ProviderConfigView {
        let cfg = self.current_config();
        let active_id = self
            .active_profile_id
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let label = active_id.as_deref().and_then(|id| {
            load_profiles_readonly(cfg.data_dir.as_deref())
                .ok()
                .and_then(|f| f.profiles.get(id).and_then(|r| r.label.clone()))
        });
        view_from_spec(
            &cfg.provider,
            active_id,
            label,
            cfg.agent.reasoning_effort,
        )
    }

    /// Hot-switch the active runtime provider without disrupting any in-flight chat turn.
    ///
    /// Omitting or blanking `api_key` preserves the previous active remote key unless
    /// `clear_api_key == true`.
    pub fn update_active_provider_config(
        &self,
        input: UpdateProviderConfigInput,
    ) -> Result<ProviderConfigView, DaemonError> {
        let current_cfg = self.current_config();
        let resolved_key = if input.clear_api_key {
            String::new()
        } else if let Some(k) = input.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            k.to_string()
        } else {
            current_cfg
                .provider
                .api_key()
                .unwrap_or_default()
                .to_string()
        };

        let model_str = input
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| current_cfg.provider.model());

        let base_url_opt = input
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                if input.kind == current_cfg.provider.kind() {
                    current_cfg.provider.base_url()
                } else {
                    None
                }
            });

        let max_tokens = input.max_tokens.or_else(|| current_cfg.provider.max_tokens());
        let anthropic_version = input
            .anthropic_version
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| current_cfg.provider.anthropic_version());

        let new_spec = spec_from_fields(
            input.kind,
            base_url_opt,
            &resolved_key,
            model_str,
            max_tokens,
            anthropic_version,
        )?;
        let new_provider = build_provider_from_spec(&new_spec)?;

        let mut next_cfg = current_cfg;
        next_cfg.provider = new_spec;
        if input.reasoning_effort.is_some() {
            next_cfg.agent.reasoning_effort = input.reasoning_effort;
        }
        let view = view_from_spec(
            &next_cfg.provider,
            None,
            None,
            next_cfg.agent.reasoning_effort,
        );
        self.update_provider(next_cfg, new_provider);
        {
            let mut active = self
                .active_profile_id
                .write()
                .unwrap_or_else(|p| p.into_inner());
            *active = None;
        }
        Ok(view)
    }

    /// Probe upstream provider connectivity and available models (5s timeout, no secret echo).
    pub async fn probe_provider(
        &self,
        input: ProbeProviderInput,
    ) -> Result<ProviderProbeResult, DaemonError> {
        let cfg = self.current_config();

        if let Some(pid) = input
            .profile_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            if !is_valid_profile_id(pid) {
                return Err(DaemonError::InvalidInput {
                    code: "invalid_profile_id",
                    message: format!("无效的 profile_id '{pid}'"),
                });
            }
            let file = load_profiles_readonly(cfg.data_dir.as_deref())?;
            let rec = file.profiles.get(pid).ok_or_else(|| DaemonError::NotFound {
                code: "provider_profile_not_found",
                message: format!("未找到 Provider Profile '{pid}'"),
            })?;
            let kind = input.kind.unwrap_or(rec.kind);
            let base_url = input
                .base_url
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| rec.base_url.clone())
                .or_else(|| default_base_url(kind).map(ToOwned::to_owned));
            let api_key = input
                .api_key
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| rec.api_key.clone());
            let target_model = input
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&rec.model);
            return Ok(
                probe_models(kind, base_url.as_deref(), Some(&api_key), Some(target_model)).await,
            );
        }

        let kind = input.kind.unwrap_or_else(|| cfg.provider.kind());
        let active_base = cfg.provider.base_url();
        let resolved_base = input
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                if kind == cfg.provider.kind() {
                    active_base
                } else {
                    None
                }
            })
            .or_else(|| default_base_url(kind));

        let same_host_as_active = kind == cfg.provider.kind()
            && resolved_base.map(|b| b.trim_end_matches('/'))
                == active_base.map(|b| b.trim_end_matches('/'));

        let resolved_key = input
            .api_key
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                if same_host_as_active {
                    cfg.provider.api_key()
                } else {
                    None
                }
            });

        let target_model = input
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| Some(cfg.provider.model()));

        Ok(probe_models(kind, resolved_base, resolved_key, target_model).await)
    }

    /// List saved local provider profiles (redacted).
    ///
    /// Strictly read-only: NEVER creates `<data_dir>` or `provider_profiles.json`.
    pub fn list_provider_profiles(&self) -> Result<ProviderProfilesSnapshot, DaemonError> {
        let cfg = self.current_config();
        let file = load_profiles_readonly(cfg.data_dir.as_deref())?;
        let mem_active = self
            .active_profile_id
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let active_id = mem_active.or_else(|| {
            file.active_profile_id
                .clone()
                .filter(|id| file.profiles.contains_key(id))
        });
        let profiles = file
            .profiles
            .values()
            .map(|r| r.to_redacted_view(active_id.as_deref()))
            .collect();
        Ok(ProviderProfilesSnapshot {
            active_profile_id: active_id,
            profiles,
        })
    }

    /// Create or update one local provider profile under `<data_dir>/provider_profiles.json`.
    ///
    /// Preserves the existing `api_key` when omitted/blank unless `clear_api_key == true`.
    pub fn upsert_provider_profile(
        &self,
        profile_id: &str,
        input: UpsertProviderProfileInput,
    ) -> Result<ProviderConfigView, DaemonError> {
        let pid = profile_id.trim();
        if !is_valid_profile_id(pid) {
            return Err(DaemonError::InvalidInput {
                code: "invalid_profile_id",
                message: format!("无效的 profile_id '{profile_id}'（仅允许 1-64 位字母、数字、-、_、.）"),
            });
        }
        let data_dir = self.data_dir()?;
        let _io_guard = self
            .profiles_io_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());

        let mut file = load_profiles_readonly(Some(&data_dir))?;
        let existing = file.profiles.get(pid);

        let resolved_key = if input.clear_api_key {
            String::new()
        } else if let Some(k) = input.api_key.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            k.to_string()
        } else {
            existing.map(|e| e.api_key.clone()).unwrap_or_default()
        };

        let model_str = input
            .model
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| existing.map(|e| e.model.as_str()))
            .unwrap_or_else(|| if input.kind == ProviderKind::Mock { "mock" } else { "" });

        let base_url_opt = input
            .base_url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                if existing.is_some_and(|e| e.kind == input.kind) {
                    existing.and_then(|e| e.base_url.as_deref())
                } else {
                    None
                }
            });

        // Validate normalized spec before persisting.
        let normalized_spec = spec_from_fields(
            input.kind,
            base_url_opt,
            &resolved_key,
            model_str,
            input.max_tokens,
            input.anthropic_version.as_deref(),
        )?;

        let label = input
            .label
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| existing.and_then(|e| e.label.clone()));

        let record = ProviderProfileRecord {
            profile_id: pid.to_string(),
            label,
            kind: normalized_spec.kind(),
            base_url: normalized_spec.base_url().map(ToOwned::to_owned),
            api_key: if normalized_spec.kind() == ProviderKind::Mock {
                String::new()
            } else {
                resolved_key
            },
            model: normalized_spec.model().to_string(),
            max_tokens: normalized_spec.max_tokens(),
            anthropic_version: normalized_spec.anthropic_version().map(ToOwned::to_owned),
            reasoning_effort: input
                .reasoning_effort
                .or_else(|| existing.and_then(|e| e.reasoning_effort)),
        };

        file.profiles.insert(pid.to_string(), record.clone());
        save_profiles_file(&data_dir, &file)?;

        let active_id = self
            .active_profile_id
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        Ok(record.to_redacted_view(active_id.as_deref()))
    }

    /// Delete one saved local provider profile.
    pub fn delete_provider_profile(&self, profile_id: &str) -> Result<(), DaemonError> {
        let pid = profile_id.trim();
        if !is_valid_profile_id(pid) {
            return Err(DaemonError::InvalidInput {
                code: "invalid_profile_id",
                message: format!("无效的 profile_id '{profile_id}'"),
            });
        }
        let data_dir = self.data_dir()?;
        let _io_guard = self
            .profiles_io_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());

        let mut file = load_profiles_readonly(Some(&data_dir))?;
        if file.profiles.remove(pid).is_none() {
            return Err(DaemonError::NotFound {
                code: "provider_profile_not_found",
                message: format!("未找到 Provider Profile '{pid}'"),
            });
        }
        if file.active_profile_id.as_deref() == Some(pid) {
            file.active_profile_id = None;
        }
        save_profiles_file(&data_dir, &file)?;

        let mut active = self
            .active_profile_id
            .write()
            .unwrap_or_else(|p| p.into_inner());
        if active.as_deref() == Some(pid) {
            *active = None;
        }
        Ok(())
    }

    /// Activate a saved local provider profile and hot-switch the active runtime `Provider`.
    pub fn activate_provider_profile(
        &self,
        profile_id: &str,
    ) -> Result<ProviderConfigView, DaemonError> {
        let pid = profile_id.trim();
        if !is_valid_profile_id(pid) {
            return Err(DaemonError::InvalidInput {
                code: "invalid_profile_id",
                message: format!("无效的 profile_id '{profile_id}'"),
            });
        }
        let data_dir = self.data_dir()?;
        let _io_guard = self
            .profiles_io_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());

        let mut file = load_profiles_readonly(Some(&data_dir))?;
        let rec = file
            .profiles
            .get(pid)
            .cloned()
            .ok_or_else(|| DaemonError::NotFound {
                code: "provider_profile_not_found",
                message: format!("未找到 Provider Profile '{pid}'"),
            })?;

        let spec = rec.to_provider_spec()?;
        let provider = build_provider_from_spec(&spec)?;

        file.active_profile_id = Some(pid.to_string());
        save_profiles_file(&data_dir, &file)?;

        let mut next_cfg = self.current_config();
        next_cfg.provider = spec;
        if rec.reasoning_effort.is_some() {
            next_cfg.agent.reasoning_effort = rec.reasoning_effort;
        }
        self.update_provider(next_cfg, provider);
        {
            let mut active = self
                .active_profile_id
                .write()
                .unwrap_or_else(|p| p.into_inner());
            *active = Some(pid.to_string());
        }

        Ok(rec.to_redacted_view(Some(pid)))
    }

    /// Initialize or reload configured `.claude-plugin` and workspace (`<data_dir>/.mcp.json`) MCP
    /// servers (compiled only when `feature = "mcp"`).
    pub async fn reload_mcp(&self) {
        #[cfg(feature = "mcp")]
        {
            let cfg = self.current_config();
            let plugins = self.load_plugin_registry();
            let mut server_configs = Vec::new();
            let mut warnings = Vec::new();
            for (plugin_name, path) in plugins.mcp_config_paths() {
                match luoyin_runtime::parse_mcp_config_file(&path) {
                    Ok(cfgs) => {
                        for mut server in cfgs {
                            server.name = format!("{plugin_name}_{}", server.name);
                            server_configs.push(server);
                        }
                    }
                    Err(err) => {
                        warnings.push(format!("插件 '{plugin_name}' .mcp.json 解析失败: {err}"));
                    }
                }
            }
            if let Some(data_dir) = cfg.data_dir.as_deref() {
                let workspace_mcp = data_dir.join(".mcp.json");
                if workspace_mcp.is_file() {
                    match luoyin_runtime::parse_mcp_config_file(&workspace_mcp) {
                        Ok(cfgs) => server_configs.extend(cfgs),
                        Err(err) => {
                            warnings.push(format!("工作区 .mcp.json 解析失败: {err}"));
                        }
                    }
                }
            }
            let (manager, conn_warnings) = luoyin_runtime::McpManager::connect_all_with_data_dir(
                &server_configs,
                cfg.data_dir.as_deref(),
            )
            .await;
            warnings.extend(conn_warnings);
            let tools = manager.tools();
            {
                let mut t_guard = self.mcp_tools.write().unwrap_or_else(|p| p.into_inner());
                *t_guard = tools;
            }
            {
                let mut m_guard = self.mcp_manager.write().unwrap_or_else(|p| p.into_inner());
                *m_guard = Some(manager);
            }
            {
                let mut w_guard = self.mcp_warnings.write().unwrap_or_else(|p| p.into_inner());
                *w_guard = warnings;
            }
        }
        #[cfg(not(feature = "mcp"))]
        {
            let mut w_guard = self.mcp_warnings.write().unwrap_or_else(|p| p.into_inner());
            *w_guard = Vec::new();
        }
    }

    pub async fn shutdown_mcp(&self) {
        #[cfg(feature = "mcp")]
        {
            {
                let mut t_guard = self.mcp_tools.write().unwrap_or_else(|p| p.into_inner());
                *t_guard = Arc::new(Vec::new());
            }
            let mut m_guard = self.mcp_manager.write().unwrap_or_else(|p| p.into_inner());
            *m_guard = None;
        }
    }

    pub fn mcp_tool_count(&self) -> usize {
        #[cfg(feature = "mcp")]
        {
            self.mcp_tools
                .read()
                .unwrap_or_else(|p| p.into_inner())
                .len()
        }
        #[cfg(not(feature = "mcp"))]
        {
            0
        }
    }

    pub fn mcp_warnings(&self) -> Vec<String> {
        self.mcp_warnings
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    fn lock_sessions(&self) -> MutexGuard<'_, SessionStore> {
        self.sessions.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn history_snapshot(&self) -> Vec<ChatMessage> {
        self.lock_sessions()
            .by_key
            .get(DEFAULT_SESSION_KEY)
            .map(|s| s.history.clone())
            .unwrap_or_default()
    }

    /// Normalize optional `(ledger_id, branch)` scope identically to `start_chat_turn`:
    /// - resolves unique ledger UUID prefixes to their canonical UUID when available;
    /// - maps `"main"` or blank branch strings to `None`.
    fn normalize_session_scope(
        &self,
        ledger_id: Option<&str>,
        branch: Option<&str>,
    ) -> (Option<String>, Option<String>) {
        let canonical_lid = ledger_id
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|raw| {
                self.find_ledger_repo(raw)
                    .map(|(_, repo)| repo.ledger_id().to_string())
                    .unwrap_or_else(|_| raw.to_string())
            });
        let normalized_branch = branch
            .map(str::trim)
            .filter(|s| !s.is_empty() && *s != "main")
            .map(ToOwned::to_owned);
        (canonical_lid, normalized_branch)
    }

    fn resolve_session_key(
        &self,
        ledger_id: Option<&str>,
        branch: Option<&str>,
        session_id: Option<&str>,
    ) -> String {
        let (lid, br) = self.normalize_session_scope(ledger_id, branch);
        let sid = session_id.map(str::trim).filter(|s| !s.is_empty());
        match (lid.as_deref(), br.as_deref(), sid) {
            (None, None, None) => DEFAULT_SESSION_KEY.to_string(),
            (lid_opt, br_opt, sid_opt) => {
                build_session_key(lid_opt, br_opt, sid_opt.unwrap_or(DEFAULT_SESSION_KEY))
            }
        }
    }

    pub fn session_history_snapshot(
        &self,
        ledger_id: Option<&str>,
        branch: Option<&str>,
        session_id: &str,
    ) -> Vec<ChatMessage> {
        let key = self.resolve_session_key(ledger_id, branch, Some(session_id));
        self.lock_sessions()
            .by_key
            .get(&key)
            .map(|s| s.history.clone())
            .unwrap_or_default()
    }

    pub fn is_turn_active(&self) -> bool {
        self.lock_sessions()
            .by_key
            .values()
            .any(|s| s.active_turn.is_some())
    }

    pub fn session_epoch(&self) -> u64 {
        self.lock_sessions()
            .by_key
            .get(DEFAULT_SESSION_KEY)
            .map(|s| s.session_epoch)
            .unwrap_or(0)
    }

    pub fn release_turn(&self, session_key: &str, turn_id: u64) {
        let mut store = self.lock_sessions();
        if let Some(session) = store.by_key.get_mut(session_key)
            && session.active_turn.as_ref().is_some_and(|t| t.id == turn_id)
        {
            session.active_turn = None;
        }
    }

    fn commit_history_and_release(
        &self,
        session_key: &str,
        turn_id: u64,
        epoch: u64,
        history: Vec<ChatMessage>,
        usage: Option<TokenUsage>,
    ) {
        let mut store = self.lock_sessions();
        if let Some(session) = store.by_key.get_mut(session_key) {
            if session.session_epoch == epoch {
                session.history = history;
                if let Some(u) = usage {
                    session.last_usage = Some(u);
                }
            }
            if session.active_turn.as_ref().is_some_and(|t| t.id == turn_id) {
                session.active_turn = None;
            }
        }
    }

    fn commit_history_and_rebind(
        &self,
        old_session_key: &str,
        new_session_key: &str,
        turn_id: u64,
        epoch: u64,
        history: Vec<ChatMessage>,
        usage: Option<TokenUsage>,
    ) {
        let mut store = self.lock_sessions();
        let (stale, prefix_snap) = if let Some(old) = store.by_key.get_mut(old_session_key) {
            if old.active_turn.as_ref().is_some_and(|t| t.id == turn_id) {
                old.active_turn = None;
            }
            (old.session_epoch != epoch, old.static_system_prompt.clone())
        } else {
            (false, None)
        };
        if stale {
            return;
        }
        // Remove the superseded pre-rebind slot so subsequent lookups by `session_id`
        // never collide with an empty ghost slot.
        if old_session_key != new_session_key
            && store
                .by_key
                .get(old_session_key)
                .is_some_and(|s| s.active_turn.is_none())
        {
            store.by_key.remove(old_session_key);
        }
        let target = store
            .by_key
            .entry(new_session_key.to_string())
            .or_default();
        if target.active_turn.is_none() {
            target.history = history;
            if let Some(u) = usage {
                target.last_usage = Some(u);
            }
            if target.static_system_prompt.is_none() {
                target.static_system_prompt = prefix_snap;
            }
        }
    }

    pub fn reset_session(
        &self,
        ledger_id: Option<&str>,
        branch: Option<&str>,
        session_id: Option<&str>,
    ) {
        let key = self.resolve_session_key(ledger_id, branch, session_id);
        let mut store = self.lock_sessions();
        let slot = store.by_key.entry(key).or_default();
        if let Some(active) = slot.active_turn.take() {
            active.cancel.cancel();
        }
        slot.history.clear();
        slot.last_usage = None;
        slot.static_system_prompt = None;
        slot.compaction_epoch = 0;
        slot.session_epoch = slot.session_epoch.saturating_add(1);
    }

    // -------------------------------------------------------------------------
    // Directories, Plugins, Sources, Evaluator & Policy Builders
    // -------------------------------------------------------------------------

    pub fn data_dir(&self) -> Result<PathBuf, DaemonError> {
        self.current_config()
            .data_dir
            .ok_or(DaemonError::DataDirNotConfigured)
    }

    pub fn ledgers_root_dir(&self) -> Result<PathBuf, DaemonError> {
        Ok(self.data_dir()?.join("ledgers"))
    }

    pub fn plugins_dir(&self) -> Option<PathBuf> {
        self.current_config().data_dir.map(|d| d.join("plugins"))
    }

    pub fn transcript_store(&self) -> Result<TranscriptStore, DaemonError> {
        Ok(TranscriptStore::new(self.data_dir()?))
    }

    pub fn attachment_store(&self) -> Result<AttachmentStore, DaemonError> {
        Ok(AttachmentStore::new(self.data_dir()?))
    }

    pub fn load_plugin_registry(&self) -> PluginRegistry {
        let dir = self.plugins_dir();
        PluginRegistry::load(dir.as_deref())
    }

    pub fn open_source_root_with_plugins(
        &self,
        plugins: &PluginRegistry,
    ) -> Result<Option<SourceRoot>, DaemonError> {
        let cfg = self.current_config();
        let extra = self
            .extra_source_mounts
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let plugin_mounts = plugins.source_mounts().clone();
        SourceRoot::from_mounts_with_sources(cfg.source_dir.as_deref(), extra, plugin_mounts)
            .map_err(map_source_error)
    }

    pub fn open_source_root(&self) -> Result<Option<SourceRoot>, DaemonError> {
        let plugins = self.load_plugin_registry();
        self.open_source_root_with_plugins(&plugins)
    }

    fn build_evaluator(&self, source_root: Option<SourceRoot>) -> CompositeCheckEvaluator {
        let mut eval = CompositeCheckEvaluator::new(source_root);
        let customs = self
            .custom_evaluators
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        for (name, handler) in customs {
            eval.register_custom(name, ArcCustomHandler(handler));
        }
        eval
    }

    fn current_policy(&self) -> Arc<dyn GatePolicy> {
        Arc::clone(&self.gate_policy.read().unwrap_or_else(|p| p.into_inner()))
    }

    // -------------------------------------------------------------------------
    // Workspace Status & Operator Preferences (Read-Only Safe)
    // -------------------------------------------------------------------------

    /// Read-only workspace status snapshot. NEVER creates `ledgers/` or any other directory.
    pub fn workspace_status(&self) -> WorkspaceStatus {
        let cfg = self.current_config();
        let plugins = self.load_plugin_registry();
        let ledger_count = self.list_ledgers().map(|v| v.len()).unwrap_or(0);
        let plugin_summaries = plugins
            .plugins()
            .values()
            .map(|p| PluginSummary {
                name: p.manifest.name.clone(),
                version: p.manifest.version.clone(),
                description: p.manifest.description.clone(),
                skill_count: p.skills.len(),
                has_sources: p.has_sources,
                has_mcp_config: p.has_mcp,
            })
            .collect();
        WorkspaceStatus {
            ok: true,
            abi_version: luoyin_ledger::KERNEL_ABI_VERSION,
            mcp_enabled: luoyin_runtime::MCP_ENABLED,
            data_dir_configured: cfg.data_dir.is_some(),
            source_dir_configured: cfg.source_dir.is_some()
                || !self
                    .extra_source_mounts
                    .read()
                    .unwrap_or_else(|p| p.into_inner())
                    .is_empty(),
            ledger_count,
            plugins: plugin_summaries,
            plugin_diagnostics: plugins.diagnostics().to_vec(),
            mcp_tool_count: self.mcp_tool_count(),
            mcp_warnings: self.mcp_warnings(),
        }
    }

    pub fn read_operator_instructions(
        &self,
        ledger_id: Option<&str>,
        branch: Option<&str>,
        session_id: Option<&str>,
    ) -> OperatorInstructionsView {
        let cfg = self.current_config();
        let key = self.resolve_session_key(ledger_id, branch, session_id);
        let snapshot_taken = self
            .lock_sessions()
            .by_key
            .get(&key)
            .is_some_and(|s| s.static_system_prompt.is_some());

        let Some(filename) = cfg.profile.operator_filename.clone() else {
            return OperatorInstructionsView {
                ok: true,
                enabled: false,
                filename: None,
                path: None,
                exists: false,
                content: String::new(),
                snapshot_taken,
            };
        };

        let path = cfg.data_dir.as_ref().map(|d| d.join(&filename));
        let (exists, content) = match path.as_ref() {
            Some(p) if p.is_file() => (true, fs::read_to_string(p).unwrap_or_default()),
            _ => (false, String::new()),
        };

        OperatorInstructionsView {
            ok: true,
            enabled: true,
            filename: Some(filename),
            path: path.map(|p| p.display().to_string()),
            exists,
            content,
            snapshot_taken,
        }
    }

    pub fn write_operator_instructions(
        &self,
        content: &str,
    ) -> Result<UpdateOperatorInstructionsResult, DaemonError> {
        let cfg = self.current_config();
        let data_dir = cfg.data_dir.ok_or(DaemonError::DataDirNotConfigured)?;
        let Some(filename) = cfg.profile.operator_filename.as_deref() else {
            return Err(DaemonError::InvalidInput {
                code: "operator_file_disabled",
                message: "当前 RuntimeProfile 已禁用操作员偏好文件".to_string(),
            });
        };
        if filename.contains(['/', '\\', '\0']) || filename == "." || filename == ".." {
            return Err(DaemonError::InvalidInput {
                code: "invalid_operator_filename",
                message: format!("非法的操作员偏好文件名 '{filename}'"),
            });
        }

        fs::create_dir_all(&data_dir).map_err(|e| DaemonError::Io(e.to_string()))?;
        let target = data_dir.join(filename);
        let trimmed = content.trim();
        if trimmed.is_empty() {
            if target.exists() {
                fs::remove_file(&target).map_err(|e| DaemonError::Io(e.to_string()))?;
            }
            return Ok(UpdateOperatorInstructionsResult {
                path: target.display().to_string(),
                exists: false,
                cleared: true,
                bytes: 0,
                requires_new_session: true,
            });
        }

        fs::write(&target, content).map_err(|e| DaemonError::Io(e.to_string()))?;
        Ok(UpdateOperatorInstructionsResult {
            path: target.display().to_string(),
            exists: true,
            cleared: false,
            bytes: content.len(),
            requires_new_session: true,
        })
    }

    // -------------------------------------------------------------------------
    // Ledger & Branch Operations (Ring 3 Read/Write + Ring 0 MainGate)
    // -------------------------------------------------------------------------

    /// Read-only list of all ledgers under `<data_dir>/ledgers/`. NEVER creates directories.
    pub fn list_ledgers(&self) -> Result<Vec<LedgerSummary>, DaemonError> {
        let root = self.ledgers_root_dir()?;
        if !root.is_dir() {
            return Ok(Vec::new());
        }
        let actor = self.current_config().default_actor;
        let mut out = Vec::new();
        let entries = fs::read_dir(&root).map_err(|e| DaemonError::Io(e.to_string()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() || !path.join(".git").exists() {
                continue;
            }
            let Ok(repo) = LedgerRepo::open_with_actor(&path, actor.clone()) else {
                continue;
            };
            let name = entry.file_name().to_string_lossy().to_string();
            let main_head = repo
                .main_head_oid()
                .map(|o| o.to_string())
                .unwrap_or_default();
            let branch_count = repo.list_branches().map(|b| b.len()).unwrap_or(0);
            out.push(LedgerSummary {
                ledger_id: repo.ledger_id().to_string(),
                name,
                main_head,
                branch_count,
                stale_lock_count: repo.stale_lock_files().len(),
                main_monotonicity: repo.main_monotonicity().clone(),
            });
        }
        out.sort_by(|a, b| a.name.cmp(&b.name).then(a.ledger_id.cmp(&b.ledger_id)));
        Ok(out)
    }

    pub fn create_ledger(&self, name: &str) -> Result<LedgerSummary, DaemonError> {
        let clean = sanitize_ledger_dir_name(name).ok_or_else(|| DaemonError::InvalidInput {
            code: "invalid_ledger_name",
            message: "账本名称不能为空且不能包含路径穿越字符".to_string(),
        })?;
        let root = self.ledgers_root_dir()?;
        fs::create_dir_all(&root).map_err(|e| DaemonError::Io(e.to_string()))?;

        let mut dir_name = clean.clone();
        let mut candidate = root.join(&dir_name);
        if candidate.exists() {
            let suffix = &Uuid::new_v4().simple().to_string()[..6];
            dir_name = format!("{clean}-{suffix}");
            candidate = root.join(&dir_name);
        }

        let actor = self.current_config().default_actor;
        let repo = LedgerRepo::init_with_actor(&candidate, actor)?;
        let main_head = repo.main_head_oid()?.to_string();
        let branch_count = repo.list_branches()?.len();
        Ok(LedgerSummary {
            ledger_id: repo.ledger_id().to_string(),
            name: dir_name,
            main_head,
            branch_count,
            stale_lock_count: repo.stale_lock_files().len(),
            main_monotonicity: repo.main_monotonicity().clone(),
        })
    }

    /// Locate a ledger repository by full UUID or unique hex prefix (read-only; never creates dirs).
    pub fn find_ledger_repo(&self, id_or_prefix: &str) -> Result<(String, LedgerRepo), DaemonError> {
        let needle = id_or_prefix.trim();
        if !is_valid_ledger_id_query(needle) {
            return Err(DaemonError::InvalidInput {
                code: "invalid_ledger_id",
                message: format!("非法的 ledger_id 格式 '{id_or_prefix}'"),
            });
        }

        let root = self.ledgers_root_dir()?;
        if !root.is_dir() {
            return Err(DaemonError::NotFound {
                code: "ledger_not_found",
                message: format!("未找到账本 '{needle}'"),
            });
        }

        let actor = self.current_config().default_actor;
        let needle_lower = needle.to_ascii_lowercase();
        let mut matches = Vec::new();
        let entries = fs::read_dir(&root).map_err(|e| DaemonError::Io(e.to_string()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            if !path.is_dir() || !path.join(".git").exists() {
                continue;
            }
            let Ok(repo) = LedgerRepo::open_with_actor(&path, actor.clone()) else {
                continue;
            };
            let id_str = repo.ledger_id().to_string();
            let id_lower = id_str.to_ascii_lowercase();
            let name = entry.file_name().to_string_lossy().to_string();
            if id_lower == needle_lower {
                return Ok((name, repo));
            }
            if id_lower.starts_with(&needle_lower) {
                matches.push((name, repo));
            }
        }

        match matches.len() {
            0 => Err(DaemonError::NotFound {
                code: "ledger_not_found",
                message: format!("未找到账本 '{needle}'"),
            }),
            1 => Ok(matches.remove(0)),
            n => Err(DaemonError::Conflict {
                code: "ambiguous_ledger_id",
                message: format!("前缀 '{needle}' 匹配到 {n} 个账本，请提供更长前缀或完整 UUID"),
            }),
        }
    }

    pub fn get_ledger_detail(
        &self,
        id_or_prefix: &str,
        history_limit: usize,
    ) -> Result<LedgerDetail, DaemonError> {
        let (name, repo) = self.find_ledger_repo(id_or_prefix)?;
        let main_head = repo.main_head_oid()?.to_string();
        let branches = repo.list_branches()?;
        let main_history = repo.main_first_parent_history(history_limit)?;
        Ok(LedgerDetail {
            ledger_id: repo.ledger_id().to_string(),
            name,
            main_head,
            branches,
            main_history,
            stale_locks: repo.stale_lock_files().to_vec(),
            main_monotonicity: repo.main_monotonicity().clone(),
        })
    }

    pub fn get_dual_timeline(&self, id_or_prefix: &str) -> Result<DualTimelineResult, DaemonError> {
        let (_, repo) = self.find_ledger_repo(id_or_prefix)?;
        let event_timeline = repo.event_timeline()?;
        let posting_timeline = repo.posting_timeline()?;
        Ok(DualTimelineResult {
            ledger_id: repo.ledger_id().to_string(),
            event_timeline,
            posting_timeline,
        })
    }

    pub fn read_verify_note(
        &self,
        id_or_prefix: &str,
        commit_oid_hex: &str,
    ) -> Result<VerifyReport, DaemonError> {
        let (_, repo) = self.find_ledger_repo(id_or_prefix)?;
        let oid = gix::ObjectId::from_hex(commit_oid_hex.trim().as_bytes()).map_err(|err| {
            DaemonError::InvalidInput {
                code: "invalid_oid",
                message: format!("无效的 commit_oid '{commit_oid_hex}': {err}"),
            }
        })?;
        repo.read_verify_note_for_commit(oid)?
            .ok_or_else(|| DaemonError::NotFound {
                code: "verify_note_not_found",
                message: format!("提交 '{oid}' 下未找到 refs/notes/verify 验真报告"),
            })
    }

    pub fn export_main_markdown(&self, id_or_prefix: &str) -> Result<MainExportResult, DaemonError> {
        let (name, repo) = self.find_ledger_repo(id_or_prefix)?;
        let snapshot = self.get_branch_files(id_or_prefix, "main")?;
        let markdown = render_main_export(&name, &repo.ledger_id().to_string(), &snapshot);
        Ok(MainExportResult {
            ledger_id: repo.ledger_id().to_string(),
            file_count: snapshot.files.len(),
            filename: format!("{name}-main.md"),
            markdown,
        })
    }

    pub fn list_branches(&self, id_or_prefix: &str) -> Result<Vec<BranchInfo>, DaemonError> {
        let (_, repo) = self.find_ledger_repo(id_or_prefix)?;
        Ok(repo.list_branches()?)
    }

    pub fn create_branch(
        &self,
        id_or_prefix: &str,
        branch_name: &str,
    ) -> Result<BranchInfo, DaemonError> {
        let (_, repo) = self.find_ledger_repo(id_or_prefix)?;
        let main_oid = repo.main_head_oid()?;
        let handle = repo.create_branch(branch_name, main_oid)?;
        let head_oid = handle.head_oid()?.to_string();
        Ok(BranchInfo {
            name: handle.branch_name().to_string(),
            full_ref: handle.full_ref_name().to_string(),
            head_oid,
            is_main: false,
        })
    }

    pub fn delete_branch(
        &self,
        id_or_prefix: &str,
        branch_name: &str,
    ) -> Result<String, DaemonError> {
        let (_, repo) = self.find_ledger_repo(id_or_prefix)?;
        repo.delete_branch(branch_name)?;
        Ok(branch_name.to_string())
    }

    pub fn get_branch_files(
        &self,
        id_or_prefix: &str,
        branch: &str,
    ) -> Result<BranchFilesSnapshot, DaemonError> {
        let (_, repo) = self.find_ledger_repo(id_or_prefix)?;
        if branch == "main" {
            let head_oid = repo.main_head_oid()?.to_string();
            let entries = repo.list_main_files()?;
            let mut files = Vec::with_capacity(entries.len());
            for entry in entries {
                let raw = repo.read_main_file(&entry.path)?.unwrap_or_default();
                files.push(bytes_to_branch_file(entry.path, raw));
            }
            return Ok(BranchFilesSnapshot {
                branch: "main".to_string(),
                head_oid,
                read_only: true,
                files,
                proposal_draft: None,
            });
        }

        let handle = repo.branch_handle(branch)?;
        let head_oid = handle.head_oid()?.to_string();
        let entries = handle.list_files()?;
        let mut files = Vec::with_capacity(entries.len());
        for entry in entries {
            let raw = handle.read_file(&entry.path)?.unwrap_or_default();
            files.push(bytes_to_branch_file(entry.path, raw));
        }
        let proposal_draft = handle.load_merge_proposal_draft().ok().flatten();
        Ok(BranchFilesSnapshot {
            branch: handle.branch_name().to_string(),
            head_oid,
            read_only: false,
            files,
            proposal_draft,
        })
    }

    pub fn write_branch_file(
        &self,
        id_or_prefix: &str,
        branch: &str,
        path: &str,
        content: Option<String>,
        delete: bool,
        message: Option<String>,
    ) -> Result<String, DaemonError> {
        let (_, repo) = self.find_ledger_repo(id_or_prefix)?;
        let handle = repo.branch_handle(branch)?;
        let expected_oid = handle.head_oid()?;
        let op = if delete {
            BranchFileOp::Delete {
                path: path.to_string(),
            }
        } else {
            BranchFileOp::Upsert {
                path: path.to_string(),
                content: content.unwrap_or_default().into_bytes(),
            }
        };
        let commit_msg = message
            .filter(|m| !m.trim().is_empty())
            .unwrap_or_else(|| format!("draft: update {path}"));
        let new_oid = handle.commit_changes(expected_oid, &[op], &commit_msg)?;
        Ok(new_oid.to_string())
    }

    pub fn branch_diff(
        &self,
        id_or_prefix: &str,
        branch: &str,
    ) -> Result<BranchDiffAgainstMain, DaemonError> {
        let (_, repo) = self.find_ledger_repo(id_or_prefix)?;
        Ok(repo.branch_diff_against_main(branch)?)
    }

    pub fn save_proposal_draft(
        &self,
        id_or_prefix: &str,
        branch: &str,
        input: SaveProposalInput,
    ) -> Result<MergeProposalDraft, DaemonError> {
        let (_, repo) = self.find_ledger_repo(id_or_prefix)?;
        let handle = repo.branch_handle(branch)?;
        let posting_kind: PostingKind = input.kind.trim().parse().map_err(|err| {
            DaemonError::InvalidInput {
                code: "invalid_posting_kind",
                message: format!("{err}"),
            }
        })?;
        let head_oid = handle.head_oid()?.to_string();
        Ok(handle.save_merge_proposal_draft(
            posting_kind,
            input.occurred_at.trim(),
            input.corrects_commit,
            input.summary.trim(),
            head_oid,
            input.claims,
        )?)
    }

    /// Ring 0 dry-run preview (strictly in-memory ODB when `run_verification == false`).
    pub fn preview_branch(
        &self,
        id_or_prefix: &str,
        branch: &str,
        run_verification: bool,
    ) -> Result<BranchPreviewResult, DaemonError> {
        let (_, repo) = self.find_ledger_repo(id_or_prefix)?;
        let handle = repo.branch_handle(branch)?;
        let branch_head = handle.head_oid()?;
        let source_root = self.open_source_root()?;
        let live_source = source_root.as_ref().map(|r| r as &dyn LiveSourceSha256);
        let evaluator = self.build_evaluator(source_root.clone());
        let gate = repo.main_gate();

        let preview = gate.preview_merge(branch, Some(branch_head), None, &evaluator, live_source)?;
        let report = if run_verification {
            Some(gate.run_verification(branch, branch_head, &evaluator, live_source)?)
        } else {
            preview.verify_report.clone()
        };

        let proposal_draft = handle.load_merge_proposal_draft().ok().flatten();
        let main_history = repo.main_first_parent_history(30).unwrap_or_default();

        Ok(BranchPreviewResult {
            preview,
            report,
            proposal_draft,
            main_history,
            default_confirmed_by: current_os_username(),
            default_occurred_at: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
        })
    }

    /// Ring 0 human confirm-and-merge via `MainGate` with Kernel Slot 1 (`CheckEvaluator`)
    /// and Slot 2 (restrict-only `GatePolicy`).
    pub fn confirm_and_merge_branch(
        &self,
        id_or_prefix: &str,
        branch: &str,
        input: MergeBranchInput,
    ) -> Result<ConfirmMergeOutcome, DaemonError> {
        let (_, repo) = self.find_ledger_repo(id_or_prefix)?;
        let expected_branch_head =
            gix::ObjectId::from_hex(input.expected_branch_head.trim().as_bytes()).map_err(
                |err| DaemonError::InvalidInput {
                    code: "invalid_oid",
                    message: format!("无效的 expected_branch_head: {err}"),
                },
            )?;
        let expected_main_head =
            gix::ObjectId::from_hex(input.expected_main_head.trim().as_bytes()).map_err(|err| {
                DaemonError::InvalidInput {
                    code: "invalid_oid",
                    message: format!("无效的 expected_main_head: {err}"),
                }
            })?;
        let kind: PostingKind = input.kind.trim().parse().map_err(|err| {
            DaemonError::InvalidInput {
                code: "invalid_posting_kind",
                message: format!("{err}"),
            }
        })?;
        let confirmed_by = input
            .confirmed_by
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(current_os_username);

        let mut gate_req = ConfirmMergeRequest::new(
            branch.to_string(),
            expected_branch_head,
            expected_main_head,
            kind,
            input.occurred_at.trim(),
            confirmed_by,
            input.subject.trim(),
        );
        gate_req.corrects_commit = input
            .corrects_commit
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        gate_req.body = input
            .body
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        gate_req.session_ref = input
            .session_ref
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        gate_req.extra_trailers = input.extra_trailers;
        gate_req.acknowledge_unverified = input.acknowledge_unverified;
        gate_req.delete_branch = input.delete_branch;

        let source_root = self.open_source_root()?;
        let evaluator = self.build_evaluator(source_root.clone());
        let live_source = source_root.as_ref().map(|r| r as &dyn LiveSourceSha256);
        let policy = self.current_policy();

        let outcome = repo.main_gate().confirm_and_merge_with_policy(
            gate_req,
            &evaluator,
            live_source,
            policy.as_ref(),
        )?;

        Ok(outcome)
    }

    // -------------------------------------------------------------------------
    // Read-Only Source Directory & Dynamic Mounts
    // -------------------------------------------------------------------------

    pub fn list_sources(&self) -> Result<SourceListResult, DaemonError> {
        let Some(root) = self.open_source_root()? else {
            return Ok(SourceListResult {
                ok: true,
                configured: false,
                root: None,
                files: Vec::new(),
            });
        };
        let files = root.list_text_files().map_err(map_source_error)?;
        Ok(SourceListResult {
            ok: true,
            configured: true,
            root: Some(root.display_root().to_string()),
            files,
        })
    }

    pub fn get_source_context(
        &self,
        rel_path: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
    ) -> Result<ReadLinesResult, DaemonError> {
        let root = self
            .open_source_root()?
            .ok_or(DaemonError::SourceDirNotConfigured)?;
        root.read_lines(rel_path, start_line, end_line)
            .map_err(map_source_error)
    }

    pub fn list_source_mounts(&self) -> SourceMountsOverview {
        let cfg = self.current_config();
        let plugins = self.load_plugin_registry();
        let saved = self
            .extra_source_mounts
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();

        let saved_mounts = saved
            .into_iter()
            .map(|(alias, path)| describe_mount(alias, &path))
            .collect();
        let plugin_mounts = plugins
            .source_mounts()
            .iter()
            .map(|(alias, path)| describe_mount(alias.clone(), path))
            .collect();

        SourceMountsOverview {
            primary_root: cfg.source_dir.map(|p| p.display().to_string()),
            saved_mounts,
            plugin_mounts,
        }
    }

    pub fn add_source_mount(
        &self,
        path: &Path,
        alias: Option<&str>,
    ) -> Result<SourceMountEntry, DaemonError> {
        if !path.is_dir() {
            return Err(DaemonError::InvalidInput {
                code: "invalid_source_dir",
                message: format!("源目录不存在或不是目录：{}", path.display()),
            });
        }
        let canon = dunce::canonicalize(path).map_err(|e| DaemonError::InvalidInput {
            code: "invalid_source_dir",
            message: format!("无法规范化源目录 {}：{e}", path.display()),
        })?;

        let raw_alias = alias
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| {
                canon
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(ToOwned::to_owned)
            })
            .ok_or_else(|| DaemonError::InvalidInput {
                code: "invalid_mount_alias",
                message: "无法推导挂载别名，请显式指定 alias".to_string(),
            })?;
        let valid_alias = validate_mount_alias(&raw_alias).map_err(map_source_error)?;

        {
            let mut guard = self
                .extra_source_mounts
                .write()
                .unwrap_or_else(|p| p.into_inner());
            guard.insert(valid_alias.clone(), canon.clone());
        }
        Ok(describe_mount(valid_alias, &canon))
    }

    pub fn remove_source_mount(&self, alias: &str) -> Result<String, DaemonError> {
        let valid_alias = validate_mount_alias(alias).map_err(map_source_error)?;
        let removed = {
            let mut guard = self
                .extra_source_mounts
                .write()
                .unwrap_or_else(|p| p.into_inner());
            guard.remove(&valid_alias)
        };
        match removed {
            Some(path) => Ok(path.display().to_string()),
            None => Err(DaemonError::NotFound {
                code: "source_mount_not_found",
                message: format!("未找到只读源挂载别名 '{valid_alias}'"),
            }),
        }
    }

    // -------------------------------------------------------------------------
    // Out-of-Repo JSONL Sessions & Compaction
    // -------------------------------------------------------------------------

    /// List saved session IDs under `<data_dir>/transcripts/`. NEVER creates directories.
    pub fn list_sessions(&self) -> Result<Vec<String>, DaemonError> {
        let store = self.transcript_store()?;
        let root = store.root_dir();
        if !root.is_dir() {
            return Ok(Vec::new());
        }
        let mut sessions = Vec::new();
        let entries = fs::read_dir(root).map_err(|e| DaemonError::Io(e.to_string()))?;
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_file()
                && path.extension().and_then(|e| e.to_str()) == Some("jsonl")
                && let Some(stem) = path.file_stem().and_then(|s| s.to_str())
            {
                sessions.push(stem.to_string());
            }
        }
        sessions.sort();
        Ok(sessions)
    }

    pub fn load_session_transcript(&self, session_id: &str) -> Result<LoadedTranscript, DaemonError> {
        let store = self.transcript_store()?;
        let path = store.session_path(session_id)?;
        if !path.is_file() {
            return Err(DaemonError::NotFound {
                code: "session_not_found",
                message: format!("未找到会话轨迹 '{session_id}'"),
            });
        }
        Ok(store.load(session_id)?)
    }

    pub fn restore_session(
        &self,
        ledger_id: Option<&str>,
        branch: Option<&str>,
        session_id: &str,
    ) -> Result<RestoredSession, DaemonError> {
        let loaded = self.load_session_transcript(session_id)?;
        let reconstructed = loaded.to_active_messages();
        let key = self.resolve_session_key(ledger_id, branch, Some(session_id));
        let mut sessions = self.lock_sessions();
        let slot = sessions.by_key.entry(key).or_default();
        if slot.active_turn.is_some() {
            return Err(DaemonError::Conflict {
                code: "turn_already_active",
                message: "当前会话有正在进行的回合，无法恢复历史".to_string(),
            });
        }
        slot.history = reconstructed;
        Ok(RestoredSession {
            session_id: session_id.to_string(),
            loaded,
        })
    }

    pub fn delete_session(
        &self,
        ledger_id: Option<&str>,
        branch: Option<&str>,
        session_id: &str,
    ) -> Result<(), DaemonError> {
        let store = self.transcript_store()?;
        let path = store.session_path(session_id)?;
        if !path.is_file() {
            return Err(DaemonError::NotFound {
                code: "session_not_found",
                message: format!("未找到会话轨迹 '{session_id}'"),
            });
        }

        let explicit_scope = ledger_id.is_some_and(|s| !s.trim().is_empty())
            || branch.is_some_and(|s| !s.trim().is_empty());
        let exact_key = self.resolve_session_key(ledger_id, branch, Some(session_id));
        let suffix = format!("::{session_id}");

        // Guard active turns BEFORE touching disk so an in-flight turn never writes into a deleted file.
        let mut sessions = self.lock_sessions();
        let matching_keys: Vec<String> = sessions
            .by_key
            .keys()
            .filter(|k| {
                if explicit_scope {
                    *k == &exact_key
                } else {
                    *k == &exact_key || k.ends_with(&suffix)
                }
            })
            .cloned()
            .collect();

        for key in &matching_keys {
            if sessions
                .by_key
                .get(key)
                .is_some_and(|slot| slot.active_turn.is_some())
            {
                return Err(DaemonError::Conflict {
                    code: "active_turn_conflict",
                    message: format!("会话 '{session_id}' 当前有正在进行的回合，禁止删除轨迹文件"),
                });
            }
        }

        fs::remove_file(&path).map_err(|e| DaemonError::Io(e.to_string()))?;
        for key in matching_keys {
            sessions.by_key.remove(&key);
        }
        Ok(())
    }

    pub fn compact_session(
        &self,
        ledger_id: Option<&str>,
        branch: Option<&str>,
        session_id: Option<&str>,
        instruction: Option<&str>,
    ) -> Result<CompactSessionResult, DaemonError> {
        let cfg = self.current_config();
        let exact_key = self.resolve_session_key(ledger_id, branch, session_id);
        let explicit_scope = ledger_id.is_some_and(|s| !s.trim().is_empty())
            || branch.is_some_and(|s| !s.trim().is_empty());

        let mut sessions = self.lock_sessions();
        // If session was rebound via `ledger_workspace`, locate the unique `::session_id` slot when scope is omitted.
        let target_key = if sessions.by_key.contains_key(&exact_key) || explicit_scope {
            exact_key
        } else if let Some(sid) = session_id.map(str::trim).filter(|s| !s.is_empty()) {
            let suffix = format!("::{sid}");
            let candidates: Vec<String> = sessions
                .by_key
                .keys()
                .filter(|k| k.ends_with(&suffix))
                .cloned()
                .collect();
            if candidates.len() == 1 {
                candidates[0].clone()
            } else {
                exact_key
            }
        } else {
            exact_key
        };

        let slot = sessions.by_key.entry(target_key).or_default();
        if slot.active_turn.is_some() {
            return Err(DaemonError::Conflict {
                code: "turn_already_active",
                message: "当前会话正在生成，无法执行压缩".to_string(),
            });
        }

        let next_epoch = slot.compaction_epoch.saturating_add(1);
        let Some(mut outcome) = compact_history_deterministic(
            &slot.history,
            next_epoch,
            cfg.agent.compact_keep_recent,
            cfg.agent.compact_summary_max_chars,
        ) else {
            return Ok(CompactSessionResult {
                compacted: false,
                epoch: slot.compaction_epoch,
                folded_messages: 0,
                kept_messages: slot.history.len(),
                summary: String::new(),
                message: Some("当前会话消息过少，暂无需压缩".to_string()),
                transcript_warning: None,
            });
        };

        if let Some(focus) = instruction.map(str::trim).filter(|s| !s.is_empty()) {
            outcome.summary = format!("[Focus: {focus}]\n{}", outcome.summary);
            if let Some(summary_msg) = outcome
                .compacted_history
                .iter_mut()
                .find(|m| m.role == Role::User && m.content.starts_with("[Derived Context Summary"))
            {
                summary_msg.content = format!(
                    "[Derived Context Summary — epoch {} (raw audit trail preserved in JSONL)]\n{}",
                    outcome.epoch, outcome.summary
                );
            }
        }
        slot.history = outcome.compacted_history;
        slot.compaction_epoch = outcome.epoch;
        drop(sessions);

        let mut transcript_warning = None;
        if let (Some(data_dir), Some(sid)) = (
            cfg.data_dir.as_ref(),
            session_id.map(str::trim).filter(|s| !s.is_empty()),
        ) {
            let store = TranscriptStore::new(data_dir);
            if let Err(err) = store.append(
                sid,
                &TranscriptRecord::CompactionBoundary {
                    timestamp: Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
                    epoch: outcome.epoch,
                    folded_messages: outcome.folded_messages,
                    kept_messages: outcome.kept_messages,
                    summary: outcome.summary.clone(),
                },
            ) {
                let msg = format!("追加压缩边界到 JSONL 轨迹失败: {err}");
                tracing::warn!(session_id = %sid, error = %err, "failed to append compaction boundary");
                transcript_warning = Some(msg);
            }
        }

        Ok(CompactSessionResult {
            compacted: true,
            epoch: outcome.epoch,
            folded_messages: outcome.folded_messages,
            kept_messages: outcome.kept_messages,
            summary: outcome.summary,
            message: None,
            transcript_warning,
        })
    }

    // -------------------------------------------------------------------------
    // Streaming Cognitive Chat Turn (`/api/chat`)
    // -------------------------------------------------------------------------

    pub fn start_chat_turn(
        self: &Arc<Self>,
        req: ChatTurnInput,
    ) -> Result<StartedChatTurn, DaemonError> {
        if req.message.trim().is_empty() && req.attachments.is_empty() {
            return Err(DaemonError::InvalidInput {
                code: "empty_message",
                message: "请输入非空消息或附带观察域附件".to_string(),
            });
        }

        if req.attachments.is_empty()
            && let Some(instruction) = parse_compact_command(&req.message)
        {
            let res = self.compact_session(
                req.ledger_id.as_deref(),
                req.branch.as_deref(),
                req.session_id.as_deref(),
                instruction,
            )?;
            let sid = req
                .session_id
                .clone()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_SESSION_KEY.to_string());
            let session_key = match (
                req.ledger_id.as_deref(),
                req.branch.as_deref(),
                req.session_id.as_deref(),
            ) {
                (None, None, None) => DEFAULT_SESSION_KEY.to_string(),
                (lid, br, _) => build_session_key(lid, br, &sid),
            };
            let (tx, rx) = mpsc::channel(8);
            let cancel = CancellationToken::new();
            let turn_id = self.next_turn_id.fetch_add(1, Ordering::Relaxed);
            tokio::spawn(async move {
                if res.compacted {
                    let _ = tx
                        .send(StreamEvent::Compacted {
                            epoch: res.epoch,
                            folded_messages: res.folded_messages,
                            kept_messages: res.kept_messages,
                            auto: false,
                            summary: res.summary,
                        })
                        .await;
                } else if let Some(msg) = res.message {
                    let _ = tx.send(StreamEvent::ContentDelta { text: msg }).await;
                }
                let _ = tx
                    .send(StreamEvent::Done {
                        finish_reason: FinishReason::Stop,
                    })
                    .await;
            });
            return Ok(StartedChatTurn {
                session_key,
                session_id: sid,
                turn_id,
                cancel,
                rx,
            });
        }

        let ledger_id_param = req
            .ledger_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let branch_param = req
            .branch
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let (ledger_name, ledger_repo) = if let Some(lid) = ledger_id_param {
            let (name, repo) = self.find_ledger_repo(lid)?;
            (Some(name), Some(repo))
        } else {
            (None, None)
        };
        let canonical_ledger_id = ledger_repo.as_ref().map(|r| r.ledger_id().to_string());

        let branch_handle = if let Some(bname) = branch_param {
            if bname == "main" {
                None
            } else {
                let Some(repo) = ledger_repo.as_ref() else {
                    return Err(DaemonError::InvalidInput {
                        code: "missing_ledger_id",
                        message: "指定工作分支前必须提供有效的 ledger_id".to_string(),
                    });
                };
                Some(repo.branch_handle(bname)?)
            }
        } else {
            None
        };
        let branch_name = branch_handle
            .as_ref()
            .map(|h| h.branch_name().to_string());

        let cfg = self.current_config();
        let provider = self.current_provider();

        let explicit_sid = req
            .session_id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let (session_id, session_key) = match (canonical_ledger_id.as_deref(), explicit_sid) {
            (None, None) if cfg.data_dir.is_none() => {
                (DEFAULT_SESSION_KEY.to_string(), DEFAULT_SESSION_KEY.to_string())
            }
            (lid_opt, Some(sid)) => {
                if let Some(data_dir) = cfg.data_dir.as_ref() {
                    let store = TranscriptStore::new(data_dir);
                    store.session_path(&sid)?;
                }
                let key = build_session_key(lid_opt, branch_name.as_deref(), &sid);
                (sid, key)
            }
            (lid_opt, None) => {
                let sid = format!("sess-{}", &Uuid::new_v4().simple().to_string()[..12]);
                let key = build_session_key(lid_opt, branch_name.as_deref(), &sid);
                (sid, key)
            }
        };

        // Resolve observation-domain attachments if provided.
        let resolved_attachments: Vec<AttachmentRef> = if req.attachments.is_empty() {
            Vec::new()
        } else {
            let store = self.attachment_store()?;
            let mut out = Vec::with_capacity(req.attachments.len());
            for item in &req.attachments {
                let (mut att, _) = store.load_bytes(item.id.trim())?;
                if let Some(name) = item
                    .filename
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                {
                    att.filename = name.to_string();
                }
                out.push(att);
            }
            out
        };

        let plugins = Arc::new(self.load_plugin_registry());
        let skills_index = plugins.render_skills_index();
        let source_root = self.open_source_root_with_plugins(&plugins)?;

        // Acquire per-session exclusive turn slot atomically.
        let turn_id = self.next_turn_id.fetch_add(1, Ordering::Relaxed);
        let cancel = CancellationToken::new();

        let (mut history, epoch) = {
            let mut sessions = self.lock_sessions();
            let slot = sessions.by_key.entry(session_key.clone()).or_default();
            if slot.active_turn.is_some() {
                return Err(DaemonError::Conflict {
                    code: "turn_already_active",
                    message: "当前会话已有正在进行的回合，请等待完成或中止后再发送".to_string(),
                });
            }

            // Capture byte-stable static system prompt ONCE per session (Prompt Cache stability).
            let system_prompt = slot
                .static_system_prompt
                .get_or_insert_with(|| {
                    cfg.profile
                        .build_static_system_prompt(cfg.data_dir.as_deref(), skills_index.as_deref())
                })
                .clone();

            slot.active_turn = Some(ActiveTurn {
                id: turn_id,
                cancel: cancel.clone(),
            });

            let mut hist = slot.history.clone();
            if hist.first().is_none_or(|m| m.role != Role::System) {
                hist.insert(0, ChatMessage::system(system_prompt));
            }
            (hist, slot.session_epoch)
        };

        if resolved_attachments.is_empty() {
            history.push(ChatMessage::user(req.message));
        } else {
            history.push(ChatMessage::user_with_attachments(
                req.message,
                resolved_attachments,
            ));
        }

        // Build Ring 3 ToolContext (STRICTLY NO `MainGate`).
        let initial_binding = ActiveLedgerBinding {
            ledger_id: canonical_ledger_id.clone(),
            ledger_name,
            ledger_repo: ledger_repo.clone(),
            branch: branch_handle.clone(),
            branch_name: branch_name.clone(),
        };
        let transcript_store = cfg.data_dir.as_ref().map(TranscriptStore::new);
        let attachment_store = cfg.data_dir.as_ref().map(AttachmentStore::new);

        let ctx = ToolContext {
            ledger_repo,
            branch: branch_handle,
            active_binding: Arc::new(RwLock::new(initial_binding)),
            ledgers_root: cfg.data_dir.as_ref().map(|d| d.join("ledgers")),
            source_root,
            attachments: attachment_store,
            transcript: transcript_store.clone(),
            plugins,
            plugins_dir: cfg.data_dir.as_ref().map(|d| d.join("plugins")),
            cancel: cancel.clone(),
            provider: Some(Arc::clone(&provider)),
            subagent_providers: self.resolve_subagent_providers(),
            skills_index,
            subagent_depth: 0,
            #[cfg(feature = "mcp")]
            mcp_tools: Arc::clone(&self.mcp_tools.read().unwrap_or_else(|p| p.into_inner())),
        };

        let has_sources = ctx.source_root.is_some();
        let has_skills = !ctx.plugins.skills().is_empty();
        let extras = self
            .extra_tools
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let tools_enabled = req.enable_tools != Some(false)
            && (req.enable_tools == Some(true)
                || ledger_id_param.is_some()
                || cfg.data_dir.is_some()
                || has_sources
                || has_skills
                || !extras.is_empty()
                || self.mcp_tool_count() > 0);

        let mut registry = if tools_enabled {
            ToolRegistry::for_context(&ctx)
        } else {
            ToolRegistry::default()
        };
        if tools_enabled && cfg.enable_plugin_author {
            registry.register(Arc::new(PluginAuthorTool));
        }
        if tools_enabled {
            for tool in extras {
                registry.register(tool);
            }
        }
        if let Some(policy) = self.tool_policy.as_deref() {
            registry.apply_policy(policy);
        }

        let mut agent_cfg = cfg.agent.clone();
        if let Some(effort) = req.reasoning_effort {
            agent_cfg.reasoning_effort = Some(effort);
        }

        let transcript_target = match transcript_store {
            Some(store) => {
                if let Err(err) = store.ensure_session(
                    &session_id,
                    canonical_ledger_id.as_deref(),
                    branch_name.as_deref(),
                ) {
                    self.release_turn(&session_key, turn_id);
                    return Err(DaemonError::Transcript(err));
                }
                Some(AgentTranscriptTarget {
                    store,
                    session_id: session_id.clone(),
                })
            }
            None => None,
        };

        let (tx, rx) = mpsc::channel(64);
        let engine = Arc::clone(self);
        let task_session_key = session_key.clone();
        let task_session_id = session_id.clone();
        let task_cancel = cancel.clone();
        let orig_is_default = session_key == DEFAULT_SESSION_KEY;

        tokio::spawn(async move {
            let mut guard = TurnReleaseGuard {
                engine: Arc::clone(&engine),
                session_key: task_session_key.clone(),
                turn_id,
                released: false,
            };

            let runtime = AgentRuntime::new(provider, Arc::new(registry), agent_cfg);
            let res = runtime
                .run_turn(
                    &mut history,
                    &ctx,
                    transcript_target.as_ref(),
                    tx,
                    task_cancel.clone(),
                )
                .await;

            match res {
                Ok(outcome) if !task_cancel.is_cancelled() => {
                    let usage = if outcome.usage.is_empty() {
                        None
                    } else {
                        Some(outcome.usage)
                    };
                    let final_binding = ctx.current_binding();
                    let new_key = if orig_is_default
                        && final_binding.ledger_id.is_none()
                        && final_binding.branch_name.is_none()
                    {
                        DEFAULT_SESSION_KEY.to_string()
                    } else {
                        build_session_key(
                            final_binding.ledger_id.as_deref(),
                            final_binding.branch_name.as_deref(),
                            &task_session_id,
                        )
                    };
                    if new_key == task_session_key {
                        engine.commit_history_and_release(
                            &task_session_key,
                            turn_id,
                            epoch,
                            history,
                            usage,
                        );
                    } else {
                        engine.commit_history_and_rebind(
                            &task_session_key,
                            &new_key,
                            turn_id,
                            epoch,
                            history,
                            usage,
                        );
                    }
                    guard.mark_released();
                }
                _ => {
                    // On error or cancellation, preserve prior history intact and unlock immediately.
                    engine.release_turn(&task_session_key, turn_id);
                    guard.mark_released();
                }
            }
        });

        Ok(StartedChatTurn {
            session_key,
            session_id,
            turn_id,
            cancel,
            rx,
        })
    }
}

struct ArcCustomHandler(Arc<dyn CustomCheckHandler>);

impl CustomCheckHandler for ArcCustomHandler {
    fn evaluate_custom(
        &self,
        id: &str,
        name: &str,
        source_rel_path: Option<&str>,
        payload: &serde_json::Value,
        source_root: Option<&SourceRoot>,
    ) -> luoyin_ledger::CheckResult {
        self.0
            .evaluate_custom(id, name, source_rel_path, payload, source_root)
    }
}

fn map_source_error(err: SourceError) -> DaemonError {
    match err {
        SourceError::Io { path, source } if source.kind() == std::io::ErrorKind::NotFound => {
            DaemonError::NotFound {
                code: "source_not_found",
                message: format!("未找到源文件 '{path}': {source}"),
            }
        }
        SourceError::Io { path, source } => DaemonError::Io(format!("读取源文件 '{path}' 失败: {source}")),
        SourceError::InvalidRoot { path, source } => DaemonError::InvalidInput {
            code: "invalid_source_root",
            message: format!("源目录 '{path}' 无效: {source}"),
        },
        SourceError::RootNotDirectory(msg)
        | SourceError::InvalidRelativePath(msg)
        | SourceError::PathTraversal(msg)
        | SourceError::InvalidLineRange(msg) => DaemonError::InvalidInput {
            code: "invalid_source_request",
            message: msg,
        },
        SourceError::Decode { path, source } => DaemonError::InvalidInput {
            code: "source_decode_error",
            message: format!("源文件 '{path}' 解码失败: {source}"),
        },
    }
}

fn describe_mount(alias: String, path: &Path) -> SourceMountEntry {
    let available = path.is_dir();
    let file_count = if available {
        SourceRoot::new(path)
            .and_then(|r| r.list_text_files())
            .map(|v| v.len())
            .unwrap_or(0)
    } else {
        0
    };
    SourceMountEntry {
        alias,
        path: path.display().to_string(),
        available,
        file_count,
    }
}

fn bytes_to_branch_file(path: String, raw: Vec<u8>) -> BranchFileContent {
    let bytes = raw.len();
    match String::from_utf8(raw) {
        Ok(text) => BranchFileContent {
            path,
            bytes,
            is_binary: false,
            content: Some(text),
        },
        Err(_) => BranchFileContent {
            path,
            bytes,
            is_binary: true,
            content: None,
        },
    }
}

fn render_main_export(name: &str, ledger_id: &str, snapshot: &BranchFilesSnapshot) -> String {
    let mut out = format!("# Ledger Snapshot: {name}\n\n- ledger_id: `{ledger_id}`\n- main_head: `{}`\n", snapshot.head_oid);
    for file in &snapshot.files {
        out.push_str(&format!("\n---\n\n## `{}`\n\n", file.path));
        if let Some(content) = &file.content {
            out.push_str(content);
            if !content.ends_with('\n') {
                out.push('\n');
            }
        } else {
            out.push_str(&format!("*(binary file, {} bytes)*\n", file.bytes));
        }
    }
    out
}

fn sanitize_ledger_dir_name(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains(['/', '\\', '\0'])
        || trimmed.contains("..")
    {
        return None;
    }
    let cleaned: String = trimmed
        .chars()
        .map(|ch| {
            if ch.is_control() || matches!(ch, '<' | '>' | ':' | '"' | '|' | '?' | '*') {
                '-'
            } else {
                ch
            }
        })
        .collect();
    let cleaned = cleaned.trim().trim_matches('.').to_string();
    if cleaned.is_empty() {
        None
    } else {
        Some(cleaned)
    }
}

fn is_valid_ledger_id_query(raw: &str) -> bool {
    let len = raw.len();
    if !(4..=36).contains(&len) {
        return false;
    }
    raw.bytes()
        .all(|b| b.is_ascii_hexdigit() || b == b'-')
}
