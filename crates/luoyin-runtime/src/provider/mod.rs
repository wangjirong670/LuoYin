pub mod anthropic_messages;
pub mod mock;
pub mod models_probe;
pub mod openai_chat;
pub mod openai_responses;
pub(crate) mod sse;
pub mod think_parser;

use std::sync::Arc;

use futures::future::BoxFuture;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::attachments::AttachmentStore;
use crate::protocol::{ChatMessage, FinishReason, ReasoningEffort, StreamEvent};

/// Supported standard upstream LLM wire protocols (plus offline `mock`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderKind {
    Mock,
    #[serde(rename = "openai_chat", alias = "openai-chat", alias = "open_ai_chat")]
    OpenAiChat,
    #[serde(
        rename = "openai_responses",
        alias = "openai-responses",
        alias = "open_ai_responses"
    )]
    OpenAiResponses,
    #[serde(alias = "anthropic-messages", alias = "anthropic")]
    AnthropicMessages,
}

/// Configuration for building a concrete HTTP LLM provider.
#[derive(Clone, Serialize, Deserialize)]
pub struct ProviderConfig {
    pub kind: ProviderKind,
    pub base_url: String,
    pub api_key: String,
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub max_tokens: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub anthropic_version: Option<String>,
}

impl std::fmt::Debug for ProviderConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProviderConfig")
            .field("kind", &self.kind)
            .field("base_url", &self.base_url)
            .field("api_key", &"[REDACTED]")
            .field("model", &self.model)
            .field("max_tokens", &self.max_tokens)
            .finish()
    }
}

/// OpenAI-style JSON Schema function specification shared across providers.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolDefinitionSpec {
    #[serde(rename = "type")]
    pub kind: String,
    pub function: ToolFunctionSpec,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ToolFunctionSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

/// Per-call options forwarded to `Provider::stream_chat`.
#[derive(Default, Clone)]
pub struct ChatRequestOptions {
    pub reasoning_effort: Option<ReasoningEffort>,
    pub attachments: Option<AttachmentStore>,
}

/// Unified asynchronous streaming LLM provider interface.
pub trait Provider: Send + Sync {
    fn name(&self) -> &'static str;

    fn stream_chat<'a>(
        &'a self,
        messages: Vec<ChatMessage>,
        tools: Vec<ToolDefinitionSpec>,
        options: ChatRequestOptions,
        tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> BoxFuture<'a, ()>;
}

/// Build an upstream streaming LLM provider from `ProviderConfig`.
pub fn build_provider(config: ProviderConfig) -> Result<Arc<dyn Provider>, String> {
    match config.kind {
        ProviderKind::Mock => Ok(Arc::new(mock::MockProvider::default())),
        ProviderKind::OpenAiChat => Ok(Arc::new(openai_chat::OpenAiChatProvider::new(config)?)),
        ProviderKind::OpenAiResponses => Ok(Arc::new(
            openai_responses::OpenAiResponsesProvider::new(config)?,
        )),
        ProviderKind::AnthropicMessages => Ok(Arc::new(
            anthropic_messages::AnthropicMessagesProvider::new(config)?,
        )),
    }
}

pub(crate) async fn send_terminal_done(tx: &mpsc::Sender<StreamEvent>, finish_reason: FinishReason) {
    let _ = tx.send(StreamEvent::Done { finish_reason }).await;
}

pub(crate) async fn send_terminal_error(tx: &mpsc::Sender<StreamEvent>, msg: impl Into<String>) {
    let _ = tx
        .send(StreamEvent::Error {
            message: msg.into(),
        })
        .await;
}

pub(crate) async fn send_terminal_interrupted(
    tx: &mpsc::Sender<StreamEvent>,
    reason: impl Into<String>,
) {
    let _ = tx
        .send(StreamEvent::Interrupted {
            reason: reason.into(),
        })
        .await;
}
