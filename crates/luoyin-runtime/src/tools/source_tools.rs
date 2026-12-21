use chrono::{SecondsFormat, Utc};
use futures::future::BoxFuture;
use luoyin_ledger::{
    SearchOptions, evaluate_calc_expression, evaluate_date_diff, search_source, verify_quote,
};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::tools::{Tool, ToolAccess, ToolContext, ToolOutput};

pub struct ListSourcesTool;

impl Tool for ListSourcesTool {
    fn name(&self) -> &str {
        "list_sources"
    }

    fn description(&self) -> &str {
        "List non-binary text files available across all mounted read-only source roots."
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, _args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let Some(root) = ctx.source_root.as_ref() else {
                return ToolOutput::ok_json(json!({ "files": [] }));
            };
            match root.list_text_files() {
                Ok(files) => ToolOutput::ok_json(json!({ "files": files })),
                Err(e) => ToolOutput::err(format!("列举只读源文件失败: {e}")),
            }
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct ReadSourceArgs {
    rel_path: String,
    #[serde(default)]
    start_line: Option<usize>,
    #[serde(default)]
    end_line: Option<usize>,
}

pub struct ReadSourceTool;

impl Tool for ReadSourceTool {
    fn name(&self) -> &str {
        "read_source"
    }

    fn description(&self) -> &str {
        "Read 1-based line ranges and live raw-byte SHA-256 from a mounted read-only source file."
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "rel_path": { "type": "string" },
                "start_line": { "type": "integer", "minimum": 1 },
                "end_line": { "type": "integer", "minimum": 1 }
            },
            "required": ["rel_path"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let Some(root) = ctx.source_root.as_ref() else {
                return ToolOutput::err("未挂载只读源目录");
            };
            let parsed: ReadSourceArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("read_source 参数错误: {e}")),
            };
            match root.read_lines(&parsed.rel_path, parsed.start_line, parsed.end_line) {
                Ok(res) => ToolOutput::ok_json(serde_json::to_value(res).unwrap_or_default()),
                Err(e) => ToolOutput::err(format!("读取只读源文件失败: {e}")),
            }
        })
    }
}

pub struct SearchSourceTool;

impl Tool for SearchSourceTool {
    fn name(&self) -> &str {
        "search_source"
    }

    fn description(&self) -> &str {
        "Search literal or regex matches across mounted read-only source files."
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "query": { "type": "string" },
                "is_regex": { "type": "boolean" },
                "case_sensitive": { "type": "boolean" },
                "rel_path": { "type": "string" },
                "max_matches": { "type": "integer", "minimum": 1, "maximum": 100 }
            },
            "required": ["query"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let Some(root) = ctx.source_root.as_ref() else {
                return ToolOutput::err("未挂载只读源目录");
            };
            let opts: SearchOptions = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("search_source 参数错误: {e}")),
            };
            match search_source(root, &opts) {
                Ok(res) => ToolOutput::ok_json(serde_json::to_value(res).unwrap_or_default()),
                Err(e) => ToolOutput::err(format!("检索只读源失败: {e}")),
            }
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct VerifyQuoteArgs {
    rel_path: String,
    quote: String,
    #[serde(default)]
    expected_sha256: Option<String>,
}

pub struct VerifyQuoteTool;

impl Tool for VerifyQuoteTool {
    fn name(&self) -> &str {
        "verify_quote"
    }

    fn description(&self) -> &str {
        "Deterministically verify an exact quote against a mounted read-only source file (ultra-thin whitespace/EOL normalization only)."
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "rel_path": { "type": "string" },
                "quote": { "type": "string" },
                "expected_sha256": { "type": "string" }
            },
            "required": ["rel_path", "quote"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let Some(root) = ctx.source_root.as_ref() else {
                return ToolOutput::err("未挂载只读源目录");
            };
            let parsed: VerifyQuoteArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("verify_quote 参数错误: {e}")),
            };
            let res = verify_quote(
                root,
                &parsed.rel_path,
                &parsed.quote,
                parsed.expected_sha256.as_deref(),
            );
            ToolOutput::ok_json(serde_json::to_value(res).unwrap_or_default())
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct CalcArgs {
    expression: String,
    #[serde(default)]
    precision: Option<usize>,
}

pub struct CalcTool;

impl Tool for CalcTool {
    fn name(&self) -> &str {
        "calc"
    }

    fn description(&self) -> &str {
        "Deterministically evaluate an arithmetic expression (+, -, *, /, ^, **, abs, min, max, round, sqrt, ln, log10, exp, floor, ceil)."
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "expression": { "type": "string" },
                "precision": { "type": "integer", "minimum": 0, "maximum": 12 }
            },
            "required": ["expression"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, _ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let parsed: CalcArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("calc 参数错误: {e}")),
            };
            match evaluate_calc_expression(&parsed.expression, parsed.precision) {
                Ok(res) => ToolOutput::ok_json(serde_json::to_value(res).unwrap_or_default()),
                Err(e) => ToolOutput::err(e),
            }
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct DateDiffArgs {
    occurred_at: String,
    #[serde(default)]
    reference_date: Option<String>,
    #[serde(default)]
    window_days: Option<i64>,
    #[serde(default)]
    window_range: Option<[i64; 2]>,
}

pub struct DateDiffTool;

impl Tool for DateDiffTool {
    fn name(&self) -> &str {
        "date_diff"
    }

    fn description(&self) -> &str {
        "Deterministically compute Gregorian day differences and optional window membership."
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "occurred_at": { "type": "string" },
                "reference_date": { "type": "string" },
                "window_days": { "type": "integer", "minimum": 0 },
                "window_range": {
                    "type": "array",
                    "items": { "type": "integer" },
                    "minItems": 2,
                    "maxItems": 2
                }
            },
            "required": ["occurred_at"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, _ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let parsed: DateDiffArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("date_diff 参数错误: {e}")),
            };
            match evaluate_date_diff(
                &parsed.occurred_at,
                parsed.reference_date.as_deref(),
                parsed.window_days,
                parsed.window_range,
            ) {
                Ok(res) => ToolOutput::ok_json(serde_json::to_value(res).unwrap_or_default()),
                Err(e) => ToolOutput::err(e),
            }
        })
    }
}

pub struct CurrentTimeTool;

impl Tool for CurrentTimeTool {
    fn name(&self) -> &str {
        "current_time"
    }

    fn description(&self) -> &str {
        "Return the current UTC RFC3339 timestamp and local calendar date."
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {},
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, _args: Value, _ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let now_utc = Utc::now();
            let local_date = chrono::Local::now().format("%Y-%m-%d").to_string();
            ToolOutput::ok_json(json!({
                "utc_rfc3339": now_utc.to_rfc3339_opts(SecondsFormat::Secs, true),
                "local_date": local_date
            }))
        })
    }
}
