use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::mpsc;

use crate::agent::{AgentConfig, AgentRuntime};
use crate::protocol::ChatMessage;
use crate::tools::{Tool, ToolAccess, ToolContext, ToolOutput, ToolRegistry};

pub const SUBAGENT_TOOL_NAME: &str = "subagent";
const SUBAGENT_DEFAULT_MAX_ROUNDS: usize = 8;
const SUBAGENT_MAX_OUTPUT_BYTES: usize = 32 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SubagentArgs {
    task: String,
    #[serde(default)]
    context: Option<String>,
    /// Optional model alias resolved against `ToolContext::subagent_providers` (defaults to main provider).
    #[serde(default)]
    model: Option<String>,
}

/// Type-level read-only, non-recursive delegated reasoning subagent.
///
/// Enforced invariants:
/// 1. `access()` is `ToolAccess::ReadOnly`.
/// 2. Recursion is forbidden (`ctx.subagent_depth > 0` hard-fails; `subagent` is omitted from child registry).
/// 3. Child registry keeps ONLY `ToolAccess::ReadOnly` tools and runs with `ToolExecutor::new_read_only`.
/// 4. Child `ToolContext` strips `BranchHandle`, `plugins_dir`, and `transcript`.
pub struct SubagentTool;

impl Tool for SubagentTool {
    fn name(&self) -> &str {
        SUBAGENT_TOOL_NAME
    }

    fn description(&self) -> &str {
        "Delegate a read-only research or verification sub-task to an isolated, non-recursive subagent that can only invoke ReadOnly tools."
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn timeout(&self) -> Option<Duration> {
        Some(Duration::from_secs(180))
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "task": { "type": "string" },
                "context": { "type": "string" },
                "model": { "type": "string", "description": "Optional provider alias registered in ToolContext::subagent_providers (defaults to current provider)." }
            },
            "required": ["task"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            if ctx.subagent_depth > 0 {
                return ToolOutput::err("subagent 严禁递归嵌套调用");
            }
            let parsed: SubagentArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("subagent 参数错误: {e}")),
            };
            let provider = match parsed
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                Some(alias) => match ctx.subagent_providers.get(alias) {
                    Some(p) => Arc::clone(p),
                    None => {
                        let available: Vec<&str> =
                            ctx.subagent_providers.keys().map(String::as_str).collect();
                        return ToolOutput::err(format!(
                            "未注册 subagent model 别名 '{alias}'（当前可用别名：{available:?}；留空则使用主会话 Provider）"
                        ));
                    }
                },
                None => match ctx.provider.clone() {
                    Some(p) => p,
                    None => {
                        return ToolOutput::err(
                            "当前运行时未绑定 LLM Provider，无法派生 subagent",
                        );
                    }
                },
            };
            let task = parsed.task.trim();
            if task.is_empty() {
                return ToolOutput::err("subagent task 不能为空");
            }

            let child_ctx = ctx.into_subagent_read_only_context();
            let child_registry = ToolRegistry::for_context(&child_ctx).read_only_for_subagent();

            // Double-check invariants in runtime as well as construction.
            debug_assert!(child_registry.get(SUBAGENT_TOOL_NAME).is_none());

            let system_prompt = build_subagent_system_prompt(child_ctx.skills_index.as_deref());
            let mut user_prompt = task.to_string();
            if let Some(extra) = parsed.context.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
                user_prompt = format!("{user_prompt}\n\n# Context\n{extra}");
            }

            let mut history = vec![
                ChatMessage::system(system_prompt),
                ChatMessage::user(user_prompt),
            ];

            let cfg = AgentConfig {
                max_tool_rounds: SUBAGENT_DEFAULT_MAX_ROUNDS,
                read_only_only: true,
                ..AgentConfig::default()
            };
            let runtime = AgentRuntime::new(provider, Arc::new(child_registry), cfg);

            let (tx, mut rx) = mpsc::channel(64);
            let drain = tokio::spawn(async move {
                while rx.recv().await.is_some() {}
            });

            let outcome = runtime
                .run_turn(&mut history, &child_ctx, None, tx, child_ctx.cancel.clone())
                .await;
            let _ = drain.await;

            match outcome {
                Ok(res) => ToolOutput::ok_json(json!({
                    "answer": truncate_utf8_bytes(&res.final_text, SUBAGENT_MAX_OUTPUT_BYTES),
                    "tool_rounds": res.tool_rounds,
                    "finish_reason": res.finish_reason,
                    "usage": res.usage
                })),
                Err(e) => ToolOutput::err(format!("subagent 执行失败: {e}")),
            }
        })
    }
}

fn build_subagent_system_prompt(skills_index: Option<&str>) -> String {
    let mut base = "\
You are a strictly read-only, non-recursive subagent inside `luoyin`.\n\
You have no write permissions to ledgers, branches, or plugins. Return a concise, evidence-backed response to the delegated task."
        .to_string();
    if let Some(idx) = skills_index
        && !idx.trim().is_empty()
    {
        base.push_str("\n\n# Available Read-Only Skills\n");
        base.push_str(idx.trim());
    }
    base
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s.to_string();
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}…", &s[..end])
}
