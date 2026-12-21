use std::collections::BTreeMap;
use std::time::Duration;

use eventsource_stream::Eventsource;
use futures::StreamExt;
use futures::future::BoxFuture;
use serde_json::{Value, json};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::protocol::{
    ChatMessage, FinishReason, Role, StreamEvent, TokenUsage, ToolCall, ToolCallFunction,
};
use crate::provider::sse::{build_http_client, load_image_base64_parts, read_error_body, trim_base_url};
use crate::provider::{
    ChatRequestOptions, Provider, ProviderConfig, ToolDefinitionSpec, send_terminal_done,
    send_terminal_error, send_terminal_interrupted,
};

const DEFAULT_ANTHROPIC_VERSION: &str = "2023-06-01";
const DEFAULT_MAX_TOKENS: u32 = 4096;
const POST_STOP_TAIL_TIMEOUT: Duration = Duration::from_millis(200);

#[derive(Clone)]
pub struct AnthropicMessagesProvider {
    client: reqwest::Client,
    endpoint: String,
    api_key: String,
    model: String,
    max_tokens: u32,
    anthropic_version: String,
}

impl AnthropicMessagesProvider {
    pub fn new(config: ProviderConfig) -> Result<Self, String> {
        let base = trim_base_url(&config.base_url);
        let endpoint = if base.ends_with("/v1/messages") || base.ends_with("/messages") {
            base
        } else if base.ends_with("/v1") {
            format!("{base}/messages")
        } else {
            format!("{base}/v1/messages")
        };
        Ok(Self {
            client: build_http_client()?,
            endpoint,
            api_key: config.api_key,
            model: config.model,
            max_tokens: config.max_tokens.unwrap_or(DEFAULT_MAX_TOKENS),
            anthropic_version: config
                .anthropic_version
                .unwrap_or_else(|| DEFAULT_ANTHROPIC_VERSION.to_string()),
        })
    }

    /// Build Anthropic Messages JSON payload with explicit `cache_control: {"type": "ephemeral"}`
    /// on the static system prefix and trailing tool definition for Prompt Cache stability.
    pub fn build_request_body(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDefinitionSpec],
        options: &ChatRequestOptions,
    ) -> Value {
        let mut system_blocks = Vec::new();
        let mut api_messages: Vec<Value> = Vec::new();

        for msg in messages {
            match msg.role {
                Role::System => {
                    if !msg.content.trim().is_empty() {
                        system_blocks.push(json!({
                            "type": "text",
                            "text": msg.content,
                            "cache_control": { "type": "ephemeral" }
                        }));
                    }
                }
                Role::User => {
                    let images =
                        load_image_base64_parts(&msg.attachments, options.attachments.as_ref());
                    let mut content = Vec::new();
                    if !msg.content.is_empty() {
                        content.push(json!({ "type": "text", "text": msg.content }));
                    }
                    for (mime, b64) in images {
                        content.push(json!({
                            "type": "image",
                            "source": {
                                "type": "base64",
                                "media_type": mime,
                                "data": b64
                            }
                        }));
                    }
                    if content.is_empty() {
                        content.push(json!({ "type": "text", "text": "" }));
                    }
                    // Safety net: coalesce consecutive `user` messages so Anthropic's strict
                    // alternating-role requirement can never fail with HTTP 400.
                    let can_merge_user = api_messages.last().is_some_and(|last| {
                        last.get("role").and_then(Value::as_str) == Some("user")
                            && last.get("content").and_then(Value::as_array).is_some()
                    });
                    if can_merge_user {
                        if let Some(arr) = api_messages
                            .last_mut()
                            .and_then(|m| m.get_mut("content"))
                            .and_then(Value::as_array_mut)
                        {
                            arr.extend(content);
                        }
                    } else {
                        api_messages.push(json!({ "role": "user", "content": content }));
                    }
                }
                Role::Assistant => {
                    let mut content = Vec::new();
                    if !msg.content.is_empty() {
                        content.push(json!({ "type": "text", "text": msg.content }));
                    }
                    if let Some(calls) = &msg.tool_calls {
                        for call in calls {
                            let input_val: Value =
                                serde_json::from_str(&call.function.arguments)
                                    .unwrap_or_else(|_| json!({}));
                            content.push(json!({
                                "type": "tool_use",
                                "id": call.id,
                                "name": call.function.name,
                                "input": input_val
                            }));
                        }
                    }
                    api_messages.push(json!({ "role": "assistant", "content": content }));
                }
                Role::Tool => {
                    let images =
                        load_image_base64_parts(&msg.attachments, options.attachments.as_ref());
                    let content_val = if images.is_empty() {
                        json!(msg.content)
                    } else {
                        let mut parts = vec![json!({ "type": "text", "text": msg.content })];
                        for (mime, b64) in images {
                            parts.push(json!({
                                "type": "image",
                                "source": {
                                    "type": "base64",
                                    "media_type": mime,
                                    "data": b64
                                }
                            }));
                        }
                        Value::Array(parts)
                    };
                    let block = json!({
                        "type": "tool_result",
                        "tool_use_id": msg.tool_call_id.as_deref().unwrap_or(""),
                        "content": content_val
                    });
                    // Coalesce consecutive tool results (or trailing user blocks) into one user
                    // message as Anthropic requires.
                    let can_append = api_messages.last().is_some_and(|last| {
                        last.get("role").and_then(Value::as_str) == Some("user")
                            && last.get("content").and_then(Value::as_array).is_some()
                    });
                    if can_append {
                        if let Some(arr) = api_messages
                            .last_mut()
                            .and_then(|m| m.get_mut("content"))
                            .and_then(Value::as_array_mut)
                        {
                            arr.push(block);
                        }
                    } else {
                        api_messages.push(json!({ "role": "user", "content": [block] }));
                    }
                }
            }
        }

        let mut body = json!({
            "model": self.model,
            "max_tokens": self.max_tokens,
            "messages": api_messages,
            "stream": true,
        });
        if !system_blocks.is_empty() {
            body["system"] = Value::Array(system_blocks);
        }
        if !tools.is_empty() {
            let last_idx = tools.len() - 1;
            let anthropic_tools: Vec<Value> = tools
                .iter()
                .enumerate()
                .map(|(i, t)| {
                    let mut tool_val = json!({
                        "name": t.function.name,
                        "description": t.function.description,
                        "input_schema": t.function.parameters,
                    });
                    if i == last_idx {
                        tool_val["cache_control"] = json!({ "type": "ephemeral" });
                    }
                    tool_val
                })
                .collect();
            body["tools"] = Value::Array(anthropic_tools);
        }
        body
    }
}

