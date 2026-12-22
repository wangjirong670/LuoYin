//! `luoyin-runtime`: Layer 2 thin cognitive runtime and peripheral observation bus.
//!
//! Architecture invariants:
//! - Depends on `luoyin-ledger` while strictly excluding Ring 0 `MainGate` from `ToolContext`,
//!   `ToolRegistry`, and every LLM-callable tool execution path.
//! - Prompt Cache static prefix stability via `RuntimeProfile` + `BTreeMap`-ordered `ToolRegistry`.
//! - Out-of-repo append-only JSONL audit transcripts (`TranscriptStore`); compaction summaries
//!   are strictly derived working-memory views.
//! - Type-level read-only, non-recursive `subagent`.
//! - Read-only `.claude-plugin` mounting with kernel write-protection.
//! - Kconfig `#[cfg(feature = "mcp")]` read-only observation bus, cleanly removable via
//!   `--no-default-features`.
//! - Optional userspace tools (`tools::optional::PluginAuthorTool`) stripped from mandatory kernel set.

pub mod agent;
pub mod attachments;
#[cfg(feature = "mcp")]
pub mod mcp;
pub mod plugins;
pub mod profile;
pub mod protocol;
pub mod provider;
pub mod tools;
pub mod transcript;

/// Re-exported ledger ABI version linked into this runtime.
pub const LEDGER_ABI_VERSION: &str = luoyin_ledger::KERNEL_ABI_VERSION;

/// Whether the read-only MCP observation bus Cargo feature is compiled in.
pub const MCP_ENABLED: bool = cfg!(feature = "mcp");

pub use agent::compact::{
    COMPACTION_ACK_ASSISTANT_TEXT, CompactionOutcome, build_compaction_summary_pair,
    compact_history_deterministic, compact_history_with_provider, estimate_history_tokens,
};
pub use agent::executor::{ToolExecResult, ToolExecutor};
pub use agent::normalize::{normalize_history, synthetic_aborted_output};
pub use agent::{AgentConfig, AgentRuntime, AgentTranscriptTarget, AgentTurnOutcome};
pub use attachments::{AttachmentError, AttachmentStore, encode_base64};
#[cfg(feature = "mcp")]
pub use mcp::{
    MCP_INLINE_MAX_BYTES, MCP_PREVIEW_MAX_BYTES, McpClient, McpManager, McpProxyTool,
    McpRemoteToolSpec, build_mcp_tool_name,
    config::{McpServerConfig, McpTransport, parse_mcp_config_file, parse_mcp_config_str},
    http::McpHttpClient,
};
pub use plugins::{
    LoadedPlugin, PluginDiagnostic, PluginError, PluginManifest, PluginRegistry, SkillEntry,
    SkillLookupError, is_valid_slug,
};
pub use profile::{DEFAULT_OPERATOR_FILENAME, RuntimeProfile};
pub use protocol::{
    AttachmentKind, AttachmentRef, ChatMessage, FinishReason, ReasoningEffort, Role, StreamEvent,
    TokenUsage, ToolCall, ToolCallFunction,
};
pub use provider::mock::{MockProvider, MockTurnScript, RecordedProviderRequest};
pub use provider::models_probe::{ProbedModelInfo, ProviderProbeResult, probe_models};
pub use provider::{
    ChatRequestOptions, Provider, ProviderConfig, ProviderKind, ToolDefinitionSpec,
    ToolFunctionSpec, build_provider,
};
pub use tools::{
    ActiveLedgerBinding, Tool, ToolAccess, ToolContext, ToolOutput, ToolPolicy, ToolRegistry,
};
pub use transcript::{LoadedTranscript, TranscriptError, TranscriptRecord, TranscriptStore};
