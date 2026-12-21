use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;
use thiserror::Error;

const SKILL_INDEX_DESC_MAX_CHARS: usize = 160;

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum PluginError {
    #[error("插件清单解析失败 ({path}): {reason}")]
    InvalidManifest { path: String, reason: String },

    #[error("技能 frontmatter 损坏 ({skill}): {reason}")]
    MalformedFrontmatter { skill: String, reason: String },

    #[error("读取技能 '{name}' 失败: {reason}")]
    Io { name: String, reason: String },
}

#[derive(Debug, Error, Clone, PartialEq, Eq)]
pub enum SkillLookupError {
    #[error("技能名称不能为空。当前可用技能：{available}")]
    EmptyName { available: String },

    #[error("未找到技能 '{query}'。当前可用技能：{available}")]
    NotFound { query: String, available: String },

    #[error("技能短名 '{query}' 存在多个匹配（{candidates}），请改用完整 <plugin>:<skill> 名称")]
    Ambiguous { query: String, candidates: String },
}

/// Standard `.claude-plugin/plugin.json` manifest (unknown fields ignored).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<Value>,
}

/// Metadata and lazy body reader for a mounted read-only skill.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkillEntry {
    pub qualified_name: String,
    pub plugin_name: String,
    pub skill_name: String,
    pub description: String,
    pub path: PathBuf,
}

impl SkillEntry {
    pub fn read_body(&self) -> Result<String, PluginError> {
        fs::read_to_string(&self.path).map_err(|e| PluginError::Io {
            name: self.qualified_name.clone(),
            reason: e.to_string(),
        })
    }
}

/// Summary of one read-only mounted `.claude-plugin` directory.
#[derive(Debug, Clone, PartialEq)]
pub struct LoadedPlugin {
    pub manifest: PluginManifest,
    pub root_dir: PathBuf,
    pub skills: Vec<String>,
    pub has_sources: bool,
    pub has_mcp: bool,
    pub mcp_config_path: Option<PathBuf>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct PluginDiagnostic {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    pub message: String,
}

/// Read-only registry of mounted `.claude-plugin` packages (`skills/`, `sources/`, `.mcp.json`)
/// with kernel write-protection enforcement across all mounted directories.
#[derive(Debug, Clone, Default)]
pub struct PluginRegistry {
    plugins: BTreeMap<String, LoadedPlugin>,
    skills: BTreeMap<(String, String), SkillEntry>,
    source_mounts: BTreeMap<String, PathBuf>,
    protected_roots: Vec<PathBuf>,
    diagnostics: Vec<PluginDiagnostic>,
}

impl PluginRegistry {
    pub fn empty() -> Self {
        Self::default()
    }

    /// Scan `<plugins_dir>/*/.claude-plugin/plugin.json` in read-only mode.
    pub fn load(plugins_dir: Option<&Path>) -> Self {
        let mut reg = Self::default();
        let Some(root) = plugins_dir else {
            return reg;
        };
        if !root.is_dir() {
            return reg;
        }
        let entries = match fs::read_dir(root) {
            Ok(rd) => rd,
            Err(err) => {
                reg.diagnostics.push(PluginDiagnostic {
                    path: Some(root.display().to_string()),
                    message: format!("读取插件目录失败: {err}"),
                });
                return reg;
            }
        };

        let mut dirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| p.is_dir())
            .collect();
        dirs.sort();

        for dir in dirs {
            reg.load_single_plugin(&dir);
        }
        reg
    }

