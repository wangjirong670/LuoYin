pub mod compact;
pub mod executor;
pub mod normalize;

use std::sync::Arc;

use chrono::{SecondsFormat, Utc};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::agent::compact::{
    compact_history_deterministic, compact_history_with_provider, estimate_history_tokens,
};
use crate::agent::executor::ToolExecutor;
use crate::agent::normalize::normalize_history;
use crate::protocol::{
    ChatMessage, FinishReason, ReasoningEffort, Role, StreamEvent, TokenUsage, ToolCall,
};
use crate::provider::{ChatRequestOptions, Provider};
use crate::tools::{ToolContext, ToolRegistry};
use crate::transcript::{TranscriptRecord, TranscriptStore};

/// Thin runtime configuration for `AgentRuntime`.
#[derive(Debug, Clone)]
pub struct AgentConfig {
    pub max_tool_rounds: usize,
    pub loop_warn_threshold: usize,
    pub auto_compact_token_threshold: Option<u64>,
    pub compact_keep_recent: usize,
    pub compact_summary_max_chars: usize,
    /// When `true`, automatic compaction invokes `compact_history_with_provider` (falling back to
    /// deterministic compaction on error/offline). Defaults to `false` for deterministic zero-call mode.
    pub semantic_auto_compact: bool,
    pub reasoning_effort: Option<ReasoningEffort>,
    pub read_only_only: bool,
}

impl Default for AgentConfig {
    fn default() -> Self {
        Self {
            max_tool_rounds: 24,
            loop_warn_threshold: 3,
            auto_compact_token_threshold: None,
            compact_keep_recent: 6,
            compact_summary_max_chars: 4000,
            semantic_auto_compact: false,
            reasoning_effort: None,
            read_only_only: false,
        }
    }
}

/// Optional out-of-repo JSONL audit target bound to a turn.
#[derive(Debug, Clone)]
pub struct AgentTranscriptTarget {
    pub store: TranscriptStore,
    pub session_id: String,
}

/// Summary returned when an `AgentRuntime::run_turn` call completes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AgentTurnOutcome {
    pub final_text: String,
    pub finish_reason: FinishReason,
    pub tool_rounds: usize,
    pub usage: TokenUsage,
    pub compacted_epochs: u64,
    /// Non-fatal JSONL audit append warnings (never silently swallowed).
    pub transcript_warnings: Vec<String>,
}

/// Thin cognitive loop bridging `Provider`, `ToolRegistry`, out-of-repo JSONL audit logs,
/// and derived step-wise compaction while keeping the static Prompt Cache prefix immutable.
pub struct AgentRuntime {
    provider: Arc<dyn Provider>,
    registry: Arc<ToolRegistry>,
    executor: ToolExecutor,
    config: AgentConfig,
}

impl AgentRuntime {
    pub fn new(
        provider: Arc<dyn Provider>,
        registry: Arc<ToolRegistry>,
        config: AgentConfig,
    ) -> Self {
        let executor = if config.read_only_only {
            ToolExecutor::new_read_only(Arc::clone(&registry))
        } else {
            ToolExecutor::new(Arc::clone(&registry))
        };
        Self {
            provider,
            registry,
            executor,
            config,
        }
    }

    pub fn registry(&self) -> &Arc<ToolRegistry> {
        &self.registry
    }

