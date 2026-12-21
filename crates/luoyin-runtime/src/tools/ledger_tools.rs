use std::fs;
use std::path::Path;

use futures::future::BoxFuture;
use luoyin_ledger::{CheckSpec, LedgerRepo, PostingKind};
use serde::Deserialize;
use serde_json::{Value, json};

use crate::tools::{ActiveLedgerBinding, Tool, ToolAccess, ToolContext, ToolOutput};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum WorkspaceAction {
    ListLedgers,
    OpenOrCreateLedger,
    ListBranches,
    CreateBranch,
    SelectBranch,
    BranchDiff,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LedgerWorkspaceArgs {
    action: WorkspaceAction,
    #[serde(default)]
    ledger_name: Option<String>,
    #[serde(default)]
    branch: Option<String>,
}

/// Ring 3 ledger workspace navigator and non-`main` branch manager.
pub struct LedgerWorkspaceTool;

impl Tool for LedgerWorkspaceTool {
    fn name(&self) -> &str {
        "ledger_workspace"
    }

    fn description(&self) -> &str {
        "Inspect ledgers/branches or switch/create non-`main` working branches (Ring 3 only; never mutates `main`)."
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::WriteBranch
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list_ledgers", "open_or_create_ledger", "list_branches", "create_branch", "select_branch", "branch_diff"]
                },
                "ledger_name": { "type": "string" },
                "branch": { "type": "string" }
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let parsed: LedgerWorkspaceArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("ledger_workspace 参数错误: {e}")),
            };
            match parsed.action {
                WorkspaceAction::ListLedgers => {
                    let Some(root) = ctx.ledgers_root.as_deref() else {
                        return ToolOutput::ok_json(json!({
                            "ledgers": ctx.current_binding().ledger_id.into_iter().collect::<Vec<_>>()
                        }));
                    };
                    let mut names = Vec::new();
                    if let Ok(rd) = fs::read_dir(root) {
                        for entry in rd.flatten() {
                            let p = entry.path();
                            if p.is_dir() && p.join(".git").exists()
                                && let Some(name) = p.file_name().and_then(|s| s.to_str())
                            {
                                names.push(name.to_string());
                            }
                        }
                    }
                    names.sort();
                    ToolOutput::ok_json(json!({ "ledgers": names }))
                }
                WorkspaceAction::OpenOrCreateLedger => {
                    let Some(root) = ctx.ledgers_root.as_deref() else {
                        return ToolOutput::err("未配置 ledgers_root，无法切换或新建账本");
                    };
                    let Some(name) = parsed.ledger_name.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                        return ToolOutput::err("open_or_create_ledger 需要提供 ledger_name");
                    };
                    if name.contains(['/', '\\', ':', '\0']) || name == "." || name == ".." {
                        return ToolOutput::err(format!("非法 ledger_name '{name}'"));
                    }
                    let target = Path::new(root).join(name);
                    let repo = if target.join(".git").exists() {
                        LedgerRepo::open(&target)
                    } else {
                        LedgerRepo::init(&target)
                    };
                    let repo = match repo {
                        Ok(r) => r,
                        Err(e) => return ToolOutput::err(format!("打开/初始化账本失败: {e}")),
                    };
                    let id = repo.ledger_id().to_string();
                    ctx.update_binding(ActiveLedgerBinding {
                        ledger_id: Some(id.clone()),
                        ledger_name: Some(name.to_string()),
                        ledger_repo: Some(repo),
                        branch: None,
                        branch_name: None,
                    });
                    ToolOutput::ok_json(json!({ "ledger_name": name, "ledger_id": id }))
                }
                WorkspaceAction::ListBranches => {
                    let Some(repo) = ctx.current_ledger_repo() else {
                        return ToolOutput::err("当前未绑定账本仓库");
                    };
                    match repo.list_branches() {
                        Ok(branches) => ToolOutput::ok_json(json!({ "branches": branches })),
                        Err(e) => ToolOutput::err(format!("枚举分支失败: {e}")),
                    }
                }
                WorkspaceAction::CreateBranch => {
                    let Some(repo) = ctx.current_ledger_repo() else {
                        return ToolOutput::err("当前未绑定账本仓库");
                    };
                    let branch_name = parsed
                        .branch
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .unwrap_or_else(|| repo.next_default_branch_name("draft"));
                    let main_oid = match repo.main_head_oid() {
                        Ok(o) => o,
                        Err(e) => return ToolOutput::err(format!("读取 main HEAD 失败: {e}")),
                    };
                    let handle = match repo.create_branch(&branch_name, main_oid) {
                        Ok(h) => h,
                        Err(e) => return ToolOutput::err(format!("创建工作分支失败: {e}")),
                    };
                    let mut binding = ctx.current_binding();
                    binding.branch = Some(handle);
                    binding.branch_name = Some(branch_name.clone());
                    ctx.update_binding(binding);
                    ToolOutput::ok_json(json!({
                        "branch": branch_name,
                        "base_main": main_oid.to_string()
                    }))
                }
                WorkspaceAction::SelectBranch => {
                    let Some(repo) = ctx.current_ledger_repo() else {
                        return ToolOutput::err("当前未绑定账本仓库");
                    };
                    let Some(name) = parsed.branch.as_deref().map(str::trim).filter(|s| !s.is_empty()) else {
                        return ToolOutput::err("select_branch 需要提供 branch");
                    };
                    let handle = match repo.branch_handle(name) {
                        Ok(h) => h,
                        Err(e) => return ToolOutput::err(format!("切换工作分支失败: {e}")),
                    };
                    let head = handle.head_oid().map(|o| o.to_string()).unwrap_or_default();
                    let mut binding = ctx.current_binding();
                    binding.branch = Some(handle);
                    binding.branch_name = Some(name.to_string());
                    ctx.update_binding(binding);
                    ToolOutput::ok_json(json!({ "branch": name, "head_oid": head }))
                }
                WorkspaceAction::BranchDiff => {
                    let Some(repo) = ctx.current_ledger_repo() else {
                        return ToolOutput::err("当前未绑定账本仓库");
                    };
                    let branch_name = parsed
                        .branch
                        .as_deref()
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned)
                        .or_else(|| ctx.current_branch().map(|b| b.branch_name().to_string()));
                    let Some(branch_name) = branch_name else {
                        return ToolOutput::err("branch_diff 需要指定 branch 或先选中工作分支");
                    };
                    match repo.branch_diff_against_main(&branch_name) {
                        Ok(diff) => ToolOutput::ok_json(serde_json::to_value(diff).unwrap_or_default()),
                        Err(e) => ToolOutput::err(format!("获取分支差异失败: {e}")),
                    }
                }
            }
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LedgerReadAction {
    ListFiles,
    ReadFile,
    ListBranches,
    BranchDiff,
    History,
    EventTimeline,
    PostingTimeline,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum LedgerReadTarget {
    Main,
    Branch,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LedgerReadArgs {
    action: LedgerReadAction,
    #[serde(default)]
    target: Option<LedgerReadTarget>,
    #[serde(default)]
    branch: Option<String>,
    #[serde(default)]
    path: Option<String>,
    #[serde(default)]
    limit: Option<usize>,
}

/// Read-only ledger inspection tool (available to both root runtime and read-only subagent).
pub struct LedgerReadTool;

impl Tool for LedgerReadTool {
    fn name(&self) -> &str {
        "ledger_read"
    }

    fn description(&self) -> &str {
        "Read files, branch list/diff, commit history, or dual-timeline projections from `main` or a working branch (read-only)."
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::ReadOnly
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": {
                    "type": "string",
                    "enum": ["list_files", "read_file", "list_branches", "branch_diff", "history", "event_timeline", "posting_timeline"]
                },
                "target": { "type": "string", "enum": ["main", "branch"] },
                "branch": { "type": "string" },
                "path": { "type": "string" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 200 }
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let Some(repo) = ctx.current_ledger_repo() else {
                return ToolOutput::err("当前未绑定账本仓库");
            };
            let parsed: LedgerReadArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("ledger_read 参数错误: {e}")),
            };
            let target = parsed.target.unwrap_or(LedgerReadTarget::Main);
            let resolved_branch_name = parsed
                .branch
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| ctx.current_binding().branch_name);

            match parsed.action {
                LedgerReadAction::ListBranches => match repo.list_branches() {
                    Ok(branches) => ToolOutput::ok_json(json!({ "branches": branches })),
                    Err(e) => ToolOutput::err(format!("枚举分支失败: {e}")),
                },
                LedgerReadAction::BranchDiff => {
                    let Some(branch_name) = resolved_branch_name else {
                        return ToolOutput::err("branch_diff 需要指定 branch 或存在活跃工作分支");
                    };
                    match repo.branch_diff_against_main(&branch_name) {
                        Ok(diff) => ToolOutput::ok_json(serde_json::to_value(diff).unwrap_or_default()),
                        Err(e) => ToolOutput::err(format!("获取分支差异失败: {e}")),
                    }
                }
                LedgerReadAction::ListFiles => {
                    let res = match target {
                        LedgerReadTarget::Main => repo.list_main_files(),
                        LedgerReadTarget::Branch => match resolved_branch_name {
                            Some(name) => repo.branch_handle(&name).and_then(|b| b.list_files()),
                            None => return ToolOutput::err("当前未选中工作分支"),
                        },
                    };
                    match res {
                        Ok(files) => ToolOutput::ok_json(json!({ "files": files })),
                        Err(e) => ToolOutput::err(format!("列出账本文件失败: {e}")),
                    }
                }
                LedgerReadAction::ReadFile => {
                    let Some(path) = parsed.path.as_deref() else {
                        return ToolOutput::err("read_file 需要提供 path");
                    };
                    let bytes = match target {
                        LedgerReadTarget::Main => repo.read_main_file(path),
                        LedgerReadTarget::Branch => match resolved_branch_name {
                            Some(name) => repo.branch_handle(&name).and_then(|b| b.read_file(path)),
                            None => return ToolOutput::err("当前未选中工作分支"),
                        },
                    };
                    match bytes {
                        Ok(Some(raw)) => ToolOutput::ok_json(json!({
                            "path": path,
                            "content": String::from_utf8_lossy(&raw)
                        })),
                        Ok(None) => ToolOutput::err(format!("文件 '{path}' 不存在")),
                        Err(e) => ToolOutput::err(format!("读取账本文件失败: {e}")),
                    }
                }
                LedgerReadAction::History => {
                    let limit = parsed.limit.unwrap_or(20).clamp(1, 200);
                    match repo.main_first_parent_history(limit) {
                        Ok(items) => ToolOutput::ok_json(json!({ "commits": items })),
                        Err(e) => ToolOutput::err(format!("读取历史失败: {e}")),
                    }
                }
                LedgerReadAction::EventTimeline => match repo.event_timeline() {
                    Ok(entries) => ToolOutput::ok_json(json!({ "entries": entries })),
                    Err(e) => ToolOutput::err(format!("事件时间轴投影失败: {e}")),
                },
                LedgerReadAction::PostingTimeline => match repo.posting_timeline() {
                    Ok(entries) => ToolOutput::ok_json(json!({ "entries": entries })),
                    Err(e) => ToolOutput::err(format!("过账时间轴投影失败: {e}")),
                },
            }
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LedgerWriteArgs {
    path: String,
    content: String,
    #[serde(default)]
    message: Option<String>,
}