impl Provider for AnthropicMessagesProvider {
    fn name(&self) -> &'static str {
        "anthropic_messages"
    }

    fn stream_chat<'a>(
        &'a self,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinitionSpec>,
        options: ChatRequestOptions,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            let body = self.build_request_body(&messages, &tools, &options);
            let req = self
                .client
                .post(&self.endpoint)
                .header("x-api-key", &self.api_key)
                .header("anthropic-version", &self.anthropic_version)
                .json(&body);

            let resp = tokio::select! {
                _ = cancel.cancelled() => {
                    send_terminal_interrupted(&tx, "请求已取消").await;
                    return;
                }
                res = req.send() => match res {
                    Ok(r) => r,
                    Err(e) => {
                        send_terminal_error(&tx, format!("Anthropic Messages 请求失败: {e}")).await;
                        return;
                    }
                }
            };

            if !resp.status().is_success() {
                let err = read_error_body(resp).await;
                send_terminal_error(&tx, format!("Anthropic Messages 上游错误: {err}")).await;
                return;
            }

            let mut stream = resp.bytes_stream().eventsource();
            let mut tool_blocks: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
            let mut usage = TokenUsage::default();
            let mut finish_reason = FinishReason::Stop;
            let mut saw_stop_reason = false;

            loop {
                let next_item = if saw_stop_reason {
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            send_terminal_interrupted(&tx, "流式响应已取消").await;
                            return;
                        }
                        timed = tokio::time::timeout(POST_STOP_TAIL_TIMEOUT, stream.next()) => {
                            match timed {
                                Ok(item) => item,
                                Err(_) => break,
                            }
                        }
                    }
                } else {
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            send_terminal_interrupted(&tx, "流式响应已取消").await;
                            return;
                        }
                        item = stream.next() => item,
                    }
                };

                let Some(event_res) = next_item else {
                    break;
                };
                let event = match event_res {
                    Ok(ev) => ev,
                    Err(e) => {
                        // Tolerate abrupt TCP RST / EOF after `message_delta` already reported
                        // a non-empty `stop_reason` while waiting for `message_stop`.
                        if saw_stop_reason {
                            break;
                        }
                        send_terminal_error(&tx, format!("Anthropic SSE 解析失败: {e}")).await;
                        return;
                    }
                };
                let data = event.data.trim();
                if data.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(data) else {
                    continue;
                };
                let ev_type = val
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or(event.event.as_str());

                match ev_type {
                    "message_start" => {
                        if let Some(u) = val.get("message").and_then(|m| m.get("usage")) {
                            usage.merge_add(&TokenUsage {
                                input_tokens: u.get("input_tokens").and_then(Value::as_u64),
                                output_tokens: u.get("output_tokens").and_then(Value::as_u64),
                                cache_read_tokens: u
                                    .get("cache_read_input_tokens")
                                    .and_then(Value::as_u64),
                                cache_write_tokens: u
                                    .get("cache_creation_input_tokens")
                                    .and_then(Value::as_u64),
                            });
                        }
                    }
                    "content_block_start" => {
                        let idx = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        if let Some(block) = val.get("content_block")
                            && block.get("type").and_then(Value::as_str) == Some("tool_use")
                        {
                            let id = block
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let name = block
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            tool_blocks.insert(idx, (id, name, String::new()));
                        }
                    }
                    "content_block_delta" => {
                        let idx = val.get("index").and_then(Value::as_u64).unwrap_or(0) as usize;
                        if let Some(delta) = val.get("delta") {
                            match delta.get("type").and_then(Value::as_str) {
                                Some("text_delta") => {
                                    if let Some(t) = delta.get("text").and_then(Value::as_str)
                                        && !t.is_empty()
                                    {
                                        let _ = tx
                                            .send(StreamEvent::ContentDelta {
                                                text: t.to_string(),
                                            })
                                            .await;
                                    }
                                }
                                Some("thinking_delta") => {
                                    if let Some(t) = delta.get("thinking").and_then(Value::as_str)
                                        && !t.is_empty()
                                    {
                                        let _ = tx
                                            .send(StreamEvent::ReasoningDelta {
                                                text: t.to_string(),
                                            })
                                            .await;
                                    }
                                }
                                Some("input_json_delta") => {
                                    if let Some(part) =
                                        delta.get("partial_json").and_then(Value::as_str)
                                    {
                                        let entry = tool_blocks.entry(idx).or_default();
                                        entry.2.push_str(part);
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    "message_delta" => {
                        if let Some(reason) = val
                            .get("delta")
                            .and_then(|d| d.get("stop_reason"))
                            .and_then(Value::as_str)
                            .filter(|r| !r.is_empty())
                        {
                            finish_reason = match reason {
                                "tool_use" => FinishReason::ToolCalls,
                                "max_tokens" => FinishReason::Length,
                                _ => FinishReason::Stop,
                            };
                            saw_stop_reason = true;
                        }
                        if let Some(u) = val.get("usage")
                            && let Some(out) = u.get("output_tokens").and_then(Value::as_u64)
                        {
                            usage.output_tokens = Some(out);
                        }
                    }
                    "message_stop" => {
                        break;
                    }
                    "error" => {
                        let msg = val
                            .get("error")
                            .and_then(|e| e.get("message"))
                            .and_then(Value::as_str)
                            .unwrap_or("Anthropic Messages 返回错误");
                        send_terminal_error(&tx, msg).await;
                        return;
                    }
                    _ => {}
                }
            }

            if !usage.is_empty() {
                let _ = tx.send(StreamEvent::Usage { usage }).await;
            }
            if !tool_blocks.is_empty() {
                let calls: Vec<ToolCall> = tool_blocks
                    .into_iter()
                    .enumerate()
                    .map(|(i, (_, (id, name, arguments)))| ToolCall {
                        id: if id.is_empty() {
                            format!("toolu_{i}")
                        } else {
                            id
                        },
                        kind: "function".to_string(),
                        function: ToolCallFunction {
                            name,
                            arguments: if arguments.trim().is_empty() {
                                "{}".to_string()
                            } else {
                                arguments
                            },
                        },
                    })
                    .collect();
                let _ = tx.send(StreamEvent::ToolCallCompleted { calls }).await;
                finish_reason = FinishReason::ToolCalls;
            }

            send_terminal_done(&tx, finish_reason).await;
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ProviderKind;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    async fn read_full_http_request(socket: &mut tokio::net::TcpStream) {
        let mut buf = Vec::new();
        let mut tmp = [0u8; 1024];
        let mut header_end = None;
        let mut content_len = 0usize;
        while let Ok(n) = socket.read(&mut tmp).await {
            if n == 0 {
                break;
            }
            buf.extend_from_slice(&tmp[..n]);
            if header_end.is_none()
                && let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n")
            {
                let end = pos + 4;
                header_end = Some(end);
                let headers = String::from_utf8_lossy(&buf[..end]);
                for line in headers.lines() {
                    if let Some((k, v)) = line.split_once(':')
                        && k.eq_ignore_ascii_case("content-length")
                        && let Ok(len) = v.trim().parse::<usize>()
                    {
                        content_len = len;
                    }
                }
            }
            if let Some(end) = header_end
                && buf.len() >= end + content_len
            {
                break;
            }
        }
    }

    async fn spawn_handshake_reset_server(
        raw_response: String,
        trigger_reset: Arc<Notify>,
    ) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("local addr");
        tokio::spawn(async move {
            if let Ok((mut socket, _)) = listener.accept().await {
                read_full_http_request(&mut socket).await;
                let _ = socket.write_all(raw_response.as_bytes()).await;
                let _ = socket.flush().await;
                let _ = tokio::time::timeout(Duration::from_secs(2), trigger_reset.notified()).await;
                #[allow(deprecated)]
                let _ = socket.set_linger(Some(Duration::ZERO));
                drop(socket);
            }
        });
        format!("http://{addr}")
    }

    async fn run_and_collect(
        provider: AnthropicMessagesProvider,
        trigger_reset: Arc<Notify>,
        should_trigger: impl Fn(&StreamEvent) -> bool,
    ) -> Vec<StreamEvent> {
        let (tx, mut rx) = mpsc::channel(32);
        let task = tokio::spawn(async move {
            provider
                .stream_chat(
                    vec![ChatMessage::user("ping")],
                    Vec::new(),
                    ChatRequestOptions::default(),
                    tx,
                    CancellationToken::new(),
                )
                .await;
        });
        let mut events = Vec::new();
        let mut triggered = false;
        while let Some(ev) = rx.recv().await {
            if !triggered && should_trigger(&ev) {
                triggered = true;
                trigger_reset.notify_one();
            }
            events.push(ev);
        }
        if !triggered {
            trigger_reset.notify_one();
        }
        task.await.expect("stream task");
        events
    }

    #[tokio::test]
    async fn tcp_reset_after_message_delta_stop_reason_succeeds() {
        let chunk = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":12}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"verified\"}}\n\n",
            "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\"},\"usage\":{\"output_tokens\":4}}\n\n",
        );
        let raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
            chunk.len(),
            chunk
        );
        let trigger = Arc::new(Notify::new());
        let base_url = spawn_handshake_reset_server(raw, Arc::clone(&trigger)).await;
        let provider = AnthropicMessagesProvider::new(ProviderConfig {
            kind: ProviderKind::AnthropicMessages,
            base_url,
            api_key: "test-key".into(),
            model: "claude-test".into(),
            max_tokens: None,
            anthropic_version: None,
        })
        .expect("provider");

        let events = run_and_collect(provider, trigger, |e| {
            matches!(e, StreamEvent::ContentDelta { text } if text == "verified")
        })
        .await;
        assert!(
            !events.iter().any(|e| matches!(e, StreamEvent::Error { .. })),
            "unexpected error event: {events:?}"
        );
        let text: String = events
            .iter()
            .filter_map(|e| match e {
                StreamEvent::ContentDelta { text } => Some(text.as_str()),
                _ => None,
            })
            .collect();
        assert_eq!(text, "verified");
        assert!(events.iter().any(|e| matches!(e, StreamEvent::Usage { .. })));
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::Done {
                finish_reason: FinishReason::Stop
            }
        )));
    }

    #[tokio::test]
    async fn mid_stream_abort_before_stop_reason_still_emits_error() {
        let chunk = concat!(
            "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"usage\":{\"input_tokens\":12}}}\n\n",
            "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"text_delta\",\"text\":\"half\"}}\n\n",
        );
        let raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
            chunk.len(),
            chunk
        );
        let trigger = Arc::new(Notify::new());
        let base_url = spawn_handshake_reset_server(raw, Arc::clone(&trigger)).await;
        let provider = AnthropicMessagesProvider::new(ProviderConfig {
            kind: ProviderKind::AnthropicMessages,
            base_url,
            api_key: "test-key".into(),
            model: "claude-test".into(),
            max_tokens: None,
            anthropic_version: None,
        })
        .expect("provider");

        let events = run_and_collect(provider, trigger, |e| {
            matches!(e, StreamEvent::ContentDelta { text } if text == "half")
        })
        .await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::ContentDelta { text } if text == "half")),
            "expected partial delta before mid-stream abort, got: {events:?}"
        );
        assert!(
            events.iter().any(|e| matches!(e, StreamEvent::Error { .. })),
            "expected StreamEvent::Error on mid-stream abort, got: {events:?}"
        );
        assert!(
            !events.iter().any(|e| matches!(e, StreamEvent::Done { .. })),
            "must not emit Done on mid-stream abort: {events:?}"
        );
    }
}