    /// Execute one multi-round agent turn over `history`.
    ///
    /// Expects `history` to already begin with the byte-stable static `Role::System` prefix
    /// and end with the latest `Role::User` message. Appends all assistant/tool turns to
    /// `history` and optionally mirrors every raw turn to the out-of-repo JSONL transcript.
    pub async fn run_turn(
        &self,
        history: &mut Vec<ChatMessage>,
        ctx: &ToolContext,
        transcript: Option<&AgentTranscriptTarget>,
        out_tx: mpsc::Sender<StreamEvent>,
        cancel: CancellationToken,
    ) -> Result<AgentTurnOutcome, String> {
        let mut transcript_warnings = Vec::new();
        // Persist latest user message to JSONL audit log if present.
        if let (Some(target), Some(last_user)) = (transcript, history.last())
            && last_user.role == Role::User
        {
            append_transcript(
                target,
                &TranscriptRecord::UserMessage {
                    timestamp: now_rfc3339(),
                    content: last_user.content.clone(),
                    attachments: last_user.attachments.clone(),
                },
                &mut transcript_warnings,
            );
        }

        // Static tool definitions captured once per turn in deterministic BTreeMap order.
        let tool_defs = self.registry.definitions();
        let req_opts = ChatRequestOptions {
            reasoning_effort: self.config.reasoning_effort,
            attachments: ctx.attachments.clone(),
        };

        let mut total_usage = TokenUsage::default();
        let mut tool_rounds = 0usize;
        let mut compacted_epochs = 0u64;
        let mut last_batch_sig: Option<String> = None;
        let mut repeat_count = 0usize;

        loop {
            if cancel.is_cancelled() {
                let _ = out_tx
                    .send(StreamEvent::Interrupted {
                        reason: "会话已取消".into(),
                    })
                    .await;
                return Err("会话已取消".into());
            }

            // Optional step-wise compaction (derived view only; raw JSONL stays immutable).
            if let Some(threshold) = self.config.auto_compact_token_threshold
                && estimate_history_tokens(history) >= threshold
            {
                let outcome = if self.config.semantic_auto_compact {
                    compact_history_with_provider(
                        self.provider.as_ref(),
                        history,
                        compacted_epochs + 1,
                        self.config.compact_keep_recent,
                        self.config.compact_summary_max_chars,
                        None,
                        cancel.clone(),
                    )
                    .await
                } else {
                    compact_history_deterministic(
                        history,
                        compacted_epochs + 1,
                        self.config.compact_keep_recent,
                        self.config.compact_summary_max_chars,
                    )
                };
                if let Some(outcome) = outcome {
                    compacted_epochs = outcome.epoch;
                    *history = outcome.compacted_history;
                    if let Some(target) = transcript {
                        append_transcript(
                            target,
                            &TranscriptRecord::CompactionBoundary {
                                timestamp: now_rfc3339(),
                                epoch: outcome.epoch,
                                folded_messages: outcome.folded_messages,
                                kept_messages: outcome.kept_messages,
                                summary: outcome.summary.clone(),
                            },
                            &mut transcript_warnings,
                        );
                    }
                    let _ = out_tx
                        .send(StreamEvent::Compacted {
                            epoch: outcome.epoch,
                            folded_messages: outcome.folded_messages,
                            kept_messages: outcome.kept_messages,
                            auto: true,
                            summary: outcome.summary,
                        })
                        .await;
                }
            }

            let (prov_tx, mut prov_rx) = mpsc::channel(64);
            let prov = Arc::clone(&self.provider);
            // Normalize tool_calls/tool_result pairing before upstream dispatch (anti HTTP 400 deadlock).
            let msgs = normalize_history(history);
            let defs = tool_defs.clone();
            let opts = req_opts.clone();
            let prov_cancel = cancel.child_token();

            let stream_task = tokio::spawn(async move {
                prov.stream_chat(msgs, defs, opts, prov_tx, prov_cancel)
                    .await;
            });

            let mut round_content = String::new();
            let mut round_reasoning = String::new();
            let mut round_calls: Vec<ToolCall> = Vec::new();
            let mut round_usage = TokenUsage::default();
            let mut round_finish = FinishReason::Stop;
            let mut round_error: Option<String> = None;
            let mut round_interrupted: Option<String> = None;

            while let Some(ev) = prov_rx.recv().await {
                match ev {
                    StreamEvent::ReasoningDelta { text } => {
                        round_reasoning.push_str(&text);
                        let _ = out_tx.send(StreamEvent::ReasoningDelta { text }).await;
                    }
                    StreamEvent::ContentDelta { text } => {
                        round_content.push_str(&text);
                        let _ = out_tx.send(StreamEvent::ContentDelta { text }).await;
                    }
                    StreamEvent::ToolCallCompleted { calls } => {
                        round_calls = calls;
                    }
                    StreamEvent::Usage { usage } => {
                        round_usage.merge_add(&usage);
                        total_usage.merge_add(&usage);
                        let _ = out_tx.send(StreamEvent::Usage { usage }).await;
                    }
                    StreamEvent::Done { finish_reason } => {
                        round_finish = finish_reason;
                    }
                    StreamEvent::Interrupted { reason } => {
                        round_interrupted = Some(reason.clone());
                        let _ = out_tx.send(StreamEvent::Interrupted { reason }).await;
                    }
                    StreamEvent::Error { message } => {
                        round_error = Some(message.clone());
                        let _ = out_tx.send(StreamEvent::Error { message }).await;
                    }
                    other => {
                        let _ = out_tx.send(other).await;
                    }
                }
            }
            let _ = stream_task.await;

            if let Some(reason) = round_interrupted {
                return Err(reason);
            }
            if let Some(msg) = round_error {
                return Err(msg);
            }

            // Record assistant turn into memory history and JSONL audit trail.
            let assistant_msg = if round_calls.is_empty() {
                ChatMessage::assistant(round_content.clone())
            } else {
                ChatMessage::assistant_tool_calls(round_content.clone(), round_calls.clone())
            };
            history.push(assistant_msg);

            if let Some(target) = transcript {
                append_transcript(
                    target,
                    &TranscriptRecord::AssistantTurn {
                        timestamp: now_rfc3339(),
                        content: round_content.clone(),
                        reasoning: (!round_reasoning.is_empty()).then_some(round_reasoning),
                        tool_calls: round_calls.clone(),
                        finish_reason: round_finish,
                        usage: (!round_usage.is_empty()).then_some(round_usage),
                    },
                    &mut transcript_warnings,
                );
            }

            if round_calls.is_empty() {
                let _ = out_tx
                    .send(StreamEvent::Done {
                        finish_reason: round_finish,
                    })
                    .await;
                return Ok(AgentTurnOutcome {
                    final_text: round_content,
                    finish_reason: round_finish,
                    tool_rounds,
                    usage: total_usage,
                    compacted_epochs,
                    transcript_warnings,
                });
            }

            tool_rounds += 1;
            if tool_rounds > self.config.max_tool_rounds {
                let msg = format!(
                    "已达到最大工具调用轮次上限（{} 轮），中止循环",
                    self.config.max_tool_rounds
                );
                let _ = out_tx.send(StreamEvent::Error { message: msg.clone() }).await;
                return Err(msg);
            }

            // Detect repeated identical tool batches.
            let batch_sig = canonicalize_batch_signature(&round_calls);
            if last_batch_sig.as_deref() == Some(batch_sig.as_str()) {
                repeat_count += 1;
            } else {
                last_batch_sig = Some(batch_sig);
                repeat_count = 1;
            }
            if repeat_count >= self.config.loop_warn_threshold {
                let tool_name = round_calls
                    .first()
                    .map(|c| c.function.name.clone())
                    .unwrap_or_default();
                let _ = out_tx
                    .send(StreamEvent::LoopWarning {
                        tool_name,
                        repeat_count,
                        message: format!("检测到连续 {repeat_count} 次完全相同的工具调用批次"),
                    })
                    .await;
            }

            for call in &round_calls {
                let _ = out_tx
                    .send(StreamEvent::ToolCallStarted {
                        call_id: call.id.clone(),
                        name: call.function.name.clone(),
                        arguments: call.function.arguments.clone(),
                    })
                    .await;
            }

            let exec_results = self.executor.execute_batch(&round_calls, ctx).await;
            for res in exec_results {
                let _ = out_tx
                    .send(StreamEvent::ToolCallResult {
                        call_id: res.call_id.clone(),
                        name: res.name.clone(),
                        is_error: res.output.is_error,
                        output: res.output.content.clone(),
                    })
                    .await;
                history.push(ChatMessage::tool_result_with_attachments(
                    res.call_id.clone(),
                    res.output.content.clone(),
                    res.output.attachments.clone(),
                ));
                if let Some(target) = transcript {
                    append_transcript(
                        target,
                        &TranscriptRecord::ToolResult {
                            timestamp: now_rfc3339(),
                            call_id: res.call_id,
                            name: res.name,
                            is_error: res.output.is_error,
                            output: res.output.content,
                            attachments: res.output.attachments,
                        },
                        &mut transcript_warnings,
                    );
                }
            }
        }
    }
}

fn append_transcript(
    target: &AgentTranscriptTarget,
    record: &TranscriptRecord,
    warnings: &mut Vec<String>,
) {
    if let Err(err) = target.store.append(&target.session_id, record) {
        warnings.push(format!("JSONL 审计轨迹写入失败 ({}): {err}", target.session_id));
    }
}

fn now_rfc3339() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
}

fn canonicalize_batch_signature(calls: &[ToolCall]) -> String {
    let items: Vec<String> = calls
        .iter()
        .map(|c| {
            let norm_args = serde_json::from_str::<Value>(&c.function.arguments)
                .map(|v| v.to_string())
                .unwrap_or_else(|_| c.function.arguments.trim().to_string());
            format!("{}:{}", c.function.name, norm_args)
        })
        .collect();
    items.join("|")
}
