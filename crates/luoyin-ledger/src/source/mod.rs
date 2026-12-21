pub mod decode;
pub mod quote;
pub mod search;

use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

use self::decode::{DecodeError, decode_source_bytes};
use crate::verify::{LiveSourceSha256, compute_file_sha256};

/// Errors produced by read-only source directory operations.
#[derive(Debug, Error)]
pub enum SourceError {
    #[error("源目录 '{path}' 不存在或无法解析: {source}")]
    InvalidRoot {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("源路径 '{0}' 不是目录")]
    RootNotDirectory(String),

    #[error("源相对路径无效: {0}")]
    InvalidRelativePath(String),

    #[error("源路径 '{0}' 存在目录逃逸或符号链接越界")]
    PathTraversal(String),

    #[error("无法读取源文件 '{path}': {source}")]
    Io {
        path: String,
        #[source]
        source: std::io::Error,
    },

    #[error("源文件 '{path}' 解码失败: {source}")]
    Decode {
        path: String,
        #[source]
        source: DecodeError,
    },

    #[error("行号范围无效: {0}")]
    InvalidLineRange(String),
}

/// A resolved, traversal-safe source file path inside `SourceRoot`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSourcePath {
    pub full_path: PathBuf,
    pub rel_path: String,
}

/// Decoded full text and live raw-byte SHA-256 of a source file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedSourceFile {
    pub rel_path: String,
    pub sha256: String,
    pub encoding: &'static str,
    pub text: String,
}

/// A single 1-based line returned by `SourceRoot::read_lines`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceLine {
    pub line_number: usize,
    pub text: String,
}

/// Maximum lines returned in a single `read_lines` call.
pub const READ_SOURCE_MAX_LINES: usize = 200;

/// Maximum total text bytes returned in a single `read_lines` call (24 KiB).
pub const READ_SOURCE_MAX_BYTES: usize = 24 * 1024;

/// Result of `SourceRoot::read_lines`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadLinesResult {
    pub rel_path: String,
    pub sha256: String,
    pub encoding: String,
    pub total_lines: usize,
    pub start_line: usize,
    pub end_line: usize,
    pub lines: Vec<SourceLine>,
    pub truncated: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

/// Read-only in-place source root supporting primary paths, named `source:<alias>/<rel_path>`
/// mounts, and `plugin:<name>/<rel_path>` mounts.
#[derive(Debug, Clone)]
pub struct SourceRoot {
    primary_root: Option<PathBuf>,
    display_root: String,
    extra_roots: BTreeMap<String, PathBuf>,
    plugin_roots: BTreeMap<String, PathBuf>,
}

impl SourceRoot {
    /// Open and canonicalize a read-only source directory using `dunce::canonicalize`.
    pub fn new(root: impl AsRef<Path>) -> Result<Self, SourceError> {
        let canon_root = canonicalize_source_dir(root.as_ref())?;
        let display_root = display_clean_path(&canon_root);
        Ok(Self {
            primary_root: Some(canon_root),
            display_root,
            extra_roots: BTreeMap::new(),
            plugin_roots: BTreeMap::new(),
        })
    }

    /// Build a composite read-only source view from optional primary root and plugin mounts.
    pub fn from_mounts(
        primary: Option<&Path>,
        plugin_roots: BTreeMap<String, PathBuf>,
    ) -> Result<Option<Self>, SourceError> {
        Self::from_mounts_with_sources(primary, BTreeMap::new(), plugin_roots)
    }