    /// Load a single plugin directory containing `.claude-plugin/plugin.json`.
    pub fn load_single_plugin(&mut self, plugin_root: &Path) {
        let manifest_path = plugin_root.join(".claude-plugin").join("plugin.json");
        if !manifest_path.is_file() {
            return;
        }

        let raw = match fs::read_to_string(&manifest_path) {
            Ok(s) => s,
            Err(e) => {
                self.diagnostics.push(PluginDiagnostic {
                    path: Some(manifest_path.display().to_string()),
                    message: format!("读取 plugin.json 失败: {e}"),
                });
                return;
            }
        };
        let manifest: PluginManifest = match serde_json::from_str(&raw) {
            Ok(m) => m,
            Err(e) => {
                self.diagnostics.push(PluginDiagnostic {
                    path: Some(manifest_path.display().to_string()),
                    message: format!("解析 plugin.json 失败: {e}"),
                });
                return;
            }
        };

        let plugin_name = manifest.name.trim().to_string();
        if !is_valid_slug(&plugin_name) {
            self.diagnostics.push(PluginDiagnostic {
                path: Some(manifest_path.display().to_string()),
                message: format!("非法插件名 '{plugin_name}'"),
            });
            return;
        }
        if self.plugins.contains_key(&plugin_name) {
            self.diagnostics.push(PluginDiagnostic {
                path: Some(manifest_path.display().to_string()),
                message: format!("重复插件名 '{plugin_name}'，已跳过后者"),
            });
            return;
        }

        let canon_root =
            dunce::canonicalize(plugin_root).unwrap_or_else(|_| plugin_root.to_path_buf());
        self.protected_roots.push(canon_root.clone());

        let mut skill_names = Vec::new();
        let skills_dir = canon_root.join("skills");
        if skills_dir.is_dir()
            && let Ok(rd) = fs::read_dir(&skills_dir)
        {
            let mut subdirs: Vec<PathBuf> = rd
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.is_dir())
                .collect();
            subdirs.sort();
            for sd in subdirs {
                let skill_file = sd.join("SKILL.md");
                if !skill_file.is_file() {
                    continue;
                }
                match load_skill_entry(&plugin_name, &sd, &skill_file) {
                    Ok(entry) => {
                        skill_names.push(entry.qualified_name.clone());
                        self.skills
                            .insert((plugin_name.clone(), entry.skill_name.clone()), entry);
                    }
                    Err(e) => {
                        self.diagnostics.push(PluginDiagnostic {
                            path: Some(skill_file.display().to_string()),
                            message: e.to_string(),
                        });
                    }
                }
            }
        }

        let sources_dir = canon_root.join("sources");
        let has_sources = sources_dir.is_dir();
        if has_sources {
            self.source_mounts
                .insert(plugin_name.clone(), sources_dir);
        }

        let mcp_path = canon_root.join(".mcp.json");
        let has_mcp = mcp_path.is_file();

