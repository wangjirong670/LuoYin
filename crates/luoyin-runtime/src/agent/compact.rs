use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::protocol::{ChatMessage, Role, StreamEvent};
use crate::provider::{ChatRequestOptions, Provider};

/// Standard assistant acknowledgement paired immediately after the derived summary `User` message
/// so strict alternating-role wire APIs (e.g. Anthropic Messages) never see consecutive `user` turns.
pub const COMPACTION_ACK_ASSISTANT_TEXT: &str = "Understood. Treating this derived summary strictly as working memory; I will re-read the ledger or read-only sources before asserting any facts.";

/// Outcome of step-wise history compaction.
///
/// Invariant: the produced summary is strictly a derived working-memory view; the complete
/// append-only audit trail in the out-of-repo JSONL transcript is never deleted or rewritten.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionOutcome {
    pub epoch: u64,
    pub folded_messages: usize,
    pub kept_messages: usize,
    pub summary: String,
    pub compacted_history: Vec<ChatMessage>,
}

/// Conservative token estimate for deciding when to trigger step-wise compaction.
pub fn estimate_history_tokens(history: &[ChatMessage]) -> u64 {
    let total_bytes: usize = history
        .iter()
        .map(|m| {
            let calls_bytes: usize = m
                .tool_calls
                .as_ref()
                .map(|cs| {
                    cs.iter()
                        .map(|c| c.function.name.len() + c.function.arguments.len())
                        .sum()
                })
                .unwrap_or(0);
            m.content.len() + calls_bytes + 16
        })
        .sum();
    (total_bytes / 3).max(1) as u64
}

/// Build the paired `User` (derived summary) + `Assistant` (acknowledgement) messages used to
/// wrap compacted history without breaking strict alternating-role APIs.
pub fn build_compaction_summary_pair(epoch: u64, summary: &str) -> [ChatMessage; 2] {
    [
        ChatMessage::user(format!(
            "[Derived Context Summary — epoch {epoch}; NOT ledger ground truth — verify any factual claim by re-reading the ledger or read-only sources; complete raw audit trail preserved in JSONL]\n{summary}"
        )),
        ChatMessage::assistant(COMPACTION_ACK_ASSISTANT_TEXT),
    ]
}

fn compute_split(history: &[ChatMessage], keep_recent: usize) -> Option<(usize, usize)> {
    let system_end = history
        .iter()
        .take_while(|m| m.role == Role::System)
        .count();
    let body = &history[system_end..];
    if body.len() <= keep_recent.max(2) {
        return None;
    }

    let mut split_idx = body.len().saturating_sub(keep_recent.max(2));
    // Avoid starting the kept tail on an orphan `Tool` result message.
    while split_idx > 0 && body[split_idx].role == Role::Tool {
        split_idx -= 1;
    }
    if split_idx == 0 {
        return None;
    }
    Some((system_end, split_idx))
}

fn assemble_compacted(
    history: &[ChatMessage],
    system_end: usize,
    split_idx: usize,
    epoch: u64,
    summary: String,
) -> CompactionOutcome {
    let body = &history[system_end..];
    let to_fold = &body[..split_idx];
    let to_keep = &body[split_idx..];

    let [summary_user, summary_ack] = build_compaction_summary_pair(epoch, &summary);
    let mut compacted = Vec::with_capacity(system_end + 2 + to_keep.len());
    compacted.extend_from_slice(&history[..system_end]);
    compacted.push(summary_user);
    compacted.push(summary_ack);
    compacted.extend_from_slice(to_keep);

    CompactionOutcome {
        epoch,
        folded_messages: to_fold.len(),
        kept_messages: to_keep.len(),
        summary,
        compacted_history: compacted,
    }
}

/// Compact older turns into a deterministic derived summary view while keeping:
/// 1. Leading static `System` prefix messages untouched (Prompt Cache static prefix law).
/// 2. Paired `User` (derived summary) + `Assistant` (acknowledgement) turns for strict role alternation.
/// 3. The trailing `keep_recent` messages intact (never splitting an assistant tool-call / tool-result group).
pub fn compact_history_deterministic(
    history: &[ChatMessage],
    epoch: u64,
    keep_recent: usize,
    max_summary_chars: usize,
) -> Option<CompactionOutcome> {
    let (system_end, split_idx) = compute_split(history, keep_recent)?;
    let to_fold = &history[system_end..system_end + split_idx];

    let mut summary_lines = Vec::new();
    let mut used_chars = 0usize;
    for msg in to_fold {
        let role_tag = match msg.role {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        };
        let snippet: String = msg
            .content
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ")
            .chars()
            .take(160)
            .collect();
        let line = if let Some(calls) = &msg.tool_calls {
            let names: Vec<&str> = calls.iter().map(|c| c.function.name.as_str()).collect();
            format!("- [{role_tag}] tools=[{}] {}", names.join(", "), snippet)
        } else {
            format!("- [{role_tag}] {snippet}")
        };
        let line_chars = line.chars().count() + 1;
        if used_chars + line_chars > max_summary_chars {
            summary_lines.push("- ...(earlier turns omitted; see JSONL audit transcript)".into());
            break;
        }
        used_chars += line_chars;
        summary_lines.push(line);
    }
    let summary = summary_lines.join("\n");

    Some(assemble_compacted(
        history,
        system_end,
        split_idx,
        epoch,
        summary,
    ))
}

