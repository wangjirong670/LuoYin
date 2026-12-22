use std::fs;
use std::path::{Component, Path, PathBuf};

use futures::future::BoxFuture;
use luoyin_ledger::{SourceRoot, compute_file_sha256};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::plugins::{PluginRegistry, is_valid_slug};
use crate::tools::{Tool, ToolAccess, ToolContext, ToolOutput};

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum PluginAuthorAction {
    ListPlugins,
    WriteFile,
    ImportSource,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct PluginAuthorArgs {
    action: PluginAuthorAction,
    #[serde(default)]
    plugin_id: Option<String>,
    #[serde(default)]
    rel_path: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    from_path: Option<String>,
    #[serde(default)]
    target_subdir: Option<String>,
}

#[derive(Debug, Serialize)]
struct ImportedFileEntry {
    rel_path: String,
    source_ref: String,
    sha256: String,
    bytes: usize,
}

/// Optional userspace tool for authoring new `.claude-plugin` packages.
///
/// NOT registered in the default kernel `ToolRegistry::for_context`; downstream distributions
/// must opt in explicitly.
///
/// Kernel write-protection invariants enforced unconditionally:
/// 1. Mounted read-only plugin directories (`ctx.plugins.is_write_protected_path`) are strictly immutable.
/// 2. `write_file` hard-blocks `sources/` and `.mcp.json`.
/// 3. `import_source` copies local files byte-for-byte into `sources/` with SHA-256 reporting.
pub struct PluginAuthorTool;

impl Tool for PluginAuthorTool {
    fn name(&self) -> &str {
        "plugin_author"
    }

    fn description(&self) -> &str {
        "Optional userspace tool to author new `.claude-plugin` packages (`list_plugins`, `write_file`, `import_source`). Enforces kernel write-protection on mounted read-only plugins and forbids `write_file` on `sources/` or `.mcp.json`."
    }

    fn access(&self) -> ToolAccess {
        ToolAccess::WriteBranch
    }

    fn parameters_schema(&self) -> Value {
        json!({
            "type": "object",
            "properties": {
                "action": { "type": "string", "enum": ["list_plugins", "write_file", "import_source"] },
                "plugin_id": { "type": "string" },
                "rel_path": { "type": "string" },
                "content": { "type": "string" },
                "from_path": { "type": "string" },
                "target_subdir": { "type": "string" }
            },
            "required": ["action"],
            "additionalProperties": false
        })
    }

    fn execute<'a>(&'a self, args: Value, ctx: &'a ToolContext) -> BoxFuture<'a, ToolOutput> {
        Box::pin(async move {
            let Some(plugins_dir) = ctx.plugins_dir.as_deref() else {
                return ToolOutput::err("当前未配置 plugins_dir，无法执行 plugin_author");
            };
            let parsed: PluginAuthorArgs = match serde_json::from_value(args) {
                Ok(v) => v,
                Err(e) => return ToolOutput::err(format!("plugin_author 参数错误: {e}")),
            };
            match parsed.action {
                PluginAuthorAction::ListPlugins => handle_list_plugins(plugins_dir),
                PluginAuthorAction::WriteFile => handle_write_file(plugins_dir, parsed, ctx),
                PluginAuthorAction::ImportSource => handle_import_source(plugins_dir, parsed, ctx),
            }
        })
    }
}

fn require_plugin_id(raw: Option<&str>) -> Result<String, String> {
    let id = raw.map(str::trim).unwrap_or("");
    if !is_valid_slug(id) {
        return Err(format!("非法 plugin_id '{id}'"));
    }
    Ok(id.to_string())
}

fn handle_list_plugins(plugins_dir: &Path) -> ToolOutput {
    let reg = PluginRegistry::load(Some(plugins_dir));
    let items: Vec<Value> = reg
        .plugins()
        .values()
        .map(|p| {
            let source_count = SourceRoot::new(p.root_dir.join("sources"))
                .and_then(|r| r.list_text_files())
                .map(|v| v.len())
                .unwrap_or(0);
            json!({
                "name": p.manifest.name,
                "version": p.manifest.version,
                "description": p.manifest.description,
                "skills": p.skills,
                "has_sources": p.has_sources,
                "source_file_count": source_count,
                "has_mcp": p.has_mcp
            })
        })
        .collect();
    ToolOutput::ok_json(json!({ "plugins": items }))
}

fn handle_write_file(
    plugins_dir: &Path,
    parsed: PluginAuthorArgs,
    ctx: &ToolContext,
) -> ToolOutput {
    let plugin_id = match require_plugin_id(parsed.plugin_id.as_deref()) {
        Ok(id) => id,
        Err(e) => return ToolOutput::err(e),
    };
    let raw_rel = parsed.rel_path.as_deref().map(str::trim).unwrap_or("");
    let clean_rel = match validate_write_rel_path(raw_rel) {
        Ok(r) => r,
        Err(e) => return ToolOutput::err(e),
    };
    let Some(content) = parsed.content else {
        return ToolOutput::err("write_file 需要提供 content");
    };

    let dest = plugins_dir.join(&plugin_id).join(&clean_rel);
    if ctx.plugins.is_write_protected_path(&dest) {
        return ToolOutput::err(format!(
            "内核写保护阻断：插件 '{plugin_id}' 已处于只读挂载状态，禁止改写 '{}'",
            clean_rel.display()
        ));
    }

    if let Some(parent) = dest.parent()
        && let Err(e) = fs::create_dir_all(parent)
    {
        return ToolOutput::err(format!("创建插件目录失败: {e}"));
    }
    if let Err(e) = fs::write(&dest, content.as_bytes()) {
        return ToolOutput::err(format!("写入插件文件失败: {e}"));
    }
    ToolOutput::ok_json(json!({
        "ok": true,
        "plugin_id": plugin_id,
        "rel_path": raw_rel
    }))
}

fn handle_import_source(
    plugins_dir: &Path,
    parsed: PluginAuthorArgs,
    _ctx: &ToolContext,
) -> ToolOutput {
    let plugin_id = match require_plugin_id(parsed.plugin_id.as_deref()) {
        Ok(id) => id,
        Err(e) => return ToolOutput::err(e),
    };
    let Some(from_raw) = parsed.from_path.as_deref().map(str::trim).filter(|s| !s.is_empty())
    else {
        return ToolOutput::err("import_source 需要提供 from_path");
    };
    let from = match dunce::canonicalize(from_raw) {
        Ok(p) if p.is_file() => p,
        Ok(_) => return ToolOutput::err("import_source 当前仅支持复制单个常规文件"),
        Err(e) => return ToolOutput::err(format!("无法访问源文件 '{from_raw}': {e}")),
    };

    let mut dest_dir = plugins_dir.join(&plugin_id).join("sources");
    if let Some(sub) = parsed.target_subdir.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        match validate_relative_subpath(sub) {
            Ok(clean) => dest_dir = dest_dir.join(clean),
            Err(e) => return ToolOutput::err(e),
        }
    }
    let Some(file_name) = from.file_name() else {
        return ToolOutput::err("无法提取源文件名");
    };
    let file_name_str = file_name.to_string_lossy();
    if file_name_str.eq_ignore_ascii_case(".mcp.json")
        || file_name_str == "."
        || file_name_str == ".."
    {
        return ToolOutput::err(format!("禁止通过 import_source 导入非法文件名 '{file_name_str}'"));
    }

    let sources_root = plugins_dir.join(&plugin_id).join("sources");
    let dest_file = dest_dir.join(file_name);
    if !dest_file.starts_with(&sources_root) {
        return ToolOutput::err("目标路径越界，必须位于插件 sources/ 目录内");
    }

    if let Err(e) = fs::create_dir_all(&dest_dir) {
        return ToolOutput::err(format!("创建 sources 目录失败: {e}"));
    }
    let bytes = match fs::read(&from) {
        Ok(b) => b,
        Err(e) => return ToolOutput::err(format!("读取源文件失败: {e}")),
    };
    if let Err(e) = fs::write(&dest_file, &bytes) {
        return ToolOutput::err(format!("写入目标源文件失败: {e}"));
    }
    let sha256 = compute_file_sha256(&dest_file).unwrap_or_default();
    let rel_under_sources = dest_file
        .strip_prefix(plugins_dir.join(&plugin_id).join("sources"))
        .map(|p| p.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| file_name.to_string_lossy().into_owned());

    let entry = ImportedFileEntry {
        rel_path: format!("sources/{rel_under_sources}"),
        source_ref: format!("plugin:{plugin_id}/{rel_under_sources}"),
        sha256,
        bytes: bytes.len(),
    };
    ToolOutput::ok_json(json!({ "ok": true, "imported": entry }))
}