/// Write or replace a file strictly on the active Ring 3 working branch.
pub struct LedgerWriteTool;

impl Tool for LedgerWriteTool {
    fn name(&self) -> &str {
        "ledger_write"
    }

    fn description(&self) -> &str {
        "Write or replace a UTF-8 file on the active non-`main` working branch (Ring 3 only)."
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::WriteBranch
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "content": { "type": "string" },
                "message": { "type": "string" }
            },
            "required": ["path", "content"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let Some(branch) = ctx.current_branch() else {
                return ToolOutput::err("当前未选中工作分支（请先经 ledger_workspace 创建或选择分支）");
            };
            let parsed: LedgerWriteArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("ledger_write 参数错误: {e}")),
            };
            let head = match branch.head_oid() {
                Ok(o) => o,
                Err(e) => return ToolOutput::err(format!("读取分支 HEAD 失败: {e}")),
            };
            let msg = parsed
                .message
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("write {}", parsed.path));
            match branch.write_file(head, &parsed.path, parsed.content.as_bytes(), &msg) {
                Ok(new_oid) => ToolOutput::ok_json(json!({
                    "branch": branch.branch_name(),
                    "path": parsed.path,
                    "commit_oid": new_oid.to_string()
                })),
                Err(e) => ToolOutput::err(format!("写入分支文件失败: {e}")),
            }
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LedgerEditArgs {
    path: String,
    old_text: String,
    new_text: String,
    #[serde(default)]
    message: Option<String>,
}

