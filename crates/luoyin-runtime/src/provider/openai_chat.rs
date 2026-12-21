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
use crate::provider::think_parser::{ThinkSegment, ThinkTagParser};
use crate::provider::{
    ChatRequestOptions, Provider, ProviderConfig, ToolDefinitionSpec, send_terminal_done,
    send_terminal_error, send_terminal_interrupted,
};

/// Short grace window after observing a terminal `finish_reason` without `usage`,
/// allowing providers that emit a trailing standalone usage chunk while preventing
/// keep-open endpoints from hanging indefinitely.
const POST_FINISH_TAIL_TIMEOUT: Duration = Duration::from_millis(200);

#[derive(Clone)]
pub struct OpenAiChatProvider {
    client: reqwest::Client,
    endpoint: String,
    api_key: String,
    model: String,
    max_tokens: Option<u32>,
}

impl OpenAiChatProvider {
    pub fn new(config: ProviderConfig) -> Result<Self, String> {
        let base = trim_base_url(&config.base_url);
        let endpoint = if base.ends_with("/chat/completions") {
            base
        } else {
            format!("{base}/chat/completions")
        };
        Ok(Self {
            client: build_http_client()?,
            endpoint,
            api_key: config.api_key,
            model: config.model,
            max_tokens: config.max_tokens,
        })
    }

    pub fn build_request_body(
        &self,
        messages: &[ChatMessage],
        tools: &[ToolDefinitionSpec],
        options: &ChatRequestOptions,
    ) -> Value {
        let mut formatted_messages = Vec::with_capacity(messages.len());
        for msg in messages {
            encode_chat_message_into(msg, options.attachments.as_ref(), &mut formatted_messages);
        }

        let mut body = json!({
            "model": self.model,
            "messages": formatted_messages,
            "stream": true,
            "stream_options": { "include_usage": true },
        });
        if let Some(max_tokens) = self.max_tokens {
            body["max_tokens"] = json!(max_tokens);
        }
        if let Some(effort) = options.reasoning_effort {
            body["reasoning_effort"] = json!(effort.as_str());
        }
        if !tools.is_empty() {
            body["tools"] = serde_json::to_value(tools).unwrap_or_else(|_| json!([]));
        }
        body
    }
}

impl Provider for OpenAiChatProvider {
    fn name(&self) -> &'static str {
        "openai_chat"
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
                .bearer_auth(&self.api_key)
                .json(&body);

            let resp = tokio::select! {
                _ = cancel.cancelled() => {
                    send_terminal_interrupted(&tx, "请求已取消").await;
                    return;
                }
                res = req.send() => match res {
                    Ok(r) => r,
                    Err(e) => {
                        send_terminal_error(&tx, format!("OpenAI Chat 请求失败: {e}")).await;
                        return;
                    }
                }
            };

            if !resp.status().is_success() {
                let err = read_error_body(resp).await;
                send_terminal_error(&tx, format!("OpenAI Chat 上游错误: {err}")).await;
                return;
            }

            let mut stream = resp.bytes_stream().eventsource();
            let mut pending_calls: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
            let mut finish_reason = FinishReason::Stop;
            let mut saw_finish_reason = false;
            let mut saw_usage = false;
            let mut think_parser = ThinkTagParser::new();

            loop {
                let next_item = if saw_finish_reason {
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            send_terminal_interrupted(&tx, "流式响应已取消").await;
                            return;
                        }
                        timed = tokio::time::timeout(POST_FINISH_TAIL_TIMEOUT, stream.next()) => {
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
                        // Local HTTP/1.0 proxies (e.g., Python BaseHTTP) may close the socket
                        // abruptly with TCP RST right after flushing the terminal SSE frame.
                        if saw_finish_reason {
                            break;
                        }
                        send_terminal_error(&tx, format!("OpenAI Chat SSE 解析失败: {e}")).await;
                        return;
                    }
                };
                let data = event.data.trim();
                if data.is_empty() {
                    continue;
                }
                if data == "[DONE]" {
                    break;
                }

                let Ok(val) = serde_json::from_str::<Value>(data) else {
                    continue;
                };

                if let Some(usage) = parse_openai_usage(&val)
                    && !usage.is_empty()
                {
                    saw_usage = true;
                    let _ = tx.send(StreamEvent::Usage { usage }).await;
                }