    /// Build a composite read-only source view from optional primary root, named `source:<alias>/`
    /// mounts, and `plugin:<name>/` mounts. Returns `Ok(None)` when all three are empty.
    pub fn from_mounts_with_sources(
        primary: Option<&Path>,
        extra_roots: BTreeMap<String, PathBuf>,
        plugin_roots: BTreeMap<String, PathBuf>,
    ) -> Result<Option<Self>, SourceError> {
        let primary_root = match primary {
            Some(p) => Some(canonicalize_source_dir(p)?),
            None => None,
        };
        let mut canon_extra = BTreeMap::new();
        for (alias, dir) in extra_roots {
            let valid_alias = validate_mount_alias(&alias)?;
            canon_extra.insert(valid_alias, canonicalize_source_dir(&dir)?);
        }
        let mut canon_plugins = BTreeMap::new();
        for (name, dir) in plugin_roots {
            let valid_name = validate_mount_alias(&name)?;
            canon_plugins.insert(valid_name, canonicalize_source_dir(&dir)?);
        }
        if primary_root.is_none() && canon_extra.is_empty() && canon_plugins.is_empty() {
            return Ok(None);
        }
        let mut parts = Vec::new();
        if let Some(p) = &primary_root {
            parts.push(display_clean_path(p));
        }
        if !canon_extra.is_empty() {
            let names = canon_extra.keys().cloned().collect::<Vec<_>>().join(", ");
            parts.push(format!("sources:[{names}]"));
        }
        if !canon_plugins.is_empty() {
            let names = canon_plugins.keys().cloned().collect::<Vec<_>>().join(", ");
            parts.push(format!("plugins:[{names}]"));
        }
        Ok(Some(Self {
            primary_root,
            display_root: parts.join(" + "),
            extra_roots: canon_extra,
            plugin_roots: canon_plugins,
        }))
    }

    pub fn primary_root(&self) -> Option<&Path> {
        self.primary_root.as_deref()
    }

    pub fn extra_roots(&self) -> &BTreeMap<String, PathBuf> {
        &self.extra_roots
    }

    pub fn plugin_roots(&self) -> &BTreeMap<String, PathBuf> {
        &self.plugin_roots
    }

    pub fn display_root(&self) -> &str {
        &self.display_root
    }

    /// Resolve a relative path safely inside `SourceRoot`.
    pub fn resolve_path(&self, rel_path: &str) -> Result<ResolvedSourcePath, SourceError> {
        if rel_path.trim().is_empty() {
            return Err(SourceError::InvalidRelativePath(
                "路径不能为空".to_string(),
            ));
        }
        if rel_path.contains('\0') {
            return Err(SourceError::InvalidRelativePath(
                "路径包含非法 NUL 字节".to_string(),
            ));
        }

        if let Some(rest) = rel_path.strip_prefix("plugin:") {
            return resolve_namespaced_path("plugin", "插件", rest, rel_path, &self.plugin_roots);
        }
        if let Some(rest) = rel_path.strip_prefix("source:") {
            return resolve_namespaced_path(
                "source",
                "命名真源",
                rest,
                rel_path,
                &self.extra_roots,
            );
        }

        let Some(primary) = self.primary_root.as_ref() else {
            return Err(SourceError::InvalidRelativePath(format!(
                "未配置主源目录，无法解析 '{rel_path}'（请改用 source:<alias>/<rel_path> 或 plugin:<name>/<rel_path>）"
            )));
        };
        let (full_path, norm_rel) = resolve_inside_root(primary, rel_path, rel_path)?;
        Ok(ResolvedSourcePath {
            full_path,
            rel_path: norm_rel,
        })
    }

    /// Read raw on-disk bytes and compute lowercase hex SHA-256 (never hashes decoded text).
    pub fn read_raw_and_sha256(
        &self,
        rel_path: &str,
    ) -> Result<(Vec<u8>, String, String), SourceError> {
        let resolved = self.resolve_path(rel_path)?;
        let bytes = fs::read(&resolved.full_path).map_err(|source| SourceError::Io {
            path: resolved.rel_path.clone(),
            source,
        })?;
        let sha256 = compute_sha256_hex(&bytes);
        Ok((bytes, sha256, resolved.rel_path))
    }

    /// Read and decode a source file without modifying disk bytes.
    pub fn read_decoded(&self, rel_path: &str) -> Result<DecodedSourceFile, SourceError> {
        let (bytes, sha256, norm_rel) = self.read_raw_and_sha256(rel_path)?;
        let decoded = decode_source_bytes(&bytes).map_err(|source| SourceError::Decode {
            path: norm_rel.clone(),
            source,
        })?;
        Ok(DecodedSourceFile {
            rel_path: norm_rel,
            sha256,
            encoding: decoded.encoding,
            text: decoded.text,
        })
    }

