use std::fs;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// Default operator preference filename loaded from the workspace or data root.
pub const DEFAULT_OPERATOR_FILENAME: &str = "OPERATOR.md";

/// Maximum UTF-8 bytes read from an operator preference file so static prompt prefixes stay bounded.
const MAX_OPERATOR_BYTES: usize = 32 * 1024;

/// Neutral, domain-free kernel physical boundary statement.
///
/// Obeys the Three First Principles: states only objective architectural invariants
/// (Ring 3 isolation, observation vs verification boundary) with ZERO domain rules,
/// templates, or tool-ordering scripts.
const KERNEL_BOUNDARY_HEADER: &str = "\
You are operating inside the `luoyin` cognitive runtime.\n\
\n\
Physical boundaries:\n\
- Working writes target isolated non-`main` branches (`BranchHandle`); `refs/heads/main` is exclusively sealed by human confirmation through `MainGate`.\n\
- Deterministic checks (`verify_quote`, `calc`, `date_diff`) verify objective claims against read-only sources and mathematics.\n\
- Attachments, images, and external MCP tool outputs belong strictly to the observation domain and never grant deterministic `PASS` verification.";

/// Thin runtime profile allowing downstream distributions to inject a neutral role header
/// and configure (or disable) the operator preference file (`OPERATOR.md` by default).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RuntimeProfile {
    /// Optional neutral role header injected at the top of the static prompt prefix.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_header: Option<String>,
    /// Operator preference filename (default `"OPERATOR.md"`; set `None` to disable loading).
    #[serde(default = "default_operator_filename")]
    pub operator_filename: Option<String>,
}

fn default_operator_filename() -> Option<String> {
    Some(DEFAULT_OPERATOR_FILENAME.to_string())
}

impl Default for RuntimeProfile {
    fn default() -> Self {
        Self {
            role_header: None,
            operator_filename: default_operator_filename(),
        }
    }
}

impl RuntimeProfile {
    pub fn with_role_header(mut self, header: impl Into<String>) -> Self {
        let trimmed = header.into();
        let trimmed = trimmed.trim();
        self.role_header = if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_string())
        };
        self
    }

    pub fn with_operator_filename(mut self, filename: Option<impl Into<String>>) -> Self {
        self.operator_filename = filename
            .map(Into::into)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        self
    }

    /// Load optional operator preference text from `search_dir/<operator_filename>`.
    /// Returns `Ok(None)` when disabled (`operator_filename == None`) or the file does not exist.
    pub fn load_operator_preferences(&self, search_dir: Option<&Path>) -> Option<String> {
        let dir = search_dir?;
        let filename = self.operator_filename.as_deref()?;
        if filename.contains(['/', '\\', '\0']) || filename == "." || filename == ".." {
            return None;
        }
        let path = dir.join(filename);
        let raw = fs::read_to_string(path).ok()?;
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        if trimmed.len() <= MAX_OPERATOR_BYTES {
            Some(trimmed.to_string())
        } else {
            let mut end = MAX_OPERATOR_BYTES;
            while end > 0 && !trimmed.is_char_boundary(end) {
                end -= 1;
            }
            Some(trimmed[..end].to_string())
        }
    }

    /// Assemble the byte-stable Prompt Cache static system prefix.
    ///
    /// Dynamic turn data (timestamps, branch diffs, conversation turns) MUST NEVER enter
    /// this prefix so upstream prompt caching hits deterministically across turns.
    pub fn build_static_system_prompt(
        &self,
        operator_dir: Option<&Path>,
        skills_index: Option<&str>,
    ) -> String {
        let mut sections = Vec::new();
        if let Some(header) = self.role_header.as_deref()
            && !header.trim().is_empty()
        {
            sections.push(header.trim().to_string());
        }
        sections.push(KERNEL_BOUNDARY_HEADER.to_string());

        if let Some(prefs) = self.load_operator_preferences(operator_dir) {
            let label = self
                .operator_filename
                .as_deref()
                .unwrap_or(DEFAULT_OPERATOR_FILENAME);
            sections.push(format!("# Operator Preferences ({label})\n{prefs}"));
        }

        if let Some(index) = skills_index
            && !index.trim().is_empty()
        {
            sections.push(format!("# Available Read-Only Skills\n{}", index.trim()));
        }

        sections.join("\n\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_byte_stable_prefix_with_configurable_or_disabled_operator_file() {
        let dir = std::env::temp_dir().join(format!("luoyin-prof-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("OPERATOR.md"), "Prefer concise tables.\n").unwrap();
        fs::write(dir.join("CUSTOM.md"), "Use metric units.\n").unwrap();

        let p_default = RuntimeProfile::default().with_role_header("Neutral audit analyst.");
        let s1 = p_default.build_static_system_prompt(Some(&dir), Some("- pack:a: desc"));
        let s2 = p_default.build_static_system_prompt(Some(&dir), Some("- pack:a: desc"));
        assert_eq!(s1, s2);
        assert!(s1.contains("Neutral audit analyst."));
        assert!(s1.contains("Prefer concise tables."));
        assert!(s1.contains("- pack:a: desc"));

        let p_custom = RuntimeProfile::default().with_operator_filename(Some("CUSTOM.md"));
        let sc = p_custom.build_static_system_prompt(Some(&dir), None);
        assert!(sc.contains("Use metric units."));
        assert!(!sc.contains("Prefer concise tables."));

        let p_disabled = RuntimeProfile::default().with_operator_filename(None::<String>);
        let sd = p_disabled.build_static_system_prompt(Some(&dir), None);
        assert!(!sd.contains("Prefer concise tables."));

        let _ = fs::remove_dir_all(&dir);
    }
}
