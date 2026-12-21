use serde::{Deserialize, Serialize};

use crate::source::SourceRoot;
use crate::verify::CheckStatus;

const CONTEXT_LINES: usize = 3;

/// Mismatch diagnostic hint when `verify_quote` returns `CheckStatus::Fail`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuoteMismatchHint {
    pub best_match_line: usize,
    pub matched_prefix_chars: usize,
    pub expected_snippet: String,
    pub actual_snippet: String,
}

/// Result of deterministic quote verification against a read-only source file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QuoteVerification {
    pub status: CheckStatus,
    pub rel_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_sha256: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub start_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub end_line: Option<usize>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_before: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub matched_lines: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub context_after: Vec<String>,
    pub detail: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mismatch_hint: Option<QuoteMismatchHint>,
}

impl QuoteVerification {
    /// Format `context_before` + `matched_lines` + `context_after` with 1-based line numbers
    /// for direct human review.
    pub fn format_context_excerpt(&self) -> Option<String> {
        let start = self.start_line?;
        if self.matched_lines.is_empty() {
            return None;
        }
        let mut out = Vec::new();
        let before_start = start.saturating_sub(self.context_before.len());
        for (i, line) in self.context_before.iter().enumerate() {
            out.push(format!("  {}: {}", before_start + i, line));
        }
        for (i, line) in self.matched_lines.iter().enumerate() {
            out.push(format!("> {}: {}", start + i, line));
        }
        let after_start = start + self.matched_lines.len();
        for (i, line) in self.context_after.iter().enumerate() {
            out.push(format!("  {}: {}", after_start + i, line));
        }
        Some(out.join("\n"))
    }
}

