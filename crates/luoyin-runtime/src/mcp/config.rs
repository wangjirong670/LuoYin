use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Transport configuration for a read-only external MCP server.
#[derive(Clone, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum McpTransport {
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
    },
    Http {
        url: String,
        #[serde(default)]
        headers: BTreeMap<String, String>,
    },
}

impl std::fmt::Debug for McpTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stdio { command, args, env } => {
                let redacted_env: BTreeMap<&String, &str> =
                    env.keys().map(|k| (k, "[REDACTED]")).collect();
                f.debug_struct("Stdio")
                    .field("command", command)
                    .field("args", args)
                    .field("env", &redacted_env)
                    .finish()
            }
            Self::Http { url, headers } => {
                let redacted_headers: BTreeMap<&String, &str> =
                    headers.keys().map(|k| (k, "[REDACTED]")).collect();
                f.debug_struct("Http")
                    .field("url", url)
                    .field("headers", &redacted_headers)
                    .finish()
            }
        }
    }
}

/// MCP server definition parsed from `.mcp.json` (read-only peripheral observation bus).
#[derive(Clone, Serialize, Deserialize)]
pub struct McpServerConfig {
    pub name: String,
    #[serde(flatten)]
    pub transport: McpTransport,
    /// Optional server-wide declaration that all exposed remote tools are side-effect-free read-only.
    /// Defaults to `false` so unannotated external tools are excluded from strictly read-only `subagent`s.
    #[serde(default)]
    pub read_only: bool,
}

impl McpServerConfig {
    /// Construct a stdio MCP server configuration (`read_only` defaults to `false`).
    pub fn stdio(
        name: impl Into<String>,
        command: impl Into<String>,
        args: Vec<String>,
        env: BTreeMap<String, String>,
    ) -> Self {
        Self {
            name: name.into(),
            transport: McpTransport::Stdio {
                command: command.into(),
                args,
                env,
            },
            read_only: false,
        }
    }

    /// Construct a Streamable HTTP MCP server configuration (`read_only` defaults to `false`).
    pub fn http(
        name: impl Into<String>,
        url: impl Into<String>,
        headers: BTreeMap<String, String>,
    ) -> Self {
        Self {
            name: name.into(),
            transport: McpTransport::Http {
                url: url.into(),
                headers,
            },
            read_only: false,
        }
    }

    pub fn with_read_only(mut self, read_only: bool) -> Self {
        self.read_only = read_only;
        self
    }
}

impl std::fmt::Debug for McpServerConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServerConfig")
            .field("name", &self.name)
            .field("transport", &self.transport)
            .field("read_only", &self.read_only)
            .finish()
    }
}

#[derive(Debug, Deserialize)]
struct RawMcpFile {
    #[serde(default, rename = "mcpServers")]
    mcp_servers: BTreeMap<String, RawMcpServerEntry>,
}

#[derive(Debug, Deserialize)]
struct RawMcpServerEntry {
    #[serde(default, rename = "type")]
    transport_type: Option<String>,
    #[serde(default)]
    command: Option<String>,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    headers: BTreeMap<String, String>,
    #[serde(default)]
    read_only: bool,
}

/// Parse a `.mcp.json` file into validated `stdio` or `Streamable HTTP` `McpServerConfig` entries.
pub fn parse_mcp_config_file(path: &Path) -> Result<Vec<McpServerConfig>, String> {
    let raw = fs::read_to_string(path)
        .map_err(|e| format!("读取 MCP 配置 '{}' 失败: {e}", path.display()))?;
    parse_mcp_config_str(&raw, &path.display().to_string())
}

/// Parse a `.mcp.json` JSON string into validated `McpServerConfig` entries.
pub fn parse_mcp_config_str(raw: &str, source_label: &str) -> Result<Vec<McpServerConfig>, String> {
    let parsed: RawMcpFile = serde_json::from_str(raw)
        .map_err(|e| format!("解析 MCP 配置 '{source_label}' JSON 失败: {e}"))?;
    let mut out = Vec::with_capacity(parsed.mcp_servers.len());

    for (name, entry) in parsed.mcp_servers {
        let kind_norm = entry
            .transport_type
            .as_deref()
            .map(|s| s.trim().to_ascii_lowercase());

        let is_http = match kind_norm.as_deref() {
            Some("http" | "streamable-http" | "streamable_http") => true,
            Some("stdio") => false,
            Some(other) => {
                return Err(format!(
                    "MCP server '{name}' 不支持的传输类型 '{other}'（仅支持 stdio / http）"
                ));
            }
            None => entry.url.as_deref().is_some_and(|u| !u.trim().is_empty()),
        };

        let transport = if is_http {
            let url = entry
                .url
                .as_deref()
                .map(str::trim)
                .filter(|u| !u.is_empty())
                .ok_or_else(|| format!("MCP HTTP server '{name}' 缺少非空 url"))?;
            if !(url.starts_with("http://") || url.starts_with("https://")) {
                return Err(format!(
                    "MCP HTTP server '{name}' 的 url 必须以 http:// 或 https:// 开头"
                ));
            }
            McpTransport::Http {
                url: url.to_string(),
                headers: entry.headers,
            }
        } else {
            let cmd = entry
                .command
                .as_deref()
                .map(str::trim)
                .filter(|c| !c.is_empty())
                .ok_or_else(|| format!("MCP server '{name}' 缺少非空 command 或 url"))?;
            McpTransport::Stdio {
                command: cmd.to_string(),
                args: entry.args,
                env: entry.env,
            }
        };

        out.push(McpServerConfig {
            name,
            transport,
            read_only: entry.read_only,
        });
    }

    Ok(out)
}