    /// Read 1-based inclusive line range `[start_line..=end_line]` from a source file.
    pub fn read_lines(
        &self,
        rel_path: &str,
        start_line: Option<usize>,
        end_line: Option<usize>,
    ) -> Result<ReadLinesResult, SourceError> {
        let file = self.read_decoded(rel_path)?;
        let normalized_eol = if file.text.contains('\r') {
            Some(file.text.replace("\r\n", "\n").replace('\r', "\n"))
        } else {
            None
        };
        let text_ref = normalized_eol.as_deref().unwrap_or(&file.text);
        let all_lines = split_normalized_lines(text_ref);
        let total_lines = all_lines.len();

        let start = start_line.unwrap_or(1);
        if start == 0 {
            return Err(SourceError::InvalidLineRange(
                "start_line 必须 >= 1".to_string(),
            ));
        }

        if let Some(raw_end) = end_line
            && raw_end < start
        {
            return Err(SourceError::InvalidLineRange(format!(
                "end_line ({raw_end}) 不能小于 start_line ({start})"
            )));
        }

        if total_lines == 0 {
            return Ok(ReadLinesResult {
                rel_path: file.rel_path,
                sha256: file.sha256,
                encoding: file.encoding.to_string(),
                total_lines: 0,
                start_line: start,
                end_line: 0,
                lines: Vec::new(),
                truncated: false,
                hint: None,
            });
        }

        let requested_end = end_line.unwrap_or(total_lines).min(total_lines);
        let mut lines = Vec::new();
        let mut accumulated_bytes = 0usize;
        if start <= total_lines {
            for ln in start..=requested_end {
                let text = all_lines[ln - 1];
                let line_bytes = text.len();
                if !lines.is_empty()
                    && (lines.len() >= READ_SOURCE_MAX_LINES
                        || accumulated_bytes.saturating_add(line_bytes) > READ_SOURCE_MAX_BYTES)
                {
                    break;
                }
                accumulated_bytes = accumulated_bytes.saturating_add(line_bytes);
                lines.push(SourceLine {
                    line_number: ln,
                    text: text.to_string(),
                });
            }
        }

        let out_of_range = start > total_lines;
        let actual_end = if out_of_range {
            0
        } else {
            lines.last().map(|l| l.line_number).unwrap_or(requested_end)
        };
        let truncated = !out_of_range && actual_end < requested_end;
        let hint = if out_of_range {
            Some(format!(
                "文件 '{}' 共 {} 行，请求的 start_line={} 超出文件末尾，请调整至 1..={}",
                file.rel_path, total_lines, start, total_lines
            ))
        } else if truncated {
            Some(format!(
                "文件 '{}' 共 {} 行，本次仅返回 {}..{} 行，请续读 start_line={}",
                file.rel_path,
                total_lines,
                start,
                actual_end,
                actual_end + 1
            ))
        } else {
            None
        };

        Ok(ReadLinesResult {
            rel_path: file.rel_path,
            sha256: file.sha256,
            encoding: file.encoding.to_string(),
            total_lines,
            start_line: start,
            end_line: actual_end,
            lines,
            truncated,
            hint,
        })
    }

    /// Recursively list non-binary text files across all mounted read-only roots
    /// (format-agnostic physical byte probe: skips `.git`, UTF-32, and NUL-bearing binaries).
    pub fn list_text_files(&self) -> Result<Vec<String>, SourceError> {
        let mut results = Vec::new();
        if let Some(primary) = self.primary_root.as_ref() {
            let mut primary_files = Vec::new();
            let mut visited_dirs = HashSet::new();
            visited_dirs.insert(strip_verbatim_prefix(primary));
            collect_text_files_in_root(primary, primary, &mut visited_dirs, &mut primary_files)?;
            primary_files.sort();
            results.extend(primary_files);
        }
        collect_namespaced_text_files("source", &self.extra_roots, &mut results)?;
        collect_namespaced_text_files("plugin", &self.plugin_roots, &mut results)?;
        Ok(results)
    }
}

