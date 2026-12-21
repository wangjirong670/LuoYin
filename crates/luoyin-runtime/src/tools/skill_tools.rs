use futures::future::BoxFuture;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::tools::{Tool, ToolAccess, ToolContext, ToolOutput};

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadSkillArgs {
    name: String,
}

/// Lazy read-only loader for mounted `.claude-plugin` skills (`skills/<name>/SKILL.md`).
pub struct ReadSkillTool;

impl Tool for ReadSkillTool {
    fn name(&self) -> &str {
        "read_skill"
    }

    fn description(&self) -> &str {
        "Read the full markdown body of a mounted read-only skill by `<plugin>:<skill>` or unambiguous short name."
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "name": { "type": "string" }
            },
            "required": ["name"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let parsed: ReadSkillArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("read_skill 参数错误: {e}")),
            };
            let entry = match ctx.plugins.lookup_skill(&parsed.name) {
                Ok(e) => e,
                Err(e) => return ToolOutput::err(e.to_string()),
            };
            match entry.read_body() {
                Ok(body) => ToolOutput::ok_json(json!({
                    "qualified_name": entry.qualified_name,
                    "plugin": entry.plugin_name,
                    "skill": entry.skill_name,
                    "body": body
                })),
                Err(e) => ToolOutput::err(e.to_string()),
            }
        })
    }
}