        self.plugins.insert(
            plugin_name,
            LoadedPlugin {
                manifest,
                root_dir: canon_root,
                skills: skill_names,
                has_sources,
                has_mcp,
                mcp_config_path: has_mcp.then_some(mcp_path),
            },
        );
    }

    pub fn plugins(&self) -> &BTreeMap<String, LoadedPlugin> {
        &self.plugins
    }

    pub fn skills(&self) -> &BTreeMap<(String, String), SkillEntry> {
        &self.skills
    }

    pub fn source_mounts(&self) -> &BTreeMap<String, PathBuf> {
        &self.source_mounts
    }

    pub fn mcp_config_paths(&self) -> Vec<(String, PathBuf)> {
        self.plugins
            .iter()
            .filter_map(|(name, p)| p.mcp_config_path.clone().map(|path| (name.clone(), path)))
            .collect()
    }

    pub fn diagnostics(&self) -> &[PluginDiagnostic] {
        &self.diagnostics
    }

    /// Kernel write-protection check: returns `true` if `candidate` targets protected assets
    /// (`sources/` or `.mcp.json`) inside any mounted `.claude-plugin` directory.
    ///
    /// Note: in default kernel mode (without opt-in `PluginAuthorTool`), the model has zero
    /// write tools targeting `plugins_dir`, so the entire mounted plugin directory is read-only.
    /// When `PluginAuthorTool` is explicitly registered, `skills/` and `.claude-plugin/plugin.json`
    /// may be iterated while `sources/` (except via verbatim `import_source`) and `.mcp.json`
    /// remain unconditionally protected.
    pub fn is_write_protected_path(&self, candidate: &Path) -> bool {
        let normalized = normalize_for_prefix_check(candidate);
        self.protected_roots.iter().any(|root| {
            let norm_sources = normalize_for_prefix_check(&root.join("sources"));
            let norm_mcp = normalize_for_prefix_check(&root.join(".mcp.json"));
            normalized.starts_with(&norm_sources) || normalized == norm_mcp || normalized.starts_with(&norm_mcp)
        })
    }

    /// Returns `true` if `candidate` falls anywhere inside a mounted `.claude-plugin` root.
    pub fn is_in_mounted_plugin(&self, candidate: &Path) -> bool {
        let normalized = normalize_for_prefix_check(candidate);
        self.protected_roots.iter().any(|root| {
            let norm_root = normalize_for_prefix_check(root);
            normalized.starts_with(&norm_root)
        })
    }

    /// Render a deterministic sorted index of mounted skills for the static system prompt.
    pub fn render_skills_index(&self) -> Option<String> {
        if self.skills.is_empty() {
            return None;
        }
        let lines: Vec<String> = self
            .skills
            .values()
            .map(|s| format!("- `{}`: {}", s.qualified_name, s.description))
            .collect();
        Some(lines.join("\n"))
    }

    /// Lookup a skill by `<plugin>:<skill>` or unambiguous short `<skill>` name.
    pub fn lookup_skill(&self, query: &str) -> Result<&SkillEntry, SkillLookupError> {
        let q = query.trim();
        let available = self.available_skill_names();
        if q.is_empty() {
            return Err(SkillLookupError::EmptyName { available });
        }
        if let Some((plugin, skill)) = q.split_once(':') {
            return self
                .skills
                .get(&(plugin.trim().to_string(), skill.trim().to_string()))
                .ok_or_else(|| SkillLookupError::NotFound {
                    query: q.to_string(),
                    available,
                });
        }
        let matches: Vec<&SkillEntry> = self
            .skills
            .values()
            .filter(|s| s.skill_name == q)
            .collect();
        match matches.as_slice() {
            [] => Err(SkillLookupError::NotFound {
                query: q.to_string(),
                available,
            }),
            [only] => Ok(*only),
            many => Err(SkillLookupError::Ambiguous {
                query: q.to_string(),
                candidates: many
                    .iter()
                    .map(|s| s.qualified_name.as_str())
                    .collect::<Vec<_>>()
                    .join(", "),
            }),
        }
    }

    fn available_skill_names(&self) -> String {
        if self.skills.is_empty() {
            return "(无)".to_string();
        }
        self.skills
            .values()
            .map(|s| s.qualified_name.as_str())
            .collect::<Vec<_>>()
            .join(", ")
    }
}

pub fn is_valid_slug(raw: &str) -> bool {
    let s = raw.trim();
    !s.is_empty()
        && s != "."
        && s != ".."
        && !s.eq_ignore_ascii_case("builtin")
        && !s.contains(['/', '\\', ':', '\0'])
        && !s.chars().any(|c| c.is_whitespace() || c.is_control())
}

fn load_skill_entry(
    plugin_name: &str,
    skill_dir: &Path,
    skill_file: &Path,
) -> Result<SkillEntry, PluginError> {
    let raw = fs::read_to_string(skill_file).map_err(|e| PluginError::Io {
        name: skill_file.display().to_string(),
        reason: e.to_string(),
    })?;
    let default_name = skill_dir
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("skill")
        .to_string();
    let (name, description) = parse_skill_frontmatter(&raw, &default_name).map_err(|reason| {
        PluginError::MalformedFrontmatter {
            skill: skill_file.display().to_string(),
            reason,
        }
    })?;
    if !is_valid_slug(&name) {
        return Err(PluginError::MalformedFrontmatter {
            skill: skill_file.display().to_string(),
            reason: format!("非法技能名 '{name}'"),
        });
    }
    let qualified_name = format!("{plugin_name}:{name}");
    Ok(SkillEntry {
        qualified_name,
        plugin_name: plugin_name.to_string(),
        skill_name: name,
        description: truncate_single_line(&description, SKILL_INDEX_DESC_MAX_CHARS),
        path: skill_file.to_path_buf(),
    })
}

