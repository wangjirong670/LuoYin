use std::collections::HashSet;

use serde_json::json;
use uuid::Uuid;

use crate::protocol::{ChatMessage, Role};

/// Build a deterministic UUIDv5-tagged synthetic `"aborted"` tool_result payload
/// for a cancelled, timed-out, or crash-recovered `tool_call`.
pub fn synthetic_aborted_output(call_id: &str, reason: &str) -> String {
    let synthetic_id = Uuid::new_v5(
        &Uuid::NAMESPACE_OID,
        format!("luoyin:aborted-tool:{call_id}").as_bytes(),
    );
    json!({
        "ok": false,
        "aborted": true,
        "call_id": call_id,
        "synthetic_id": synthetic_id.to_string(),
        "error": reason,
    })
    .to_string()
}

/// Normalize conversation history before sending to an upstream LLM provider:
/// - Every `assistant` message carrying `tool_calls` is immediately followed by matching
///   `tool` results for every `call_id` (missing IDs get deterministic UUIDv5 `"aborted"` stubs).
/// - Any orphan or duplicate `Role::Tool` message without an active preceding call is dropped.
pub fn normalize_history(messages: &[ChatMessage]) -> Vec<ChatMessage> {
    let mut out = Vec::with_capacity(messages.len());
    let mut pending_call_ids: Vec<String> = Vec::new();
    let mut seen_call_ids: HashSet<String> = HashSet::new();

    let flush_missing = |out: &mut Vec<ChatMessage>,
                         pending: &mut Vec<String>,
                         seen: &mut HashSet<String>| {
        for call_id in pending.drain(..) {
            if !seen.contains(&call_id) {
                out.push(ChatMessage::tool_result(
                    call_id.clone(),
                    synthetic_aborted_output(
                        &call_id,
                        "aborted: tool call had no recorded result before next turn",
                    ),
                ));
            }
        }
        seen.clear();
    };

    for msg in messages {
        if msg.role == Role::Tool {
            if let Some(cid) = msg.tool_call_id.as_deref()
                && pending_call_ids.iter().any(|p| p == cid)
                && seen_call_ids.insert(cid.to_string())
            {
                out.push(msg.clone());
            }
            continue;
        }

        if !pending_call_ids.is_empty() {
            flush_missing(&mut out, &mut pending_call_ids, &mut seen_call_ids);
        }

        if msg.role == Role::Assistant
            && let Some(calls) = msg.tool_calls.as_ref().filter(|c| !c.is_empty())
        {
            for call in calls {
                pending_call_ids.push(call.id.clone());
            }
        }

        out.push(msg.clone());
    }

    if !pending_call_ids.is_empty() {
        flush_missing(&mut out, &mut pending_call_ids, &mut seen_call_ids);
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{ToolCall, ToolCallFunction};

    fn tc(id: &str, name: &str) -> ToolCall {
        ToolCall {
            id: id.to_string(),
            kind: "function".to_string(),
            function: ToolCallFunction {
                name: name.to_string(),
                arguments: "{}".to_string(),
            },
        }
    }

    #[test]
    fn heals_missing_tool_results_and_drops_orphans_or_duplicates() {
        let raw = vec![
            ChatMessage::tool_result("orphan-0", "stale"),
            ChatMessage::user("compute"),
            ChatMessage::assistant_tool_calls("", vec![tc("c1", "calc"), tc("c2", "date_diff")]),
            ChatMessage::tool_result("c1", r#"{"ok":true}"#),
            ChatMessage::tool_result("c1", r#"{"dup":true}"#),
            ChatMessage::tool_result("orphan-1", "bogus"),
            ChatMessage::user("next"),
        ];
        let norm = normalize_history(&raw);
        assert_eq!(norm.len(), 5);
        assert_eq!(norm[0].role, Role::User);
        assert_eq!(norm[1].role, Role::Assistant);
        assert_eq!(norm[2].tool_call_id.as_deref(), Some("c1"));
        assert_eq!(norm[3].tool_call_id.as_deref(), Some("c2"));
        assert!(norm[3].content.contains("\"aborted\":true"));
        assert_eq!(norm[4].content, "next");
    }
}
