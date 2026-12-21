use serde::{Deserialize, Serialize};
use thiserror::Error;

use crate::source::{SourceError, SourceRoot};
use crate::text_search::{TextMatcher, TextMatcherError, excerpt_long_line, format_snippet};

const DEFAULT_MAX_MATCHES: usize = 20;
const SEARCH_LINE_MAX_CHARS: usize = 1200;
const SEARCH_CONTEXT_LINE_MAX_CHARS: usize = 160;

/// Maximum total payload text bytes returned by a single `search_source` call (24 KiB).
pub const SEARCH_SOURCE_MAX_BYTES: usize = 24 * 1024;

/// Options for full-text read-only source search.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchOptions {
    pub query: String,
    #[serde(default)]
    pub is_regex: bool,
    #[serde(default)]
    pub case_sensitive: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rel_path: Option<String>,
    #[serde(default = "default_max_matches")]
    pub max_matches: usize,
}

impl SearchOptions {
    pub fn literal(query: impl Into<String>) -> Self {
        Self {
            query: query.into(),
            is_regex: false,
            case_sensitive: false,
            rel_path: None,
            max_matches: DEFAULT_MAX_MATCHES,
        }
    }
}

const fn default_max_matches() -> usize {
    DEFAULT_MAX_MATCHES
}

/// A single matching line with surrounding context and live disk SHA-256.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchMatch {
    pub rel_path: String,
    pub line_number: usize,
    pub line: String,
    pub snippet: String,
    pub sha256: String,
}

/// Structured result of `search_source`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SearchResult {
    pub matches: Vec<SearchMatch>,
    pub truncated: bool,
    pub files_searched: usize,
    pub skipped_files: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Error)]
pub enum SearchError {
    #[error("检索关键词不能为空")]
    EmptyQuery,

    #[error("正则表达式无效: {0}")]
    InvalidRegex(#[from] regex::Error),

    #[error(transparent)]
    Source(#[from] SourceError),
}

pub fn search_source(
    source_root: &SourceRoot,
    opts: &SearchOptions,
) -> Result<SearchResult, SearchError> {
    let matcher = TextMatcher::new(&opts.query, opts.is_regex, opts.case_sensitive).map_err(
        |err| match err {
            TextMatcherError::EmptyQuery => SearchError::EmptyQuery,
            TextMatcherError::InvalidRegex(e) => SearchError::InvalidRegex(e),
        },
    )?;
    let max_matches = opts.max_matches.max(1);

    let target_files = match opts.rel_path.as_deref() {
        Some(rel) => vec![source_root.resolve_path(rel)?.rel_path],
        None => source_root.list_text_files()?,
    };

    let explicit_filter = opts.rel_path.is_some();
    let mut matches = Vec::new();
    let mut truncated = false;
    let mut files_searched = 0usize;
    let mut skipped_files = 0usize;
    let mut accumulated_bytes = 0usize;

    for rel in target_files {
        let decoded = match source_root.read_decoded(&rel) {
            Ok(f) => f,
            Err(err) => {
                if explicit_filter {
                    return Err(SearchError::Source(err));
                }
                skipped_files += 1;
                continue;
            }
        };

        files_searched += 1;
        let normalized_eol = if decoded.text.contains('\r') {
            Some(decoded.text.replace("\r\n", "\n").replace('\r', "\n"))
        } else {
            None
        };
        let text_ref = normalized_eol.as_deref().unwrap_or(&decoded.text);
        let lines: Vec<&str> = if text_ref.is_empty() {
            Vec::new()
        } else {
            text_ref.split('\n').collect()
        };

        for (idx, line) in lines.iter().enumerate() {
            if let Some(match_range) = matcher.find_match_char_range(line) {
                let bounded_line =
                    excerpt_long_line(line, Some(match_range), SEARCH_LINE_MAX_CHARS);
                let snippet = format_snippet(
                    &lines,
                    idx,
                    1,
                    Some(match_range),
                    SEARCH_LINE_MAX_CHARS,
                    SEARCH_CONTEXT_LINE_MAX_CHARS,
                );
                let item_bytes = decoded.rel_path.len()
                    + bounded_line.len()
                    + snippet.len()
                    + decoded.sha256.len();
                if matches.len() >= max_matches
                    || (!matches.is_empty()
                        && accumulated_bytes.saturating_add(item_bytes) > SEARCH_SOURCE_MAX_BYTES)
                {
                    truncated = true;
                    break;
                }
                accumulated_bytes = accumulated_bytes.saturating_add(item_bytes);
                matches.push(SearchMatch {
                    rel_path: decoded.rel_path.clone(),
                    line_number: idx + 1,
                    line: bounded_line,
                    snippet,
                    sha256: decoded.sha256.clone(),
                });
            }
        }

        if truncated {
            break;
        }
    }

    let hint = if truncated {
        Some(format!(
            "检索结果已达单次返回上限（已返回 {} 条，共约 {} 字节）；请缩小关键词、使用正则或传入 rel_path 限定单个源文件。",
            matches.len(),
            accumulated_bytes
        ))
    } else {
        None
    };

    Ok(SearchResult {
        matches,
        truncated,
        files_searched,
        skipped_files,
        hint,
    })
}