fn parse_skill_frontmatter(raw: &str, fallback_name: &str) -> Result<(String, String), String> {
    let normalized = raw.strip_prefix('\u{FEFF}').unwrap_or(raw);
    let mut lines = normalized.lines();
    if lines.next().map(str::trim) != Some("---") {
        return Ok((fallback_name.to_string(), "(no description)".to_string()));
    }

    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut closed = false;

    for line in lines {
        if line.trim() == "---" {
            closed = true;
            break;
        }
        if let Some((k, v)) = line.split_once(':') {
            let key = k.trim();
            let val = strip_matching_quotes(v.trim());
            match key {
                "name" if !val.is_empty() => name = Some(val.to_string()),
                "description" if !val.is_empty() => description = Some(val.to_string()),
                _ => {}
            }
        }
    }

    if !closed {
        return Err("YAML frontmatter 缺少结束分隔符 '---'".into());
    }
    Ok((
        name.unwrap_or_else(|| fallback_name.to_string()),
        description.unwrap_or_else(|| "(no description)".to_string()),
    ))
}

fn strip_matching_quotes(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('"') && s.ends_with('"')) || (s.starts_with('\'') && s.ends_with('\'')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

fn truncate_single_line(s: &str, max_chars: usize) -> String {
    let single: String = s
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let chars: Vec<char> = single.chars().collect();
    if chars.len() <= max_chars {
        single
    } else {
        let prefix: String = chars[..max_chars].iter().collect();
        format!("{prefix}…")
    }
}

fn normalize_for_prefix_check(path: &Path) -> PathBuf {
    if let Ok(canon) = dunce::canonicalize(path) {
        return canon;
    }
    // Walk up until an existing ancestor can be canonicalized so nonexistent targets under
    // a mounted read-only plugin directory are still accurately caught!
    let mut tail = Vec::new();
    let mut cur = path;
    loop {
        if let Ok(canon) = dunce::canonicalize(cur) {
            let mut out = canon;
            for seg in tail.into_iter().rev() {
                out.push(seg);
            }
            return out;
        }
        let Some(name) = cur.file_name() else {
            return path.to_path_buf();
        };
        tail.push(name.to_os_string());
        let Some(parent) = cur.parent() else {
            return path.to_path_buf();
        };
        cur = parent;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mounts_claude_plugin_read_only_and_enforces_write_protection() {
        let dir = std::env::temp_dir().join(format!("luoyin-plg-{}", uuid::Uuid::new_v4()));
        let pkg = dir.join("audit-pack");
        fs::create_dir_all(pkg.join(".claude-plugin")).unwrap();
        fs::create_dir_all(pkg.join("skills").join("check-ratio")).unwrap();
        fs::create_dir_all(pkg.join("sources")).unwrap();
        fs::write(
            pkg.join(".claude-plugin").join("plugin.json"),
            r#"{"name":"audit-pack","version":"1.0.0","description":"Demo pack"}"#,
        )
        .unwrap();
        fs::write(
            pkg.join("skills").join("check-ratio").join("SKILL.md"),
            "---\nname: check-ratio\ndescription: Ratio checklist\n---\n# Body\nDetails here.\n",
        )
        .unwrap();
        fs::write(pkg.join("sources").join("rule.txt"), "Rule 1\n").unwrap();
        fs::write(pkg.join(".mcp.json"), r#"{"mcpServers":{}}"#).unwrap();

        let reg = PluginRegistry::load(Some(&dir));
        assert_eq!(reg.plugins().len(), 1);
        assert!(reg.source_mounts().contains_key("audit-pack"));
        assert_eq!(reg.mcp_config_paths().len(), 1);

        let skill = reg.lookup_skill("check-ratio").unwrap();
        assert_eq!(skill.qualified_name, "audit-pack:check-ratio");
        assert!(skill.read_body().unwrap().contains("Details here."));

        // Kernel write-protection guards `sources/` and `.mcp.json` (existing or new) inside mounted plugins,
        // without deadlocking opt-in `PluginAuthorTool` iteration on `skills/` or `.claude-plugin/plugin.json`.
        assert!(reg.is_in_mounted_plugin(&pkg.join("skills/check-ratio/SKILL.md")));
        assert!(!reg.is_write_protected_path(&pkg.join("skills/check-ratio/SKILL.md")));
        assert!(reg.is_write_protected_path(&pkg.join("sources/new-file.txt")));
        assert!(reg.is_write_protected_path(&pkg.join(".mcp.json")));
        assert!(!reg.is_write_protected_path(&dir.join("new-unmounted-pack/skills/a/SKILL.md")));

        let _ = fs::remove_dir_all(&dir);
    }
}
