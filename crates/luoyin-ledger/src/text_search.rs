use regex::{Regex, RegexBuilder};

#[derive(Debug)]
pub(crate) enum TextMatcherError {
    EmptyQuery,
    InvalidRegex(regex::Error),
}

pub(crate) enum TextMatcher {
    Regex(Regex),
    LiteralSensitive(String),
    LiteralInsensitive(String),
}

impl TextMatcher {
    pub(crate) fn new(
        query: &str,
        is_regex: bool,
        case_sensitive: bool,
    ) -> Result<Self, TextMatcherError> {
        if query.is_empty() {
            return Err(TextMatcherError::EmptyQuery);
        }
        if is_regex {
            let re = RegexBuilder::new(query)
                .case_insensitive(!case_sensitive)
                .build()
                .map_err(TextMatcherError::InvalidRegex)?;
            Ok(Self::Regex(re))
        } else if case_sensitive {
            Ok(Self::LiteralSensitive(query.to_string()))
        } else {
            Ok(Self::LiteralInsensitive(query.to_lowercase()))
        }
    }

    /// Return the character-index range `(start_char, end_char)` of the first match in `line`.
    pub(crate) fn find_match_char_range(&self, line: &str) -> Option<(usize, usize)> {
        match self {
            Self::Regex(re) => {
                let m = re.find(line)?;
                let start = line[..m.start()].chars().count();
                let len = line[m.start()..m.end()].chars().count();
                Some((start, start + len))
            }
            Self::LiteralSensitive(q) => {
                let byte_idx = line.find(q.as_str())?;
                let start = line[..byte_idx].chars().count();
                let len = q.chars().count();
                Some((start, start + len))
            }
            Self::LiteralInsensitive(q_lower) => {
                let lower_line = line.to_lowercase();
                let byte_idx = lower_line.find(q_lower.as_str())?;
                let start = lower_line[..byte_idx].chars().count();
                let len = q_lower.chars().count();
                Some((start, start + len))
            }
        }
    }
}

pub(crate) fn excerpt_long_line(
    line: &str,
    match_char_range: Option<(usize, usize)>,
    max_chars: usize,
) -> String {
    let chars: Vec<char> = line.chars().collect();
    let total = chars.len();
    if total <= max_chars {
        return line.to_string();
    }

    let (win_start, win_end) = match match_char_range {
        Some((m_start, m_end)) => {
            let clamped_start = m_start.min(total);
            let clamped_end = m_end.min(total).max(clamped_start);
            let match_len = clamped_end - clamped_start;
            if match_len >= max_chars {
                (clamped_start, (clamped_start + max_chars).min(total))
            } else {
                let pad = (max_chars - match_len) / 2;
                let mut start = clamped_start.saturating_sub(pad);
                let mut end = (start + max_chars).min(total);
                if end - start < max_chars {
                    start = end.saturating_sub(max_chars);
                }
                end = (start + max_chars).min(total);
                (start, end)
            }
        }
        None => (0, max_chars.min(total)),
    };

    let prefix = if win_start > 0 { "…" } else { "" };
    let suffix = if win_end < total { "…" } else { "" };
    let body: String = chars[win_start..win_end].iter().collect();
    format!("{prefix}{body}{suffix}（该行共 {total} 字，已截取命中附近片段）")
}

pub(crate) fn format_snippet(
    lines: &[&str],
    match_idx: usize,
    radius: usize,
    match_char_range: Option<(usize, usize)>,
    line_max_chars: usize,
    context_line_max_chars: usize,
) -> String {
    let start = match_idx.saturating_sub(radius);
    let end = (match_idx + radius + 1).min(lines.len());
    let mut out = Vec::with_capacity(end - start);
    for (i, line) in lines.iter().enumerate().take(end).skip(start) {
        let marker = if i == match_idx { ">" } else { " " };
        let rendered = if i == match_idx {
            excerpt_long_line(line, match_char_range, line_max_chars)
        } else {
            excerpt_long_line(line, None, context_line_max_chars)
        };
        out.push(format!("{marker} {}: {}", i + 1, rendered));
    }
    out.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn matcher_handles_literal_unicode_and_regex() {
        let line = "Contract Clause-42 specifies Ω-margin = 7.2%";
        let sens = TextMatcher::new("Clause-42", false, true).unwrap();
        assert_eq!(sens.find_match_char_range(line), Some((9, 18)));
        assert_eq!(
            TextMatcher::new("clause-42", false, true)
                .unwrap()
                .find_match_char_range(line),
            None
        );

        let insens = TextMatcher::new("ω-margin", false, false).unwrap();
        let pos = line.chars().position(|c| c == 'Ω').unwrap();
        assert_eq!(insens.find_match_char_range(line), Some((pos, pos + 8)));

        let re = TextMatcher::new(r"7\.\d+%", true, false).unwrap();
        assert!(re.find_match_char_range(line).is_some());
        assert!(TextMatcher::new("", false, false).is_err());
        assert!(TextMatcher::new("[bad", true, false).is_err());
    }
}