impl LiveSourceSha256 for SourceRoot {
    fn live_sha256(&self, rel_path: &str) -> Result<String, String> {
        let resolved = self.resolve_path(rel_path).map_err(|e| e.to_string())?;
        compute_file_sha256(&resolved.full_path)
            .map_err(|e| format!("读取源文件 '{rel_path}' 失败: {e}"))
    }
}

pub fn validate_mount_alias(raw: &str) -> Result<String, SourceError> {
    let alias = raw.trim();
    if alias.is_empty()
        || alias == "."
        || alias == ".."
        || alias.contains('/')
        || alias.contains('\\')
        || alias.contains(':')
        || alias.contains('\0')
        || alias.chars().any(char::is_whitespace)
    {
        return Err(SourceError::InvalidRelativePath(format!(
            "挂载别名 '{raw}' 无效（不能为空、空白或包含 `/ \\ :` 等路径分隔符）"
        )));
    }
    Ok(alias.to_string())
}

fn resolve_namespaced_path(
    scheme: &str,
    label: &str,
    rest: &str,
    rel_path: &str,
    roots: &BTreeMap<String, PathBuf>,
) -> Result<ResolvedSourcePath, SourceError> {
    let Some((mount_name, inner_rel)) = rest.split_once('/') else {
        return Err(SourceError::InvalidRelativePath(format!(
            "{label}源路径 '{rel_path}' 缺少 '/'，格式应为 {scheme}:<name>/<rel_path>"
        )));
    };
    if mount_name.is_empty()
        || mount_name == "."
        || mount_name == ".."
        || mount_name.contains('\\')
        || mount_name.contains(':')
    {
        return Err(SourceError::InvalidRelativePath(format!(
            "{label}源路径 '{rel_path}' 中的挂载名无效"
        )));
    }
    let Some(root) = roots.get(mount_name) else {
        return Err(SourceError::Io {
            path: rel_path.to_string(),
            source: std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("未挂载{label} '{mount_name}' 的只读源目录"),
            ),
        });
    };
    let (full_path, norm_inner) = resolve_inside_root(root, inner_rel, rel_path)?;
    Ok(ResolvedSourcePath {
        full_path,
        rel_path: format!("{scheme}:{mount_name}/{norm_inner}"),
    })
}

fn collect_namespaced_text_files(
    scheme: &str,
    roots: &BTreeMap<String, PathBuf>,
    results: &mut Vec<String>,
) -> Result<(), SourceError> {
    for (mount_name, mount_root) in roots {
        let mut files = Vec::new();
        let mut visited_dirs = HashSet::new();
        visited_dirs.insert(strip_verbatim_prefix(mount_root));
        collect_text_files_in_root(mount_root, mount_root, &mut visited_dirs, &mut files)?;
        files.sort();
        for rel in files {
            results.push(format!("{scheme}:{mount_name}/{rel}"));
        }
    }
    Ok(())
}

fn canonicalize_source_dir(raw: &Path) -> Result<PathBuf, SourceError> {
    let canon_root = dunce::canonicalize(raw).map_err(|source| SourceError::InvalidRoot {
        path: raw.display().to_string(),
        source,
    })?;
    if !canon_root.is_dir() {
        return Err(SourceError::RootNotDirectory(display_clean_path(
            &canon_root,
        )));
    }
    Ok(canon_root)
}