                if let Some(choice) = val.get("choices").and_then(|c| c.get(0)) {
                    if let Some(delta) = choice.get("delta") {
                        if let Some(reasoning) = delta
                            .get("reasoning_content")
                            .or_else(|| delta.get("reasoning"))
                            .and_then(Value::as_str)
                            && !reasoning.is_empty()
                        {
                            let _ = tx
                                .send(StreamEvent::ReasoningDelta {
                                    text: reasoning.to_string(),
                                })
                                .await;
                        }
                        if let Some(content) = delta.get("content").and_then(Value::as_str)
                            && !content.is_empty()
                        {
                            for seg in think_parser.push_str(content) {
                                let ev = match seg {
                                    ThinkSegment::Reasoning(text) => {
                                        StreamEvent::ReasoningDelta { text }
                                    }
                                    ThinkSegment::Content(text) => {
                                        StreamEvent::ContentDelta { text }
                                    }
                                };
                                let _ = tx.send(ev).await;
                            }
                        }
                        if let Some(tc_arr) = delta.get("tool_calls").and_then(Value::as_array) {
                            for tc in tc_arr {
                                let idx = tc
                                    .get("index")
                                    .and_then(Value::as_u64)
                                    .unwrap_or(pending_calls.len() as u64)
                                    as usize;
                                let entry = pending_calls.entry(idx).or_default();
                                if let Some(id) = tc.get("id").and_then(Value::as_str)
                                    && !id.is_empty()
                                {
                                    entry.0 = id.to_string();
                                }
                                if let Some(func) = tc.get("function") {
                                    if let Some(name) = func.get("name").and_then(Value::as_str) {
                                        entry.1.push_str(name);
                                    }
                                    if let Some(args) =
                                        func.get("arguments").and_then(Value::as_str)
                                    {
                                        entry.2.push_str(args);
                                    }
                                }
                            }
                        }
                    }

                    if let Some(reason) = choice
                        .get("finish_reason")
                        .and_then(Value::as_str)
                        .filter(|r| !r.is_empty())
                    {
                        finish_reason = match reason {
                            "tool_calls" | "function_call" => FinishReason::ToolCalls,
                            "length" => FinishReason::Length,
                            _ => FinishReason::Stop,
                        };
                        saw_finish_reason = true;
                    }
                }

                if saw_finish_reason && saw_usage {
                    break;
                }
            }

            for seg in think_parser.finish() {
                let ev = match seg {
                    ThinkSegment::Reasoning(text) => StreamEvent::ReasoningDelta { text },
                    ThinkSegment::Content(text) => StreamEvent::ContentDelta { text },
                };
                let _ = tx.send(ev).await;
            }

            if !pending_calls.is_empty() {
                let calls: Vec<ToolCall> = pending_calls
                    .into_iter()
                    .enumerate()
                    .map(|(i, (_, (id, name, arguments)))| ToolCall {
                        id: if id.is_empty() {
                            format!("call_{i}")
                        } else {
                            id
                        },
                        kind: "function".to_string(),
                        function: ToolCallFunction { name, arguments },
                    })
                    .collect();
                let _ = tx.send(StreamEvent::ToolCallCompleted { calls }).await;
                finish_reason = FinishReason::ToolCalls;
            }

            send_terminal_done(&tx, finish_reason).await;
        })
    }
}

fn encode_chat_message_into(
    msg: &ChatMessage,
    store: Option<&crate::attachments::AttachmentStore>,
    out: &mut Vec<Value>,
) {
    let role_str = match msg.role {
        Role::System => "system",
        Role::User => "user",
        Role::Assistant => "assistant",
        Role::Tool => "tool",
    };

    let images = load_image_base64_parts(&msg.attachments, store);
    let mut obj = json!({ "role": role_str });

    if !images.is_empty() && msg.role == Role::User {
        let mut parts = Vec::new();
        if !msg.content.is_empty() {
            parts.push(json!({ "type": "text", "text": msg.content }));
        }
        for (mime, b64) in images {
            parts.push(json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{mime};base64,{b64}") }
            }));
        }
        obj["content"] = Value::Array(parts);
        out.push(obj);
        return;
    }

    obj["content"] = json!(msg.content);
    if let Some(calls) = &msg.tool_calls
        && !calls.is_empty()
    {
        obj["tool_calls"] = serde_json::to_value(calls).unwrap_or_else(|_| json!([]));
    }
    if let Some(id) = &msg.tool_call_id {
        obj["tool_call_id"] = json!(id);
    }
    out.push(obj);

    // OpenAI Chat Completions disallows `image_url` inside `role: "tool"`, so append a
    // synthetic observation-domain `user` image message immediately after the tool output.
    if msg.role == Role::Tool && !images.is_empty() {
        let mut parts = vec![json!({
            "type": "text",
            "text": format!(
                "[Observation-domain image attachment(s) returned by tool call {}]",
                msg.tool_call_id.as_deref().unwrap_or("")
            )
        })];
        for (mime, b64) in images {
            parts.push(json!({
                "type": "image_url",
                "image_url": { "url": format!("data:{mime};base64,{b64}") }
            }));
        }
        out.push(json!({ "role": "user", "content": parts }));
    }
}

