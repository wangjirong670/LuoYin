pub mod attachment_tools;
pub mod ledger_tools;
pub mod optional;
pub mod skill_tools;
pub mod source_tools;
pub mod subagent;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::Duration;

use futures::future::BoxFuture;
use luoyin_ledger::{BranchHandle, LedgerRepo, SourceRoot};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

use crate::attachments::AttachmentStore;
use crate::plugins::PluginRegistry;
use crate::protocol::AttachmentRef;
use crate::provider::{Provider, ToolDefinitionSpec, ToolFunctionSpec};
use crate::transcript::TranscriptStore;

/// Concurrency & privilege classification for runtime tools.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolAccess {
    /// Concurrent read-only execution under async `RwLock` read guard.
    ReadOnly,
    /// Exclusive write execution under async `RwLock` write guard (Ring 3 `BranchHandle` ONLY).
    WriteBranch,
}

/// Structured output returned by a `Tool::execute` call.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: String,
    pub is_error: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<AttachmentRef>,
}

impl ToolOutput {
    pub fn ok_json(value: Value) -> Self {
        Self {
            content: serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string()),
            is_error: false,
            attachments: Vec::new(),
        }
    }

    pub fn ok_with_attachments(value: Value, attachments: Vec<AttachmentRef>) -> Self {
        Self {
            content: serde_json::to_string(&value).unwrap_or_else(|_| "{}".to_string()),
            is_error: false,
            attachments,
        }
    }

    pub fn err(message: impl Into<String>) -> Self {
        Self {
            content: serde_json::json!({ "error": message.into() }).to_string(),
            is_error: true,
            attachments: Vec::new(),
        }
    }
}

/// Dynamic active ledger/branch binding shared across Ring 3 tools during a session.
///
/// TYPE-LEVEL INVARIANT: `MainGate` MUST NEVER exist here or anywhere in `ToolContext`.
#[derive(Clone, Default)]
pub struct ActiveLedgerBinding {
    pub ledger_id: Option<String>,
    pub ledger_name: Option<String>,
    pub ledger_repo: Option<LedgerRepo>,
    pub branch: Option<BranchHandle>,
    /// Read-only branch name preserved even when `branch` (`BranchHandle`) is stripped (e.g. `subagent`).
    pub branch_name: Option<String>,
}

/// Runtime context passed into `Tool::execute`.
///
/// TYPE-LEVEL INVARIANT: `MainGate` is strictly absent from `ToolContext`.
#[derive(Clone, Default)]
pub struct ToolContext {
    pub ledger_repo: Option<LedgerRepo>,
    pub branch: Option<BranchHandle>,
    pub active_binding: Arc<RwLock<ActiveLedgerBinding>>,
    pub ledgers_root: Option<PathBuf>,
    pub source_root: Option<SourceRoot>,
    pub attachments: Option<AttachmentStore>,
    pub transcript: Option<TranscriptStore>,
    pub plugins: Arc<PluginRegistry>,
    pub plugins_dir: Option<PathBuf>,
    pub cancel: CancellationToken,
    pub provider: Option<Arc<dyn Provider>>,
    /// Optional downstream model-alias -> `Provider` map for `subagent` `model` routing
    /// (e.g. light vs heavy model selection). Empty by default.
    pub subagent_providers: BTreeMap<String, Arc<dyn Provider>>,
    pub skills_index: Option<String>,
    pub subagent_depth: u8,
    #[cfg(feature = "mcp")]
    pub mcp_tools: Arc<Vec<Arc<crate::mcp::McpProxyTool>>>,
}

impl ToolContext {
    pub fn current_binding(&self) -> ActiveLedgerBinding {
        let guard = self
            .active_binding
            .read()
            .unwrap_or_else(|e| e.into_inner());
        if guard.ledger_repo.is_some()
            || guard.ledger_id.is_some()
            || guard.branch.is_some()
            || guard.branch_name.is_some()
        {
            let mut binding = guard.clone();
            if binding.branch_name.is_none() {
                binding.branch_name = binding.branch.as_ref().map(|b| b.branch_name().to_string());
            }
            return binding;
        }
        ActiveLedgerBinding {
            ledger_id: self
                .ledger_repo
                .as_ref()
                .map(|r| r.ledger_id().to_string()),
            ledger_name: None,
            ledger_repo: self.ledger_repo.clone(),
            branch: self.branch.clone(),
            branch_name: self.branch.as_ref().map(|b| b.branch_name().to_string()),
        }
    }

