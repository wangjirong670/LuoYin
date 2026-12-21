use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures::future::BoxFuture;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::protocol::{ChatMessage, FinishReason, StreamEvent, TokenUsage, ToolCall};
use crate::provider::{
    ChatRequestOptions, Provider, ToolDefinitionSpec, send_terminal_done, send_terminal_interrupted,
};

/// One scripted response emitted by `MockProvider`.
#[derive(Debug, Clone)]
pub struct MockTurnScript {
    pub reasoning: Option<String>,
    pub content_chunks: Vec<String>,
    pub tool_calls: Vec<ToolCall>,
    pub usage: Option<TokenUsage>,
    pub finish_reason: FinishReason,
    pub chunk_delay: Duration,
}

impl MockTurnScript {
    pub fn text(content: impl Into<String>) -> Self {
        Self {
            reasoning: None,
            content_chunks: vec![content.into()],
            tool_calls: Vec::new(),
            usage: None,
            finish_reason: FinishReason::Stop,
            chunk_delay: Duration::ZERO,
        }
    }

    pub fn tool_calls(calls: Vec<ToolCall>) -> Self {
        Self {
            reasoning: None,
            content_chunks: Vec::new(),
            tool_calls: calls,
            usage: None,
            finish_reason: FinishReason::ToolCalls,
            chunk_delay: Duration::ZERO,
        }
    }

    pub fn with_usage(mut self, usage: TokenUsage) -> Self {
        self.usage = Some(usage);
        self
    }

    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.chunk_delay = delay;
        self
    }
}

/// Snapshot of one request received by `MockProvider` (for testing Prompt Cache prefix stability).
#[derive(Debug, Clone)]
pub struct RecordedProviderRequest {
    pub messages: Vec<ChatMessage>,
    pub tools: Vec<ToolDefinitionSpec>,
}

/// Offline deterministic LLM provider for invariant testing without external API keys.
#[derive(Clone, Default)]
pub struct MockProvider {
    scripts: Arc<Mutex<VecDeque<MockTurnScript>>>,
    recorded: Arc<Mutex<Vec<RecordedProviderRequest>>>,
}

impl MockProvider {
    pub fn from_scripts(scripts: impl IntoIterator<Item = MockTurnScript>) -> Self {
        Self {
            scripts: Arc::new(Mutex::new(scripts.into_iter().collect())),
            recorded: Arc::new(Mutex::new(Vec::new())),
        }
    }

    pub fn recorded_requests(&self) -> Vec<RecordedProviderRequest> {
        self.recorded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
}

impl Provider for MockProvider {
    fn name(&self) -> &'static str {
        "mock"
    }

    fn stream_chat<'a>(
        &'a self,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinitionSpec>,
        _options: ChatRequestOptions,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, ()> {
        Box::pin(async move {
            {
                let mut rec = self.recorded.lock().unwrap_or_else(|e| e.into_inner());
                rec.push(RecordedProviderRequest { messages, tools });
            }

            let script = {
                let mut q = self.scripts.lock().unwrap_or_else(|e| e.into_inner());
                q.pop_front()
                    .unwrap_or_else(|| MockTurnScript::text("(mock-eof)"))
            };

            if let Some(reasoning) = script.reasoning
                && !reasoning.is_empty()
            {
                let _ = tx.send(StreamEvent::ReasoningDelta { text: reasoning }).await;
            }

            for chunk in script.content_chunks {
                if !script.chunk_delay.is_zero() {
                    tokio::select! {
                        _ = cancel.cancelled() => {
                            send_terminal_interrupted(&tx, "Mock 流已取消").await;
                            return;
                        }
                        _ = tokio::time::sleep(script.chunk_delay) => {}
                    }
                }
                if cancel.is_cancelled() {
                    send_terminal_interrupted(&tx, "Mock 流已取消").await;
                    return;
                }
                let _ = tx.send(StreamEvent::ContentDelta { text: chunk }).await;
            }

            if let Some(usage) = script.usage {
                let _ = tx.send(StreamEvent::Usage { usage }).await;
            }

            if !script.tool_calls.is_empty() {
                let _ = tx
                    .send(StreamEvent::ToolCallCompleted {
                        calls: script.tool_calls,
                    })
                    .await;
                send_terminal_done(&tx, FinishReason::ToolCalls).await;
                return;
            }

            send_terminal_done(&tx, script.finish_reason).await;
        })
    }
}