/// LLM-driven semantic step-wise compaction using `provider`, with automatic lossless fallback
/// to [`compact_history_deterministic`] whenever the upstream provider is offline, cancelled,
/// returns an error, or produces an empty summary.
///
/// Hard invariants preserved:
/// - Leading static `System` prefix is NEVER modified (Prompt Cache stability).
/// - Summary is wrapped in paired `User` + `Assistant` messages for strict role alternation.
/// - Raw out-of-repo JSONL transcripts are NEVER deleted or rewritten.
pub async fn compact_history_with_provider(
    provider: &dyn Provider,
    history: &[ChatMessage],
    epoch: u64,
    keep_recent: usize,
    max_summary_chars: usize,
    focus_instruction: Option<&str>,
    cancel: CancellationToken,
) -> Option<CompactionOutcome> {
    let (system_end, split_idx) = compute_split(history, keep_recent)?;
    let to_fold = &history[system_end..system_end + split_idx];

    if cancel.is_cancelled() {
        return compact_history_deterministic(history, epoch, keep_recent, max_summary_chars);
    }

    let mut transcript_excerpt = String::new();
    for msg in to_fold {
        let role_tag = match msg.role {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        };
        let body: String = msg.content.chars().take(1200).collect();
        if let Some(calls) = &msg.tool_calls {
            let names: Vec<&str> = calls.iter().map(|c| c.function.name.as_str()).collect();
            transcript_excerpt.push_str(&format!("[{role_tag} tools={}]\n{body}\n\n", names.join(",")));
        } else {
            transcript_excerpt.push_str(&format!("[{role_tag}]\n{body}\n\n"));
        }
    }

    let mut prompt = format!(
        "Summarize the following earlier conversation turns concisely as working memory.\n\
         Preserve file paths, branch names, commit OIDs, verified check results, open questions, and user constraints.\n\
         Do not invent facts. Keep the summary under {max_summary_chars} characters."
    );
    if let Some(focus) = focus_instruction.map(str::trim).filter(|s| !s.is_empty()) {
        prompt.push_str(&format!("\nFocus instruction: {focus}"));
    }
    prompt.push_str("\n\n---\n\n");
    prompt.push_str(&transcript_excerpt);

    let req_msgs = vec![
        ChatMessage::system(
            "You produce concise, objective working-memory summaries of earlier conversation turns. Output plain text only.",
        ),
        ChatMessage::user(prompt),
    ];

    let (tx, mut rx) = mpsc::channel(32);
    let stream_fut = provider.stream_chat(
        req_msgs,
        Vec::new(),
        ChatRequestOptions::default(),
        tx,
        cancel.clone(),
    );

    let collect_fut = async move {
        let mut buf = String::new();
        let mut ok = false;
        while let Some(ev) = rx.recv().await {
            match ev {
                StreamEvent::ContentDelta { text } => buf.push_str(&text),
                StreamEvent::Done { .. } => {
                    ok = true;
                    break;
                }
                StreamEvent::Error { .. } | StreamEvent::Interrupted { .. } => {
                    ok = false;
                    break;
                }
                _ => {}
            }
        }
        (ok, buf)
    };

    let (_, (ok, raw_summary)) = tokio::join!(stream_fut, collect_fut);
    let trimmed = raw_summary.trim();
    if !ok || trimmed.is_empty() {
        return compact_history_deterministic(history, epoch, keep_recent, max_summary_chars);
    }

    let bounded: String = trimmed.chars().take(max_summary_chars).collect();
    Some(assemble_compacted(
        history,
        system_end,
        split_idx,
        epoch,
        bounded,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::provider::anthropic_messages::AnthropicMessagesProvider;
    use crate::provider::mock::{MockProvider, MockTurnScript};
    use crate::provider::{ProviderConfig, ProviderKind};

    fn test_anthropic() -> AnthropicMessagesProvider {
        AnthropicMessagesProvider::new(ProviderConfig {
            kind: ProviderKind::AnthropicMessages,
            base_url: "https://api.anthropic.com".into(),
            api_key: "sk-test".into(),
            model: "claude-test".into(),
            max_tokens: Some(512),
            anthropic_version: None,
        })
        .unwrap()
    }

    fn assert_no_adjacent_user_roles(body: &serde_json::Value) {
        let msgs = body["messages"].as_array().expect("messages array");
        for pair in msgs.windows(2) {
            let r0 = pair[0]["role"].as_str().unwrap_or("");
            let r1 = pair[1]["role"].as_str().unwrap_or("");
            assert!(
                !(r0 == "user" && r1 == "user"),
                "found adjacent user messages in Anthropic payload: {msgs:#?}"
            );
        }
    }

    #[test]
    fn deterministic_compaction_alternates_roles_for_anthropic_and_coalesces_consecutive_users() {
        let history = vec![
            ChatMessage::system("Immutable static system prefix."),
            ChatMessage::user("Turn 1 question"),
            ChatMessage::assistant("Turn 1 answer"),
            ChatMessage::user("Turn 2 question"),
            ChatMessage::assistant("Turn 2 answer"),
            ChatMessage::user("Turn 3 latest question"),
        ];

        let outcome = compact_history_deterministic(&history, 1, 2, 2000).expect("compacted");
        // System prefix preserved + User(summary) + Assistant(ack) + kept tail.
        assert_eq!(outcome.compacted_history[0], history[0]);
        assert_eq!(outcome.compacted_history[1].role, Role::User);
        assert!(outcome.compacted_history[1]
            .content
            .contains("NOT ledger ground truth"));
        assert_eq!(outcome.compacted_history[2].role, Role::Assistant);

        let anthropic = test_anthropic();
        let body = anthropic.build_request_body(
            &outcome.compacted_history,
            &[],
            &ChatRequestOptions::default(),
        );
        assert_no_adjacent_user_roles(&body);

        // Even if two raw `Role::User` messages arrive back-to-back, Anthropic builder coalesces them safely.
        let consecutive = vec![
            ChatMessage::system("Prefix"),
            ChatMessage::user("First user chunk"),
            ChatMessage::user("Second user chunk"),
        ];
        let merged_body =
            anthropic.build_request_body(&consecutive, &[], &ChatRequestOptions::default());
        assert_no_adjacent_user_roles(&merged_body);
        assert_eq!(merged_body["messages"].as_array().unwrap().len(), 1);
        assert_eq!(
            merged_body["messages"][0]["content"].as_array().unwrap().len(),
            2
        );
    }

    #[tokio::test]
    async fn semantic_compaction_uses_provider_and_falls_back_cleanly_on_error() {
        let history = vec![
            ChatMessage::system("Static prefix"),
            ChatMessage::user("We checked invoice.txt line 4 and found 125.50 USD."),
            ChatMessage::assistant("Noted invoice.txt 125.50 USD on branch draft-1."),
            ChatMessage::user("Now verify calc."),
            ChatMessage::assistant("Calc verified."),
            ChatMessage::user("Next step?"),
        ];

        // 1. Provider succeeds -> semantic summary embedded in paired User+Assistant and Anthropic-safe.
        let mock_ok = MockProvider::from_scripts([MockTurnScript::text(
            "Semantic summary: invoice.txt (125.50 USD) drafted on branch draft-1.",
        )]);
        let out_ok = compact_history_with_provider(
            &mock_ok,
            &history,
            1,
            2,
            1000,
            Some("keep monetary amounts"),
            CancellationToken::new(),
        )
        .await
        .expect("semantic compaction");
        assert!(out_ok.summary.contains("Semantic summary: invoice.txt"));
        assert_eq!(out_ok.compacted_history[0], history[0]);
        assert_eq!(out_ok.compacted_history[2].role, Role::Assistant);

        let anthropic = test_anthropic();
        let body = anthropic.build_request_body(
            &out_ok.compacted_history,
            &[],
            &ChatRequestOptions::default(),
        );
        assert_no_adjacent_user_roles(&body);

        // 2. Provider fails -> automatically falls back to deterministic compaction.
        struct FailingProvider;
        impl Provider for FailingProvider {
            fn name(&self) -> &'static str {
                "failing-mock"
            }
            fn stream_chat<'a>(
                &'a self,
                _messages: Vec<ChatMessage>,
                _tools: Vec<crate::provider::ToolDefinitionSpec>,
                _options: ChatRequestOptions,
                tx: mpsc::Sender<StreamEvent>,
                _cancel: CancellationToken,
            ) -> futures::future::BoxFuture<'a, ()> {
                Box::pin(async move {
                    let _ = tx
                        .send(StreamEvent::Error {
                            message: "simulated 503".into(),
                        })
                        .await;
                })
            }
        }
        let out_fb = compact_history_with_provider(
            &FailingProvider,
            &history,
            2,
            2,
            1000,
            None,
            CancellationToken::new(),
        )
        .await
        .expect("fallback deterministic compaction");
        assert!(out_fb.summary.contains("invoice.txt"));
        assert_eq!(out_fb.compacted_history[2].role, Role::Assistant);
    }
}