/// Verify `quote` against `rel_path` in `source_root` using ultra-thin normalization ONLY.
///
/// - Missing/unreadable/undecodable file OR live `sha256 != expected_sha256` -> `Unverified` (never fail-open).
/// - Ultra-thin normalization: strip leading UTF-8 BOM, normalize `\r\n`/`\r` -> `\n`, collapse hard
///   line-breaks and consecutive ASCII/Unicode whitespace into a single ASCII `' '` and trim.
/// - Strictly forbidden: never normalize fullwidth/halfwidth, smart/straight quotes,
///   Unicode dashes, punctuation, or compatibility characters.
pub fn verify_quote(
    source_root: &SourceRoot,
    rel_path: &str,
    quote: &str,
    expected_sha256: Option<&str>,
) -> QuoteVerification {
    let decoded = match source_root.read_decoded(rel_path) {
        Ok(file) => file,
        Err(err) => {
            return QuoteVerification {
                status: CheckStatus::Unverified,
                rel_path: rel_path.to_string(),
                source_sha256: None,
                start_line: None,
                end_line: None,
                context_before: Vec::new(),
                matched_lines: Vec::new(),
                context_after: Vec::new(),
                detail: format!("无法读取或解码源文件 '{rel_path}': {err}"),
                mismatch_hint: None,
            };
        }
    };

    if let Some(expected) = expected_sha256
        && !decoded.sha256.eq_ignore_ascii_case(expected.trim())
    {
        return QuoteVerification {
            status: CheckStatus::Unverified,
            rel_path: decoded.rel_path,
            source_sha256: Some(decoded.sha256.clone()),
            start_line: None,
            end_line: None,
            context_before: Vec::new(),
            matched_lines: Vec::new(),
            context_after: Vec::new(),
            detail: format!(
                "源文件实时 sha256 已变更（预期={}, 当前={}），原引文核验失效",
                expected.trim(),
                decoded.sha256
            ),
            mismatch_hint: None,
        };
    }

    let norm_quote = normalize_quote_thin(quote);
    if norm_quote.is_empty() {
        return QuoteVerification {
            status: CheckStatus::Fail,
            rel_path: decoded.rel_path,
            source_sha256: Some(decoded.sha256),
            start_line: None,
            end_line: None,
            context_before: Vec::new(),
            matched_lines: Vec::new(),
            context_after: Vec::new(),
            detail: "引文为空或仅含空白字符，无法核验".to_string(),
            mismatch_hint: None,
        };
    }

    let source_eol_normalized = normalize_line_endings_and_bom(&decoded.text);
    let raw_lines: Vec<&str> = if source_eol_normalized.is_empty() {
        Vec::new()
    } else {
        source_eol_normalized.split('\n').collect()
    };

    let norm_source = normalize_lines_with_map(&raw_lines);

    if let Some(byte_start) = norm_source.text.find(&norm_quote) {
        let start_char_idx = norm_source.text[..byte_start].chars().count();
        let quote_char_len = norm_quote.chars().count();
        let end_char_idx = start_char_idx + quote_char_len - 1;

        let start_line = norm_source.char_lines[start_char_idx];
        let end_line = norm_source.char_lines[end_char_idx];

        let before_start_idx = (start_line - 1).saturating_sub(CONTEXT_LINES);
        let context_before = raw_lines[before_start_idx..(start_line - 1)]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let matched_lines = raw_lines[(start_line - 1)..end_line]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let after_end_idx = (end_line + CONTEXT_LINES).min(raw_lines.len());
        let context_after = raw_lines[end_line..after_end_idx]
            .iter()
            .map(|s| (*s).to_string())
            .collect();

        return QuoteVerification {
            status: CheckStatus::Pass,
            rel_path: decoded.rel_path.clone(),
            source_sha256: Some(decoded.sha256),
            start_line: Some(start_line),
            end_line: Some(end_line),
            context_before,
            matched_lines,
            context_after,
            detail: format!(
                "引文核验通过：匹配 '{}' 第 {}-{} 行",
                decoded.rel_path, start_line, end_line
            ),
            mismatch_hint: None,
        };
    }

    let hint = compute_mismatch_hint(&norm_source, &norm_quote);
    let detail = match &hint {
        Some(h) if h.matched_prefix_chars > 0 => format!(
            "引文与源文件 '{}' 不符：第 {} 行附近最长匹配 {} 个字符后出现差异（引文='{}' vs 原文='{}'）",
            decoded.rel_path,
            h.best_match_line,
            h.matched_prefix_chars,
            h.expected_snippet,
            h.actual_snippet
        ),
        _ => format!(
            "引文未在源文件 '{}' 中找到匹配（严禁全半角/标点/兼容字宽松折算）",
            decoded.rel_path
        ),
    };

    QuoteVerification {
        status: CheckStatus::Fail,
        rel_path: decoded.rel_path,
        source_sha256: Some(decoded.sha256),
        start_line: None,
        end_line: None,
        context_before: Vec::new(),
        matched_lines: Vec::new(),
        context_after: Vec::new(),
        detail,
        mismatch_hint: hint,
    }
}

struct NormalizedSource {
    text: String,
    chars: Vec<char>,
    char_lines: Vec<usize>,
}

fn normalize_line_endings_and_bom(input: &str) -> String {
    let stripped = input.strip_prefix('\u{FEFF}').unwrap_or(input);
    if stripped.contains('\r') {
        stripped.replace("\r\n", "\n").replace('\r', "\n")
    } else {
        stripped.to_string()
    }
}

pub(crate) fn normalize_quote_thin(input: &str) -> String {
    let normalized = normalize_line_endings_and_bom(input);
    let mut out = String::with_capacity(normalized.len());
    let mut pending_space = false;

    for ch in normalized.chars() {
        if ch == '\n' || ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }

    out
}