fn validate_write_rel_path(raw: &str) -> Result<PathBuf, String> {
    let clean = validate_relative_subpath(raw)?;
    let first = clean
        .components()
        .next()
        .and_then(|c| c.as_os_str().to_str())
        .unwrap_or("");
    // Win32 strips trailing dots/spaces from path components, so `sources.` would
    // otherwise address the real `sources` directory on Windows. Compare the
    // normalized component so the protected names cannot be aliased.
    let normalized = first.trim_end_matches(['.', ' ']).to_ascii_lowercase();
    if normalized == "sources" {
        return Err("write_file 严禁写入 sources/（真源只能通过 import_source 逐字节导入）".into());
    }
    if normalized == ".mcp.json" {
        return Err("write_file 严禁写入或修改 .mcp.json（MCP 挂载配置受内核保护）".into());
    }
    Ok(clean)
}

fn validate_relative_subpath(raw: &str) -> Result<PathBuf, String> {
    if raw.is_empty() || raw.contains(['\\', '\0']) {
        return Err(format!("非法相对路径 '{raw}'"));
    }
    let rel = Path::new(raw);
    if rel.is_absolute() {
        return Err(format!("路径 '{raw}' 必须为相对路径"));
    }
    let mut out = PathBuf::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(s) => out.push(s),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(format!("路径 '{raw}' 存在越界路径段"));
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err("路径不能为空".into());
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_path_normalizes_win32_trailing_dots_and_spaces_for_protected_names() {
        for raw in [
            "sources/evil.txt",
            "sources./evil.txt",
            "sources.../evil.txt",
            "sources /evil.txt",
            "SOURCES./evil.txt",
            ".mcp.json",
            ".mcp.json.",
            ".mcp.json..",
            ".mcp.json ",
            ".MCP.JSON.",
        ] {
            assert!(
                validate_write_rel_path(raw).is_err(),
                "protected alias must be rejected: {raw}"
            );
        }
        assert!(validate_write_rel_path("skills/demo/SKILL.md").is_ok());
        assert!(validate_write_rel_path(".claude-plugin/plugin.json").is_ok());
    }
}
