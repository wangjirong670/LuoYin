use futures::future::BoxFuture;
use luoyin_ledger::decode_source_bytes;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::protocol::AttachmentKind;
use crate::tools::{Tool, ToolAccess, ToolContext, ToolOutput};

const MAX_TEXT_PREVIEW_BYTES: usize = 16 * 1024;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct InspectAttachmentArgs {
    id: String,
}

/// Strictly observation-domain attachment inspector (images & uploaded files).
///
/// Invariant: outputs are marked `observation_domain: true` and NEVER grant deterministic PASS.
pub struct InspectAttachmentTool;

impl Tool for InspectAttachmentTool {
    fn name(&self) -> &str {
        "inspect_attachment"
    }

    fn description(&self) -> &str {
        "Inspect an out-of-repo uploaded attachment (observation-domain only; never grants deterministic verification PASS)."
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "id": { "type": "string" }
            },
            "required": ["id"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let Some(store) = ctx.attachments.as_ref() else {
                return ToolOutput::err("未配置附件观察存储");
            };
            let parsed: InspectAttachmentArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("inspect_attachment 参数错误: {e}")),
            };
            let (meta, bytes) = match store.load_bytes(&parsed.id) {
                Ok(pair) => pair,
                Err(e) => return ToolOutput::err(e.to_string()),
            };

            if meta.kind == AttachmentKind::Image {
                return ToolOutput::ok_with_attachments(
                    json!({
                        "observation_domain": true,
                        "verification_eligible": false,
                        "attachment": meta
                    }),
                    vec![meta],
                );
            }

            let text_preview = decode_source_bytes(&bytes).ok().map(|decoded| {
                if decoded.text.len() <= MAX_TEXT_PREVIEW_BYTES {
                    decoded.text
                } else {
                    let mut end = MAX_TEXT_PREVIEW_BYTES;
                    while end > 0 && !decoded.text.is_char_boundary(end) {
                        end -= 1;
                    }
                    format!("{}…", &decoded.text[..end])
                }
            });

            ToolOutput::ok_json(json!({
                "observation_domain": true,
                "verification_eligible": false,
                "attachment": meta,
                "text_preview": text_preview
            }))
        })
    }
}
