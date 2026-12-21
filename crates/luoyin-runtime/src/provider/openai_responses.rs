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
use crate::provider::{
    ChatRequestOptions, Provider, ProviderConfig, ToolDefinitionSpec, send_terminal_done,
    send_terminal_error, send_terminal_interrupted,
};

#[derive(Clone)]
pub struct OpenAiResponsesProvider {
    client: reqwest::Client,
    endpoint: String,
    api_key: String,
    model: String,
    max_tokens: Option<u32>,
}

impl OpenAiResponsesProvider {
    pub fn new(config: ProviderConfig) -> Result<Self, String> {
        let base = trim_base_url(&config.base_url);
        let endpoint = if base.ends_with("/responses") {
            base
        } else {
            format!("{base}/responses")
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
        let mut instructions_parts = Vec::new();
        let mut input_items = Vec::new();

        for msg in messages {
            match msg.role {
                Role::System => {
                    if !msg.content.trim().is_empty() {
                        instructions_parts.push(msg.content.clone());
                    }
                }
                Role::User => {
                    let images = load_image_base64_parts(&msg.attachments, options.attachments.as_ref());
                    if images.is_empty() {
                        input_items.push(json!({
                            "type": "message",
                            "role": "user",
                            "content": [{ "type": "input_text", "text": msg.content }]
                        }));
                    } else {
                        let mut parts = vec![json!({ "type": "input_text", "text": msg.content })];
                        for (mime, b64) in images {
                            parts.push(json!({
                                "type": "input_image",
                                "image_url": format!("data:{mime};base64,{b64}")
                            }));
                        }
                        input_items.push(json!({
                            "type": "message",
                            "role": "user",
                            "content": parts
                        }));
                    }
                }
                Role::Assistant => {
                    if !msg.content.is_empty() {
                        input_items.push(json!({
                            "type": "message",
                            "role": "assistant",
                            "content": [{ "type": "output_text", "text": msg.content }]
                        }));
                    }
                    if let Some(calls) = &msg.tool_calls {
                        for call in calls {
                            input_items.push(json!({
                                "type": "function_call",
                                "call_id": call.id,
                                "name": call.function.name,
                                "arguments": call.function.arguments
                            }));
                        }
                    }
                }
                Role::Tool => {
                    let images =
                        load_image_base64_parts(&msg.attachments, options.attachments.as_ref());
                    let output_val = if images.is_empty() {
                        json!(msg.content)
                    } else {
                        let mut parts = vec![json!({ "type": "input_text", "text": msg.content })];
                        for (mime, b64) in images {
                            parts.push(json!({
                                "type": "input_image",
                                "image_url": format!("data:{mime};base64,{b64}")
                            }));
                        }
                        Value::Array(parts)
                    };
                    input_items.push(json!({
                        "type": "function_call_output",
                        "call_id": msg.tool_call_id.as_deref().unwrap_or(""),
                        "output": output_val
                    }));
                }
            }
        }

        let mut body = json!({
            "model": self.model,
            "input": input_items,
            "stream": true,
        });
        if !instructions_parts.is_empty() {
            body["instructions"] = json!(instructions_parts.join("\n\n"));
        }
        if let Some(max_tokens) = self.max_tokens {
            body["max_output_tokens"] = json!(max_tokens);
        }
        if let Some(effort) = options.reasoning_effort {
            body["reasoning"] = json!({ "effort": effort.as_str() });
        }
        if !tools.is_empty() {
            let flat_tools: Vec<Value> = tools
                .iter()
                .map(|t| {
                    json!({
                        "type": "function",
                        "name": t.function.name,
                        "description": t.function.description,
                        "parameters": t.function.parameters,
                    })
                })
                .collect();
            body["tools"] = Value::Array(flat_tools);
        }
        body
    }
}

impl Provider for OpenAiResponsesProvider {
    fn name(&self) -> &'static str {
        "openai_responses"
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
                        send_terminal_error(&tx, format!("OpenAI Responses 请求失败: {e}")).await;
                        return;
                    }
                }
            };

            if !resp.status().is_success() {
                let err = read_error_body(resp).await;
                send_terminal_error(&tx, format!("OpenAI Responses 上游错误: {err}")).await;
                return;
            }

            let mut stream = resp.bytes_stream().eventsource();
            let mut calls_by_item: BTreeMap<String, (String, String, String)> = BTreeMap::new();
            let mut finish_reason = FinishReason::Stop;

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
                        send_terminal_error(&tx, format!("OpenAI Responses SSE 解析失败: {e}"))
                            .await;
                        return;
                    }
                };
                let data = event.data.trim();
                if data.is_empty() || data == "[DONE]" {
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
                    "response.output_text.delta" => {
                        if let Some(delta) = val.get("delta").and_then(Value::as_str)
                            && !delta.is_empty()
                        {
                            let _ = tx
                                .send(StreamEvent::ContentDelta {
                                    text: delta.to_string(),
                                })
                                .await;
                        }
                    }
                    "response.reasoning_summary_text.delta" | "response.reasoning.delta" => {
                        if let Some(delta) = val.get("delta").and_then(Value::as_str)
                            && !delta.is_empty()
                        {
                            let _ = tx
                                .send(StreamEvent::ReasoningDelta {
                                    text: delta.to_string(),
                                })
                                .await;
                        }
                    }
                    "response.output_item.added" => {
                        if let Some(item) = val.get("item")
                            && item.get("type").and_then(Value::as_str) == Some("function_call")
                        {
                            let item_id = item
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let call_id = item
                                .get("call_id")
                                .and_then(Value::as_str)
                                .unwrap_or(&item_id)
                                .to_string();
                            let name = item
                                .get("name")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            let args = item
                                .get("arguments")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_string();
                            calls_by_item.insert(item_id, (call_id, name, args));
                        }
                    }
                    "response.function_call_arguments.delta" => {
                        let item_id = val
                            .get("item_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        if let Some(delta) = val.get("delta").and_then(Value::as_str) {
                            let entry = calls_by_item.entry(item_id).or_default();
                            entry.2.push_str(delta);
                        }
                    }
                    "response.function_call_arguments.done" => {
                        let item_id = val
                            .get("item_id")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_string();
                        if let Some(args) = val.get("arguments").and_then(Value::as_str) {
                            let entry = calls_by_item.entry(item_id).or_default();
                            if entry.2.is_empty() {
                                entry.2 = args.to_string();
                            }
                        }
                    }
                    "response.completed" | "response.incomplete" => {
                        if ev_type == "response.incomplete" {
                            finish_reason = FinishReason::Length;
                        }
                        if let Some(u) = val.get("response").and_then(|r| r.get("usage")) {
                            let usage = TokenUsage {
                                input_tokens: u.get("input_tokens").and_then(Value::as_u64),
                                output_tokens: u.get("output_tokens").and_then(Value::as_u64),
                                cache_read_tokens: u
                                    .get("input_tokens_details")
                                    .and_then(|d| d.get("cached_tokens"))
                                    .and_then(Value::as_u64),
                                cache_write_tokens: None,
                            };
                            if !usage.is_empty() {
                                let _ = tx.send(StreamEvent::Usage { usage }).await;
                            }
                        }
                    }
                    "error" | "response.failed" => {
                        let msg = val
                            .get("error")
                            .and_then(|e| e.get("message"))
                            .and_then(Value::as_str)
                            .unwrap_or("OpenAI Responses 返回错误");
                        send_terminal_error(&tx, msg).await;
                        return;
                    }
                    _ => {}
                }
            }

            if !calls_by_item.is_empty() {
                let calls: Vec<ToolCall> = calls_by_item
                    .into_iter()
                    .enumerate()
                    .map(|(i, (_, (call_id, name, arguments)))| ToolCall {
                        id: if call_id.is_empty() {
                            format!("call_{i}")
                        } else {
                            call_id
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
