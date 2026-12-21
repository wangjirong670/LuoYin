use std::sync::Arc;
use std::time::Duration;

use futures::future::join_all;
use serde_json::Value;
use tokio::sync::RwLock;

use crate::protocol::ToolCall;
use crate::tools::{ToolAccess, ToolContext, ToolOutput, ToolRegistry};

const DEFAULT_TOOL_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Debug, Clone)]
pub struct ToolExecResult {
    pub call_id: String,
    pub name: String,
    pub output: ToolOutput,
}

/// Executes batches of tool calls with read/write concurrency discipline:
/// - `ReadOnly` tools run concurrently under `RwLock::read`.
/// - `WriteBranch` tools run exclusively under `RwLock::write`.
/// - When `read_only_only == true` (e.g. `subagent`), any tool with `!tool.subagent_read_only_allowed()` is rejected.
pub struct ToolExecutor {
    registry: Arc<ToolRegistry>,
    branch_lock: Arc<RwLock<()>>,
    read_only_only: bool,
}

impl ToolExecutor {
    pub fn new(registry: Arc<ToolRegistry>) -> Self {
        Self {
            registry,
            branch_lock: Arc::new(RwLock::new(())),
            read_only_only: false,
        }
    }

    pub fn new_read_only(registry: Arc<ToolRegistry>) -> Self {
        Self {
            registry,
            branch_lock: Arc::new(RwLock::new(())),
            read_only_only: true,
        }
    }

    /// Execute a batch of tool calls while preserving original call order in the returned results.
    pub async fn execute_batch(
        &self,
        calls: &[ToolCall],
        ctx: &ToolContext,
    ) -> Vec<ToolExecResult> {
        let mut results: Vec<Option<ToolExecResult>> = vec![None; calls.len()];
        let mut i = 0usize;

        while i < calls.len() {
            let is_ro = self
                .registry
                .get(&calls[i].function.name)
                .is_some_and(|t| t.access() == ToolAccess::ReadOnly);

            if is_ro {
                let start = i;
                while i < calls.len()
                    && self
                        .registry
                        .get(&calls[i].function.name)
                        .is_some_and(|t| t.access() == ToolAccess::ReadOnly)
                {
                    i += 1;
                }
                let _read_guard = self.branch_lock.read().await;
                let futs = calls[start..i]
                    .iter()
                    .map(|call| self.run_single(call, ctx));
                let batch_out = join_all(futs).await;
                for (offset, res) in batch_out.into_iter().enumerate() {
                    results[start + offset] = Some(res);
                }
            } else {
                let _write_guard = self.branch_lock.write().await;
                results[i] = Some(self.run_single(&calls[i], ctx).await);
                i += 1;
            }
        }

        results
            .into_iter()
            .enumerate()
            .map(|(idx, opt)| {
                opt.unwrap_or_else(|| ToolExecResult {
                    call_id: calls[idx].id.clone(),
                    name: calls[idx].function.name.clone(),
                    output: ToolOutput::err("工具执行结果缺失"),
                })
            })
            .collect()
    }

    async fn run_single(&self, call: &ToolCall, ctx: &ToolContext) -> ToolExecResult {
        let name = call.function.name.clone();
        let Some(tool) = self.registry.get(&name) else {
            return ToolExecResult {
                call_id: call.id.clone(),
                name: name.clone(),
                output: ToolOutput::err(format!("未注册工具 '{name}'")),
            };
        };

        if self.read_only_only && !tool.subagent_read_only_allowed() {
            return ToolExecResult {
                call_id: call.id.clone(),
                name: name.clone(),
                output: ToolOutput::err(format!(
                    "只读执行模式禁止调用非严格只读工具 '{name}'"
                )),
            };
        }

        let args = match parse_arguments(&call.function.arguments) {
            Ok(v) => v,
            Err(msg) => {
                return ToolExecResult {
                    call_id: call.id.clone(),
                    name,
                    output: ToolOutput::err(msg),
                };
            }
        };

        let timeout = tool.timeout().unwrap_or(DEFAULT_TOOL_TIMEOUT);
        let output = tokio::select! {
            _ = ctx.cancel.cancelled() => ToolOutput::err("工具执行已取消"),
            res = tokio::time::timeout(timeout, tool.execute(args, ctx)) => match res {
                Ok(out) => out,
                Err(_) => ToolOutput::err(format!("工具 '{name}' 执行超时（{}s）", timeout.as_secs())),
            }
        };

        ToolExecResult {
            call_id: call.id.clone(),
            name,
            output,
        }
    }
}

fn parse_arguments(raw: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(Value::Object(serde_json::Map::new()));
    }
    let val: Value =
        serde_json::from_str(trimmed).map_err(|e| format!("工具参数不是合法 JSON: {e}"))?;
    if !val.is_object() {
        return Err("工具参数必须为 JSON 对象".to_string());
    }
    Ok(val)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use futures::future::BoxFuture;
    use serde_json::{Value, json};

    use super::*;
    use crate::protocol::ToolCallFunction;
    use crate::tools::Tool;

    struct StubReadOnlyTool {
        name: &'static str,
        allow_subagent: bool,
    }

    impl Tool for StubReadOnlyTool {
        fn name(&self) -> &str {
            self.name
        }

        fn description(&self) -> &str {
            "stub read-only tool for executor guard test"
        }

        fn access(&self) -> ToolAccess {
            ToolAccess::ReadOnly
        }

        fn subagent_read_only_allowed(&self) -> bool {
            self.allow_subagent
        }

        fn parameters_schema(&self) -> Value {
            json!({ "type": "object", "properties": {} })
        }

        fn execute<'a>(&'a self, _args: Value, _ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
            let name = self.name;
            Box::pin(async move { ToolOutput::ok_json(json!({ "ok": true, "tool": name })) })
        }
    }

    #[tokio::test]
    async fn read_only_executor_rejects_disallowed_subagent_tool_even_with_unfiltered_registry() {
        let mut registry = ToolRegistry::default();
        registry.register(Arc::new(StubReadOnlyTool {
            name: "ext_side_effect",
            allow_subagent: false,
        }));
        registry.register(Arc::new(StubReadOnlyTool {
            name: "ext_pure_read",
            allow_subagent: true,
        }));

        let executor = ToolExecutor::new_read_only(Arc::new(registry));
        let calls = vec![
            ToolCall {
                id: "call_1".to_string(),
                kind: "function".to_string(),
                function: ToolCallFunction {
                    name: "ext_side_effect".to_string(),
                    arguments: "{}".to_string(),
                },
            },
            ToolCall {
                id: "call_2".to_string(),
                kind: "function".to_string(),
                function: ToolCallFunction {
                    name: "ext_pure_read".to_string(),
                    arguments: "{}".to_string(),
                },
            },
        ];

        let results = executor
            .execute_batch(&calls, &ToolContext::default())
            .await;
        assert_eq!(results.len(), 2);

        assert_eq!(results[0].call_id, "call_1");
        assert_eq!(results[0].name, "ext_side_effect");
        assert!(
            results[0].output.is_error,
            "subagent_read_only_allowed() == false tool must be rejected by new_read_only"
        );
        assert!(results[0].output.content.contains("非严格只读工具"));

        assert_eq!(results[1].call_id, "call_2");
        assert_eq!(results[1].name, "ext_pure_read");
        assert!(
            !results[1].output.is_error,
            "subagent_read_only_allowed() == true tool must succeed, got: {}",
            results[1].output.content
        );
        assert!(results[1].output.content.contains("ext_pure_read"));
    }
}