fn resolve_inside_root(
    canon_root: &Path,
    inner_rel: &str,
    display_rel: &str,
) -> Result<(PathBuf, String), SourceError> {
    if inner_rel.trim().is_empty() {
        return Err(SourceError::InvalidRelativePath(
            "路径不能为空".to_string(),
        ));
    }
    let rel = Path::new(inner_rel);
    if rel.is_absolute() {
        return Err(SourceError::PathTraversal(display_rel.to_string()));
    }

    for comp in rel.components() {
        match comp {
            Component::Normal(_) | Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(SourceError::PathTraversal(display_rel.to_string()));
            }
        }
    }

    let candidate = canon_root.join(rel);
    let canon_target = dunce::canonicalize(&candidate).map_err(|source| SourceError::Io {
        path: display_rel.to_string(),
        source,
    })?;

    let norm_rel = relative_forward_slash(canon_root, &canon_target)
        .ok_or_else(|| SourceError::PathTraversal(display_rel.to_string()))?;

    if !canon_target.is_file() {
        return Err(SourceError::Io {
            path: norm_rel,
            source: std::io::Error::new(std::io::ErrorKind::NotFound, "目标不是常规文件"),
        });
    }

    Ok((canon_target, norm_rel))
}

fn collect_text_files_in_root(
    canon_root: &Path,
    dir: &Path,
    visited_dirs: &mut HashSet<PathBuf>,
    out: &mut Vec<String>,
) -> Result<(), SourceError> {
    let entries = fs::read_dir(dir).map_err(|source| SourceError::Io {
        path: display_clean_path(dir),
        source,
    })?;
    for entry in entries {
        let entry = entry.map_err(|source| SourceError::Io {
            path: display_clean_path(dir),
            source,
        })?;
        let raw_path = entry.path();
        let Ok(canon_path) = dunce::canonicalize(&raw_path) else {
            continue;
        };
        let Some(norm_rel) = relative_forward_slash(canon_root, &canon_path) else {
            continue;
        };
        if canon_path.is_dir() {
            if entry.file_name() == ".git" {
                continue;
            }
            let key = strip_verbatim_prefix(&canon_path);
            if visited_dirs.insert(key) {
                collect_text_files_in_root(canon_root, &canon_path, visited_dirs, out)?;
            }
        } else if canon_path.is_file() && is_likely_text_file(&canon_path) {
            out.push(norm_rel);
        }
    }
    Ok(())
}

/// Pure physical byte probe (first 4 KiB) to distinguish text files from binaries
/// without hardcoding any domain- or format-specific extension allowlist.
fn is_likely_text_file(path: &Path) -> bool {
    use std::io::Read;

    let Ok(mut file) = fs::File::open(path) else {
        return false;
    };
    let mut buf = [0u8; 4096];
    let Ok(n) = file.read(&mut buf) else {
        return false;
    };
    let head = &buf[..n];
    if head.starts_with(&[0xFF, 0xFE, 0x00, 0x00]) || head.starts_with(&[0x00, 0x00, 0xFE, 0xFF]) {
        return false;
    }
    if head.starts_with(&[0xEF, 0xBB, 0xBF])
        || head.starts_with(&[0xFF, 0xFE])
        || head.starts_with(&[0xFE, 0xFF])
    {
        return true;
    }
    !head.contains(&0)
}

fn split_normalized_lines(text: &str) -> Vec<&str> {
    if text.is_empty() {
        return Vec::new();
    }
    let trimmed_trailing = text.strip_suffix('\n').unwrap_or(text);
    trimmed_trailing.split('\n').collect()
}

fn compute_sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = Sha256::new();
    hasher.update(bytes);
    format!("{:x}", hasher.finalize())
}

fn strip_verbatim_prefix(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(stripped) = s.strip_prefix(r"\\?\") {
        PathBuf::from(stripped)
    } else {
        path.to_path_buf()
    }
}

fn display_clean_path(path: &Path) -> String {
    strip_verbatim_prefix(path).display().to_string()
}

fn relative_forward_slash(canon_root: &Path, canon_target: &Path) -> Option<String> {
    let clean_root = strip_verbatim_prefix(canon_root);
    let clean_target = strip_verbatim_prefix(canon_target);
    let rel = clean_target.strip_prefix(&clean_root).ok()?;
    let mut parts = Vec::new();
    for comp in rel.components() {
        match comp {
            Component::Normal(os) => parts.push(os.to_str()?.to_string()),
            Component::CurDir => {}
            _ => return None,
        }
    }
    if parts.is_empty() {
        return None;
    }
    Some(parts.join("/"))
}