    pub fn current_ledger_repo(&self) -> Option<LedgerRepo> {
        self.current_binding().ledger_repo
    }

    pub fn current_branch(&self) -> Option<BranchHandle> {
        self.current_binding().branch
    }

    pub fn update_binding(&self, next: ActiveLedgerBinding) {
        let mut guard = self
            .active_binding
            .write()
            .unwrap_or_else(|e| e.into_inner());
        *guard = next;
    }

    /// Derive a strictly read-only, non-recursive context clone for `subagent` execution.
    pub fn into_subagent_read_only_context(&self) -> Self {
        let binding = self.current_binding();
        let ro_binding = ActiveLedgerBinding {
            ledger_id: binding.ledger_id,
            ledger_name: binding.ledger_name,
            ledger_repo: binding.ledger_repo,
            // Strip Ring 3 write handle so subagent holds zero write capability,
            // while preserving `branch_name` for read-only inspection of branch drafts/diffs.
            branch: None,
            branch_name: binding.branch_name,
        };
        Self {
            ledger_repo: ro_binding.ledger_repo.clone(),
            branch: None,
            active_binding: Arc::new(RwLock::new(ro_binding)),
            ledgers_root: self.ledgers_root.clone(),
            source_root: self.source_root.clone(),
            attachments: self.attachments.clone(),
            transcript: None,
            plugins: Arc::clone(&self.plugins),
            plugins_dir: None,
            cancel: self.cancel.child_token(),
            provider: self.provider.clone(),
            subagent_providers: BTreeMap::new(),
            skills_index: self.skills_index.clone(),
            subagent_depth: self.subagent_depth.saturating_add(1),
            #[cfg(feature = "mcp")]
            mcp_tools: Arc::new(
                self.mcp_tools
                    .iter()
                    .filter(|t| t.read_only_hint())
                    .cloned()
                    .collect(),
            ),
        }
    }
}

/// Unified asynchronous tool trait.
pub trait Tool: Send + Sync {
    fn name(&self) -> &str;
    fn description(&self) -> &str;
    fn access(&self) -> ToolAccess;
    /// Whether this tool is strictly side-effect-free and permitted inside read-only `subagent`s.
    /// Defaults to `self.access() == ToolAccess::ReadOnly`; external MCP proxies override this
    /// to require an explicit `read_only_hint == true`.
    fn subagent_read_only_allowed(&self) -> bool {
        self.access() == ToolAccess::ReadOnly
    }
    fn parameters_schema(&self) -> Value;
    fn timeout(&self) -> Option<Duration> {
        None
    }
    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput>;
}

/// Restrict-only admission policy for the model-visible tool registry.
///
/// A policy may hide a tool by returning `Err(reason)`. It cannot add tools,
/// widen `ToolAccess`, or affect tools already executing. Implementations are
/// ordinary host/distro code; the kernel never defines a built-in policy.
/// Hosts should keep decisions stable across a session to preserve the
/// Prompt Cache static prefix.
pub trait ToolPolicy: Send + Sync {
    fn admit(&self, tool: &dyn Tool) -> Result<(), String>;
}