/// Exact-match string replacement edit on the active Ring 3 working branch.
pub struct LedgerEditTool;

impl Tool for LedgerEditTool {
    fn name(&self) -> &str {
        "ledger_edit"
    }

    fn description(&self) -> &str {
        "Replace an exact unique substring inside an existing file on the active non-`main` working branch."
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::WriteBranch
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "path": { "type": "string" },
                "old_text": { "type": "string" },
                "new_text": { "type": "string" },
                "message": { "type": "string" }
            },
            "required": ["path", "old_text", "new_text"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let Some(branch) = ctx.current_branch() else {
                return ToolOutput::err("当前未选中工作分支");
            };
            let parsed: LedgerEditArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("ledger_edit 参数错误: {e}")),
            };
            if parsed.old_text.is_empty() {
                return ToolOutput::err("old_text 不能为空");
            }
            let head = match branch.head_oid() {
                Ok(o) => o,
                Err(e) => return ToolOutput::err(format!("读取分支 HEAD 失败: {e}")),
            };
            let existing = match branch.read_file(&parsed.path) {
                Ok(Some(bytes)) => String::from_utf8_lossy(&bytes).into_owned(),
                Ok(None) => return ToolOutput::err(format!("分支文件 '{}' 不存在", parsed.path)),
                Err(e) => return ToolOutput::err(format!("读取分支文件失败: {e}")),
            };
            let occurrences = existing.matches(&parsed.old_text).count();
            if occurrences == 0 {
                return ToolOutput::err("未在文件中找到匹配的 old_text");
            }
            if occurrences > 1 {
                return ToolOutput::err(format!(
                    "old_text 在文件中命中 {occurrences} 次，不唯一，请提供更长上下文"
                ));
            }
            let updated = existing.replacen(&parsed.old_text, &parsed.new_text, 1);
            let msg = parsed
                .message
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("edit {}", parsed.path));
            match branch.write_file(head, &parsed.path, updated.as_bytes(), &msg) {
                Ok(new_oid) => ToolOutput::ok_json(json!({
                    "branch": branch.branch_name(),
                    "path": parsed.path,
                    "commit_oid": new_oid.to_string()
                })),
                Err(e) => ToolOutput::err(format!("提交分支编辑失败: {e}")),
            }
        })
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct LedgerProposeArgs {
    kind: PostingKind,
    occurred_at: String,
    #[serde(default)]
    corrects_commit: Option<String>,
    summary: String,
    #[serde(default)]
    claims: Vec<CheckSpec>,
}

