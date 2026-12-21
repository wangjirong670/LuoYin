pub mod config;
pub mod http;
pub mod stdio;

use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use futures::future::BoxFuture;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio_util::sync::CancellationToken;

use crate::mcp::config::{McpServerConfig, McpTransport};
use crate::mcp::http::McpHttpClient;
use crate::mcp::stdio::McpStdioClient;
use crate::tools::{Tool, ToolAccess, ToolContext, ToolOutput};

/// Inline byte threshold for MCP tool outputs; larger payloads spill or truncate safely.
pub const MCP_INLINE_MAX_BYTES: usize = 16 * 1024;
/// UTF-8 safe preview byte budget returned inline when an MCP output exceeds `MCP_INLINE_MAX_BYTES`.
pub const MCP_PREVIEW_MAX_BYTES: usize = 4 * 1024;

/// Remote tool descriptor returned by an MCP server's `tools/list`.
#[derive(Debug, Clone)]
pub struct McpRemoteToolSpec {
    pub name: String,
    pub description: String,
    pub input_schema: Value,
    /// Parsed from `annotations.readOnlyHint` (defaults to `false`).
    pub read_only_hint: bool,
}

pub(crate) fn parse_tools_list_result(res: &Value) -> Vec<McpRemoteToolSpec> {
    let tools_arr = res
        .get("tools")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    let mut out = Vec::with_capacity(tools_arr.len());
    for t in tools_arr {
        let Some(name) = t.get("name").and_then(Value::as_str).map(ToOwned::to_owned) else {
            continue;
        };
        let description = t
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let input_schema = t
            .get("inputSchema")
            .cloned()
            .unwrap_or_else(|| json!({ "type": "object", "properties": {} }));
        let read_only_hint = t
            .get("annotations")
            .and_then(|a| a.get("readOnlyHint"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        out.push(McpRemoteToolSpec {
            name,
            description,
            input_schema,
            read_only_hint,
        });
    }
    out
}

/// Unified read-only MCP client over either `stdio` or `Streamable HTTP`.
#[derive(Clone)]
pub enum McpClient {
    Stdio(Arc<McpStdioClient>),
    Http(Arc<McpHttpClient>),
}

impl From<Arc<McpStdioClient>> for McpClient {
    fn from(value: Arc<McpStdioClient>) -> Self {
        Self::Stdio(value)
    }
}

impl From<Arc<McpHttpClient>> for McpClient {
    fn from(value: Arc<McpHttpClient>) -> Self {
        Self::Http(value)
    }
}

impl McpClient {
    pub async fn connect(config: &McpServerConfig) -> Result<Self, String> {
        match &config.transport {
            McpTransport::Stdio { command, args, env } => {
                McpStdioClient::connect(&config.name, command, args, env)
                    .await
                    .map(Self::Stdio)
            }
            McpTransport::Http { url, headers } => {
                McpHttpClient::connect(&config.name, url, headers)
                    .await
                    .map(Self::Http)
            }
        }
    }

    pub fn server_name(&self) -> &str {
        match self {
            Self::Stdio(c) => c.server_name(),
            Self::Http(c) => c.server_name(),
        }
    }

    pub async fn list_tools(&self) -> Result<Vec<McpRemoteToolSpec>, String> {
        match self {
            Self::Stdio(c) => c.list_tools().await,
            Self::Http(c) => c.list_tools().await,
        }
    }

    pub async fn call_tool(
        &self,
        remote_name: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<Value, String> {
        match self {
            Self::Stdio(c) => c.call_tool(remote_name, arguments, cancel).await,
            Self::Http(c) => c.call_tool(remote_name, arguments, cancel).await,
        }
    }
}

/// Read-only observation-domain proxy wrapping one external MCP tool.
///
/// Hard invariants:
/// 1. `access()` is unconditionally `ToolAccess::ReadOnly`.
/// 2. Returned JSON is explicitly tagged `observation_domain: true, verification_eligible: false`
///    and can NEVER directly grant a deterministic `VerifyReport` `PASS`.
/// 3. Oversized outputs (> 16 KiB) are bounded (spilled out-of-repo under `data_dir/mcp_outputs/`
///    or truncated to 4 KiB preview) so external tools cannot blow up context or JSONL transcripts.
/// 4. Inside strictly read-only `subagent`s, only tools with `read_only_hint == true` are allowed.
pub struct McpProxyTool {
    exposed_name: String,
    remote_name: String,
    server_name: String,
    description: String,
    input_schema: Value,
    read_only_hint: bool,
    client: McpClient,
    spill_dir: Option<PathBuf>,
}

impl std::fmt::Debug for McpProxyTool {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpProxyTool")
            .field("exposed_name", &self.exposed_name)
            .field("server_name", &self.server_name)
            .field("remote_name", &self.remote_name)
            .field("read_only_hint", &self.read_only_hint)
            .finish()
    }
}

impl McpProxyTool {
    pub fn new(client: impl Into<McpClient>, spec: McpRemoteToolSpec) -> Self {
        Self::with_spill_dir(client, spec, None)
    }

    pub fn with_spill_dir(
        client: impl Into<McpClient>,
        spec: McpRemoteToolSpec,
        data_dir: Option<&Path>,
    ) -> Self {
        let client = client.into();
        let server_name = client.server_name().to_string();
        let exposed_name = build_mcp_tool_name(&server_name, &spec.name);
        let desc = if spec.description.trim().is_empty() {
            format!(
                "[MCP ReadOnly Observation · {server_name}] External tool '{}'. Output is observation-domain only.",
                spec.name
            )
        } else {
            format!(
                "[MCP ReadOnly Observation · {server_name}] {} (Observation-domain only; never grants verification PASS.)",
                spec.description.trim()
            )
        };
        Self {
            exposed_name,
            remote_name: spec.name,
            server_name,
            description: desc,
            input_schema: spec.input_schema,
            read_only_hint: spec.read_only_hint,
            client,
            spill_dir: data_dir.map(|d| d.join("mcp_outputs")),
        }
    }

    pub fn read_only_hint(&self) -> bool {
        self.read_only_hint
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    pub fn remote_name(&self) -> &str {
        &self.remote_name
    }
}

impl Tool for McpProxyTool {
    fn name(&self) -> &str {
        &self.exposed_name
    }

    fn description(&self) -> &str {
        &self.description
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn subagent_read_only_allowed(&self) -> bool {
        self.read_only_hint
    }

    fn timeout(&self) -> Option<Duration> {
        Some(Duration::from_secs(35))
    }

    fn parameters_schema(&self) -> Value {
        self.input_schema.clone()
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            match self
                .client
                .call_tool(&self.remote_name, args, &ctx.cancel)
                .await
            {
                Ok(result) => format_bounded_mcp_output(
                    &self.server_name,
                    &self.remote_name,
                    &result,
                    self.spill_dir.as_deref(),
                ),
                Err(e) => ToolOutput::err(format!(
                    "MCP 只读观察工具 '{}/{}' 调用失败: {e}",
                    self.server_name, self.remote_name
                )),
            }
        })
    }
}

/// Manages read-only MCP connections (`stdio` and `Streamable HTTP`) and exposes wrapped `McpProxyTool`s.
#[derive(Default)]
pub struct McpManager {
    clients: Vec<McpClient>,
    tools: Vec<Arc<McpProxyTool>>,
}

impl McpManager {
    pub fn new() -> Self {
        Self::default()
    }

    /// Connect all configured MCP servers and enumerate their read-only observation tools.
    pub async fn connect_all(configs: &[McpServerConfig]) -> (Self, Vec<String>) {
        Self::connect_all_with_data_dir(configs, None).await
    }

    /// Connect all configured MCP servers with an optional out-of-repo `data_dir` for oversized spills.
    pub async fn connect_all_with_data_dir(
        configs: &[McpServerConfig],
        data_dir: Option<&Path>,
    ) -> (Self, Vec<String>) {
        let mut manager = Self::default();
        let mut diagnostics = Vec::new();

        for cfg in configs {
            match McpClient::connect(cfg).await {
                Ok(client) => match client.list_tools().await {
                    Ok(specs) => {
                        for mut spec in specs {
                            spec.read_only_hint = cfg.read_only || spec.read_only_hint;
                            manager.tools.push(Arc::new(McpProxyTool::with_spill_dir(
                                client.clone(),
                                spec,
                                data_dir,
                            )));
                        }
                        manager.clients.push(client);
                    }
                    Err(e) => diagnostics.push(format!("MCP '{}' 列举工具失败: {e}", cfg.name)),
                },
                Err(e) => diagnostics.push(e),
            }
        }
        (manager, diagnostics)
    }

    pub fn tools(&self) -> Arc<Vec<Arc<McpProxyTool>>> {
        Arc::new(self.tools.clone())
    }
}

fn format_bounded_mcp_output(
    server_name: &str,
    remote_name: &str,
    result: &Value,
    spill_dir: Option<&Path>,
) -> ToolOutput {
    let is_error = result
        .get("isError")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let serialized = serde_json::to_string(result).unwrap_or_else(|_| "null".to_string());
    let total_bytes = serialized.len();

    let payload = if total_bytes > MCP_INLINE_MAX_BYTES {
        let preview = truncate_utf8_bytes(&serialized, MCP_PREVIEW_MAX_BYTES);
        let mut hasher = Sha256::new();
        hasher.update(serialized.as_bytes());
        let sha256 = format!("{:x}", hasher.finalize());

        if let Some(dir) = spill_dir
            && fs::create_dir_all(dir).is_ok()
        {
            let spill_path = dir.join(format!("{sha256}.json"));
            if fs::write(&spill_path, serialized.as_bytes()).is_ok() {
                json!({
                    "observation_domain": true,
                    "verification_eligible": false,
                    "mcp_server": server_name,
                    "mcp_tool": remote_name,
                    "spilled": true,
                    "truncated": false,
                    "spill_path": spill_path.display().to_string(),
                    "sha256": sha256,
                    "total_bytes": total_bytes,
                    "preview": preview
                })
            } else {
                json!({
                    "observation_domain": true,
                    "verification_eligible": false,
                    "mcp_server": server_name,
                    "mcp_tool": remote_name,
                    "spilled": false,
                    "truncated": true,
                    "sha256": sha256,
                    "total_bytes": total_bytes,
                    "preview": preview
                })
            }
        } else {
            json!({
                "observation_domain": true,
                "verification_eligible": false,
                "mcp_server": server_name,
                "mcp_tool": remote_name,
                "spilled": false,
                "truncated": true,
                "sha256": sha256,
                "total_bytes": total_bytes,
                "preview": preview
            })
        }
    } else {
        json!({
            "observation_domain": true,
            "verification_eligible": false,
            "mcp_server": server_name,
            "mcp_tool": remote_name,
            "spilled": false,
            "truncated": false,
            "total_bytes": total_bytes,
            "result": result
        })
    };

    ToolOutput {
        content: payload.to_string(),
        is_error,
        attachments: Vec::new(),
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

pub fn build_mcp_tool_name(server: &str, tool: &str) -> String {
    format!(
        "mcp__{}__{}",
        sanitize_mcp_segment(server),
        sanitize_mcp_segment(tool)
    )
}

fn sanitize_mcp_segment(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' {
            out.push(ch.to_ascii_lowercase());
        } else {
            out.push('_');
        }
    }
    let trimmed = out.trim_matches('_');
    if trimmed.is_empty() {
        "x".to_string()
    } else {
        trimmed.to_string()
    }
}
