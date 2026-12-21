use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use eventsource_stream::Eventsource;
use futures::StreamExt;
use reqwest::Client;
use reqwest::header::{ACCEPT, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use serde_json::{Value, json};
use tokio::sync::RwLock;
use tokio_util::sync::CancellationToken;

use crate::mcp::{McpRemoteToolSpec, parse_tools_list_result};

const HTTP_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);
const HTTP_RPC_TIMEOUT: Duration = Duration::from_secs(30);
const MCP_SESSION_HEADER: &str = "mcp-session-id";
const MCP_PROTOCOL_VERSION: &str = "2024-11-05";

/// Minimal async JSON-RPC 2.0 over Streamable HTTP client for the read-only MCP observation bus.
pub struct McpHttpClient {
    server_name: String,
    url: String,
    custom_headers: HeaderMap,
    client: Client,
    session_id: RwLock<Option<String>>,
    next_id: AtomicU64,
}

impl McpHttpClient {
    pub async fn connect(
        server_name: &str,
        url: &str,
        headers: &BTreeMap<String, String>,
    ) -> Result<Arc<Self>, String> {
        let mut custom_headers = HeaderMap::new();
        for (raw_name, raw_val) in headers {
            let header_name = HeaderName::from_bytes(raw_name.trim().as_bytes()).map_err(|_| {
                format!("MCP HTTP server '{server_name}' 包含非法请求头名称 '{raw_name}'")
            })?;
            let header_val = HeaderValue::from_str(raw_val).map_err(|_| {
                format!("MCP HTTP server '{server_name}' 请求头 '{raw_name}' 包含非法字符")
            })?;
            custom_headers.insert(header_name, header_val);
        }

        let client = Client::builder()
            .connect_timeout(HTTP_CONNECT_TIMEOUT)
            .build()
            .map_err(|e| format!("初始化 MCP HTTP 客户端 '{server_name}' 失败: {e}"))?;

        let this = Arc::new(Self {
            server_name: server_name.to_string(),
            url: url.trim().to_string(),
            custom_headers,
            client,
            session_id: RwLock::new(None),
            next_id: AtomicU64::new(1),
        });

        let cancel = CancellationToken::new();
        this.request(
            "initialize",
            json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": { "name": "luoyin-runtime", "version": env!("CARGO_PKG_VERSION") }
            }),
            &cancel,
        )
        .await?;

        this.notify("notifications/initialized", json!({}), &cancel)
            .await?;

        Ok(this)
    }

    pub fn server_name(&self) -> &str {
        &self.server_name
    }

    pub async fn session_id(&self) -> Option<String> {
        self.session_id.read().await.clone()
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

    async fn build_post(&self, payload: &Value) -> Result<reqwest::RequestBuilder, String> {
        let mut headers = self.custom_headers.clone();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        headers.insert(
            ACCEPT,
            HeaderValue::from_static("application/json, text/event-stream"),
        );

        if let Some(sid) = self.session_id.read().await.as_deref() {
            let sid_val = HeaderValue::from_str(sid).map_err(|_| {
                format!(
                    "MCP HTTP server '{}' 返回的 Mcp-Session-Id 含非法头字符",
                    self.server_name
                )
            })?;
            headers.insert(HeaderName::from_static(MCP_SESSION_HEADER), sid_val);
        }

        Ok(self.client.post(&self.url).headers(headers).json(payload))
    }

    async fn capture_session_id(&self, resp: &reqwest::Response) {
        if let Some(val) = resp
            .headers()
            .get(MCP_SESSION_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let mut guard = self.session_id.write().await;
            *guard = Some(val.to_string());
        }
    }

    async fn notify(
        &self,
        method: &str,
        params: Value,
        cancel: &CancellationToken,
    ) -> Result<(), String> {
        let payload = json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params
        });
        let req = self.build_post(&payload).await?;
        let resp = tokio::select! {
            _ = cancel.cancelled() => return Err(format!("MCP HTTP 通知 '{method}' 已取消")),
            res = tokio::time::timeout(HTTP_RPC_TIMEOUT, req.send()) => match res {
                Ok(Ok(r)) => r,
                Ok(Err(e)) => return Err(format!("发送 MCP HTTP 通知 '{method}' 失败: {e}")),
                Err(_) => return Err(format!("MCP HTTP 通知 '{method}' 超时（{}s）", HTTP_RPC_TIMEOUT.as_secs())),
            }
        };

        self.capture_session_id(&resp).await;

        if !resp.status().is_success() {
            let status = resp.status();
            let body = resp.text().await.unwrap_or_default();
            let snippet: String = body.chars().take(400).collect();
            return Err(format!(
                "MCP HTTP 通知 '{method}' 返回 HTTP {status}: {snippet}"
            ));
        }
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

        let req = self.build_post(&payload).await?;
        let exec_fut = async {
            let resp = req
                .send()
                .await
                .map_err(|e| format!("MCP HTTP 请求 '{method}' 失败: {e}"))?;

            self.capture_session_id(&resp).await;

            if !resp.status().is_success() {
                let status = resp.status();
                let body = resp.text().await.unwrap_or_default();
                let snippet: String = body.chars().take(400).collect();
                return Err(format!(
                    "MCP HTTP 请求 '{method}' 返回 HTTP {status}: {snippet}"
                ));
            }

            let content_type = resp
                .headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("")
                .to_ascii_lowercase();

            if content_type.contains("text/event-stream") {
                read_sse_jsonrpc_response(resp, id, method).await
            } else {
                let text = resp
                    .text()
                    .await
                    .map_err(|e| format!("读取 MCP HTTP 响应体失败 ({method}): {e}"))?;
                parse_json_rpc_payload(&text, id, method)
            }
        };

        tokio::select! {
            _ = cancel.cancelled() => Err(format!("MCP HTTP 请求 '{method}' 已取消")),
            res = tokio::time::timeout(HTTP_RPC_TIMEOUT, exec_fut) => match res {
                Ok(inner) => inner,
                Err(_) => Err(format!("MCP HTTP 请求 '{method}' 超时（{}s）", HTTP_RPC_TIMEOUT.as_secs())),
            }
        }
    }
}