fn parse_openai_usage(val: &Value) -> Option<TokenUsage> {
    let u = val.get("usage")?;
    let input_tokens = u.get("prompt_tokens").and_then(Value::as_u64);
    let output_tokens = u.get("completion_tokens").and_then(Value::as_u64);
    let cache_read_tokens = u
        .get("prompt_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64);
    Some(TokenUsage {
        input_tokens,
        output_tokens,
        cache_read_tokens,
        cache_write_tokens: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::ProviderKind;
    use std::sync::Arc;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use tokio::sync::Notify;

    /// Read an entire HTTP/1.x request (headers + Content-Length body) so the client finishes
    /// `req.send()` cleanly before the server writes the SSE response.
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

    /// Spawn a raw TCP server that writes `raw_response`, waits until `trigger_reset` fires
    /// (proving the client already parsed the response headers & frames), and then forces a
    /// real TCP RST (`SO_LINGER = 0`), reproducing Windows Python `BaseHTTP/0.6`.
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
        format!("http://{addr}/v1")
    }

    /// Run `stream_chat` concurrently while inspecting events, notifying `trigger_reset` once
    /// `should_trigger` observes that the client has consumed the expected SSE frame(s).
    async fn run_and_collect(
        provider: OpenAiChatProvider,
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
    async fn http10_tcp_reset_after_finish_reason_with_usage_succeeds() {
        let sse = concat!(
            "HTTP/1.0 200 OK\r\n",
            "Content-Type: text/event-stream\r\n",
            "Connection: close\r\n\r\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"hello \"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"world\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":2}}\n\n",
        );
        let trigger = Arc::new(Notify::new());
        let base_url = spawn_handshake_reset_server(sse.to_string(), Arc::clone(&trigger)).await;
        let provider = OpenAiChatProvider::new(ProviderConfig {
            kind: ProviderKind::OpenAiChat,
            base_url,
            api_key: "test-key".into(),
            model: "local-test".into(),
            max_tokens: None,
            anthropic_version: None,
        })
        .expect("provider");

        let events =
            run_and_collect(provider, trigger, |e| matches!(e, StreamEvent::Usage { .. })).await;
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
        assert_eq!(text, "hello world");
        assert!(events.iter().any(|e| matches!(e, StreamEvent::Usage { .. })));
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::Done {
                finish_reason: FinishReason::Stop
            }
        )));
    }

    #[tokio::test]
    async fn truncated_stream_after_tool_calls_finish_reason_without_usage_succeeds() {
        let chunk = concat!(
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"calling\"},\"finish_reason\":null}]}\n\n",
            "data: {\"choices\":[{\"index\":0,\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_1\",\"type\":\"function\",\"function\":{\"name\":\"calc\",\"arguments\":\"{\\\"expr\\\":\\\"1+1\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        );
        // Deliberately omit the terminating `0\r\n\r\n` chunk and force TCP RST once the client
        // has received the SSE stream, so `stream.next()` hits a real transport/decode error right
        // after `finish_reason = "tool_calls"` without usage.
        let raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
            chunk.len(),
            chunk
        );
        let trigger = Arc::new(Notify::new());
        let base_url = spawn_handshake_reset_server(raw, Arc::clone(&trigger)).await;
        let provider = OpenAiChatProvider::new(ProviderConfig {
            kind: ProviderKind::OpenAiChat,
            base_url,
            api_key: "test-key".into(),
            model: "local-test".into(),
            max_tokens: None,
            anthropic_version: None,
        })
        .expect("provider");

        let events = run_and_collect(provider, trigger, |e| {
            matches!(e, StreamEvent::ContentDelta { text } if text == "calling")
        })
        .await;
        assert!(
            !events.iter().any(|e| matches!(e, StreamEvent::Error { .. })),
            "unexpected error event: {events:?}"
        );
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::ToolCallCompleted { calls }
                if calls.len() == 1 && calls[0].function.name == "calc"
        )));
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::Done {
                finish_reason: FinishReason::ToolCalls
            }
        )));
    }

    #[tokio::test]
    async fn mid_stream_abort_before_finish_reason_still_emits_error() {
        let chunk = "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"},\"finish_reason\":null}]}\n\n";
        let raw = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\n\r\n{:x}\r\n{}\r\n",
            chunk.len(),
            chunk
        );
        let trigger = Arc::new(Notify::new());
        let base_url = spawn_handshake_reset_server(raw, Arc::clone(&trigger)).await;
        let provider = OpenAiChatProvider::new(ProviderConfig {
            kind: ProviderKind::OpenAiChat,
            base_url,
            api_key: "test-key".into(),
            model: "local-test".into(),
            max_tokens: None,
            anthropic_version: None,
        })
        .expect("provider");

        let events = run_and_collect(provider, trigger, |e| {
            matches!(e, StreamEvent::ContentDelta { text } if text == "partial")
        })
        .await;
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::ContentDelta { text } if text == "partial")),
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
