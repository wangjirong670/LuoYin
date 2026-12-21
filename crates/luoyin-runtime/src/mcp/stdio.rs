use std::collections::BTreeMap;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

pub use crate::mcp::McpRemoteToolSpec;
use crate::mcp::parse_tools_list_result;

const RPC_TIMEOUT: Duration = Duration::from_secs(30);

struct StdioIo {
    _child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

/// Minimal async JSON-RPC 2.0 over stdio client for the read-only MCP observation bus.
pub struct McpStdioClient {
    server_name: String,
    io: Mutex<StdioIo>,
    next_id: AtomicU64,
}

impl McpStdioClient {
    pub async fn connect(
        server_name: &str,
        command: &str,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<Arc<Self>, String> {
        let mut cmd = Command::new(command);
        cmd.args(args)
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        let mut child = cmd.spawn().map_err(|e| {
            format!("启动 MCP stdio 进程 '{server_name}' ({command}) 失败: {e}")
        })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| format!("MCP 进程 '{server_name}' 无法获取 stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| format!("MCP 进程 '{server_name}' 无法获取 stdout"))?;

        let client = Arc::new(Self {
            server_name: server_name.to_string(),
            io: Mutex::new(StdioIo {
                _child: child,
                stdin,
                stdout: BufReader::new(stdout),
            }),
            next_id: AtomicU64::new(1),
        });

        let cancel = CancellationToken::new();
        client
            .request(
                "initialize",
                json!({
                    "protocolVersion": "2024-11-05",
                    "capabilities": {},
                    "clientInfo": { "name": "luoyin-runtime", "version": env!("CARGO_PKG_VERSION") }
                }),
                &cancel,
            )
            .await?;
        client.notify("notifications/initialized", json!({})).await?;

        Ok(client)
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    pub async fn list_tools(&self) -> Result<Vec<McpRemoteToolSpec>, String> {
        let cancel = CancellationToken::new();
        let res = self.request("tools/list", json!({}), &cancel).await?;
        Ok(parse_tools_list_result(&res))
    }

    pub async fn call_tool(
        &self,
        remote_name: &str,
        arguments: Value,
        cancel: &CancellationToken,
    ) -> Result<Value, String> {
        self.request(
            "tools/call",
            json!({
                "name": remote_name,
                "arguments": arguments
            }),
            cancel,
        )
        .await
    }

    async fn notify(&self, method: &str, params: Value) -> Result<(), String> {
        let mut io = self.io.lock().await;
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });
        let mut line = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
        line.push('\n');
        io.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("写入 MCP 通知失败: {e}"))?;
        io.stdin
            .flush()
            .await
            .map_err(|e| format!("刷新 MCP stdin 失败: {e}"))?;
        Ok(())
    }

    async fn request(
        &self,
        method: &str,
        params: Value,
        cancel: &CancellationToken,
    ) -> Result<Value, String> {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        let mut line = serde_json::to_string(&payload).map_err(|e| e.to_string())?;
        line.push('\n');

        let mut io = self.io.lock().await;
        io.stdin
            .write_all(line.as_bytes())
            .await
            .map_err(|e| format!("写入 MCP 请求 '{method}' 失败: {e}"))?;
        io.stdin
            .flush()
            .await
            .map_err(|e| format!("刷新 MCP stdin 失败: {e}"))?;

        let read_fut = async {
            let mut buf = String::new();
            loop {
                buf.clear();
                let n = io
                    .stdout
                    .read_line(&mut buf)
                    .await
                    .map_err(|e| format!("读取 MCP 响应失败: {e}"))?;
                if n == 0 {
                    return Err(format!(
                        "MCP 进程 '{}' 在响应 '{method}' 前退出",
                        self.server_name
                    ));
                }
                let trimmed = buf.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                if val.get("id").and_then(Value::as_u64) != Some(id) {
                    continue;
                }
                if let Some(err) = val.get("error") {
                    return Err(format!("MCP RPC 错误 ({method}): {err}"));
                }
                return Ok(val.get("result").cloned().unwrap_or(Value::Null));
            }
        };

        tokio::select! {
            _ = cancel.cancelled() => Err(format!("MCP 请求 '{method}' 已取消")),
            res = tokio::time::timeout(RPC_TIMEOUT, read_fut) => match res {
                Ok(inner) => inner,
                Err(_) => Err(format!("MCP 请求 '{method}' 超时（{}s）", RPC_TIMEOUT.as_secs())),
            }
        }
    }
}