async fn read_sse_jsonrpc_response(
    resp: reqwest::Response,
    expected_id: u64,
    method: &str,
) -> Result<Value, String> {
    let mut stream = resp.bytes_stream().eventsource();
    while let Some(item) = stream.next().await {
        let ev = item.map_err(|e| format!("解析 MCP HTTP SSE 流失败 ({method}): {e}"))?;
        let data = ev.data.trim();
        if data.is_empty() || data == "[DONE]" {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        if let Some(found) = extract_matching_jsonrpc(&val, expected_id, method) {
            return found;
        }
    }
    Err(format!(
        "MCP HTTP SSE 流在收到 '{method}' (id={expected_id}) 响应前结束"
    ))
}

fn parse_json_rpc_payload(raw: &str, expected_id: u64, method: &str) -> Result<Value, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!("MCP HTTP '{method}' 返回空响应体"));
    }
    let val: Value = serde_json::from_str(trimmed)
        .map_err(|e| format!("解析 MCP HTTP JSON 响应失败 ({method}): {e}"))?;

    if let Some(found) = extract_matching_jsonrpc(&val, expected_id, method) {
        return found;
    }

    Err(format!(
        "MCP HTTP '{method}' 响应中缺少匹配的 JSON-RPC id={expected_id}"
    ))
}

fn extract_matching_jsonrpc(
    val: &Value,
    expected_id: u64,
    method: &str,
) -> Option<Result<Value, String>> {
    if let Some(arr) = val.as_array() {
        for item in arr {
            if let Some(res) = extract_matching_jsonrpc(item, expected_id, method) {
                return Some(res);
            }
        }
        return None;
    }

    if !jsonrpc_id_matches(val.get("id"), expected_id) {
        return None;
    }

    if let Some(err) = val.get("error") {
        return Some(Err(format!("MCP HTTP RPC 错误 ({method}): {err}")));
    }

    Some(Ok(val.get("result").cloned().unwrap_or(Value::Null)))
}

fn jsonrpc_id_matches(id_val: Option<&Value>, expected_id: u64) -> bool {
    match id_val {
        Some(Value::Number(n)) => n.as_u64() == Some(expected_id),
        Some(Value::String(s)) => s.parse::<u64>().ok() == Some(expected_id),
        _ => false,
    }
}
