use std::collections::BTreeMap;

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
            let mut think_parser = ThinkTagParser::new();

            loop {
                let next_item = tokio::select! {
                    _ = cancel.cancelled() => {
                        send_terminal_interrupted(&tx, "流式响应已取消").await;
                        return;
                    }
                    item = stream.next() => item,
                };

                let Some(event_res) = next_item else {
                    break;
                };
                let event = match event_res {
                    Ok(ev) => ev,
                    Err(e) => {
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

                    if let Some(reason) = choice.get("finish_reason").and_then(Value::as_str) {
                        finish_reason = match reason {
                            "tool_calls" | "function_call" => FinishReason::ToolCalls,
                            "length" => FinishReason::Length,
                            _ => FinishReason::Stop,
                        };
                    }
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