/// Save a merge-proposal draft & deterministic claims snapshot under `.git/proposals/` (Ring 3).
pub struct LedgerProposeTool;

impl Tool for LedgerProposeTool {
    fn name(&self) -> &str {
        "ledger_propose"
    }

    fn description(&self) -> &str {
        "Save a Ring 3 merge-proposal draft and deterministic claims snapshot for human review under `.git/proposals/` (never merges `main`)."
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::WriteBranch
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "kind": { "type": "string", "enum": ["entry", "estimate-change", "correction"] },
                "occurred_at": { "type": "string" },
                "corrects_commit": { "type": "string" },
                "summary": { "type": "string" },
                "claims": {
                    "type": "array",
                    "items": {
                        "anyOf": [
                            {
                                "type": "object",
                                "properties": {
                                    "kind": { "type": "string", "enum": ["verify_quote"] },
                                    "id": { "type": "string" },
                                    "rel_path": { "type": "string" },
                                    "quote": { "type": "string" },
                                    "expected_sha256": { "type": "string" }
                                },
                                "required": ["kind", "id", "rel_path", "quote"],
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "properties": {
                                    "kind": { "type": "string", "enum": ["calc"] },
                                    "id": { "type": "string" },
                                    "expression": { "type": "string" },
                                    "expected_result": { "type": "string" },
                                    "precision": { "type": "integer", "minimum": 0 }
                                },
                                "required": ["kind", "id", "expression"],
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "properties": {
                                    "kind": { "type": "string", "enum": ["date_diff"] },
                                    "id": { "type": "string" },
                                    "occurred_at": { "type": "string" },
                                    "reference_date": { "type": "string" },
                                    "window_days": { "type": "integer" },
                                    "window_range": {
                                        "type": "array",
                                        "items": { "type": "integer" },
                                        "minItems": 2,
                                        "maxItems": 2
                                    },
                                    "expected_elapsed_days": { "type": "integer" }
                                },
                                "required": ["kind", "id", "occurred_at", "reference_date"],
                                "additionalProperties": false
                            },
                            {
                                "type": "object",
                                "properties": {
                                    "kind": { "type": "string", "enum": ["custom"] },
                                    "id": { "type": "string" },
                                    "name": { "type": "string" },
                                    "source_rel_path": { "type": "string" },
                                    "payload": {}
                                },
                                "required": ["kind", "id", "name"],
                                "additionalProperties": false
                            }
                        ]
                    }
                }
            },
            "required": ["kind", "occurred_at", "summary"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let Some(branch) = ctx.current_branch() else {
                return ToolOutput::err("当前未选中工作分支");
            };
            let parsed: LedgerProposeArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("ledger_propose 参数错误: {e}")),
            };
            let head = match branch.head_oid() {
                Ok(o) => o,
                Err(e) => return ToolOutput::err(format!("读取分支 HEAD 失败: {e}")),
            };
            match branch.save_merge_proposal_draft(
                parsed.kind,
                parsed.occurred_at,
                parsed.corrects_commit,
                parsed.summary,
                head.to_string(),
                parsed.claims,
            ) {
                Ok(draft) => ToolOutput::ok_json(serde_json::to_value(draft).unwrap_or_default()),
                Err(e) => ToolOutput::err(format!("保存提案草稿失败: {e}")),
            }
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use luoyin_ledger::LedgerRepo;
    use serde_json::json;

    use super::*;

    #[tokio::test]
    async fn ledger_propose_exposes_exact_check_spec_schema_and_rejects_unknown_claim_fields() {
        let schema = LedgerProposeTool.parameters_schema();
        let variants = schema["properties"]["claims"]["items"]["anyOf"]
            .as_array()
            .expect("claims.items.anyOf must be an array");
        assert_eq!(variants.len(), 4);

        let find_variant = |kind_name: &str| {
            variants
                .iter()
                .find(|v| v["properties"]["kind"]["enum"] == json!([kind_name]))
                .unwrap_or_else(|| panic!("missing CheckSpec schema variant '{kind_name}'"))
        };

        let vq = find_variant("verify_quote");
        assert_eq!(vq["additionalProperties"], json!(false));
        assert!(vq["properties"].get("rel_path").is_some());
        assert!(vq["properties"].get("quote").is_some());
        assert!(vq["properties"].get("expected_sha256").is_some());
        assert_eq!(vq["required"], json!(["kind", "id", "rel_path", "quote"]));

        let calc = find_variant("calc");
        assert_eq!(calc["additionalProperties"], json!(false));
        assert!(calc["properties"].get("expression").is_some());
        assert!(calc["properties"].get("expected_result").is_some());
        assert!(calc["properties"].get("precision").is_some());
        assert_eq!(calc["required"], json!(["kind", "id", "expression"]));

        let dd = find_variant("date_diff");
        assert_eq!(dd["additionalProperties"], json!(false));
        assert!(dd["properties"].get("occurred_at").is_some());
        assert!(dd["properties"].get("reference_date").is_some());
        assert!(dd["properties"].get("expected_elapsed_days").is_some());
        assert!(dd["properties"].get("window_days").is_some());
        assert!(dd["properties"].get("window_range").is_some());
        assert_eq!(
            dd["required"],
            json!(["kind", "id", "occurred_at", "reference_date"])
        );

        let custom = find_variant("custom");
        assert_eq!(custom["additionalProperties"], json!(false));
        assert!(custom["properties"].get("name").is_some());
        assert!(custom["properties"].get("source_rel_path").is_some());
        assert!(custom["properties"].get("payload").is_some());
        assert_eq!(custom["required"], json!(["kind", "id", "name"]));

        // Passing unknown field `result` in a `calc` claim must fail explicitly (`is_error == true`).
        let tmp = std::env::temp_dir().join(format!(
            "luoyin-propose-schema-test-{}",
            uuid::Uuid::new_v4()
        ));
        fs::create_dir_all(&tmp).unwrap();
        let repo = LedgerRepo::init(&tmp).unwrap();
        let m0 = repo.main_head_oid().unwrap();
        let branch = repo.create_branch("draft-check", m0).unwrap();
        let ctx = ToolContext {
            ledger_repo: Some(repo),
            branch: Some(branch),
            ..ToolContext::default()
        };

        let out = LedgerProposeTool
            .execute(
                json!({
                    "kind": "entry",
                    "occurred_at": "2026-08-01",
                    "summary": "Check unknown claim field rejection",
                    "claims": [
                        {
                            "kind": "calc",
                            "id": "c1",
                            "expression": "2 + 2",
                            "result": "4"
                        }
                    ]
                }),
                &ctx,
            )
            .await;
        assert!(
            out.is_error,
            "ledger_propose must reject unknown claim field `result`, got: {}",
            out.content
        );
        assert!(out.content.contains("ledger_propose 参数错误"));

        let _ = fs::remove_dir_all(&tmp);
    }
}