fn normalize_lines_with_map(raw_lines: &[&str]) -> NormalizedSource {
    let mut text = String::new();
    let mut chars = Vec::new();
    let mut char_lines = Vec::new();
    let mut pending_space_line: Option<usize> = None;

    for (idx, line) in raw_lines.iter().enumerate() {
        let line_num = idx + 1;
        for ch in line.chars() {
            if ch.is_whitespace() {
                if !chars.is_empty() && pending_space_line.is_none() {
                    pending_space_line = Some(line_num);
                }
            } else {
                if let Some(sp_line) = pending_space_line.take() {
                    text.push(' ');
                    chars.push(' ');
                    char_lines.push(sp_line);
                }
                text.push(ch);
                chars.push(ch);
                char_lines.push(line_num);
            }
        }
        if !chars.is_empty() && pending_space_line.is_none() {
            pending_space_line = Some(line_num);
        }
    }

    NormalizedSource {
        text,
        chars,
        char_lines,
    }
}

fn compute_mismatch_hint(
    norm_source: &NormalizedSource,
    norm_quote: &str,
) -> Option<QuoteMismatchHint> {
    let quote_chars: Vec<char> = norm_quote.chars().collect();
    let first = *quote_chars.first()?;
    if norm_source.chars.is_empty() {
        return None;
    }

    let mut best_start = 0usize;
    let mut best_len = 0usize;

    for (i, &ch) in norm_source.chars.iter().enumerate() {
        if ch != first {
            continue;
        }
        let mut matched = 0usize;
        let max_check = quote_chars.len().min(norm_source.chars.len() - i);
        while matched < max_check && norm_source.chars[i + matched] == quote_chars[matched] {
            matched += 1;
        }
        if matched > best_len {
            best_len = matched;
            best_start = i;
        }
    }

    if best_len == 0 {
        return None;
    }

    let diverge_source_idx = (best_start + best_len).min(norm_source.chars.len());
    let diverge_quote_idx = best_len.min(quote_chars.len());

    let snippet_radius = 12usize;
    let q_lo = diverge_quote_idx.saturating_sub(6);
    let q_hi = (diverge_quote_idx + snippet_radius).min(quote_chars.len());
    let expected_snippet: String = quote_chars[q_lo..q_hi].iter().collect();

    let s_lo = diverge_source_idx.saturating_sub(6);
    let s_hi = (diverge_source_idx + snippet_radius).min(norm_source.chars.len());
    let actual_snippet: String = norm_source.chars[s_lo..s_hi].iter().collect();

    Some(QuoteMismatchHint {
        best_match_line: norm_source.char_lines[best_start],
        matched_prefix_chars: best_len,
        expected_snippet,
        actual_snippet,
    })
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use super::*;

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("luoyin-quote-{tag}-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn thin_normalization_passes_while_aggressive_punctuation_or_fullwidth_fails() {
        let dir = temp_dir("norm");
        let content = "第1行\r\n第2行\r\n第3行\r\n条款A：上限 100，\r\n  误差 <= 0.5%\r\n第6行\r\n";
        fs::write(dir.join("spec.txt"), content).unwrap();

        let root = SourceRoot::new(&dir).unwrap();
        let ok = verify_quote(&root, "spec.txt", "条款A：上限   100， 误差 <= 0.5%", None);
        assert_eq!(ok.status, CheckStatus::Pass);
        assert_eq!(ok.start_line, Some(4));
        assert_eq!(ok.end_line, Some(5));
        assert!(ok.format_context_excerpt().unwrap().contains("> 4:"));

        // Halfwidth colon/comma MUST NOT match fullwidth punctuation.
        let halfwidth = verify_quote(&root, "spec.txt", "条款A:上限 100, 误差 <= 0.5%", None);
        assert_eq!(halfwidth.status, CheckStatus::Fail);
        assert!(halfwidth.mismatch_hint.is_some());

        // Missing file or sha mismatch -> Unverified (never fail-open).
        let missing = verify_quote(&root, "absent.txt", "abc", None);
        assert_eq!(missing.status, CheckStatus::Unverified);

        let sha_drift = verify_quote(
            &root,
            "spec.txt",
            "条款A：上限 100， 误差 <= 0.5%",
            Some("0000000000000000000000000000000000000000000000000000000000000000"),
        );
        assert_eq!(sha_drift.status, CheckStatus::Unverified);

        let _ = fs::remove_dir_all(&dir);
    }
}