/// Deterministic `BTreeMap`-ordered tool registry (stable ordering preserves Prompt Cache prefix).
///
/// - `MainGate` is NEVER registered here.
/// - Optional userspace tools such as `tools::optional::PluginAuthorTool` are NOT registered by
///   default and must be explicitly added by downstream hosts via `.register(...)`.
#[derive(Clone, Default)]
pub struct ToolRegistry {
    tools: BTreeMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    /// Build the default kernel tool set for `ctx`.
    pub fn for_context(ctx: &ToolContext) -> Self {
        let mut reg = Self::default();

        // Read-only physical axiom & source primitives.
        reg.register(Arc::new(source_tools::ListSourcesTool));
        reg.register(Arc::new(source_tools::ReadSourceTool));
        reg.register(Arc::new(source_tools::SearchSourceTool));
        reg.register(Arc::new(source_tools::VerifyQuoteTool));
        reg.register(Arc::new(source_tools::CalcTool));
        reg.register(Arc::new(source_tools::DateDiffTool));
        reg.register(Arc::new(source_tools::CurrentTimeTool));

        // Read-only mounted skill & observation-domain attachment tools.
        if !ctx.plugins.skills().is_empty() {
            reg.register(Arc::new(skill_tools::ReadSkillTool));
        }
        if ctx.attachments.is_some() {
            reg.register(Arc::new(attachment_tools::InspectAttachmentTool));
        }

        // Ring 3 ledger primitives (`MainGate` is never registered).
        let has_ledger_scope =
            ctx.ledgers_root.is_some() || ctx.current_ledger_repo().is_some();
        if has_ledger_scope {
            reg.register(Arc::new(ledger_tools::LedgerWorkspaceTool));
            reg.register(Arc::new(ledger_tools::LedgerReadTool));
            reg.register(Arc::new(ledger_tools::LedgerWriteTool));
            reg.register(Arc::new(ledger_tools::LedgerEditTool));
            reg.register(Arc::new(ledger_tools::LedgerProposeTool));
        }

        // Read-only, non-recursive subagent (only at root depth 0 when a provider exists).
        if ctx.subagent_depth == 0 && ctx.provider.is_some() {
            reg.register(Arc::new(subagent::SubagentTool));
        }

        // Read-only MCP peripheral observation tools (compiled only when `feature = "mcp"`).
        #[cfg(feature = "mcp")]
        for mcp_tool in ctx.mcp_tools.iter() {
            debug_assert_eq!(mcp_tool.access(), ToolAccess::ReadOnly);
            reg.register(Arc::clone(mcp_tool) as Arc<dyn Tool>);
        }

        reg
    }

    /// Derive a strictly read-only, non-recursive tool registry for `subagent` execution.
    ///
    /// Type-level invariant: drops every `WriteBranch` tool, every external MCP tool lacking
    /// `read_only_hint == true`, AND drops `subagent` itself.
    pub fn read_only_for_subagent(&self) -> Self {
        let mut reg = Self::default();
        for (name, tool) in &self.tools {
            if tool.subagent_read_only_allowed() && name != subagent::SUBAGENT_TOOL_NAME {
                reg.tools.insert(name.clone(), Arc::clone(tool));
            }
        }
        reg
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.name().to_string(), tool);
    }

    /// Remove tools refused by a host-supplied admission policy. Restrict-only:
    /// policy cannot introduce tools or alter the remaining tools' metadata.
    pub fn apply_policy(&mut self, policy: &dyn ToolPolicy) {
        self.tools.retain(|_, tool| policy.admit(tool.as_ref()).is_ok());
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn names(&self) -> Vec<String> {
        self.tools.keys().cloned().collect()
    }

    pub fn definitions(&self) -> Vec<ToolDefinitionSpec> {
        self.tools
            .values()
            .map(|t| ToolDefinitionSpec {
                kind: "function".to_string(),
                function: ToolFunctionSpec {
                    name: t.name().to_string(),
                    description: t.description().to_string(),
                    parameters: t.parameters_schema(),
                },
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct DenyOne(&'static str);

    impl ToolPolicy for DenyOne {
        fn admit(&self, tool: &dyn Tool) -> Result<(), String> {
            if tool.name() == self.0 {
                Err(format!("host policy denied {}", self.0))
            } else {
                Ok(())
            }
        }
    }

    #[test]
    fn tool_policy_is_restrict_only_and_removes_tools_from_definitions() {
        let ctx = ToolContext::default();
        let mut registry = ToolRegistry::for_context(&ctx);
        assert!(registry.get("calc").is_some());
        assert!(registry.get("search_source").is_some());
        let before = registry.names().len();

        registry.apply_policy(&DenyOne("calc"));
        assert!(registry.get("calc").is_none());
        assert!(registry.get("search_source").is_some());
        assert_eq!(registry.names().len(), before - 1);
        assert!(registry.definitions().iter().all(|d| d.function.name != "calc"));
    }
}
